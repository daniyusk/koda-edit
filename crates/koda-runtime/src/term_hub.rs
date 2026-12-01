//! Orquestrador OS (`TermHub`) para sessões de terminal integrado com PTY nativo.
//!
//! Cada sessão ativa possui uma thread leitora OS estritamente bloqueante (buffer `64 KiB`,
//! `0%` CPU ociosa) alimentando um único coordenador VT que coalesca rajadas de até `6 ms`
//! e publica [`TermViewportSnapshot`]s imutáveis na thread principal via [`CoalescedWaker`].

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use koda_core::{
    ScreenCell, TermId, TermViewportSnapshot, TerminalCursorShape, TerminalMouseMode,
    TerminalPromptMark, TerminalPromptMarkKind, TerminalVisibleLink,
};
use koda_term::{
    CursorShape, MouseTrackingMode, PromptMark, PromptMarkKind, PtyConfig, PtyProcess, PtyReader,
    PtySession, PtyWriter, TermEngine, VteGridEngine,
};

use crate::CoalescedWaker;
use crate::workers::WorkerEvent;

/// Tamanho do buffer de leitura bloqueante no descritor do PTY (64 KiB).
const PTY_READ_BUF_BYTES: usize = 64 * 1024;

/// Janela máxima de coalescência de rajadas de saída do PTY (6 ms, dentro da faixa 4–8 ms).
const COALESCE_WINDOW: Duration = Duration::from_millis(6);

/// Teto de bytes acumulados numa rajada antes de liberar snapshot imediato para a UI.
const COALESCE_BURST_CAP_BYTES: usize = 128 * 1024;

/// Comandos aceitos pelo [`TermHub`].
#[derive(Debug)]
pub(crate) enum TermJob {
    Spawn {
        term_id: TermId,
        cols: u16,
        rows: u16,
        cwd: Option<PathBuf>,
        shell: Option<CompactString>,
        max_scrollback_bytes: usize,
    },
    Input {
        term_id: TermId,
        bytes: Vec<u8>,
    },
    Resize {
        term_id: TermId,
        cols: u16,
        rows: u16,
    },
    Scroll {
        term_id: TermId,
        scrollback_offset: usize,
    },
    Close {
        term_id: TermId,
    },
    PtyBytes {
        term_id: TermId,
        bytes: Vec<u8>,
    },
    PtyEof {
        term_id: TermId,
    },
    Shutdown,
}

/// Gerenciador de sessões PTY + emulador VT com coalescência e teardown determinístico (`RAII`).
#[derive(Debug)]
pub struct TermHub {
    tx: Option<Sender<TermJob>>,
    handle: Option<JoinHandle<()>>,
}

impl TermHub {
    /// Cria um [`TermHub`] conectado ao canal de eventos da UI e ao [`CoalescedWaker`].
    #[must_use]
    pub fn start(event_tx: Sender<WorkerEvent>, wake: CoalescedWaker) -> Self {
        let (tx, rx) = unbounded::<TermJob>();
        let self_tx = tx.clone();
        let handle = thread::Builder::new()
            .name("koda-term-hub".to_owned())
            .spawn(move || run_term_coordinator(rx, self_tx, event_tx, wake))
            .ok();
        Self {
            tx: Some(tx),
            handle,
        }
    }

    /// Inicia uma nova sessão PTY associada a `term_id`.
    pub fn spawn(
        &self,
        term_id: TermId,
        cols: u16,
        rows: u16,
        cwd: Option<PathBuf>,
        shell: Option<CompactString>,
        max_scrollback_bytes: usize,
    ) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(TermJob::Spawn {
                term_id,
                cols,
                rows,
                cwd,
                shell,
                max_scrollback_bytes,
            });
        }
    }

    /// Escreve `bytes` crus no PTY de `term_id`.
    pub fn write_input(&self, term_id: TermId, bytes: Vec<u8>) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(TermJob::Input { term_id, bytes });
        }
    }

    /// Redimensiona o PTY e o `TermGrid` de `term_id` para `(cols, rows)`.
    pub fn resize(&self, term_id: TermId, cols: u16, rows: u16) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(TermJob::Resize {
                term_id,
                cols,
                rows,
            });
        }
    }

    /// Ajusta o deslocamento de scrollback do snapshot de `term_id`.
    pub fn scroll(&self, term_id: TermId, scrollback_offset: usize) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(TermJob::Scroll {
                term_id,
                scrollback_offset,
            });
        }
    }

    /// Encerra a sessão `term_id`, matando o processo filho e ingressando a thread leitora.
    pub fn close(&self, term_id: TermId) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(TermJob::Close { term_id });
        }
    }

    /// Encerra todas as sessões PTY ativas e aguarda o término da thread coordenadora.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(TermJob::Shutdown);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TermHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct TermSessionEntry {
    term_id: TermId,
    engine: VteGridEngine,
    writer: Option<PtyWriter>,
    process: PtyProcess,
    reader_handle: Option<JoinHandle<()>>,
    scrollback_offset: usize,
    exited: Option<i32>,
    cells_scratch: Vec<ScreenCell>,
    overflow_scratch: Vec<u8>,
    links_scratch: Vec<(u16, u16, u16, String)>,
    resp_scratch: Vec<u8>,
}

