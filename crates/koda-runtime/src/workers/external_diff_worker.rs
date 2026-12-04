//! Verificação e resolução não destrutiva de modificações externas em disco.
//!
//! Combina [`crate::fingerprint::compute_file_fingerprint`] (`112 B`), diff incremental
//! em dois estágios via `koda_plugin::{compute_minimal_edits, edits_to_changeset}` (`imara-diff 0.2.0`),
//! fallback automático para reabertura paginada Tier 2 (`> 4 MiB` ou linha `> 32 KiB`) e
//! geração de unified diff read-only para o botão `View Diff`.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;
use std::thread;
use std::time::Duration;

use compact_str::format_compact;
use crossbeam_channel::Sender;
use imara_diff::{Algorithm, BasicLineDiffPrinter, Diff, InternedInput, UnifiedDiffConfig};
use koda_core::{
    DocumentId, ExternalCheckTarget, FileFingerprint, LineEnding, TIER1_EXTERNAL_DIFF_MAX_BYTES,
    TIER1_EXTERNAL_DIFF_MAX_LINE_BYTES,
};
use koda_text::{BufferSnapshot, OpenConfig, TextBuffer};
use memchr::memchr;

use crate::CoalescedWaker;
use crate::fingerprint::{compute_file_fingerprint, open_file_sequential};

use super::io_worker::make_indexing_notifier;
use super::protocol::WorkerEvent;

/// Verifica um conjunto de documentos abertos em disco (disparado por `Focused(true)` ou `notify`).
pub(super) fn handle_check_external_modifications(
    targets: Vec<ExternalCheckTarget>,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let mut emitted = false;
    for target in targets {
        if let Some(ev) = check_single_target(target, event_tx, wake)
            && event_tx.send(ev).is_ok()
        {
            emitted = true;
        }
    }
    if emitted {
        wake.wake();
    }
}

/// Recarrega explicitamente do disco após clique em `Reload from Disk` no banner.
pub(super) fn handle_reload_with_diff(
    doc_id: DocumentId,
    path: &Path,
    snapshot: Option<BufferSnapshot>,
    force_reload: bool,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let ev = match compute_fingerprint_with_retry(path) {
        Ok(fp) => prepare_reload_event(
            doc_id,
            path,
            snapshot.as_ref(),
            fp,
            force_reload,
            event_tx,
            wake,
        ),
        Err(err) if is_not_found(&err) => Some(WorkerEvent::ExternalFileDeleted { doc_id }),
        Err(_) => None,
    };
    if let Some(event) = ev
        && event_tx.send(event).is_ok()
    {
        wake.wake();
    }
}

/// Gera diff unificado entre a cópia atual em disco e `local_snapshot` para `View Diff`.
pub(super) fn handle_compute_external_diff(
    doc_id: DocumentId,
    path: &Path,
    local_snapshot: &BufferSnapshot,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let title = format_compact!("[Diff: {file_name}]");

    let diff_text = build_unified_diff_text(path, file_name, local_snapshot);
    if event_tx
        .send(WorkerEvent::ExternalDiffReady {
            doc_id,
            title,
            diff_text,
        })
        .is_ok()
    {
        wake.wake();
    }
}

fn check_single_target(
    target: ExternalCheckTarget,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) -> Option<WorkerEvent> {
    let actual_fp = match compute_fingerprint_with_retry(&target.path) {
        Ok(fp) => fp,
        Err(err) if is_not_found(&err) => {
            return Some(WorkerEvent::ExternalFileDeleted {
                doc_id: target.doc_id,
            });
        }
        Err(_) => return None,
    };

    if target.expected_fingerprint == Some(actual_fp) {
        return None;
    }

    if target.is_dirty {
        return Some(WorkerEvent::ExternalFileConflict {
            doc_id: target.doc_id,
            fingerprint: Some(actual_fp),
        });
    }

    prepare_reload_event(
        target.doc_id,
        &target.path,
        target.clean_snapshot.as_ref(),
        actual_fp,
        false,
        event_tx,
        wake,
    )
}

fn prepare_reload_event(
    doc_id: DocumentId,
    path: &Path,
    snapshot_opt: Option<&BufferSnapshot>,
    actual_fp: FileFingerprint,
    force_reload: bool,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) -> Option<WorkerEvent> {
    if let Some(snap) = snapshot_opt
        && actual_fp.len <= TIER1_EXTERNAL_DIFF_MAX_BYTES as u64
        && let Ok(disk_text) = read_utf8_within_tier1_limits(path)
    {
        let edits = koda_plugin::compute_minimal_edits(snap, &disk_text);
        if edits.is_empty() && !force_reload {
            return Some(WorkerEvent::ExternalFileFingerprintSynced {
                doc_id,
                fingerprint: actual_fp,
            });
        }
        if let Ok(changeset) = koda_plugin::edits_to_changeset(snap.buffer().len(), &edits) {
            return Some(WorkerEvent::ExternalFileDiffReload {
                doc_id,
                expected_revision: snap.version(),
                changeset,
                fingerprint: actual_fp,
                line_ending: detect_line_ending_opt(&disk_text),
                force_clean_on_dirty: force_reload,
            });
        }
    }

    let notifier = make_indexing_notifier(event_tx.clone(), wake.clone());
    let buffer =
        TextBuffer::open_file_with_notifier(path, OpenConfig::default(), Some(notifier)).ok()?;
    Some(WorkerEvent::FileReloaded {
        doc_id,
        buffer,
        fingerprint: Some(actual_fp),
        force_reload,
    })
}

