//! Contratos headless de terminal integrado no `koda-core`:
//! snapshots de células ([`TermViewportSnapshot`]), Copy Mode
//! ([`TerminalCopyState`]), seleção por mouse, detecção de links
//! `OSC 8` e `arquivo:linha[:coluna]` sob `Ctrl+Hover`, e codificação
//! de entrada PTY.

use std::path::{Path, PathBuf};

use compact_str::CompactString;

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::arena::TermId;
use crate::cell::{CellFlags, ScreenCell};

/// Tipo de marcador de shell integration (`OSC 133`) espelhado no núcleo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalPromptMarkKind {
    /// `OSC 133 ; A` — início do prompt.
    PromptStart,
    /// `OSC 133 ; B` — início da linha de comando digitada.
    InputStart,
    /// `OSC 133 ; C` — início da execução do comando.
    ExecutionStart,
    /// `OSC 133 ; D [; exit_code]` — término da execução do comando.
    CommandFinished {
        /// Código de saída retornado pelo comando, quando informado.
        exit_code: Option<i32>,
    },
}

/// Marcador de prompt/comando (`OSC 133`) armazenado no snapshot do terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalPromptMark {
    /// Linha absoluta na história do terminal.
    pub abs_line: u64,
    /// Coluna 0-based do marcador.
    pub col: u16,
    /// Tipo do evento `OSC 133`.
    pub kind: TerminalPromptMarkKind,
    /// `true` quando `k=s` (prompt secundário do Nushell).
    pub is_secondary: bool,
}

/// Formato visual do cursor do terminal integrado.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TerminalCursorShape {
    /// Bloco sólido.
    #[default]
    Block,
    /// Bloco piscante.
    BlinkingBlock,
    /// Sublinhado sólido.
    Underline,
    /// Sublinhado piscante.
    BlinkingUnderline,
    /// Barra vertical sólida.
    Bar,
    /// Barra vertical piscante.
    BlinkingBar,
}

/// Modo de rastreamento de mouse reportado pelo aplicativo rodando dentro do PTY.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMouseMode {
    /// Rastreamento desabilitado.
    #[default]
    None,
    /// `DECSET 1000`.
    Normal,
    /// `DECSET 1002`.
    ButtonMotion,
    /// `DECSET 1003`.
    AnyMotion,
}

/// Link `OSC 8` visível em uma faixa horizontal de uma linha do viewport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalVisibleLink {
    /// Linha 0-based no viewport atual.
    pub row: u16,
    /// Primeira coluna 0-based do link (inclusiva).
    pub start_col: u16,
    /// Última coluna 0-based do link (exclusiva).
    pub end_col_excl: u16,
    /// URI validada (`http`, `https` ou `mailto`).
    pub uri: String,
}

/// Snapshot imutável da janela visível de um terminal integrado produzido pelo `TermHub`.
#[derive(Debug, Clone, PartialEq)]
pub struct TermViewportSnapshot {
    /// Identificador do terminal dono deste snapshot.
    pub term_id: TermId,
    /// Largura do grid em colunas.
    pub cols: u16,
    /// Altura do grid em linhas.
    pub rows: u16,
    /// Quantidade de linhas no histórico de scrollback.
    pub scrollback_len: usize,
    /// Deslocamento atual em linhas acima do fundo (`0` = ao vivo).
    pub scrollback_offset: usize,
    /// Número de linha absoluta correspondente à linha `0` do viewport atual.
    pub top_abs_line: u64,
    /// Células contíguas `(cols × rows)` de 24 B `Copy`.
    pub cells: Vec<ScreenCell>,
    /// Arena UTF-8 de grafemas com mais de 8 bytes referenciados por `cells`.
    pub overflow_arena: Vec<u8>,
    /// Coluna 0-based do cursor do shell.
    pub cursor_col: u16,
    /// Linha 0-based do cursor do shell.
    pub cursor_row: u16,
    /// `true` quando o cursor do shell está visível e `scrollback_offset == 0`.
    pub cursor_visible: bool,
    /// Formato visual do cursor.
    pub cursor_shape: TerminalCursorShape,
    /// `true` quando na tela alternativa (`DECSET 1049`).
    pub alt_screen: bool,
    /// Modo de rastreamento de mouse do app interno.
    pub mouse_mode: TerminalMouseMode,
    /// `true` quando `DECSET 1006` (mouse SGR) está ativo.
    pub mouse_sgr: bool,
    /// `true` quando `DECSET 2004` (Bracketed Paste) está ativo.
    pub bracketed_paste: bool,
    /// `true` quando `DECCKM` (`DECSET 1`) está ativo.
    pub application_cursor: bool,
    /// Flags no topo da pilha Kitty Keyboard (`0` = legado).
    pub kitty_flags: u8,
    /// Diretório de trabalho atual validado (`OSC 7` / `OSC 9;9`).
    pub cwd: Option<String>,
    /// Título reportado pelo shell (`OSC 0` / `OSC 2`).
    pub title: String,
    /// Marcadores de shell integration (`OSC 133`) atualmente retidos.
    pub prompt_marks: Vec<TerminalPromptMark>,
    /// Links `OSC 8` visíveis no viewport atual (ordenados por `(row, start_col)`).
    pub visible_links: Vec<TerminalVisibleLink>,
    /// Código de saída caso o processo filho tenha encerrado.
    pub exited: Option<i32>,
}

