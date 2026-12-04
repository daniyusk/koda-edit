//! Execução transacional de `Replace All in Workspace` (`Pilar 3 / Commit 3`).
//!
//! - **Documentos abertos:** constrói 1 [`ChangeSet`] canônico por documento sobre os `spans`
//!   marcados `[x]`, aplicado no núcleo com validação de `expected_rev` e 1 passo no `Undo` (`Ctrl+Z`).
//! - **Arquivos fechados em disco:** revalida [`FileFingerprint`] antes de escrever (pulando como
//!   `stale` se alterado externamente), preserva links simbólicos escrevendo via temporário no
//!   diretório real do alvo, preserva permissões POSIX e convenção `\r\n`/`\n`, executa `flush()` +
//!   `sync_data()`, e renomeia atomicamente com *backoff* (`10/20/30/40 ms`) no Windows para
//!   `ERROR_ACCESS_DENIED (5)` / `ERROR_SHARING_VIOLATION (32)`.

mod transform;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use compact_str::CompactString;
use koda_core::{
    DiskFileReplaceTarget, OpenDocReplacePatch, OpenDocReplaceTarget, WorkspaceReplaceIssue,
    WorkspaceReplaceReport, WorkspaceReplaceRequest, WorkspaceReplaceSpan,
};
use koda_text::{ByteOffset, ChangeSetBuilder};
use regex_automata::meta::Regex as AutomataRegex;
use regex_automata::util::syntax as automata_syntax;

use super::fingerprint::{compute_file_fingerprint_from_file, open_file_sequential};
use super::watcher_worker::{SelfSaveMap, record_self_save};
use transform::{
    apply_spans_to_bytes, detect_prefer_crlf, expand_regex_replacement, rename_with_win_retry,
};

static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

/// Executa a substituição global selecionada em documentos vivos e arquivos fechados em disco.
pub(crate) fn execute_workspace_replace(
    req: WorkspaceReplaceRequest,
    self_saves: &SelfSaveMap,
) -> WorkspaceReplaceReport {
    let compiled_re = if req.use_regex {
        let mut builder = AutomataRegex::builder();
        builder.syntax(automata_syntax::Config::new().case_insensitive(!req.case_sensitive));
        match builder.build(&req.query) {
            Ok(re) => Some(re),
            Err(err) => {
                let reason = CompactString::new(format!("invalid regex: {err}"));
                let mut issues = Vec::new();
                for d in &req.open_docs {
                    issues.push(WorkspaceReplaceIssue {
                        file_idx: d.file_idx,
                        is_stale: false,
                        reason: reason.clone(),
                    });
                }
                for f in &req.disk_files {
                    issues.push(WorkspaceReplaceIssue {
                        file_idx: f.file_idx,
                        is_stale: false,
                        reason: reason.clone(),
                    });
                }
                return WorkspaceReplaceReport {
                    replace_gen: req.replace_gen,
                    search_gen: req.search_gen,
                    open_patches: Vec::new(),
                    replaced_disk_paths: Vec::new(),
                    replaced_disk_file_indices: Vec::new(),
                    disk_replaced_matches: 0,
                    issues,
                };
            }
        }
    } else {
        None
    };

    let mut open_patches = Vec::with_capacity(req.open_docs.len());
    let mut replaced_disk_paths = Vec::with_capacity(req.disk_files.len());
    let mut replaced_disk_file_indices = Vec::with_capacity(req.disk_files.len());
    let mut disk_replaced_matches = 0usize;
    let mut issues = Vec::new();

    for target in &req.open_docs {
        match build_open_doc_patch(target, &req.replacement, compiled_re.as_ref()) {
            Ok(Some(patch)) => open_patches.push(patch),
            Ok(None) => {}
            Err(issue) => issues.push(issue),
        }
    }

    for target in &req.disk_files {
        match replace_disk_file(target, &req.replacement, compiled_re.as_ref(), self_saves) {
            Ok(count) => {
                if count > 0 {
                    replaced_disk_paths.push(target.path.clone());
                    replaced_disk_file_indices.push(target.file_idx);
                    disk_replaced_matches += count;
                }
            }
            Err(issue) => issues.push(issue),
        }
    }

    WorkspaceReplaceReport {
        replace_gen: req.replace_gen,
        search_gen: req.search_gen,
        open_patches,
        replaced_disk_paths,
        replaced_disk_file_indices,
        disk_replaced_matches,
        issues,
    }
}

