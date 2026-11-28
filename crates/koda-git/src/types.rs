//! Tipos de dados centrais da crate `koda-git`.
//!
//! Define [`GitHunk`] com layout exato de **16 bytes** (validado em tempo de
//! compilação), [`BaseBlob`], [`GitHunkIndex`], [`GitTrust`] (*fail-closed*),
//! [`RepoLocation`], [`GitHeadInfo`], [`GitStatusResult`], [`GitBlameInfo`],
//! [`GitLimits`] e [`GitError`].

use core::fmt;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use koda_text::{TextEditEvent, TextSummary};

/// Limite padrão máximo de tamanho de documento/blob para diff e blame Git (`4 MiB`).
pub const DEFAULT_MAX_GIT_DIFF_BYTES: usize = 4 * 1024 * 1024;

/// Limite padrão máximo da maior linha lógica para diff e blame Git (`32 KiB`).
pub const DEFAULT_MAX_GIT_DIFF_LINE_BYTES: usize = 32 * 1024;

/// Tamanho da sonda binária (detecção de byte `0x00` antes de alocar o blob inteiro).
pub const BINARY_PROBE_BYTES: usize = 8 * 1024;

/// Bitmask de status Git para arquivo/diretório modificado.
pub const GIT_STATUS_MODIFIED: u8 = 1 << 0;
/// Bitmask de status Git para arquivo/diretório adicionado (staged).
pub const GIT_STATUS_ADDED: u8 = 1 << 1;
/// Bitmask de status Git para arquivo/diretório removido.
pub const GIT_STATUS_DELETED: u8 = 1 << 2;
/// Bitmask de status Git para arquivo/diretório não rastreado (`?`).
pub const GIT_STATUS_UNTRACKED: u8 = 1 << 3;
/// Bitmask de status Git para conflito de merge (`u`).
pub const GIT_STATUS_CONFLICT: u8 = 1 << 4;
/// Bitmask de status Git para arquivo renomeado/copiado (`2`).
pub const GIT_STATUS_RENAMED: u8 = 1 << 5;

/// Política de confiança recebida pelo subsistema Git (mapeada a partir do
/// `TrustState` do `koda-core` sem acoplamento entre crates).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitTrust {
    /// Modo restrito (*fail-closed*): proibido invocar `git` ou ler `.git/config`.
    /// Permite exclusivamente descoberta passiva e leitura de `.git/HEAD` em Rust puro.
    #[default]
    Restricted,
    /// Workspace explicitamente aprovado pelo usuário: habilita execução endurecida
    /// de subprocessos `git`.
    Trusted,
}

impl GitTrust {
    /// Retorna `true` apenas quando o workspace está explicitamente confiável.
    #[inline]
    #[must_use]
    pub const fn is_trusted(self) -> bool {
        matches!(self, Self::Trusted)
    }
}

/// Limites de segurança avaliados em `O(1)` via [`TextSummary`] para contornar
/// arquivos Tier 2 e linhas minificadas (Invariante 2 da Fase 6A).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GitLimits {
    /// Tamanho máximo em bytes do documento e do blob base (padrão `4 MiB`).
    pub max_diff_bytes: usize,
    /// Comprimento máximo em bytes da maior linha lógica (padrão `32 KiB`).
    pub max_diff_line_bytes: usize,
}

impl Default for GitLimits {
    #[inline]
    fn default() -> Self {
        Self {
            max_diff_bytes: DEFAULT_MAX_GIT_DIFF_BYTES,
            max_diff_line_bytes: DEFAULT_MAX_GIT_DIFF_LINE_BYTES,
        }
    }
}

impl GitLimits {
    /// Portão `O(1)` via [`TextSummary`]: retorna `true` se o documento é elegível
    /// para cálculo de diff de gutter e blame Git.
    #[inline]
    #[must_use]
    pub const fn admits_summary(self, summary: TextSummary) -> bool {
        summary.bytes <= self.max_diff_bytes
            && (summary.longest_row_bytes as usize) <= self.max_diff_line_bytes
    }
}

/// Classificação visual/semântica de um [`GitHunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitHunkKind {
    /// Linhas adicionadas (`old_count == 0 && new_count > 0`).
    Added,
    /// Linhas modificadas (`old_count > 0 && new_count > 0`).
    Modified,
    /// Linhas removidas (`old_count > 0 && new_count == 0`).
    Deleted,
}