impl TermViewportSnapshot {
    /// Cria um snapshot em branco de dimensões `(cols × rows)` antes do primeiro evento do PTY.
    #[must_use]
    pub fn empty(term_id: TermId, cols: u16, rows: u16) -> Self {
        let c = cols.max(1);
        let r = rows.max(1);
        Self {
            term_id,
            cols: c,
            rows: r,
            scrollback_len: 0,
            scrollback_offset: 0,
            top_abs_line: 0,
            cells: vec![ScreenCell::default(); usize::from(c) * usize::from(r)],
            overflow_arena: Vec::new(),
            cursor_col: 0,
            cursor_row: 0,
            cursor_visible: true,
            cursor_shape: TerminalCursorShape::Block,
            alt_screen: false,
            mouse_mode: TerminalMouseMode::None,
            mouse_sgr: false,
            bracketed_paste: false,
            application_cursor: false,
            kitty_flags: 0,
            cwd: None,
            title: String::from("terminal"),
            prompt_marks: Vec::new(),
            visible_links: Vec::new(),
            exited: None,
        }
    }

    /// Retorna o texto UTF-8 da célula `(col, row)`, ou `""` para células `CONTINUATION`.
    #[inline]
    #[must_use]
    pub fn cell_str(&self, col: u16, row: u16) -> &str {
        if col >= self.cols || row >= self.rows {
            return "";
        }
        let idx = usize::from(row) * usize::from(self.cols) + usize::from(col);
        let Some(cell) = self.cells.get(idx) else {
            return "";
        };
        if cell.flags.contains(CellFlags::CONTINUATION) {
            return "";
        }
        let bytes = if cell.is_overflow() {
            let (off, len) = cell.overflow_range();
            self.overflow_arena.get(off..off + len).unwrap_or(b" ")
        } else {
            let len = usize::from(cell.inline_len).min(8);
            &cell.inline_utf8[..len]
        };
        std::str::from_utf8(bytes).unwrap_or(" ")
    }

    /// Extrai o texto de uma única linha visível `row` para `out` (reutilizando o buffer).
    pub fn row_text_into(&self, row: u16, out: &mut String) {
        out.clear();
        if row >= self.rows {
            return;
        }
        for col in 0..self.cols {
            let s = self.cell_str(col, row);
            if !s.is_empty() {
                out.push_str(s);
            }
        }
        let trimmed_len = out.trim_end_matches(' ').len();
        out.truncate(trimmed_len);
    }

    /// Localiza um link `OSC 8` visível contendo a célula `(col, row)`.
    #[must_use]
    pub fn osc8_link_at(&self, col: u16, row: u16) -> Option<&TerminalVisibleLink> {
        self.visible_links
            .iter()
            .find(|l| l.row == row && col >= l.start_col && col < l.end_col_excl)
    }

    /// Converte linha relativa do viewport em linha absoluta (`abs_line`).
    #[inline]
    #[must_use]
    pub const fn abs_line_of_row(&self, row: u16) -> u64 {
        self.top_abs_line + (row as u64)
    }

