//! Motor paralelo híbrido de busca global (`BufferSnapshot` vivo + disco sequencial sem `mmap`).
//!
//! - **Estágio 1 (`< 1 ms`):** varre snapshots CoW dos documentos abertos (`koda-text::search` com
//!   bypass do LRU em Tier 2), emite imediatamente o primeiro lote e popula `open_canonical_set`.
//! - **Estágio 2 (Disco Paralelo):** usa `ignore::WalkParallel` limitado a `2..=8` threads,
//!   pulando arquivos em `open_canonical_set`, arquivos `> max_file_bytes` (`4 MiB` padrão) e
//!   binários (`memchr(0)` nos primeiros `8 KiB`), lendo em buffer reutilizável de `64 KiB`/thread.

mod disk_scan;
mod matcher;

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crossbeam_channel::{Receiver, Sender};
use koda_core::{
    LiveSearchBuffer, MAX_WORKSPACE_SEARCH_PREVIEW_BYTES, SearchBatchMatch, SearchFileBatch,
    SearchFileFlags, WorkspaceSearchRequest,
};
use koda_text::{ByteOffset, SearchCancel, SearchOptions, SearchQuery};

use crate::CoalescedWaker;

use super::fingerprint::canonical_open_key;
use super::protocol::WorkerEvent;
use disk_scan::run_disk_parallel_stage;
use matcher::{
    CompiledMatcher, GlobFilter, OpenCanonicalSet, build_clamped_match_preview, compute_rel_path,
    format_display_path, trim_line_eol,
};

/// Mensagem recebida pelo coordinator da busca global.
#[derive(Debug)]
pub(in crate::workers) enum WorkspaceSearchJob {
    Search(Box<WorkspaceSearchRequest>),
    Shutdown,
}

/// Loop principal do coordinator da busca paralela no workspace.
pub(in crate::workers) fn run_workspace_search_worker(
    rx: Receiver<WorkspaceSearchJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    active_gen: Arc<AtomicU64>,
) {
    while let Ok(first) = rx.recv() {
        let mut latest_req = match first {
            WorkspaceSearchJob::Search(req) => req,
            WorkspaceSearchJob::Shutdown => break,
        };
        let mut should_shutdown = false;
        while let Ok(next) = rx.try_recv() {
            match next {
                WorkspaceSearchJob::Search(req) => latest_req = req,
                WorkspaceSearchJob::Shutdown => {
                    should_shutdown = true;
                    break;
                }
            }
        }
        if should_shutdown {
            break;
        }
        if active_gen.load(Ordering::Acquire) != latest_req.search_gen {
            continue;
        }
        execute_workspace_search(*latest_req, &active_gen, &event_tx, &wake);
    }
}

pub(crate) fn execute_workspace_search(
    req: WorkspaceSearchRequest,
    active_gen: &Arc<AtomicU64>,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    if req.query.is_empty() || active_gen.load(Ordering::Acquire) != req.search_gen {
        let _ = event_tx.send(WorkerEvent::WorkspaceSearchFinished {
            search_gen: req.search_gen,
            truncated: false,
            regex_error: None,
        });
        wake.wake();
        return;
    }

    let glob_filter = match GlobFilter::compile(&req.include_glob, &req.exclude_glob) {
        Ok(f) => f,
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::WorkspaceSearchFinished {
                search_gen: req.search_gen,
                truncated: false,
                regex_error: Some(err),
            });
            wake.wake();
            return;
        }
    };

    let disk_matcher = match CompiledMatcher::compile(&req.query, req.case_sensitive, req.use_regex)
    {
        Ok(m) => m,
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::WorkspaceSearchFinished {
                search_gen: req.search_gen,
                truncated: false,
                regex_error: Some(err),
            });
            wake.wake();
            return;
        }
    };

    let live_query = if req.use_regex {
        match SearchQuery::regex(req.query.clone(), req.case_sensitive) {
            Ok(q) => q,
            Err(err) => {
                let _ = event_tx.send(WorkerEvent::WorkspaceSearchFinished {
                    search_gen: req.search_gen,
                    truncated: false,
                    regex_error: Some(err.to_string()),
                });
                wake.wake();
                return;
            }
        }
    } else if req.case_sensitive {
        SearchQuery::literal(req.query.clone())
    } else {
        SearchQuery::literal_case_insensitive(req.query.clone())
    };

    let total_matches = Arc::new(AtomicUsize::new(0));
    let truncated_flag = Arc::new(AtomicBool::new(false));
    let mut open_set = OpenCanonicalSet {
        paths: HashSet::with_capacity(req.live_buffers.len()),
        dev_inos: HashSet::with_capacity(req.live_buffers.len()),
    };

    // === ESTÁGIO 1 (< 1 ms): Buffers vivos em memória / Tier 2 bypass ===
    let mut stage1_batches = Vec::new();
    for live in &req.live_buffers {
        if active_gen.load(Ordering::Relaxed) != req.search_gen {
            return;
        }
        if let Some(ref p) = live.path {
            let key = canonical_open_key(p);
            open_set.paths.insert(key.path_norm);
            if let Some(di) = key.dev_ino {
                open_set.dev_inos.insert(di);
            }
        }
        if !live_matches_globs(live, req.workspace_root.as_deref(), &glob_filter) {
            continue;
        }
        let cur_total = total_matches.load(Ordering::Relaxed);
        if cur_total >= req.max_matches {
            truncated_flag.store(true, Ordering::Release);
            break;
        }
        let remaining = req.max_matches - cur_total;
        if let Some(batch) = scan_live_buffer(
            live,
            req.workspace_root.as_deref(),
            &live_query,
            remaining,
            active_gen,
            req.search_gen,
        ) {
            let new_count = total_matches.fetch_add(batch.matches.len(), Ordering::Relaxed)
                + batch.matches.len();
            if new_count >= req.max_matches || batch.flags.contains(SearchFileFlags::TRUNCATED) {
                truncated_flag.store(true, Ordering::Release);
            }
            stage1_batches.push(batch);
        }
    }

    if !stage1_batches.is_empty() && active_gen.load(Ordering::Acquire) == req.search_gen {
        let _ = event_tx.send(WorkerEvent::WorkspaceSearchBatch {
            search_gen: req.search_gen,
            files: stage1_batches,
            truncated: truncated_flag.load(Ordering::Acquire),
        });
        wake.wake();
    }

    // === ESTÁGIO 2: Disco paralelo sem mmap (`WalkParallel`, 2..=8 threads) ===
    if let Some(ref root) = req.workspace_root
        && root.exists()
        && !truncated_flag.load(Ordering::Acquire)
        && active_gen.load(Ordering::Acquire) == req.search_gen
    {
        run_disk_parallel_stage(
            root,
            &req,
            &disk_matcher,
            &glob_filter,
            &open_set,
            &total_matches,
            &truncated_flag,
            active_gen,
            event_tx,
            wake,
        );
    }

    if active_gen.load(Ordering::Acquire) == req.search_gen {
        let _ = event_tx.send(WorkerEvent::WorkspaceSearchFinished {
            search_gen: req.search_gen,
            truncated: truncated_flag.load(Ordering::Acquire),
            regex_error: None,
        });
        wake.wake();
    }
}

