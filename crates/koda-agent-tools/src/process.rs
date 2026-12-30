//! Processos supervisionados. Limitar um grupo de processos e o ambiente não
//! substitui uma sandbox do sistema operacional. Cargo pode executar build.rs e testes.
use super::{ToolCall, Toolbox, files, protocol};
use koda_process::{IsolatedChild, drain_stderr_bounded, spawn_stderr_drainer};
use serde_json::Value;
use std::io::BufReader;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{env, thread};

/// Flags globais de endurecimento Git exigidas por `AGENTS.md` §7 (Invariante 1).
const HARDENED_GIT_GLOBAL_FLAGS: &[&str] = &[
    "--no-optional-locks",
    "--no-pager",
    "-c",
    "core.fsmonitor=false",
    "-c",
    if cfg!(windows) {
        "core.hooksPath=NUL"
    } else {
        "core.hooksPath=/dev/null"
    },
    "-c",
    "diff.autoRefreshIndex=false",
    "-c",
    "safe.bareRepository=explicit",
    "-c",
    "protocol.allow=never",
    "-c",
    "hook.post-index-change.enabled=false",
    "-c",
    "diff.external=",
];

fn hardened_git_args(subcommand_args: &[&str]) -> Vec<String> {
    HARDENED_GIT_GLOBAL_FLAGS
        .iter()
        .chain(subcommand_args.iter())
        .map(|s| (*s).to_owned())
        .collect()
}

pub(super) fn allowed_command(call: &ToolCall) -> Result<(String, Vec<String>), String> {
    call.keys(&["program", "args"])?;
    let program = call.field("program")?;
    let args = call.arguments["args"]
        .as_array()
        .ok_or("Expected string arguments")?;
    if args.len() > 2 {
        return Err("Command is not allowlisted".into());
    }
    let args = args
        .iter()
        .map(|v| v.as_str().ok_or("Expected string arguments"))
        .collect::<Result<Vec<_>, _>>()?;
    match (program, args.as_slice()) {
        ("cargo", ["check" | "test"]) | ("cargo", ["fmt", "--check"]) => Ok((
            program.to_owned(),
            args.into_iter().map(str::to_owned).collect(),
        )),
        ("git", ["status", "--short"]) => {
            Ok(("git".to_owned(), hardened_git_args(&["status", "--short"])))
        }
        ("git", ["diff", "--stat"]) => Ok((
            "git".to_owned(),
            hardened_git_args(&["diff", "--no-ext-diff", "--no-textconv", "--stat"]),
        )),
        _ => Err("Command is not allowlisted".into()),
    }
}

fn executable(path: &Path, root: &Path) -> bool {
    path.is_absolute()
        && path.is_file()
        && (!cfg!(windows)
            || path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("exe")))
        && path.canonicalize().is_ok_and(|p| !p.starts_with(root))
}

fn environment(root: &Path) -> Vec<(String, String)> {
    let mut env: Vec<_> = [
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
        "LOCALAPPDATA",
        "APPDATA",
        "CARGO_HOME",
        "RUSTUP_HOME",
    ]
    .into_iter()
    .filter_map(|k| env::var(k).ok().map(|v| (k.to_owned(), v)))
    .collect();
    if let Some(paths) = env::var_os("PATH") {
        let safe = env::split_paths(&paths).filter(|dir| {
            dir.is_absolute() && dir.canonicalize().is_ok_and(|p| !p.starts_with(root))
        });
        if let Ok(path) = env::join_paths(safe) {
            env.push(("PATH".into(), path.to_string_lossy().into_owned()));
        }
    }
    for (key, value) in [
        ("CARGO_NET_OFFLINE", "true"),
        ("CARGO_TERM_COLOR", "never"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_CONFIG_COUNT", "2"),
        ("GIT_CONFIG_KEY_0", "core.fsmonitor"),
        ("GIT_CONFIG_VALUE_0", "false"),
        ("GIT_CONFIG_KEY_1", "core.hooksPath"),
        (
            "GIT_CONFIG_VALUE_1",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        ),
    ] {
        env.push((key.to_owned(), value.to_owned()));
    }
    env
}

impl Toolbox {
    pub(super) fn command(&self, call: &ToolCall) -> Result<String, String> {
        let (program, args) = allowed_command(call)?;
        let root = self.directory()?;
        let name = format!("{program}{}", env::consts::EXE_SUFFIX);
        let path = env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|dir| {
                dir.is_absolute() && dir.canonicalize().is_ok_and(|p| !p.starts_with(&root))
            })
            .map(|dir| dir.join(&name))
            .find(|p| executable(p, &root))
            .ok_or("Allowlisted executable not found outside workspace")?;
        self.run(&root, &path, &args, None)
    }

    pub(super) fn mcp_request(&self, call: &ToolCall) -> Result<String, String> {
        let (program, args) = self.mcp.as_ref().ok_or("MCP server not configured")?;
        let root = self.directory()?;
        if !executable(program, &root) {
            return Err("Configure a trusted absolute executable outside the workspace".into());
        }
        self.run(&root, program, args, Some(protocol::parameters(call)?))
    }

    fn run(
        &self,
        root: &Path,
        program: &Path,
        args: &[String],
        params: Option<Value>,
    ) -> Result<String, String> {
        let is_mcp = params.is_some();
        let timeout = Duration::from_secs(if is_mcp { 30 } else { 90 });
        let environment = environment(root);
        self.active()?;
        let (mut child, stdin, stdout, stderr) =
            IsolatedChild::spawn_sanitized_stdio(program, args, &environment, root, is_mcp)
                .map_err(|_| "Failed to launch approved tool")?;
        let error = spawn_stderr_drainer("koda-agent-stderr", stderr, files::RESULT_BYTES, None)
            .map_err(|_| "Cannot drain tool stderr")?;
        let out = thread::Builder::new()
            .name("koda-agent-stdout".into())
            .spawn(move || match params {
                Some(p) => protocol::exchange(
                    BufReader::new(stdout),
                    stdin.ok_or("MCP stdin unavailable")?,
                    p,
                ),
                None => Ok(String::from_utf8_lossy(&drain_stderr_bounded(
                    stdout,
                    files::RESULT_BYTES,
                    None,
                ))
                .into_owned()),
            })
            .map_err(|_| "Cannot drain tool stdout")?;

        let deadline = Instant::now() + timeout;
        let mut status = None;
        loop {
            self.active()?;
            if Instant::now() >= deadline {
                return Err("Tool timed out".into());
            }
            if status.is_none() {
                status = child.try_wait().map_err(|_| "Cannot monitor process")?;
            }
            if out.is_finished() && (is_mcp || (status.is_some() && error.is_finished())) {
                break;
            }
            thread::sleep(Duration::from_millis(16));
        }
        let output = out.join().map_err(|_| "Tool output unavailable")??;
        let result = if is_mcp {
            // EOF em stdin é a primeira fase de encerramento do MCP stdio.
            let _ = child.wait_with_timeout(Duration::from_millis(200));
            output
        } else {
            let stderr = error.join().map_err(|_| "Tool diagnostics unavailable")?;
            let status = status.ok_or("Missing exit status")?;
            format!("{status}\n{output}\n{}", String::from_utf8_lossy(&stderr))
        };
        self.active()?;
        if files::sensitive(&result) {
            return Err("Potential credentials in tool result. Output withheld.".into());
        }
        Ok(files::limit(&result))
    }
}
