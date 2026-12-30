//! Workers de I/O síncrono (`open`, `reload`, `save`, `config.toml`, *Workspace Trust*)
//! e emissão *push* de progresso de indexação Tier 2 via [`IndexingNotifier`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender};
use koda_core::{
    ConfigDiagnostic, ConfigSettingPatch, DocumentId, GitHeadInfo, PickerDirEntry, TrustState,
    default_config_toml_template, parse_editor_config_toml, patch_config_toml,
};
use koda_plugin::{DeclarativeCatalog, WorkspaceTrustState, WorkspaceTrustStore};
use koda_text::{IndexingNotifier, OpenConfig, TextBuffer};

use crate::CoalescedWaker;

use super::extensions_job;
use super::external_diff_worker::{
    handle_check_external_modifications, handle_compute_external_diff, handle_reload_with_diff,
};
use super::protocol::{WorkerEvent, WorkerJob};
use super::watcher_worker::{SelfSaveMap, record_self_save};

/// Constrói um [`IndexingNotifier`] ligado ao canal de eventos e ao [`CoalescedWaker`]
/// para acordar a UI diretamente a cada lote/conclusão do `BackgroundIndexer` sem polling.
pub(super) fn make_indexing_notifier(
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
) -> IndexingNotifier {
    Arc::new(move || {
        if event_tx.send(WorkerEvent::IndexingUpdated).is_ok() {
            wake.wake();
        }
    })
}