/// Intervalo de diff compacto de **16 bytes** em coordenadas de linhas lógicas 0-based.
///
/// Mantido estritamente fora da `MarkTree` dentro de [`GitHunkIndex`].
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GitHunk {
    /// Linha inicial 0-based no blob base (`:0:<path>` / `HEAD`).
    pub old_start: u32,
    /// Quantidade de linhas no blob base (`0` para adição pura).
    pub old_count: u32,
    /// Linha inicial 0-based no documento atual.
    pub new_start: u32,
    /// Quantidade de linhas no documento atual (`0` para deleção pura).
    pub new_count: u32,
}

const _: () = assert!(std::mem::size_of::<GitHunk>() == 16);

impl GitHunk {
    /// Constrói um novo [`GitHunk`].
    #[inline]
    #[must_use]
    pub const fn new(old_start: u32, old_count: u32, new_start: u32, new_count: u32) -> Self {
        Self {
            old_start,
            old_count,
            new_start,
            new_count,
        }
    }

    /// Classificação semântica (`Added`, `Modified` ou `Deleted`).
    #[inline]
    #[must_use]
    pub const fn kind(self) -> GitHunkKind {
        if self.old_count == 0 {
            GitHunkKind::Added
        } else if self.new_count == 0 {
            GitHunkKind::Deleted
        } else {
            GitHunkKind::Modified
        }
    }

    /// Linha final exclusiva 0-based no blob base.
    #[inline]
    #[must_use]
    pub const fn old_end(self) -> u32 {
        self.old_start.saturating_add(self.old_count)
    }

    /// Linha final exclusiva 0-based no documento atual.
    #[inline]
    #[must_use]
    pub const fn new_end(self) -> u32 {
        self.new_start.saturating_add(self.new_count)
    }

    /// Linha lógica 0-based de ancoragem para navegação/exibição.
    #[inline]
    #[must_use]
    pub const fn anchor_line(self) -> u32 {
        if self.new_count == 0 && self.new_start > 0 {
            self.new_start - 1
        } else {
            self.new_start
        }
    }

    /// Indica se `row` (0-based) pertence ou ancora este hunk.
    #[inline]
    #[must_use]
    pub const fn matches_line(self, row: u32) -> bool {
        if self.new_count == 0 {
            row == self.new_start || (self.new_start > 0 && row == self.new_start - 1)
        } else {
            row >= self.new_start && row < self.new_end()
        }
    }
}

/// Blob base imutável (`:0:<path>` / `HEAD`) com índice `O(1)` de offsets de linha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseBlob {
    text: Arc<str>,
    /// Offset em bytes UTF-8 do início de cada linha 0-based, seguido pela sentinela `text.len()`.
    line_starts: Arc<[u32]>,
}

impl BaseBlob {
    /// Constrói um [`BaseBlob`] a partir de um texto UTF-8 (`String`, `&str` ou `Arc<str>`),
    /// indexando inícios de linha em `O(N)`.
    #[must_use]
    pub fn new(text: impl Into<Arc<str>>) -> Self {
        let text: Arc<str> = text.into();
        let mut line_starts = Vec::with_capacity((text.len() / 40).saturating_add(2));
        if !text.is_empty() {
            line_starts.push(0);
            for (idx, b) in text.bytes().enumerate() {
                if b == b'\n' && idx + 1 < text.len() {
                    line_starts.push((idx + 1) as u32);
                }
            }
        }
        line_starts.push(text.len() as u32);
        Self {
            text,
            line_starts: Arc::from(line_starts),
        }
    }

    /// Referência compartilhada (`Arc<str>`) ao conteúdo UTF-8 integral do blob base.
    #[inline]
    #[must_use]
    pub fn text_arc(&self) -> Arc<str> {
        Arc::clone(&self.text)
    }

    /// Tabela compartilhada (`Arc<[u32]>`) dos offsets de início de linha.
    #[inline]
    #[must_use]
    pub fn line_starts_arc(&self) -> Arc<[u32]> {
        Arc::clone(&self.line_starts)
    }