    /// Converte `abs_line` para linha 0-based no viewport atual, se visível.
    #[inline]
    #[must_use]
    pub fn row_of_abs_line(&self, abs_line: u64) -> Option<u16> {
        let rel = abs_line.checked_sub(self.top_abs_line)?;
        u16::try_from(rel).ok().filter(|&r| r < self.rows)
    }
}

/// Seleção retangular/linear sobre células de um terminal integrado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSelection {
    /// Âncora `(abs_line, col)`.
    pub anchor: (u64, u16),
    /// Cabeça `(abs_line, col)` inclusiva/atual.
    pub head: (u64, u16),
}

impl TerminalSelection {
    /// Retorna `(start, end)` ordenados por `(abs_line, col)`.
    #[inline]
    #[must_use]
    pub fn ordered(self) -> ((u64, u16), (u64, u16)) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// Projeta as faixas visíveis `(row, start_col, end_col_excl)` dentro de `snap`.
    pub fn push_visible_ranges(&self, snap: &TermViewportSnapshot, out: &mut Vec<(u16, u16, u16)>) {
        let (start, end) = self.ordered();
        for row in 0..snap.rows {
            let abs = snap.abs_line_of_row(row);
            if abs < start.0 || abs > end.0 {
                continue;
            }
            let c0 = if abs == start.0 {
                start.1.min(snap.cols)
            } else {
                0
            };
            let c1 = if abs == end.0 {
                end.1.saturating_add(1).min(snap.cols)
            } else {
                snap.cols
            };
            if c0 < c1 {
                out.push((row, c0, c1));
            }
        }
    }

    /// Extrai o texto selecionado visível atualmente em `snap`.
    #[must_use]
    pub fn extract_visible_text(&self, snap: &TermViewportSnapshot) -> String {
        let (start, end) = self.ordered();
        let mut out = String::new();
        let mut first = true;
        for row in 0..snap.rows {
            let abs = snap.abs_line_of_row(row);
            if abs < start.0 || abs > end.0 {
                continue;
            }
            if !first {
                out.push('\n');
            }
            first = false;
            let c0 = if abs == start.0 {
                start.1.min(snap.cols)
            } else {
                0
            };
            let c1 = if abs == end.0 {
                end.1.saturating_add(1).min(snap.cols)
            } else {
                snap.cols
            };
            let mut line = String::new();
            for col in c0..c1 {
                line.push_str(snap.cell_str(col, row));
            }
            out.push_str(line.trim_end_matches(' '));
        }
        out
    }
}

/// Estado completo do `TerminalCopyMode` (viewport congelado no scrollback + navegação/busca/seleção).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalCopyState {
    /// Coluna 0-based do cursor em Copy Mode.
    pub cursor_col: u16,
    /// Linha 0-based no viewport congelado em Copy Mode.
    pub cursor_row: u16,
    /// Âncora da seleção visual (`v`), quando ativa.
    pub anchor: Option<(u64, u16)>,
    /// `true` quando a barra incremental de busca `/` está capturando texto.
    pub search_active: bool,
    /// Consulta atual de busca em Copy Mode.
    pub search_query: CompactString,
    /// Ocorrências visíveis casadas por `/` como `(abs_line, start_col, end_col_excl)`.
    pub search_matches: Vec<(u64, u16, u16)>,
    /// Índice da ocorrência atualmente selecionada.
    pub current_match: usize,
}

impl TerminalCopyState {
    /// Inicializa o Copy Mode posicionado no cursor atual do snapshot.
    #[must_use]
    pub fn from_snapshot(snap: &TermViewportSnapshot) -> Self {
        Self {
            cursor_col: snap.cursor_col.min(snap.cols.saturating_sub(1)),
            cursor_row: snap.cursor_row.min(snap.rows.saturating_sub(1)),
            anchor: None,
            search_active: false,
            search_query: CompactString::default(),
            search_matches: Vec::new(),
            current_match: 0,
        }
    }

    /// Seleção ativa derivada da âncora até a posição atual do cursor de Copy Mode.
    #[must_use]
    pub fn active_selection(&self, snap: &TermViewportSnapshot) -> Option<TerminalSelection> {
        let anchor = self.anchor?;
        let head = (snap.abs_line_of_row(self.cursor_row), self.cursor_col);
        Some(TerminalSelection { anchor, head })
    }

