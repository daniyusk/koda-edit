//! Pool enxuto de workers OS (`std::thread` + `crossbeam-channel`, zero runtime async).
//!
//! Responsável por executar efeitos colaterais de disco fora da thread principal:
//! - Abertura de arquivos (Tier 1 e Tier 2) com monitoramento progressivo de
//!   indexação em background notificando a UI via [`WakeHandle`].
//! - Salvamento atômico em streaming a partir de [`BufferSnapshot`] (`Arc` CoW)
//!   para arquivo temporário no mesmo diretório + `sync_all` + `rename`.
//! - Monitoramento de alterações externas via `notify` vigiando estritamente o
//!   **diretório pai** (Invariante 6 da Fase 2) com debounce de 400 ms e
//!   exclusão de `.git`, `target` e `node_modules`.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender, unbounded};
use koda_core::DocumentId;
use koda_text::{BufferSnapshot, TextBuffer};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::dirty::WakeHandle;

/// Quantidade de threads dedicadas a I/O de abertura e salvamento.
const IO_WORKER_COUNT: usize = 2;

/// Janela de *debounce* para eventos externos do sistema de arquivos (300–500 ms).
const WATCHER_DEBOUNCE: Duration = Duration::from_millis(400);

/// Janela de supressão após salvamento atômico próprio para não disparar falso reload.
const SELF_SAVE_SUPPRESS_WINDOW: Duration = Duration::from_millis(1200);

/// Intervalo de verificação da thread leve de acompanhamento de indexação Tier 2.
const INDEX_PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Diretórios ruidosos ignorados pelo watcher do diretório pai.
const IGNORED_PATH_COMPONENTS: &[&str] = &[".git", "target", "node_modules"];

/// Trabalho submetido pela thread principal ao [`WorkerPool`].
#[derive(Debug)]
pub enum WorkerJob {
    /// Abre um arquivo em disco (Tier 1 ou Tier 2) via `TextBuffer::open_file`.
    OpenFile {
        /// Caminho do arquivo a ser aberto.
        path: PathBuf,
    },
    /// Recarrega um documento já aberto após modificação externa confirmada.
    ReloadFile {
        /// Documento destino.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
    },
    /// Grava atomicamente em streaming um [`BufferSnapshot`] imutável.
    SaveSnapshot {
        /// Documento de origem.
        doc_id: DocumentId,
        /// Caminho de destino.
        path: PathBuf,
        /// Snapshot CoW (`Arc`) capturado em `O(1)` na thread principal.
        snapshot: BufferSnapshot,
        /// Revisão monotônica associada ao snapshot.
        rev: u64,
    },
    /// Registra o diretório pai de um documento no watcher `notify`.
    WatchParentDir {
        /// Documento monitorado.
        doc_id: DocumentId,
        /// Diretório pai vigiado (`RecursiveMode::NonRecursive`).
        parent_dir: PathBuf,
        /// Nome do arquivo filtrado dentro de `parent_dir`.
        file_name: CompactString,
    },
}

/// Evento assíncrono produzido pelos workers e drenado na thread principal.
#[derive(Debug)]
pub enum WorkerEvent {
    /// Arquivo aberto com sucesso (pronto para exibição imediata; Tier 2 pode continuar indexando).
    FileLoaded {
        /// Caminho do arquivo aberto.
        path: PathBuf,
        /// Buffer carregado (Tier 1 ou Tier 2).
        buffer: TextBuffer,
    },
    /// Recarregamento externo concluído com sucesso.
    FileReloaded {
        /// Documento atualizado.
        doc_id: DocumentId,
        /// Novo conteúdo carregado do disco.
        buffer: TextBuffer,
    },
    /// Progresso incremental ou conclusão da indexação Tier 2 em background.
    IndexingUpdated,
    /// Salvamento atômico em streaming concluído com sucesso.
    SaveCompleted {
        /// Documento salvo.
        doc_id: DocumentId,
        /// Revisão persistida em disco.
        rev: u64,
    },
    /// Alteração externa confirmada após debounce no diretório pai.
    ExternalFileChanged {
        /// Documento potencialmente alterado externamente.
        doc_id: DocumentId,
        /// Caminho completo do arquivo alterado.
        path: PathBuf,
    },
    /// Erro de I/O ou watcher reportado de forma segura sem `panic`.
    IoError {
        /// Operação que falhou (`"open"`, `"reload"`, `"save"`, `"watch"`).
        operation: &'static str,
        /// Caminho relacionado ao erro.
        path: PathBuf,
        /// Mensagem descritiva do erro.
        message: String,
    },
}

