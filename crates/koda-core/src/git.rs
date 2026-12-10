//! Estado e estruturas headless de integração Git no `koda-core`.
//!
//! Mantém `koda-core` 100% livre de `koda-git`, `imara-diff`, subprocessos e I/O
//! (`#![forbid(unsafe_code)]`), armazenando [`GitHunkIndex`] diretamente no
//! [`crate::Document`] (estritamente fora da `MarkTree`, preservando as 8 camadas
//! do núcleo e as 24 camadas dinâmicas de plugins).

use core::ops::Range;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use compact_str::CompactString;
use koda_text::{ByteOffset, ChangeSet, EditError, Point, TextBuffer, TextEditEvent};

use crate::document::LineEnding;

/// Bitmask de status Git para arquivo/diretório modificado (`M`).
pub const GIT_STATUS_MODIFIED: u8 = 1 << 0;
/// Bitmask de status Git para arquivo/diretório adicionado/staged (`A`).
pub const GIT_STATUS_ADDED: u8 = 1 << 1;
/// Bitmask de status Git para arquivo/diretório removido (`D`).
pub const GIT_STATUS_DELETED: u8 = 1 << 2;
/// Bitmask de status Git para arquivo/diretório não rastreado (`U`).
pub const GIT_STATUS_UNTRACKED: u8 = 1 << 3;
/// Bitmask de status Git para conflito de merge (`!`).
pub const GIT_STATUS_CONFLICT: u8 = 1 << 4;
/// Bitmask de status Git para arquivo renomeado/copiado (`R`).
pub const GIT_STATUS_RENAMED: u8 = 1 << 5;

/// Índice compacto de status Git do workspace alimentado por `git status --porcelain=v2 -z`.
///
/// Mantém mapas separados de arquivos e diretórios ancestrais (`OR` agregado) para
/// projeção imediata dos badges (`M`, `A`, `D`, `U`, `!`) no [`crate::FileTreeState`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GitStatusIndex {
    file_masks: HashMap<PathBuf, u8>,
    dir_masks: HashMap<PathBuf, u8>,
}

impl GitStatusIndex {
    /// Cria um [`GitStatusIndex`] vazio.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Substitui atomicamente os mapas de status após nova consulta do worker `koda-git`.
    pub fn update(&mut self, file_masks: HashMap<PathBuf, u8>, dir_masks: HashMap<PathBuf, u8>) {
        self.file_masks = file_masks;
        self.dir_masks = dir_masks;
    }

    /// Limpa todo o índice (ex.: ao revogar *Workspace Trust* ou sair de repositório Git).
    pub fn clear(&mut self) {
        self.file_masks.clear();
        self.dir_masks.clear();
    }

    /// Mapa somente-leitura de máscaras por caminho relativo de arquivo.
    #[inline]
    #[must_use]
    pub fn file_masks(&self) -> &HashMap<PathBuf, u8> {
        &self.file_masks
    }

    /// Mapa somente-leitura de máscaras agregadas (`OR`) por diretório relativo ancestral.
    #[inline]
    #[must_use]
    pub fn dir_masks(&self) -> &HashMap<PathBuf, u8> {
        &self.dir_masks
    }

    /// Consulta a bitmask `GIT_STATUS_*` para um arquivo relativo à raiz do workspace.
    #[inline]
    #[must_use]
    pub fn mask_for_file(&self, rel_path: &Path) -> u8 {
        self.file_masks.get(rel_path).copied().unwrap_or(0)
    }

    /// Consulta a bitmask agregada `GIT_STATUS_*` para um diretório relativo à raiz do workspace.
    #[inline]
    #[must_use]
    pub fn mask_for_dir(&self, rel_path: &Path) -> u8 {
        self.dir_masks.get(rel_path).copied().unwrap_or(0)
    }

    /// Resolve o caractere prioritário de badge (`!`, `M`, `A`, `D`, `U`) para uma bitmask.
    #[inline]
    #[must_use]
    pub const fn badge_char(mask: u8) -> Option<char> {
        if mask & GIT_STATUS_CONFLICT != 0 {
            Some('!')
        } else if mask & GIT_STATUS_MODIFIED != 0 || mask & GIT_STATUS_RENAMED != 0 {
            Some('M')
        } else if mask & GIT_STATUS_ADDED != 0 {
            Some('A')
        } else if mask & GIT_STATUS_DELETED != 0 {
            Some('D')
        } else if mask & GIT_STATUS_UNTRACKED != 0 {
            Some('U')
        } else {
            None
        }
    }
}

/// Atraso padrão de *debounce* (ms) para recálculo de gutter diffs no worker `koda-git`.
pub const GIT_DIFF_DEBOUNCE_MS: u32 = 200;

