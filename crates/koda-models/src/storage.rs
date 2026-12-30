//! A pasta privada contém apenas blobs identificados pelo SHA-256 e recibos JSON.
//! A descoberta de caches externos nunca escrita mantém os pesos nas origens.
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::http::{Connection, HttpUrl, Limits, Reply};

const DOWNLOAD: Limits = Limits {
    connect: Duration::from_secs(10),
    idle: Duration::from_secs(60),
    total: Duration::from_secs(1800),
};
const MAX_REDIRECTS: usize = 5;

/// Metadados de um peso, sem manter o arquivo aberto.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedModel {
    /// Nome legível no inventário.
    pub name: String,
    /// Caminho do peso local, inclusive para consumo por llama-server.
    pub path: PathBuf,
    /// Tamanho lógico.
    pub bytes: u64,
    /// Último uso informado ao Koda, ou data de modificação da origem.
    pub last_used: SystemTime,
}

/// Pesos privados e compartilhados são contabilizados separadamente.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inventory {
    /// Espaço sob gestão do Koda.
    pub managed_bytes: u64,
    /// Espaço estimado já existente em outros runtimes.
    pub shared_bytes: u64,
    /// Apenas pesos acompanhados de recibo válido.
    pub managed: Vec<CachedModel>,
    /// Pesos encontrados em outras ferramentas, somente leitura.
    pub shared: Vec<CachedModel>,
    /// Um diretório não pôde ser lido ou o limite defensivo foi atingido.
    pub partial: bool,
}

/// Download explicitamente solicitado pelo usuário, nunca pelo agente.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Download {
    /// Identificador de arquivo GGUF, incluindo quantização.
    pub name: String,
    /// URL HTTPS do repositório público em Hugging Face.
    pub url: String,
    /// SHA-256 completo publicado para o artefato.
    pub sha256: String,
    /// Tamanho exato, confirmado antes de admitir no cache.
    pub bytes: u64,
}

#[cfg(test)]
mod tests;

fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn allowed_host(url: &HttpUrl) -> bool {
    let host = url.host().to_ascii_lowercase();
    url.is_https()
        && url.port().is_none()
        && (host == "huggingface.co"
            || host.ends_with(".huggingface.co")
            || host.ends_with(".hf.co"))
}

/// Cada salto passa pela mesma lista de hosts antes de abrir a conexão.
fn fetch(start: &str) -> Result<Reply, String> {
    let mut url = HttpUrl::parse(start).ok_or("Invalid GGUF URL")?;
    for _ in 0..=MAX_REDIRECTS {
        if !allowed_host(&url) {
            break;
        }
        let reply = Connection::new(url.clone(), DOWNLOAD, true)
            .and_then(|connection| connection.get())
            .map_err(|_| "GGUF connection failed")?;
        let Some(location) = reply.location() else {
            return Ok(reply);
        };
        url = url.join(location).ok_or("Invalid GGUF redirect")?;
    }
    Err("GGUF redirect not allowed".into())
}

fn valid_name(s: &str) -> bool {
    let upper = s.to_ascii_uppercase();
    s.len() <= 220
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        && (upper.ends_with("Q4_K_M.GGUF") || upper.ends_with("IQ4_XS.GGUF"))
}

impl Download {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let url = HttpUrl::parse(&self.url).ok_or("Invalid GGUF URL")?;
        let parts: Vec<_> = url.path().split('/').collect();
        if !valid_name(&self.name)
            || !digest(&self.sha256)
            || self.bytes < 24
            || !allowed_host(&url)
            || url.host() != "huggingface.co"
            || url.has_query()
            || parts.len() < 6
            || parts[3] != "resolve"
            || parts[1..].contains(&"")
            || parts.last().copied() != Some(self.name.as_str())
        {
            return Err("Expected public Hugging Face Q4_K_M/IQ4_XS GGUF, size and SHA-256".into());
        }
        Ok(())
    }
}

/// Gestão de cache síncrona: execute em worker bloqueante.
#[derive(Clone, Debug)]
pub struct Storage {
    root: PathBuf,
    max_disk_bytes: u64,
    shared_roots: Vec<PathBuf>,
}

