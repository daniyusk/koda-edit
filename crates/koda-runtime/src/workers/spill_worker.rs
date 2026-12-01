//! Worker assíncrono dedicado ao transbordo AEAD (`BackingStore`) de revisões
//! frias do `History` e promoção Tier 2 cifrada de buffers `[untitled] > 64 MiB`.

use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender};
use koda_core::DocumentId;
use koda_text::{BackingStore, BufferSnapshot, ChangeSet, RevisionId};

use crate::CoalescedWaker;

use super::WorkerEvent;

/// Trabalho submetido ao worker dedicado de spill (`koda-spill-worker`).
#[derive(Debug)]
pub(crate) enum SpillJob {
    /// Transborda payloads pesados de uma revisão fria do `History` para o `BackingStore`.
    SpillHistoryRevision {
        doc_id: DocumentId,
        rev_id: RevisionId,
        spill_epoch: u64,
        changes: ChangeSet,
        inverse: ChangeSet,
    },
    /// Promove um buffer `[untitled] > 64 MiB` para armazenamento Tier 2 cifrado.
    PromoteUntitled {
        doc_id: DocumentId,
        doc_rev: u64,
        snapshot: BufferSnapshot,
    },
    /// Encerra o loop do worker ordenadamente.
    Shutdown,
}

/// Loop principal do `koda-spill-worker` com inicialização preguiçosa do `BackingStore`.
pub(crate) fn run_spill_worker(
    rx: Receiver<SpillJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
) {
    let mut store: Option<Arc<BackingStore>> = None;

    while let Ok(job) = rx.recv() {
        match job {
            SpillJob::Shutdown => break,
            SpillJob::SpillHistoryRevision {
                doc_id,
                rev_id,
                spill_epoch,
                changes,
                inverse,
            } => {
                let backing = match ensure_backing_store(&mut store) {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = event_tx.send(WorkerEvent::HistorySpillFailed {
                            doc_id,
                            rev_id: Some(rev_id),
                            message: err.to_string(),
                        });
                        wake.wake();
                        continue;
                    }
                };

                match (
                    changes.spill_to_store(&backing),
                    inverse.spill_to_store(&backing),
                ) {
                    (Ok(spilled_changes), Ok(spilled_inverse)) => {
                        let _ = event_tx.send(WorkerEvent::HistoryRevisionSpilled {
                            doc_id,
                            rev_id,
                            spill_epoch,
                            changes: spilled_changes,
                            inverse: spilled_inverse,
                        });
                    }
                    (Err(err), _) | (_, Err(err)) => {
                        let _ = event_tx.send(WorkerEvent::HistorySpillFailed {
                            doc_id,
                            rev_id: Some(rev_id),
                            message: err.to_string(),
                        });
                    }
                }
                wake.wake();
            }
            SpillJob::PromoteUntitled {
                doc_id,
                doc_rev,
                snapshot,
            } => {
                let backing = match ensure_backing_store(&mut store) {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = event_tx.send(WorkerEvent::HistorySpillFailed {
                            doc_id,
                            rev_id: None,
                            message: err.to_string(),
                        });
                        wake.wake();
                        continue;
                    }
                };

                match snapshot.buffer().promote_to_spill(&backing) {
                    Ok(promoted) => {
                        let _ = event_tx.send(WorkerEvent::UntitledPromoted {
                            doc_id,
                            doc_rev,
                            buffer: promoted,
                        });
                    }
                    Err(err) => {
                        let _ = event_tx.send(WorkerEvent::HistorySpillFailed {
                            doc_id,
                            rev_id: None,
                            message: err.to_string(),
                        });
                    }
                }
                wake.wake();
            }
        }
    }
}

fn ensure_backing_store(slot: &mut Option<Arc<BackingStore>>) -> std::io::Result<Arc<BackingStore>> {
    if let Some(ref store) = *slot {
        return Ok(Arc::clone(store));
    }
    let created = Arc::new(BackingStore::new()?);
    *slot = Some(Arc::clone(&created));
    Ok(created)
}

