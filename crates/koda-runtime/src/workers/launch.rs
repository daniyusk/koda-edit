//! One supervised process per session. Blocking pipe readers never run on the UI thread.
use super::{WorkerEvent, WorkerHub};
use crossbeam_channel::{Receiver, Sender, bounded, select};
use koda_core::execution::{Launch, RunCommand, RunEvent};
use koda_plugin::WorkspaceTrustStore;
use koda_process::IsolatedChild;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;

impl WorkerHub {
    pub(crate) fn launch(&self, root: PathBuf, request: Launch) -> Sender<Launch> {
        let (tx, rx) = bounded(4);
        let events = self.event_tx.clone();
        let wake = self.wake.clone();
        let send = move |event| {
            let _ = events.send(WorkerEvent::Run(event));
            wake.wake();
        };
        let error_tx = self.event_tx.clone();
        if let Err(err) = thread::Builder::new()
            .name("koda-launch".into())
            .spawn(move || {
                let outcome = start(&root, &request, rx, &send);
                send(end_event(
                    outcome.unwrap_or_else(|e| format!("Launch failed: {e}")),
                ));
            })
        {
            let _ = error_tx.send(WorkerEvent::Run(end_event(err.to_string())));
            self.wake.wake();
        }
        tx
    }
}
fn end_event(msg: String) -> RunEvent {
    RunEvent {
        text: msg.into(),
        at: None,
        paused: false,
        finished: true,
    }
}

fn start(
    root: &Path,
    request: &Launch,
    rx: Receiver<Launch>,
    send: &impl Fn(RunEvent),
) -> io::Result<String> {
    let trust = WorkspaceTrustStore::new().evaluate(root);
    if !trust.state.allows_workspace_local_execution() {
        return Err(io::Error::other("Untrusted workspace"));
    }
    let root = root.canonicalize()?;
    let path = request.path.canonicalize()?;
    if !path.starts_with(&root) || !path.is_file() {
        return Err(io::Error::other("File outside workspace"));
    }
    let (root, path) = (plain(root), plain(path));
    let (program, args) = command(&root, &path, request)?;
    send(RunEvent {
        text: format!("{:?} · {}", request.command, path.display()).into(),
        at: None,
        paused: false,
        finished: false,
    });
    supervise(&root, &path, program, &args, rx, send)
}

/// Resolved path as the tools expect it. `node --test` does not find files under `\\?\`.
fn plain(path: PathBuf) -> PathBuf {
    match path.to_str().map(koda_core::workspace::display_path) {
        Some(shown) => PathBuf::from(shown.into_owned()),
        None => path,
    }
}

fn command(root: &Path, path: &Path, request: &Launch) -> io::Result<(&'static str, Vec<String>)> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let mut extra = Vec::new();
    let config = root.join(".koda/launch.json");
    if config.try_exists()? {
        if !config.canonicalize()?.starts_with(root) || config.metadata()?.len() > 65536 {
            return Err(io::Error::other("Invalid .koda/launch.json"));
        }
        let parsed: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(config)?.take(65536))?;
        if let Some(args) = parsed.get(ext).and_then(|v| v.get("args")) {
            extra = serde_json::from_value::<Vec<String>>(args.clone())?;
        }
    }
    let file = path
        .to_str()
        .ok_or_else(|| io::Error::other("Invalid file name"))?
        .to_owned();
    match (ext, request.command) {
        ("py", RunCommand::Run | RunCommand::Debug | RunCommand::Test) => {
            let mut args = vec![
                "-I".into(),
                "-u".into(),
                "-X".into(),
                "utf8".into(),
                "-c".into(),
                include_str!("launch.py").into(),
                file,
                format!("{:?}", request.command),
                serde_json::to_string(&request.breaks)?,
            ];
            args.extend(extra);
            Ok((if cfg!(windows) { "python" } else { "python3" }, args))
        }
        ("rs", RunCommand::Run | RunCommand::Test) => {
            let mut args = vec![
                if request.command == RunCommand::Test {
                    "test".into()
                } else {
                    "run".into()
                },
                "--offline".into(),
                "--".into(),
            ];
            args.extend(extra);
            Ok(("cargo", args))
        }
        ("js" | "mjs" | "cjs", RunCommand::Run | RunCommand::Test) => {
            let mut args = Vec::new();
            if request.command == RunCommand::Test {
                args.push("--test".into());
            }
            args.push(file);
            args.extend(extra);
            Ok(("node", args))
        }
        _ => Err(io::Error::other(
            "Run/tests: Python, Rust, JavaScript. Debug: Python.",
        )),
    }
}

