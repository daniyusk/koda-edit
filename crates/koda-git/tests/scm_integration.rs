//! Operações do painel Git contra um repositório real: duas branches com merge,
//! alterações staged/unstaged/não rastreadas, stage/unstage, commit, diffs, histórico
//! paginado com grafo, troca de branch, repositório vazio e modo restrito.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use koda_git::scm::{GRAPH_LEFT, GRAPH_RIGHT, GraphState, ScmDiffTarget, ScmFileKind, ScmLogQuery};
use koda_git::{GitError, GitHeadInfo, GitTrust, HardenedGitCliBackend, RepoLocation, VcsBackend};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo(PathBuf);

impl TempRepo {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("koda_scm_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git_available() -> bool {
    Command::new("git").arg("--version").output().is_ok()
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "Koda Tester"]);
    git(dir, &["config", "user.email", "tester@koda.local"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
}

/// `main`: c1 → c2 → merge(feature); `feature`: c1 → f1.
fn acceptance_repo(dir: &Path) {
    init(dir);
    fs::write(dir.join("a.txt"), "one\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "c1"]);
    git(dir, &["switch", "-q", "-c", "feature"]);
    fs::write(dir.join("f.txt"), "feature\n").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "f1"]);
    git(dir, &["switch", "-q", "main"]);
    fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
    git(dir, &["commit", "-q", "-am", "c2"]);
    git(
        dir,
        &["merge", "-q", "--no-ff", "-m", "merge feature", "feature"],
    );
}

fn repo(backend: &HardenedGitCliBackend, dir: &Path) -> RepoLocation {
    backend.discover_root(dir).unwrap().unwrap()
}

#[test]
fn status_stage_unstage_commit_and_diffs() {
    if !git_available() {
        return;
    }
    let tmp = TempRepo::new("flow");
    let dir = &tmp.0;
    acceptance_repo(dir);
    let be = HardenedGitCliBackend::new();
    let r = repo(&be, dir);
    let t = GitTrust::Trusted;

    fs::write(dir.join("a.txt"), "one\ntwo\nstaged\n").unwrap();
    git(dir, &["add", "a.txt"]);
    fs::write(dir.join("a.txt"), "one\ntwo\nstaged\nunstaged\n").unwrap();
    fs::write(dir.join("new.txt"), "fresh\n").unwrap();

    let st = be.scm_status(&r, t).unwrap();
    assert_eq!(st.head, Some(GitHeadInfo::Branch("main".into())));
    let a = st.files.iter().find(|f| f.path == "a.txt").unwrap();
    assert!(a.is_staged() && a.is_unstaged());
    let n = st.files.iter().find(|f| f.path == "new.txt").unwrap();
    assert_eq!(n.kind, ScmFileKind::Untracked);

    let wt = be
        .scm_diff(&r, t, &ScmDiffTarget::WorkingTree, Some("a.txt"), 1 << 20)
        .unwrap();
    assert!(wt.text.contains("+unstaged") && !wt.text.contains("+staged"));
    let idx = be
        .scm_diff(&r, t, &ScmDiffTarget::Index, Some("a.txt"), 1 << 20)
        .unwrap();
    assert!(idx.text.contains("+staged") && !idx.text.contains("+unstaged"));
    let head = be
        .scm_diff(&r, t, &ScmDiffTarget::Head, Some("a.txt"), 1 << 20)
        .unwrap();
    assert!(head.text.contains("+staged") && head.text.contains("+unstaged"));
    let untracked = be
        .scm_diff(&r, t, &ScmDiffTarget::Untracked, Some("new.txt"), 1 << 20)
        .unwrap();
    assert!(untracked.text.contains("+fresh"), "{}", untracked.text);
    let cut = be
        .scm_diff(&r, t, &ScmDiffTarget::Head, Some("a.txt"), 16)
        .unwrap();
    assert!(cut.truncated && cut.text.len() <= 16);

    be.scm_unstage(&r, t, &["a.txt".into()]).unwrap();
    be.scm_stage(&r, t, &["a.txt".into(), "new.txt".into()])
        .unwrap();
    let st = be.scm_status(&r, t).unwrap();
    assert!(st.files.iter().all(|f| f.is_staged() && !f.is_unstaged()));

    let summary = be.scm_commit(&r, t, "add staged work\n\nbody").unwrap();
    assert!(summary.contains("add staged work"), "{summary}");
    assert!(be.scm_status(&r, t).unwrap().files.is_empty());
    assert!(git(dir, &["log", "-1", "--format=%s"]).contains("add staged work"));

    assert!(
        be.scm_commit(&r, t, "   ").is_err(),
        "empty message rejected"
    );
}