enum WatcherCmd {
    Watch {
        doc_id: DocumentId,
        parent_dir: PathBuf,
        file_name: CompactString,
    },
    Shutdown,
}

/// Mapa compartilhado de salvamentos próprios recentes para supressão de eco no watcher.
type SelfSaveMap = Arc<Mutex<HashMap<PathBuf, Instant>>>;

/// Pool síncrono de workers OS com encerramento limpo (`RAII`).
#[derive(Debug)]
pub struct WorkerPool {
    io_tx: Option<Sender<WorkerJob>>,
    watch_tx: Option<Sender<WatcherCmd>>,
    event_rx: Receiver<WorkerEvent>,
    io_threads: Vec<JoinHandle<()>>,
    watcher_thread: Option<JoinHandle<()>>,
    self_saves: SelfSaveMap,
}

impl WorkerPool {
    /// Inicia o pool enxuto de workers OS conectado ao [`WakeHandle`] da UI.
    pub fn start(wake: WakeHandle) -> Self {
        let (io_tx, io_rx) = unbounded::<WorkerJob>();
        let (watch_tx, watch_rx) = unbounded::<WatcherCmd>();
        let (event_tx, event_rx) = unbounded::<WorkerEvent>();
        let self_saves: SelfSaveMap = Arc::new(Mutex::new(HashMap::new()));

        let mut io_threads = Vec::with_capacity(IO_WORKER_COUNT);
        for idx in 0..IO_WORKER_COUNT {
            let rx = io_rx.clone();
            let tx = event_tx.clone();
            let wake_clone = wake.clone();
            let saves_clone = Arc::clone(&self_saves);
            let spawn = thread::Builder::new()
                .name(format!("koda-io-worker-{idx}"))
                .spawn(move || run_io_worker(rx, tx, wake_clone, saves_clone));
            if let Ok(handle) = spawn {
                io_threads.push(handle);
            }
        }

        let watch_event_tx = event_tx.clone();
        let watch_wake = wake;
        let watch_saves = Arc::clone(&self_saves);
        let watcher_thread = thread::Builder::new()
            .name("koda-fs-watcher".to_owned())
            .spawn(move || run_watcher_thread(watch_rx, watch_event_tx, watch_wake, watch_saves))
            .ok();

        Self {
            io_tx: Some(io_tx),
            watch_tx: Some(watch_tx),
            event_rx,
            io_threads,
            watcher_thread,
            self_saves,
        }
    }