fn live_matches_globs(
    live: &LiveSearchBuffer,
    workspace_root: Option<&Path>,
    glob: &GlobFilter,
) -> bool {
    match live.path.as_deref() {
        Some(full) => {
            let rel = compute_rel_path(full, workspace_root);
            glob.matches(rel, full)
        }
        None => !glob
            .exclude
            .as_ref()
            .is_some_and(|exc| exc.is_match(live.display_name.as_str())),
    }
}

fn scan_live_buffer(
    live: &LiveSearchBuffer,
    workspace_root: Option<&Path>,
    query: &SearchQuery,
    budget: usize,
    active_gen: &Arc<AtomicU64>,
    expected_gen: u64,
) -> Option<SearchFileBatch> {
    let outcome = query
        .search_snapshot(
            &live.snapshot,
            SearchOptions {
                max_matches: Some(budget.max(1)),
            },
            SearchCancel::Generation {
                counter: active_gen,
                expected: expected_gen,
            },
        )
        .ok()?;
    if outcome.matches.is_empty() {
        return None;
    }

    let buf = live.snapshot.buffer();
    let mut matches = Vec::with_capacity(outcome.matches.len());
    let mut tmp = String::with_capacity(256);
    let mut crlf_votes = 0isize;

    for span in outcome.matches {
        if active_gen.load(Ordering::Relaxed) != expected_gen {
            return None;
        }
        let line_idx = buf.try_byte_to_point(ByteOffset(span.start_byte)).ok()?.row;
        let line_range = buf.try_line_byte_range(line_idx).ok()?;
        // Proteção contra linhas minificadas gigantes: recorta apenas janela local ±160 B.
        let win_lo = line_range.start.0.max(
            span.start_byte
                .saturating_sub(MAX_WORKSPACE_SEARCH_PREVIEW_BYTES),
        );
        let win_hi = line_range.end.0.min(
            span.end_byte
                .saturating_add(MAX_WORKSPACE_SEARCH_PREVIEW_BYTES),
        );
        let floor_lo = buf
            .try_floor_char_boundary(ByteOffset(win_lo))
            .unwrap_or(line_range.start);
        let floor_hi = buf
            .try_floor_char_boundary(ByteOffset(win_hi))
            .unwrap_or(line_range.end);

        tmp.clear();
        for chunk in buf.chunks_in_range(floor_lo..floor_hi) {
            tmp.push_str(chunk);
        }
        if tmp.ends_with("\r\n") {
            crlf_votes += 1;
        } else if tmp.ends_with('\n') {
            crlf_votes -= 1;
        }
        let trimmed = trim_line_eol(tmp.as_bytes());
        let rel_start = span
            .start_byte
            .saturating_sub(floor_lo.0)
            .min(trimmed.len());
        let rel_end = span.end_byte.saturating_sub(floor_lo.0).min(trimmed.len());
        let (preview, pm_start, pm_len) = build_clamped_match_preview(trimmed, rel_start, rel_end);

        matches.push(SearchBatchMatch {
            byte_start: span.start_byte as u64,
            match_len: span.len() as u32,
            line_number: line_idx.saturating_add(1),
            preview,
            preview_match_start: pm_start,
            preview_match_len: pm_len,
        });
    }

    let (full_path, display_prefix_len, untitled) = match live.path.as_deref() {
        Some(p) => {
            let (full, prefix) = format_display_path(p, workspace_root);
            (full, prefix, false)
        }
        None => (live.display_name.to_string(), 0, true),
    };

    let mut flags = SearchFileFlags::EXPANDED | SearchFileFlags::OPEN_BUFFER;
    if live.is_dirty {
        flags.insert(SearchFileFlags::DIRTY_BUFFER);
    }
    if untitled {
        flags.insert(SearchFileFlags::UNTITLED);
    }
    if outcome.truncated {
        flags.insert(SearchFileFlags::TRUNCATED);
    }
    if crlf_votes > 0 {
        flags.insert(SearchFileFlags::LINE_ENDING_CRLF);
    }

    Some(SearchFileBatch {
        full_path,
        display_prefix_len,
        doc_id: Some(live.doc_id),
        expected_rev: live.expected_rev,
        fingerprint: None,
        flags,
        matches,
    })
}
