//! Shim console mínimo (`koda-cli`, `subsystem = "console"`) para integração
//! síncrona com shells Windows/POSIX (`--wait`, `--help`, `--version`, `stdin`).
//!
//! No Windows, o executável GUI `koda.exe` utiliza `windows_subsystem = "windows"`,
//! o que impede que prompts de console aguardem sua execução ou recebam stdout.
//! Este shim lança o executável GUI irmão (`koda.exe` / `koda`) encaminhando todos
//! os argumentos `args_os()`, aguardando o handle do processo filho sob `--wait` e
//! propagando exatamente o código de saída (`0` ou `1` via `:cq` / `QuitWithErrorCode`).

#![deny(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use koda_runtime::cli::{CliAction, format_cli_help, parse_cli_args, stdin_effectively_terminal};

/// Resolve o executável GUI irmão a partir de `KODA_GUI_EXE` (testes) ou ao lado de `current_exe()`.
fn resolve_gui_executable(current_exe: Option<&Path>) -> PathBuf {
    if let Some(override_exe) = env::var_os("KODA_GUI_EXE").filter(|v| !v.is_empty()) {
        return PathBuf::from(override_exe);
    }
    let target_name = if cfg!(windows) { "koda.exe" } else { "koda" };
    if let Some(dir) = current_exe.and_then(Path::parent) {
        let candidate = dir.join(target_name);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(target_name)
}

fn launch_gui_from_args<I>(
    gui_exe: &Path,
    raw_args: I,
    wait: bool,
    inherit_stdin: bool,
) -> std::io::Result<i32>
where
    I: IntoIterator<Item = OsString>,
{
    let mut cmd = Command::new(gui_exe);
    cmd.args(raw_args);
    if !wait {
        if !inherit_stdin {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        let _child = cmd.spawn()?;
        return Ok(0);
    }

    let mut child = cmd.spawn()?;
    let status = child.wait()?;
    Ok(status.code().unwrap_or(1))
}

fn main() -> ExitCode {
    let stdin_is_tty = stdin_effectively_terminal();
    let plan = match parse_cli_args("koda", stdin_is_tty, true) {
        Ok(CliAction::ShowHelp) => {
            print!("{}", format_cli_help("koda", true));
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::ShowVersion) => {
            println!("koda {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(CliAction::SharedTool(code)) => {
            return if code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(u8::try_from(code).unwrap_or(1))
            };
        }
        Ok(CliAction::Run(plan)) => plan,
        Err(err) => {
            eprintln!("koda: {err}");
            return ExitCode::FAILURE;
        }
    };

    let current = env::current_exe().ok();
    let gui_exe = resolve_gui_executable(current.as_deref());
    match launch_gui_from_args(&gui_exe, env::args_os().skip(1), plan.wait, plan.read_stdin) {
        Ok(0) => ExitCode::SUCCESS,
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(err) => {
            eprintln!("koda-cli: failed to launch '{}': {err}", gui_exe.display());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_gui_falls_back_cleanly_to_sibling_or_default() {
        let missing = PathBuf::from(if cfg!(windows) {
            r"Z:\nonexistent_koda_dir\koda-cli.exe"
        } else {
            "/nonexistent_koda_dir/koda-cli"
        });
        let expected = if cfg!(windows) { "koda.exe" } else { "koda" };
        assert_eq!(
            resolve_gui_executable(Some(&missing)),
            PathBuf::from(expected)
        );

        let temp = std::env::temp_dir().join(format!("koda_shim_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp);
        let gui = temp.join(expected);
        std::fs::write(&gui, b"").expect("dummy exe");
        let shim = temp.join("koda-cli");
        assert_eq!(resolve_gui_executable(Some(&shim)), gui);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn launch_wait_propagates_child_exit_codes() {
        let helper = if cfg!(windows) {
            PathBuf::from("cmd.exe")
        } else {
            PathBuf::from("/bin/sh")
        };

        let ok_args: Vec<OsString> = if cfg!(windows) {
            vec!["/c".into(), "exit 0".into()]
        } else {
            vec!["-c".into(), "exit 0".into()]
        };
        assert_eq!(
            launch_gui_from_args(&helper, ok_args, true, false).unwrap(),
            0
        );

        let err_args: Vec<OsString> = if cfg!(windows) {
            vec!["/c".into(), "exit 1".into()]
        } else {
            vec!["-c".into(), "exit 1".into()]
        };
        assert_eq!(
            launch_gui_from_args(&helper, err_args, true, false).unwrap(),
            1
        );
    }
}
