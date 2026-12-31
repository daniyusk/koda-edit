//! Pool enxuto de workers OS (`std::thread` + `crossbeam-channel`, zero runtime async).
//!
//! Submódulos estruturais:
//! - [`protocol`]: enums [`WorkerJob`] e [`WorkerEvent`].
//! - [`pool`]: [`WorkerHub`] e gerenciamento *lazy-spawn* das threads.
//! - [`io_worker`]: abertura/reload/save em streaming e notificações *push* do `BackgroundIndexer`.
//! - [`watcher_worker`]: `notify 9.0.0` no diretório pai com debounce explícito.

mod extensions_job;
mod external_diff_worker;
mod file_tree_worker;
mod launch;
pub(crate) use crate::fingerprint;
mod format_worker;
#[cfg(feature = "git")]
mod git_worker;
mod io_worker;
#[cfg(feature = "lsp")]
mod lsp_worker;
mod picker;
mod plugin_worker;
mod pool;
mod protocol;
#[cfg(feature = "git")]
mod scm_job;
mod search_worker;
mod spill_worker;
mod stdin_worker;
#[cfg(feature = "syntax")]
mod syntax_worker;
mod wal;
mod watcher_worker;
mod workspace_edit_worker;
mod workspace_replace;
mod workspace_search;

pub use plugin_worker::RegisteredPlugin;
pub use pool::WorkerHub;
pub use protocol::{WorkerEvent, WorkerJob};
pub use wal::{
    FileIntegrityAnchor, OsWalKeyStore, WalEngine, WalKeyStore, WalRecoveryOutcome,
    default_wal_dir, recover_wal_from_file, wal_file_path_for, wal_file_path_for_uuid,
};
pub use watcher_worker::should_ignore_watch_path;
use watcher_worker::{SelfSaveMap, record_self_save};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(feature = "git")]
use koda_git::GitTrust;

#[cfg(feature = "term")]
use crate::term_hub::TermJob;
use file_tree_worker::FileTreeJob;
use format_worker::{FormatJob, FormatRunTask};
#[cfg(feature = "git")]
use git_worker::GitJob;
#[cfg(feature = "lsp")]
use lsp_worker::LspJob;
use picker::PickerJob;
use plugin_worker::{PluginInvokeTask, PluginJob};
use search_worker::SearchJob;
use spill_worker::SpillJob;
#[cfg(feature = "syntax")]
use syntax_worker::SyntaxJob;
use wal::WalJob;
use watcher_worker::WatcherCmd;
use workspace_edit_worker::WorkspaceEditJob;
use workspace_search::WorkspaceSearchJob;