pub(super) fn run_io_worker(
    rx: Receiver<WorkerJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    self_saves: SelfSaveMap,
    config_write_lock: Arc<Mutex<()>>,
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
                match snapshot
                    .buffer()
                    .save_to_file_reindexed(&path, OpenConfig::default())
                {
                    Ok(rebound_buffer) => {
                        record_self_save(&self_saves, &path);
                        let fingerprint = crate::fingerprint::compute_file_fingerprint(&path).ok();
                        let _ = event_tx.send(WorkerEvent::SaveCompleted {
                            doc_id,
                            rev,
                            rebound_buffer,
                            fingerprint,
                        });
                    }
                    Err(err) => {
                        let _ = event_tx.send(WorkerEvent::SaveFailed {
                            doc_id,
                            rev,
                            path,
                            message: err.to_string(),
                        });
                    }
                }
                wake.wake();
            }
            WorkerJob::CheckExternalModifications { targets } => {
                handle_check_external_modifications(targets, &event_tx, &wake);
            }
            WorkerJob::ReloadDocumentWithDiff {
                doc_id,
                path,
                snapshot,
                force_reload,
            } => {
                handle_reload_with_diff(doc_id, &path, snapshot, force_reload, &event_tx, &wake);
            }
            WorkerJob::ComputeExternalDiff {
                doc_id,
                path,
                local_snapshot,
            } => {
                handle_compute_external_diff(doc_id, &path, &local_snapshot, &event_tx, &wake);
            }
            WorkerJob::StartStdinStream => {
                super::stdin_worker::spawn_stdin_stream_reader(event_tx.clone(), wake.clone());
            }
            WorkerJob::ListDirectoryForPicker {
                req_id,
                dir,
                show_hidden,
            } => {
                handle_list_directory_for_picker(req_id, dir, show_hidden, &event_tx, &wake);
            }
            WorkerJob::LoadConfig { path } => {
                load_and_emit_config(&path, &event_tx, &wake);
            }
            WorkerJob::PersistConfigPatches {
                path,
                patches,
                open_after,
            } => {
                {
                    let _guard = config_write_lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    handle_persist_config_patches(&path, &patches, &self_saves, &event_tx, &wake);
                }
                if open_after {
                    handle_open_file(path, None, &event_tx, &wake);
                }
            }
            WorkerJob::EvaluateWorkspaceTrust { workspace_root } => {
                evaluate_trust_and_emit(&workspace_root, &event_tx, &wake);
            }
            WorkerJob::ListExtensions {
                workspace_root,
                reload,
            } => list_extensions(&workspace_root, reload, None, &event_tx, &wake),
            WorkerJob::ManageExtension {
                workspace_root,
                manifest,
                remove,
            } => {
                let notice = extensions_job::manage(&manifest, remove);
                list_extensions(&workspace_root, true, Some(notice), &event_tx, &wake);
            }
            WorkerJob::InstallExtension {
                workspace_root,
                folder,
            } => {
                let notice = extensions_job::install(&folder);
                list_extensions(&workspace_root, true, Some(notice), &event_tx, &wake);
            }
            WorkerJob::TrustWorkspace { workspace_root } => {
                let store = WorkspaceTrustStore::new();
                if let Err(err) = store.trust_workspace(&workspace_root) {
                    let _ = event_tx.send(WorkerEvent::IoError {
                        operation: "workspace-trust",
                        path: workspace_root.clone(),
                        message: err.to_string(),
                    });
                }
                evaluate_trust_and_emit(&workspace_root, &event_tx, &wake);
            }
            WorkerJob::UntrustWorkspace { workspace_root } => {
                let store = WorkspaceTrustStore::new();
                if let Err(err) = store.untrust_workspace(&workspace_root) {
                    let _ = event_tx.send(WorkerEvent::IoError {
                        operation: "workspace-untrust",
                        path: workspace_root.clone(),
                        message: err.to_string(),
                    });
                }
                evaluate_trust_and_emit(&workspace_root, &event_tx, &wake);
            }
            WorkerJob::SetWorkspaceRoot { root } => {
                let head = read_passive_git_head(&root);
                let _ = event_tx.send(WorkerEvent::GitHeadUpdated { head });
                wake.wake();
            }
            WorkerJob::LoadSession {
                store,
                workspace_root,
            } => {
                handle_load_session(&store, workspace_root, &event_tx, &wake);
            }
            WorkerJob::SaveSession {
                store,
                workspace_root,
                record,
                options,
                session_writer,
            } => {
                if let Err(err) =
                    store.save_workspace_session(&workspace_root, &record, options, session_writer)
                {
                    let _ = event_tx.send(WorkerEvent::IoError {
                        operation: "save-session",
                        path: workspace_root,
                        message: err.to_string(),
                    });
                    wake.wake();
                }
            }
            WorkerJob::RecordRecentWorkspace {
                store,
                workspace_root,
                max_entries,
            } => {
                if let Err(err) = store.record_recent_workspace(&workspace_root, max_entries) {
                    let _ = event_tx.send(WorkerEvent::IoError {
                        operation: "record-recent-workspace",
                        path: workspace_root,
                        message: err.to_string(),
                    });
                    wake.wake();
                }
            }
            WorkerJob::LoadRecentWorkspaces {
                store,
                generation,
                seq,
                max_entries,
            } => {
                let entries = store
                    .load_recent_workspaces(max_entries)
                    .unwrap_or_default();
                let _ = event_tx.send(WorkerEvent::RecentWorkspacesLoaded {
                    generation,
                    seq,
                    entries,
                });
                wake.wake();
            }
            WorkerJob::PruneRecentWorkspaces {
                store,
                seq,
                max_entries,
            } => {
                if let Ok(entries) = store.prune_recent_workspaces(max_entries) {
                    let _ = event_tx.send(WorkerEvent::RecentWorkspacesLoaded {
                        generation: 0,
                        seq,
                        entries,
                    });
                    wake.wake();
                }
            }
            _ => {}
        }
    }
}

#[cfg(feature = "git")]
pub(super) fn read_passive_git_head(root: &Path) -> Option<GitHeadInfo> {
    let repo = koda_git::discover_git_root(root).ok().flatten()?;
    let head = koda_git::read_head_passive(&repo).ok()?;
    Some(match head {
        koda_git::GitHeadInfo::Branch(name) => GitHeadInfo::Branch(CompactString::new(name)),
        koda_git::GitHeadInfo::Detached { short_oid, .. } => {
            GitHeadInfo::Detached(CompactString::new(short_oid))
        }
    })
}

