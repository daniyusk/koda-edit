//! Testes de integração para `WorkerHub`, watcher de diretório pai,
//! `FileTreeWorker` adaptativo e suíte empírica Fase 6A.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use koda_core::{Arena, Document, DocumentId, ThemePreset};
use koda_runtime::workers::should_ignore_watch_path;
use koda_runtime::{CoalescedWaker, WakeSignal, WorkerEvent, WorkerHub, WorkerJob};

fn test_waker() -> (CoalescedWaker, Arc<AtomicUsize>) {
    struct CounterSignal(Arc<AtomicUsize>);
    impl WakeSignal for CounterSignal {
        fn signal(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let counter = Arc::new(AtomicUsize::new(0));
    (
        CoalescedWaker::new(Arc::new(CounterSignal(Arc::clone(&counter)))),
        counter,
    )
}

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("koda_workers_integ_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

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
        thread::sleep(Duration::from_millis(15));
    }
    None
}

#[test]
fn ignores_noisy_directories_in_watch_filter() {
    assert!(should_ignore_watch_path(Path::new("/repo/.git/index.lock")));
    assert!(should_ignore_watch_path(Path::new(
        "/repo/target/debug/koda"
    )));
    assert!(should_ignore_watch_path(Path::new(
        "/repo/node_modules/pkg/a.js"
    )));
    assert!(!should_ignore_watch_path(Path::new("/repo/src/main.rs")));
}

#[test]
fn worker_pool_opens_saves_atomically_and_watches_parent_dir_through_atomic_rename() {
    let dir = temp_test_dir("roundtrip");
    let file_path = dir.join("sample.txt");
    std::fs::write(&file_path, "olá mundo\r\nlinha 2").expect("seed file");

    let (wake, wake_count) = test_waker();
    let mut pool = WorkerHub::start(wake.clone());

    pool.submit(WorkerJob::OpenFile {
        path: file_path.clone(),
    });
    let loaded_buf = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
        WorkerEvent::FileLoaded { path, buffer, .. } if path == file_path => Some(buffer),
        _ => None,
    })
    .expect("FileLoaded event");
    assert_eq!(loaded_buf.to_string(), "olá mundo\r\nlinha 2");
    assert!(wake_count.load(Ordering::SeqCst) >= 1);

    let mut arena: Arena<DocumentId, Document> = Arena::new();
    let doc_id = arena.insert_with(|id| {
        Document::from_text(
            id,
            "conteúdo salvo atomicamente 🎉",
            Some(file_path.clone()),
        )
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
        WorkerEvent::SaveCompleted {
            doc_id: id, rev, ..
        } if id == doc_id => Some(rev),
        _ => None,
    })
    .expect("SaveCompleted event");
    assert_eq!(saved_rev, 0);
    assert_eq!(
        std::fs::read_to_string(&file_path).expect("read saved"),
        "conteúdo salvo atomicamente 🎉"
    );

    pool.submit(WorkerJob::WatchParentDir {
        doc_id,
        parent_dir: dir.clone(),
        file_name: CompactString::const_new("sample.txt"),
    });
    thread::sleep(Duration::from_millis(1300));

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

