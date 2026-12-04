//! Estágio 2 da busca global: travessia paralela `WalkParallel` e leitura sequencial de `64 KiB`/thread sem `mmap`.

use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use ignore::{WalkBuilder, WalkState};
use koda_core::{SearchBatchMatch, SearchFileBatch, SearchFileFlags, WorkspaceSearchRequest};

use crate::CoalescedWaker;

use super::super::fingerprint::{compute_file_fingerprint_from_file, open_file_sequential};
use super::super::protocol::WorkerEvent;
use super::matcher::{
    CompiledMatcher, GlobFilter, OpenCanonicalSet, build_clamped_match_preview, compute_rel_path,
    floor_utf8_boundary, format_display_path, trim_line_eol,
};

const DISK_READ_BUF_BYTES: usize = 64 * 1024;
const BINARY_CHECK_PREFIX_BYTES: usize = 8 * 1024;
const BATCH_FLUSH_INTERVAL: Duration = Duration::from_millis(16);
const BATCH_FLUSH_MATCHES: usize = 512;

struct BatchCoordinator {
    search_gen: u64,
    pending_files: Vec<SearchFileBatch>,
    pending_matches: usize,
    last_flush: Instant,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
}

impl BatchCoordinator {
    fn new(search_gen: u64, event_tx: Sender<WorkerEvent>, wake: CoalescedWaker) -> Self {
        Self {
            search_gen,
            pending_files: Vec::new(),
            pending_matches: 0,
            last_flush: Instant::now(),
            event_tx,
            wake,
        }
    }

    fn push_and_maybe_flush(&mut self, batch: SearchFileBatch, truncated: bool) {
        self.pending_matches += batch.matches.len();
        self.pending_files.push(batch);
        if self.pending_matches >= BATCH_FLUSH_MATCHES
            || self.last_flush.elapsed() >= BATCH_FLUSH_INTERVAL
        {
            self.flush_now(truncated);
        }
    }

    fn flush_now(&mut self, truncated: bool) {
        if self.pending_files.is_empty() {
            return;
        }
        let files = core::mem::take(&mut self.pending_files);
        self.pending_matches = 0;
        self.last_flush = Instant::now();
        let _ = self.event_tx.send(WorkerEvent::WorkspaceSearchBatch {
            search_gen: self.search_gen,
            files,
            truncated,
        });
        self.wake.wake();
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_disk_parallel_stage(
    root: &Path,
    req: &WorkspaceSearchRequest,
    matcher: &CompiledMatcher,
    glob: &GlobFilter,
    open_set: &OpenCanonicalSet,
    total_matches: &Arc<AtomicUsize>,
    truncated_flag: &Arc<AtomicBool>,
    active_gen: &Arc<AtomicU64>,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let threads = thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(2);
    let shared = Arc::new(Mutex::new(BatchCoordinator::new(
        req.search_gen,
        event_tx.clone(),
        wake.clone(),
    )));

    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .follow_links(false)
        .threads(threads)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            entry.file_name().to_str() != Some(".git")
        });

    let root_owned = root.to_path_buf();
    let max_file_bytes = req.max_file_bytes as u64;
    let max_matches = req.max_matches;
    let search_gen = req.search_gen;

    builder.build_parallel().run(|| {
        let mut read_buf = vec![0u8; DISK_READ_BUF_BYTES];
        let mut line_hits: Vec<(usize, usize)> = Vec::with_capacity(16);
        let root_ref = root_owned.clone();
        let matcher_ref = matcher.clone();
        let shared_ref = Arc::clone(&shared);

        Box::new(move |entry_res| {
            if active_gen.load(Ordering::Relaxed) != search_gen
                || truncated_flag.load(Ordering::Relaxed)
            {
                return WalkState::Quit;
            }

            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            let is_symlink = entry.path_is_symlink();
            let ft_ok = entry
                .file_type()
                .is_some_and(|ft| ft.is_file() || (ft.is_symlink() && entry.path().is_file()));
            if !ft_ok {
                return WalkState::Continue;
            }

            let path = entry.path();
            let rel = compute_rel_path(path, Some(&root_ref));
            if !glob.matches(rel, path) {
                return WalkState::Continue;
            }

            let dev_ino = super::super::file_tree_worker::file_identity(path).map(|(d, i)| {
                let mut bytes = [0u8; 16];
                bytes[..8].copy_from_slice(&i.to_le_bytes());
                (d, bytes)
            });
            if open_set.contains_path(path, dev_ino) {
                return WalkState::Continue;
            }

            let Ok(file) = open_file_sequential(path) else {
                return WalkState::Continue;
            };
            let Ok(meta) = file.metadata() else {
                return WalkState::Continue;
            };
            if meta.len() == 0 || meta.len() > max_file_bytes {
                return WalkState::Continue;
            }

            let Some(batch) = scan_disk_file_sequential(
                path,
                Some(&root_ref),
                &file,
                &meta,
                is_symlink,
                &matcher_ref,
                &mut read_buf,
                &mut line_hits,
                total_matches,
                truncated_flag,
                max_matches,
                active_gen,
                search_gen,
            ) else {
                if truncated_flag.load(Ordering::Relaxed)
                    || active_gen.load(Ordering::Relaxed) != search_gen
                {
                    return WalkState::Quit;
                }
                return WalkState::Continue;
            };

            let truncated_now = truncated_flag.load(Ordering::Acquire);
            if let Ok(mut coord) = shared_ref.lock() {
                coord.push_and_maybe_flush(batch, truncated_now);
            }
            if truncated_now {
                WalkState::Quit
            } else {
                WalkState::Continue
            }
        })
    });