fn build_open_doc_patch(
    target: &OpenDocReplaceTarget,
    replacement: &str,
    regex: Option<&AutomataRegex>,
) -> Result<Option<OpenDocReplacePatch>, WorkspaceReplaceIssue> {
    if target.spans.is_empty() {
        return Ok(None);
    }

    let spans =
        normalize_and_validate_spans(&target.spans).map_err(|msg| WorkspaceReplaceIssue {
            file_idx: target.file_idx,
            is_stale: true,
            reason: msg,
        })?;

    let buf = target.snapshot.buffer();
    let doc_len = buf.len();
    let mut builder = ChangeSetBuilder::with_capacity(spans.len() * 3 + 1);
    let mut cursor = 0usize;
    let mut matched_slice = String::new();
    let mut expanded_buf = String::new();

    let mut re_ctx = regex.map(|re| (re, re.create_cache(), re.create_captures()));

    for span in &spans {
        let start = usize::try_from(span.byte_start).unwrap_or(usize::MAX);
        let len = span.match_len as usize;
        let end = start.saturating_add(len);
        if end > doc_len || start < cursor {
            return Err(WorkspaceReplaceIssue {
                file_idx: target.file_idx,
                is_stale: true,
                reason: CompactString::const_new("open buffer offsets became stale"),
            });
        }
        // Garante respeito ao Invariante 1 do `koda-text`: nenhuma fronteira no meio de UTF-8.
        if buf.try_byte_to_point(ByteOffset(start)).is_err()
            || buf.try_byte_to_point(ByteOffset(end)).is_err()
        {
            return Err(WorkspaceReplaceIssue {
                file_idx: target.file_idx,
                is_stale: true,
                reason: CompactString::const_new("invalid UTF-8 boundary in open buffer"),
            });
        }

        let repl_str = if let Some((re, cache, caps)) = re_ctx.as_mut() {
            matched_slice.clear();
            for chunk in buf.chunks_in_range(ByteOffset(start)..ByteOffset(end)) {
                matched_slice.push_str(chunk);
            }
            expand_regex_replacement(
                re,
                cache,
                caps,
                matched_slice.as_bytes(),
                replacement,
                &mut expanded_buf,
            );
            expanded_buf.as_str()
        } else {
            replacement
        };

        builder.retain(start - cursor);
        builder.delete(len);
        builder.insert(repl_str);
        cursor = end;
    }

    builder.retain(doc_len - cursor);
    Ok(Some(OpenDocReplacePatch {
        file_idx: target.file_idx,
        doc_id: target.doc_id,
        expected_rev: target.expected_rev,
        changeset: builder.finish(),
        replaced_count: spans.len(),
    }))
}

