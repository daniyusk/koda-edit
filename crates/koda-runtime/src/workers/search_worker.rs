//! Worker dedicado de busca e `Replace All` streaming cancelável via `AtomicU64`.
//!
//! # Invariante 4 da Fase 3
//! - Buscas sobre arquivos Tier 2 (> 64 MiB) contornam integralmente o
//!   `LruPageCache` do viewport usando o anel privado `4 × 64 KiB` do `koda-text`.
//! - `Replace All` executa em passagem única atômica via `ChangeSet` quando cabe
//!   no orçamento de materialização em RAM, ou redireciona automaticamente para
//!   streaming em arquivo temporário + reabertura Tier 2 (`stream_replace_all_to_writer`).

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender};
use koda_core::DocumentId;
use koda_text::{
    BufferSnapshot, ByteOffset, MatchSpan, OpenConfig, SearchCancel, SearchOptions, SearchQuery,
    TempFileGuard, TextBuffer, build_replace_all_changeset, stream_replace_all_to_writer,
};

/// Sequenciador atômico para nomes únicos de arquivos temporários com `create_new(true)`.
static REPLACE_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

use crate::CoalescedWaker;
use crate::workers::WorkerEvent;
use crate::workers::io_worker::make_indexing_notifier;

/// Tamanho da janela de streaming para envio progressivo de matches em arquivos grandes (16 MiB).
const STREAM_SEARCH_WINDOW_BYTES: usize = 16 * 1024 * 1024;

/// Trabalho submetido à thread dedicada `koda-search-worker`.
#[derive(Debug)]
pub enum SearchJob {
    /// Busca streaming cancelável sobre um [`BufferSnapshot`].
    Search {
        generation: u64,
        doc_id: DocumentId,
        snapshot: BufferSnapshot,
        pattern: String,
        case_sensitive: bool,
        use_regex: bool,
        max_matches: usize,
    },
    /// `Replace All` atômico via `ChangeSet` ou streaming em arquivo temporário Tier 2.
    ReplaceAll {
        generation: u64,
        doc_id: DocumentId,
        doc_rev: u64,
        snapshot: BufferSnapshot,
        pattern: String,
        replacement: String,
        case_sensitive: bool,
        use_regex: bool,
        ram_budget_bytes: usize,
    },
}

/// Loop principal da thread dedicada `koda-search-worker`.
pub fn run_search_worker(
    rx: Receiver<SearchJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    active_gen: Arc<AtomicU64>,
) {
    while let Ok(job) = rx.recv() {
        match job {
            SearchJob::Search {
                generation,
                doc_id,
                snapshot,
                pattern,
                case_sensitive,
                use_regex,
                max_matches,
            } => {
                if active_gen.load(Ordering::Relaxed) != generation {
                    continue;
                }
                execute_streaming_search(
                    generation,
                    doc_id,
                    &snapshot,
                    &pattern,
                    case_sensitive,
                    use_regex,
                    max_matches,
                    &active_gen,
                    &event_tx,
                    &wake,
                );
            }
            SearchJob::ReplaceAll {
                generation,
                doc_id,
                doc_rev,
                snapshot,
                pattern,
                replacement,
                case_sensitive,
                use_regex,
                ram_budget_bytes,
            } => {
                if active_gen.load(Ordering::Relaxed) != generation {
                    continue;
                }
                execute_replace_all(
                    generation,
                    doc_id,
                    doc_rev,
                    &snapshot,
                    &pattern,
                    &replacement,
                    case_sensitive,
                    use_regex,
                    ram_budget_bytes,
                    &active_gen,
                    &event_tx,
                    &wake,
                );
            }
        }
    }
}

fn compile_query(
    pattern: &str,
    case_sensitive: bool,
    use_regex: bool,
) -> Result<SearchQuery, String> {
    if use_regex {
        SearchQuery::regex(pattern, case_sensitive).map_err(|e| e.to_string())
    } else if case_sensitive {
        Ok(SearchQuery::literal(pattern))
    } else {
        Ok(SearchQuery::literal_case_insensitive(pattern))
    }
}