    /// Submete um [`WorkerJob`] para execução fora da thread principal.
    pub fn submit(&self, job: WorkerJob) {
        match job {
            WorkerJob::WatchParentDir {
                doc_id,
                parent_dir,
                file_name,
            } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::Watch {
                        doc_id,
                        parent_dir,
                        file_name,
                    });
                }
            }
            other => {
                if let Some(ref tx) = self.io_tx {
                    let _ = tx.send(other);
                }
            }
        }
    }

    /// Drena todos os [`WorkerEvent`]s disponíveis sem bloquear a thread principal.
    #[inline]
    pub fn try_recv(&self) -> Option<WorkerEvent> {
        self.event_rx.try_recv().ok()
    }

    /// Encerra canais, derruba o watcher `notify` e aguarda todas as threads OS.
    pub fn shutdown(&mut self) {
        self.io_tx.take();
        if let Some(tx) = self.watch_tx.take() {
            let _ = tx.send(WatcherCmd::Shutdown);
        }
        for handle in self.io_threads.drain(..) {
            let _ = handle.join();
        }
        if let Some(handle) = self.watcher_thread.take() {
            let _ = handle.join();
        }
        if let Ok(mut map) = self.self_saves.lock() {
            map.clear();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_io_worker(
    rx: Receiver<WorkerJob>,
    event_tx: Sender<WorkerEvent>,
    wake: WakeHandle,
    self_saves: SelfSaveMap,
) {
    while let Ok(job) = rx.recv() {
        match job {
            WorkerJob::OpenFile { path } => {
                handle_open_file(path, None, &event_tx, &wake);
            }
            WorkerJob::ReloadFile { doc_id, path } => {
                handle_open_file(path, Some(doc_id), &event_tx, &wake);
            }
            WorkerJob::SaveSnapshot {
                doc_id,
                path,
                snapshot,
                rev,
            } => {
                record_self_save(&self_saves, &path);
                match snapshot.buffer().save_to_file(&path) {
                    Ok(()) => {
                        record_self_save(&self_saves, &path);
                        let _ = event_tx.send(WorkerEvent::SaveCompleted { doc_id, rev });
                    }
                    Err(err) => {
                        let _ = event_tx.send(WorkerEvent::IoError {
                            operation: "save",
                            path,
                            message: err.to_string(),
                        });
                    }
                }
                wake.wake();
            }
            WorkerJob::WatchParentDir { .. } => {}
        }
    }
}

fn handle_open_file(
    path: PathBuf,
    reload_doc: Option<DocumentId>,
    event_tx: &Sender<WorkerEvent>,
    wake: &WakeHandle,
) {
    match TextBuffer::open_file(&path) {
        Ok(buffer) => {
            let monitor_buf = buffer
                .indexing_progress()
                .is_some_and(|p| !p.is_complete)
                .then(|| buffer.clone());

            let event = match reload_doc {
                Some(doc_id) => WorkerEvent::FileReloaded { doc_id, buffer },
                None => WorkerEvent::FileLoaded {
                    path: path.clone(),
                    buffer,
                },
            };
            let _ = event_tx.send(event);
            wake.wake();

            if let Some(mon_buf) = monitor_buf {
                spawn_tier2_progress_monitor(mon_buf, event_tx.clone(), wake.clone());
            }
        }
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::IoError {
                operation: if reload_doc.is_some() { "reload" } else { "open" },
                path,
                message: err.to_string(),
            });
            wake.wake();
        }
    }
}

/// Thread leve efêmera que acompanha a indexação incremental Tier 2 sem ocupar
/// o pool principal de I/O e encerra assim que `is_complete == true`.
fn spawn_tier2_progress_monitor(
    buffer: TextBuffer,
    event_tx: Sender<WorkerEvent>,
    wake: WakeHandle,
) {
    let _ = thread::Builder::new()
        .name("koda-index-monitor".to_owned())
        .spawn(move || {
            let mut last_indexed = buffer
                .indexing_progress()
                .map_or(0, |p| p.indexed_pieces);
            while let Some(progress) = buffer.indexing_progress() {
                if progress.is_complete {
                    let _ = event_tx.send(WorkerEvent::IndexingUpdated);
                    wake.wake();
                    break;
                }
                if progress.indexed_pieces != last_indexed {
                    last_indexed = progress.indexed_pieces;
                    if event_tx.send(WorkerEvent::IndexingUpdated).is_err() {
                        break;
                    }
                    wake.wake();
                }
                thread::sleep(INDEX_PROGRESS_POLL_INTERVAL);
            }
        });
}