impl TermSessionEntry {
    fn teardown(&mut self) {
        let _ = self.process.shutdown();
        self.writer.take();
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }
    }

    fn build_snapshot(&mut self) -> TermViewportSnapshot {
        let off = self.scrollback_offset.min(self.engine.scrollback_len());
        self.scrollback_offset = off;
        let cursor = self.engine.copy_viewport_into(
            off,
            &mut self.cells_scratch,
            &mut self.overflow_scratch,
        );
        self.engine
            .collect_visible_links_into(off, &mut self.links_scratch);
        let modes = self.engine.modes();

        let visible_links = self
            .links_scratch
            .drain(..)
            .map(|(row, start_col, end_col_excl, uri)| TerminalVisibleLink {
                row,
                start_col,
                end_col_excl,
                uri,
            })
            .collect();

        let prompt_marks = self
            .engine
            .prompt_marks()
            .iter()
            .map(convert_prompt_mark)
            .collect();

        TermViewportSnapshot {
            term_id: self.term_id,
            cols: cursor.cols,
            rows: cursor.rows,
            scrollback_len: self.engine.scrollback_len(),
            scrollback_offset: off,
            top_abs_line: self.engine.top_abs_line(off),
            cells: self.cells_scratch.clone(),
            overflow_arena: self.overflow_scratch.clone(),
            cursor_col: cursor.col,
            cursor_row: cursor.row,
            cursor_visible: cursor.visible,
            cursor_shape: convert_cursor_shape(cursor.shape),
            alt_screen: modes.alt_screen,
            mouse_mode: convert_mouse_mode(modes.mouse_mode),
            mouse_sgr: modes.mouse_sgr,
            bracketed_paste: modes.bracketed_paste,
            application_cursor: modes.application_cursor,
            kitty_flags: self.engine.kitty_flags(),
            cwd: self.engine.cwd().map(str::to_owned),
            title: self.engine.title().to_owned(),
            prompt_marks,
            visible_links,
            exited: self.exited,
        }
    }
}

static NEXT_HUB_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static ACTIVE_HUBS: std::sync::Mutex<Vec<(u64, Sender<TermJob>)>> =
    std::sync::Mutex::new(Vec::new());

/// Sinaliza em emergência o encerramento imediato de todos os grupos/Job Objects de PTYs ativos
/// antes de um `abort()` por pânico ou falha fatal.
pub(crate) fn emergency_kill_active_ptys() {
    if let Ok(mut guard) = ACTIVE_HUBS.try_lock() {
        for (_, tx) in guard.drain(..) {
            let _ = tx.send(TermJob::Shutdown);
        }
    }
}