#[expect(clippy::too_many_arguments)]
fn execute_streaming_search(
    generation: u64,
    doc_id: DocumentId,
    snapshot: &BufferSnapshot,
    pattern: &str,
    case_sensitive: bool,
    use_regex: bool,
    max_matches: usize,
    active_gen: &AtomicU64,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let query = match compile_query(pattern, case_sensitive, use_regex) {
        Ok(q) => q,
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::SearchResults {
                generation,
                doc_id,
                matches: Vec::new(),
                replace_existing: true,
                total_matches: 0,
                truncated: false,
                finished: true,
                error: Some(CompactString::new(err)),
            });
            wake.wake();
            return;
        }
    };

    let cancel = SearchCancel::Generation {
        counter: active_gen,
        expected: generation,
    };
    let buf = snapshot.buffer();
    let doc_len = buf.len();

    // Para documentos <= 16 MiB ou regex (onde lookaround/multiline pode cruzar blocos),
    // executa varredura direta cancelável em passagem única.
    if doc_len <= STREAM_SEARCH_WINDOW_BYTES || query.is_regex() {
        match query.search_snapshot(
            snapshot,
            SearchOptions::with_max_matches(max_matches),
            cancel,
        ) {
            Ok(outcome) => {
                if outcome.cancelled {
                    return;
                }
                let total = outcome.matches.len();
                let _ = event_tx.send(WorkerEvent::SearchResults {
                    generation,
                    doc_id,
                    matches: outcome.matches,
                    replace_existing: true,
                    total_matches: total,
                    truncated: outcome.truncated,
                    finished: true,
                    error: None,
                });
                wake.wake();
            }
            Err(err) => {
                let _ = event_tx.send(WorkerEvent::SearchResults {
                    generation,
                    doc_id,
                    matches: Vec::new(),
                    replace_existing: true,
                    total_matches: 0,
                    truncated: false,
                    finished: true,
                    error: Some(CompactString::new(err.to_string())),
                });
                wake.wake();
            }
        }
        return;
    }

    // Streaming progressivo em janelas de 16 MiB para arquivos gigantes (ex.: 500+ MiB Tier 2),
    // com overlap de `pattern.len() - 1` para nunca perder ocorrências em fronteiras.
    let overlap = pattern.len().saturating_sub(1);
    let mut pos = 0usize;
    let mut min_next_start = 0usize;
    let mut total_collected = 0usize;
    let mut first_batch = true;
    let mut truncated = false;

    while pos < doc_len {
        if cancel.is_cancelled() {
            return;
        }
        let remaining_cap = max_matches.saturating_sub(total_collected);
        if remaining_cap == 0 {
            truncated = true;
            break;
        }

        let raw_end = pos.saturating_add(STREAM_SEARCH_WINDOW_BYTES).min(doc_len);
        let win_end = buf
            .try_ceil_char_boundary(ByteOffset(raw_end))
            .unwrap_or(ByteOffset(doc_len))
            .0;
        let raw_start = pos.saturating_sub(overlap);
        let win_start = buf
            .try_floor_char_boundary(ByteOffset(raw_start))
            .unwrap_or(ByteOffset(0))
            .0;

        match query.search_range(
            buf,
            ByteOffset(win_start)..ByteOffset(win_end),
            SearchOptions::with_max_matches(remaining_cap.saturating_add(16)),
            cancel,
        ) {
            Ok(outcome) => {
                if outcome.cancelled {
                    return;
                }
                let mut batch: Vec<MatchSpan> = Vec::with_capacity(outcome.matches.len());
                for m in outcome.matches {
                    if m.start_byte < min_next_start {
                        continue;
                    }
                    if total_collected >= max_matches {
                        truncated = true;
                        break;
                    }
                    batch.push(m);
                    total_collected += 1;
                    min_next_start = m.end_byte;
                }
                if outcome.truncated {
                    truncated = true;
                }
                let finished = win_end >= doc_len || truncated;
                if !batch.is_empty() || finished || first_batch {
                    let _ = event_tx.send(WorkerEvent::SearchResults {
                        generation,
                        doc_id,
                        matches: batch,
                        replace_existing: first_batch,
                        total_matches: total_collected,
                        truncated,
                        finished,
                        error: None,
                    });
                    wake.wake();
                    first_batch = false;
                }
                if finished {
                    return;
                }
                pos = win_end;
            }
            Err(err) => {
                let _ = event_tx.send(WorkerEvent::SearchResults {
                    generation,
                    doc_id,
                    matches: Vec::new(),
                    replace_existing: true,
                    total_matches: 0,
                    truncated: false,
                    finished: true,
                    error: Some(CompactString::new(err.to_string())),
                });
                wake.wake();
                return;
            }
        }
    }

    let _ = event_tx.send(WorkerEvent::SearchResults {
        generation,
        doc_id,
        matches: Vec::new(),
        replace_existing: first_batch,
        total_matches: total_collected,
        truncated,
        finished: true,
        error: None,
    });
    wake.wake();
}