#[cfg(not(feature = "git"))]
pub(super) fn read_passive_git_head(_root: &Path) -> Option<GitHeadInfo> {
    None
}

fn map_trust_state(state: WorkspaceTrustState) -> TrustState {
    match state {
        WorkspaceTrustState::Restricted => TrustState::Restricted,
        WorkspaceTrustState::Trusted => TrustState::Trusted,
        WorkspaceTrustState::StaleConfig => TrustState::StaleConfig,
    }
}

fn list_extensions(
    workspace_root: &Path,
    reload: bool,
    notice: Option<CompactString>,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    if reload && !workspace_root.as_os_str().is_empty() {
        evaluate_trust_and_emit(workspace_root, event_tx, wake);
    }
    let _ = event_tx.send(WorkerEvent::ExtensionsListed {
        items: extensions_job::list(workspace_root),
        notice,
    });
    wake.wake();
}

pub(super) fn evaluate_trust_and_emit(
    workspace_root: &Path,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let store = WorkspaceTrustStore::new();
    let eval = store.evaluate(workspace_root);
    let catalog = DeclarativeCatalog::load_layered(Some(&eval.canonical_root), eval.state);
    let _ = event_tx.send(WorkerEvent::WorkspaceTrustAndCatalog {
        workspace_root: eval.canonical_root,
        trust_state: map_trust_state(eval.state),
        catalog: Box::new(catalog),
    });
    wake.wake();
}

pub(super) fn load_and_emit_config(
    path: &Path,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let raw = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound {
                return;
            }
            let _ = event_tx.send(WorkerEvent::ConfigError {
                path: path.to_path_buf(),
                diagnostics: vec![ConfigDiagnostic {
                    line: 1,
                    col: 1,
                    message: CompactString::new(format!("I/O error: {err}")),
                }],
            });
            wake.wake();
            return;
        }
    };

    let outcome = parse_editor_config_toml(&raw);
    match outcome.config {
        Some(config) => {
            let _ = event_tx.send(WorkerEvent::ConfigReloaded { config });
        }
        None => {
            let _ = event_tx.send(WorkerEvent::ConfigError {
                path: path.to_path_buf(),
                diagnostics: outcome.diagnostics,
            });
        }
    }
    wake.wake();
}

pub(super) fn handle_persist_config_patches(
    path: &Path,
    patches: &[ConfigSettingPatch],
    self_saves: &SelfSaveMap,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    if patches.is_empty() {
        return;
    }

    let (source, existed) = match std::fs::read_to_string(path) {
        Ok(content) => (content, true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            (default_config_toml_template().to_owned(), false)
        }
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::IoError {
                operation: "save-config",
                path: path.to_path_buf(),
                message: err.to_string(),
            });
            wake.wake();
            return;
        }
    };

    let updated = match patch_config_toml(&source, patches) {
        Ok(text) => text,
        Err(diagnostics) => {
            let _ = event_tx.send(WorkerEvent::ConfigError {
                path: path.to_path_buf(),
                diagnostics,
            });
            wake.wake();
            return;
        }
    };

    if existed && updated == source {
        return;
    }

    record_self_save(self_saves, path);
    if let Err(err) = crate::session_store::atomic_write_config_file(path, updated.as_bytes()) {
        let _ = event_tx.send(WorkerEvent::IoError {
            operation: "save-config",
            path: path.to_path_buf(),
            message: err.to_string(),
        });
        wake.wake();
        return;
    }
    record_self_save(self_saves, path);
}

