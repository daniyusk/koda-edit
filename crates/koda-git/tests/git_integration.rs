//! Testes unitários e de integração da crate `koda-git` (Etapa 6A.2).
//!
//! Valida:
//! - contrato de 16 bytes de `GitHunk`;
//! - descoberta e leitura passiva de `.git/HEAD` em Rust puro (branch, detached HEAD,
//!   linked worktree e rejeição de `gitdir:` malicioso);
//! - bloqueio total *fail-closed* em `GitTrust::Restricted`;
//! - execução endurecida em `GitTrust::Trusted` (`cat-file --batch-command -Z`,
//!   fallback `git show :0:<path>`, rejeição de blob > limite e binário nos primeiros 8 KiB,
//!   `status --porcelain=v2 -z -unormal` com propagação `dir_masks`, `blame --porcelain
//!   --contents -` absorvendo `BrokenPipe`, cache LRU de 128 entradas e zero zumbis);
//! - motor `imara-diff 0.2.0` com normalização CRLF e portão `O(1)` via `TextSummary`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use koda_git::{
    BaseBlob, BlameLruCache, GIT_STATUS_ADDED, GIT_STATUS_DELETED, GIT_STATUS_MODIFIED,
    GIT_STATUS_RENAMED, GIT_STATUS_UNTRACKED, GitBlameInfo, GitError, GitHeadInfo, GitHunk,
    GitHunkKind, GitLimits, GitTrust, HARDENED_GLOBAL_FLAGS, HardenedGitCliBackend, IsolatedChild,
    VcsBackend, build_hardened_git_args, compute_gutter_diff, parse_head_content,
    parse_porcelain_v2_z,
};
use koda_text::{BufferSnapshot, TextBuffer};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("koda_git_test_{prefix}_{pid}_{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "Koda Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@koda.local")
        .env("GIT_COMMITTER_NAME", "Koda Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@koda.local")
        .output()
        .expect("spawn git for test setup");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_sample_repo(dir: &Path) {
    run_git(dir, &["init", "-b", "main"]);
    run_git(dir, &["config", "user.name", "Koda Tester"]);
    run_git(dir, &["config", "user.email", "tester@koda.local"]);
    run_git(dir, &["config", "core.autocrlf", "false"]);

    fs::create_dir_all(dir.join("src/sub")).expect("mkdir src/sub");
    fs::write(
        dir.join("src/sub/hello.rs"),
        "fn main() {\n    let a = 1;\n    let b = 2;\n    println!(\"{}\", a + b);\n}\n",
    )
    .expect("write hello.rs");
    fs::write(dir.join("README.md"), "# Demo\nline two\n").expect("write README.md");
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-m", "initial commit"]);
}

#[test]
fn git_hunk_layout_is_exactly_16_bytes() {
    assert_eq!(std::mem::size_of::<GitHunk>(), 16);
    assert_eq!(GitHunk::new(0, 0, 1, 2).kind(), GitHunkKind::Added);
    assert_eq!(GitHunk::new(1, 2, 1, 0).kind(), GitHunkKind::Deleted);
    assert_eq!(GitHunk::new(1, 1, 1, 3).kind(), GitHunkKind::Modified);
}

#[test]
fn hardened_args_always_include_mandatory_security_flags() {
    let args = build_hardened_git_args(&["status", "--porcelain=v2"]);
    for &flag in HARDENED_GLOBAL_FLAGS {
        assert!(args.iter().any(|a| a == flag), "missing flag {flag}");
    }
    assert!(args.iter().any(|a| a == "--no-optional-locks"));
    assert!(args.iter().any(|a| a == "--no-pager"));
    assert!(args.iter().any(|a| a == "core.fsmonitor=false"));
    assert!(args.iter().any(|a| a == "core.hooksPath=/dev/null"));
    assert!(args.iter().any(|a| a == "diff.autoRefreshIndex=false"));
    assert!(args.iter().any(|a| a == "safe.bareRepository=explicit"));
    assert!(args.iter().any(|a| a == "protocol.allow=never"));
    assert!(
        args.iter()
            .any(|a| a == "hook.post-index-change.enabled=false")
    );
}

#[test]
fn passive_head_reads_branch_detached_and_linked_worktree_without_spawning_git() {
    let tmp = TempDirGuard::new("passive");
    let main_repo = tmp.path().join("main_repo");
    fs::create_dir_all(&main_repo).expect("mkdir main_repo");
    init_sample_repo(&main_repo);

    // Backend apontando para binário inexistente prova que ZERO subprocessos são spawnados!
    let backend = HardenedGitCliBackend::new().with_git_binary("koda_nonexistent_git_binary_xyz");

    // 1. Branch simbólica a partir de um subdiretório profundo.
    let loc = backend
        .discover_root(&main_repo.join("src/sub/hello.rs"))
        .expect("discover")
        .expect("repo found");
    let head = backend.read_head_passive(&loc).expect("read head");
    assert_eq!(head, GitHeadInfo::Branch("main".to_owned()));
    assert_eq!(head.display_label(), "main");

    // 2. Linked worktree criado com `git worktree add`.
    let wt_dir = tmp.path().join("linked_wt");
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/worktree-test",
            wt_dir.to_str().expect("utf8 path"),
        ],
    );
    let wt_loc = backend
        .discover_root(&wt_dir.join("src/sub"))
        .expect("discover worktree")
        .expect("worktree repo found");
    let wt_head = backend
        .read_head_passive(&wt_loc)
        .expect("read worktree head");
    assert_eq!(
        wt_head,
        GitHeadInfo::Branch("feat/worktree-test".to_owned())
    );

    // 3. Detached HEAD real no worktree.
    run_git(&wt_dir, &["checkout", "--detach", "HEAD"]);
    let detached = backend
        .read_head_passive(&wt_loc)
        .expect("read detached head");
    match detached {
        GitHeadInfo::Detached {
            full_oid,
            short_oid,
        } => {
            assert_eq!(full_oid.len(), 40);
            assert_eq!(short_oid.len(), 7);
            assert!(full_oid.starts_with(&short_oid));
        }
        other => panic!("expected Detached HEAD, got {other:?}"),
    }

    // 4. Parsing de SHA-256 (64 hex chars).
    let sha256 = "a1b2c3d4".repeat(8);
    assert_eq!(
        parse_head_content(&sha256).expect("sha256 head"),
        GitHeadInfo::Detached {
            full_oid: sha256,
            short_oid: "a1b2c3d".to_owned(),
        }
    );
}