fn replace_disk_file(
    target: &DiskFileReplaceTarget,
    replacement: &str,
    regex: Option<&AutomataRegex>,
    self_saves: &SelfSaveMap,
) -> Result<usize, WorkspaceReplaceIssue> {
    if target.spans.is_empty() {
        return Ok(0);
    }

    let spans =
        normalize_and_validate_spans(&target.spans).map_err(|msg| WorkspaceReplaceIssue {
            file_idx: target.file_idx,
            is_stale: true,
            reason: msg,
        })?;

    // Resolve symlinks antes de abrir para escrever via temporário no diretório do alvo real.
    let sym_meta = fs::symlink_metadata(&target.path).map_err(|err| WorkspaceReplaceIssue {
        file_idx: target.file_idx,
        is_stale: true,
        reason: CompactString::new(format!("target unavailable: {err}")),
    })?;
    let is_symlink = sym_meta.file_type().is_symlink();
    let real_path = if is_symlink {
        fs::canonicalize(&target.path).map_err(|err| WorkspaceReplaceIssue {
            file_idx: target.file_idx,
            is_stale: true,
            reason: CompactString::new(format!("broken symlink target: {err}")),
        })?
    } else {
        target.path.clone()
    };

    record_self_save(self_saves, &target.path);
    if is_symlink {
        record_self_save(self_saves, &real_path);
    }

    let mut file = open_file_sequential(&real_path).map_err(|err| WorkspaceReplaceIssue {
        file_idx: target.file_idx,
        is_stale: err.kind() == io::ErrorKind::NotFound,
        reason: CompactString::new(format!("failed to open {}: {err}", real_path.display())),
    })?;
    let meta = file.metadata().map_err(|err| WorkspaceReplaceIssue {
        file_idx: target.file_idx,
        is_stale: false,
        reason: CompactString::new(format!("metadata error: {err}")),
    })?;

    let actual_fp =
        compute_file_fingerprint_from_file(&file, &meta, is_symlink).map_err(|err| {
            WorkspaceReplaceIssue {
                file_idx: target.file_idx,
                is_stale: false,
                reason: CompactString::new(format!("fingerprint error: {err}")),
            }
        })?;
    if actual_fp != target.expected_fingerprint {
        return Err(WorkspaceReplaceIssue {
            file_idx: target.file_idx,
            is_stale: true,
            reason: CompactString::const_new("file modified on disk since search"),
        });
    }

    // Reposiciona no início porque `seek_read` no Windows pode mover o ponteiro do descritor.
    file.seek(SeekFrom::Start(0))
        .map_err(|err| WorkspaceReplaceIssue {
            file_idx: target.file_idx,
            is_stale: false,
            reason: CompactString::new(format!("seek error: {err}")),
        })?;
    let mut orig_bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.read_to_end(&mut orig_bytes)
        .map_err(|err| WorkspaceReplaceIssue {
            file_idx: target.file_idx,
            is_stale: false,
            reason: CompactString::new(format!("read error: {err}")),
        })?;
    if orig_bytes.len() as u64 != target.expected_fingerprint.len {
        return Err(WorkspaceReplaceIssue {
            file_idx: target.file_idx,
            is_stale: true,
            reason: CompactString::const_new("file changed concurrently during read"),
        });
    }
    drop(file);

    let use_crlf = detect_prefer_crlf(&orig_bytes, target.prefer_crlf);
    let patched_bytes = apply_spans_to_bytes(&orig_bytes, &spans, replacement, regex, use_crlf)
        .map_err(|reason| WorkspaceReplaceIssue {
            file_idx: target.file_idx,
            is_stale: true,
            reason,
        })?;

    let (tmp_path, mut tmp_file) =
        create_sibling_temp_file(&real_path).map_err(|err| WorkspaceReplaceIssue {
            file_idx: target.file_idx,
            is_stale: false,
            reason: CompactString::new(format!("temp create error: {err}")),
        })?;
    let mut cleanup = TempFileGuard(Some(tmp_path.clone()));

    #[cfg(unix)]
    fs::set_permissions(&tmp_path, meta.permissions()).map_err(|err| WorkspaceReplaceIssue {
        file_idx: target.file_idx,
        is_stale: false,
        reason: CompactString::new(format!("chmod error: {err}")),
    })?;

    let write_res = (|| -> io::Result<()> {
        tmp_file.write_all(&patched_bytes)?;
        tmp_file.flush()?;
        tmp_file.sync_data()
    })();
    drop(tmp_file);

    write_res.map_err(|err| WorkspaceReplaceIssue {
        file_idx: target.file_idx,
        is_stale: false,
        reason: CompactString::new(format!("write/sync error: {err}")),
    })?;

    rename_with_win_retry(&tmp_path, &real_path).map_err(|err| WorkspaceReplaceIssue {
        file_idx: target.file_idx,
        is_stale: false,
        reason: CompactString::new(format!("rename error: {err}")),
    })?;
    cleanup.disarm();

    record_self_save(self_saves, &target.path);
    if is_symlink {
        record_self_save(self_saves, &real_path);
    }

    Ok(spans.len())
}

fn normalize_and_validate_spans(
    raw: &[WorkspaceReplaceSpan],
) -> Result<Vec<WorkspaceReplaceSpan>, CompactString> {
    let mut spans = raw.to_vec();
    spans.sort_unstable_by_key(|s| s.byte_start);
    let mut prev_end = 0u64;
    for s in &spans {
        if s.byte_start < prev_end {
            return Err(CompactString::const_new("overlapping replace spans"));
        }
        prev_end = s.byte_start.saturating_add(u64::from(s.match_len));
    }
    Ok(spans)
}

fn create_sibling_temp_file(real_target: &Path) -> io::Result<(PathBuf, File)> {
    let parent = match real_target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".koda_rep_{pid}_{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => return Ok((candidate, f)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique sibling temporary file",
    ))
}