    /// Atualiza ocorrências casadas no viewport congelado para `self.search_query`.
    pub fn recompute_matches(&mut self, snap: &TermViewportSnapshot) {
        self.search_matches.clear();
        self.current_match = 0;
        let query = self.search_query.as_str();
        if query.is_empty() {
            return;
        }
        let q_lower = query.to_ascii_lowercase();
        let mut row_buf = String::new();
        for row in 0..snap.rows {
            snap.row_text_into(row, &mut row_buf);
            if row_buf.is_empty() {
                continue;
            }
            let r_lower = row_buf.to_ascii_lowercase();
            let mut byte_off = 0usize;
            while let Some(rel) = r_lower[byte_off..].find(&q_lower) {
                let start_byte = byte_off + rel;
                let end_byte = start_byte + q_lower.len();
                let start_col = byte_to_cell_col(snap, row, start_byte);
                let end_col = byte_to_cell_col(snap, row, end_byte).max(start_col + 1);
                self.search_matches
                    .push((snap.abs_line_of_row(row), start_col, end_col));
                byte_off = start_byte + q_lower.len().max(1);
            }
        }
    }
}

fn byte_to_cell_col(snap: &TermViewportSnapshot, row: u16, target_byte: usize) -> u16 {
    let mut acc = 0usize;
    for col in 0..snap.cols {
        if acc >= target_byte {
            return col;
        }
        let s = snap.cell_str(col, row);
        acc += s.len();
    }
    snap.cols
}

/// Alvo resolvido para padrões `arquivo:linha[:coluna]` sob `Ctrl+Hover` ou `Ctrl+Click`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalFileLinkTarget {
    /// Caminho resolvido contra o `cwd` do terminal (ou relativo se sem `cwd`).
    pub path: PathBuf,
    /// Número da linha 1-based.
    pub line: u32,
    /// Número opcional da coluna 1-based.
    pub col: Option<u32>,
    /// Intervalo horizontal `(start_col, end_col_excl)` em colunas do viewport.
    pub span_cols: (u16, u16),
    /// Rótulo compacto para exibição na barra de status.
    pub display: CompactString,
}

/// Link ativo sob `Ctrl+Hover` em um terminal integrado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalHoverLink {
    /// Link explícito `OSC 8` (`http`, `https`, `mailto`).
    Osc8 {
        /// Terminal de origem.
        term_id: TermId,
        /// Linha 0-based no viewport.
        row: u16,
        /// Intervalo horizontal `(start_col, end_col_excl)`.
        span_cols: (u16, u16),
        /// URI validada.
        uri: String,
    },
    /// Padrão textual `arquivo:linha[:coluna]` detectado exclusivamente na linha sob o ponteiro.
    FileLine {
        /// Terminal de origem.
        term_id: TermId,
        /// Linha 0-based no viewport.
        row: u16,
        /// Alvo resolvido.
        target: TerminalFileLinkTarget,
    },
}