#[test]
fn passive_discovery_rejects_malicious_gitdir_traversal() {
    let tmp = TempDirGuard::new("traversal");
    let fake_target = tmp.path().join("outside_secret");
    fs::create_dir_all(&fake_target).expect("mkdir outside");
    fs::write(fake_target.join("HEAD"), "ref: refs/heads/pwned\n").expect("write fake HEAD");

    let evil_repo = tmp.path().join("evil_repo");
    fs::create_dir_all(&evil_repo).expect("mkdir evil");
    fs::write(evil_repo.join(".git"), "gitdir: ../outside_secret\n").expect("write .git pointer");

    let backend = HardenedGitCliBackend::new();
    let err = backend
        .discover_root(&evil_repo)
        .expect_err("must reject malicious traversal");
    assert!(matches!(err, GitError::InvalidGitDir(_)), "got {err:?}");
}

#[test]
fn restricted_trust_blocks_all_git_subprocesses_fail_closed() {
    let tmp = TempDirGuard::new("restricted");
    init_sample_repo(tmp.path());

    // Mesmo com binário inválido, o portão `Restricted` deve barrar ANTES de qualquer spawn.
    let backend = HardenedGitCliBackend::new().with_git_binary("koda_nonexistent_git_binary_xyz");
    let repo = backend
        .discover_root(tmp.path())
        .expect("discover")
        .expect("repo");

    // Leitura passiva funciona normalmente em modo restrito.
    assert_eq!(
        backend.read_head_passive(&repo).expect("passive HEAD"),
        GitHeadInfo::Branch("main".to_owned())
    );

    // Todas as operações que exigiriam subprocesso `git` falham imediatamente com WorkspaceUntrusted.
    assert!(matches!(
        backend.query_status(&repo, GitTrust::Restricted),
        Err(GitError::WorkspaceUntrusted)
    ));
    assert!(matches!(
        backend.read_base_blob(
            &repo,
            Path::new("src/sub/hello.rs"),
            GitTrust::Restricted,
            4 * 1024 * 1024
        ),
        Err(GitError::WorkspaceUntrusted)
    ));
    let snap = BufferSnapshot::from_buffer(&TextBuffer::from_str("hi\n"), 1);
    assert!(matches!(
        backend.blame_lines(
            &repo,
            Path::new("src/sub/hello.rs"),
            &snap,
            1,
            1,
            GitTrust::Restricted
        ),
        Err(GitError::WorkspaceUntrusted)
    ));
    assert_eq!(backend.active_cat_file_count(), 0);
}

