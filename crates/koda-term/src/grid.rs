//! Grade de células do terminal (`TermGrid`), scrollback aparado (8 MiB),
//! reflow em redimensionamento, tabela esparsa de hyperlinks (`OSC 8`) e
//! integração de shell (`OSC 7`, `OSC 9;9`, `OSC 133`).

use std::collections::{BTreeMap, VecDeque};
use std::mem::size_of;

use koda_core::{CellFlags, CellStyle, OVERFLOW_LEN_SENTINEL, PackedColor, ScreenCell};

use crate::DEFAULT_MAX_SCROLLBACK_BYTES;

/// Limite máximo de bytes por grafema único em uma célula (proteção contra Zalgo DoS).
const MAX_CELL_GRAPHEME_BYTES: usize = 64;

/// Identificador esparso de hyperlink (`OSC 8`) armazenado fora de [`ScreenCell`].
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HyperlinkId(pub u16);

impl HyperlinkId {
    /// Ausência de hyperlink.
    pub const NONE: Self = Self(0);
}

/// Entrada da tabela esparsa de hyperlinks (`OSC 8`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyperlinkEntry {
    /// Parâmetro opcional `id=...` informado na sequência `OSC 8`.
    pub id_param: Option<String>,
    /// URI validada estritamente na allowlist (`http`, `https`, `mailto`).
    pub uri: String,
}

/// Tabela esparsa de hyperlinks associados a células sem inflar [`ScreenCell`] (24 B).
#[derive(Debug, Default, Clone)]
pub struct HyperlinkTable {
    entries: Vec<HyperlinkEntry>,
}

impl HyperlinkTable {
    /// Registra ou reutiliza um [`HyperlinkId`] para `(id_param, uri)`.
    pub fn intern(&mut self, id_param: Option<String>, uri: String) -> HyperlinkId {
        if let Some(id) = &id_param
            && let Some(pos) = self
                .entries
                .iter()
                .position(|e| e.id_param.as_deref() == Some(id.as_str()) && e.uri == uri)
        {
            return HyperlinkId((pos + 1) as u16);
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|e| e.id_param == id_param && e.uri == uri)
        {
            return HyperlinkId((pos + 1) as u16);
        }
        if self.entries.len() >= usize::from(u16::MAX - 1) {
            // Reutiliza o último slot de forma saturada se atingir 65k links na sessão.
            let idx = self.entries.len() - 1;
            self.entries[idx] = HyperlinkEntry { id_param, uri };
            return HyperlinkId((idx + 1) as u16);
        }
        self.entries.push(HyperlinkEntry { id_param, uri });
        HyperlinkId(self.entries.len() as u16)
    }

    /// Resolve o [`HyperlinkEntry`] correspondente a `id`.
    #[inline]
    #[must_use]
    pub fn get(&self, id: HyperlinkId) -> Option<&HyperlinkEntry> {
        if id == HyperlinkId::NONE {
            return None;
        }
        self.entries.get(usize::from(id.0 - 1))
    }

    /// Limpa todas as entradas registradas.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Tipo de marcador de shell integration (`OSC 133`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMarkKind {
    /// `OSC 133 ; A` — início de prompt.
    PromptStart,
    /// `OSC 133 ; B` — início de entrada do comando.
    InputStart,
    /// `OSC 133 ; C` — início de execução do comando.
    ExecutionStart,
    /// `OSC 133 ; D [; exit_code]` — término da execução do comando.
    CommandFinished {
        /// Código de saída informado pelo shell, quando presente.
        exit_code: Option<i32>,
    },
}

/// Marcador de prompt/comando extraído via `OSC 133` (incluindo `k=s` do Nushell).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptMark {
    /// Linha absoluta na história do terminal (contando linhas já descartadas).
    pub abs_line: u64,
    /// Coluna 0-based onde a sequência `OSC 133` foi recebida.
    pub col: u16,
    /// Tipo do evento `OSC 133`.
    pub kind: PromptMarkKind,
    /// `true` quando `k=s` (prompt secundário / continuação do Nushell).
    pub is_secondary: bool,
}

/// Formato visual do cursor do terminal (`DECSCUSR`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    /// Bloco sólido (`CSI 2 SP q` ou padrão `CSI 0 SP q`).
    #[default]
    Block,
    /// Bloco piscante (`CSI 1 SP q`).
    BlinkingBlock,
    /// Sublinhado sólido (`CSI 4 SP q`).
    Underline,
    /// Sublinhado piscante (`CSI 3 SP q`).
    BlinkingUnderline,
    /// Barra vertical sólida (`CSI 6 SP q`).
    Bar,
    /// Barra vertical piscante (`CSI 5 SP q`).
    BlinkingBar,
}

/// Faixa horizontal de dano (`[min_col, max_col_excl)`) em uma linha visível.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineDamageBounds {
    /// Primeira coluna suja (inclusiva).
    pub min_col: u16,
    /// Última coluna suja (exclusiva).
    pub max_col_excl: u16,
}

impl Default for LineDamageBounds {
    #[inline]
    fn default() -> Self {
        Self::CLEAN
    }
}

impl LineDamageBounds {
    /// Sentinela indicando linha limpa (sem alterações pendentes).
    pub const CLEAN: Self = Self {
        min_col: u16::MAX,
        max_col_excl: 0,
    };

    /// Indica se há ao menos uma coluna suja nesta linha.
    #[inline]
    #[must_use]
    pub const fn is_dirty(self) -> bool {
        self.min_col < self.max_col_excl
    }

    /// Retorna o intervalo sujo `[min_col, max_col_excl)`, ou `None` se limpo.
    #[inline]
    #[must_use]
    pub const fn range(self) -> Option<(u16, u16)> {
        if self.is_dirty() {
            Some((self.min_col, self.max_col_excl))
        } else {
            None
        }
    }

    /// Marca `[start, end_excl)` como sujo.
    #[inline]
    pub fn mark_range(&mut self, start: u16, end_excl: u16) {
        if start >= end_excl {
            return;
        }
        self.min_col = self.min_col.min(start);
        self.max_col_excl = self.max_col_excl.max(end_excl);
    }

    /// Marca a linha inteira `[0, cols)` como suja.
    #[inline]
    pub fn mark_all(&mut self, cols: u16) {
        self.mark_range(0, cols);
    }
}

/// Modo de rastreamento de mouse reportado pelo aplicativo dentro do PTY.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum MouseTrackingMode {
    /// Rastreamento desabilitado.
    #[default]
    None,
    /// `DECSET 1000` — pressionar/soltar botões.
    Normal,
    /// `DECSET 1002` — botões e arraste.
    ButtonMotion,
    /// `DECSET 1003` — qualquer movimento do ponteiro.
    AnyMotion,
}

/// Modos booleanos e de protocolo ativos no emulador VT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermModes {
    /// `DECCKM` (`CSI ? 1 h/l`) — cursor em modo aplicação.
    pub application_cursor: bool,
    /// `DECNKM` (`ESC =` / `ESC >`) — keypad numérico em modo aplicação.
    pub application_keypad: bool,
    /// `DECOM` (`CSI ? 6 h/l`) — coordenadas relativas às margens `DECSTBM`.
    pub origin_mode: bool,
    /// `DECAWM` (`CSI ? 7 h/l`) — auto-wrap automático na margem direita.
    pub auto_wrap: bool,
    /// `DECTCEM` (`CSI ? 25 h/l`) — visibilidade do cursor.
    pub cursor_visible: bool,
    /// Tela alternativa ativa (`DECSET 47` / `1047` / `1049`).
    pub alt_screen: bool,
    /// `CSI ? 2004 h/l` — Bracketed Paste.
    pub bracketed_paste: bool,
    /// `CSI ? 2026 h/l` — Synchronized Output.
    pub synchronized_output: bool,
    /// `CSI ? 1004 h/l` — Focus reporting.
    pub focus_reporting: bool,
    /// Modo de rastreamento de mouse (`1000`/`1002`/`1003`).
    pub mouse_mode: MouseTrackingMode,
    /// `CSI ? 1006 h/l` — encoding SGR para eventos de mouse.
    pub mouse_sgr: bool,
    /// `LNM` (mode 20) — newline mode (`\n` envia `\r\n`).
    pub linefeed_newline: bool,
}