/// Detecta um padrão `arquivo:linha[:coluna]` na coluna `hover_col` de uma única linha visível.
///
/// Nunca varre o histórico nem o viewport inteiro: inspeciona exclusivamente `row_text`.
#[must_use]
pub fn detect_file_line_at_col(
    snap: &TermViewportSnapshot,
    row: u16,
    hover_col: u16,
    cwd: Option<&str>,
    workspace_root: Option<&Path>,
) -> Option<TerminalFileLinkTarget> {
    if row >= snap.rows || hover_col >= snap.cols {
        return None;
    }
    let clicked = snap.cell_str(hover_col, row);
    if clicked.is_empty() || is_token_delimiter(clicked) {
        return None;
    }

    let mut start_col = hover_col;
    while start_col > 0 {
        let prev = snap.cell_str(start_col - 1, row);
        if !prev.is_empty() && is_token_delimiter(prev) {
            break;
        }
        start_col -= 1;
    }

    let mut end_col_excl = hover_col + 1;
    while end_col_excl < snap.cols {
        let next = snap.cell_str(end_col_excl, row);
        if !next.is_empty() && is_token_delimiter(next) {
            break;
        }
        end_col_excl += 1;
    }

    let mut token = String::new();
    for c in start_col..end_col_excl {
        token.push_str(snap.cell_str(c, row));
    }
    // Remove pontuação final comum (ex.: vírgula ou ponto ao fim de frase).
    let trimmed = token.trim_end_matches([',', '.', ';', ')', ']', '>']);
    let trimmed_cols = trimmed.chars().count() as u16;
    let final_end = (start_col + trimmed_cols).min(end_col_excl);

    let (raw_path, line, col) = parse_file_line_col_token(trimmed)?;
    let path_obj = Path::new(raw_path);
    let resolved = if path_obj.is_absolute() {
        path_obj.to_path_buf()
    } else if let Some(cwd_str) = cwd.filter(|s| !s.is_empty()) {
        Path::new(cwd_str).join(path_obj)
    } else if let Some(ws) = workspace_root {
        ws.join(path_obj)
    } else {
        path_obj.to_path_buf()
    };

    let display = match col {
        Some(c) => CompactString::new(format!("{raw_path}:{line}:{c}")),
        None => CompactString::new(format!("{raw_path}:{line}")),
    };

    Some(TerminalFileLinkTarget {
        path: resolved,
        line,
        col,
        span_cols: (start_col, final_end),
        display,
    })
}

fn is_token_delimiter(cell_s: &str) -> bool {
    matches!(
        cell_s,
        " " | "\t" | "\"" | "'" | "(" | "[" | "<" | "{" | "`" | "|"
    )
}

fn parse_file_line_col_token(token: &str) -> Option<(&str, u32, Option<u32>)> {
    let mut parts = token.rsplitn(3, ':');
    let last = parts.next()?;
    let mid = parts.next()?;
    let last_num = last.parse::<u32>().ok().filter(|&n| n > 0)?;

    if let Some(head) = parts.next() {
        // Caso `path:line:col` OU `C:\path:line` (Windows drive letter).
        if head.len() == 1
            && head.as_bytes()[0].is_ascii_alphabetic()
            && mid.starts_with(['\\', '/'])
        {
            // `C:\foo:42` -> rsplitn dividiu `42`, `\foo`, `C`.
            let prefix_len = head.len() + 1 + mid.len();
            let path = &token[..prefix_len];
            return validate_candidate_path(path).then_some((path, last_num, None));
        }
        if let Ok(line_num) = mid.parse::<u32>()
            && line_num > 0
            && validate_candidate_path(head)
        {
            return Some((head, line_num, Some(last_num)));
        }
        // Ex.: `C:\path\file.rs:42` quando tinha apenas `:line` -> head não existe se 1 `:`
        // mas se havia outro `:` no caminho, ainda exige `mid` numérico para `:line:col`.
    }

    // Caso `path:line`
    validate_candidate_path(mid).then_some((mid, last_num, None))
}

fn validate_candidate_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with("http://")
        && !path.starts_with("https://")
        && (path.contains('/') || path.contains('\\') || path.contains('.'))
}

/// Estado mantido pelo [`crate::EditorCore`] para cada terminal ativo (`TermId`).
#[derive(Debug, Clone)]
pub struct TerminalSessionState {
    /// Último snapshot recebido do `TermHub`.
    pub snapshot: TermViewportSnapshot,
    /// Últimas dimensões em células `(cols, rows)` enviadas via `CoreEffect::TermResize`.
    pub last_sent_size: (u16, u16),
    /// Último `cwd` já sincronizado com o explorador (`sync_explorer_cwd`).
    pub last_synced_cwd: Option<String>,
    /// Seleção por mouse ativa ou concluída no terminal.
    pub mouse_selection: Option<TerminalSelection>,
    /// Estado de `TerminalCopyMode` quando ativo para este terminal.
    pub copy_mode: Option<TerminalCopyState>,
    /// `true` quando o próximo scroll/entrada deve congelar em `scrollback_offset`.
    pub frozen_scrollback_offset: usize,
}