#[test]
fn trusted_backend_reads_blobs_rejects_binary_and_oversized_and_supports_show_fallback() {
    let tmp = TempDirGuard::new("blobs");
    init_sample_repo(tmp.path());

    // Adiciona arquivo binário (byte 0x00 nos primeiros 8 KiB) e arquivo maior que limite de teste.
    let mut bin_data = vec![b'A'; 128];
    bin_data[42] = 0x00;
    fs::write(tmp.path().join("binary.dat"), &bin_data).expect("write binary.dat");
    fs::write(tmp.path().join("large.txt"), "x".repeat(4096)).expect("write large.txt");
    run_git(tmp.path(), &["add", "binary.dat", "large.txt"]);
    run_git(tmp.path(), &["commit", "-m", "add binary and large"]);

    for force_fallback in [false, true] {
        let backend = HardenedGitCliBackend::new().with_force_show_fallback(force_fallback);
        let repo = backend
            .discover_root(tmp.path())
            .expect("discover")
            .expect("repo");

        // 1. Blob textual normal.
        let blob = backend
            .read_base_blob(
                &repo,
                Path::new("src/sub/hello.rs"),
                GitTrust::Trusted,
                1024 * 1024,
            )
            .expect("read text blob")
            .expect("tracked blob exists");
        assert!(blob.as_str().contains("let a = 1;"));
        if !force_fallback {
            assert_eq!(backend.active_cat_file_count(), 1);
        }

        // 2. Arquivo não rastreado retorna Ok(None).
        let untracked = backend
            .read_base_blob(
                &repo,
                Path::new("not_tracked.rs"),
                GitTrust::Trusted,
                1024 * 1024,
            )
            .expect("untracked query succeeds");
        assert!(untracked.is_none());

        // 3. Blob acima de max_bytes é rejeitado ANTES de alocar conteúdo completo.
        let too_big =
            backend.read_base_blob(&repo, Path::new("large.txt"), GitTrust::Trusted, 1024);
        assert!(
            matches!(too_big, Err(GitError::BlobTooLarge { .. })),
            "expected BlobTooLarge (fallback={force_fallback}), got {too_big:?}"
        );

        // 4. Blob binário (0x00 nos primeiros 8 KiB) é rejeitado.
        let binary = backend.read_base_blob(
            &repo,
            Path::new("binary.dat"),
            GitTrust::Trusted,
            1024 * 1024,
        );
        assert!(
            matches!(binary, Err(GitError::BinaryBlob)),
            "expected BinaryBlob (fallback={force_fallback}), got {binary:?}"
        );

        // 5. Processo persistente cat-file permanece saudável após rejeições de binário/tamanho!
        let blob_again = backend
            .read_base_blob(
                &repo,
                Path::new("README.md"),
                GitTrust::Trusted,
                1024 * 1024,
            )
            .expect("cat-file stays in sync after binary drain")
            .expect("README exists");
        assert_eq!(blob_again.as_str(), "# Demo\nline two\n");

        // 6. Shutdown coleta determinística sem zumbis.
        backend.shutdown();
        assert_eq!(backend.active_cat_file_count(), 0);
    }
}