    /// Conteúdo UTF-8 integral do blob base.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Comprimento em bytes do blob base.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.text.len()
    }

    /// Indica se o blob base está vazio.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Quantidade de linhas físicas no blob base (alinhada à tokenização do `imara-diff`).
    #[inline]
    #[must_use]
    pub fn line_count(&self) -> u32 {
        self.line_starts.len().saturating_sub(1) as u32
    }

    /// Retorna o trecho exato das linhas `start_line..(start_line + count)` em `O(1)`.
    #[must_use]
    pub fn lines_range_text(&self, start_line: u32, count: u32) -> &str {
        if count == 0 || self.text.is_empty() {
            return "";
        }
        let max_lines = self.line_count();
        let s_idx = start_line.min(max_lines) as usize;
        let e_idx = start_line.saturating_add(count).min(max_lines) as usize;
        let start_byte = self.line_starts[s_idx] as usize;
        let end_byte = self.line_starts[e_idx] as usize;
        &self.text[start_byte..end_byte]
    }

    /// Retorna o conteúdo exato da linha `row` (incluindo terminador `\n`/`\r\n` se houver).
    #[must_use]
    pub fn line_slice(&self, row: u32) -> Option<&str> {
        let idx = row as usize;
        if idx >= self.line_count() as usize {
            return None;
        }
        let start = self.line_starts[idx] as usize;
        let end = self.line_starts[idx + 1] as usize;
        Some(&self.text[start..end])
    }
}

/// Índice ordenado e disjunto de [`GitHunk`]s fora da `MarkTree`, acompanhado do
/// [`BaseBlob`] imutável necessário para reversão atômica de hunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHunkIndex {
    hunks: Vec<GitHunk>,
    base_blob: Arc<BaseBlob>,
}

impl GitHunkIndex {
    /// Cria um [`GitHunkIndex`] a partir de hunks já ordenados e disjuntos e do blob base.
    #[must_use]
    pub fn new(hunks: Vec<GitHunk>, base_blob: Arc<BaseBlob>) -> Self {
        Self { hunks, base_blob }
    }

    /// Cria um índice sem alterações (`hunks` vazio) para `base_blob`.
    #[must_use]
    pub fn clean(base_blob: Arc<BaseBlob>) -> Self {
        Self {
            hunks: Vec::new(),
            base_blob,
        }
    }

    /// Fatia ordenada e disjunta de [`GitHunk`]s.
    #[inline]
    #[must_use]
    pub fn hunks(&self) -> &[GitHunk] {
        &self.hunks
    }

    /// Blob base imutável (`Arc<BaseBlob>`).
    #[inline]
    #[must_use]
    pub fn base_blob(&self) -> &Arc<BaseBlob> {
        &self.base_blob
    }