impl TerminalSessionState {
    /// Cria uma nova sessão de terminal com snapshot inicial vazio.
    #[must_use]
    pub fn new(term_id: TermId, cols: u16, rows: u16) -> Self {
        let c = cols.max(1);
        let r = rows.max(1);
        Self {
            snapshot: TermViewportSnapshot::empty(term_id, c, r),
            last_sent_size: (c, r),
            last_synced_cwd: None,
            mouse_selection: None,
            copy_mode: None,
            frozen_scrollback_offset: 0,
        }
    }
}

/// Codifica um evento de teclado do editor em bytes brutos para envio ao PTY via `CoreEffect::TermInput`.
pub fn encode_terminal_input_bytes(
    stroke: KeyStroke,
    text: Option<&str>,
    kitty_flags: u8,
    application_cursor: bool,
    out: &mut Vec<u8>,
) {
    let mods = stroke.mods;
    if kitty_flags != 0 {
        let mod_param = kitty_mod_param(mods);
        let has_non_shift = mods.intersects(Modifiers::CTRL | Modifiers::ALT | Modifiers::SUPER);
        let has_any = !mods.is_empty();
        match stroke.key {
            CoreKey::Character(ch) => {
                if !has_non_shift && ch != '\x1b' {
                    push_text_or_char(text, ch, out);
                    return;
                }
                push_csi_u(u32::from(ch.to_ascii_lowercase()), mod_param, out);
                return;
            }
            CoreKey::Named(NamedKey::Enter) => {
                if has_any {
                    push_csi_u(13, mod_param, out);
                } else {
                    out.push(b'\r');
                }
                return;
            }
            CoreKey::Named(NamedKey::Tab) => {
                if has_any {
                    push_csi_u(9, mod_param, out);
                } else {
                    out.push(b'\t');
                }
                return;
            }
            CoreKey::Named(NamedKey::Backspace) => {
                if has_any {
                    push_csi_u(127, mod_param, out);
                } else {
                    out.push(0x7F);
                }
                return;
            }
            CoreKey::Named(NamedKey::Escape) => {
                if has_any {
                    push_csi_u(27, mod_param, out);
                } else {
                    out.extend_from_slice(b"\x1b[27u");
                }
                return;
            }
            CoreKey::Named(NamedKey::Space) => {
                if has_non_shift {
                    push_csi_u(32, mod_param, out);
                } else {
                    out.push(b' ');
                }
                return;
            }
            CoreKey::Named(other) => {
                encode_named_csi(other, mods, application_cursor, out);
                return;
            }
        }
    }

    let alt = mods.contains(Modifiers::ALT);
    let ctrl = mods.contains(Modifiers::CTRL);
    let shift = mods.contains(Modifiers::SHIFT);

    match stroke.key {
        CoreKey::Character(ch) => {
            if ctrl && let Some(ctrl_b) = ctrl_char_byte(ch) {
                if alt {
                    out.push(0x1B);
                }
                out.push(ctrl_b);
                return;
            }
            if alt {
                out.push(0x1B);
            }
            push_text_or_char(text, ch, out);
        }
        CoreKey::Named(named) => match named {
            NamedKey::Enter => {
                if alt {
                    out.push(0x1B);
                }
                out.push(b'\r');
            }
            NamedKey::Tab => {
                if shift && !ctrl && !alt {
                    out.extend_from_slice(b"\x1b[Z");
                } else {
                    if alt {
                        out.push(0x1B);
                    }
                    out.push(b'\t');
                }
            }
            NamedKey::Backspace => {
                if alt {
                    out.push(0x1B);
                }
                out.push(if ctrl { 0x08 } else { 0x7F });
            }
            NamedKey::Escape => {
                if alt {
                    out.push(0x1B);
                }
                out.push(0x1B);
            }
            NamedKey::Space => {
                if alt {
                    out.push(0x1B);
                }
                out.push(if ctrl { 0x00 } else { b' ' });
            }
            other => encode_named_csi(other, mods, application_cursor, out),
        },
    }
}

