//! Thread dedicada `koda-fs-watcher` (`notify 9.0.0`) com debounce explícito
//! no diretório pai, proteção de `.koda/` e watch adaptativo da File Tree.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender, unbounded};
use koda_core::DocumentId;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::CoalescedWaker;

use super::file_tree_worker::FileTreeJob;
#[cfg(feature = "git")]
use super::git_worker::GitJob;
use super::io_worker::{evaluate_trust_and_emit, load_and_emit_config, read_passive_git_head};
use super::protocol::WorkerEvent;

/// Janela de *debounce* para eventos externos de documentos (`150–300 ms`).
const WATCHER_DEBOUNCE: Duration = Duration::from_millis(200);

/// Janela de *debounce* para recarregamento ao vivo do `config.toml` (200 ms).
const CONFIG_WATCHER_DEBOUNCE: Duration = Duration::from_millis(200);

/// Janela de *debounce* para recarregamento de diretórios expandidos da sidebar (150 ms).
const TREE_WATCHER_DEBOUNCE: Duration = Duration::from_millis(150);

/// Janela de supressão após salvamento atômico próprio para evitar eco imediato no watcher.
const SELF_SAVE_SUPPRESS_WINDOW: Duration = Duration::from_millis(350);

/// Diretórios ruidosos ignorados pelo watcher do diretório pai.
const IGNORED_PATH_COMPONENTS: &[&str] = &[".git", "target", "node_modules"];

/// Mapa compartilhado de salvamentos próprios recentes para supressão de eco no watcher.
pub(super) type SelfSaveMap = Arc<Mutex<HashMap<PathBuf, Instant>>>;

/// Canal opcional compartilhado com o watcher `notify` para encaminhamento apenas quando
/// o respectivo worker sob demanda já estiver ativo.
pub(super) type SharedLazyTx<J> = Arc<Mutex<Option<Sender<J>>>>;

pub(super) enum WatcherCmd {
    WatchDoc {
        doc_id: DocumentId,
        parent_dir: PathBuf,
        file_name: CompactString,
    },
    WatchConfig {
        parent_dir: PathBuf,
        file_name: CompactString,
    },
    WatchWorkspaceTrust {
        workspace_root: PathBuf,
    },
    ClearWorkspace,
    SetTreeRoot {
        root: PathBuf,
    },
    WatchTreeDir {
        dir: PathBuf,
    },
    UnwatchTreeDir {
        dir: PathBuf,
    },
    Shutdown,
}

struct WatcherState<'a> {
    watcher: Option<RecommendedWatcher>,
    watched_dirs: HashSet<PathBuf>,
    non_tree_watched_dirs: HashSet<PathBuf>,
    doc_targets: HashMap<(PathBuf, String), Vec<(DocumentId, PathBuf)>>,
    pending_docs: HashMap<DocumentId, (PathBuf, Instant)>,
    config_target: Option<((PathBuf, String), PathBuf)>,
    pending_config: Option<(PathBuf, Instant)>,
    trust_ws_root: Option<PathBuf>,
    pending_trust_recheck: Option<Instant>,
    tree_root: Option<PathBuf>,
    expanded_tree_dirs: HashSet<PathBuf>,
    tree_only_watched: HashSet<PathBuf>,
    pending_tree_dirs: HashMap<PathBuf, Instant>,
    pending_tree_rescan: Option<Instant>,
    pending_gitignore_rebuild: bool,
    pending_git_status_refresh: Option<Instant>,
    event_tx: &'a Sender<WorkerEvent>,
    wake: &'a CoalescedWaker,
    self_saves: &'a SelfSaveMap,
    file_tree_tx: &'a SharedLazyTx<FileTreeJob>,
    #[cfg(feature = "git")]
    git_tx: &'a SharedLazyTx<GitJob>,
}