impl Default for TermModes {
    fn default() -> Self {
        Self {
            application_cursor: false,
            application_keypad: false,
            origin_mode: false,
            auto_wrap: true,
            cursor_visible: true,
            alt_screen: false,
            bracketed_paste: false,
            synchronized_output: false,
            focus_reporting: false,
            mouse_mode: MouseTrackingMode::None,
            mouse_sgr: false,
            linefeed_newline: false,
        }
    }
}

/// Metadados do cursor retornados por [`TermGrid::copy_viewport_into`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ViewportCursorInfo {
    /// Coluna 0-based do cursor no viewport.
    pub col: u16,
    /// Linha 0-based do cursor no viewport.
    pub row: u16,
    /// `true` se o cursor deve ser desenhado (visível e `scrollback_offset == 0`).
    pub visible: bool,
    /// Formato visual ativo do cursor.
    pub shape: CursorShape,
    /// Largura atual do viewport em colunas.
    pub cols: u16,
    /// Altura atual do viewport em linhas.
    pub rows: u16,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SavedCursor {
    pub col: u16,
    pub row: u16,
    pub style: CellStyle,
    pub pending_wrap: bool,
    pub origin_mode: bool,
    pub auto_wrap: bool,
}

impl Default for SavedCursor {
    fn default() -> Self {
        Self {
            col: 0,
            row: 0,
            style: CellStyle::default(),
            pending_wrap: false,
            origin_mode: false,
            auto_wrap: true,
        }
    }
}

/// Linha de células do terminal com arena de overflow local compacta e flag de soft-wrap.
#[derive(Debug, Clone)]
pub struct TermRow {
    /// Células de 24 B desta linha.
    pub cells: Vec<ScreenCell>,
    /// Bytes UTF-8 de grafemas com mais de 8 bytes nesta linha.
    pub overflow: Vec<u8>,
    /// `true` quando o texto desta linha continuou por soft-wrap para a próxima linha.
    pub wrapped: bool,
    /// `true` quando a última célula desta linha foi apenas preenchimento antes de envolver um caractere wide.
    pub(crate) wide_wrap_pad: bool,
}

impl TermRow {
    fn blank_with_cols(cols: u16) -> Self {
        Self {
            cells: vec![ScreenCell::default(); usize::from(cols)],
            overflow: Vec::new(),
            wrapped: false,
            wide_wrap_pad: false,
        }
    }

    fn clear_with(&mut self, cols: u16, fill: ScreenCell) {
        self.cells.resize(usize::from(cols), fill);
        self.cells.fill(fill);
        self.overflow.clear();
        self.wrapped = false;
        self.wide_wrap_pad = false;
    }

    /// Bytes totais ocupados pela linha (struct + buffers alocados na heap).
    #[inline]
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        size_of::<Self>()
            + self.cells.capacity() * size_of::<ScreenCell>()
            + self.overflow.capacity()
    }

    /// Retorna o texto UTF-8 da célula em `col`, ou `""` para células `CONTINUATION`.
    #[must_use]
    pub fn cell_str(&self, col: usize) -> &str {
        let Some(cell) = self.cells.get(col) else {
            return "";
        };
        if cell.flags.contains(CellFlags::CONTINUATION) {
            return "";
        }
        let bytes = if cell.is_overflow() {
            let (off, len) = cell.overflow_range();
            self.overflow.get(off..off + len).unwrap_or(b" ")
        } else {
            let len = usize::from(cell.inline_len).min(8);
            &cell.inline_utf8[..len]
        };
        std::str::from_utf8(bytes).unwrap_or(" ")
    }

    fn store_bytes(&mut self, bytes: &[u8]) -> ([u8; 8], u8) {
        if bytes.is_empty() {
            return ([b' ', 0, 0, 0, 0, 0, 0, 0], 1);
        }
        if bytes.len() <= 8 {
            let mut buf = [0u8; 8];
            buf[..bytes.len()].copy_from_slice(bytes);
            (buf, bytes.len() as u8)
        } else {
            let capped_len = bytes.len().min(MAX_CELL_GRAPHEME_BYTES);
            let off = u32::try_from(self.overflow.len()).unwrap_or(u32::MAX);
            let len = u32::try_from(capped_len).unwrap_or(u32::MAX);
            self.overflow.extend_from_slice(&bytes[..capped_len]);
            let o = off.to_ne_bytes();
            let l = len.to_ne_bytes();
            (
                [o[0], o[1], o[2], o[3], l[0], l[1], l[2], l[3]],
                OVERFLOW_LEN_SENTINEL,
            )
        }
    }

    fn compact_overflow_if_needed(&mut self) {
        if self.overflow.len() <= 4096 {
            return;
        }
        self.compact_overflow();
    }

    fn compact_overflow(&mut self) {
        if self.overflow.is_empty() {
            return;
        }
        let mut new_overflow = Vec::new();
        for cell in &mut self.cells {
            if cell.is_overflow() {
                let (off, len) = cell.overflow_range();
                if let Some(slice) = self.overflow.get(off..off + len) {
                    let new_off = new_overflow.len() as u32;
                    let new_len = slice.len() as u32;
                    new_overflow.extend_from_slice(slice);
                    let o = new_off.to_ne_bytes();
                    let l = new_len.to_ne_bytes();
                    cell.inline_utf8 = [o[0], o[1], o[2], o[3], l[0], l[1], l[2], l[3]];
                } else {
                    *cell = ScreenCell::default();
                }
            }
        }
        self.overflow = new_overflow;
    }

    /// Remove espaços finais com estilo padrão antes de arquivar a linha no scrollback.
    fn trim_trailing_defaults(&mut self) {
        let default_blank = ScreenCell::blank(PackedColor::DEFAULT, PackedColor::DEFAULT);
        let mut popped = false;
        while self.cells.last() == Some(&default_blank) {
            self.cells.pop();
            popped = true;
        }
        if popped {
            self.wide_wrap_pad = false;
        }
        self.compact_overflow();
        self.cells.shrink_to_fit();
        self.overflow.shrink_to_fit();
    }

    /// Limpa metades órfãs caso `col` faça parte de um caractere de largura dupla.
    pub(crate) fn clear_orphan_at(&mut self, col: usize) {
        let Some(existing) = self.cells.get(col).copied() else {
            return;
        };
        if existing.flags.contains(CellFlags::CONTINUATION)
            && col > 0
            && let Some(left) = self.cells.get_mut(col - 1)
            && left.flags.contains(CellFlags::WIDE)
        {
            let ul = left.ul;
            *left = ScreenCell::blank(left.fg, left.bg);
            left.ul = ul;
        }
        if existing.flags.contains(CellFlags::WIDE)
            && col + 1 < self.cells.len()
            && let Some(right) = self.cells.get_mut(col + 1)
            && right.flags.contains(CellFlags::CONTINUATION)
        {
            let ul = right.ul;
            *right = ScreenCell::blank(right.fg, right.bg);
            right.ul = ul;
        }
    }

    fn append_combining_at(&mut self, col: usize, bytes: &[u8]) -> bool {
        let Some(cell) = self.cells.get(col).copied() else {
            return false;
        };
        if cell.flags.contains(CellFlags::CONTINUATION) {
            return false;
        }
        let current_len = if cell.is_overflow() {
            cell.overflow_range().1
        } else {
            usize::from(cell.inline_len).min(8)
        };
        if current_len + bytes.len() > MAX_CELL_GRAPHEME_BYTES {
            return false;
        }
        let mut combined = [0u8; MAX_CELL_GRAPHEME_BYTES];
        if cell.is_overflow() {
            let (off, len) = cell.overflow_range();
            let Some(existing) = self.overflow.get(off..off + len) else {
                return false;
            };
            combined[..len].copy_from_slice(existing);
            combined[len..len + bytes.len()].copy_from_slice(bytes);
        } else {
            let len = usize::from(cell.inline_len).min(8);
            combined[..len].copy_from_slice(&cell.inline_utf8[..len]);
            combined[len..len + bytes.len()].copy_from_slice(bytes);
        }
        let total = current_len + bytes.len();
        let (inline_utf8, inline_len) = self.store_bytes(&combined[..total]);
        if let Some(target) = self.cells.get_mut(col) {
            target.inline_utf8 = inline_utf8;
            target.inline_len = inline_len;
            target.flags |= CellFlags::COMPLEX_GRAPHEME;
        }
        self.compact_overflow_if_needed();
        true
    }
}