/// Limite padrão de bytes do documento para habilitar diff/blame Git (`4 MiB`).
pub const DEFAULT_MAX_GIT_DIFF_BYTES: usize = 4 * 1024 * 1024;

/// Limite padrão da maior linha lógica para habilitar diff/blame Git (`32 KiB`).
pub const DEFAULT_MAX_GIT_DIFF_LINE_BYTES: usize = 32 * 1024;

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
/// Layout idêntico a `koda_git::GitHunk` (trava obrigatória em tempo de compilação).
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

const _: () = assert!(core::mem::size_of::<GitHunk>() == 16);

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
    line_starts: Arc<[u32]>,
}

impl BaseBlob {
    /// Constrói um [`BaseBlob`] a partir de `String`, `&str` ou `Arc<str>`,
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

    /// Constrói um [`BaseBlob`] em `O(1)` compartilhando `Arc<str>` e tabela de linhas
    /// já computada (ex.: diretamente de `koda_git::BaseBlob`, zero cópia).
    #[inline]
    #[must_use]
    pub fn from_shared_parts(text: Arc<str>, line_starts: Arc<[u32]>) -> Self {
        Self { text, line_starts }
    }

    /// Referência compartilhada (`Arc<str>`) ao conteúdo UTF-8 integral do blob base.
    #[inline]
    #[must_use]
    pub fn text_arc(&self) -> Arc<str> {
        Arc::clone(&self.text)
    }

    /// Conteúdo UTF-8 integral do blob base.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Quantidade de linhas físicas no blob base.
    #[inline]
    #[must_use]
    pub fn line_count(&self) -> u32 {
        self.line_starts.len().saturating_sub(1) as u32
    }

    /// Trecho exato das linhas `start_line..(start_line + count)` em `O(1)`.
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
}

/// Índice ordenado e disjunto de [`GitHunk`]s armazenado no [`crate::Document`]
/// (fora da `MarkTree`), com deslocamento otimista linear durante digitação e
/// síntese de `ChangeSet` atômico para reversão de hunks (`RevertHunk`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHunkIndex {
    hunks: Vec<GitHunk>,
    base_blob: Arc<BaseBlob>,
}

impl GitHunkIndex {
    /// Cria um [`GitHunkIndex`] com hunks ordenados/disjuntos e blob base.
    #[must_use]
    pub fn new(hunks: Vec<GitHunk>, base_blob: Arc<BaseBlob>) -> Self {
        Self { hunks, base_blob }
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

    /// Indica se não existem hunks ativos.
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

    /// Deslocamento otimista linear de hunks via [`TextEditEvent`] durante digitação
    /// (elimina saltos visuais no gutter enquanto o worker aguarda o debounce de 200 ms).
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
                        // Estritamente acima da edição.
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

    /// Constrói um único [`ChangeSet`] atômico que reverte `hunk` sobre `buffer`
    /// preservando a convenção de fim de linha (`line_ending`) e reversível em 1 passo por `Ctrl+Z`.
    pub fn build_revert_changeset(
        &self,
        buffer: &TextBuffer,
        hunk: GitHunk,
        line_ending: LineEnding,
    ) -> Result<Option<ChangeSet>, EditError> {
        let range = compute_buffer_line_byte_range(buffer, hunk.new_start, hunk.new_count)?;
        let old_raw = self
            .base_blob
            .lines_range_text(hunk.old_start, hunk.old_count);
        let replacement = normalize_line_endings(old_raw, line_ending);

        if range.start == range.end && replacement.is_empty() {
            return Ok(None);
        }

        let cs = ChangeSet::from_edits(buffer.len(), [(range, replacement.as_str())])?;
        if cs.is_identity() {
            Ok(None)
        } else {
            Ok(Some(cs))
        }
    }
}

/// Estado do `HEAD` exibido na barra de status (mesmo em `TrustState::Restricted`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GitHeadInfo {
    /// Branch simbólica ativa (ex.: `"main"`).
    Branch(CompactString),
    /// *Detached HEAD* abreviado (7 chars hex).
    Detached(CompactString),
}

impl GitHeadInfo {
    /// Rótulo compacto para a barra de status (ex.: `"git:main"` ou `"git:detached@a1b2c3d"`).
    #[must_use]
    pub fn status_label(&self) -> CompactString {
        match self {
            Self::Branch(b) => compact_str::format_compact!("git:{b}"),
            Self::Detached(sha) => compact_str::format_compact!("git:detached@{sha}"),
        }
    }
}