#[expect(clippy::too_many_arguments)]
fn execute_replace_all(
    generation: u64,
    doc_id: DocumentId,
    doc_rev: u64,
    snapshot: &BufferSnapshot,
    pattern: &str,
    replacement: &str,
    case_sensitive: bool,
    use_regex: bool,
    ram_budget_bytes: usize,
    active_gen: &AtomicU64,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let query = match compile_query(pattern, case_sensitive, use_regex) {
        Ok(q) => q,
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::SearchResults {
                generation,
                doc_id,
                matches: Vec::new(),
                replace_existing: true,
                total_matches: 0,
                truncated: false,
                finished: true,
                error: Some(CompactString::new(err)),
            });
            wake.wake();
            return;
        }
    };

    let cancel = SearchCancel::Generation {
        counter: active_gen,
        expected: generation,
    };
    let buf = snapshot.buffer();
    let (_, file_pieces) = buf.tier_counts();
    let is_tier2 = file_pieces > 0;

    // Decide entre caminho rápido atômico (`ChangeSet` em RAM) e fallback streaming em disco.
    let should_stream_to_disk = if is_tier2 {
        // Faz sonda limitada para decidir sem materializar milhões de operações em RAM.
        let probe_limit = (ram_budget_bytes / 1024).clamp(1024, 32_768);
        match query.search_snapshot(
            snapshot,
            SearchOptions::with_max_matches(probe_limit),
            cancel,
        ) {
            Ok(probe) => {
                if probe.cancelled {
                    return;
                }
                probe.truncated
            }
            Err(err) => {
                report_replace_error(generation, doc_id, err.to_string(), event_tx, wake);
                return;
            }
        }
    } else {
        false
    };

    if !should_stream_to_disk {
        match build_replace_all_changeset(buf, &query, replacement, cancel) {
            Ok(build) => {
                if build.cancelled {
                    return;
                }
                let est_touched = snapshot.estimate_tier2_touched_bytes(&build.changeset);
                if !is_tier2 || est_touched <= ram_budget_bytes {
                    let _ = event_tx.send(WorkerEvent::ReplaceAllReady {
                        generation,
                        doc_id,
                        doc_rev,
                        changeset: build.changeset,
                        replacement_count: build.replacement_count,
                    });
                    wake.wake();
                    return;
                }
                // Excedeu orçamento de materialização Tier 2 em RAM -> cai para streaming em disco.
            }
            Err(err) => {
                report_replace_error(generation, doc_id, err.to_string(), event_tx, wake);
                return;
            }
        }
    }

    // Fallback streaming em arquivo temporário + reabertura Tier 2 (memória O(1), bypass LRU).
    let (file, temp_guard) = match create_replace_temp_file(generation) {
        Ok(pair) => pair,
        Err(err) => {
            report_replace_error(
                generation,
                doc_id,
                format!("falha ao criar arquivo temporário de Replace All: {err}"),
                event_tx,
                wake,
            );
            return;
        }
    };
    let stream_result = (|| -> Result<usize, String> {
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let outcome = stream_replace_all_to_writer(buf, &query, replacement, &mut writer, cancel)
            .map_err(|e| e.to_string())?;
        if outcome.cancelled {
            return Ok(usize::MAX);
        }
        writer
            .flush()
            .map_err(|e| format!("falha ao gravar arquivo temporário: {e}"))?;
        let file = writer
            .into_inner()
            .map_err(|e| format!("falha ao finalizar escrita temporária: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("falha ao sincronizar arquivo temporário: {e}"))?;
        // Fecha o handle de escrita antes da reabertura (obrigatório no Windows).
        drop(file);
        Ok(outcome.replacement_count)
    })();

    match stream_result {
        Ok(usize::MAX) => {
            // `temp_guard` apaga automaticamente o arquivo ao sair de escopo.
            drop(temp_guard);
        }
        Ok(replacement_count) => match TextBuffer::open_temp_file_with_notifier(
            temp_guard,
            OpenConfig::default(),
            Some(make_indexing_notifier(event_tx.clone(), wake.clone())),
        ) {
            Ok(new_buffer) => {
                let _ = event_tx.send(WorkerEvent::ReplaceAllStreamed {
                    generation,
                    doc_id,
                    doc_rev,
                    buffer: new_buffer,
                    replacement_count,
                });
                wake.wake();
            }
            Err(err) => {
                report_replace_error(
                    generation,
                    doc_id,
                    format!("falha ao reabrir arquivo Tier 2: {err}"),
                    event_tx,
                    wake,
                );
            }
        },
        Err(msg) => {
            drop(temp_guard);
            report_replace_error(generation, doc_id, msg, event_tx, wake);
        }
    }
}

fn create_replace_temp_file(generation: u64) -> io::Result<(File, TempFileGuard)> {
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..128 {
        let seq = REPLACE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("koda_replace_{pid}_{generation}_{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, TempFileGuard::new(candidate))),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "não foi possível criar arquivo temporário exclusivo para Replace All",
    ))
}

fn report_replace_error(
    generation: u64,
    doc_id: DocumentId,
    message: String,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let _ = event_tx.send(WorkerEvent::SearchResults {
        generation,
        doc_id,
        matches: Vec::new(),
        replace_existing: true,
        total_matches: 0,
        truncated: false,
        finished: true,
        error: Some(CompactString::new(message)),
    });
    wake.wake();
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::{Arena, Document};
    use koda_text::{MemoryReader, OpenConfig, PositionalReader};

    #[test]
    fn tier2_replace_all_over_ram_budget_streams_to_temp_file_and_reopens() {
        // Cria buffer Tier 2 sintético de 512 KiB (8 peças de 64 KiB).
        let line = "alpha-0123456789-beta-0123456789-gamma-0123456789-delta-0123456\n"; // 64 B
        let text = line.repeat(8 * 1024); // 512 KiB
        let reader = Arc::new(MemoryReader::from_str(&text));
        let cfg = OpenConfig::default()
            .with_tier2_threshold(128 * 1024)
            .with_sync_prefix_bytes(64 * 1024);
        let mut buf =
            TextBuffer::open_reader(reader as Arc<dyn PositionalReader>, cfg).expect("open tier2");
        buf.wait_for_indexing().expect("index");

        let mut arena: Arena<DocumentId, Document> = Arena::new();
        let doc_id = arena.insert_with(|id| Document::from_buffer(id, buf, None));
        let snapshot = arena.get(doc_id).expect("doc").snapshot();

        let (tx, rx) = crossbeam_channel::unbounded();
        let wake = CoalescedWaker::for_test(Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let active_gen = Arc::new(AtomicU64::new(7));

        // Orçamento de 64 KiB < 512 KiB tocados -> força fallback streaming em disco.
        execute_replace_all(
            7,
            doc_id,
            0,
            &snapshot,
            "alpha",
            "OMEGA",
            true,
            false,
            64 * 1024,
            &active_gen,
            &tx,
            &wake,
        );

        let ev = rx.try_recv().expect("event");
        match ev {
            WorkerEvent::ReplaceAllStreamed {
                generation,
                buffer,
                replacement_count,
                ..
            } => {
                assert_eq!(generation, 7);
                assert_eq!(replacement_count, 8 * 1024);
                assert!(buffer.to_string().starts_with("OMEGA-0123456789-beta"));
                drop(buffer);
            }
            other => panic!("esperado ReplaceAllStreamed, recebido {other:?}"),
        }
    }
}