/// Grade principal do emulador VT com tela primária/alternativa, scrollback aparado,
/// reflow, respostas automáticas de consulta e shell integration.
#[derive(Debug)]
pub struct TermGrid {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) primary_rows: Vec<TermRow>,
    pub(crate) alt_rows: Vec<TermRow>,
    pub(crate) scrollback: VecDeque<TermRow>,
    pub(crate) scrollback_bytes: usize,
    pub(crate) max_scrollback_bytes: usize,
    pub(crate) evicted_lines: u64,
    pub(crate) damage: Vec<LineDamageBounds>,
    pub(crate) cursor_col: u16,
    pub(crate) cursor_row: u16,
    pub(crate) pending_wrap: bool,
    pub(crate) cursor_shape: CursorShape,
    pub(crate) saved_primary: SavedCursor,
    pub(crate) saved_alt: SavedCursor,
    pub(crate) scroll_top: u16,
    pub(crate) scroll_bottom: u16,
    pub(crate) modes: TermModes,
    pub(crate) active_style: CellStyle,
    pub(crate) kitty_stack_primary: Vec<u8>,
    pub(crate) kitty_stack_alt: Vec<u8>,
    pub(crate) responses: Vec<u8>,
    pub(crate) cwd: Option<String>,
    pub(crate) title: String,
    pub(crate) local_hostname: String,
    pub(crate) hyperlinks: HyperlinkTable,
    pub(crate) active_hyperlink: HyperlinkId,
    pub(crate) cell_links: BTreeMap<(u64, u16), HyperlinkId>,
    pub(crate) prompt_marks: Vec<PromptMark>,
    pub(crate) tab_stops: Vec<bool>,
    pub(crate) last_written_cell: Option<(u16, u16)>,
}