/// Anotação compacta de `git blame` para exibição inline esmaecida na linha do cursor.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GitBlameInfo {
    /// Hash abreviado do commit (7 chars).
    pub short_oid: CompactString,
    /// Nome do autor do commit.
    pub author: CompactString,
    /// Timestamp UNIX (segundos) do autor.
    pub author_time: i64,
    /// Assunto do commit.
    pub summary: CompactString,
    /// Indica alteração local ainda não comitada.
    pub is_uncommitted: bool,
}

impl GitBlameInfo {
    /// Formata a anotação esmaecida exibida ao final da linha ativa.
    #[must_use]
    pub fn format_inline(&self) -> CompactString {
        if self.is_uncommitted {
            return CompactString::const_new("You • Not Committed Yet");
        }
        let max_summary = 60usize;
        let summary_trimmed = if self.summary.chars().count() > max_summary {
            let mut s: String = self.summary.chars().take(max_summary - 1).collect();
            s.push('…');
            s
        } else {
            self.summary.to_string()
        };
        if summary_trimmed.is_empty() {
            CompactString::new(format!("{} ({})", self.author, self.short_oid))
        } else {
            CompactString::new(format!(
                "{} ({}) • {}",
                self.author, self.short_oid, summary_trimmed
            ))
        }
    }
}

#[inline]
fn shift_u32(val: u32, delta: i64) -> u32 {
    (i64::from(val) + delta).clamp(0, i64::from(u32::MAX)) as u32
}

fn line_start_byte(buffer: &TextBuffer, row: u32) -> Result<ByteOffset, EditError> {
    if row == 0 || buffer.is_empty() {
        return Ok(ByteOffset::ZERO);
    }
    let total_newlines = buffer.summary().lines;
    if row <= total_newlines {
        buffer
            .try_point_to_byte(Point::new(row, 0))
            .map_err(|_| EditError::OutOfBounds {
                offset: ByteOffset(buffer.len()),
                len: buffer.len(),
            })
    } else {
        Ok(ByteOffset(buffer.len()))
    }
}

fn compute_buffer_line_byte_range(
    buffer: &TextBuffer,
    start_row: u32,
    line_count: u32,
) -> Result<Range<ByteOffset>, EditError> {
    let start = line_start_byte(buffer, start_row)?;
    let end = if line_count == 0 {
        start
    } else {
        line_start_byte(buffer, start_row.saturating_add(line_count))?
    };
    Ok(start..end)
}