/// Gerencia o `notify::RecommendedWatcher` vigiando exclusivamente diretórios pai
/// com debounce explícito de 400 ms e 0% de CPU quando não há eventos pendentes.
fn run_watcher_thread(
    cmd_rx: Receiver<WatcherCmd>,
    event_tx: Sender<WorkerEvent>,
    wake: WakeHandle,
    self_saves: SelfSaveMap,
) {
    let (raw_tx, raw_rx) = unbounded::<notify::Result<Event>>();
    let mut watcher: Option<RecommendedWatcher> =
        notify::recommended_watcher(move |res: notify::Result<Event>| {
            let _ = raw_tx.send(res);
        })
        .ok();

    let mut watched_dirs: HashSet<PathBuf> = HashSet::new();
    // Chave: (diretório pai normalizado, nome do arquivo) -> lista de documentos interessados.
    let mut targets: HashMap<(PathBuf, String), Vec<(DocumentId, PathBuf)>> = HashMap::new();
    // Pendências aguardando janela de debounce: (doc_id, path) -> deadline de emissão.
    let mut pending_debounce: HashMap<DocumentId, (PathBuf, Instant)> = HashMap::new();

    loop {
        // Calcula o menor deadline pendente de debounce (ou bloqueia sem timeout -> 0% CPU).
        let next_due = pending_debounce.values().map(|(_, due)| *due).min();

        let timeout = next_due.map(|due| due.saturating_duration_since(Instant::now()));

        // Seleciona simultaneamente comandos da UI e eventos crus do `notify`.
        let mut sel = crossbeam_channel::Select::new();
        let cmd_idx = sel.recv(&cmd_rx);
        let raw_idx = sel.recv(&raw_rx);

        let ready = match timeout {
            Some(dur) => sel.select_timeout(dur),
            None => Ok(sel.select()),
        };

        match ready {
            Ok(oper) if oper.index() == cmd_idx => match oper.recv(&cmd_rx) {
                Ok(WatcherCmd::Watch {
                    doc_id,
                    parent_dir,
                    file_name,
                }) => {
                    let norm_dir = normalize_dir(&parent_dir);
                    let full_path = norm_dir.join(file_name.as_str());
                    if watched_dirs.insert(norm_dir.clone())
                        && let Some(ref mut w) = watcher
                        && let Err(err) = w.watch(&norm_dir, RecursiveMode::NonRecursive)
                    {
                        let _ = event_tx.send(WorkerEvent::IoError {
                            operation: "watch",
                            path: norm_dir.clone(),
                            message: err.to_string(),
                        });
                        wake.wake();
                    }

                    let key = (norm_dir, normalize_filename(file_name.as_str()));
                    let entry = targets.entry(key).or_default();
                    if !entry.iter().any(|(id, _)| *id == doc_id) {
                        entry.push((doc_id, full_path));
                    }
                }
                Ok(WatcherCmd::Shutdown) | Err(_) => break,
            },
            Ok(oper) if oper.index() == raw_idx => match oper.recv(&raw_rx) {
                Ok(Ok(fs_event)) => {
                    process_notify_event(
                        &fs_event,
                        &targets,
                        &self_saves,
                        &mut pending_debounce,
                        Instant::now(),
                    );
                }
                Ok(Err(_)) => {}
                Err(_) => break,
            },
            Err(crossbeam_channel::SelectTimeoutError) => {}
            Ok(_) => {}
        }

        // Emite quaisquer eventos cujo debounce de 400 ms venceu.
        let now = Instant::now();
        let mut ready_docs = Vec::new();
        for (&doc_id, (path, due)) in &pending_debounce {
            if now >= *due {
                ready_docs.push((doc_id, path.clone()));
            }
        }
        if !ready_docs.is_empty() {
            for (doc_id, path) in ready_docs {
                pending_debounce.remove(&doc_id);
                if !is_recently_self_saved(&self_saves, &path, now) {
                    let _ = event_tx.send(WorkerEvent::ExternalFileChanged { doc_id, path });
                }
            }
            wake.wake();
        }
    }

    drop(watcher);
}

