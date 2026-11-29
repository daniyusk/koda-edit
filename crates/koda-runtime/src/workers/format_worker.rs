//! Worker OS dedicado (`koda-format-worker`) para execução fora da thread principal
//! de formatters CLI via `koda_plugin::run_cli_formatter`, com cancelamento imediato
//! (`AtomicBool`) matando todo o grupo de processos quando o documento muda ou expira.

use core::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender};
use koda_core::{DocumentId, FormatTrigger};
use koda_plugin::{
    FormatError, FormatRunOptions, FormatterSpec, MAX_FORMATTER_STDERR_BYTES, WorkspaceTrustState,
    run_cli_formatter,
};
use koda_text::BufferSnapshot;

use crate::CoalescedWaker;
use crate::workers::WorkerEvent;

/// Parâmetros completos de uma tarefa de formatação CLI (alocados em `Box` para manter `FormatJob` enxuto).
#[derive(Debug)]
pub(super) struct FormatRunTask {
    pub doc_id: DocumentId,
    pub expected_rev: u64,
    pub spec: Box<FormatterSpec>,
    pub file_path: Option<PathBuf>,
    pub workspace_root: PathBuf,
    pub trust_state: WorkspaceTrustState,
    pub snapshot: BufferSnapshot,
    pub range: Option<Range<usize>>,
    pub trigger: FormatTrigger,
    pub max_output_bytes: usize,
    pub timeout_ms: u64,
    pub tab_size: u8,
    pub insert_spaces: bool,
    pub cancel: Arc<AtomicBool>,
}

/// Trabalho enfileirado no `koda-format-worker`.
#[derive(Debug)]
pub(super) enum FormatJob {
    /// Executa `spec` sobre `snapshot` sob timeout rígido e cancelamento por `cancel`.
    Run(Box<FormatRunTask>),
    Shutdown,
}

/// Loop principal do `koda-format-worker`.
pub(super) fn run_format_worker(
    rx: Receiver<FormatJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
) {
    while let Ok(job) = rx.recv() {
        match job {
            FormatJob::Shutdown => break,
            FormatJob::Run(task) => {
                let FormatRunTask {
                    doc_id,
                    expected_rev,
                    spec,
                    file_path,
                    workspace_root,
                    trust_state,
                    snapshot,
                    range,
                    trigger,
                    max_output_bytes,
                    timeout_ms,
                    tab_size,
                    insert_spaces,
                    cancel,
                } = *task;
                if cancel.load(Ordering::Relaxed) {
                    continue;
                }
                let opts = FormatRunOptions {
                    timeout: Duration::from_millis(timeout_ms.max(1)),
                    max_output_bytes,
                    max_stderr_bytes: MAX_FORMATTER_STDERR_BYTES,
                    cancel: Arc::clone(&cancel),
                };

                let ev = match run_cli_formatter(
                    &spec,
                    &snapshot,
                    file_path.as_deref(),
                    Some(workspace_root.as_path()),
                    trust_state,
                    range.clone(),
                    &opts,
                ) {
                    Ok(outcome) => {
                        let changeset = (!outcome.is_noop()).then_some(outcome.changeset);
                        WorkerEvent::FormatCompleted {
                            doc_id,
                            expected_rev,
                            trigger,
                            changeset,
                            status_message: None,
                            error: None,
                        }
                    }
                    Err(FormatError::Cancelled) => {
                        // Cancelado por edição concorrente ou fechamento; não sobrescreve status.
                        if trigger == FormatTrigger::OnSave {
                            WorkerEvent::FormatCompleted {
                                doc_id,
                                expected_rev,
                                trigger,
                                changeset: None,
                                status_message: None,
                                error: None,
                            }
                        } else {
                            continue;
                        }
                    }
                    Err(FormatError::NotFound(_)) => WorkerEvent::FormatFallbackToLsp {
                        doc_id,
                        expected_rev,
                        range,
                        trigger,
                        tab_size,
                        insert_spaces,
                        missing_cli: CompactString::new(spec.command.to_string_lossy()),
                    },
                    Err(err) => WorkerEvent::FormatCompleted {
                        doc_id,
                        expected_rev,
                        trigger,
                        changeset: None,
                        status_message: None,
                        error: Some(CompactString::new(err.to_string())),
                    },
                };

                let _ = event_tx.send(ev);
                wake.wake();
            }
        }
    }
}