#[test]
fn trusted_status_propagates_git_mask_to_ancestor_directories() {
    let tmp = TempDirGuard::new("status");
    init_sample_repo(tmp.path());

    // Modifica src/sub/hello.rs e cria arquivo não rastreado em src/new_file.txt.
    fs::write(
        tmp.path().join("src/sub/hello.rs"),
        "fn main() { /* edited */ }\n",
    )
    .expect("modify hello.rs");
    fs::write(tmp.path().join("src/new_file.txt"), "hello\n").expect("create untracked");

    let backend = HardenedGitCliBackend::new();
    let repo = backend
        .discover_root(tmp.path())
        .expect("discover")
        .expect("repo");
    let status = backend
        .query_status(&repo, GitTrust::Trusted)
        .expect("query_status");

    assert_eq!(status.head, Some(GitHeadInfo::Branch("main".to_owned())));
    assert!(
        (status
            .file_masks
            .get(Path::new("src/sub/hello.rs"))
            .copied()
            .unwrap_or(0)
            & GIT_STATUS_MODIFIED)
            != 0
    );
    assert!(
        (status
            .dir_masks
            .get(Path::new("src/sub"))
            .copied()
            .unwrap_or(0)
            & GIT_STATUS_MODIFIED)
            != 0
    );
    let src_mask = status.dir_masks.get(Path::new("src")).copied().unwrap_or(0);
    assert!((src_mask & GIT_STATUS_MODIFIED) != 0);
    assert!((src_mask & GIT_STATUS_UNTRACKED) != 0);

    // Verifica também parsing direto de rename (`2 ... <path>\0<origPath>\0`), added e deleted.
    let synthetic = b"# branch.oid 1111111111111111111111111111111111111111\0\
# branch.head main\0\
1 A. N... 000000 100644 100644 0000000 1111111 a/b/added.rs\0\
1 .D N... 100644 100644 000000 1111111 1111111 a/deleted.rs\0\
2 R. N... 100644 100644 100644 1111111 1111111 R100 c/new_name.rs\0c/old_name.rs\0";
    let parsed = parse_porcelain_v2_z(synthetic);
    assert!((parsed.dir_masks[Path::new("a/b")] & GIT_STATUS_ADDED) != 0);
    assert!((parsed.dir_masks[Path::new("a")] & GIT_STATUS_ADDED) != 0);
    assert!((parsed.dir_masks[Path::new("a")] & GIT_STATUS_DELETED) != 0);
    assert!((parsed.dir_masks[Path::new("c")] & GIT_STATUS_RENAMED) != 0);
}

#[test]
fn trusted_blame_streams_contents_and_absorbs_broken_pipe_on_untracked() {
    let tmp = TempDirGuard::new("blame");
    init_sample_repo(tmp.path());

    let backend = HardenedGitCliBackend::new();
    let repo = backend
        .discover_root(tmp.path())
        .expect("discover")
        .expect("repo");

    // 1. Linha comitada + linha modificada localmente (via `--contents -`).
    let edited = TextBuffer::from_str(
        "fn main() {\n    let a = 999;\n    let b = 2;\n    println!(\"{}\", a + b);\n}\n",
    );
    let snap = BufferSnapshot::from_buffer(&edited, 2);

    let line1 = backend
        .blame_lines(
            &repo,
            Path::new("src/sub/hello.rs"),
            &snap,
            1,
            1,
            GitTrust::Trusted,
        )
        .expect("blame line 1");
    assert_eq!(line1.len(), 1);
    assert_eq!(line1[0].author, "Koda Tester");
    assert_eq!(line1[0].summary, "initial commit");
    assert!(!line1[0].is_uncommitted);

    let line2 = backend
        .blame_lines(
            &repo,
            Path::new("src/sub/hello.rs"),
            &snap,
            2,
            2,
            GitTrust::Trusted,
        )
        .expect("blame line 2");
    assert_eq!(line2.len(), 1);
    assert!(line2[0].is_uncommitted);

    // 2. Arquivo não rastreado com payload grande (> 128 KiB) para forçar BrokenPipe absorvido.
    let big_untracked = TextBuffer::from_str(&"untracked line content\n".repeat(8000));
    let big_snap = BufferSnapshot::from_buffer(&big_untracked, 1);
    let untracked_res = backend
        .blame_lines(
            &repo,
            Path::new("does_not_exist_in_git.rs"),
            &big_snap,
            1,
            1,
            GitTrust::Trusted,
        )
        .expect("broken pipe on untracked must be absorbed cleanly");
    assert!(untracked_res.is_empty());
}