/// Promove diretamente um [`TextBuffer`] para Tier 2 cifrado sobre `store`
/// (utilitário reutilizado em testes e caminhos síncronos auxiliares).
#[cfg(test)]
pub(crate) fn promote_buffer_sync(
    buffer: &koda_text::TextBuffer,
    store: &Arc<BackingStore>,
) -> std::io::Result<koda_text::TextBuffer> {
    buffer.promote_to_spill(store)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use koda_core::{Document, EditorCore, InputEvent};
    use koda_text::{
        ByteOffset, MonospaceMeasurer, SelectionSet, SpillState, TIER2_THRESHOLD_BYTES, TextBuffer,
        Transaction,
    };

    use super::*;
    use crate::workers::{WorkerHub, WorkerJob};
    use crate::{CoalescedWaker, WakeSignal};

    struct CounterSignal(Arc<AtomicUsize>);
    impl WakeSignal for CounterSignal {
        fn signal(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn recv_matching_event<T>(
        hub: &WorkerHub,
        timeout: Duration,
        mut map_fn: impl FnMut(WorkerEvent) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(ev) = hub.try_recv()
                && let Some(val) = map_fn(ev)
            {
                return val;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timeout aguardando WorkerEvent do spill_worker");
    }

    #[test]
    fn spill_worker_offloads_cold_undo_and_promotes_over_tier2_threshold_untitled() {
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake = CoalescedWaker::new(Arc::new(CounterSignal(wake_count)));
        let hub = WorkerHub::start(wake);
        // Lazy spawn: no startup permanece apenas 3 threads.
        assert_eq!(hub.spawned_thread_count(), 3);

        // 1. Cria documento `[untitled]` acima de `TIER2_THRESHOLD_BYTES` (+2 MiB).
        let line = "untitled_buffer_tier2_promotion_line_0123456789abcdef0123456789\n";
        let target_bytes = TIER2_THRESHOLD_BYTES + 2 * 1024 * 1024;
        let big = line.repeat(target_bytes / line.len() + 1);
        let big_len = big.len();
        assert!(big_len > TIER2_THRESHOLD_BYTES);

        let mut core = EditorCore::new();
        let measurer = MonospaceMeasurer::new(8.0, 4);
        let doc_id = core.workspace().active_document_id().expect("active doc");

        // Insere o payload acima do limiar Tier 2 no buffer ativo `[untitled]`.
        let effects = core.dispatch(InputEvent::Paste(big.into()), &measurer);
        let promote_effect = effects
            .into_iter()
            .find_map(|e| match e {
                koda_core::CoreEffect::Runtime(
                    koda_core::RuntimeEffect::PromoteUntitledBuffer {
                        doc_id,
                        doc_rev,
                        snapshot,
                    },
                ) => Some((doc_id, doc_rev, snapshot)),
                _ => None,
            })
            .expect("deve emitir PromoteUntitledBuffer ao ultrapassar TIER2_THRESHOLD_BYTES");

        // Mantém cursor no meio do texto e faz uma edição concorrente antes da promoção terminar!
        let _ = core.dispatch(InputEvent::Paste("CONCURRENT".into()), &measurer);
        let expected_len_after_concurrent = big_len + "CONCURRENT".len();
        let active_view_id = core.workspace().active_view_id().expect("view_id");
        let expected_cursor = core
            .workspace()
            .view(active_view_id)
            .expect("view")
            .selections
            .primary()
            .head;

        hub.submit(WorkerJob::PromoteUntitledBuffer {
            doc_id: promote_effect.0,
            doc_rev: promote_effect.1,
            snapshot: promote_effect.2,
        });

        let promoted_ev = recv_matching_event(&hub, Duration::from_secs(30), |ev| match ev {
            WorkerEvent::UntitledPromoted {
                doc_id,
                doc_rev,
                buffer,
            } => Some((doc_id, doc_rev, buffer)),
            _ => None,
        });

        let _ = core.dispatch(
            InputEvent::UntitledPromoted {
                doc_id: promoted_ev.0,
                doc_rev: promoted_ev.1,
                buffer: promoted_ev.2,
            },
            &measurer,
        );

        let doc = core.workspace().document(doc_id).expect("doc");
        assert!(doc.path().is_none(), "permanece [untitled]");
        assert_eq!(doc.buffer().len(), expected_len_after_concurrent);
        assert!(
            doc.buffer().summary().inline_bytes <= 4096,
            "apenas a janela da edição concorrente permanece inline: {} B",
            doc.buffer().summary().inline_bytes
        );
        let (_, file_pieces) = doc.buffer().tier_counts();
        let min_expected_pieces = (target_bytes / (64 * 1024)).saturating_sub(4);
        assert!(
            file_pieces >= min_expected_pieces,
            "conteúdo promovido para FilePieces cifrados: esperadas >= {min_expected_pieces}, obtidas {file_pieces}"
        );
        assert_eq!(
            core.workspace()
                .view(active_view_id)
                .expect("view")
                .selections
                .primary()
                .head,
            expected_cursor
        );

        // 2. Testa offload de revisão fria no History via spill_worker.
        let del_text = "x".repeat(128 * 1024);
        let mut doc2 = Document::from_text(doc_id, &del_text, None);
        let mut sel2 = SelectionSet::single(koda_text::SelectionRange::new(
            ByteOffset::ZERO,
            ByteOffset(del_text.len()),
        ));
        let tx = Transaction::replace_selection(doc2.buffer(), &sel2, "z").expect("tx");
        doc2.apply_transaction(tx, &mut sel2).expect("apply");
        doc2.set_history_memory_budget_bytes(1024);
        let jobs = doc2.take_pending_history_spill_jobs(4);
        assert_eq!(jobs.len(), 1);
        let j = &jobs[0];
        hub.submit(WorkerJob::SpillHistoryRevision {
            doc_id,
            rev_id: j.rev_id,
            spill_epoch: j.spill_epoch,
            changes: j.changes.clone(),
            inverse: j.inverse.clone(),
        });
        let spilled = recv_matching_event(&hub, Duration::from_secs(10), |ev| match ev {
            WorkerEvent::HistoryRevisionSpilled {
                doc_id,
                rev_id,
                spill_epoch,
                changes,
                inverse,
            } => Some((doc_id, rev_id, spill_epoch, changes, inverse)),
            _ => None,
        });
        assert!(doc2.apply_spilled_history_revision(
            spilled.1,
            spilled.2,
            spilled.3,
            spilled.4
        ));
        assert_eq!(
            doc2.history()
                .revision(spilled.1)
                .expect("rev")
                .spill_state(),
            SpillState::Spilled
        );
        doc2.undo(&mut sel2).expect("undo").expect("some");
        assert_eq!(doc2.buffer().to_string(), del_text);
        let (_, pieces_after_undo) = doc2.buffer().tier_counts();
        assert!(pieces_after_undo > 0);
    }

    #[test]
    fn promote_buffer_sync_roundtrip_works() {
        let store = Arc::new(BackingStore::new().expect("BackingStore::new"));
        let buf = TextBuffer::from_str(&"hello spill\n".repeat(1000));
        let promoted = promote_buffer_sync(&buf, &store).expect("promote");
        assert_eq!(promoted, buf);
        assert_eq!(promoted.summary().inline_bytes, 0);
    }
}
