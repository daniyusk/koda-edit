//! Subsistemas PTY nativos direto ao sistema operacional (`rustix` no Unix e ConPTY no Windows).

use std::io::{self, Read, Write};
use std::path::PathBuf;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

/// Configuração para criação de uma sessão PTY filha.
#[derive(Debug, Clone)]
pub struct PtyConfig {
    /// Executável a ser iniciado (se `None`, resolve o shell padrão do sistema).
    pub program: Option<PathBuf>,
    /// Argumentos passados ao executável.
    pub args: Vec<String>,
    /// Diretório de trabalho inicial (se `None`, herda o diretório atual).
    pub cwd: Option<PathBuf>,
    /// Variáveis de ambiente adicionais/sobrescritas.
    pub env: Vec<(String, String)>,
    /// Largura inicial em colunas.
    pub cols: u16,
    /// Altura inicial em linhas.
    pub rows: u16,
}

impl Default for PtyConfig {
    fn default() -> Self {
        Self {
            program: None,
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
        }
    }
}

/// Canal de leitura síncrono da saída do PTY (`Send + io::Read`).
#[derive(Debug)]
pub struct PtyReader {
    inner: platform::PlatformReader,
}

impl Read for PtyReader {
    #[inline]
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

/// Canal de escrita síncrono para entrada do PTY (`Send + io::Write`).
#[derive(Debug)]
pub struct PtyWriter {
    inner: platform::PlatformWriter,
}

impl Write for PtyWriter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Controle de ciclo de vida, redimensionamento e encerramento seguro do processo PTY.
#[derive(Debug)]
pub struct PtyProcess {
    inner: platform::PlatformProcess,
}

impl PtyProcess {
    /// Identificador de processo (PID) do shell/comando filho.
    #[inline]
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.inner.pid()
    }

    /// Atualiza as dimensões do PTY no kernel (`TIOCSWINSZ` / `ResizePseudoConsole`).
    #[inline]
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.inner.resize(cols.max(1), rows.max(1))
    }

    /// Verifica de forma não bloqueante se o processo filho já encerrou.
    #[inline]
    pub fn try_wait(&mut self) -> io::Result<Option<i32>> {
        self.inner.try_wait()
    }

    /// Encerra a sessão de forma determinística sem deixar processos órfãos ou deadlocks.
    #[inline]
    pub fn shutdown(&mut self) -> io::Result<i32> {
        self.inner.shutdown()
    }
}

/// Sessão PTY completa recém-iniciada, podendo ser dividida em leitor, escritor e controle.
#[derive(Debug)]
pub struct PtySession {
    reader: PtyReader,
    writer: PtyWriter,
    process: PtyProcess,
}

impl PtySession {
    /// Inicia o processo filho conectado a um PTY nativo conforme `config`.
    pub fn spawn(config: &PtyConfig) -> io::Result<Self> {
        let (reader, writer, process) = platform::spawn_pty(config)?;
        Ok(Self {
            reader: PtyReader { inner: reader },
            writer: PtyWriter { inner: writer },
            process: PtyProcess { inner: process },
        })
    }

    /// Divide a sessão em `(PtyReader, PtyWriter, PtyProcess)` para threads independentes.
    #[inline]
    #[must_use]
    pub fn split(self) -> (PtyReader, PtyWriter, PtyProcess) {
        (self.reader, self.writer, self.process)
    }

    /// Referência ao canal de leitura.
    #[inline]
    pub fn reader_mut(&mut self) -> &mut PtyReader {
        &mut self.reader
    }

    /// Referência ao canal de escrita.
    #[inline]
    pub fn writer_mut(&mut self) -> &mut PtyWriter {
        &mut self.writer
    }

    /// Referência ao controlador de processo.
    #[inline]
    pub fn process_mut(&mut self) -> &mut PtyProcess {
        &mut self.process
    }
}

/// Resolve o shell padrão do sistema operacional quando `PtyConfig::program` é `None`.
#[must_use]
pub fn resolve_default_shell() -> PathBuf {
    #[cfg(windows)]
    {
        // Mesmo padrão do Windows Terminal/VS Code: PowerShell 7 → Windows PowerShell → COMSPEC.
        if let Some(pwsh) = find_in_path("pwsh.exe") {
            return pwsh;
        }
        if let Ok(root) = std::env::var("SystemRoot") {
            let legacy =
                PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
            if legacy.is_file() {
                return legacy;
            }
        }
        if let Ok(comspec) = std::env::var("COMSPEC")
            && !comspec.trim().is_empty()
        {
            return PathBuf::from(comspec);
        }
        PathBuf::from("cmd.exe")
    }
    #[cfg(unix)]
    {
        if let Ok(shell) = std::env::var("SHELL")
            && !shell.trim().is_empty()
        {
            return PathBuf::from(shell);
        }
        PathBuf::from("/bin/sh")
    }
}

/// Procura `exe` apenas nos diretórios absolutos de `PATH` (sem executar nada; apenas `is_file`).
#[cfg(windows)]
fn find_in_path(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    find_in_path_list(exe, &path)
}

/// Procura `exe` somente em entradas absolutas de uma variável `PATH` (evita CWE-427 em
/// entradas vazias `;;` ou relativas `.` que resolveriam no CWD de repositórios não confiáveis).
#[cfg(any(windows, test))]
fn find_in_path_list(exe: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(exe))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::find_in_path_list;
    use std::ffi::OsString;
    use std::path::PathBuf;

    #[test]
    fn find_in_path_ignores_empty_and_relative_entries() {
        let dir = std::env::temp_dir().join(format!("koda_term_path_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let exe_name = "koda_fake_pwsh.exe";
        let abs_exe = dir.join(exe_name);
        std::fs::write(&abs_exe, b"").expect("write fake exe");

        // Entradas vazias ou relativas não podem resolver nenhum executável.
        let rel_only = std::env::join_paths([PathBuf::new(), PathBuf::from(".")]).expect("join");
        assert!(find_in_path_list(exe_name, &rel_only).is_none());

        // Entrada absoluta após entradas vazias/relativas é encontrada com segurança.
        let mixed: OsString =
            std::env::join_paths([PathBuf::new(), PathBuf::from("."), dir.clone()]).expect("join");
        assert_eq!(find_in_path_list(exe_name, &mixed), Some(abs_exe));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