#[test]
fn history_graph_branches_and_switch() {
    if !git_available() {
        return;
    }
    let tmp = TempRepo::new("graph");
    let dir = &tmp.0;
    acceptance_repo(dir);
    let be = HardenedGitCliBackend::new();
    let r = repo(&be, dir);
    let t = GitTrust::Trusted;

    let page1 = be
        .scm_log(
            &r,
            t,
            &ScmLogQuery {
                limit: 2,
                ..ScmLogQuery::default()
            },
        )
        .unwrap();
    let page2 = be
        .scm_log(
            &r,
            t,
            &ScmLogQuery {
                limit: 2,
                skip: 2,
                ..ScmLogQuery::default()
            },
        )
        .unwrap();
    assert_eq!(page1.len() + page2.len(), 4);
    assert_eq!(page1[0].subject, "merge feature");
    assert!(page1[0].refs.contains("main"));
    let mut graph = GraphState::new();
    let rows: Vec<_> = page1
        .iter()
        .chain(&page2)
        .map(|c| graph.advance(&c.oid, &c.parents))
        .collect();
    assert!(rows[0].is_merge);
    assert_ne!(rows[0].cells[0] & GRAPH_RIGHT, 0);
    assert!(
        rows.iter().any(|r| r.node == 1),
        "feature commit on its own lane"
    );
    assert_ne!(
        rows[3].cells[1] & GRAPH_LEFT,
        0,
        "lanes converge on the root"
    );

    let by_file = be
        .scm_log(
            &r,
            t,
            &ScmLogQuery {
                path: Some("f.txt".into()),
                limit: 50,
                ..ScmLogQuery::default()
            },
        )
        .unwrap();
    assert_eq!(by_file.len(), 1);
    let by_branch = be
        .scm_log(
            &r,
            t,
            &ScmLogQuery {
                rev: Some("feature".into()),
                limit: 50,
                ..ScmLogQuery::default()
            },
        )
        .unwrap();
    assert_eq!(by_branch.len(), 2);

    let files = be.scm_commit_files(&r, t, &page1[0].oid).unwrap();
    assert_eq!(files.len(), 1, "merge shows first-parent changes");
    assert_eq!(files[0].path, "f.txt");
    let show = be
        .scm_diff(
            &r,
            t,
            &ScmDiffTarget::Commit(page1[0].oid.clone()),
            Some("f.txt"),
            1 << 20,
        )
        .unwrap();
    assert!(show.text.contains("+feature"));

    let branches = be.scm_branches(&r, t).unwrap();
    assert!(branches.iter().any(|b| b.name == "main" && b.is_head));
    assert!(branches.iter().any(|b| b.name == "feature" && !b.is_head));

    be.scm_switch(&r, t, "feature", false, false, false)
        .unwrap();
    assert_eq!(git(dir, &["branch", "--show-current"]).trim(), "feature");
    // Alteração conflitante: o git recusa; com stash a troca acontece.
    fs::write(dir.join("a.txt"), "dirty\n").unwrap();
    be.scm_switch(&r, t, "topic", true, false, false).unwrap();
    git(dir, &["commit", "-q", "-am", "topic change"]);
    fs::write(dir.join("a.txt"), "dirty again\n").unwrap();
    assert!(be.scm_switch(&r, t, "main", false, false, false).is_err());
    be.scm_switch(&r, t, "main", false, false, true).unwrap();
    assert_eq!(git(dir, &["branch", "--show-current"]).trim(), "main");
    assert!(git(dir, &["stash", "list"]).contains("koda: before switching to main"));
    assert!(
        be.scm_switch(&r, t, "--force", false, false, false)
            .is_err()
    );
}

#[test]
fn empty_repo_restricted_mode_and_detached_head() {
    if !git_available() {
        return;
    }
    let tmp = TempRepo::new("empty");
    let dir = &tmp.0;
    init(dir);
    let be = HardenedGitCliBackend::new();
    let r = repo(&be, dir);
    let t = GitTrust::Trusted;
    let st = be.scm_status(&r, t).unwrap();
    assert_eq!(st.head_oid, None);
    assert!(
        be.scm_log(
            &r,
            t,
            &ScmLogQuery {
                limit: 10,
                ..ScmLogQuery::default()
            }
        )
        .unwrap()
        .is_empty()
    );
    fs::write(dir.join("x.txt"), "x\n").unwrap();
    be.scm_stage(&r, t, &["x.txt".into()]).unwrap();
    be.scm_unstage(&r, t, &["x.txt".into()]).unwrap();
    let st = be.scm_status(&r, t).unwrap();
    assert_eq!(
        st.files[0].kind,
        ScmFileKind::Untracked,
        "unstaged without HEAD"
    );

    assert!(matches!(
        be.scm_status(&r, GitTrust::Restricted),
        Err(GitError::WorkspaceUntrusted)
    ));
    assert!(matches!(
        be.scm_commit(&r, GitTrust::Restricted, "x"),
        Err(GitError::WorkspaceUntrusted)
    ));

    be.scm_stage(&r, t, &["x.txt".into()]).unwrap();
    be.scm_commit(&r, t, "first").unwrap();
    git(dir, &["checkout", "-q", "--detach"]);
    assert!(matches!(
        be.scm_status(&r, t).unwrap().head,
        Some(GitHeadInfo::Detached { .. })
    ));
    assert!(be.scm_stage(&r, t, &["../escape".into()]).is_err());
}