fn process_notify_event(
    event: &Event,
    targets: &HashMap<(PathBuf, String), Vec<(DocumentId, PathBuf)>>,
    self_saves: &SelfSaveMap,
    pending_debounce: &mut HashMap<DocumentId, (PathBuf, Instant)>,
    now: Instant,
) {
    if matches!(event.kind, EventKind::Access(_)) {
        return;
    }

    for path in &event.paths {
        if should_ignore_watch_path(path) {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let key = (normalize_dir(parent), normalize_filename(file_name));

        let Some(docs) = targets.get(&key) else {
            continue;
        };

        for &(doc_id, ref registered_path) in docs {
            if is_recently_self_saved(self_saves, registered_path, now) {
                continue;
            }
            pending_debounce.insert(doc_id, (registered_path.clone(), now + WATCHER_DEBOUNCE));
        }
    }
}

/// Verifica se `path` atravessa qualquer diretório ruidoso (`.git`, `target`, `node_modules`).
pub fn should_ignore_watch_path(path: &Path) -> bool {
    path.components().any(|comp| {
        if let Component::Normal(seg) = comp
            && let Some(name) = seg.to_str()
        {
            return IGNORED_PATH_COMPONENTS
                .iter()
                .any(|&ignored| name.eq_ignore_ascii_case(ignored));
        }
        false
    })
}

fn normalize_dir(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

fn normalize_filename(name: &str) -> String {
    #[cfg(windows)]
    {
        name.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        name.to_owned()
    }
}

fn normalize_file_key(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let norm_dir = normalize_dir(parent);
    match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => norm_dir.join(normalize_filename(name)),
        None => norm_dir,
    }
}

fn record_self_save(self_saves: &SelfSaveMap, path: &Path) {
    let key = normalize_file_key(path);
    if let Ok(mut map) = self_saves.lock() {
        map.insert(key, Instant::now());
    }
}

fn is_recently_self_saved(self_saves: &SelfSaveMap, path: &Path, now: Instant) -> bool {
    let key = normalize_file_key(path);
    let Ok(mut map) = self_saves.lock() else {
        return false;
    };
    map.retain(|_, ts| now.saturating_duration_since(*ts) < SELF_SAVE_SUPPRESS_WINDOW);
    map.get(&key)
        .is_some_and(|ts| now.saturating_duration_since(*ts) < SELF_SAVE_SUPPRESS_WINDOW)
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::{Arena, Document};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "koda_workers_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn ignores_noisy_directories_in_watch_filter() {
        assert!(should_ignore_watch_path(Path::new("/repo/.git/index.lock")));
        assert!(should_ignore_watch_path(Path::new("/repo/target/debug/koda")));
        assert!(should_ignore_watch_path(Path::new("/repo/node_modules/pkg/a.js")));
        assert!(!should_ignore_watch_path(Path::new("/repo/src/main.rs")));
    }

    #[test]
    fn worker_pool_opens_saves_atomically_and_watches_parent_dir_through_atomic_rename() {
        let dir = temp_test_dir("roundtrip");
        let file_path = dir.join("sample.txt");
        std::fs::write(&file_path, "olá mundo\r\nlinha 2").expect("seed file");

        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake = WakeHandle::for_test(Arc::clone(&wake_count));
        let mut pool = WorkerPool::start(wake.clone());

        // 1. OpenFile
        pool.submit(WorkerJob::OpenFile {
            path: file_path.clone(),
        });
        let loaded_buf = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::FileLoaded { path, buffer } if path == file_path => Some(buffer),
            _ => None,
        })
        .expect("FileLoaded event");
        assert_eq!(loaded_buf.to_string(), "olá mundo\r\nlinha 2");
        assert!(wake_count.load(Ordering::SeqCst) >= 1);

        // 2. SaveSnapshot (atomic streaming write)
        let mut arena: Arena<DocumentId, Document> = Arena::new();
        let doc_id = arena.insert_with(|id| {
            Document::from_text(id, "conteúdo salvo atomicamente 🎉", Some(file_path.clone()))
        });
        let snapshot = arena.get(doc_id).expect("doc").snapshot();
        wake.acknowledge();

        pool.submit(WorkerJob::SaveSnapshot {
            doc_id,
            path: file_path.clone(),
            snapshot,
            rev: 0,
        });
        let saved_rev = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::SaveCompleted { doc_id: id, rev } if id == doc_id => Some(rev),
            _ => None,
        })
        .expect("SaveCompleted event");
        assert_eq!(saved_rev, 0);
        assert_eq!(
            std::fs::read_to_string(&file_path).expect("read saved"),
            "conteúdo salvo atomicamente 🎉"
        );

        // 3. WatchParentDir resiliente a atomic save externo via rename (após janela de self-save).
        pool.submit(WorkerJob::WatchParentDir {
            doc_id,
            parent_dir: dir.clone(),
            file_name: CompactString::const_new("sample.txt"),
        });
        // Aguarda watcher registrar e expirar janela de supressão do self-save anterior.
        thread::sleep(Duration::from_millis(1300));

        // Simula atomic save externo (escreve temp + rename sobre sample.txt).
        let ext_tmp = dir.join(".ext_tmp_sample");
        std::fs::write(&ext_tmp, "alterado externamente").expect("write ext tmp");
        std::fs::rename(&ext_tmp, &file_path).expect("atomic rename");

        let changed = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::ExternalFileChanged { doc_id: id, .. } if id == doc_id => Some(()),
            _ => None,
        });
        assert!(
            changed.is_some(),
            "parent-dir watcher must detect external atomic save via rename"
        );

        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_for_event<T>(
        pool: &WorkerPool,
        timeout: Duration,
        mut matcher: impl FnMut(WorkerEvent) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(ev) = pool.try_recv()
                && let Some(found) = matcher(ev)
            {
                return Some(found);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }
}