/// Gerencia o `notify 9.0.0` (`RecommendedWatcher`) com estratégia adaptativa por SO.
pub(super) fn run_watcher_thread(
    cmd_rx: Receiver<WatcherCmd>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    self_saves: SelfSaveMap,
    file_tree_tx: SharedLazyTx<FileTreeJob>,
    #[cfg(feature = "git")] git_tx: SharedLazyTx<GitJob>,
) {
    let (raw_tx, raw_rx) = unbounded::<notify::Result<Event>>();
    let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        let _ = raw_tx.send(res);
    })
    .ok();

    let mut state = WatcherState {
        watcher,
        watched_dirs: HashSet::new(),
        non_tree_watched_dirs: HashSet::new(),
        doc_targets: HashMap::new(),
        pending_docs: HashMap::new(),
        config_target: None,
        pending_config: None,
        trust_ws_root: None,
        pending_trust_recheck: None,
        tree_root: None,
        expanded_tree_dirs: HashSet::new(),
        tree_only_watched: HashSet::new(),
        pending_tree_dirs: HashMap::new(),
        pending_tree_rescan: None,
        pending_gitignore_rebuild: false,
        pending_git_status_refresh: None,
        event_tx: &event_tx,
        wake: &wake,
        self_saves: &self_saves,
        file_tree_tx: &file_tree_tx,
        #[cfg(feature = "git")]
        git_tx: &git_tx,
    };

    loop {
        let next_due = [
            state.pending_docs.values().map(|(_, due)| *due).min(),
            state.pending_config.as_ref().map(|(_, due)| *due),
            state.pending_trust_recheck,
            state.pending_tree_dirs.values().copied().min(),
            state.pending_tree_rescan,
            state.pending_git_status_refresh,
        ]
        .into_iter()
        .flatten()
        .min();

        let timeout = next_due.map(|due| due.saturating_duration_since(Instant::now()));
        let mut sel = crossbeam_channel::Select::new();
        let cmd_idx = sel.recv(&cmd_rx);
        let raw_idx = sel.recv(&raw_rx);
        let ready = match timeout {
            Some(dur) => sel.select_timeout(dur),
            None => Ok(sel.select()),
        };

        match ready {
            Ok(oper) if oper.index() == cmd_idx => match oper.recv(&cmd_rx) {
                Ok(WatcherCmd::Shutdown) | Err(_) => break,
                Ok(cmd) => handle_watcher_cmd(&mut state, cmd),
            },
            Ok(oper) if oper.index() == raw_idx => match oper.recv(&raw_rx) {
                Ok(Ok(fs_event)) => handle_fs_event(&mut state, &fs_event),
                Ok(Err(_)) => {}
                Err(_) => break,
            },
            Err(crossbeam_channel::SelectTimeoutError) | Ok(_) => {}
        }

        flush_pending_debounces(&mut state, Instant::now());
    }

    clear_tree_watches(
        &mut state.watcher,
        &mut state.tree_only_watched,
        &mut state.watched_dirs,
        &state.non_tree_watched_dirs,
    );
    drop(state.watcher);
}