#[test]
fn config_parent_dir_watcher_hot_reloads_valid_toml_and_reports_syntax_errors() {
    let dir = temp_test_dir("config_hot_reload");
    let cfg_path = dir.join("config.toml");
    std::fs::write(&cfg_path, "[editor]\ntheme = \"dark\"\n").expect("seed config");

    let (wake, _) = test_waker();
    let mut pool = WorkerHub::start(wake);
    pool.submit(WorkerJob::WatchConfig {
        parent_dir: dir.clone(),
        file_name: CompactString::const_new("config.toml"),
    });
    thread::sleep(Duration::from_millis(150));

    let tmp = dir.join(".config.toml.tmp");
    std::fs::write(&tmp, "[editor]\ntheme = \"light\"\ntab_size = 2\n").expect("write tmp");
    std::fs::rename(&tmp, &cfg_path).expect("rename valid config");

    let reloaded = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
        WorkerEvent::ConfigReloaded { config } => Some(config),
        _ => None,
    })
    .expect("ConfigReloaded event");
    assert_eq!(reloaded.theme, ThemePreset::Light);
    assert_eq!(reloaded.tab_size, 2);

    std::fs::write(&cfg_path, "[editor]\ntab_size = \"bad\"\n").expect("write invalid");
    let diags = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
        WorkerEvent::ConfigError { diagnostics, .. } => Some(diagnostics),
        _ => None,
    })
    .expect("ConfigError event");
    assert!(diags.iter().any(|d| d.line == 2));

    pool.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_tree_worker_and_adaptive_watcher_detect_expanded_dir_changes_and_ignore_collapsed() {
    let dir = temp_test_dir("tree_adaptive_watch");
    let sub_a = dir.join("sub_a");
    let sub_b = dir.join("sub_b");
    std::fs::create_dir_all(&sub_a).expect("sub_a");
    std::fs::create_dir_all(&sub_b).expect("sub_b");
    std::fs::write(sub_a.join("one.rs"), "fn one() {}").expect("one");

    let (wake, _) = test_waker();
    let mut pool = WorkerHub::start(wake);

    pool.submit(WorkerJob::FileTreeSetRoot {
        root: dir.clone(),
        open_sidebar: true,
    });
    let root_entries = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
        WorkerEvent::FileTreeRootLoaded { entries, .. } => Some(entries),
        _ => None,
    })
    .expect("FileTreeRootLoaded");
    assert_eq!(root_entries.len(), 2);

    pool.submit(WorkerJob::FileTreeWatchDir {
        path: sub_a.clone(),
    });
    thread::sleep(Duration::from_millis(120));

    std::fs::write(sub_a.join("added.rs"), "fn added() {}").expect("added");
    let changed = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
        WorkerEvent::FileTreeDirsChanged { dirs } => Some(dirs),
        _ => None,
    });
    assert!(
        changed.is_some(),
        "adaptive watcher must emit FileTreeDirsChanged for expanded directory"
    );

    pool.submit(WorkerJob::FileTreeUnwatchDir {
        path: sub_a.clone(),
    });
    thread::sleep(Duration::from_millis(120));

    std::fs::write(sub_b.join("ignored_ev.rs"), "fn x() {}").expect("sub_b file");
    let unexpected = wait_for_event(&pool, Duration::from_millis(350), |ev| match ev {
        WorkerEvent::FileTreeDirsChanged { dirs } if dirs.iter().any(|d| d.ends_with("sub_b")) => {
            Some(dirs)
        }
        _ => None,
    });
    assert!(
        unexpected.is_none(),
        "collapsed directory must not trigger FileTreeDirsChanged"
    );

    pool.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "git")]