fn shared_paths() -> Vec<PathBuf> {
    let mut result = Vec::new();
    if let Some(home) = std::env::home_dir() {
        result.extend(
            [
                ".ollama/models",
                ".cache/huggingface",
                ".lmstudio/models",
                ".cache/lm-studio/models",
            ]
            .map(|dir| home.join(dir)),
        );
    }
    for var in [
        "OLLAMA_MODELS",
        "HF_HOME",
        "HF_HUB_CACHE",
        "LMSTUDIO_MODELS",
    ] {
        if let Some(path) = std::env::var_os(var).map(PathBuf::from)
            && path.is_absolute()
            && path.parent().is_some()
        {
            result.push(path);
        }
    }
    result
}

fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !is_link(&m))
}

fn is_link(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        m.is_symlink()
    }
}

impl Storage {
    /// `root` é uma pasta privada no diretório de dados do usuário, fora do workspace.
    /// A construção não executa I/O.
    pub fn new(root: PathBuf, max_disk_bytes: u64) -> Self {
        Self {
            root,
            max_disk_bytes,
            shared_roots: shared_paths(),
        }
    }

    /// Descobre pesos sem copiar nada. Diretórios compartilhados não existem em toda máquina.
    pub fn scan(&self) -> Result<Inventory, String> {
        let mut inv = self.managed_inventory()?;
        let mut seen = HashSet::new();
        let mut budget = 32_768usize;
        for dir in &self.shared_roots {
            let Ok(start) = dir.canonicalize() else {
                continue;
            };
            let mut stack = vec![(start.clone(), 0)];
            while let Some((dir, depth)) = stack.pop() {
                let Ok(entries) = fs::read_dir(dir) else {
                    inv.partial = true;
                    continue;
                };
                for entry in entries {
                    if budget == 0 {
                        inv.partial = true;
                        return Ok(inv);
                    }
                    budget -= 1;
                    let Ok(entry) = entry else {
                        inv.partial = true;
                        continue;
                    };
                    let path = entry.path();
                    let Ok(md) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if md.is_dir() && !is_link(&md) {
                        if depth < 12 {
                            stack.push((path, depth + 1))
                        } else {
                            inv.partial = true
                        }
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let lower = name.to_ascii_lowercase();
                    let named = lower.ends_with(".gguf") || lower.ends_with(".safetensors");
                    let blob = digest(lower.strip_prefix("sha256-").unwrap_or(&lower));
                    if !named && !blob {
                        continue;
                    }
                    let Ok(resolved) = path.canonicalize() else {
                        continue;
                    };
                    if !resolved.starts_with(&start) || !regular(&resolved) {
                        continue;
                    }
                    let Ok(meta) = fs::metadata(&resolved) else {
                        continue;
                    };
                    if blob && (meta.len() < 24 || !has_gguf_header(&resolved)) {
                        continue;
                    }
                    let Ok(handle) = same_file::Handle::from_path(&resolved) else {
                        inv.partial = true;
                        continue;
                    };
                    if seen.contains(&handle) {
                        continue;
                    }
                    // same-file retém um handle por entrada durante o scan.
                    if seen.len() >= 256 {
                        inv.partial = true;
                        return Ok(inv);
                    }
                    seen.insert(handle);
                    inv.shared_bytes = inv.shared_bytes.saturating_add(meta.len());
                    inv.shared.push(CachedModel {
                        name,
                        path: resolved,
                        bytes: meta.len(),
                        last_used: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    });
                }
            }
        }
        Ok(inv)
    }

    fn managed_inventory(&self) -> Result<Inventory, String> {
        let mut inv = Inventory::default();
        if !self.root.try_exists().map_err(err)? {
            return Ok(inv);
        }
        self.check_root()?;
        for entry in fs::read_dir(&self.root).map_err(err)? {
            let p = entry.map_err(err)?.path();
            let Some(id) = p.file_stem().and_then(|v| v.to_str()).filter(|s| digest(s)) else {
                continue;
            };
            if !p.extension().is_some_and(|e| e == "gguf") || !regular(&p) {
                continue;
            }
            let n = fs::metadata(&p).map_err(err)?.len();
            inv.managed_bytes = inv.managed_bytes.saturating_add(n);
            let receipt = p.with_extension("json");
            if !regular(&receipt) {
                inv.partial = true;
                continue;
            }
            let f = File::open(&receipt).map_err(err)?;
            let md = f.metadata().map_err(err)?;
            let Ok(data) = serde_json::from_reader::<_, serde_json::Value>(f.take(1024)) else {
                inv.partial = true;
                continue;
            };
            let name = data["name"].as_str().unwrap_or_default();
            if data["owner"] != "koda-gguf-v1"
                || data["sha256"] != id
                || data["bytes"] != n
                || !valid_name(name)
            {
                inv.partial = true;
                continue;
            }
            inv.managed.push(CachedModel {
                name: name.into(),
                path: p,
                bytes: n,
                last_used: md.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            });
        }
        inv.managed.sort_by_key(|m| m.last_used);
        Ok(inv)
    }

    fn check_root(&self) -> Result<(), String> {
        let md = fs::symlink_metadata(&self.root).map_err(err)?;
        if !md.is_dir() || is_link(&md) {
            return Err("Refusing a linked model cache".into());
        }
        let root = self.root.canonicalize().map_err(err)?;
        for path in &self.shared_roots {
            if let Ok(shared) = path.canonicalize()
                && (root.starts_with(&shared) || shared.starts_with(&root))
            {
                return Err("Model cache overlaps an external cache".into());
            }
        }
        Ok(())
    }

    fn lock(&self) -> Result<File, String> {
        fs::create_dir_all(&self.root).map_err(err)?;
        self.check_root()?;
        let p = self.root.join(".koda-weights.lock");
        if fs::symlink_metadata(&p).is_ok() && !regular(&p) {
            return Err("Invalid cache lock".into());
        }
        let f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(p)
            .map_err(err)?;
        f.try_lock().map_err(|_| "Model cache busy".to_owned())?;
        Ok(f)
    }

    /// Registra o uso do peso no recibo. Não toca em arquivo compartilhado.
    pub fn touch(&self, sha256: &str) -> Result<(), String> {
        if !digest(sha256) {
            return Err("Invalid weight hash".into());
        }
        let _guard = self.lock()?;
        let p = self.root.join(format!("{sha256}.json"));
        if regular(&p) && regular(&p.with_extension("gguf")) {
            File::options()
                .write(true)
                .open(p)
                .map_err(err)?
                .set_modified(SystemTime::now())
                .map_err(err)?;
        }
        Ok(())
    }

    /// Aplica LRU por demanda quando o limite foi reduzido. Retorna os bytes liberados.
    pub fn trim(&self) -> Result<u64, String> {
        self.evict(self.max_disk_bytes)
    }

    /// Limpa somente pesos do Koda, preservando recibos, registro e caches de terceiros.
    pub fn cleanup(&self) -> Result<u64, String> {
        self.evict(0)
    }

    fn evict(&self, limit: u64) -> Result<u64, String> {
        if !self.root.try_exists().map_err(err)? {
            return Ok(0);
        }
        let _guard = self.lock()?;
        let inv = self.managed_inventory()?;
        let mut freed = 0;
        for m in inv.managed {
            if inv.managed_bytes.saturating_sub(freed) <= limit {
                break;
            }
            if regular(&m.path) {
                fs::remove_file(&m.path).map_err(err)?;
                freed += m.bytes;
            }
        }
        Ok(freed)
    }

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
        let reply = fetch(&spec.url)?;
        if reply.status() != 200 || reply.length().is_some_and(|n| n != spec.bytes) {
            return Err("GGUF response status or size mismatch".into());
        }
        self.install(spec, reply.into_reader(), cancel, progress)
    }

    fn install(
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
            output.sync_all().map_err(err)?;
            drop(output);
            cancelled(cancel)?;
            if !regular(&receipt) {
                let mut f = File::create_new(&receipt).map_err(err)?;
                let data = serde_json::json!({"owner":"koda-gguf-v1","sha256":spec.sha256,"bytes":spec.bytes,"name":spec.name});
                f.write_all(data.to_string().as_bytes()).map_err(err)?;
                f.sync_all().map_err(err)?;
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
            fs::rename(&part, &path).map_err(err)?;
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

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn has_gguf_header(path: &Path) -> bool {
    let mut magic = [0; 4];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"GGUF"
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