fn handle_watcher_cmd(state: &mut WatcherState<'_>, cmd: WatcherCmd) {
    match cmd {
        WatcherCmd::WatchDoc {
            doc_id,
            parent_dir,
            file_name,
        } => {
            let norm_dir = normalize_dir(&parent_dir);
            let full_path = norm_dir.join(file_name.as_str());
            state.non_tree_watched_dirs.insert(norm_dir.clone());
            register_watch_dir(
                &mut state.watcher,
                &mut state.watched_dirs,
                &norm_dir,
                state.event_tx,
                state.wake,
            );
            let key = (norm_dir, normalize_filename(file_name.as_str()));
            let entry = state.doc_targets.entry(key).or_default();
            if !entry.iter().any(|(id, _)| *id == doc_id) {
                entry.push((doc_id, full_path));
            }
        }
        WatcherCmd::WatchConfig {
            parent_dir,
            file_name,
        } => {
            let norm_dir = normalize_dir(&parent_dir);
            let full_path = norm_dir.join(file_name.as_str());
            state.non_tree_watched_dirs.insert(norm_dir.clone());
            register_watch_dir(
                &mut state.watcher,
                &mut state.watched_dirs,
                &norm_dir,
                state.event_tx,
                state.wake,
            );
            let key = (norm_dir, normalize_filename(file_name.as_str()));
            state.config_target = Some((key, full_path));
        }
        WatcherCmd::WatchWorkspaceTrust { workspace_root } => {
            let norm_ws = normalize_dir(&workspace_root);
            if state.trust_ws_root.as_ref() != Some(&norm_ws) {
                clear_trust_watch(state);
            }
            state.non_tree_watched_dirs.insert(norm_ws.clone());
            register_watch_dir(
                &mut state.watcher,
                &mut state.watched_dirs,
                &norm_ws,
                state.event_tx,
                state.wake,
            );
            let koda_dir = norm_ws.join(".koda");
            if koda_dir.is_dir()
                && let Some(w) = state.watcher.as_mut()
            {
                let _ = w.watch(&koda_dir, RecursiveMode::Recursive);
            }
            state.trust_ws_root = Some(norm_ws);
        }
        WatcherCmd::ClearWorkspace => {
            clear_tree_watches(
                &mut state.watcher,
                &mut state.tree_only_watched,
                &mut state.watched_dirs,
                &state.non_tree_watched_dirs,
            );
            clear_trust_watch(state);
            state.tree_root = None;
            state.expanded_tree_dirs.clear();
            state.pending_tree_dirs.clear();
            state.pending_tree_rescan = None;
            state.pending_gitignore_rebuild = false;
            state.pending_git_status_refresh = None;
            state.pending_trust_recheck = None;
        }
        WatcherCmd::SetTreeRoot { root } => {
            let norm_root = normalize_dir(&root);
            clear_tree_watches(
                &mut state.watcher,
                &mut state.tree_only_watched,
                &mut state.watched_dirs,
                &state.non_tree_watched_dirs,
            );
            state.expanded_tree_dirs.clear();
            state.pending_tree_dirs.clear();
            state.pending_tree_rescan = None;
            state.expanded_tree_dirs.insert(norm_root.clone());

            #[cfg(target_os = "linux")]
            {
                for dir in [norm_root.clone(), norm_root.join(".git")] {
                    if dir.is_dir() && !state.watched_dirs.contains(&dir) {
                        register_watch_dir(
                            &mut state.watcher,
                            &mut state.watched_dirs,
                            &dir,
                            state.event_tx,
                            state.wake,
                        );
                        state.tree_only_watched.insert(dir);
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                if let Some(w) = state.watcher.as_mut()
                    && w.watch(&norm_root, RecursiveMode::Recursive).is_ok()
                {
                    state.watched_dirs.insert(norm_root.clone());
                    state.tree_only_watched.insert(norm_root.clone());
                }
            }
            state.tree_root = Some(norm_root);
        }
        WatcherCmd::WatchTreeDir { dir } => {
            let norm_dir = normalize_dir(&dir);
            state.expanded_tree_dirs.insert(norm_dir.clone());
            #[cfg(target_os = "linux")]
            if !state.watched_dirs.contains(&norm_dir) {
                register_watch_dir(
                    &mut state.watcher,
                    &mut state.watched_dirs,
                    &norm_dir,
                    state.event_tx,
                    state.wake,
                );
                state.tree_only_watched.insert(norm_dir);
            }
        }
        WatcherCmd::UnwatchTreeDir { dir } => {
            let norm_dir = normalize_dir(&dir);
            if state.tree_root.as_ref() != Some(&norm_dir) {
                state.expanded_tree_dirs.remove(&norm_dir);
                state.pending_tree_dirs.remove(&norm_dir);
                #[cfg(target_os = "linux")]
                if state.tree_only_watched.remove(&norm_dir)
                    && !state.non_tree_watched_dirs.contains(&norm_dir)
                {
                    state.watched_dirs.remove(&norm_dir);
                    if let Some(w) = state.watcher.as_mut() {
                        let _ = w.unwatch(&norm_dir);
                    }
                }
            }
        }
        WatcherCmd::Shutdown => {}
    }
}

fn handle_fs_event(state: &mut WatcherState<'_>, fs_event: &Event) {
    let now = Instant::now();
    if fs_event.need_rescan() {
        // Entrega imediata de `Flag::Rescan` sem aguardar *debounce* para árvore e documentos abertos.
        state.pending_tree_rescan = None;
        let _ = state.event_tx.send(WorkerEvent::FileTreeRescanExpanded);
        for targets in state.doc_targets.values() {
            for (doc_id, full_path) in targets {
                state.pending_docs.remove(doc_id);
                if !is_recently_self_saved(state.self_saves, full_path, now) {
                    let _ = state.event_tx.send(WorkerEvent::ExternalFileChanged {
                        doc_id: *doc_id,
                        path: full_path.clone(),
                    });
                }
            }
        }
        state.wake.wake();
    }
    if let Some(ref ws_root) = state.trust_ws_root
        && event_touches_koda_dir(fs_event, ws_root)
    {
        let koda_dir = ws_root.join(".koda");
        if koda_dir.is_dir()
            && let Some(w) = state.watcher.as_mut()
        {
            let _ = w.watch(&koda_dir, RecursiveMode::Recursive);
        }
        state.pending_trust_recheck = Some(now + CONFIG_WATCHER_DEBOUNCE);
    }
    process_tree_notify_event(
        fs_event,
        &state.expanded_tree_dirs,
        &mut state.pending_tree_dirs,
        &mut state.pending_tree_rescan,
        &mut state.pending_gitignore_rebuild,
        &mut state.pending_git_status_refresh,
        now,
    );
    process_notify_event(
        fs_event,
        &state.doc_targets,
        state.config_target.as_ref(),
        state.self_saves,
        &mut state.pending_docs,
        &mut state.pending_config,
        now,
    );
}

fn flush_pending_debounces(state: &mut WatcherState<'_>, now: Instant) {
    let ready_docs: Vec<(DocumentId, PathBuf)> = state
        .pending_docs
        .iter()
        .filter(|(_, (_, due))| now >= *due)
        .map(|(&doc_id, (path, _))| (doc_id, path.clone()))
        .collect();
    if !ready_docs.is_empty() {
        for (doc_id, path) in ready_docs {
            state.pending_docs.remove(&doc_id);
            if !is_recently_self_saved(state.self_saves, &path, now) {
                let _ = state
                    .event_tx
                    .send(WorkerEvent::ExternalFileChanged { doc_id, path });
            }
        }
        state.wake.wake();
    }

    if let Some((path, due)) = state.pending_config.clone()
        && now >= due
    {
        state.pending_config = None;
        if !is_recently_self_saved(state.self_saves, &path, now) {
            load_and_emit_config(&path, state.event_tx, state.wake);
        }
    }

    if let Some(due) = state.pending_trust_recheck
        && now >= due
    {
        state.pending_trust_recheck = None;
        if let Some(ref ws_root) = state.trust_ws_root {
            evaluate_trust_and_emit(ws_root, state.event_tx, state.wake);
        }
    }

    if let Some(due) = state.pending_tree_rescan
        && now >= due
    {
        state.pending_tree_rescan = None;
        state.pending_tree_dirs.clear();
        if state.pending_gitignore_rebuild {
            state.pending_gitignore_rebuild = false;
            if let Ok(guard) = state.file_tree_tx.lock()
                && let Some(ref tx) = *guard
            {
                let _ = tx.send(FileTreeJob::RebuildIgnoreMatcher);
            }
        }
        let _ = state.event_tx.send(WorkerEvent::FileTreeRescanExpanded);
        state.wake.wake();
    }

    let ready_dirs: Vec<PathBuf> = state
        .pending_tree_dirs
        .iter()
        .filter(|(_, due)| now >= **due)
        .map(|(dir, _)| dir.clone())
        .collect();
    if !ready_dirs.is_empty() {
        for dir in &ready_dirs {
            state.pending_tree_dirs.remove(dir);
        }
        let _ = state
            .event_tx
            .send(WorkerEvent::FileTreeDirsChanged { dirs: ready_dirs });
        state.wake.wake();
    }

    if let Some(due) = state.pending_git_status_refresh
        && now >= due
    {
        state.pending_git_status_refresh = None;
        #[cfg(feature = "git")]
        let sent_to_worker = if let Ok(guard) = state.git_tx.lock()
            && let Some(ref tx) = *guard
        {
            let _ = tx.send(GitJob::RefreshStatus);
            true
        } else {
            false
        };
        #[cfg(not(feature = "git"))]
        let sent_to_worker = false;
        if !sent_to_worker && let Some(ref root) = state.tree_root {
            let head = read_passive_git_head(root);
            let _ = state.event_tx.send(WorkerEvent::GitHeadUpdated { head });
            state.wake.wake();
        }
    }
}

fn clear_trust_watch(state: &mut WatcherState<'_>) {
    let Some(old_ws) = state.trust_ws_root.take() else {
        return;
    };
    let old_koda = old_ws.join(".koda");
    if let Some(w) = state.watcher.as_mut() {
        let _ = w.unwatch(&old_koda);
    }
    let used_by_doc = state.doc_targets.keys().any(|(dir, _)| *dir == old_ws);
    let used_by_cfg = state
        .config_target
        .as_ref()
        .is_some_and(|((dir, _), _)| *dir == old_ws);
    if !used_by_doc && !used_by_cfg {
        state.non_tree_watched_dirs.remove(&old_ws);
        if !state.tree_only_watched.contains(&old_ws) {
            state.watched_dirs.remove(&old_ws);
            if let Some(w) = state.watcher.as_mut() {
                let _ = w.unwatch(&old_ws);
            }
        }
    }
}

fn clear_tree_watches(
    watcher: &mut Option<RecommendedWatcher>,
    tree_only_watched: &mut HashSet<PathBuf>,
    watched_dirs: &mut HashSet<PathBuf>,
    non_tree_watched_dirs: &HashSet<PathBuf>,
) {
    for dir in tree_only_watched.drain() {
        if !non_tree_watched_dirs.contains(&dir) {
            watched_dirs.remove(&dir);
            if let Some(w) = watcher.as_mut() {
                let _ = w.unwatch(&dir);
            }
        }
    }
}

fn process_tree_notify_event(
    event: &Event,
    expanded_tree_dirs: &HashSet<PathBuf>,
    pending_tree_dirs: &mut HashMap<PathBuf, Instant>,
    pending_tree_rescan: &mut Option<Instant>,
    pending_gitignore_rebuild: &mut bool,
    pending_git_status_refresh: &mut Option<Instant>,
    now: Instant,
) {
    if matches!(event.kind, EventKind::Access(_)) || expanded_tree_dirs.is_empty() {
        return;
    }

    for path in &event.paths {
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let in_git_dir = path.components().any(|c| {
            matches!(c, Component::Normal(s) if s.to_str().is_some_and(|x| x.eq_ignore_ascii_case(".git")))
        });
        if file_name.eq_ignore_ascii_case(".gitignore")
            || file_name.eq_ignore_ascii_case(".ignore")
            || (file_name.eq_ignore_ascii_case("exclude") && in_git_dir)
        {
            *pending_gitignore_rebuild = true;
            *pending_tree_rescan = Some(now + TREE_WATCHER_DEBOUNCE);
        }

        if in_git_dir {
            if file_name.eq_ignore_ascii_case("HEAD") || file_name.eq_ignore_ascii_case("index") {
                *pending_git_status_refresh = Some(now + TREE_WATCHER_DEBOUNCE);
            }
            continue;
        }

        let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            continue;
        };
        let norm_parent = normalize_dir(parent);
        if expanded_tree_dirs.contains(&norm_parent) {
            pending_tree_dirs.insert(norm_parent, now + TREE_WATCHER_DEBOUNCE);
        }
    }
}

fn event_touches_koda_dir(event: &Event, workspace_root: &Path) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    let koda_dir = workspace_root.join(".koda");
    event.paths.iter().any(|p| {
        p == &koda_dir
            || p.starts_with(&koda_dir)
            || p.components().any(|c| {
                matches!(c, Component::Normal(seg) if seg.to_str().is_some_and(|s| s.eq_ignore_ascii_case(".koda")))
            })
    })
}

