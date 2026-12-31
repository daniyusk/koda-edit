use std::fs;
use std::io::Cursor;
use std::sync::atomic::AtomicU64;

use super::*;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "koda-agent-tests-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("src")).unwrap();
        fs::write(path.join("src/main.rs"), "fn main() {\n    old();\n}\n").unwrap();
        Self(path)
    }

    fn tools(&self) -> Toolbox {
        Toolbox::new(self.0.clone())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        name: name.to_owned(),
        arguments,
    }
}
fn read(path: &str) -> ToolCall {
    call("read_file", json!({"path":path}))
}
fn edit() -> ToolCall {
    call(
        "edit_file",
        json!({"path":"src/main.rs","old":"old()","new":"new_fn()"}),
    )
}

#[test]
fn proposals_are_reviewable_and_reversible_only_in_the_same_workspace() {
    let root = Fixture::new();
    let mut tools = root.tools();
    let p = tools.propose(&edit()).unwrap();
    assert!(p.diff().contains("-    old();"));
    assert!(p.diff().contains("+    new_fn();"));
    assert!(tools.execute(&read(p.path())).unwrap().contains("old();"));
    assert!(tools.execute(&edit()).is_err());
    let other = Fixture::new();
    assert!(other.tools().apply(&p).is_err());
    tools.apply(&p).unwrap();
    assert!(
        tools
            .execute(&read(p.path()))
            .unwrap()
            .contains("new_fn();")
    );
    assert!(tools.apply(&p).is_err());
    tools.revert(&p).unwrap();
    assert!(tools.execute(&read(p.path())).unwrap().contains("old();"));
}

#[test]
fn conflicting_changes_survive_apply_and_revert() {
    for revert in [false, true] {
        let root = Fixture::new();
        let mut tools = root.tools();
        let p = tools.propose(&edit()).unwrap();
        if revert {
            tools.apply(&p).unwrap();
        }
        let path = root.0.join(p.path());
        fs::write(&path, "modified").unwrap();
        let result = if revert {
            tools.revert(&p)
        } else {
            tools.apply(&p)
        };
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "modified");
        assert_eq!(fs::read_dir(root.0.join("src")).unwrap().count(), 1);
    }
}

#[test]
fn old_text_must_be_nonempty_unique_and_unambiguous() {
    let root = Fixture::new();
    fs::write(root.0.join("src/main.rs"), "aaaa").unwrap();
    for old in ["", "aa", "aaa", "missing"] {
        let mut request = edit();
        request.arguments["old"] = json!(old);
        assert!(root.tools().propose(&request).is_err());
    }
}

#[test]
fn private_oversized_malformed_and_escaping_paths_are_rejected() {
    let root = Fixture::new();
    for private in [
        ".env",
        ".env.local",
        "credentials.json",
        "id_rsa",
        "rsa.pem",
        "secrets.toml",
        "private.key",
    ] {
        fs::write(root.0.join(private), "foo").unwrap();
        assert!(root.tools().execute(&read(private)).is_err());
    }
    fs::write(root.0.join("settings.toml"), "api_key = 'redacted'").unwrap();
    fs::write(root.0.join("empty.bin"), [0, 0]).unwrap();
    fs::write(root.0.join("large.rs"), vec![b'x'; 262_145]).unwrap();
    for invalid in [
        "settings.toml",
        "empty.bin",
        "large.rs",
        "..",
        "/",
        "../src/main.rs",
        "src/../src/main.rs",
        "src/main.rs:stream",
        "C:\\Windows\\file",
        "src",
    ] {
        assert!(root.tools().execute(&read(invalid)).is_err(), "{invalid}");
    }
}

#[cfg(unix)]
#[test]
fn linked_files_and_linked_directories_are_not_read() {
    let root = Fixture::new();
    let other = Fixture::new();
    std::os::unix::fs::symlink(other.0.join("src"), root.0.join("escape")).unwrap();
    fs::hard_link(other.0.join("src/main.rs"), root.0.join("hard")).unwrap();
    assert!(root.tools().entries("escape").is_err());
    for path in ["escape/main.rs", "hard"] {
        assert!(root.tools().execute(&read(path)).is_err());
    }
}

#[test]
fn mentions_and_search_respect_exclusions_and_output_caps() {
    let root = Fixture::new();
    fs::write(root.0.join(".gitignore"), "generated.rs\n").unwrap();
    fs::write(root.0.join("generated.rs"), "old();").unwrap();
    fs::write(root.0.join(".env"), "old();").unwrap();
    let mut tools = root.tools();
    assert_eq!(tools.entries("").unwrap(), vec!["src/"]);
    assert_eq!(tools.entries("src/").unwrap(), vec!["src/main.rs"]);
    assert!(tools.entries("../").is_err());
    let hits = tools
        .execute(&call("search", json!({"query":"old();"})))
        .unwrap();
    assert!(hits.contains("main.rs:2: old();"));
    assert_eq!(hits.lines().count(), 1);
    fs::write(root.0.join("wide.txt"), "🙂".repeat(10000)).unwrap();
    let truncated = tools.execute(&read("wide.txt")).unwrap();
    assert!(truncated.len() <= files::RESULT_BYTES && truncated.ends_with("[truncated]"));
}

