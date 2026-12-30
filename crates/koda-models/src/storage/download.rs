//! Download verificado (HTTPS + SHA-256 + magic `GGUF`) e instalação atômica no cache privado.
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use super::{CachedModel, Download, Storage, err, fetch, regular};

/// Tabela fixa de backoff (ms) em conflitos transitórios de rename Win32 (`os error 5/32`, ADR-013).
pub(super) const WIN_RENAME_RETRY_BACKOFF_MS: [u64; 4] = [10, 20, 30, 40];

/// Classifica erros Win32 transitórios (`ERROR_ACCESS_DENIED = 5`, `ERROR_SHARING_VIOLATION = 32`).
pub(super) const fn is_retryable_win_rename_code(code: Option<i32>) -> bool {
    matches!(code, Some(5 | 32))
}

fn rename_with_windows_backoff(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last_err = match fs::rename(from, to) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };
    #[cfg(windows)]
    {
        for delay_ms in WIN_RENAME_RETRY_BACKOFF_MS {
            if !is_retryable_win_rename_code(last_err.raw_os_error()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            match fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(err) => last_err = err,
            }
        }
    }
    Err(last_err)
}

impl Storage {
    /// Fluxo HTTPS sem credenciais, com deduplicação por SHA-256. O cliente bloqueante
    /// exige uma thread dedicada, nunca a da interface.
    pub fn download(
        &self,
        spec: &Download,
        cancel: &AtomicBool,
        progress: impl FnMut(u64),
    ) -> Result<CachedModel, String> {
        spec.validate()?;
        let _guard = self.lock()?;
        let inv = self.scan()?;
        for m in inv.managed.iter().chain(&inv.shared) {
            if m.bytes == spec.bytes && verify(&m.path, spec, cancel)? {
                if inv.managed.contains(m) {
                    File::options()
                        .write(true)
                        .open(m.path.with_extension("json"))
                        .map_err(err)?
                        .set_modified(SystemTime::now())
                        .map_err(err)?;
                }
                return Ok(m.clone());
            }
        }
        if inv.partial {
            return Err("Incomplete cache scan. Cannot rule out an existing weight.".into());
        }
        if spec.bytes > self.max_disk_bytes.saturating_sub(inv.managed_bytes) {
            return Err(
                "Insufficient model budget. Review local models or increase max_disk_bytes.".into(),
            );
        }
        cancelled(cancel)?;
        let reply = fetch(&spec.url, cancel)?;
        if reply.status() != 200 || reply.length().is_some_and(|n| n != spec.bytes) {
            return Err("GGUF response status or size mismatch".into());
        }
        self.install(spec, reply.into_reader(), cancel, progress)
    }

    pub(super) fn install(
        &self,
        spec: &Download,
        stream: impl Read,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64),
    ) -> Result<CachedModel, String> {
        let path = self.root.join(format!("{}.gguf", spec.sha256));
        let receipt = path.with_extension("json");
        let part = path.with_extension("part");
        if fs::symlink_metadata(&path).is_ok() {
            return Err("Conflict in private model cache".into());
        }
        let mut output = File::create_new(&part).map_err(err)?;
        let result = (|| {
            copy_checked(stream, &mut output, spec, cancel, &mut progress)?;
            output.sync_data().map_err(err)?;
            drop(output);
            cancelled(cancel)?;
            if !regular(&receipt) {
                let mut f = File::create_new(&receipt).map_err(err)?;
                let data = serde_json::json!({"owner":"koda-gguf-v1","sha256":spec.sha256,"bytes":spec.bytes,"name":spec.name});
                f.write_all(data.to_string().as_bytes()).map_err(err)?;
                f.sync_data().map_err(err)?;
            } else {
                let mut f = File::options()
                    .read(true)
                    .write(true)
                    .open(&receipt)
                    .map_err(err)?;
                let data: serde_json::Value =
                    serde_json::from_reader((&mut f).take(1024)).map_err(err)?;
                if data["owner"] != "koda-gguf-v1"
                    || data["sha256"] != spec.sha256
                    || data["bytes"] != spec.bytes
                    || data["name"] != spec.name
                {
                    return Err("Conflicting model receipt".into());
                }
                f.set_modified(SystemTime::now()).map_err(err)?;
            }
            rename_with_windows_backoff(&part, &path).map_err(err)?;
            Ok(CachedModel {
                name: spec.name.clone(),
                path,
                bytes: spec.bytes,
                last_used: SystemTime::now(),
            })
        })();
        if result.is_err() {
            let _ = fs::remove_file(&part);
        }
        result
    }
}

fn cancelled(flag: &AtomicBool) -> Result<(), String> {
    if flag.load(Ordering::Relaxed) {
        Err("Cancelled".into())
    } else {
        Ok(())
    }
}

fn verify(path: &Path, spec: &Download, flag: &AtomicBool) -> Result<bool, String> {
    let result = copy_checked(
        File::open(path).map_err(err)?,
        &mut std::io::sink(),
        spec,
        flag,
        &mut |_| {},
    );
    cancelled(flag)?;
    Ok(result.is_ok())
}

fn copy_checked(
    mut input: impl Read,
    output: &mut impl Write,
    spec: &Download,
    flag: &AtomicBool,
    progress: &mut impl FnMut(u64),
) -> Result<(), String> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    let mut n = 0u64;
    let mut header = [0; 4];
    loop {
        cancelled(flag)?;
        let len = input.read(&mut buf).map_err(err)?;
        if len == 0 {
            break;
        }
        if n < 4 {
            let start = n as usize;
            let take = (4 - start).min(len);
            header[start..start + take].copy_from_slice(&buf[..take]);
        }
        n = n
            .checked_add(len as u64)
            .filter(|n| *n <= spec.bytes)
            .ok_or("Oversized GGUF")?;
        if n >= 4 && &header != b"GGUF" {
            return Err("Invalid GGUF header".into());
        }
        hash.update(&buf[..len]);
        output.write_all(&buf[..len]).map_err(err)?;
        progress(n);
    }
    if n != spec.bytes || format!("{:x}", hash.finalize()) != spec.sha256 {
        return Err("GGUF size or SHA-256 mismatch".into());
    }
    Ok(())
}