fn normalize_line_endings(raw: &str, target: LineEnding) -> String {
    if raw.is_empty() {
        return String::new();
    }
    match target {
        LineEnding::Lf => {
            if !raw.contains("\r\n") {
                return raw.to_owned();
            }
            raw.replace("\r\n", "\n")
        }
        LineEnding::CrLf => {
            let mut out = String::with_capacity(raw.len() + raw.len() / 20);
            let mut prev_cr = false;
            for ch in raw.chars() {
                if ch == '\n' && !prev_cr {
                    out.push('\r');
                }
                out.push(ch);
                prev_cr = ch == '\r';
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, EditorCore, InputEvent, TrustState};
    use koda_text::{MonospaceMeasurer, PointUtf16, TextEditEvent};

    #[test]
    fn optimistic_shift_tracks_inserted_and_deleted_lines() {
        let base = Arc::new(BaseBlob::new("a\nb\nc\nd\ne\n".to_owned()));
        let mut idx = GitHunkIndex::new(
            vec![
                GitHunk::new(1, 1, 1, 1), // modified line 1
                GitHunk::new(4, 1, 4, 1), // modified line 4
            ],
            base,
        );

        // Insere 2 linhas no topo (linha 0): ambos os hunks deslocam +2.
        idx.apply_edits_optimistic(&[TextEditEvent {
            start_byte: ByteOffset(0),
            old_end_byte: ByteOffset(0),
            new_end_byte: ByteOffset(4),
            start_point: Point::new(0, 0),
            old_end_point: Point::new(0, 0),
            new_end_point: Point::new(2, 0),
            start_utf16: PointUtf16::ZERO,
            old_end_utf16: PointUtf16::ZERO,
            inserted_text: CompactString::const_new("x\ny\n"),
        }]);
        assert_eq!(idx.hunks()[0].new_start, 3);
        assert_eq!(idx.hunks()[1].new_start, 6);

        // Remove 1 linha entre os dois hunks (linha 4): primeiro permanece, segundo recua -1.
        idx.apply_edits_optimistic(&[TextEditEvent {
            start_byte: ByteOffset(10),
            old_end_byte: ByteOffset(12),
            new_end_byte: ByteOffset(10),
            start_point: Point::new(4, 0),
            old_end_point: Point::new(5, 0),
            new_end_point: Point::new(4, 0),
            start_utf16: PointUtf16::ZERO,
            old_end_utf16: PointUtf16::ZERO,
            inserted_text: CompactString::default(),
        }]);
        assert_eq!(idx.hunks()[0].new_start, 3);
        assert_eq!(idx.hunks()[1].new_start, 5);
    }

    #[test]
    fn revert_hunk_applies_single_atomic_changeset_reversible_by_undo() {
        let measurer = MonospaceMeasurer::default();
        let mut editor = EditorCore::new();
        editor.set_trust_state(TrustState::Trusted);

        let base_text = "line0\nline1\nline2\nline3\n";
        let edited_text = "line0\r\nMODIFIED_1\r\nline2\r\nADDED_3\r\nline3\r\n";

        editor.dispatch(
            InputEvent::FileLoaded {
                path: std::path::PathBuf::from("demo.rs"),
                buffer: TextBuffer::from_str(edited_text),
            },
            &measurer,
        );
        let doc_id = editor.workspace().active_document_id().expect("doc");
        let rev = editor.workspace().document(doc_id).expect("doc").revision();

        let base_blob = Arc::new(BaseBlob::new(base_text.to_owned()));
        let index = GitHunkIndex::new(
            vec![
                GitHunk::new(1, 1, 1, 1), // Modified line 1
                GitHunk::new(3, 0, 3, 1), // Added line 3
            ],
            base_blob,
        );
        editor.dispatch(
            InputEvent::GitHunksUpdated {
                doc_id,
                rev,
                index: Some(index),
            },
            &measurer,
        );

        // Navega para o primeiro hunk (linha 1) com NextHunk.
        editor.dispatch(InputEvent::Action(Action::NextHunk), &measurer);
        let head = editor
            .workspace()
            .active_view_id()
            .and_then(|vid| editor.workspace().view(vid))
            .expect("view")
            .selections
            .primary()
            .head;
        let pt = editor
            .workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .try_byte_to_point(head)
            .expect("pt");
        assert_eq!(pt.row, 1);

        // Reverte o hunk da linha 1 (preservando CRLF do documento!).
        editor.dispatch(InputEvent::Action(Action::RevertHunk), &measurer);
        let after_revert = editor
            .workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string();
        assert_eq!(
            after_revert,
            "line0\r\nline1\r\nline2\r\nADDED_3\r\nline3\r\n"
        );

        // Ctrl+Z (Undo em 1 passo) deve restaurar integralmente o estado anterior!
        editor.dispatch(InputEvent::Action(Action::Undo), &measurer);
        let after_undo = editor
            .workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string();
        assert_eq!(after_undo, edited_text);
    }

    #[test]
    fn toggle_inline_blame_emits_request_and_projects_into_render_frame() {
        let measurer = MonospaceMeasurer::default();
        let mut editor = EditorCore::new();
        editor.set_trust_state(TrustState::Trusted);
        editor.dispatch(
            InputEvent::FileLoaded {
                path: std::path::PathBuf::from("demo.rs"),
                buffer: TextBuffer::from_str("fn main() {}\n"),
            },
            &measurer,
        );
        editor.dispatch(
            InputEvent::GitHeadUpdated {
                head: Some(GitHeadInfo::Branch(CompactString::const_new("main"))),
            },
            &measurer,
        );

        let effects = editor.dispatch(InputEvent::Action(Action::ToggleInlineBlame), &measurer);
        assert!(editor.inline_blame_enabled());
        assert!(effects.iter().any(|e| matches!(
            e,
            crate::CoreEffect::Runtime(crate::RuntimeEffect::GitRequestBlame {
                line_0based: 0,
                ..
            })
        )));

        let doc_id = editor.workspace().active_document_id().expect("doc");
        let rev = editor.workspace().document(doc_id).expect("doc").revision();
        editor.dispatch(
            InputEvent::GitBlameReady {
                doc_id,
                rev,
                line_0based: 0,
                blame: Some(GitBlameInfo {
                    short_oid: CompactString::const_new("363caa5"),
                    author: CompactString::const_new("Daniel"),
                    author_time: 1_700_000_000,
                    summary: CompactString::const_new("feat(koda-git): demo"),
                    is_uncommitted: false,
                }),
            },
            &measurer,
        );

        let frame = editor.build_render_frame((800.0, 600.0), &measurer);
        assert_eq!(
            frame
                .status_bar
                .as_ref()
                .and_then(|s| s.git_branch.as_deref()),
            Some("git:main")
        );
        let blame_vis = frame.panes[0]
            .inline_blame
            .as_ref()
            .expect("inline blame projected");
        assert!(blame_vis.text.contains("Daniel (363caa5)"));
    }
}