    if active_gen.load(Ordering::Acquire) == search_gen
        && let Ok(mut coord) = shared.lock()
    {
        coord.flush_now(truncated_flag.load(Ordering::Acquire));
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_disk_file_sequential(
    path: &Path,
    workspace_root: Option<&Path>,
    mut file: &fs::File,
    meta: &fs::Metadata,
    is_symlink: bool,
    matcher: &CompiledMatcher,
    buf: &mut [u8],
    line_hits: &mut Vec<(usize, usize)>,
    total_matches: &AtomicUsize,
    truncated_flag: &AtomicBool,
    max_matches: usize,
    active_gen: &AtomicU64,
    search_gen: u64,
) -> Option<SearchFileBatch> {
    let mut carry = 0usize;
    let mut chunk_base_offset = 0u64;
    let mut line_number = 1u32;
    let mut first_chunk = true;
    let mut crlf_count = 0usize;
    let mut lf_count = 0usize;
    let mut file_matches = Vec::new();
    let mut hit_cap = false;
    let mut min_next_byte_offset = 0u64;

    loop {
        if active_gen.load(Ordering::Relaxed) != search_gen {
            return None;
        }
        if carry == buf.len() {
            // Linha única >= 64 KiB sem `\n`: mantém pequena sobreposição UTF-8 para não perder matches na emenda.
            let step = buf.len() - 512;
            let valid_step = floor_utf8_boundary(buf, step).max(1);
            collect_segment_matches(
                &buf[..valid_step],
                chunk_base_offset,
                &mut line_number,
                matcher,
                line_hits,
                total_matches,
                truncated_flag,
                max_matches,
                &mut file_matches,
                &mut crlf_count,
                &mut lf_count,
                &mut hit_cap,
                min_next_byte_offset,
            );
            let emitted_end = chunk_base_offset + valid_step as u64;
            min_next_byte_offset = emitted_end;
            let resume_at = floor_utf8_boundary(buf, valid_step.saturating_sub(256));
            buf.copy_within(resume_at..carry, 0);
            chunk_base_offset += resume_at as u64;
            carry -= resume_at;
            if hit_cap {
                break;
            }
        }

        let n = file.read(&mut buf[carry..]).ok()?;
        let total = carry + n;
        let eof = n == 0;

        if first_chunk {
            first_chunk = false;
            if memchr::memchr(0, &buf[..total.min(BINARY_CHECK_PREFIX_BYTES)]).is_some() {
                return None;
            }
        }
        if total == 0 {
            break;
        }

        let process_end = if eof {
            total
        } else if let Some(last_nl) = memchr::memrchr(b'\n', &buf[..total]) {
            last_nl + 1
        } else {
            carry = total;
            continue;
        };

        collect_segment_matches(
            &buf[..process_end],
            chunk_base_offset,
            &mut line_number,
            matcher,
            line_hits,
            total_matches,
            truncated_flag,
            max_matches,
            &mut file_matches,
            &mut crlf_count,
            &mut lf_count,
            &mut hit_cap,
            min_next_byte_offset,
        );
        min_next_byte_offset = 0;

        let rem = total - process_end;
        buf.copy_within(process_end..total, 0);
        chunk_base_offset += process_end as u64;
        carry = rem;

        if eof || hit_cap {
            break;
        }
    }

    if file_matches.is_empty() {
        return None;
    }

    let fingerprint = compute_file_fingerprint_from_file(file, meta, is_symlink).ok();
    let (full_path, display_prefix_len) = format_display_path(path, workspace_root);
    let mut flags = SearchFileFlags::EXPANDED;
    if is_symlink {
        flags.insert(SearchFileFlags::SYMLINK);
    }
    if crlf_count > lf_count {
        flags.insert(SearchFileFlags::LINE_ENDING_CRLF);
    }
    if hit_cap {
        flags.insert(SearchFileFlags::TRUNCATED);
    }

    Some(SearchFileBatch {
        full_path,
        display_prefix_len,
        doc_id: None,
        expected_rev: 0,
        fingerprint,
        flags,
        matches: file_matches,
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_segment_matches(
    segment: &[u8],
    segment_base_offset: u64,
    line_number: &mut u32,
    matcher: &CompiledMatcher,
    line_hits: &mut Vec<(usize, usize)>,
    total_matches: &AtomicUsize,
    truncated_flag: &AtomicBool,
    max_matches: usize,
    out_matches: &mut Vec<SearchBatchMatch>,
    crlf_count: &mut usize,
    lf_count: &mut usize,
    hit_cap: &mut bool,
    min_byte_offset: u64,
) {
    let mut line_start = 0usize;
    while line_start < segment.len() {
        let rel_nl = memchr::memchr(b'\n', &segment[line_start..]);
        let (line_with_eol, next_start, has_nl) = match rel_nl {
            Some(off) => {
                let end = line_start + off + 1;
                (&segment[line_start..end], end, true)
            }
            None => (&segment[line_start..], segment.len(), false),
        };

        if has_nl {
            if line_with_eol.ends_with(b"\r\n") {
                *crlf_count += 1;
            } else {
                *lf_count += 1;
            }
        }
        let line_clean = trim_line_eol(line_with_eol);
        matcher.find_all_in_line(line_clean, line_hits);

        for &(m_start, m_end) in line_hits.iter() {
            let abs_start = segment_base_offset + (line_start + m_start) as u64;
            let abs_end = segment_base_offset + (line_start + m_end) as u64;
            if min_byte_offset > 0 && abs_end <= min_byte_offset {
                continue;
            }
            if !try_reserve_match_slot(total_matches, max_matches) {
                truncated_flag.store(true, Ordering::Release);
                *hit_cap = true;
                return;
            }
            let (preview, pm_start, pm_len) =
                build_clamped_match_preview(line_clean, m_start, m_end);
            out_matches.push(SearchBatchMatch {
                byte_start: abs_start,
                match_len: (m_end - m_start) as u32,
                line_number: *line_number,
                preview,
                preview_match_start: pm_start,
                preview_match_len: pm_len,
            });
        }

        if has_nl {
            *line_number = line_number.saturating_add(1);
        }
        line_start = next_start;
    }
}

#[inline]
fn try_reserve_match_slot(total: &AtomicUsize, max_matches: usize) -> bool {
    let mut current = total.load(Ordering::Relaxed);
    loop {
        if current >= max_matches {
            return false;
        }
        match total.compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::MAX_WORKSPACE_SEARCH_PREVIEW_BYTES;
    use std::io::Write as _;

    #[test]
    fn sequential_64kib_scanner_finds_match_across_chunk_seam_without_duplicates() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("koda_seam_scan_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("single_line.txt");
        {
            let mut f = fs::File::create(&file_path).unwrap();
            let step = DISK_READ_BUF_BYTES - 512;
            let pre_overlap = "x".repeat(step - 100);
            let gap = "z".repeat(100 - 11 - 5);
            write!(f, "{pre_overlap}NEEDLE_SEAM{gap}NEEDLE_SEAM").unwrap();
            write!(f, "{}", "y".repeat(2048)).unwrap();
        }

        let file = open_file_sequential(&file_path).unwrap();
        let meta = file.metadata().unwrap();
        let matcher = CompiledMatcher::compile("NEEDLE_SEAM", true, false).unwrap();
        let mut read_buf = vec![0u8; DISK_READ_BUF_BYTES];
        let mut hits = Vec::new();
        let total = AtomicUsize::new(0);
        let trunc = AtomicBool::new(false);
        let gen_arc = AtomicU64::new(1);

        let batch = scan_disk_file_sequential(
            &file_path,
            Some(&dir),
            &file,
            &meta,
            false,
            &matcher,
            &mut read_buf,
            &mut hits,
            &total,
            &trunc,
            100,
            &gen_arc,
            1,
        )
        .expect("deve encontrar match na emenda");

        assert_eq!(
            batch.matches.len(),
            2,
            "match pré-emenda sem duplicata + match na emenda"
        );
        assert_eq!(batch.matches[0].line_number, 1);
        assert_eq!(batch.matches[1].line_number, 1);
        assert!(batch.matches[1].preview.len() <= MAX_WORKSPACE_SEARCH_PREVIEW_BYTES);
        assert!(batch.matches[1].preview.contains("NEEDLE_SEAM"));

        let _ = fs::remove_dir_all(&dir);
    }
}