pub(crate) fn run_term_coordinator(
    rx: Receiver<TermJob>,
    self_tx: Sender<TermJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
) {
    let hub_id = NEXT_HUB_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut guard) = ACTIVE_HUBS.lock() {
        guard.push((hub_id, self_tx.clone()));
    }
    let mut sessions: HashMap<TermId, TermSessionEntry> = HashMap::new();
    let mut dirty_terms: HashSet<TermId> = HashSet::new();
    let mut burst_started: Option<Instant> = None;
    let mut burst_bytes: usize = 0;

    loop {
        let msg = if dirty_terms.is_empty() {
            match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            }
        } else {
            let deadline = burst_started
                .map(|t| t + COALESCE_WINDOW)
                .unwrap_or_else(Instant::now);
            let now = Instant::now();
            if now >= deadline || burst_bytes >= COALESCE_BURST_CAP_BYTES {
                flush_dirty_terms(&mut sessions, &mut dirty_terms, &event_tx, &wake);
                burst_started = None;
                burst_bytes = 0;
                continue;
            }
            match rx.recv_timeout(deadline.saturating_duration_since(now)) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    flush_dirty_terms(&mut sessions, &mut dirty_terms, &event_tx, &wake);
                    burst_started = None;
                    burst_bytes = 0;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };

        match msg {
            TermJob::Shutdown => break,
            TermJob::Spawn {
                term_id,
                cols,
                rows,
                cwd,
                shell,
                max_scrollback_bytes,
            } => {
                if let Some(mut old) = sessions.remove(&term_id) {
                    old.teardown();
                }
                let program = shell
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from);
                let cfg = PtyConfig {
                    program,
                    args: Vec::new(),
                    cwd,
                    env: Vec::new(),
                    cols: cols.max(1),
                    rows: rows.max(1),
                };
                match PtySession::spawn(&cfg) {
                    Ok(session) => {
                        let (reader, writer, process) = session.split();
                        let reader_tx = self_tx.clone();
                        let reader_handle = thread::Builder::new()
                            .name(format!("koda-term-reader-{}", term_id.index()))
                            .spawn(move || run_pty_reader(term_id, reader, reader_tx))
                            .ok();
                        let mut entry = TermSessionEntry {
                            term_id,
                            engine: VteGridEngine::with_max_scrollback_bytes(
                                cols,
                                rows,
                                max_scrollback_bytes,
                            ),
                            writer: Some(writer),
                            process,
                            reader_handle,
                            scrollback_offset: 0,
                            exited: None,
                            cells_scratch: Vec::new(),
                            overflow_scratch: Vec::new(),
                            links_scratch: Vec::new(),
                            resp_scratch: Vec::new(),
                        };
                        let snapshot = entry.build_snapshot();
                        sessions.insert(term_id, entry);
                        let _ = event_tx.send(WorkerEvent::TermSnapshotUpdated { snapshot });
                        wake.wake();
                    }
                    Err(err) => {
                        let _ = event_tx.send(WorkerEvent::IoError {
                            operation: "term_spawn",
                            path: PathBuf::new(),
                            message: err.to_string(),
                        });
                        let _ = event_tx.send(WorkerEvent::TermExited {
                            term_id,
                            exit_code: Some(1),
                        });
                        wake.wake();
                    }
                }
            }
            TermJob::Input { term_id, bytes } => {
                if let Some(entry) = sessions.get_mut(&term_id)
                    && let Some(ref mut writer) = entry.writer
                {
                    let _ = writer.write_all(&bytes);
                    let _ = writer.flush();
                }
            }
            TermJob::Resize {
                term_id,
                cols,
                rows,
            } => {
                if let Some(entry) = sessions.get_mut(&term_id) {
                    entry.engine.resize(cols.max(1), rows.max(1));
                    let _ = entry.process.resize(cols.max(1), rows.max(1));
                    let snapshot = entry.build_snapshot();
                    dirty_terms.remove(&term_id);
                    let _ = event_tx.send(WorkerEvent::TermSnapshotUpdated { snapshot });
                    wake.wake();
                }
            }
            TermJob::Scroll {
                term_id,
                scrollback_offset,
            } => {
                if let Some(entry) = sessions.get_mut(&term_id) {
                    entry.scrollback_offset = scrollback_offset;
                    let snapshot = entry.build_snapshot();
                    dirty_terms.remove(&term_id);
                    let _ = event_tx.send(WorkerEvent::TermSnapshotUpdated { snapshot });
                    wake.wake();
                }
            }
            TermJob::Close { term_id } => {
                dirty_terms.remove(&term_id);
                if let Some(mut entry) = sessions.remove(&term_id) {
                    entry.teardown();
                }
            }
            TermJob::PtyBytes { term_id, bytes } => {
                if let Some(entry) = sessions.get_mut(&term_id) {
                    burst_bytes = burst_bytes.saturating_add(bytes.len());
                    if burst_started.is_none() {
                        burst_started = Some(Instant::now());
                    }
                    entry.engine.advance_bytes(&bytes);
                    entry.resp_scratch.clear();
                    entry.engine.drain_responses(&mut entry.resp_scratch);
                    if !entry.resp_scratch.is_empty()
                        && let Some(ref mut writer) = entry.writer
                    {
                        let _ = writer.write_all(&entry.resp_scratch);
                        let _ = writer.flush();
                    }
                    dirty_terms.insert(term_id);
                }
            }
            TermJob::PtyEof { term_id } => {
                if let Some(entry) = sessions.get_mut(&term_id) {
                    let exit_code = entry.process.try_wait().ok().flatten();
                    entry.exited = exit_code;
                    dirty_terms.remove(&term_id);
                    let snapshot = entry.build_snapshot();
                    let _ = event_tx.send(WorkerEvent::TermSnapshotUpdated { snapshot });
                    let _ = event_tx.send(WorkerEvent::TermExited { term_id, exit_code });
                    wake.wake();
                }
            }
        }
    }

    for (_, mut entry) in sessions {
        entry.teardown();
    }
    if let Ok(mut guard) = ACTIVE_HUBS.lock() {
        guard.retain(|(id, _)| *id != hub_id);
    }
}

