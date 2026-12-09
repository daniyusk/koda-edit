//! Parsers puros da saída das operações de *source control*.

use crate::GitHeadInfo;

use super::{ScmBranch, ScmCommit, ScmCommitFile, ScmFileKind, ScmFileStatus, ScmStatus};

/// Separador de campos (`%x1f`) usado em `log` e `for-each-ref`.
pub(crate) const FIELD_SEP: char = '\u{1f}';
/// Separador de registros (`%x1e`) usado em `log`.
pub(crate) const RECORD_SEP: char = '\u{1e}';

/// Parseia `git status --porcelain=v2 -z --branch`, preservando `X` e `Y` e lendo
/// upstream e `ahead`/`behind` dos cabeçalhos `# branch.*`.
#[must_use]
pub fn parse_scm_status(raw: &[u8]) -> ScmStatus {
    let mut out = ScmStatus::default();
    let records: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let mut i = 0;
    let mut detached = false;
    while i < records.len() {
        let text = String::from_utf8_lossy(records[i]);
        i += 1;
        if let Some(rest) = text.strip_prefix("# branch.oid ") {
            let oid = rest.trim();
            if oid != "(initial)" && !oid.is_empty() {
                out.head_oid = Some(oid.to_owned());
            }
        } else if let Some(rest) = text.strip_prefix("# branch.head ") {
            let head = rest.trim();
            if head == "(detached)" {
                detached = true;
            } else if !head.is_empty() {
                out.head = Some(GitHeadInfo::Branch(head.to_owned()));
            }
        } else if let Some(rest) = text.strip_prefix("# branch.upstream ") {
            out.upstream = Some(rest.trim().to_owned());
        } else if let Some(rest) = text.strip_prefix("# branch.ab ") {
            let mut parts = rest.split_whitespace();
            out.ahead = parse_count(parts.next(), '+');
            out.behind = parse_count(parts.next(), '-');
        } else if let Some(rest) = text.strip_prefix("1 ") {
            // `<XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>`
            if let Some((xy, path)) = split_fields(rest, 6) {
                out.files.push(tracked(xy, path, None));
            }
        } else if let Some(rest) = text.strip_prefix("2 ") {
            // `<XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\0<origPath>`
            let orig = records
                .get(i)
                .map(|r| String::from_utf8_lossy(r).into_owned());
            i += 1;
            if let Some((xy, path)) = split_fields(rest, 7) {
                out.files.push(tracked(xy, path, orig));
            }
        } else if let Some(rest) = text.strip_prefix("u ") {
            // `<XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>`
            if let Some((xy, path)) = split_fields(rest, 8) {
                let mut f = tracked(xy, path, None);
                f.kind = ScmFileKind::Conflict;
                out.files.push(f);
            }
        } else if let Some(path) = text.strip_prefix("? ") {
            out.files.push(ScmFileStatus {
                path: path.to_owned(),
                orig_path: None,
                index: b'?',
                worktree: b'?',
                kind: ScmFileKind::Untracked,
            });
        }
    }
    if detached && let Some(oid) = &out.head_oid {
        out.head = Some(GitHeadInfo::Detached {
            full_oid: oid.clone(),
            short_oid: oid.chars().take(7).collect(),
        });
    }
    out
}

fn parse_count(field: Option<&str>, sign: char) -> u32 {
    field
        .and_then(|f| f.strip_prefix(sign))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// Retorna `(XY, path)` pulando `skip` campos intermediários após `XY`.
fn split_fields(rest: &str, skip: usize) -> Option<(&str, &str)> {
    let mut parts = rest.splitn(skip + 2, ' ');
    let xy = parts.next()?;
    for _ in 0..skip {
        parts.next()?;
    }
    Some((xy, parts.next()?))
}

fn tracked(xy: &str, path: &str, orig_path: Option<String>) -> ScmFileStatus {
    let b = xy.as_bytes();
    ScmFileStatus {
        path: path.to_owned(),
        orig_path,
        index: b.first().copied().unwrap_or(b'.'),
        worktree: b.get(1).copied().unwrap_or(b'.'),
        kind: ScmFileKind::Tracked,
    }
}

/// Parseia linhas de `for-each-ref` no formato
/// `refname␟short-oid␟upstream␟track␟HEAD␟subject`.
#[must_use]
pub fn parse_branch_refs(raw: &str) -> Vec<ScmBranch> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let f: Vec<&str> = line.split(FIELD_SEP).collect();
        let [refname, oid, upstream, track, head, subject] = f[..] else {
            continue;
        };
        let (name, is_remote) = if let Some(n) = refname.strip_prefix("refs/heads/") {
            (n, false)
        } else if let Some(n) = refname.strip_prefix("refs/remotes/") {
            // `origin/HEAD` é um ponteiro simbólico, não uma branch.
            if n.ends_with("/HEAD") {
                continue;
            }
            (n, true)
        } else {
            continue;
        };
        let (ahead, behind) = parse_track(track);
        out.push(ScmBranch {
            name: name.to_owned(),
            is_remote,
            is_head: head.trim() == "*",
            upstream: (!upstream.is_empty()).then(|| upstream.to_owned()),
            ahead,
            behind,
            short_oid: oid.to_owned(),
            subject: subject.to_owned(),
        });
    }
    out
}

/// `ahead 2, behind 1` / `ahead 2` / `gone` → `(ahead, behind)`.
fn parse_track(track: &str) -> (u32, u32) {
    let mut ahead = 0;
    let mut behind = 0;
    for part in track.split(',') {
        let mut kv = part.split_whitespace();
        match (kv.next(), kv.next().and_then(|n| n.parse().ok())) {
            (Some("ahead"), Some(n)) => ahead = n,
            (Some("behind"), Some(n)) => behind = n,
            _ => {}
        }
    }
    (ahead, behind)
}