fn reader(stream: impl Read + Send + 'static, tx: Sender<String>) -> io::Result<()> {
    thread::Builder::new()
        .name("koda-console".into())
        .spawn(move || {
            let mut pipe = BufReader::new(stream);
            loop {
                let mut bytes = Vec::new();
                match pipe.by_ref().take(16384).read_until(b'\n', &mut bytes) {
                    Ok(0) | Err(_) => break,
                    _ => {
                        if tx
                            .send(String::from_utf8_lossy(&bytes).trim_end().to_string())
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        })?;
    Ok(())
}
fn line_event(path: &Path, line: String) -> RunEvent {
    let (text, line, paused) = line
        .strip_prefix("@koda ")
        .and_then(|s| serde_json::from_str::<(String, Option<u32>, bool)>(s).ok())
        .unwrap_or((line, None, false));
    let mut end = text.len().min(2048);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    RunEvent {
        text: text[..end].into(),
        at: line.map(|row| (path.to_owned(), row)),
        paused,
        finished: false,
    }
}
fn supervise(
    root: &Path,
    path: &Path,
    program: &str,
    args: &[String],
    rx: Receiver<Launch>,
    send: &impl Fn(RunEvent),
) -> io::Result<String> {
    let (mut child, mut input, out, err) =
        IsolatedChild::spawn(Path::new(program), args, &[], root)?;
    let (tx, lines) = bounded(64);
    reader(out, tx.clone())?;
    reader(err, tx)?;
    let mut count = 0;
    loop {
        select! {
            recv(rx)->cmd=>{
                let Ok(cmd)=cmd else{child.kill_and_reap();return Ok("Stopped".into());};
                let action=match cmd.command{
                    RunCommand::Stop=>{child.kill_and_reap();return Ok("Stopped".into());},
                    RunCommand::Step=>"step",RunCommand::Next=>"next",RunCommand::Out=>"out",
                    RunCommand::Debug=>"continue",_=>continue,
                };
                writeln!(input,"{}",serde_json::to_string(&(action,cmd.breaks))?)?;
                count=0;
            }
            recv(lines)->line=>{
                let Ok(line)=line else{break;};
                if line.is_empty(){continue;}
                let event=line_event(path,line);
                count+=1;
                if count<=1024 || event.paused{send(event);}
                else if count==1025{send(line_event(path,"Output limit reached".into()));}
            }
        }
    }
    let status = child.wait_reap()?;
    Ok(format!(
        "Process finished · {}",
        status.map_or_else(|| "unknown".into(), |s| s.to_string())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn console_links_only_reference_the_launched_file() {
        let file = Path::new("example.py");
        let ev = line_event(file, r#"@koda ["PASS  example", 7, false]"#.into());
        assert_eq!(ev.at, Some((file.to_owned(), 7)));
        assert!(!ev.paused);
        assert!(line_event(file, "unknown".into()).at.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn tools_receive_paths_without_the_verbatim_prefix() {
        let shown = |s: &str| plain(PathBuf::from(s));
        assert_eq!(shown(r"\\?\C:\demo\a.js"), Path::new(r"C:\demo\a.js"));
        assert_eq!(shown(r"\\?\UNC\srv\a.js"), Path::new(r"\\srv\a.js"));
        assert_eq!(shown(r"C:\demo\a.js"), Path::new(r"C:\demo\a.js"));
    }

    #[test]
    #[ignore = "requires Node.js on PATH"]
    fn live_node_finds_the_test_file() {
        let root = std::env::temp_dir().join(format!("koda-node-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("sum.test.js");
        std::fs::write(&file, "require('node:test')('sum', () => {})\n").unwrap();
        let dir = plain(root.canonicalize().unwrap());
        let file = plain(file.canonicalize().unwrap());
        let launch = Launch {
            path: file.clone(),
            command: RunCommand::Test,
            breaks: Vec::new(),
        };
        let (program, args) = command(&dir, &file, &launch).unwrap();
        let (_tx, rx) = bounded(4);
        let hits = std::cell::RefCell::new(Vec::new());
        let result = supervise(&dir, &file, program, &args, rx, &|event| {
            hits.borrow_mut().push(event);
        });
        let events = hits.into_inner();
        assert!(result.unwrap().ends_with('0'), "{events:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    #[ignore = "requires Python 3 on PATH"]
    fn live_python_steps_and_reports_navigable_tests() {
        let root = std::env::temp_dir().join(format!("koda-steps-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("example.py");
        std::fs::write(&file,"import unittest\ndef add(n):\n    x=n+1\n    return x\nclass Example(unittest.TestCase):\n    def test_sum(self): self.assertEqual(add(2),3)\nif __name__=='__main__': print(add(41))\n").unwrap();
        for command_mode in [RunCommand::Debug, RunCommand::Test] {
            let launch = Launch {
                path: file.clone(),
                command: command_mode,
                breaks: vec![3],
            };
            let (program, args) = command(&root, &file, &launch).unwrap();
            let (tx, rx) = bounded(4);
            let hits = std::cell::RefCell::new(Vec::new());
            let result = supervise(&root, &file, program, &args, rx, &|event| {
                if event.paused {
                    let command = if event.at.as_ref().unwrap().1 == 3 {
                        RunCommand::Next
                    } else {
                        RunCommand::Debug
                    };
                    tx.send(Launch {
                        command,
                        ..launch.clone()
                    })
                    .unwrap();
                }
                hits.borrow_mut().push(event);
            })
            .unwrap();
            let events = hits.into_inner();
            assert!(result.ends_with('0'), "{events:?}");
            if command_mode == RunCommand::Debug {
                assert_eq!(events.iter().filter(|e| e.paused).count(), 2);
                assert!(events.iter().any(|e| e.text.contains("x = 42")));
                assert!(events.iter().any(|e| e.text == "42"));
            } else {
                assert!(
                    events
                        .iter()
                        .any(|e| e.text.starts_with("PASS") && e.at == Some((file.clone(), 6)))
                );
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
