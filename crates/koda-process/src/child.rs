//! Abstração RAII [`IsolatedChild`] com isolamento por grupo de processos (Unix)
//! ou Job Object (Windows) e coleta determinística (`wait()`).

use std::io;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use crate::unix;
#[cfg(windows)]
use crate::windows::WindowsJobObject;

/// Opções configuráveis de ambiente e `stdin` para [`IsolatedChild::spawn_with_options`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SpawnOptions<'a> {
    /// Quando `true`, limpa integralmente o ambiente herdado (`Command::env_clear`)
    /// antes de aplicar `env_set` e `env_pairs`.
    pub clear_env: bool,
    /// Variáveis de ambiente removidas explicitamente antes de aplicar `env_set`.
    pub env_remove: &'a [&'a str],
    /// Pares estáticos `(chave, valor)` aplicados ao ambiente do processo filho.
    pub env_set: &'a [(&'a str, &'a str)],
    /// Pares dinâmicos `(String, String)` aplicados ao ambiente do processo filho.
    pub env_pairs: &'a [(String, String)],
    /// Quando `true`, abre `stdin` como pipe (`Stdio::piped()`); caso contrário `Stdio::null()`.
    pub stdin_piped: bool,
}

/// Processo filho isolado em seu próprio grupo de processos / Job Object com coleta RAII.
#[derive(Debug)]
pub struct IsolatedChild {
    child: Child,
    reaped: bool,
    #[cfg(unix)]
    pgid: u32,
    #[cfg(windows)]
    job: Option<WindowsJobObject>,
}

impl IsolatedChild {
    /// Inicia um processo filho isolado com pipes `stdin`/`stdout`/`stderr`.
    pub fn spawn(
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
    ) -> io::Result<(Self, ChildStdin, ChildStdout, ChildStderr)> {
        let (child, stdin_opt, stdout, stderr) =
            Self::spawn_with_stdio(program, args, env, cwd, true)?;
        let stdin =
            stdin_opt.ok_or_else(|| io::Error::other("child stdin pipe unavailable"))?;
        Ok((child, stdin, stdout, stderr))
    }

    /// Inicia um processo filho isolado com `stdout`/`stderr` em pipes e `stdin`
    /// configurável (`Stdio::piped()` quando `stdin_piped == true`, `Stdio::null()` caso contrário).
    pub fn spawn_with_stdio(
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
        stdin_piped: bool,
    ) -> io::Result<(Self, Option<ChildStdin>, ChildStdout, ChildStderr)> {
        Self::spawn_with_options(
            program,
            args,
            cwd,
            SpawnOptions {
                clear_env: false,
                env_pairs: env,
                stdin_piped,
                ..SpawnOptions::default()
            },
        )
    }

    /// Inicia um processo filho isolado limpando integralmente o ambiente herdado
    /// (`Command::env_clear`) e fornecendo exclusivamente as variáveis em `env`.
    pub fn spawn_sanitized_stdio(
        program: &Path,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
        stdin_piped: bool,
    ) -> io::Result<(Self, Option<ChildStdin>, ChildStdout, ChildStderr)> {
        Self::spawn_with_options(
            program,
            args,
            cwd,
            SpawnOptions {
                clear_env: true,
                env_pairs: env,
                stdin_piped,
                ..SpawnOptions::default()
            },
        )
    }

    /// Inicia um processo filho isolado aplicando [`SpawnOptions`] explícitas.
    pub fn spawn_with_options(
        program: &Path,
        args: &[String],
        cwd: &Path,
        options: SpawnOptions<'_>,
    ) -> io::Result<(Self, Option<ChildStdin>, ChildStdout, ChildStderr)> {
        let mut cmd = Command::new(program);
        if options.clear_env {
            cmd.env_clear();
        }
        for key in options.env_remove {
            cmd.env_remove(key);
        }
        cmd.args(args)
            .current_dir(cwd)
            .stdin(if options.stdin_piped {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        for &(k, v) in options.env_set {
            cmd.env(k, v);
        }
        for (k, v) in options.env_pairs {
            cmd.env(k, v);
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Isola o processo filho em seu próprio grupo de processos (`pgid == pid`).
            cmd.process_group(0);
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // `CREATE_NO_WINDOW` evita abertura de console visível ao lançar servidores/tools.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn()?;

        let stdin = if options.stdin_piped {
            Some(
                child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("child stdin pipe unavailable"))?,
            )
        } else {
            None
        };
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("child stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("child stderr pipe unavailable"))?;

        #[cfg(unix)]
        let pgid = child.id();

        #[cfg(windows)]
        let job = WindowsJobObject::create_and_assign(&child);

        Ok((
            Self {
                child,
                reaped: false,
                #[cfg(unix)]
                pgid,
                #[cfg(windows)]
                job,
            },
            stdin,
            stdout,
            stderr,
        ))
    }

    /// Identificador de processo (PID) atribuído pelo sistema operacional.
    #[inline]
    #[must_use]
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Indica se o processo já foi coletado (`wait()` ou `try_wait()` bem-sucedido).
    #[inline]
    #[must_use]
    pub const fn is_reaped(&self) -> bool {
        self.reaped
    }

    /// Verifica de forma não bloqueante se o processo já terminou (coletando se sim).
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }

    /// Envia sinal gracioso ao grupo de processos (`SIGTERM` no Unix).
    ///
    /// Retorna `true` se um sinal gracioso foi enviado e merece janela de espera;
    /// retorna `false` em plataformas sem `SIGTERM` (Windows), onde fechar `stdin`
    /// cumpre o papel gracioso.
    pub fn signal_graceful(&mut self) -> bool {
        if self.reaped {
            return false;
        }

        #[cfg(unix)]
        {
            unix::signal_group_graceful(self.pgid)
        }

        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Força o encerramento de toda a árvore de processos (`SIGKILL` / `TerminateJobObject`).
    pub fn terminate_force(&mut self) {
        if self.reaped {
            return;
        }

        #[cfg(unix)]
        {
            unix::signal_group_force(self.pgid);
            let _ = self.child.kill();
        }

        #[cfg(windows)]
        {
            if let Some(ref job) = self.job {
                job.terminate();
            }
            let _ = self.child.kill();
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = self.child.kill();
        }
    }

    /// Aguarda explicitamente o término do processo filho (`waitpid` / `WaitForSingleObject`),
    /// garantindo zero processos zumbis.
    pub fn wait_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(Some(status))
    }

    /// Encerra forçadamente todo o grupo de processos / Job Object e aguarda `wait()`.
    pub fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        self.terminate_force();
        let _ = self.child.wait();
        self.reaped = true;
    }

    /// Aguarda o término do processo até `timeout`; se expirar, encerra toda a
    /// árvore de processos, executa `wait()` e retorna `Ok(None)`.
    pub fn wait_with_timeout(&mut self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let deadline = Instant::now() + timeout;
        let mut sleep_dur = Duration::from_millis(1);
        loop {
            if let Some(status) = self.child.try_wait()? {
                self.reaped = true;
                return Ok(Some(status));
            }
            let now = Instant::now();
            if now >= deadline {
                self.kill_and_reap();
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(sleep_dur));
            sleep_dur = (sleep_dur * 2).min(Duration::from_millis(5));
        }
    }
}

impl Drop for IsolatedChild {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            self.reaped = true;
            return;
        }
        self.terminate_force();
        let _ = self.child.wait();
        self.reaped = true;
    }
}