impl WorkerHub {
    /// Submete um [`WorkerJob`] para execução fora da thread principal.
    pub fn submit(&self, job: WorkerJob) {
        match job {
            WorkerJob::WatchParentDir {
                doc_id,
                parent_dir,
                file_name,
            } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::WatchDoc {
                        doc_id,
                        parent_dir,
                        file_name,
                    });
                }
            }
            WorkerJob::WatchConfig {
                parent_dir,
                file_name,
            } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::WatchConfig {
                        parent_dir,
                        file_name,
                    });
                }
            }
            WorkerJob::StartSearch {
                generation,
                doc_id,
                snapshot,
                pattern,
                case_sensitive,
                use_regex,
                max_matches,
            } => {
                self.active_search_gen.store(generation, Ordering::Relaxed);
                self.send_search(SearchJob::Search {
                    generation,
                    doc_id,
                    snapshot,
                    pattern,
                    case_sensitive,
                    use_regex,
                    max_matches,
                });
            }
            WorkerJob::CancelSearch { generation } => {
                self.active_search_gen.store(generation, Ordering::Relaxed);
            }
            WorkerJob::StartWorkspaceSearch(req) => {
                self.active_ws_search_gen
                    .store(req.search_gen, Ordering::Release);
                self.send_workspace_search(WorkspaceSearchJob::Search(req));
            }
            WorkerJob::CancelWorkspaceSearch { search_gen } => {
                self.active_ws_search_gen
                    .store(search_gen, Ordering::Release);
            }
            WorkerJob::StartReplaceAll {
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
                self.active_search_gen.store(generation, Ordering::Relaxed);
                self.send_search(SearchJob::ReplaceAll {
                    generation,
                    doc_id,
                    doc_rev,
                    snapshot,
                    pattern,
                    replacement,
                    case_sensitive,
                    use_regex,
                    ram_budget_bytes,
                });
            }
            WorkerJob::SetWorkspaceRoot { root } => {
                #[cfg(feature = "lsp")]
                if let Ok(mut lsp) = self.lsp_slot.lock() {
                    if let Some(ref tx) = lsp.slot.tx {
                        let _ = tx.send(LspJob::SetWorkspaceRoot(root.clone()));
                    } else {
                        lsp.pending_root = Some(root.clone());
                    }
                }
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::WatchWorkspaceTrust {
                        workspace_root: root.clone(),
                    });
                }
                #[cfg(feature = "git")]
                let git_already_spawned = if let Ok(mut git) = self.git_slot.lock() {
                    if let Some(ref tx) = git.slot.tx {
                        let _ = tx.send(GitJob::SetWorkspaceRoot { root: root.clone() });
                        true
                    } else {
                        git.pending_root = Some(root.clone());
                        false
                    }
                } else {
                    false
                };
                #[cfg(not(feature = "git"))]
                let git_already_spawned = false;
                if !git_already_spawned && let Some(ref tx) = self.io_tx {
                    let _ = tx.send(WorkerJob::SetWorkspaceRoot { root: root.clone() });
                }
                if let Ok(mut picker) = self.picker_slot.lock() {
                    if let Some(ref tx) = picker.slot.tx {
                        let _ = tx.send(PickerJob::SetWorkspaceRoot(root));
                    } else {
                        picker.pending_root = Some(root);
                    }
                }
            }
            WorkerJob::ClearWorkspaceRoot => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::ClearWorkspace);
                }
                #[cfg(feature = "lsp")]
                if let Ok(mut lsp) = self.lsp_slot.lock() {
                    lsp.pending_root = None;
                    lsp.pending_trust = None;
                    if let Some(ref tx) = lsp.slot.tx {
                        let _ = tx.send(LspJob::ClearWorkspace);
                    }
                }
                #[cfg(feature = "git")]
                if let Ok(mut git) = self.git_slot.lock() {
                    git.pending_root = None;
                    git.pending_trust = GitTrust::Restricted;
                    if let Some(ref tx) = git.slot.tx {
                        let _ = tx.send(GitJob::ClearWorkspace);
                    }
                }
                if let Ok(mut picker) = self.picker_slot.lock() {
                    picker.pending_root = None;
                    if let Some(ref tx) = picker.slot.tx {
                        let _ = tx.send(PickerJob::ClearWorkspaceRoot);
                    }
                }
                self.send_file_tree_if_spawned(FileTreeJob::ClearRoot);
            }
            WorkerJob::FilterPicker {
                generation,
                kind,
                query,
                max_visible,
            } => {
                self.active_picker_gen.store(generation, Ordering::Relaxed);
                self.send_picker(PickerJob::Filter {
                    generation,
                    kind,
                    query,
                    max_visible,
                });
            }
            WorkerJob::UpdateSyntax {
                doc_id,
                path,
                rev,
                snapshot,
                edits,
                full_reparse,
                max_bytes,
                max_line_bytes,
            } => {
                #[cfg(feature = "syntax")]
                {
                    let cancel = Arc::new(AtomicBool::new(false));
                    if let Ok(mut guard) = self.syntax_cancels.lock()
                        && let Some(prev) = guard.insert(doc_id, Arc::clone(&cancel))
                    {
                        prev.store(true, Ordering::Relaxed);
                    }
                    self.send_syntax(
                        SyntaxJob::Parse {
                            doc_id,
                            path,
                            rev,
                            snapshot,
                            edits,
                            full_reparse,
                            max_bytes,
                            max_line_bytes,
                            cancel,
                        },
                        true,
                    );
                }
                #[cfg(not(feature = "syntax"))]
                let _ = (
                    doc_id,
                    path,
                    rev,
                    snapshot,
                    edits,
                    full_reparse,
                    max_bytes,
                    max_line_bytes,
                );
            }
            WorkerJob::CloseSyntax { doc_id } => {
                #[cfg(feature = "syntax")]
                {
                    if let Ok(mut guard) = self.syntax_cancels.lock()
                        && let Some(prev) = guard.remove(&doc_id)
                    {
                        prev.store(true, Ordering::Relaxed);
                    }
                    self.send_syntax(SyntaxJob::CloseDoc { doc_id }, false);
                }
                #[cfg(not(feature = "syntax"))]
                let _ = doc_id;
            }
            #[cfg(feature = "syntax")]
            WorkerJob::DropSyntaxTree(tree) => {
                self.send_syntax(SyntaxJob::DropTree(tree), false);
            }
            WorkerJob::LspOpen { .. }
            | WorkerJob::LspDidChange { .. }
            | WorkerJob::LspDidSave { .. }
            | WorkerJob::LspClose { .. }
            | WorkerJob::LspRequest { .. }
            | WorkerJob::LspCancel { .. }
            | WorkerJob::RegisterLspServers { .. }
            | WorkerJob::SetLspWorkspaceTrust { .. }
            | WorkerJob::LspFormatFallback { .. } => self.submit_lsp(job),
            WorkerJob::PrepareWorkspaceEdit {
                tx_id,
                encoding,
                closed_edits,
                resource_ops,
            } => self.send_ws_edit(
                WorkspaceEditJob::Prepare {
                    tx_id,
                    encoding,
                    closed_edits,
                    resource_ops,
                },
                true,
            ),
            WorkerJob::CommitWorkspaceEdit { tx_id } => {
                self.send_ws_edit(WorkspaceEditJob::Commit { tx_id }, false);
            }
            WorkerJob::AbortWorkspaceEdit { tx_id } => {
                self.send_ws_edit(WorkspaceEditJob::Abort { tx_id }, false);
            }
            WorkerJob::ApplyWorkspaceReplace(req) => {
                self.send_ws_edit(WorkspaceEditJob::ApplyWorkspaceReplace(req), true);
            }
            #[cfg(feature = "syntax")]
            WorkerJob::RegisterSyntaxLanguages { languages } => {
                if let Ok(mut syn) = self.syntax_slot.lock() {
                    if let Some(ref tx) = syn.slot.tx {
                        let _ = tx.send(SyntaxJob::RegisterLanguages(languages));
                    } else if !languages.is_empty() {
                        syn.pending_languages.push(languages);
                    }
                }
            }
            WorkerJob::SetExtraPaletteCommands { commands } => {
                if let Ok(mut picker) = self.picker_slot.lock() {
                    if let Some(ref tx) = picker.slot.tx {
                        let _ = tx.send(PickerJob::SetExtraCommands(commands));
                    } else {
                        picker.pending_extra_commands = Some(commands);
                    }
                }
            }
            WorkerJob::FormatCli {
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
            } => {
                let cancel = Arc::new(AtomicBool::new(false));
                if let Ok(mut guard) = self.format_cancels.lock()
                    && let Some(prev) = guard.insert(doc_id, Arc::clone(&cancel))
                {
                    prev.store(true, Ordering::Relaxed);
                }
                self.send_format(FormatJob::Run(Box::new(FormatRunTask {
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
                })));
            }
            WorkerJob::CancelFormat { doc_id } => {
                if let Ok(mut guard) = self.format_cancels.lock()
                    && let Some(prev) = guard.remove(&doc_id)
                {
                    prev.store(true, Ordering::Relaxed);
                }
            }
            WorkerJob::RegisterPlugins { plugins } => {
                if let Ok(mut plug) = self.plugin_slot.lock() {
                    if let Some(ref tx) = plug.slot.tx {
                        let _ = tx.send(PluginJob::RegisterPlugins(plugins));
                    } else if !plugins.is_empty() {
                        plug.pending_plugins = Some(plugins);
                    } else {
                        plug.pending_plugins = None;
                    }
                }
            }
            WorkerJob::InvokePluginCommand {
                plugin_id,
                command_id,
                doc_id,
                expected_rev,
                workspace_root,
                trust_state,
                snapshot,
                selections,
            } => self.send_plugin(
                PluginJob::Invoke(Box::new(PluginInvokeTask {
                    plugin_id,
                    command_id,
                    doc_id,
                    expected_rev,
                    workspace_root,
                    trust_state,
                    snapshot,
                    selections,
                })),
                true,
            ),
            WorkerJob::GitSetTrust { .. }
            | WorkerJob::GitRefreshDocument { .. }
            | WorkerJob::GitCloseDocument { .. }
            | WorkerJob::GitRequestBlame { .. }
            | WorkerJob::GitRefreshStatus
            | WorkerJob::Scm(_) => self.submit_git(job),
            WorkerJob::FileTreeSetRoot { .. }
            | WorkerJob::FileTreeReadDir { .. }
            | WorkerJob::FileTreeWatchDir { .. }
            | WorkerJob::FileTreeUnwatchDir { .. }
            | WorkerJob::FileTreeCreateFile { .. }
            | WorkerJob::FileTreeCreateDir { .. }
            | WorkerJob::FileTreeRename { .. }
            | WorkerJob::FileTreeDelete { .. } => self.submit_file_tree(job),
            WorkerJob::TermSpawn { .. }
            | WorkerJob::TermInput { .. }
            | WorkerJob::TermResize { .. }
            | WorkerJob::TermScroll { .. }
            | WorkerJob::TermClose { .. } => self.submit_term(job),
            WorkerJob::SpillHistoryRevision {
                doc_id,
                rev_id,
                spill_epoch,
                changes,
                inverse,
            } => self.send_spill(SpillJob::SpillHistoryRevision {
                doc_id,
                rev_id,
                spill_epoch,
                changes,
                inverse,
            }),
            WorkerJob::PromoteUntitledBuffer {
                doc_id,
                doc_rev,
                snapshot,
            } => self.send_spill(SpillJob::PromoteUntitled {
                doc_id,
                doc_rev,
                snapshot,
            }),
            WorkerJob::WalConfigure { .. }
            | WorkerJob::WalAppend { .. }
            | WorkerJob::WalDocumentSaved { .. }
            | WorkerJob::WalDocumentClosed { .. }
            | WorkerJob::WalRecoverDocument { .. }
            | WorkerJob::WalRecoverUntitled { .. } => self.submit_wal(job),
            #[cfg(test)]
            WorkerJob::WalFlushNow(ack) => self.send_wal(WalJob::FlushNow(ack), false),
            other => {
                if let Some(ref tx) = self.io_tx {
                    let _ = tx.send(other);
                }
            }
        }
    }

    fn submit_lsp(&self, job: WorkerJob) {
        #[cfg(feature = "lsp")]
        match job {
            WorkerJob::LspOpen {
                doc_id,
                path,
                language_id,
                lsp_version,
                snapshot,
            } => {
                self.send_lsp(
                    LspJob::Open {
                        doc_id,
                        path,
                        language_id,
                        lsp_version,
                        snapshot,
                    },
                    true,
                );
            }
            WorkerJob::LspDidChange {
                doc_id,
                lsp_version,
                changes,
                snapshot,
            } => {
                self.send_lsp(
                    LspJob::DidChange {
                        doc_id,
                        lsp_version,
                        changes,
                        snapshot,
                    },
                    false,
                );
            }
            WorkerJob::LspDidSave { doc_id } => self.send_lsp(LspJob::DidSave { doc_id }, false),
            WorkerJob::LspClose { doc_id } => self.send_lsp(LspJob::Close { doc_id }, false),
            WorkerJob::LspRequest {
                doc_id,
                lsp_version,
                generation,
                kind,
                payload,
            } => {
                self.send_lsp(
                    LspJob::Request {
                        doc_id,
                        lsp_version,
                        generation,
                        kind,
                        payload,
                    },
                    true,
                );
            }
            WorkerJob::LspCancel {
                doc_id,
                kind,
                generation,
            } => {
                self.send_lsp(
                    LspJob::Cancel {
                        doc_id,
                        kind,
                        generation,
                    },
                    false,
                );
            }
            WorkerJob::RegisterLspServers { servers } => {
                if let Ok(mut lsp) = self.lsp_slot.lock() {
                    if let Some(ref tx) = lsp.slot.tx {
                        let _ = tx.send(LspJob::RegisterServers(servers));
                    } else {
                        lsp.pending_servers = Some(servers);
                    }
                }
            }
            WorkerJob::SetLspWorkspaceTrust {
                workspace_root,
                trusted,
            } => {
                if let Ok(mut lsp) = self.lsp_slot.lock() {
                    if let Some(ref tx) = lsp.slot.tx {
                        let _ = tx.send(LspJob::SetWorkspaceTrust {
                            workspace_root,
                            trusted,
                        });
                    } else {
                        lsp.pending_trust = Some((workspace_root, trusted));
                    }
                }
            }
            WorkerJob::LspFormatFallback {
                doc_id,
                expected_rev,
                range,
                trigger,
                tab_size,
                insert_spaces,
            } => {
                self.send_lsp(
                    LspJob::FormatFallback {
                        doc_id,
                        expected_rev,
                        range,
                        trigger,
                        tab_size,
                        insert_spaces,
                    },
                    true,
                );
            }
            _ => {}
        }
        #[cfg(not(feature = "lsp"))]
        let _ = job;
    }

    fn submit_git(&self, job: WorkerJob) {
        #[cfg(feature = "git")]
        match job {
            WorkerJob::GitSetTrust { trusted } => {
                let trust = if trusted {
                    GitTrust::Trusted
                } else {
                    GitTrust::Restricted
                };
                let should_spawn = self.git_slot.lock().is_ok_and(|mut git| {
                    git.pending_trust = trust;
                    git.slot.tx.is_some() || trust.is_trusted()
                });
                if should_spawn {
                    self.send_git(GitJob::SetTrust { trust }, true);
                }
            }
            WorkerJob::GitRefreshDocument {
                doc_id,
                path,
                rev,
                snapshot,
                max_bytes,
                max_line_bytes,
                force_reload_base,
            } => self.send_git(
                GitJob::RefreshDocument {
                    doc_id,
                    path,
                    rev,
                    snapshot,
                    max_bytes,
                    max_line_bytes,
                    force_reload_base,
                },
                true,
            ),
            WorkerJob::GitCloseDocument { doc_id } => {
                self.send_git(GitJob::CloseDocument { doc_id }, false);
            }
            WorkerJob::GitRequestBlame {
                doc_id,
                path,
                rev,
                snapshot,
                line_0based,
            } => self.send_git(
                GitJob::RequestBlame {
                    doc_id,
                    path,
                    rev,
                    snapshot,
                    line_0based,
                },
                true,
            ),
            WorkerJob::GitRefreshStatus => self.send_git(GitJob::RefreshStatus, true),
            WorkerJob::Scm(req) => self.send_git(GitJob::Scm(req), true),
            _ => {}
        }
        #[cfg(not(feature = "git"))]
        if let WorkerJob::Scm(req) = job {
            let _ = self
                .event_tx
                .send(WorkerEvent::Scm(unavailable_scm_response(req)));
            self.wake.wake();
        }
    }

    fn submit_file_tree(&self, job: WorkerJob) {
        match job {
            WorkerJob::FileTreeSetRoot { root, open_sidebar } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::SetTreeRoot { root: root.clone() });
                }
                self.send_file_tree(FileTreeJob::SetRoot { root, open_sidebar });
            }
            WorkerJob::FileTreeReadDir {
                node_id,
                path,
                ancestor_file_ids,
                generation,
            } => self.send_file_tree(FileTreeJob::ReadDir {
                node_id,
                path,
                ancestor_file_ids,
                generation,
            }),
            WorkerJob::FileTreeWatchDir { path } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::WatchTreeDir { dir: path });
                }
            }
            WorkerJob::FileTreeUnwatchDir { path } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::UnwatchTreeDir { dir: path });
                }
            }
            WorkerJob::FileTreeCreateFile { path } => {
                self.send_file_tree(FileTreeJob::CreateFile { path });
            }
            WorkerJob::FileTreeCreateDir { path } => {
                self.send_file_tree(FileTreeJob::CreateDir { path });
            }
            WorkerJob::FileTreeRename { from, to } => {
                self.send_file_tree(FileTreeJob::Rename { from, to });
            }
            WorkerJob::FileTreeDelete { path, permanent } => {
                self.send_file_tree(FileTreeJob::Delete { path, permanent });
            }
            _ => {}
        }
    }

    fn submit_term(&self, job: WorkerJob) {
        #[cfg(feature = "term")]
        match job {
            WorkerJob::TermSpawn {
                term_id,
                cols,
                rows,
                cwd,
                shell,
                max_scrollback_bytes,
            } => self.send_term(
                TermJob::Spawn {
                    term_id,
                    cols,
                    rows,
                    cwd,
                    shell,
                    max_scrollback_bytes,
                },
                true,
            ),
            WorkerJob::TermInput { term_id, bytes } => {
                self.send_term(TermJob::Input { term_id, bytes }, false);
            }
            WorkerJob::TermResize {
                term_id,
                cols,
                rows,
            } => {
                self.send_term(
                    TermJob::Resize {
                        term_id,
                        cols,
                        rows,
                    },
                    false,
                );
            }
            WorkerJob::TermScroll {
                term_id,
                scrollback_offset,
            } => self.send_term(
                TermJob::Scroll {
                    term_id,
                    scrollback_offset,
                },
                false,
            ),
            WorkerJob::TermClose { term_id } => {
                self.send_term(TermJob::Close { term_id }, false);
            }
            _ => {}
        }
        #[cfg(not(feature = "term"))]
        if let WorkerJob::TermSpawn { term_id, .. } = job {
            let _ = self.event_tx.send(WorkerEvent::TermExited {
                term_id,
                exit_code: None,
            });
            self.wake.wake();
        }
    }

    fn submit_wal(&self, job: WorkerJob) {
        match job {
            WorkerJob::WalConfigure {
                mode,
                flush_interval_ms,
            } => self.send_wal(
                WalJob::Configure {
                    mode,
                    flush_interval: Duration::from_millis(flush_interval_ms),
                },
                false,
            ),
            WorkerJob::WalAppend {
                doc_id,
                path,
                wal_uuid,
                changeset,
            } => self.send_wal(
                WalJob::Append {
                    doc_id,
                    path,
                    wal_uuid,
                    changeset,
                },
                true,
            ),
            WorkerJob::WalDocumentSaved { doc_id, path } => {
                self.send_wal(WalJob::DocumentSaved { doc_id, path }, true);
            }
            WorkerJob::WalDocumentClosed { doc_id } => {
                self.send_wal(WalJob::DocumentClosed { doc_id }, false);
            }
            WorkerJob::WalRecoverDocument { doc_id, path } => {
                self.send_wal(WalJob::RecoverDocument { doc_id, path }, true);
            }
            WorkerJob::WalRecoverUntitled { doc_id, wal_uuid } => {
                self.send_wal(WalJob::RecoverUntitled { doc_id, wal_uuid }, true);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use koda_text::{BufferSnapshot, TIER2_THRESHOLD_BYTES, TextBuffer};

    use crate::CoalescedWaker;

    fn wait_for_event<T>(
        pool: &WorkerHub,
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
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    }

    #[test]
    fn etapa4_lazy_workers_keep_startup_threads_at_or_below_four_and_base_blob_shares_arc() {
        let wake = CoalescedWaker::for_test(Arc::new(AtomicUsize::new(0)));
        let mut pool = WorkerHub::start(wake);

        // No arranque: apenas `2× io` + `1× watcher` = 3 threads OS (<= 4).
        assert!(
            pool.spawned_thread_count() <= 4,
            "esperado <= 4 threads iniciais, obtido {}",
            pool.spawned_thread_count()
        );
        assert_eq!(pool.spawned_thread_count(), 3);

        let tmp_dir = std::env::temp_dir();
        pool.submit(WorkerJob::SetWorkspaceRoot {
            root: tmp_dir.clone(),
        });
        pool.submit(WorkerJob::RegisterPlugins {
            plugins: Vec::new(),
        });
        pool.submit(WorkerJob::RegisterLspServers {
            servers: Vec::new(),
        });
        pool.submit(WorkerJob::SetLspWorkspaceTrust {
            workspace_root: tmp_dir,
            trusted: false,
        });
        assert_eq!(
            pool.spawned_thread_count(),
            3,
            "configurações passivas não devem spawnar lsp/git/plugin/picker/search/format/ws-edit"
        );

        let buf = TextBuffer::from_str("hello world\n");
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let docs = koda_core::EditorCore::new();
        let doc_id = docs.workspace().active_document_id().expect("doc");
        pool.submit(WorkerJob::StartSearch {
            generation: 1,
            doc_id,
            snapshot: snap,
            pattern: "hello".to_owned(),
            case_sensitive: true,
            use_regex: false,
            max_matches: 16,
        });
        assert_eq!(pool.spawned_thread_count(), 4);
        let found = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::SearchResults { matches, .. } => Some(matches),
            _ => None,
        })
        .expect("lazy search worker must respond");
        assert_eq!(found.len(), 1);

        #[cfg(feature = "git")]
        {
            let git_blob = koda_git::BaseBlob::new("linha 1\nlinha 2\n".to_owned());
            let core_blob = koda_core::BaseBlob::from_shared_parts(
                git_blob.text_arc(),
                git_blob.line_starts_arc(),
            );
            assert!(Arc::ptr_eq(&git_blob.text_arc(), &core_blob.text_arc()));
            assert_eq!(git_blob.as_str(), core_blob.as_str());
        }

        pool.shutdown();
    }

    #[test]
    fn tier2_open_pushes_indexing_updates_without_monitor_thread_or_polling() {
        let dir = std::env::temp_dir().join(format!("koda_push_index_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("tier2_push.txt");

        {
            let mut file = std::fs::File::create(&path).expect("create tier2 file");
            let chunk = "0123456789abcdef0123456789abcdef\r\n".repeat(32_768); // > 1 MiB
            let target = TIER2_THRESHOLD_BYTES + 2 * 1024 * 1024;
            let mut written = 0usize;
            while written < target {
                file.write_all(chunk.as_bytes()).expect("write chunk");
                written += chunk.len();
            }
            file.flush().expect("flush");
        }

        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake = CoalescedWaker::for_test(Arc::clone(&wake_count));
        let mut pool = WorkerHub::start(wake.clone());
        assert_eq!(pool.spawned_thread_count(), 3);

        pool.submit(WorkerJob::OpenFile { path: path.clone() });
        let mut buf = wait_for_event(&pool, Duration::from_secs(5), |ev| match ev {
            WorkerEvent::FileLoaded {
                path: p, buffer, ..
            } if p == path => Some(buffer),
            _ => None,
        })
        .expect("FileLoaded");

        assert!(buf.is_tier2());
        assert_eq!(pool.spawned_thread_count(), 3);

        // Aguarda eventos *push* `WorkerEvent::IndexingUpdated` até conclusão completa.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !buf.is_fully_indexed() && Instant::now() < deadline {
            wake.acknowledge();
            if let Some(WorkerEvent::IndexingUpdated) = pool.try_recv() {
                let _ = buf.sync_indexing();
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(
            buf.is_fully_indexed(),
            "BackgroundIndexer deve notificar até conclusão via push"
        );
        assert!(wake_count.load(Ordering::SeqCst) >= 2);
        assert_eq!(pool.spawned_thread_count(), 3);

        drop(buf);
        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tier2_open_cancellation_stops_push_notifications_cleanly() {
        let dir = std::env::temp_dir().join(format!("koda_push_cancel_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("tier2_cancel.txt");

        {
            let mut file = std::fs::File::create(&path).expect("create tier2 file");
            let chunk = "linha de cancelamento push indexing\n".repeat(32_768);
            let target = TIER2_THRESHOLD_BYTES + 4 * 1024 * 1024;
            let mut written = 0usize;
            while written < target {
                file.write_all(chunk.as_bytes()).expect("write chunk");
                written += chunk.len();
            }
        }

        let wake = CoalescedWaker::for_test(Arc::new(AtomicUsize::new(0)));
        let mut pool = WorkerHub::start(wake);
        pool.submit(WorkerJob::OpenFile { path: path.clone() });

        let buf = wait_for_event(&pool, Duration::from_secs(5), |ev| match ev {
            WorkerEvent::FileLoaded {
                path: p, buffer, ..
            } if p == path => Some(buffer),
            _ => None,
        })
        .expect("FileLoaded");
        let observer = buf.indexing_observer().expect("observer");
        drop(buf);

        assert!(
            observer.progress().is_none(),
            "IndexingObserver deve retornar None imediatamente após fechar buffer"
        );
        drop(observer);

        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Resposta imediata quando o binário foi compilado sem o subsistema Git.
#[cfg(not(feature = "git"))]
fn unavailable_scm_response(req: koda_core::ScmRequest) -> koda_core::ScmResponse {
    use koda_core::{ScmFailure, ScmRequest, ScmResponse, ScmWriteOp};
    let fail = || ScmFailure::Failed("Git support is not included in this build".into());
    match req {
        ScmRequest::Refresh => ScmResponse::Status(Err(fail())),
        ScmRequest::Branches => ScmResponse::Branches(Err(fail())),
        ScmRequest::Stage(_) | ScmRequest::ApplyHunk { stage: true, .. } => ScmResponse::Write {
            op: ScmWriteOp::Stage,
            result: Err(fail()),
        },
        ScmRequest::Unstage(_) | ScmRequest::ApplyHunk { stage: false, .. } => ScmResponse::Write {
            op: ScmWriteOp::Unstage,
            result: Err(fail()),
        },
        ScmRequest::Commit { .. } => ScmResponse::Write {
            op: ScmWriteOp::Commit,
            result: Err(fail()),
        },
        ScmRequest::Switch { .. } => ScmResponse::Write {
            op: ScmWriteOp::Switch,
            result: Err(fail()),
        },
        ScmRequest::Diff { kind, path } => ScmResponse::Diff {
            kind,
            path,
            result: Err(fail()),
        },
        ScmRequest::Log {
            generation, skip, ..
        } => ScmResponse::Log {
            generation,
            skip,
            result: Err(fail()),
            exhausted: true,
        },
        ScmRequest::CommitFiles { oid } => ScmResponse::CommitFiles {
            oid,
            result: Err(fail()),
        },
    }
}