fn build_unified_diff_text(
    path: &Path,
    file_name: &str,
    local_snapshot: &BufferSnapshot,
) -> String {
    let local_len = local_snapshot.buffer().len();
    if local_len > TIER1_EXTERNAL_DIFF_MAX_BYTES {
        return format!(
            "--- a/{file_name} (on disk)\n+++ b/{file_name} (local buffer)\n\
             @@ Unified diff skipped: local buffer ({local_len} bytes) exceeds 4 MiB Tier-1 diff limit @@\n"
        );
    }

    let disk_text = match read_utf8_within_tier1_limits(path) {
        Ok(text) => text,
        Err(err) if is_not_found(&err) => {
            return format!(
                "--- a/{file_name} (deleted on disk)\n+++ b/{file_name} (local unsaved)\n\
                 @@ File no longer exists on disk ({local_len} bytes in local buffer) @@\n"
            );
        }
        Err(err) => {
            return format!(
                "--- a/{file_name} (on disk)\n+++ b/{file_name} (local unsaved)\n\
                 @@ Cannot compute line diff against disk copy: {err} @@\n"
            );
        }
    };

    let mut local_text = String::with_capacity(local_len);
    if let Ok(chunks) = local_snapshot
        .buffer()
        .try_chunks_in_range(koda_text::ByteOffset(0)..koda_text::ByteOffset(local_len))
    {
        for chunk in chunks.flatten() {
            local_text.push_str(chunk.as_str());
        }
    }

    let input = InternedInput::new(disk_text.as_str(), local_text.as_str());
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    let body = diff
        .unified_diff(
            &BasicLineDiffPrinter(&input.interner),
            UnifiedDiffConfig::default(),
            &input,
        )
        .to_string();

    if body.is_empty() {
        format!(
            "--- a/{file_name} (on disk)\n+++ b/{file_name} (local unsaved)\n\
             @@ Identical text content @@\n"
        )
    } else {
        format!("--- a/{file_name} (on disk)\n+++ b/{file_name} (local unsaved)\n{body}")
    }
}

fn read_utf8_within_tier1_limits(path: &Path) -> io::Result<String> {
    let mut file = open_sequential_with_retry(path)?;
    let meta = file.metadata()?;
    let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    if len > TIER1_EXTERNAL_DIFF_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "exceeds 4 MiB Tier-1 diff limit",
        ));
    }
    let mut bytes = Vec::with_capacity(len);
    file.read_to_end(&mut bytes)?;
    if bytes.len() > TIER1_EXTERNAL_DIFF_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "exceeds 4 MiB Tier-1 diff limit",
        ));
    }
    if exceeds_max_line_bytes(&bytes, TIER1_EXTERNAL_DIFF_MAX_LINE_BYTES) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "line exceeds 32 KiB Tier-1 diff limit",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "file is not valid UTF-8"))
}

fn exceeds_max_line_bytes(bytes: &[u8], limit: usize) -> bool {
    let mut start = 0usize;
    while let Some(rel) = memchr(b'\n', &bytes[start..]) {
        if rel > limit {
            return true;
        }
        start += rel + 1;
    }
    bytes.len().saturating_sub(start) > limit
}

fn detect_line_ending_opt(text: &str) -> Option<LineEnding> {
    let bytes = text.as_bytes();
    let sample_len = bytes.len().min(8 * 1024);
    let sample = &bytes[..sample_len];
    let pos = memchr(b'\n', sample)?;
    if pos > 0 && sample[pos - 1] == b'\r' {
        Some(LineEnding::CrLf)
    } else {
        Some(LineEnding::Lf)
    }
}

fn compute_fingerprint_with_retry(path: &Path) -> io::Result<FileFingerprint> {
    match compute_file_fingerprint(path) {
        Ok(fp) => Ok(fp),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            thread::sleep(Duration::from_millis(15));
            compute_file_fingerprint(path)
        }
        Err(err) => Err(err),
    }
}

fn open_sequential_with_retry(path: &Path) -> io::Result<File> {
    match open_file_sequential(path) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            thread::sleep(Duration::from_millis(15));
            open_file_sequential(path)
        }
        Err(err) => Err(err),
    }
}

fn is_not_found(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
}