impl TermGrid {
    /// Cria uma nova grade `(cols × rows)` com teto padrão de scrollback de **8 MiB**.
    #[must_use]
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::with_max_scrollback_bytes(cols, rows, DEFAULT_MAX_SCROLLBACK_BYTES)
    }

    /// Cria uma nova grade `(cols × rows)` com teto explícito em bytes para o scrollback.
    #[must_use]
    pub fn with_max_scrollback_bytes(cols: u16, rows: u16, max_scrollback_bytes: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let primary_rows = (0..rows).map(|_| TermRow::blank_with_cols(cols)).collect();
        let alt_rows = (0..rows).map(|_| TermRow::blank_with_cols(cols)).collect();
        let mut damage = vec![LineDamageBounds::CLEAN; usize::from(rows)];
        for d in &mut damage {
            d.mark_all(cols);
        }
        Self {
            cols,
            rows,
            primary_rows,
            alt_rows,
            scrollback: VecDeque::new(),
            scrollback_bytes: 0,
            max_scrollback_bytes,
            evicted_lines: 0,
            damage,
            cursor_col: 0,
            cursor_row: 0,
            pending_wrap: false,
            cursor_shape: CursorShape::Block,
            saved_primary: SavedCursor::default(),
            saved_alt: SavedCursor::default(),
            scroll_top: 0,
            scroll_bottom: rows,
            modes: TermModes::default(),
            active_style: CellStyle::default(),
            kitty_stack_primary: Vec::new(),
            kitty_stack_alt: Vec::new(),
            responses: Vec::new(),
            cwd: None,
            title: String::new(),
            local_hostname: detect_local_hostname(),
            hyperlinks: HyperlinkTable::default(),
            active_hyperlink: HyperlinkId::NONE,
            cell_links: BTreeMap::new(),
            prompt_marks: Vec::new(),
            tab_stops: default_tab_stops(cols),
            last_written_cell: None,
        }
    }

    /// Define o hostname local utilizado na validação de segurança de `OSC 7`.
    pub fn set_local_hostname(&mut self, hostname: impl Into<String>) {
        self.local_hostname = hostname.into();
    }

    /// Dimensões atuais `(cols, rows)`.
    #[inline]
    #[must_use]
    pub const fn dimensions(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// Posição atual do cursor `(col, row)` 0-based.
    #[inline]
    #[must_use]
    pub const fn cursor(&self) -> (u16, u16) {
        (self.cursor_col, self.cursor_row)
    }

    /// Modos ativos no emulador.
    #[inline]
    #[must_use]
    pub const fn modes(&self) -> TermModes {
        self.modes
    }

    /// Flags ativas no topo da pilha do protocolo Kitty Keyboard da tela ativa.
    #[inline]
    #[must_use]
    pub fn kitty_flags(&self) -> u8 {
        self.active_kitty_stack().last().copied().unwrap_or(0)
    }

    /// Quantidade de linhas retidas atualmente no scrollback.
    #[inline]
    #[must_use]
    pub fn scrollback_len(&self) -> usize {
        self.scrollback.len()
    }

    /// Total de bytes alocados atualmente pelo histórico de scrollback.
    #[inline]
    #[must_use]
    pub const fn scrollback_bytes(&self) -> usize {
        self.scrollback_bytes
    }

    /// Teto máximo em bytes configurado para o scrollback.
    #[inline]
    #[must_use]
    pub const fn max_scrollback_bytes(&self) -> usize {
        self.max_scrollback_bytes
    }

    /// Diretório de trabalho reportado via `OSC 7` (validado) ou `OSC 9;9`.
    #[inline]
    #[must_use]
    pub fn cwd(&self) -> Option<&str> {
        self.cwd.as_deref()
    }

    /// Título da janela reportado via `OSC 0` / `OSC 2`.
    #[inline]
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Marcadores de shell integration (`OSC 133`) ativos.
    #[inline]
    #[must_use]
    pub fn prompt_marks(&self) -> &[PromptMark] {
        &self.prompt_marks
    }

    /// Faixas de dano pendentes por linha visível.
    #[inline]
    #[must_use]
    pub fn damage(&self) -> &[LineDamageBounds] {
        &self.damage
    }

    /// Limpa todas as faixas de dano após sincronizar a UI.
    pub fn clear_damage(&mut self) {
        for d in &mut self.damage {
            *d = LineDamageBounds::CLEAN;
        }
    }

    /// Drena bytes de respostas automáticas (`DA1`, `DA2`, `DSR 6n`, `Kitty ?u`) para envio ao PTY.
    pub fn drain_responses(&mut self, out: &mut Vec<u8>) {
        if !self.responses.is_empty() {
            out.extend_from_slice(&self.responses);
            self.responses.clear();
        }
    }

    /// Retorna o hyperlink associado à célula visível `(col, row)` (considerando `scrollback_offset`).
    #[must_use]
    pub fn hyperlink_at(
        &self,
        scrollback_offset: usize,
        col: u16,
        row: u16,
    ) -> Option<&HyperlinkEntry> {
        if self.modes.alt_screen {
            return None;
        }
        let abs = self.viewport_abs_line(scrollback_offset, row)?;
        let id = self.cell_links.get(&(abs, col)).copied()?;
        self.hyperlinks.get(id)
    }

    /// Linha absoluta da linha `0` do viewport para `scrollback_offset`.
    #[inline]
    #[must_use]
    pub fn top_abs_line(&self, scrollback_offset: usize) -> u64 {
        if self.modes.alt_screen {
            return self.evicted_lines + self.scrollback.len() as u64;
        }
        let eff = scrollback_offset.min(self.scrollback.len());
        let sb_start = self.scrollback.len() - eff;
        self.evicted_lines + sb_start as u64
    }

    /// Coleta todos os links `OSC 8` visíveis para `scrollback_offset` como faixas
    /// horizontais coalescidas `(row, start_col, end_col_excl, uri)`.
    pub fn collect_visible_links_into(
        &self,
        scrollback_offset: usize,
        out: &mut Vec<(u16, u16, u16, String)>,
    ) {
        out.clear();
        if self.modes.alt_screen || self.cell_links.is_empty() || self.rows == 0 {
            return;
        }
        let top_abs = self.top_abs_line(scrollback_offset);
        let end_abs = top_abs + u64::from(self.rows);
        for (&(abs, col), &id) in self.cell_links.range((top_abs, 0)..(end_abs, 0)) {
            if col >= self.cols {
                continue;
            }
            let row = (abs - top_abs) as u16;
            let Some(entry) = self.hyperlinks.get(id) else {
                continue;
            };
            if let Some((last_r, _, last_end, last_uri)) = out.last_mut()
                && *last_r == row
                && *last_end == col
                && *last_uri == entry.uri
            {
                *last_end = col + 1;
            } else {
                out.push((row, col, col + 1, entry.uri.clone()));
            }
        }
    }

    /// Referência somente-leitura à linha visível `row` (0-based na tela ativa).
    #[must_use]
    pub fn active_row(&self, row: u16) -> Option<&TermRow> {
        self.active_rows().get(usize::from(row))
    }

    /// Referência somente-leitura a uma linha do scrollback (`0` = mais antiga).
    #[must_use]
    pub fn scrollback_row(&self, index: usize) -> Option<&TermRow> {
        self.scrollback.get(index)
    }

    /// Copia a janela visível para `out_cells` (`cols * rows`) e `out_overflow`.
    pub fn copy_viewport_into(
        &self,
        scrollback_offset: usize,
        out_cells: &mut Vec<ScreenCell>,
        out_overflow: &mut Vec<u8>,
    ) -> ViewportCursorInfo {
        let cols = usize::from(self.cols);
        let rows = usize::from(self.rows);
        let total = cols * rows;
        out_cells.clear();
        out_cells.resize(total, ScreenCell::default());
        out_overflow.clear();

        let effective_offset = if self.modes.alt_screen {
            0
        } else {
            scrollback_offset.min(self.scrollback.len())
        };

        let active = self.active_rows();
        let sb_len = self.scrollback.len();

        for r in 0..rows {
            let src_row = if effective_offset == 0 {
                active.get(r)
            } else {
                let virtual_idx = sb_len.saturating_sub(effective_offset) + r;
                if virtual_idx < sb_len {
                    self.scrollback.get(virtual_idx)
                } else {
                    active.get(virtual_idx - sb_len)
                }
            };

            let dst_slice = &mut out_cells[r * cols..(r + 1) * cols];
            let Some(row_data) = src_row else {
                continue;
            };
            let copy_cols = cols.min(row_data.cells.len());
            for (dst, &src) in dst_slice[..copy_cols]
                .iter_mut()
                .zip(&row_data.cells[..copy_cols])
            {
                let mut cell = src;
                if cell.is_overflow() {
                    let (off, len) = cell.overflow_range();
                    if let Some(bytes) = row_data.overflow.get(off..off + len) {
                        let new_off = out_overflow.len() as u32;
                        let new_len = bytes.len() as u32;
                        out_overflow.extend_from_slice(bytes);
                        let o = new_off.to_ne_bytes();
                        let l = new_len.to_ne_bytes();
                        cell.inline_utf8 = [o[0], o[1], o[2], o[3], l[0], l[1], l[2], l[3]];
                    } else {
                        cell = ScreenCell::default();
                    }
                }
                *dst = cell;
            }
        }

        ViewportCursorInfo {
            col: self.cursor_col,
            row: self.cursor_row,
            visible: self.modes.cursor_visible && effective_offset == 0,
            shape: self.cursor_shape,
            cols: self.cols,
            rows: self.rows,
        }
    }

    pub(crate) fn active_rows(&self) -> &[TermRow] {
        if self.modes.alt_screen {
            &self.alt_rows
        } else {
            &self.primary_rows
        }
    }

    pub(crate) fn active_rows_mut(&mut self) -> &mut Vec<TermRow> {
        if self.modes.alt_screen {
            &mut self.alt_rows
        } else {
            &mut self.primary_rows
        }
    }

    pub(crate) fn active_kitty_stack(&self) -> &Vec<u8> {
        if self.modes.alt_screen {
            &self.kitty_stack_alt
        } else {
            &self.kitty_stack_primary
        }
    }

    pub(crate) fn active_kitty_stack_mut(&mut self) -> &mut Vec<u8> {
        if self.modes.alt_screen {
            &mut self.kitty_stack_alt
        } else {
            &mut self.kitty_stack_primary
        }
    }

    #[inline]
    pub(crate) fn abs_line_for_active_row(&self, row: u16) -> u64 {
        self.evicted_lines + self.scrollback.len() as u64 + u64::from(row)
    }

    fn viewport_abs_line(&self, scrollback_offset: usize, row: u16) -> Option<u64> {
        if row >= self.rows {
            return None;
        }
        let eff = scrollback_offset.min(self.scrollback.len());
        let sb_start = self.scrollback.len() - eff;
        Some(self.evicted_lines + sb_start as u64 + u64::from(row))
    }

    #[inline]
    pub(crate) fn mark_row_dirty(&mut self, row: u16, start_col: u16, end_col_excl: u16) {
        if let Some(d) = self.damage.get_mut(usize::from(row)) {
            d.mark_range(start_col, end_col_excl.min(self.cols));
        }
    }

    pub(crate) fn mark_all_dirty(&mut self) {
        let cols = self.cols;
        for d in &mut self.damage {
            d.mark_all(cols);
        }
    }

    /// Escreve um caractere Unicode recebido de `vte::Perform::print`.
    pub(crate) fn write_char(&mut self, ch: char) {
        let mut utf8_buf = [0u8; 4];
        let s = ch.encode_utf8(&mut utf8_buf);
        let width = if s.len() == 1 && (0x20..=0x7E).contains(&s.as_bytes()[0]) {
            1u8
        } else {
            koda_text::terminal_grapheme_width(s)
        };

        if width == 0 {
            self.append_zero_width_char(s.as_bytes());
            return;
        }

        if self.pending_wrap {
            if self.modes.auto_wrap {
                let cur_row = usize::from(self.cursor_row);
                if let Some(r) = self.active_rows_mut().get_mut(cur_row) {
                    r.wrapped = true;
                }
                self.linefeed_impl(true);
                self.cursor_col = 0;
            }
            self.pending_wrap = false;
        }

        if width == 2 && self.cols < 2 {
            // Terminal de 1 coluna não comporta grafema wide: substitui por espaço limpo.
            self.write_single_cell_bytes(b" ", 1);
            return;
        }

        let fg = self.active_style.fg;
        let bg = self.active_style.bg;
        if width == 2 && self.cursor_col + 1 >= self.cols {
            if self.modes.auto_wrap {
                let old_row = self.cursor_row;
                let old_col = usize::from(self.cursor_col);
                if let Some(r) = self.active_rows_mut().get_mut(usize::from(old_row)) {
                    r.clear_orphan_at(old_col);
                    if let Some(cell) = r.cells.get_mut(old_col) {
                        *cell = ScreenCell::blank(fg, bg);
                    }
                    r.wrapped = true;
                    r.wide_wrap_pad = true;
                }
                self.mark_row_dirty(old_row, self.cursor_col, self.cols);
                self.linefeed_impl(true);
                self.cursor_col = 0;
            } else {
                let col = usize::from(self.cursor_col);
                let row = self.cursor_row;
                if let Some(r) = self.active_rows_mut().get_mut(usize::from(row)) {
                    r.clear_orphan_at(col);
                    if let Some(cell) = r.cells.get_mut(col) {
                        *cell = ScreenCell::blank(fg, bg);
                    }
                }
                self.mark_row_dirty(row, self.cursor_col, self.cols);
                return;
            }
        }

        self.write_single_cell_bytes(s.as_bytes(), width);
    }

    fn append_zero_width_char(&mut self, bytes: &[u8]) {
        let Some((prev_col, prev_row)) = self.last_written_cell else {
            return;
        };
        if prev_row != self.cursor_row {
            return;
        }
        let appended = if let Some(r) = self.active_rows_mut().get_mut(usize::from(prev_row)) {
            r.append_combining_at(usize::from(prev_col), bytes)
        } else {
            false
        };
        if appended {
            let end = prev_col.saturating_add(2).min(self.cols);
            self.mark_row_dirty(prev_row, prev_col, end);
        }
    }

    fn write_single_cell_bytes(&mut self, bytes: &[u8], width: u8) {
        let col = self.cursor_col;
        let row = self.cursor_row;
        let col_idx = usize::from(col);
        let style = self.active_style;
        let is_complex = width != 1 || !(bytes.len() == 1 && (0x20..=0x7E).contains(&bytes[0]));

        let mut flags = style.flags.sgr_mask();
        if width == 2 {
            flags |= CellFlags::WIDE;
        }
        if is_complex {
            flags |= CellFlags::COMPLEX_GRAPHEME;
        }

        if let Some(r) = self.active_rows_mut().get_mut(usize::from(row)) {
            r.clear_orphan_at(col_idx);
            if width == 2 {
                r.clear_orphan_at(col_idx + 1);
            }
            let (inline_utf8, inline_len) = r.store_bytes(bytes);
            if let Some(cell) = r.cells.get_mut(col_idx) {
                *cell = ScreenCell {
                    fg: style.fg,
                    bg: style.bg,
                    ul: style.ul,
                    inline_utf8,
                    flags,
                    inline_len,
                    display_width: width,
                };
            }
            if width == 2
                && let Some(cont) = r.cells.get_mut(col_idx + 1)
            {
                *cont = ScreenCell::continuation(style.fg, style.bg, style.ul, style.flags);
            }
            r.compact_overflow_if_needed();
        }

        if !self.modes.alt_screen {
            let abs = self.abs_line_for_active_row(row);
            if self.active_hyperlink == HyperlinkId::NONE {
                self.cell_links.remove(&(abs, col));
                if width == 2 {
                    self.cell_links.remove(&(abs, col + 1));
                }
            } else {
                self.cell_links.insert((abs, col), self.active_hyperlink);
                if width == 2 {
                    self.cell_links
                        .insert((abs, col + 1), self.active_hyperlink);
                }
            }
        }

        self.last_written_cell = Some((col, row));
        let end_dirty = col.saturating_add(u16::from(width)).min(self.cols);
        self.mark_row_dirty(row, col, end_dirty);

        if col + u16::from(width) >= self.cols {
            self.cursor_col = self.cols - 1;
            self.pending_wrap = self.modes.auto_wrap;
        } else {
            self.cursor_col = col + u16::from(width);
            self.pending_wrap = false;
        }
    }

    pub(crate) fn carriage_return(&mut self) {
        self.cursor_col = 0;
        self.pending_wrap = false;
        self.last_written_cell = None;
    }

    pub(crate) fn backspace(&mut self) {
        self.pending_wrap = false;
        self.last_written_cell = None;
        if self.cursor_col > 0 {
            self.cursor_col -= 1;
        }
    }

    pub(crate) fn tab(&mut self, count: u16) {
        self.pending_wrap = false;
        self.last_written_cell = None;
        let mut col = self.cursor_col;
        for _ in 0..count {
            let mut next = col + 1;
            while next < self.cols
                && !self
                    .tab_stops
                    .get(usize::from(next))
                    .copied()
                    .unwrap_or(false)
            {
                next += 1;
            }
            col = next.min(self.cols - 1);
        }
        self.cursor_col = col;
    }

    pub(crate) fn back_tab(&mut self, count: u16) {
        self.pending_wrap = false;
        self.last_written_cell = None;
        let mut col = self.cursor_col;
        for _ in 0..count {
            if col == 0 {
                break;
            }
            let mut prev = col - 1;
            while prev > 0
                && !self
                    .tab_stops
                    .get(usize::from(prev))
                    .copied()
                    .unwrap_or(false)
            {
                prev -= 1;
            }
            col = prev;
        }
        self.cursor_col = col;
    }

    pub(crate) fn linefeed(&mut self) {
        self.linefeed_impl(false);
        if self.modes.linefeed_newline {
            self.cursor_col = 0;
        }
    }

    fn linefeed_impl(&mut self, from_wrap: bool) {
        if !from_wrap {
            self.pending_wrap = false;
        }
        self.last_written_cell = None;
        let bottom = self.scroll_bottom.min(self.rows);
        if self.cursor_row + 1 == bottom {
            self.scroll_up_region(self.scroll_top, bottom, 1);
        } else if self.cursor_row + 1 < self.rows {
            self.cursor_row += 1;
        }
    }

    pub(crate) fn reverse_index(&mut self) {
        self.pending_wrap = false;
        self.last_written_cell = None;
        if self.cursor_row == self.scroll_top {
            self.scroll_down_region(self.scroll_top, self.scroll_bottom, 1);
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
        }
    }

    pub(crate) fn scroll_up_region(&mut self, top: u16, bottom: u16, count: u16) {
        let top = usize::from(top.min(self.rows));
        let bottom = usize::from(bottom.min(self.rows));
        if top >= bottom || count == 0 {
            return;
        }
        let n = usize::from(count).min(bottom - top);
        let fill = self.blank_with_active_bg();
        let push_to_scrollback =
            !self.modes.alt_screen && top == 0 && bottom == usize::from(self.rows);

        for _ in 0..n {
            let mut removed = self.active_rows_mut().remove(top);
            if push_to_scrollback {
                removed.trim_trailing_defaults();
                self.push_scrollback_row(removed);
            }
            let mut fresh = TermRow::blank_with_cols(self.cols);
            fresh.clear_with(self.cols, fill);
            self.active_rows_mut().insert(bottom - 1, fresh);
        }

        for r in top..bottom {
            self.mark_row_dirty(r as u16, 0, self.cols);
        }
    }

    pub(crate) fn scroll_down_region(&mut self, top: u16, bottom: u16, count: u16) {
        let top = usize::from(top.min(self.rows));
        let bottom = usize::from(bottom.min(self.rows));
        if top >= bottom || count == 0 {
            return;
        }
        let n = usize::from(count).min(bottom - top);
        let fill = self.blank_with_active_bg();

        for _ in 0..n {
            self.active_rows_mut().remove(bottom - 1);
            let mut fresh = TermRow::blank_with_cols(self.cols);
            fresh.clear_with(self.cols, fill);
            self.active_rows_mut().insert(top, fresh);
        }

        for r in top..bottom {
            self.mark_row_dirty(r as u16, 0, self.cols);
        }
    }

    fn push_scrollback_row(&mut self, row: TermRow) {
        let row_bytes = row.allocated_bytes();
        if row_bytes > self.max_scrollback_bytes {
            // Linha isolada excede o orçamento total de scrollback: descarta tudo para manter invariante.
            self.evicted_lines += self.scrollback.len() as u64 + 1;
            self.scrollback.clear();
            self.scrollback_bytes = 0;
            self.prune_evicted_metadata();
            return;
        }

        while self.scrollback_bytes + row_bytes > self.max_scrollback_bytes {
            if let Some(dropped) = self.scrollback.pop_front() {
                self.scrollback_bytes = self
                    .scrollback_bytes
                    .saturating_sub(dropped.allocated_bytes());
                self.evicted_lines += 1;
            } else {
                break;
            }
        }
        self.scrollback_bytes += row_bytes;
        self.scrollback.push_back(row);
        self.prune_evicted_metadata();
    }

    fn prune_evicted_metadata(&mut self) {
        let min_line = self.evicted_lines;
        if let Some(first_key) = self.cell_links.keys().next().copied()
            && first_key.0 < min_line
        {
            self.cell_links = self.cell_links.split_off(&(min_line, 0));
        }
        if self
            .prompt_marks
            .first()
            .is_some_and(|m| m.abs_line < min_line)
        {
            let cut = self.prompt_marks.partition_point(|m| m.abs_line < min_line);
            self.prompt_marks.drain(..cut);
        }
    }

    #[inline]
    pub(crate) fn blank_with_active_bg(&self) -> ScreenCell {
        ScreenCell::blank(PackedColor::DEFAULT, self.active_style.bg)
    }

    pub(crate) fn set_cursor_pos(&mut self, col_1based: u16, row_1based: u16) {
        self.pending_wrap = false;
        self.last_written_cell = None;
        let col = col_1based.saturating_sub(1).min(self.cols - 1);
        let row = if self.modes.origin_mode {
            let max_rel = self
                .scroll_bottom
                .saturating_sub(self.scroll_top)
                .saturating_sub(1);
            let rel = row_1based.saturating_sub(1).min(max_rel);
            (self.scroll_top + rel).min(self.rows - 1)
        } else {
            row_1based.saturating_sub(1).min(self.rows - 1)
        };
        self.cursor_col = col;
        self.cursor_row = row;
    }

    pub(crate) fn set_scroll_margins(&mut self, top_1based: u16, bottom_1based: u16) {
        let top = if top_1based == 0 { 0 } else { top_1based - 1 };
        let bottom = if bottom_1based == 0 {
            self.rows
        } else {
            bottom_1based.min(self.rows)
        };
        if top + 1 < bottom {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
        } else {
            self.scroll_top = 0;
            self.scroll_bottom = self.rows;
        }
        self.set_cursor_pos(1, 1);
    }

    pub(crate) fn save_cursor(&mut self) {
        let saved = SavedCursor {
            col: self.cursor_col,
            row: self.cursor_row,
            style: self.active_style,
            pending_wrap: self.pending_wrap,
            origin_mode: self.modes.origin_mode,
            auto_wrap: self.modes.auto_wrap,
        };
        if self.modes.alt_screen {
            self.saved_alt = saved;
        } else {
            self.saved_primary = saved;
        }
    }

    pub(crate) fn restore_cursor(&mut self) {
        let saved = if self.modes.alt_screen {
            self.saved_alt
        } else {
            self.saved_primary
        };
        self.cursor_col = saved.col.min(self.cols - 1);
        self.cursor_row = saved.row.min(self.rows - 1);
        self.active_style = saved.style;
        self.pending_wrap = saved.pending_wrap;
        self.modes.origin_mode = saved.origin_mode;
        self.modes.auto_wrap = saved.auto_wrap;
        self.last_written_cell = None;
    }

    pub(crate) fn enter_alt_screen(&mut self, save_cursor: bool, clear: bool) {
        if self.modes.alt_screen {
            return;
        }
        if save_cursor {
            self.save_cursor();
        }
        self.modes.alt_screen = true;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows;
        self.pending_wrap = false;
        self.last_written_cell = None;
        if clear {
            let fill = ScreenCell::default();
            let cols = self.cols;
            for r in &mut self.alt_rows {
                r.clear_with(cols, fill);
            }
            self.cursor_col = 0;
            self.cursor_row = 0;
        }
        self.mark_all_dirty();
    }

    pub(crate) fn leave_alt_screen(&mut self, restore_cursor: bool) {
        if !self.modes.alt_screen {
            return;
        }
        self.modes.alt_screen = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows;
        self.pending_wrap = false;
        self.last_written_cell = None;
        if restore_cursor {
            self.restore_cursor();
        } else {
            self.cursor_col = self.cursor_col.min(self.cols - 1);
            self.cursor_row = self.cursor_row.min(self.rows - 1);
        }
        self.mark_all_dirty();
    }

    pub(crate) fn erase_in_line(&mut self, mode: u16) {
        let row = self.cursor_row;
        let col = usize::from(self.cursor_col);
        let cols = usize::from(self.cols);
        let fill = self.blank_with_active_bg();

        let (start, end) = match mode {
            0 => (col, cols),
            1 => (0, (col + 1).min(cols)),
            2 => (0, cols),
            _ => return,
        };
        if let Some(r) = self.active_rows_mut().get_mut(usize::from(row)) {
            if start < cols {
                r.clear_orphan_at(start);
            }
            if end > 0 && end <= cols {
                r.clear_orphan_at(end - 1);
            }
            for c in start..end {
                r.cells[c] = fill;
            }
            if mode == 2 || mode == 0 {
                r.wrapped = false;
            }
        }
        self.mark_row_dirty(row, start as u16, end as u16);
        self.last_written_cell = None;
    }

    pub(crate) fn erase_in_display(&mut self, mode: u16) {
        let row = self.cursor_row;
        let rows = self.rows;
        let cols = self.cols;
        let fill = self.blank_with_active_bg();

        match mode {
            0 => {
                self.erase_in_line(0);
                for r in (row + 1)..rows {
                    if let Some(line) = self.active_rows_mut().get_mut(usize::from(r)) {
                        line.clear_with(cols, fill);
                    }
                    self.mark_row_dirty(r, 0, cols);
                }
            }
            1 => {
                for r in 0..row {
                    if let Some(line) = self.active_rows_mut().get_mut(usize::from(r)) {
                        line.clear_with(cols, fill);
                    }
                    self.mark_row_dirty(r, 0, cols);
                }
                self.erase_in_line(1);
            }
            2 | 3 => {
                for r in 0..rows {
                    if let Some(line) = self.active_rows_mut().get_mut(usize::from(r)) {
                        line.clear_with(cols, fill);
                    }
                }
                if mode == 3 && !self.modes.alt_screen {
                    self.evicted_lines += self.scrollback.len() as u64;
                    self.scrollback.clear();
                    self.scrollback_bytes = 0;
                    self.prune_evicted_metadata();
                }
                self.mark_all_dirty();
            }
            _ => {}
        }
        self.last_written_cell = None;
    }

    pub(crate) fn erase_chars(&mut self, count: u16) {
        let row = self.cursor_row;
        let start = usize::from(self.cursor_col);
        let end = (start + usize::from(count)).min(usize::from(self.cols));
        let fill = self.blank_with_active_bg();
        if let Some(r) = self.active_rows_mut().get_mut(usize::from(row)) {
            if start < r.cells.len() {
                r.clear_orphan_at(start);
            }
            if end > 0 && end <= r.cells.len() {
                r.clear_orphan_at(end - 1);
            }
            for c in start..end {
                r.cells[c] = fill;
            }
        }
        self.mark_row_dirty(row, start as u16, end as u16);
        self.last_written_cell = None;
    }

    pub(crate) fn insert_chars(&mut self, count: u16) {
        let row = self.cursor_row;
        let col = usize::from(self.cursor_col);
        let cols = usize::from(self.cols);
        let n = usize::from(count).min(cols - col);
        if n == 0 {
            return;
        }
        let fill = self.blank_with_active_bg();
        if let Some(r) = self.active_rows_mut().get_mut(usize::from(row)) {
            // Se o cursor está na metade direita (`CONTINUATION`), limpa o par inteiro antes de deslocar.
            if r.cells
                .get(col)
                .is_some_and(|c| c.flags.contains(CellFlags::CONTINUATION))
            {
                r.clear_orphan_at(col);
                r.cells[col] = fill;
            }
            for _ in 0..n {
                r.cells.pop();
            }
            if let Some(last) = r.cells.last_mut()
                && last.flags.contains(CellFlags::WIDE)
            {
                *last = fill;
            }
            r.cells.splice(col..col, std::iter::repeat_n(fill, n));
        }
        self.mark_row_dirty(row, self.cursor_col, self.cols);
        self.last_written_cell = None;
    }

    pub(crate) fn delete_chars(&mut self, count: u16) {
        let row = self.cursor_row;
        let col = usize::from(self.cursor_col);
        let cols = usize::from(self.cols);
        let n = usize::from(count).min(cols - col);
        if n == 0 {
            return;
        }
        let fill = self.blank_with_active_bg();
        if let Some(r) = self.active_rows_mut().get_mut(usize::from(row)) {
            if r.cells
                .get(col)
                .is_some_and(|c| c.flags.contains(CellFlags::CONTINUATION))
            {
                r.clear_orphan_at(col);
            }
            if col + n < cols
                && r.cells
                    .get(col + n)
                    .is_some_and(|c| c.flags.contains(CellFlags::CONTINUATION))
            {
                r.cells[col + n] = fill;
            }
            r.cells.drain(col..col + n);
            r.cells.resize(cols, fill);
        }
        self.mark_row_dirty(row, self.cursor_col, self.cols);
        self.last_written_cell = None;
    }

    pub(crate) fn insert_lines(&mut self, count: u16) {
        if self.cursor_row < self.scroll_top || self.cursor_row >= self.scroll_bottom {
            return;
        }
        self.scroll_down_region(self.cursor_row, self.scroll_bottom, count);
    }

    pub(crate) fn delete_lines(&mut self, count: u16) {
        if self.cursor_row < self.scroll_top || self.cursor_row >= self.scroll_bottom {
            return;
        }
        self.scroll_up_region(self.cursor_row, self.scroll_bottom, count);
    }

    /// Redimensiona a grade aplicando **reflow** na tela primária + scrollback
    /// e recorte seguro na tela alternativa, preservando pares `WIDE`/`CONTINUATION`.
    pub fn resize(&mut self, new_cols: u16, new_rows: u16) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }

        // Redimensiona alt_rows sem reflow (padrão de emuladores de terminal).
        let alt_cursor = if self.modes.alt_screen {
            Some((self.cursor_col, self.cursor_row))
        } else {
            None
        };
        resize_alt_grid(&mut self.alt_rows, new_cols, new_rows);

        // Reflow da tela primária + scrollback.
        self.reflow_primary_and_scrollback(new_cols, new_rows);

        self.cols = new_cols;
        self.rows = new_rows;
        self.scroll_top = 0;
        self.scroll_bottom = new_rows;
        self.pending_wrap = false;
        self.last_written_cell = None;
        self.tab_stops = default_tab_stops(new_cols);

        if let Some((ac, ar)) = alt_cursor {
            self.cursor_col = ac.min(new_cols - 1);
            self.cursor_row = ar.min(new_rows - 1);
        }

        self.damage
            .resize(usize::from(new_rows), LineDamageBounds::CLEAN);
        self.mark_all_dirty();
    }

    fn reflow_primary_and_scrollback(&mut self, new_cols: u16, new_rows: u16) {
        let old_sb_len = self.scrollback.len();
        let old_primary_len = self.primary_rows.len();
        let total_old_rows = old_sb_len + old_primary_len;

        // Posição absoluta do cursor na lista combinada (scrollback + primary).
        let primary_cursor_row_abs = if self.modes.alt_screen {
            old_sb_len + usize::from(self.saved_primary.row.min(self.rows - 1))
        } else {
            old_sb_len + usize::from(self.cursor_row.min(self.rows - 1))
        };
        let primary_cursor_col = if self.modes.alt_screen {
            usize::from(self.saved_primary.col.min(self.cols - 1))
        } else {
            usize::from(self.cursor_col.min(self.cols - 1))
        };

        let mut old_rows: Vec<TermRow> = Vec::with_capacity(total_old_rows);
        old_rows.extend(self.scrollback.drain(..));
        old_rows.append(&mut self.primary_rows);
        self.scrollback_bytes = 0;

        // Descarta linhas completamente vazias no final da tela primária abaixo do cursor
        // para não gerar excesso de linhas em branco empurrando o conteúdo para o scrollback.
        let default_blank = ScreenCell::blank(PackedColor::DEFAULT, PackedColor::DEFAULT);
        let mut active_end = old_rows.len();
        while active_end > primary_cursor_row_abs + 1 {
            let last = &old_rows[active_end - 1];
            let all_default = !last.wrapped && last.cells.iter().all(|c| *c == default_blank);
            if all_default {
                active_end -= 1;
            } else {
                break;
            }
        }
        old_rows.truncate(active_end);

        let mut new_rows_all: Vec<TermRow> = Vec::with_capacity(old_rows.len());
        let mut tracked_cursor: Option<(usize, usize)> = None;

        let mut idx = 0usize;
        while idx < old_rows.len() {
            let group_start = idx;
            while idx + 1 < old_rows.len() && old_rows[idx].wrapped {
                idx += 1;
            }
            let group_end = idx + 1; // exclusivo

            // Monta linha lógica preservando grafemas (incluindo overflow) e localizando cursor.
            let mut logical_cells: Vec<(ScreenCell, Option<Vec<u8>>)> = Vec::new();
            let mut cursor_logical_idx: Option<usize> = None;

            for (r_idx, row) in old_rows
                .iter()
                .enumerate()
                .take(group_end)
                .skip(group_start)
            {
                let effective_len = if row.wrapped && row.wide_wrap_pad && !row.cells.is_empty() {
                    row.cells.len() - 1
                } else {
                    row.cells.len()
                };
                for (c_idx, cell) in row.cells[..effective_len].iter().enumerate() {
                    if r_idx == primary_cursor_row_abs && c_idx == primary_cursor_col {
                        cursor_logical_idx = Some(logical_cells.len());
                    }
                    if cell.flags.contains(CellFlags::CONTINUATION) {
                        continue;
                    }
                    let ov = if cell.is_overflow() {
                        let (off, len) = cell.overflow_range();
                        row.overflow.get(off..off + len).map(|s| s.to_vec())
                    } else {
                        None
                    };
                    logical_cells.push((*cell, ov));
                }
                if r_idx == primary_cursor_row_abs && primary_cursor_col >= effective_len {
                    // Cursor além do último caractere gravado da linha aparada.
                    let pad = primary_cursor_col - effective_len;
                    for _ in 0..pad {
                        logical_cells.push((default_blank, None));
                    }
                    cursor_logical_idx = Some(logical_cells.len());
                    logical_cells.push((default_blank, None));
                }
            }

            // Apara células padrão finais após o cursor (ou toda a linha lógica se sem cursor).
            let keep_min = cursor_logical_idx.map_or(0, |ci| ci + 1);
            while logical_cells.len() > keep_min
                && logical_cells
                    .last()
                    .is_some_and(|(c, ov)| *c == default_blank && ov.is_none())
            {
                logical_cells.pop();
            }

            // Re-embrulha para `new_cols`.
            let new_cols_usize = usize::from(new_cols);
            if logical_cells.is_empty() {
                let row_pos = new_rows_all.len();
                new_rows_all.push(TermRow::blank_with_cols(new_cols));
                if cursor_logical_idx.is_some() {
                    tracked_cursor = Some((row_pos, 0));
                }
            } else {
                let mut cur_row = TermRow {
                    cells: Vec::with_capacity(new_cols_usize),
                    overflow: Vec::new(),
                    wrapped: false,
                    wide_wrap_pad: false,
                };
                for (li, (mut cell, ov_opt)) in logical_cells.into_iter().enumerate() {
                    let is_wide = cell.flags.contains(CellFlags::WIDE) || cell.display_width == 2;
                    let width = if is_wide { 2usize } else { 1usize };

                    // Terminal com 1 coluna: não comporta caractere wide de 2 colunas.
                    if is_wide && new_cols_usize < 2 {
                        if cursor_logical_idx == Some(li) {
                            tracked_cursor = Some((new_rows_all.len(), 0));
                        }
                        if cur_row.cells.len() == new_cols_usize {
                            cur_row.wrapped = true;
                            new_rows_all.push(cur_row);
                            cur_row = TermRow {
                                cells: Vec::with_capacity(new_cols_usize),
                                overflow: Vec::new(),
                                wrapped: false,
                                wide_wrap_pad: false,
                            };
                        }
                        cur_row.cells.push(ScreenCell::blank(cell.fg, cell.bg));
                        continue;
                    }

                    if cur_row.cells.len() + width > new_cols_usize {
                        if cur_row.cells.len() < new_cols_usize {
                            cur_row.wide_wrap_pad = true;
                        }
                        cur_row.cells.resize(new_cols_usize, default_blank);
                        cur_row.wrapped = true;
                        new_rows_all.push(cur_row);
                        cur_row = TermRow {
                            cells: Vec::with_capacity(new_cols_usize),
                            overflow: Vec::new(),
                            wrapped: false,
                            wide_wrap_pad: false,
                        };
                    }

                    let col_pos = cur_row.cells.len();
                    if cursor_logical_idx == Some(li) {
                        tracked_cursor = Some((new_rows_all.len(), col_pos));
                    }

                    if let Some(ov_bytes) = ov_opt {
                        let (iu, il) = cur_row.store_bytes(&ov_bytes);
                        cell.inline_utf8 = iu;
                        cell.inline_len = il;
                    }
                    cur_row.cells.push(cell);
                    if width == 2 {
                        cur_row.cells.push(ScreenCell::continuation(
                            cell.fg, cell.bg, cell.ul, cell.flags,
                        ));
                    }
                }
                cur_row.cells.resize(new_cols_usize, default_blank);
                new_rows_all.push(cur_row);
            }

            idx = group_end;
        }

        // Garante ao menos `new_rows` linhas para a tela primária.
        while new_rows_all.len() < usize::from(new_rows) {
            new_rows_all.push(TermRow::blank_with_cols(new_cols));
        }

        let split = new_rows_all.len() - usize::from(new_rows);
        for mut sb_row in new_rows_all.drain(..split) {
            sb_row.trim_trailing_defaults();
            self.push_scrollback_row(sb_row);
        }
        self.primary_rows = new_rows_all;

        let (c_row, c_col) = if let Some((abs_r, c)) = tracked_cursor {
            let rel_r = abs_r.saturating_sub(split).min(usize::from(new_rows - 1));
            (rel_r as u16, c.min(usize::from(new_cols - 1)) as u16)
        } else {
            (0, 0)
        };

        if self.modes.alt_screen {
            self.saved_primary.row = c_row;
            self.saved_primary.col = c_col;
        } else {
            self.cursor_row = c_row;
            self.cursor_col = c_col;
        }
    }
}