#[test]
fn unstage_error_with_existing_head_does_not_rm_cached_tracked_files() {
    if !git_available() {
        return;
    }
    let tmp = TempRepo::new("unstage_safe");
    let dir = &tmp.0;
    acceptance_repo(dir);
    let be = HardenedGitCliBackend::new();
    let r = repo(&be, dir);
    let t = GitTrust::Trusted;

    // Modifica e estagia `a.txt`, mas inclui um path inexistente no lote para forçar
    // falha de `git restore --staged`. Como `HEAD` existe, `scm_unstage` jamais pode
    // cair em `git rm --cached` e estagiar deleção de `a.txt`.
    fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    be.scm_stage(&r, t, &["a.txt".into()]).unwrap();
    let res = be.scm_unstage(&r, t, &["a.txt".into(), "does_not_exist.txt".into()]);
    assert!(res.is_err(), "invalid path in batch must return error");

    let st = be.scm_status(&r, t).unwrap();
    let a = st.files.iter().find(|f| f.path == "a.txt").unwrap();
    assert_ne!(
        a.index, b'D',
        "tracked file must never be staged for deletion on unstage failure"
    );
    assert_eq!(a.index, b'M');
}

#[test]
fn scm_status_projects_same_masks_as_query_status() {
    if !git_available() {
        return;
    }
    let tmp = TempRepo::new("status_proj");
    let dir = &tmp.0;
    acceptance_repo(dir);
    let be = HardenedGitCliBackend::new();
    let r = repo(&be, dir);
    let t = GitTrust::Trusted;

    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("a.txt"), "modified\n").unwrap();
    fs::write(dir.join("sub").join("new.txt"), "fresh\n").unwrap();

    let scm = be.scm_status(&r, t).unwrap();
    let projected = scm.to_git_status_result();
    let direct = be.query_status(&r, t).unwrap();
    assert_eq!(projected.head, direct.head);
    assert_eq!(projected.head_oid, direct.head_oid);
    assert_eq!(projected.file_masks, direct.file_masks);
    assert_eq!(projected.dir_masks, direct.dir_masks);
}

#[test]
fn individual_changes_round_trip_through_index_and_history() {
    if !git_available() {
        return;
    }
    let tmp = TempRepo::new("hunks");
    let dir = &tmp.0;
    init(dir);
    let src = "one\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\nlast\n";
    let path = dir.join("file a.txt");
    fs::write(&path, src).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "base"]);
    let be = HardenedGitCliBackend::new();
    let repo = repo(&be, dir);
    let trust = GitTrust::Trusted;
    let working = src.replace("one", "ONE").replace("last", "LAST");
    fs::write(&path, &working).unwrap();
    let diff = |t| {
        be.scm_diff(&repo, trust, &t, Some("file a.txt"), 65536)
            .unwrap()
            .text
    };
    let patch = diff(ScmDiffTarget::WorkingTree);
    let first = &patch[..patch.rfind("@@ -").unwrap()];
    assert!(!first.contains("LAST"));
    assert!(
        be.scm_apply_hunk(&repo, GitTrust::Restricted, first, true)
            .is_err()
    );
    be.scm_apply_hunk(&repo, trust, first, true).unwrap();
    assert!(diff(ScmDiffTarget::Index).contains("+ONE"));
    assert!(diff(ScmDiffTarget::WorkingTree).contains("+LAST"));
    assert!(be.scm_apply_hunk(&repo, trust, first, true).is_err());
    be.scm_apply_hunk(&repo, trust, first, false).unwrap();
    assert!(diff(ScmDiffTarget::Index).is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), working);
    be.scm_apply_hunk(&repo, trust, first, true).unwrap();
    be.scm_commit(&repo, trust, "one hunk").unwrap();
    let oid = git(dir, &["rev-parse", "HEAD"]);
    let history = diff(ScmDiffTarget::Commit(oid.trim().to_owned()));
    assert!(history.contains("+ONE") && !history.contains("+LAST"));
}