fn register_watch_dir(
    watcher: &mut Option<RecommendedWatcher>,
    watched_dirs: &mut HashSet<PathBuf>,
    norm_dir: &Path,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    if watched_dirs.insert(norm_dir.to_path_buf())
        && let Some(w) = watcher.as_mut()
        && let Err(err) = w.watch(norm_dir, RecursiveMode::NonRecursive)
    {
        let _ = event_tx.send(WorkerEvent::IoError {
            operation: "watch",
            path: norm_dir.to_path_buf(),
            message: err.to_string(),
        });
        wake.wake();
    }
}

fn process_notify_event(
    event: &Event,
    doc_targets: &HashMap<(PathBuf, String), Vec<(DocumentId, PathBuf)>>,
    config_target: Option<&((PathBuf, String), PathBuf)>,
    self_saves: &SelfSaveMap,
    pending_docs: &mut HashMap<DocumentId, (PathBuf, Instant)>,
    pending_config: &mut Option<(PathBuf, Instant)>,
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

        if let Some((cfg_key, cfg_path)) = config_target
            && *cfg_key == key
            && !is_recently_self_saved(self_saves, cfg_path, now)
        {
            *pending_config = Some((cfg_path.clone(), now + CONFIG_WATCHER_DEBOUNCE));
        }

        if let Some(docs) = doc_targets.get(&key) {
            for &(doc_id, ref registered_path) in docs {
                if is_recently_self_saved(self_saves, registered_path, now) {
                    continue;
                }
                pending_docs.insert(doc_id, (registered_path.clone(), now + WATCHER_DEBOUNCE));
            }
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

pub(super) fn record_self_save(self_saves: &SelfSaveMap, path: &Path) {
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
    use koda_core::arena::Arena;
    use notify::event::Flag;

    #[test]
    fn rescan_flag_delivers_external_file_changed_immediately() {
        let dir = std::env::temp_dir().join(format!("koda_rescan_{}", std::process::id()));
        let file = dir.join("doc.rs");
        let (event_tx, event_rx) = unbounded();
        let (wake_sig, wake_cnt) = {
            let cnt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            (crate::CoalescedWaker::for_test(Arc::clone(&cnt)), cnt)
        };
        let self_saves: SelfSaveMap = Arc::new(Mutex::new(HashMap::new()));
        let file_tree_tx = Arc::new(Mutex::new(None));
        #[cfg(feature = "git")]
        let git_tx = Arc::new(Mutex::new(None));

        let mut docs: Arena<DocumentId, koda_core::Document> = Arena::new();
        let doc_id = docs.insert_with(koda_core::Document::new);
        let mut doc_targets = HashMap::new();
        doc_targets.insert(
            (normalize_dir(&dir), "doc.rs".to_owned()),
            vec![(doc_id, file.clone())],
        );

        let mut state = WatcherState {
            watcher: None,
            watched_dirs: HashSet::new(),
            non_tree_watched_dirs: HashSet::new(),
            doc_targets,
            pending_docs: HashMap::new(),
            config_target: None,
            pending_config: None,
            trust_ws_root: None,
            pending_trust_recheck: None,
            tree_root: None,
            expanded_tree_dirs: HashSet::new(),
            tree_only_watched: HashSet::new(),
            pending_tree_dirs: HashMap::new(),
            pending_tree_rescan: None,
            pending_gitignore_rebuild: false,
            pending_git_status_refresh: None,
            event_tx: &event_tx,
            wake: &wake_sig,
            self_saves: &self_saves,
            file_tree_tx: &file_tree_tx,
            #[cfg(feature = "git")]
            git_tx: &git_tx,
        };

        let ev = Event::new(EventKind::Any).set_flag(Flag::Rescan);
        assert!(ev.need_rescan());
        handle_fs_event(&mut state, &ev);

        let events: Vec<WorkerEvent> = event_rx.try_iter().collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, WorkerEvent::FileTreeRescanExpanded))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            WorkerEvent::ExternalFileChanged { doc_id: id, path } if *id == doc_id && *path == file
        )));
        assert!(wake_cnt.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    }

    #[test]
    fn config_self_save_suppresses_watcher_echo() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("koda_cfg_echo_{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        std::fs::write(&cfg_path, "[editor]\ntheme = \"dark\"\n").unwrap();

        let (event_tx, event_rx) = unbounded();
        let wake_cnt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake_sig = crate::CoalescedWaker::for_test(Arc::clone(&wake_cnt));
        let self_saves: SelfSaveMap = Arc::new(Mutex::new(HashMap::new()));
        let file_tree_tx = Arc::new(Mutex::new(None));
        #[cfg(feature = "git")]
        let git_tx = Arc::new(Mutex::new(None));

        super::super::io_worker::handle_persist_config_patches(
            &cfg_path,
            &[koda_core::ConfigSettingPatch::Theme(
                koda_core::ThemePreset::Nord,
            )],
            &self_saves,
            &event_tx,
            &wake_sig,
        );

        let key = (normalize_dir(&dir), normalize_filename("config.toml"));
        let mut state = WatcherState {
            watcher: None,
            watched_dirs: HashSet::new(),
            non_tree_watched_dirs: HashSet::new(),
            doc_targets: HashMap::new(),
            pending_docs: HashMap::new(),
            config_target: Some((key, cfg_path.clone())),
            pending_config: None,
            trust_ws_root: None,
            pending_trust_recheck: None,
            tree_root: None,
            expanded_tree_dirs: HashSet::new(),
            tree_only_watched: HashSet::new(),
            pending_tree_dirs: HashMap::new(),
            pending_tree_rescan: None,
            pending_gitignore_rebuild: false,
            pending_git_status_refresh: None,
            event_tx: &event_tx,
            wake: &wake_sig,
            self_saves: &self_saves,
            file_tree_tx: &file_tree_tx,
            #[cfg(feature = "git")]
            git_tx: &git_tx,
        };

        let ev = Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(cfg_path.clone());
        handle_fs_event(&mut state, &ev);
        assert!(
            state.pending_config.is_none(),
            "self-saved config.toml must not queue a redundant reload"
        );
        flush_pending_debounces(&mut state, Instant::now() + Duration::from_secs(1));
        assert!(
            event_rx.try_recv().is_err(),
            "suppressed self-save must emit zero ConfigReloaded events"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
