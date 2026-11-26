//! Abstração de I/O posicional *thread-safe* para o Tier 2 (zero `mmap`).
//!
//! - Em Unix delega para `std::os::unix::fs::FileExt::read_at` (`pread`).
//! - Em Windows delega para `std::os::windows::fs::FileExt::seek_read`.
//! - Fornece [`MemoryReader`] para testes determinísticos sem disco, incluindo
//!   simulação controlada de truncamento externo via [`MemoryReader::truncate`].

use core::fmt;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Identificador compacto de um arquivo de suporte (*backing file*) no Tier 2.
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(pub u32);

/// Interface de leitura posicional imutável e *thread-safe* para o Tier 2.
///
/// Substitui integralmente `mmap`, transformando truncamentos externos ou erros
/// de disco em [`io::Result`] seguros e tratáveis, sem risco de `SIGBUS` ou UB.
pub trait PositionalReader: Send + Sync + fmt::Debug {
    /// Lê até `buf.len()` bytes a partir de `offset`, retornando a quantidade de
    /// bytes efetivamente lidos (`0` indica EOF).
    ///
    /// Chamadas concorrentes com deslocamentos distintos são seguras e não
    /// dependem de nenhum cursor compartilhado de arquivo.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    /// Retorna o comprimento atual do arquivo de suporte em bytes.
    fn byte_len(&self) -> io::Result<u64>;

    /// Lê repetidamente a partir de `offset` até preencher `buf` ou atingir EOF,
    /// retentando automaticamente em `ErrorKind::Interrupted`.
    fn read_at_all(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<usize> {
        let mut total = 0usize;
        while !buf.is_empty() {
            match self.read_at(offset, buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    offset = offset.saturating_add(n as u64);
                    buf = &mut buf[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(total)
    }

    /// Lê exatamente `buf.len()` bytes a partir de `offset`, retornando
    /// [`io::ErrorKind::UnexpectedEof`] se o arquivo terminar antes (ex.: truncamento externo).
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let read = self.read_at_all(offset, buf)?;
        if read < buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "leitura posicional truncada no offset {offset}: esperados {} bytes, lidos {read}",
                    buf.len()
                ),
            ));
        }
        Ok(())
    }
}

/// Leitor posicional sobre arquivo real do sistema operacional (`std::fs::File`).
///
/// Utiliza `read_at` no Unix e `seek_read` no Windows sem nenhum bloco `unsafe`.
#[derive(Debug)]
pub struct OsFileReader {
    file: File,
}

impl OsFileReader {
    /// Abre `path` em modo somente-leitura para acesso posicional Tier 2.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = File::open(path)?;
        Ok(Self { file })
    }

    /// Encapsula um [`File`] já aberto em modo de leitura.
    #[inline]
    pub const fn from_file(file: File) -> Self {
        Self { file }
    }

    /// Devolve o [`File`] interno.
    #[inline]
    pub fn into_inner(self) -> File {
        self.file
    }
}

impl PositionalReader for OsFileReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_at(buf, offset)
        }

        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            // No Windows, `seek_read` invoca `ReadFile` com `OVERLAPPED` explícito
            // contendo o deslocamento, serializando no kernel por handle de forma segura.
            self.file.seek_read(buf, offset)
        }
    }

    fn byte_len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
}

/// Leitor posicional em memória para testes determinísticos sem disco.
///
/// Suporta simular truncamento externo de forma lock-free via [`Self::truncate`].
pub struct MemoryReader {
    data: Arc<[u8]>,
    visible_len: AtomicU64,
}

impl fmt::Debug for MemoryReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryReader")
            .field("visible_len", &self.current_len())
            .field("capacity", &self.data.len())
            .finish()
    }
}

impl MemoryReader {
    /// Cria um [`MemoryReader`] a partir de bytes contíguos.
    pub fn new(data: impl Into<Arc<[u8]>>) -> Self {
        let data: Arc<[u8]> = data.into();
        let len = data.len() as u64;
        Self {
            data,
            visible_len: AtomicU64::new(len),
        }
    }

    /// Cria um [`MemoryReader`] a partir de uma string UTF-8.
    #[expect(
        clippy::should_implement_trait,
        reason = "construtor infalível ergonômico consistente com TextBuffer::from_str; From<&str> também está implementado"
    )]
    pub fn from_str(text: &str) -> Self {
        Self::new(text.as_bytes().to_vec())
    }

    /// Reduz o comprimento visível para simular truncamento externo concorrente.
    pub fn truncate(&self, new_len: u64) {
        let clamped = new_len.min(self.data.len() as u64);
        self.visible_len.store(clamped, Ordering::Release);
    }

    /// Retorna o comprimento lógico atual em bytes.
    #[inline]
    pub fn current_len(&self) -> u64 {
        self.visible_len.load(Ordering::Acquire)
    }
}

impl From<&str> for MemoryReader {
    #[inline]
    fn from(text: &str) -> Self {
        Self::from_str(text)
    }
}

impl PositionalReader for MemoryReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let visible = self.visible_len.load(Ordering::Acquire);
        if offset >= visible || buf.is_empty() {
            return Ok(0);
        }
        let start = offset as usize;
        let avail = (visible - offset) as usize;
        let to_copy = avail.min(buf.len());
        buf[..to_copy].copy_from_slice(&self.data[start..start + to_copy]);
        Ok(to_copy)
    }

    fn byte_len(&self) -> io::Result<u64> {
        Ok(self.visible_len.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_reader_reads_and_detects_truncation() {
        let reader = MemoryReader::from_str("hello world 🦀");
        assert_eq!(reader.byte_len().unwrap(), 16);

        let mut buf = [0u8; 5];
        reader.read_exact_at(6, &mut buf).unwrap();
        assert_eq!(&buf, b"world");

        // Simula truncamento externo.
        reader.truncate(8);
        assert_eq!(reader.byte_len().unwrap(), 8);

        let err = reader.read_exact_at(6, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn os_file_reader_reads_positionally_across_offsets() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "koda_os_reader_test_{}.txt",
            std::process::id()
        ));
        let content = "linha 1\r\nlinha 2 🦀\nlinha 3 final";
        std::fs::write(&path, content).unwrap();

        let reader = OsFileReader::open(&path).unwrap();
        assert_eq!(reader.byte_len().unwrap(), content.len() as u64);

        let mut buf = [0u8; 7];
        reader.read_exact_at(9, &mut buf).unwrap();
        assert_eq!(&buf, b"linha 2");

        // Leitura fora do fim deve retornar UnexpectedEof sem panic.
        let err = reader.read_exact_at(content.len() as u64, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        drop(reader);
        let _ = std::fs::remove_file(&path);
    }
}