    /// Indica se não existem diferenças em relação ao blob base.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty()
    }

    /// Consulta em `O(log H + V)` todos os hunks que intersectam `[start_row, end_row)`.
    #[must_use]
    pub fn hunks_in_line_range(&self, start_row: u32, end_row: u32) -> &[GitHunk] {
        if self.hunks.is_empty() || start_row >= end_row {
            return &[];
        }
        let first = self.hunks.partition_point(|h| {
            if h.new_count == 0 {
                h.new_start < start_row
            } else {
                h.new_end() <= start_row
            }
        });
        let rest = &self.hunks[first..];
        let count = rest.partition_point(|h| h.new_start <= end_row);
        &rest[..count]
    }

    /// Localiza o primeiro hunk que cobre ou ancora `row` (0-based).
    #[must_use]
    pub fn hunk_at_line(&self, row: u32) -> Option<GitHunk> {
        let idx = self.hunks.partition_point(|h| {
            if h.new_count == 0 {
                h.new_start < row
            } else {
                h.new_end() <= row
            }
        });
        for h in self.hunks.get(idx..)?.iter().take(2) {
            if h.matches_line(row) {
                return Some(*h);
            }
        }
        None
    }

    /// Próximo hunk estritamente abaixo de `current_row` (com *wrap-around*).
    #[must_use]
    pub fn next_hunk_after(&self, current_row: u32) -> Option<GitHunk> {
        if self.hunks.is_empty() {
            return None;
        }
        let pos = self
            .hunks
            .partition_point(|h| h.anchor_line() <= current_row);
        if pos < self.hunks.len() {
            Some(self.hunks[pos])
        } else {
            self.hunks.first().copied()
        }
    }

    /// Hunk anterior estritamente acima de `current_row` (com *wrap-around*).
    #[must_use]
    pub fn prev_hunk_before(&self, current_row: u32) -> Option<GitHunk> {
        if self.hunks.is_empty() {
            return None;
        }
        let pos = self
            .hunks
            .partition_point(|h| h.anchor_line() < current_row);
        if pos > 0 {
            Some(self.hunks[pos - 1])
        } else {
            self.hunks.last().copied()
        }
    }

    /// Deslocamento otimista linear de coordenadas de linha durante digitação
    /// (enquanto o worker `koda-git` aguarda o debounce de ~200 ms).
    pub fn apply_edits_optimistic(&mut self, edits: &[TextEditEvent]) {
        if self.hunks.is_empty() || edits.is_empty() {
            return;
        }
        for ev in edits {
            let start_row = ev.start_point.row;
            let old_end_row = ev.old_end_point.row;
            let new_end_row = ev.new_end_point.row;
            let line_delta = i64::from(new_end_row) - i64::from(old_end_row);
            if line_delta == 0 {
                continue;
            }
            for hunk in &mut self.hunks {
                if hunk.new_count == 0 {
                    if hunk.new_start > old_end_row {
                        hunk.new_start = shift_u32(hunk.new_start, line_delta);
                    } else if hunk.new_start >= start_row {
                        hunk.new_start = shift_u32(hunk.new_start, line_delta).max(start_row);
                    }
                } else {
                    let h_start = hunk.new_start;
                    let h_end = hunk.new_end();
                    if h_start > old_end_row {
                        hunk.new_start = shift_u32(h_start, line_delta);
                    } else if h_end <= start_row {
                        // Estritamente acima da edição: inalterado.
                    } else if start_row <= h_start && old_end_row >= h_end {
                        hunk.new_start = start_row;
                        hunk.new_count = shift_u32(hunk.new_count, line_delta);
                    } else if start_row >= h_start && old_end_row < h_end {
                        hunk.new_count = shift_u32(hunk.new_count, line_delta);
                    } else if start_row < h_start {
                        let overlap = old_end_row.saturating_sub(h_start).saturating_add(1);
                        hunk.new_start = new_end_row.saturating_add(1);
                        hunk.new_count = hunk.new_count.saturating_sub(overlap);
                    } else {
                        hunk.new_count = shift_u32(hunk.new_count, line_delta);
                    }
                }
            }
            self.hunks
                .retain(|h| !(h.old_count == 0 && h.new_count == 0));
        }
    }
}

#[inline]
fn shift_u32(val: u32, delta: i64) -> u32 {
    (i64::from(val) + delta).clamp(0, i64::from(u32::MAX)) as u32
}

/// Localização resolvida de um repositório Git (incluindo *linked worktrees* e submódulos).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepoLocation {
    /// Diretório raiz da árvore de trabalho (*worktree*).
    pub worktree_root: PathBuf,
    /// Diretório `.git` efetivo desta worktree (ex.: `.git` ou `<main>/.git/worktrees/<name>`).
    pub git_dir: PathBuf,
    /// Diretório comum do repositório (`commondir` em worktrees, ou igual a `git_dir`).
    pub common_dir: PathBuf,
}

/// Estado do `HEAD` lido passivamente de `.git/HEAD` em Rust puro.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GitHeadInfo {
    /// Branch simbólica ativa (ex.: `"main"`).
    Branch(String),
    /// *Detached HEAD* apontando diretamente para um OID hexadecimal (SHA-1 ou SHA-256).
    Detached {
        /// Hash hexadecimal completo (40 ou 64 caracteres).
        full_oid: String,
        /// Prefixo abreviado de 7 caracteres para barra de status.
        short_oid: String,
    },
}

impl GitHeadInfo {
    /// Rótulo curto para exibição na barra de status (`"main"` ou `"a1b2c3d"`).
    #[inline]
    #[must_use]
    pub fn display_label(&self) -> &str {
        match self {
            Self::Branch(name) => name.as_str(),
            Self::Detached { short_oid, .. } => short_oid.as_str(),
        }
    }
}