#[test]
fn diff_gutter_normalizes_crlf_without_false_positives_and_enforces_o1_gate() {
    let base = Arc::new(BaseBlob::new("alpha\nbeta\ngamma\ndelta\n".to_owned()));

    // 1. LF no blob base vs CRLF idêntico no buffer Windows => ZERO hunks.
    let crlf_clean = TextBuffer::from_str("alpha\r\nbeta\r\ngamma\r\ndelta\r\n");
    let snap_clean = BufferSnapshot::from_buffer(&crlf_clean, 1);
    let clean_idx =
        compute_gutter_diff(&base, &snap_clean, GitLimits::default()).expect("crlf clean diff");
    assert!(
        clean_idx.is_empty(),
        "CRLF line endings must not produce false-positive hunks: {:?}",
        clean_idx.hunks()
    );

    // 2. Edição real em arquivo CRLF: modifica linha 1, adiciona linha após 2, remove linha 3.
    let crlf_edited = TextBuffer::from_str("alpha\r\nBETA_MOD\r\ngamma\r\nADDED_LINE\r\n");
    let snap_edited = BufferSnapshot::from_buffer(&crlf_edited, 2);
    let idx =
        compute_gutter_diff(&base, &snap_edited, GitLimits::default()).expect("crlf edited diff");
    assert_eq!(idx.hunks().len(), 2);
    assert_eq!(idx.hunks()[0], GitHunk::new(1, 1, 1, 1));
    assert_eq!(idx.hunks()[0].kind(), GitHunkKind::Modified);
    assert_eq!(idx.hunks()[1], GitHunk::new(3, 1, 3, 1));

    // 3. Remoção pura produz hunk Deleted (`new_count == 0`).
    let deleted_buf = TextBuffer::from_str("alpha\r\ndelta\r\n");
    let snap_del = BufferSnapshot::from_buffer(&deleted_buf, 3);
    let del_idx = compute_gutter_diff(&base, &snap_del, GitLimits::default()).expect("del diff");
    assert_eq!(del_idx.hunks(), &[GitHunk::new(1, 2, 1, 0)]);
    assert_eq!(del_idx.hunks()[0].kind(), GitHunkKind::Deleted);

    // 4. Portão O(1) via TextSummary bloqueia linha minificada > 32 KiB.
    let long_line = format!("{}\n", "x".repeat(40 * 1024));
    let long_buf = TextBuffer::from_str(&long_line);
    let long_snap = BufferSnapshot::from_buffer(&long_buf, 1);
    let gated = compute_gutter_diff(&base, &long_snap, GitLimits::default());
    assert!(matches!(gated, Err(GitError::BlobTooLarge { .. })));
}

#[test]
fn blame_lru_cache_evicts_after_128_entries_and_invalidates_on_revision_change() {
    let mut cache = BlameLruCache::default();
    assert_eq!(cache.capacity(), 128);
    cache.sync_generation(1, "head_a");

    for row in 0..128u32 {
        cache.insert(
            row,
            Some(GitBlameInfo {
                commit_oid: "a".repeat(40),
                short_oid: "aaaaaaa".to_owned(),
                author: "Dev".to_owned(),
                author_time: 1_700_000_000,
                author_tz: "+0000".to_owned(),
                summary: format!("commit {row}"),
                line_1based: row + 1,
                is_uncommitted: false,
            }),
        );
    }
    assert_eq!(cache.len(), 128);

    // Toca linha 0 para promovê-la a MRU; inserir linha 128 deve evictar linha 1 (LRU).
    assert!(cache.get(0).is_some());
    cache.insert(128, None);
    assert_eq!(cache.len(), 128);
    assert!(cache.get(0).is_some());
    assert!(cache.get(1).is_none());
    assert!(cache.get(128).is_some());

    // Troca de revisão invalida imediatamente o cache.
    cache.sync_generation(2, "head_a");
    assert!(cache.is_empty());
}

#[test]
fn isolated_child_reaps_cleanly_with_no_zombie_processes() {
    let args = build_hardened_git_args(&["--version"]);
    let (mut child, _stdin, _stdout, _stderr) =
        IsolatedChild::spawn_with_stdio(Path::new("git"), &args, &[], Path::new("."), false)
            .expect("spawn git --version");
    let status = child
        .wait_with_timeout(Duration::from_secs(5))
        .expect("wait_with_timeout")
        .expect("git --version should complete before timeout");
    assert!(status.success());
    assert!(child.is_reaped());
}