fn push_text_or_char(text: Option<&str>, ch: char, out: &mut Vec<u8>) {
    if let Some(raw) = text
        && !raw.is_empty()
        && !raw.chars().all(char::is_control)
    {
        out.extend_from_slice(raw.as_bytes());
    } else {
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
}

#[inline]
fn kitty_mod_param(mods: Modifiers) -> u8 {
    let mut mask = 0u8;
    if mods.contains(Modifiers::SHIFT) {
        mask |= 1;
    }
    if mods.contains(Modifiers::ALT) {
        mask |= 2;
    }
    if mods.contains(Modifiers::CTRL) {
        mask |= 4;
    }
    if mods.contains(Modifiers::SUPER) {
        mask |= 8;
    }
    1 + mask
}

fn encode_named_csi(named: NamedKey, mods: Modifiers, app_cursor: bool, out: &mut Vec<u8>) {
    let mod_param = kitty_mod_param(mods);
    let has_mods = mod_param > 1;
    match named {
        NamedKey::ArrowUp => push_cursor(b'A', mod_param, app_cursor, out),
        NamedKey::ArrowDown => push_cursor(b'B', mod_param, app_cursor, out),
        NamedKey::ArrowRight => push_cursor(b'C', mod_param, app_cursor, out),
        NamedKey::ArrowLeft => push_cursor(b'D', mod_param, app_cursor, out),
        NamedKey::Home => push_cursor(b'H', mod_param, app_cursor, out),
        NamedKey::End => push_cursor(b'F', mod_param, app_cursor, out),
        NamedKey::Insert => push_tilde(2, mod_param, has_mods, out),
        NamedKey::Delete => push_tilde(3, mod_param, has_mods, out),
        NamedKey::PageUp => push_tilde(5, mod_param, has_mods, out),
        NamedKey::PageDown => push_tilde(6, mod_param, has_mods, out),
        NamedKey::F(n) => match n {
            1..=4 => {
                let fb = b'P' + (n - 1);
                if has_mods {
                    out.extend_from_slice(b"\x1b[1;");
                    push_dec(u32::from(mod_param), out);
                    out.push(fb);
                } else {
                    out.extend_from_slice(b"\x1bO");
                    out.push(fb);
                }
            }
            5 => push_tilde(15, mod_param, has_mods, out),
            6 => push_tilde(17, mod_param, has_mods, out),
            7 => push_tilde(18, mod_param, has_mods, out),
            8 => push_tilde(19, mod_param, has_mods, out),
            9 => push_tilde(20, mod_param, has_mods, out),
            10 => push_tilde(21, mod_param, has_mods, out),
            11 => push_tilde(23, mod_param, has_mods, out),
            12 => push_tilde(24, mod_param, has_mods, out),
            _ => {}
        },
        _ => {}
    }
}

fn push_cursor(fb: u8, mod_param: u8, app_cursor: bool, out: &mut Vec<u8>) {
    if mod_param > 1 {
        out.extend_from_slice(b"\x1b[1;");
        push_dec(u32::from(mod_param), out);
        out.push(fb);
    } else if app_cursor {
        out.extend_from_slice(b"\x1bO");
        out.push(fb);
    } else {
        out.extend_from_slice(b"\x1b[");
        out.push(fb);
    }
}

fn push_tilde(code: u32, mod_param: u8, has_mods: bool, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[");
    push_dec(code, out);
    if has_mods {
        out.push(b';');
        push_dec(u32::from(mod_param), out);
    }
    out.push(b'~');
}

fn push_csi_u(cp: u32, mod_param: u8, out: &mut Vec<u8>) {
    out.extend_from_slice(b"\x1b[");
    push_dec(cp, out);
    if mod_param > 1 {
        out.push(b';');
        push_dec(u32::from(mod_param), out);
    }
    out.push(b'u');
}

fn push_dec(mut n: u32, out: &mut Vec<u8>) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    if n == 0 {
        out.push(b'0');
        return;
    }
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out.extend_from_slice(&buf[i..]);
}

#[inline]
const fn ctrl_char_byte(ch: char) -> Option<u8> {
    match ch {
        '@' | ' ' => Some(0x00),
        'a'..='z' => Some((ch as u8) - b'a' + 1),
        'A'..='Z' => Some((ch as u8) - b'A' + 1),
        '[' => Some(0x1B),
        '\\' => Some(0x1C),
        ']' => Some(0x1D),
        '^' => Some(0x1E),
        '_' | '/' => Some(0x1F),
        '?' => Some(0x7F),
        _ => None,
    }
}