#[test]
#[ignore = "benchmark empírico --release executado sob demanda para docs/benchmarks/baseline-phase6a-v0.6.md"]
fn phase6a_empirical_release_baseline() {
    use koda_core::{Action, CoreEffect, EditorCore, InputEvent, TrustState};
    use koda_text::{MonospaceMeasurer, TextBuffer};

    fn sample_rss_kib() -> (u64, u64) {
        #[cfg(windows)]
        {
            let pid = std::process::id();
            let out = std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!(
                        "$p = Get-Process -Id {pid}; Write-Output \"$($p.WorkingSet64) $($p.PrivateMemorySize64)\""
                    ),
                ])
                .output()
                .ok();
            if let Some(o) = out {
                let s = String::from_utf8_lossy(&o.stdout);
                let mut it = s.split_whitespace();
                let ws = it.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                let pv = it.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                return (ws / 1024, pv / 1024);
            }
            (0, 0)
        }
        #[cfg(not(windows))]
        {
            (0, 0)
        }
    }

    fn count_git_processes() -> usize {
        #[cfg(windows)]
        {
            let out = std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    "@(Get-Process -Name git -ErrorAction SilentlyContinue).Count",
                ])
                .output()
                .ok();
            out.and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
                .unwrap_or(0)
        }
        #[cfg(not(windows))]
        {
            0
        }
    }

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf();
    let large_file = repo_root
        .join("crates")
        .join("koda-core")
        .join("src")
        .join("editor")
        .join("actions.rs");

    let (ws0, pv0) = sample_rss_kib();
    let git_before = count_git_processes();
    println!(
        "PHASE6A_STAGE stage=0_baseline ws_mib={:.2} priv_mib={:.2} git_procs={git_before}",
        ws0 as f64 / 1024.0,
        pv0 as f64 / 1024.0
    );

    let measurer = MonospaceMeasurer::default();
    let mut editor = EditorCore::new();
    editor.set_trust_state(TrustState::Trusted);
    let (wake, _) = test_waker();
    let mut pool = WorkerHub::start(wake);

    let t_root = Instant::now();
    pool.submit(WorkerJob::SetWorkspaceRoot {
        root: repo_root.clone(),
    });
    pool.submit(WorkerJob::GitSetTrust { trusted: true });
    pool.submit(WorkerJob::FileTreeSetRoot {
        root: repo_root.clone(),
        open_sidebar: true,
    });

    let root_ev = wait_for_event(&pool, Duration::from_secs(5), |ev| match ev {
        WorkerEvent::FileTreeRootLoaded {
            root,
            root_file_id,
            entries,
            open_sidebar,
        } => Some((root, root_file_id, entries, open_sidebar)),
        _ => None,
    })
    .expect("root loaded");
    let root_ms = t_root.elapsed().as_secs_f64() * 1000.0;
    let init_effs = editor.dispatch(
        InputEvent::FileTreeSetRoot {
            root: root_ev.0,
            root_file_id: root_ev.1,
            entries: root_ev.2,
            open_sidebar: root_ev.3,
        },
        &measurer,
    );
    for eff in init_effs {
        if let CoreEffect::Runtime(koda_core::RuntimeEffect::FileTreeReadDir {
            node_id,
            path,
            ancestor_file_ids,
            generation,
        }) = eff
        {
            pool.submit(WorkerJob::FileTreeReadDir {
                node_id,
                path,
                ancestor_file_ids,
                generation,
            });
        }
    }

    if let Some((head, file_masks, dir_masks)) =
        wait_for_event(&pool, Duration::from_secs(5), |ev| match ev {
            WorkerEvent::GitStatusUpdated {
                head,
                file_masks,
                dir_masks,
            } => Some((head, file_masks, dir_masks)),
            _ => None,
        })
    {
        editor.dispatch(
            InputEvent::GitStatusUpdated {
                head,
                file_masks,
                dir_masks,
            },
            &measurer,
        );
    }

    let (ws1, pv1) = sample_rss_kib();
    println!(
        "PHASE6A_STAGE stage=1_root_open root_ms={root_ms:.2} arena_nodes={} visible_rows={} ws_mib={:.2} priv_mib={:.2}",
        editor.file_tree().live_node_count(),
        editor.file_tree().visible_rows().len(),
        ws1 as f64 / 1024.0,
        pv1 as f64 / 1024.0
    );

    let t_expand = Instant::now();
    let mut expanded_count = 0usize;
    let mut watch_count = 0usize;
    for _round in 0..4 {
        let dirs_to_expand: Vec<koda_core::NodeId> = editor
            .file_tree()
            .visible_rows()
            .iter()
            .copied()
            .filter(|&nid| {
                editor.file_tree().node(nid).is_some_and(|n| {
                    n.is_dir() && !n.is_expanded() && !n.is_ignored() && !n.is_symlink()
                })
            })
            .collect();
        if dirs_to_expand.is_empty() {
            break;
        }
        let mut pending = 0usize;
        for nid in dirs_to_expand {
            let (req, watches) = editor.file_tree_mut().expand_dir(nid);
            for w in watches {
                watch_count += 1;
                pool.submit(WorkerJob::FileTreeWatchDir { path: w });
            }
            if let Some(r) = req {
                expanded_count += 1;
                pending += 1;
                pool.submit(WorkerJob::FileTreeReadDir {
                    node_id: r.node_id.0,
                    path: r.path,
                    ancestor_file_ids: r.ancestor_file_ids,
                    generation: r.generation,
                });
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while pending > 0 && Instant::now() < deadline {
            if let Some(WorkerEvent::FileTreeDirLoaded {
                node_id,
                path,
                generation,
                dir_file_id,
                entries,
                symlink_cycle,
                error,
            }) = pool.try_recv()
            {
                pending -= 1;
                let effs = editor.dispatch(
                    InputEvent::FileTreeDirLoaded {
                        node_id,
                        path,
                        generation,
                        dir_file_id,
                        entries,
                        symlink_cycle,
                        error,
                    },
                    &measurer,
                );
                for eff in effs {
                    match eff {
                        CoreEffect::Runtime(koda_core::RuntimeEffect::FileTreeWatchDir {
                            path,
                        }) => {
                            watch_count += 1;
                            pool.submit(WorkerJob::FileTreeWatchDir { path });
                        }
                        CoreEffect::Runtime(koda_core::RuntimeEffect::FileTreeReadDir {
                            node_id,
                            path,
                            ancestor_file_ids,
                            generation,
                        }) => {
                            expanded_count += 1;
                            pending += 1;
                            pool.submit(WorkerJob::FileTreeReadDir {
                                node_id,
                                path,
                                ancestor_file_ids,
                                generation,
                            });
                        }
                        _ => {}
                    }
                }
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
    let expand_ms = t_expand.elapsed().as_secs_f64() * 1000.0;

    let t_filter = Instant::now();
    editor.file_tree_mut().start_filter();
    editor
        .file_tree_mut()
        .filter_input_mut()
        .insert_str("editor");
    editor.file_tree_mut().rebuild_filtered_rows();
    let filter_us = t_filter.elapsed().as_micros();
    let filter_hits = editor.file_tree().display_row_count();
    editor.file_tree_mut().clear_filter();

    let t_frame = Instant::now();
    let frame = editor.build_render_frame((1280.0, 800.0), &measurer);
    let sidebar_frame_us = t_frame.elapsed().as_micros();
    let projected_sidebar_rows = frame.sidebar.as_ref().map_or(0, |s| s.rows.len());

    let (ws2, pv2) = sample_rss_kib();
    println!(
        "PHASE6A_STAGE stage=2_sidebar_expanded dirs_expanded={expanded_count} watches_reg={watch_count} expand_ms={expand_ms:.2} arena_nodes={} arena_kib={:.2} visible_rows={} projected_rows={projected_sidebar_rows} filter_us={filter_us} filter_hits={filter_hits} frame_us={sidebar_frame_us} ws_mib={:.2} priv_mib={:.2}",
        editor.file_tree().live_node_count(),
        (editor.file_tree().arena_len() * std::mem::size_of::<koda_core::TreeNode>()) as f64
            / 1024.0,
        editor.file_tree().visible_rows().len(),
        ws2 as f64 / 1024.0,
        pv2 as f64 / 1024.0
    );

    let t_git = Instant::now();
    let buf = TextBuffer::open_file(&large_file).expect("open editor.rs");
    let file_bytes = buf.len();
    let file_lines = buf.line_count();
    let open_effs = editor.dispatch(
        InputEvent::FileLoaded {
            path: large_file.clone(),
            buffer: buf,
        },
        &measurer,
    );
    for eff in open_effs {
        if let CoreEffect::Runtime(koda_core::RuntimeEffect::GitRefreshDocument {
            doc_id,
            path,
            rev,
            snapshot,
            max_bytes,
            max_line_bytes,
            force_reload_base,
        }) = eff
        {
            pool.submit(WorkerJob::GitRefreshDocument {
                doc_id,
                path,
                rev,
                snapshot,
                max_bytes,
                max_line_bytes,
                force_reload_base,
            });
        }
    }
    let hunks_ev = wait_for_event(&pool, Duration::from_secs(10), |ev| match ev {
        WorkerEvent::GitHunksUpdated { doc_id, rev, index } => Some((doc_id, rev, index)),
        _ => None,
    })
    .expect("GitHunksUpdated");
    let gutter_diff_ms = t_git.elapsed().as_secs_f64() * 1000.0;
    let hunk_count = hunks_ev.2.as_ref().map_or(0, |idx| idx.hunks().len());
    editor.dispatch(
        InputEvent::GitHunksUpdated {
            doc_id: hunks_ev.0,
            rev: hunks_ev.1,
            index: hunks_ev.2,
        },
        &measurer,
    );

    let t_blame = Instant::now();
    let blame_effs = editor.dispatch(InputEvent::Action(Action::ToggleInlineBlame), &measurer);
    for eff in blame_effs {
        if let CoreEffect::Runtime(koda_core::RuntimeEffect::GitRequestBlame {
            doc_id,
            path,
            rev,
            snapshot,
            line_0based,
        }) = eff
        {
            pool.submit(WorkerJob::GitRequestBlame {
                doc_id,
                path,
                rev,
                snapshot,
                line_0based,
            });
        }
    }
    let blame_ev = wait_for_event(&pool, Duration::from_secs(10), |ev| match ev {
        WorkerEvent::GitBlameReady {
            doc_id,
            rev,
            line_0based,
            blame,
        } => Some((doc_id, rev, line_0based, blame)),
        _ => None,
    })
    .expect("GitBlameReady");
    let blame_ms = t_blame.elapsed().as_secs_f64() * 1000.0;
    editor.dispatch(
        InputEvent::GitBlameReady {
            doc_id: blame_ev.0,
            rev: blame_ev.1,
            line_0based: blame_ev.2,
            blame: blame_ev.3,
        },
        &measurer,
    );

    let (ws3, pv3) = sample_rss_kib();
    println!(
        "PHASE6A_STAGE stage=3_git_diff_and_blame file_bytes={file_bytes} file_lines={file_lines} hunks={hunk_count} gutter_diff_ms={gutter_diff_ms:.2} blame_ms={blame_ms:.2} ws_mib={:.2} priv_mib={:.2}",
        ws3 as f64 / 1024.0,
        pv3 as f64 / 1024.0
    );

    let t_fold = Instant::now();
    editor.dispatch(InputEvent::Action(Action::FoldAll), &measurer);
    let fold_all_us = t_fold.elapsed().as_micros();
    let active_folds = editor
        .workspace()
        .active_document_id()
        .and_then(|id| editor.workspace().document(id))
        .map_or(0, |d| d.fold_snapshot().merged_folds().len());
    let t_fold_frame = Instant::now();
    let folded_frame = editor.build_render_frame((1280.0, 800.0), &measurer);
    let folded_frame_us = t_fold_frame.elapsed().as_micros();
    assert!(!folded_frame.panes.is_empty());

    let (ws4, pv4) = sample_rss_kib();
    println!(
        "PHASE6A_STAGE stage=4_nested_folds merged_folds={active_folds} fold_all_us={fold_all_us} folded_frame_us={folded_frame_us} ws_mib={:.2} priv_mib={:.2}",
        ws4 as f64 / 1024.0,
        pv4 as f64 / 1024.0
    );

    let top_dirs: Vec<koda_core::NodeId> = editor
        .file_tree()
        .children_of(koda_core::NodeId::ROOT)
        .to_vec();
    let mut unwatch_count = 0usize;
    for nid in top_dirs {
        for path in editor.file_tree_mut().collapse_dir(nid) {
            unwatch_count += 1;
            pool.submit(WorkerJob::FileTreeUnwatchDir { path });
        }
    }
    assert!(editor.file_tree().expanded_subdir_paths().is_empty());
    pool.shutdown();
    thread::sleep(Duration::from_millis(100));

    let git_after = count_git_processes();
    let (ws5, pv5) = sample_rss_kib();
    println!(
        "PHASE6A_STAGE stage=5_collapsed_shutdown unwatch_emitted={unwatch_count} git_procs_before={git_before} git_procs_after={git_after} ws_mib={:.2} priv_mib={:.2}",
        ws5 as f64 / 1024.0,
        pv5 as f64 / 1024.0
    );
    assert_eq!(
        git_after, git_before,
        "zero lingering git processes after shutdown"
    );
}