fn resize_alt_grid(alt_rows: &mut Vec<TermRow>, new_cols: u16, new_rows: u16) {
    let cols_u = usize::from(new_cols);
    let rows_u = usize::from(new_rows);
    for row in alt_rows.iter_mut() {
        if row.cells.len() > cols_u {
            // Se `cols_u` for `CONTINUATION`, limpa o `WIDE` em `cols_u - 1` antes de truncar.
            row.clear_orphan_at(cols_u);
            row.cells.truncate(cols_u);
        } else {
            row.cells.resize(cols_u, ScreenCell::default());
        }
        row.wrapped = false;
        row.wide_wrap_pad = false;
    }
    while alt_rows.len() < rows_u {
        alt_rows.push(TermRow::blank_with_cols(new_cols));
    }
    alt_rows.truncate(rows_u);
}

fn default_tab_stops(cols: u16) -> Vec<bool> {
    (0..cols).map(|c| c > 0 && c % 8 == 0).collect()
}

/// Valida e extrai o diretório de trabalho de uma URI `OSC 7` (`file://host/path`).
///
/// Aceita exclusivamente o esquema `file://` com host vazio, `"localhost"` ou
/// igual a `local_hostname` (case-insensitive), ignorando sessões SSH remotas.
#[must_use]
pub fn validate_osc7_cwd(uri: &str, local_hostname: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &trimmed[7..];
    let slash_idx = rest.find('/')?;
    let host = &rest[..slash_idx];
    let raw_path = &rest[slash_idx..];

    let host_ok = host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || (!local_hostname.is_empty() && host.eq_ignore_ascii_case(local_hostname));
    if !host_ok {
        return None;
    }

    let decoded = percent_decode_path(raw_path)?;
    #[cfg(windows)]
    {
        let bytes = decoded.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return Some(decoded[1..].to_owned());
        }
    }
    Some(decoded)
}