/// Resultado de `git status --porcelain=v2 -z --branch -unormal` com propagação
/// de `git_mask` para diretórios ancestrais.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GitStatusResult {
    /// Estado de `HEAD` reportado nos cabeçalhos `# branch.*`.
    pub head: Option<GitHeadInfo>,
    /// OID completo do commit `HEAD`, se disponível.
    pub head_oid: Option<String>,
    /// Máscara de status (`GIT_STATUS_*`) por caminho relativo de arquivo.
    pub file_masks: HashMap<PathBuf, u8>,
    /// Máscara agregada (`OR`) propagada para cada diretório relativo ancestral (`RelDir`).
    pub dir_masks: HashMap<PathBuf, u8>,
}

/// Informação de *blame* para uma linha retornada por `git blame --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GitBlameInfo {
    /// Hash hexadecimal completo do commit (40 ou 64 chars).
    pub commit_oid: String,
    /// Hash abreviado de 7 caracteres.
    pub short_oid: String,
    /// Nome do autor do commit.
    pub author: String,
    /// Timestamp UNIX (segundos) do autor.
    pub author_time: i64,
    /// Fuso horário do autor (ex.: `"-0300"`).
    pub author_tz: String,
    /// Linha de assunto (*summary*) do commit.
    pub summary: String,
    /// Número 1-based da linha no buffer consultado.
    pub line_1based: u32,
    /// Indica alterações ainda não comitadas (`0000...`).
    pub is_uncommitted: bool,
}

/// Erros estruturados do subsistema `koda-git`.
#[derive(Debug)]
pub enum GitError {
    /// Operação bloqueada pelo modo *fail-closed* (`GitTrust::Restricted`).
    WorkspaceUntrusted,
    /// Arquivo `.git` / `gitdir:` malformado, symlink inválido ou travessia maliciosa.
    InvalidGitDir(String),
    /// Conteúdo inválido ou inesperado em `.git/HEAD`.
    InvalidHead(String),
    /// Blob base ou documento excede o teto `max_diff_bytes` / `max_diff_line_bytes`.
    BlobTooLarge {
        /// Tamanho observado em bytes.
        size: usize,
        /// Limite máximo permitido em bytes.
        max_bytes: usize,
    },
    /// Blob base contém byte NUL (`0x00`) nos primeiros `8 KiB` (arquivo binário).
    BinaryBlob,
    /// Blob base não é UTF-8 válido.
    InvalidUtf8,
    /// Falha ao iniciar subprocesso `git` (ex.: binário ausente no `PATH`).
    ProcessSpawn(io::Error),
    /// Subprocesso `git` excedeu o timeout configurado e foi encerrado e coletado.
    ProcessTimeout,
    /// Subprocesso `git` encerrou com código de saída não zero.
    ProcessFailed {
        /// Código de saída, se disponível.
        code: Option<i32>,
        /// Trecho limitado do `stderr` para diagnóstico.
        stderr: String,
    },
    /// Erro genérico de I/O.
    Io(io::Error),
}

impl From<io::Error> for GitError {
    #[inline]
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WorkspaceUntrusted => {
                f.write_str("Git operation blocked in restricted workspace")
            }
            Self::InvalidGitDir(msg) => write!(f, "Invalid .git directory/pointer: {msg}"),
            Self::InvalidHead(msg) => write!(f, "Invalid .git/HEAD: {msg}"),
            Self::BlobTooLarge { size, max_bytes } => {
                write!(f, "Git blob size ({size} B) exceeds limit ({max_bytes} B)")
            }
            Self::BinaryBlob => f.write_str("Git blob detected as binary"),
            Self::InvalidUtf8 => f.write_str("Git blob is not valid UTF-8"),
            Self::ProcessSpawn(err) => write!(f, "Failed to spawn git process: {err}"),
            Self::ProcessTimeout => f.write_str("Git subprocess timed out"),
            Self::ProcessFailed { code, stderr } => {
                write!(f, "Git subprocess failed (code={code:?}): {stderr}")
            }
            Self::Io(err) => write!(f, "Git I/O error: {err}"),
        }
    }
}

impl std::error::Error for GitError {}