fn handle_open_file(
    path: PathBuf,
    reload_doc: Option<DocumentId>,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let notifier = make_indexing_notifier(event_tx.clone(), wake.clone());
    match TextBuffer::open_file_with_notifier(&path, OpenConfig::default(), Some(notifier)) {
        Ok(buffer) => {
            let fingerprint = crate::fingerprint::compute_file_fingerprint(&path).ok();
            let event = match reload_doc {
                Some(doc_id) => WorkerEvent::FileReloaded {
                    doc_id,
                    buffer,
                    fingerprint,
                    force_reload: false,
                },
                None => WorkerEvent::FileLoaded {
                    path: path.clone(),
                    buffer,
                    fingerprint,
                },
            };
            let _ = event_tx.send(event);
            wake.wake();
        }
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::IoError {
                operation: if reload_doc.is_some() {
                    "reload"
                } else {
                    "open"
                },
                path,
                message: err.to_string(),
            });
            wake.wake();
        }
    }
}

/// Máximo de entradas coletadas por listagem de diretório para o `PathPicker`.
const MAX_PICKER_DIR_ENTRIES: usize = 16_384;

fn handle_list_directory_for_picker(
    req_id: u64,
    dir: PathBuf,
    show_hidden: bool,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let read_dir = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::PickerDirListFailed {
                req_id,
                message: CompactString::new(err.to_string()),
            });
            wake.wake();
            return;
        }
    };

    let mut entries = Vec::with_capacity(64);
    for entry_res in read_dir {
        if entries.len() >= MAX_PICKER_DIR_ENTRIES {
            break;
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = entry.path();
        let file_name = entry.file_name();
        let name_lossy = file_name.to_string_lossy();
        let is_dot_hidden = name_lossy.starts_with('.');
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let meta_opt = if file_type.is_symlink() || cfg!(windows) {
            std::fs::metadata(&path).ok()
        } else {
            None
        };
        let is_dir = if file_type.is_dir() {
            true
        } else if file_type.is_symlink() {
            meta_opt.as_ref().is_some_and(std::fs::Metadata::is_dir)
        } else {
            false
        };
        let is_hidden = is_dot_hidden || is_os_hidden_attr(meta_opt.as_ref());
        if !show_hidden && is_hidden {
            continue;
        }
        entries.push(PickerDirEntry {
            name: CompactString::new(name_lossy.as_ref()),
            path,
            is_dir,
            is_hidden,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.name.cmp(&b.name))
    });

    let _ = event_tx.send(WorkerEvent::PickerDirListed {
        req_id,
        dir,
        entries,
    });
    wake.wake();
}

fn handle_load_session(
    store: &crate::session_store::SessionStore,
    workspace_root: PathBuf,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let workspace_root = std::fs::canonicalize(&workspace_root).unwrap_or(workspace_root);
    match store.open_workspace_session(&workspace_root) {
        Ok(outcome) => {
            let _ = event_tx.send(WorkerEvent::SessionLoaded {
                workspace_root,
                session_writer: outcome.session_writer,
                lock_guard: outcome.lock_guard,
                record: outcome.record,
                error: None,
            });
        }
        Err(err) => {
            // Em caso de `.ksess` corrompido (ex.: erro de BLAKE3), ainda adquire o lock
            // separadamente via fallback sem travar o startup do editor.
            let (session_writer, lock_guard) = match crate::session_store::try_acquire_session_lock(
                &store.session_file_paths(&workspace_root).2,
            ) {
                Ok(guard) => (guard.is_some(), guard),
                Err(_) => (false, None),
            };
            let _ = event_tx.send(WorkerEvent::SessionLoaded {
                workspace_root,
                session_writer,
                lock_guard,
                record: None,
                error: Some(err.to_string()),
            });
        }
    }
    wake.wake();
}

#[cfg(windows)]
fn is_os_hidden_attr(meta: Option<&std::fs::Metadata>) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    meta.is_some_and(|m| (m.file_attributes() & FILE_ATTRIBUTE_HIDDEN) != 0)
}

#[cfg(not(windows))]
const fn is_os_hidden_attr(_meta: Option<&std::fs::Metadata>) -> bool {
    false
}