/// Valida uma URI `OSC 8` contra a allowlist estrita (`http`, `https`, `mailto`).
#[must_use]
pub fn validate_osc8_uri(uri: &str) -> Option<&str> {
    let trimmed = uri.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b < 0x20 || b == 0x7F || b.is_ascii_whitespace())
    {
        return None;
    }
    let colon = trimmed.find(':')?;
    let scheme = &trimmed[..colon];
    let after = &trimmed[colon + 1..];

    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        let host_part = after.strip_prefix("//")?;
        if host_part.is_empty() || host_part.starts_with('/') {
            return None;
        }
        return Some(trimmed);
    }
    if scheme.eq_ignore_ascii_case("mailto") {
        if after.is_empty() {
            return None;
        }
        return Some(trimmed);
    }
    None
}

fn percent_decode_path(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            let byte = (hi << 4) | lo;
            if byte == 0 || byte < 0x20 || byte == 0x7F {
                return None;
            }
            out.push(byte);
            i += 3;
        } else {
            if bytes[i] == 0 || bytes[i] < 0x20 || bytes[i] == 0x7F {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[inline]
const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn detect_local_hostname() -> String {
    #[cfg(windows)]
    {
        if let Ok(name) = std::env::var("COMPUTERNAME")
            && !name.is_empty()
        {
            return name;
        }
    }
    if let Ok(name) = std::env::var("HOSTNAME")
        && !name.is_empty()
    {
        return name;
    }
    #[cfg(unix)]
    {
        if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    String::new()
}