/// Parseia registros `%H␟%P␟%D␟%an␟%at␟%s␞` de `git log`.
#[must_use]
pub fn parse_log_records(raw: &str) -> Vec<ScmCommit> {
    let mut out = Vec::new();
    for rec in raw.split(RECORD_SEP) {
        let rec = rec.trim_start_matches(['\n', '\r']);
        if rec.is_empty() {
            continue;
        }
        let f: Vec<&str> = rec.splitn(6, FIELD_SEP).collect();
        let [oid, parents, refs, author, time, subject] = f[..] else {
            continue;
        };
        out.push(ScmCommit {
            oid: oid.to_owned(),
            parents: parents.split_whitespace().map(str::to_owned).collect(),
            refs: refs.to_owned(),
            author: author.to_owned(),
            time: time.trim().parse().unwrap_or(0),
            subject: subject.trim_end().to_owned(),
        });
    }
    out
}

/// Parseia `diff-tree -r -z --name-status`: `M\0path\0` / `R100\0old\0new\0`.
#[must_use]
pub fn parse_commit_files(raw: &[u8]) -> Vec<ScmCommitFile> {
    let fields: Vec<String> = raw
        .split(|&b| b == 0)
        .map(|f| String::from_utf8_lossy(f).into_owned())
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < fields.len() {
        let code = &fields[i];
        i += 1;
        let Some(&status) = code.as_bytes().first() else {
            continue;
        };
        if !status.is_ascii_uppercase() {
            continue;
        }
        if matches!(status, b'R' | b'C') {
            let (Some(old), Some(new)) = (fields.get(i), fields.get(i + 1)) else {
                break;
            };
            out.push(ScmCommitFile {
                status,
                path: new.clone(),
                orig_path: Some(old.clone()),
            });
            i += 2;
        } else if let Some(path) = fields.get(i) {
            out.push(ScmCommitFile {
                status,
                path: path.clone(),
                orig_path: None,
            });
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_keeps_index_and_worktree_apart() {
        let raw = b"# branch.oid 0123456789abcdef\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0\
1 M. N... 100644 100644 100644 aaa bbb staged.rs\0\
1 .M N... 100644 100644 100644 aaa bbb changed.rs\0\
1 MM N... 100644 100644 100644 aaa bbb both.rs\0\
2 R. N... 100644 100644 100644 aaa bbb R100 new name.rs\0old.rs\0\
u UU N... 100644 100644 100644 100644 a b c conflict.rs\0\
? new.txt\0";
        let st = parse_scm_status(raw);
        assert_eq!(st.head, Some(GitHeadInfo::Branch("main".into())));
        assert_eq!(st.upstream.as_deref(), Some("origin/main"));
        assert_eq!((st.ahead, st.behind), (2, 1));
        let by = |p: &str| st.files.iter().find(|f| f.path == p).unwrap().clone();
        assert!(by("staged.rs").is_staged() && !by("staged.rs").is_unstaged());
        assert!(!by("changed.rs").is_staged() && by("changed.rs").is_unstaged());
        assert!(by("both.rs").is_staged() && by("both.rs").is_unstaged());
        let renamed = by("new name.rs");
        assert_eq!(renamed.orig_path.as_deref(), Some("old.rs"));
        assert_eq!(by("conflict.rs").kind, ScmFileKind::Conflict);
        assert_eq!(by("new.txt").kind, ScmFileKind::Untracked);
        assert_eq!(st.files.len(), 6);
    }

    #[test]
    fn status_detached_and_empty_repo() {
        let st = parse_scm_status(b"# branch.oid abcdef1234567\0# branch.head (detached)\0");
        assert!(
            matches!(st.head, Some(GitHeadInfo::Detached { ref short_oid, .. }) if short_oid == "abcdef1")
        );
        let empty = parse_scm_status(b"# branch.oid (initial)\0# branch.head main\0");
        assert_eq!(empty.head_oid, None);
    }

    #[test]
    fn branches_and_log_and_commit_files() {
        let raw = "refs/heads/main\u{1f}abc1234\u{1f}origin/main\u{1f}ahead 1, behind 2\u{1f}*\u{1f}init\n\
refs/remotes/origin/HEAD\u{1f}abc1234\u{1f}\u{1f}\u{1f} \u{1f}x\n\
refs/remotes/origin/main\u{1f}def5678\u{1f}\u{1f}\u{1f} \u{1f}remote tip\n";
        let b = parse_branch_refs(raw);
        assert_eq!(b.len(), 2);
        assert!(b[0].is_head && !b[0].is_remote && b[0].ahead == 1 && b[0].behind == 2);
        assert!(b[1].is_remote && b[1].name == "origin/main");

        let log = "a1\u{1f}p1 p2\u{1f}HEAD -> main\u{1f}Ana\u{1f}1700000000\u{1f}Merge x\u{1e}\nb2\u{1f}\u{1f}\u{1f}Bo\u{1f}1\u{1f}root\u{1e}\n";
        let c = parse_log_records(log);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].parents, vec!["p1", "p2"]);
        assert!(c[1].parents.is_empty());

        let files = parse_commit_files(b"M\0a.rs\0R100\0old.rs\0new.rs\0A\0b.rs\0");
        assert_eq!(files.len(), 3);
        assert_eq!(files[1].orig_path.as_deref(), Some("old.rs"));
    }
}