#[test]
fn commands_are_argument_vectors_from_a_small_allowlist() {
    let allowed = call("run_command", json!({"program":"cargo","args":["check"]}));
    assert_eq!(allowed.target().as_deref(), Some("cargo check"));
    for arguments in [
        json!({"program":"cargo","args":["check && echo"]}),
        json!({"program":"cargo","args":["check","--config"]}),
        json!({"program":"cargo","args":["test"],"approved":true}),
        json!({"program":"git","args":["push"]}),
        json!({"program":"cmd","args":["/C","echo"]}),
        json!({"program":"cargo","args":"check"}),
    ] {
        assert!(process::allowed_command(&call("run_command", arguments)).is_err());
    }
}

#[test]
fn cancelled_workers_do_not_read_apply_or_launch() {
    let root = Fixture::new();
    let proposal = root.tools().propose(&edit()).unwrap();
    let mut tools = root.tools().with_cancel(Arc::new(AtomicBool::new(true)));
    assert!(tools.execute(&read("src/main.rs")).is_err());
    assert!(tools.apply(&proposal).is_err());
    assert!(
        tools
            .execute(&call(
                "run_command",
                json!({"program":"cargo","args":["check"]})
            ))
            .is_err()
    );
}

#[test]
fn mcp_stdio_negotiates_before_invoking_one_tool() {
    let incoming = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{\"tools\":{}}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n"
    );
    let mut sent = Vec::new();
    let args = json!({"name":"demo","arguments":{"q":"hello\nworld"}});
    assert_eq!(
        protocol::exchange(Cursor::new(incoming), &mut sent, args.clone()).unwrap(),
        "ok"
    );
    let frames: Vec<Value> = String::from_utf8(sent)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["method"], "initialize");
    assert_eq!(frames[1]["method"], "notifications/initialized");
    assert_eq!(frames[2]["method"], "tools/call");
    assert_eq!(frames[2]["params"], args);
}

#[test]
fn mcp_is_opt_in_and_rejects_bad_responses() {
    let root = Fixture::new();
    let mcp = call("mcp", json!({"tool":"list","arguments":{}}));
    assert!(root.tools().execute(&mcp).is_err());
    assert!(
        root.tools()
            .with_mcp("server".into(), Vec::new())
            .execute(&mcp)
            .is_err()
    );
    for bytes in [
        b"{}".as_slice(),
        b"{}\n",
        b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n",
    ] {
        assert!(protocol::exchange(Cursor::new(bytes), Vec::new(), json!({})).is_err());
    }
}

#[test]
fn schemas_declare_every_property_required() {
    for definition in definitions().as_array().unwrap() {
        let params = &definition["function"]["parameters"];
        assert_eq!(params["additionalProperties"], false);
        assert_eq!(
            params["required"].as_array().unwrap().len(),
            params["properties"].as_object().unwrap().len()
        );
    }
}

#[test]
fn git_diff_command_includes_all_agents_md_hardening_flags() {
    let (program, args) = process::allowed_command(&call(
        "run_command",
        json!({"program":"git","args":["diff","--stat"]}),
    ))
    .expect("git diff --stat allowlisted");
    assert_eq!(program, "git");
    let joined = args.join(" ");
    for required in [
        "--no-optional-locks",
        "--no-pager",
        "core.fsmonitor=false",
        "core.hooksPath=",
        "diff.autoRefreshIndex=false",
        "safe.bareRepository=explicit",
        "protocol.allow=never",
        "hook.post-index-change.enabled=false",
        "diff.external=",
        "--no-ext-diff",
        "--no-textconv",
    ] {
        assert!(
            joined.contains(required),
            "missing required git hardening flag `{required}` in `{joined}`"
        );
    }
}

#[test]
fn git_status_command_includes_all_global_hardening_flags() {
    let (program, args) = process::allowed_command(&call(
        "run_command",
        json!({"program":"git","args":["status","--short"]}),
    ))
    .expect("git status --short allowlisted");
    assert_eq!(program, "git");
    let joined = args.join(" ");
    for required in [
        "--no-optional-locks",
        "--no-pager",
        "core.fsmonitor=false",
        "core.hooksPath=",
        "diff.autoRefreshIndex=false",
        "safe.bareRepository=explicit",
        "protocol.allow=never",
        "hook.post-index-change.enabled=false",
        "diff.external=",
    ] {
        assert!(
            joined.contains(required),
            "missing required git global hardening flag `{required}` in `{joined}`"
        );
    }
}

#[test]
fn windows_rename_backoff_table_matches_adr013() {
    assert_eq!(files::WIN_RENAME_RETRY_BACKOFF_MS, [10, 20, 30, 40]);
    assert!(files::is_retryable_win_rename_code(Some(5)));
    assert!(files::is_retryable_win_rename_code(Some(32)));
    assert!(!files::is_retryable_win_rename_code(Some(2)));
    assert!(!files::is_retryable_win_rename_code(None));
}