fn flush_dirty_terms(
    sessions: &mut HashMap<TermId, TermSessionEntry>,
    dirty_terms: &mut HashSet<TermId>,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    if dirty_terms.is_empty() {
        return;
    }
    let mut emitted = false;
    for term_id in dirty_terms.drain() {
        if let Some(entry) = sessions.get_mut(&term_id) {
            let snapshot = entry.build_snapshot();
            if event_tx
                .send(WorkerEvent::TermSnapshotUpdated { snapshot })
                .is_ok()
            {
                emitted = true;
            }
        }
    }
    if emitted {
        wake.wake();
    }
}

fn run_pty_reader(term_id: TermId, mut reader: PtyReader, tx: Sender<TermJob>) {
    let mut buf = vec![0u8; PTY_READ_BUF_BYTES];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                let _ = tx.send(TermJob::PtyEof { term_id });
                break;
            }
            Ok(n) => {
                if tx
                    .send(TermJob::PtyBytes {
                        term_id,
                        bytes: buf[..n].to_vec(),
                    })
                    .is_err()
                {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = tx.send(TermJob::PtyEof { term_id });
                break;
            }
        }
    }
}

#[inline]
const fn convert_cursor_shape(shape: CursorShape) -> TerminalCursorShape {
    match shape {
        CursorShape::Block => TerminalCursorShape::Block,
        CursorShape::BlinkingBlock => TerminalCursorShape::BlinkingBlock,
        CursorShape::Underline => TerminalCursorShape::Underline,
        CursorShape::BlinkingUnderline => TerminalCursorShape::BlinkingUnderline,
        CursorShape::Bar => TerminalCursorShape::Bar,
        CursorShape::BlinkingBar => TerminalCursorShape::BlinkingBar,
    }
}

#[inline]
const fn convert_mouse_mode(mode: MouseTrackingMode) -> TerminalMouseMode {
    match mode {
        MouseTrackingMode::None => TerminalMouseMode::None,
        MouseTrackingMode::Normal => TerminalMouseMode::Normal,
        MouseTrackingMode::ButtonMotion => TerminalMouseMode::ButtonMotion,
        MouseTrackingMode::AnyMotion => TerminalMouseMode::AnyMotion,
    }
}

#[inline]
const fn convert_prompt_mark(mark: &PromptMark) -> TerminalPromptMark {
    let kind = match mark.kind {
        PromptMarkKind::PromptStart => TerminalPromptMarkKind::PromptStart,
        PromptMarkKind::InputStart => TerminalPromptMarkKind::InputStart,
        PromptMarkKind::ExecutionStart => TerminalPromptMarkKind::ExecutionStart,
        PromptMarkKind::CommandFinished { exit_code } => {
            TerminalPromptMarkKind::CommandFinished { exit_code }
        }
    };
    TerminalPromptMark {
        abs_line: mark.abs_line,
        col: mark.col,
        kind,
        is_secondary: mark.is_secondary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WakeSignal;
    use koda_core::ArenaKey;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    struct DummyWake(Arc<AtomicUsize>);
    impl WakeSignal for DummyWake {
        fn signal(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn term_hub_spawns_echo_coalesces_snapshot_and_tears_down() {
        let count = Arc::new(AtomicUsize::new(0));
        let wake = CoalescedWaker::new(Arc::new(DummyWake(count)));
        let (tx, rx) = unbounded::<WorkerEvent>();
        let mut hub = TermHub::start(tx, wake);

        let tid = TermId::from_parts(1, core::num::NonZeroU32::MIN);
        hub.spawn(tid, 80, 24, None, None, 1024 * 1024);

        #[cfg(windows)]
        hub.write_input(tid, b"echo KODA_RUNTIME_TERM_OK\r\nexit\r\n".to_vec());
        #[cfg(unix)]
        hub.write_input(tid, b"echo KODA_RUNTIME_TERM_OK\nexit\n".to_vec());

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut saw_marker = false;
        let mut line_buf = String::new();
        while Instant::now() < deadline {
            if let Ok(WorkerEvent::TermSnapshotUpdated { snapshot }) =
                rx.recv_timeout(Duration::from_millis(100))
            {
                for r in 0..snapshot.rows {
                    snapshot.row_text_into(r, &mut line_buf);
                    if line_buf.contains("KODA_RUNTIME_TERM_OK") {
                        saw_marker = true;
                    }
                }
                if saw_marker {
                    break;
                }
            }
        }
        assert!(saw_marker, "deve capturar saída do shell no TermHub");
        hub.close(tid);
        hub.shutdown();
    }
}
