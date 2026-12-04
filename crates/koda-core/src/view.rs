//! Estado de visualização independente ([`View`]) sobre um [`Document`].
//!
//! Múltiplas [`View`]s podem apontar para o mesmo [`DocumentId`] (ex.: painéis
//! divididos em BSP), mantendo cada uma seu próprio [`SelectionSet`] multi-cursor,
//! [`DisplayMap`], [`Viewport2D`] reutilizável, deslocamento 2D (`scroll_x`,
//! [`VerticalScroll`]), [`WrapMode`] e composição IME (`ime_preedit`).

use std::io;

use compact_str::CompactString;
use koda_text::{
    Assoc, ChangeSet, DisplayMap, DisplayPoint, FoldSnapshot, MarkTree, SelectionSet,
    SharedInlayLabels, TextBuffer, TextEditEvent, TextMeasurer, Viewport2D, ViewportSpec, WrapMode,
};

use crate::arena::{DocumentId, ViewId};
use crate::document::Document;
use crate::syntax::ViewportHighlightCache;

/// Estado provisório de composição IME: `(texto_preedit, sub_selecao_opcional_em_bytes)`.
pub type ImePreedit = (CompactString, Option<(usize, usize)>);

/// Margem horizontal extra (em células nominais) para suavizar rolagem lateral.
const HORIZONTAL_OVERSCAN_CELLS: f32 = 4.0;

/// Posição vertical exata sem perda de precisão até `2^64` linhas.
///
/// Unifica o modelo de rolagem entre o frontend GUI (subpixel em `[0.0, line_height_px)`)
/// e o futuro frontend TUI (`line_height_px = 1.0`, `subpixel_offset_px = 0.0`).
///
/// Invariante: `0.0 <= subpixel_offset_px < line_height_px`.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct VerticalScroll {
    /// Linha visual de topo (display row 0-based; compatível 1:1 com TUI).
    pub anchor_row: u64,
    /// Deslocamento sub-linha em pixels no intervalo `[0.0, line_height_px)`.
    pub subpixel_offset_px: f32,
}

impl VerticalScroll {
    /// Posição inicial no topo absoluto do documento (`linha 0`, `0.0 px`).
    pub const ZERO: Self = Self {
        anchor_row: 0,
        subpixel_offset_px: 0.0,
    };

    /// Constrói uma posição exatamente alinhada ao topo de `anchor_row`.
    #[inline]
    #[must_use]
    pub const fn at_row(anchor_row: u64) -> Self {
        Self {
            anchor_row,
            subpixel_offset_px: 0.0,
        }
    }

    /// Converte um deslocamento absoluto não-negativo em `f64` para [`VerticalScroll`].
    #[inline]
    #[must_use]
    pub fn from_pixels_f64(pixels: f64, line_height_px: f32) -> Self {
        if !pixels.is_finite() || pixels <= 0.0 {
            return Self::ZERO;
        }
        let lh_f32 = sanitize_line_height(line_height_px);
        let lh = f64::from(lh_f32);
        let (row_delta, sub) = decompose_subpixel(pixels, lh, lh_f32);
        Self {
            anchor_row: row_delta.max(0) as u64,
            subpixel_offset_px: sub,
        }
    }

    /// Posição em pixels absolutos em `f64` (usada apenas para razões de scrollbar
    /// onde 53 bits de mantissa garantem exatidão até `~9e15`).
    #[inline]
    #[must_use]
    pub fn total_pixels_f64(&self, line_height_px: f32) -> f64 {
        let lh_f32 = sanitize_line_height(line_height_px);
        let sub = sanitize_subpixel(self.subpixel_offset_px, lh_f32);
        (self.anchor_row as f64) * f64::from(lh_f32) + f64::from(sub)
    }

    /// Deslocamento relativo em pixels do topo de `row` em relação ao topo atual da viewport.
    ///
    /// Calcula primeiro a diferença inteira `row - anchor_row` para eliminar qualquer
    /// perda de precisão ou cancelamento catastrófico em arquivos com dezenas de milhões de linhas.
    #[inline]
    #[must_use]
    pub fn row_top_offset_px(&self, row: u64, line_height_px: f32) -> f32 {
        let lh_f32 = sanitize_line_height(line_height_px);
        let sub = sanitize_subpixel(self.subpixel_offset_px, lh_f32);
        let delta_rows = (row as i128) - (self.anchor_row as i128);
        ((delta_rows as f64) * f64::from(lh_f32) - f64::from(sub)) as f32
    }

    /// Avança o scroll vertical por `dy` pixels em `f64` sem cancelamento catastrófico,
    /// retornando o deslocamento efetivamente aplicado em pixels.
    ///
    /// - Proteção Tier 2: quando `!is_fully_indexed` e `anchor_row` já estiver além
    ///   do `total_display_lines` parcial conhecido, não faz clamp destrutivo para baixo.
    /// - Zera `subpixel_offset_px = 0.0` ao atingir exatamente `0` (por baixo) ou `max_row`.
    pub fn scroll_by_pixels(
        &mut self,
        dy: f64,
        line_height_px: f32,
        total_display_lines: u32,
        is_fully_indexed: bool,
    ) -> f64 {
        let lh_f32 = sanitize_line_height(line_height_px);
        let lh = f64::from(lh_f32);
        let old_anchor = self.anchor_row;
        let old_sub = sanitize_subpixel(self.subpixel_offset_px, lh_f32);
        if !dy.is_finite() {
            self.subpixel_offset_px = old_sub;
            return 0.0;
        }

        let old_sub_f64 = f64::from(old_sub);
        let total_sub = old_sub_f64 + dy;
        let (row_delta, next_sub) = decompose_subpixel(total_sub, lh, lh_f32);

        let max_row = u64::from(total_display_lines.saturating_sub(1));
        let enforce_upper_bound = is_fully_indexed || old_anchor <= max_row;

        if row_delta < 0 && row_delta.unsigned_abs() > old_anchor {
            self.anchor_row = 0;
            self.subpixel_offset_px = 0.0;
        } else {
            let next_anchor = if row_delta < 0 {
                old_anchor - row_delta.unsigned_abs()
            } else {
                old_anchor.saturating_add(row_delta as u64)
            };
            if enforce_upper_bound && next_anchor >= max_row {
                self.anchor_row = max_row;
                self.subpixel_offset_px = 0.0;
            } else {
                self.anchor_row = next_anchor;
                self.subpixel_offset_px = next_sub;
            }
        }

        let row_diff = (self.anchor_row as i128) - (old_anchor as i128);
        (row_diff as f64) * lh + (f64::from(self.subpixel_offset_px) - old_sub_f64)
    }

    /// Avança o scroll vertical por `dy` pixels aplicando limite superior explícito `max_scroll`
    /// (útil para listas como a sidebar onde o limite é `content_h - viewport_h`), retornando
    /// o deslocamento efetivamente aplicado em pixels.
    pub fn scroll_by_pixels_bounded(
        &mut self,
        dy: f64,
        line_height_px: f32,
        max_scroll: Self,
    ) -> f64 {
        let lh_f32 = sanitize_line_height(line_height_px);
        let lh = f64::from(lh_f32);
        let old_anchor = self.anchor_row;
        let old_sub = sanitize_subpixel(self.subpixel_offset_px, lh_f32);
        if !dy.is_finite() {
            self.subpixel_offset_px = old_sub;
            return 0.0;
        }

        let old_sub_f64 = f64::from(old_sub);
        let (row_delta, next_sub) = decompose_subpixel(old_sub_f64 + dy, lh, lh_f32);

        if row_delta < 0 && row_delta.unsigned_abs() > old_anchor {
            self.anchor_row = 0;
            self.subpixel_offset_px = 0.0;
        } else {
            self.anchor_row = if row_delta < 0 {
                old_anchor - row_delta.unsigned_abs()
            } else {
                old_anchor.saturating_add(row_delta as u64)
            };
            self.subpixel_offset_px = next_sub;
            self.clamp_to_max(max_scroll, lh_f32);
        }

        let row_diff = (self.anchor_row as i128) - (old_anchor as i128);
        (row_diff as f64) * lh + (f64::from(self.subpixel_offset_px) - old_sub_f64)
    }

    /// Garante a invariante `0.0 <= subpixel_offset_px < line_height_px` e, quando
    /// `is_fully_indexed == true`, limita `anchor_row` a `max_row = total_display_lines - 1`.
    pub fn clamp_to_document(
        &mut self,
        line_height_px: f32,
        total_display_lines: u32,
        is_fully_indexed: bool,
    ) {
        let lh_f32 = sanitize_line_height(line_height_px);
        self.subpixel_offset_px = sanitize_subpixel(self.subpixel_offset_px, lh_f32);
        if !is_fully_indexed {
            return;
        }
        let max_row = u64::from(total_display_lines.saturating_sub(1));
        if self.anchor_row >= max_row {
            self.anchor_row = max_row;
            self.subpixel_offset_px = 0.0;
        }
    }

    /// Limita esta posição ao teto explícito `max_scroll` preservando o invariante subpixel.
    pub fn clamp_to_max(&mut self, max_scroll: Self, line_height_px: f32) {
        let lh_f32 = sanitize_line_height(line_height_px);
        let max_sub = sanitize_subpixel(max_scroll.subpixel_offset_px, lh_f32);
        self.subpixel_offset_px = sanitize_subpixel(self.subpixel_offset_px, lh_f32);
        if self.anchor_row > max_scroll.anchor_row
            || (self.anchor_row == max_scroll.anchor_row && self.subpixel_offset_px > max_sub)
        {
            self.anchor_row = max_scroll.anchor_row;
            self.subpixel_offset_px = max_sub;
        }
    }

    /// Fração normalizada `[0.0, 1.0]` desta posição sobre `total_display_lines` em `f64`.
    #[inline]
    #[must_use]
    pub fn fraction(&self, line_height_px: f32, total_display_lines: u32) -> f64 {
        let max_row = u64::from(total_display_lines.saturating_sub(1));
        if max_row == 0 {
            return 0.0;
        }
        let lh_f32 = sanitize_line_height(line_height_px);
        let sub = sanitize_subpixel(self.subpixel_offset_px, lh_f32);
        let pos_rows = (self.anchor_row as f64) + f64::from(sub) / f64::from(lh_f32);
        (pos_rows / (max_row as f64)).clamp(0.0, 1.0)
    }

    /// Converte uma fração normalizada `[0.0, 1.0]` em `f64` para [`VerticalScroll`] exato.
    #[inline]
    #[must_use]
    pub fn from_fraction(fraction: f64, line_height_px: f32, total_display_lines: u32) -> Self {
        let max_row = u64::from(total_display_lines.saturating_sub(1));
        if max_row == 0 || !fraction.is_finite() {
            return Self::ZERO;
        }
        let frac = fraction.clamp(0.0, 1.0);
        if frac <= 0.0 {
            return Self::ZERO;
        }
        if frac >= 1.0 {
            return Self::at_row(max_row);
        }
        let lh_f32 = sanitize_line_height(line_height_px);
        let lh = f64::from(lh_f32);
        let pos_rows = frac * (max_row as f64);
        let mut anchor_row = pos_rows.floor() as u64;
        let mut sub = ((pos_rows - (anchor_row as f64)) * lh) as f32;
        if !sub.is_finite() || sub < 0.0 {
            sub = 0.0;
        } else if sub >= lh_f32 {
            anchor_row = anchor_row.saturating_add(1);
            sub = 0.0;
        }
        if anchor_row >= max_row {
            Self::at_row(max_row)
        } else {
            Self {
                anchor_row,
                subpixel_offset_px: sub,
            }
        }
    }

    /// Ajusta a posição vertical para manter `row` inteiramente visível em `view_height_px`,
    /// operando exclusivamente sobre diferenças inteiras relativas.
    pub fn ensure_row_visible(&mut self, row: u64, view_height_px: f32, line_height_px: f32) {
        if !view_height_px.is_finite() || view_height_px <= 0.0 {
            return;
        }
        let lh_f32 = sanitize_line_height(line_height_px);
        let lh = f64::from(lh_f32);
        let vh = f64::from(view_height_px);
        let cur_sub = f64::from(sanitize_subpixel(self.subpixel_offset_px, lh_f32));

        let delta_rows = (row as i128) - (self.anchor_row as i128);
        let rel_top = (delta_rows as f64) * lh - cur_sub;
        let rel_bottom = rel_top + lh;

        if rel_top < 0.0 {
            self.anchor_row = row;
            self.subpixel_offset_px = 0.0;
        } else if rel_bottom > vh {
            if vh <= lh {
                self.anchor_row = row;
                self.subpixel_offset_px = 0.0;
                return;
            }
            let (row_delta, sub) = decompose_subpixel(-(vh - lh), lh, lh_f32);
            if row_delta < 0 && row_delta.unsigned_abs() > row {
                *self = Self::ZERO;
            } else {
                self.anchor_row = if row_delta < 0 {
                    row - row_delta.unsigned_abs()
                } else {
                    row.saturating_add(row_delta as u64)
                };
                self.subpixel_offset_px = sub;
            }
        }
    }
}

/// Visualização independente de um [`Document`] em um painel do workspace.
#[derive(Debug)]
pub struct View {
    id: ViewId,
    doc_id: DocumentId,
    /// Conjunto multi-cursor normalizado desta visualização.
    pub selections: SelectionSet,
    display_map: DisplayMap,
    viewport: Viewport2D,
    /// Deslocamento horizontal em unidades do [`TextMeasurer`] (pixels).
    pub scroll_x: f32,
    /// Posição vertical exata (linha âncora `u64` + deslocamento subpixel `f32`).
    pub scroll: VerticalScroll,
    /// Primeira sublinha visual dentro da linha lógica de topo (relevante em soft-wrap).
    pub first_subrow: u32,
    /// Modo de quebra de linha ativo nesta view.
    wrap_mode: WrapMode,
    /// Estado de composição IME ativa nesta view (`(texto, cursor_bytes)`).
    pub ime_preedit: Option<(CompactString, Option<(usize, usize)>)>,
    /// Coluna horizontal alvo preservada durante navegação vertical (`MoveUp`/`MoveDown`).
    pub preferred_x: Option<f32>,
    /// Última dimensão conhecida `(largura, altura)` da área de texto em pixels.
    last_text_area_px: (f32, f32),
    /// Cache efêmero (~15 KiB) de spans sintáticos recortados ao viewport desta view.
    syntax_cache: ViewportHighlightCache,
    /// Âncora provisória por byte offset usada enquanto um documento Tier 2 ainda
    /// não terminou a indexação (`(byte_offset, estimated_row, align_bottom)`).
    unindexed_byte_anchor: Option<(koda_text::ByteOffset, u32, bool)>,
}

impl View {
    /// Cria uma nova [`View`] posicionada no início de `doc`.
    pub fn new(id: ViewId, doc: &Document) -> Self {
        Self {
            id,
            doc_id: doc.id(),
            selections: SelectionSet::default(),
            display_map: DisplayMap::new(doc.buffer()),
            viewport: Viewport2D::default(),
            scroll_x: 0.0,
            scroll: VerticalScroll::ZERO,
            first_subrow: 0,
            wrap_mode: WrapMode::None,
            ime_preedit: None,
            preferred_x: None,
            last_text_area_px: (800.0, 600.0),
            syntax_cache: ViewportHighlightCache::default(),
            unindexed_byte_anchor: None,
        }
    }

    /// Identificador geracional desta view.
    #[inline]
    pub const fn id(&self) -> ViewId {
        self.id
    }

    /// Identificador do [`Document`] exibido por esta view.
    #[inline]
    pub const fn doc_id(&self) -> DocumentId {
        self.doc_id
    }

    /// Referência somente-leitura ao [`DisplayMap`] desta view.
    #[inline]
    pub const fn display_map(&self) -> &DisplayMap {
        &self.display_map
    }

    /// Referência mutável ao [`DisplayMap`] desta view.
    #[inline]
    pub fn display_map_mut(&mut self) -> &mut DisplayMap {
        &mut self.display_map
    }

    /// Referência ao último [`Viewport2D`] projetado por esta view.
    #[inline]
    pub const fn viewport(&self) -> &Viewport2D {
        &self.viewport
    }

    /// Modo de quebra de linha configurado nesta view.
    #[inline]
    pub const fn wrap_mode(&self) -> WrapMode {
        self.wrap_mode
    }

    /// Altera o [`WrapMode`] desta view e atualiza o [`DisplayMap`].
    pub fn set_wrap_mode(&mut self, mode: WrapMode) {
        self.wrap_mode = mode;
        self.display_map.set_wrap_mode(mode);
        if matches!(mode, WrapMode::None) {
            self.first_subrow = 0;
        }
    }

    /// Configura a largura de tabulação do [`DisplayMap`] desta view.
    #[inline]
    pub fn set_tab_size(&mut self, tab_size: u8) {
        self.display_map.set_tab_size(tab_size);
    }

    /// Última dimensão conhecida da área de texto `(largura_px, altura_px)`.
    #[inline]
    pub const fn last_text_area_px(&self) -> (f32, f32) {
        self.last_text_area_px
    }

    /// Referência ao cache efêmero de spans sintáticos desta view.
    #[inline]
    pub const fn syntax_cache(&self) -> &ViewportHighlightCache {
        &self.syntax_cache
    }

    /// Referência mutável ao cache efêmero de spans sintáticos desta view.
    #[inline]
    pub fn syntax_cache_mut(&mut self) -> &mut ViewportHighlightCache {
        &mut self.syntax_cache
    }

    /// Sincroniza a camada opcional [`koda_text::InlayMap`] desta view em $O(1)$ (`Arc` clone).
    #[inline]
    pub fn sync_inlays(
        &mut self,
        marks: MarkTree,
        labels: SharedInlayLabels,
        max_bytes: usize,
        max_line_bytes: usize,
    ) {
        let enabled = !labels.is_empty();
        let inlay_map = self.display_map.inlay_map_mut();
        inlay_map.set_limits(max_bytes, max_line_bytes);
        inlay_map.sync_inlays(marks, labels);
        inlay_map.set_enabled(enabled);
    }

    /// Atualiza apenas o snapshot da [`MarkTree`] na camada [`koda_text::InlayMap`] após edições.
    #[inline]
    pub fn sync_inlay_marks(&mut self, marks: MarkTree) {
        self.display_map.inlay_map_mut().sync_marks(marks);
    }

    /// Sincroniza a camada [`koda_text::FoldMap`] desta view em $O(1)$ (`Arc` clone).
    #[inline]
    pub fn sync_folds(&mut self, snapshot: FoldSnapshot) {
        self.display_map.fold_map_mut().sync_snapshot(snapshot);
    }

    /// Quantidade total de linhas visuais após aplicação do [`koda_text::FoldMap`] em $O(1)$.
    #[inline]
    pub fn display_line_count(&self) -> u32 {
        self.display_map.display_line_count()
    }

    /// Sincroniza o [`DisplayMap`] desta view em `O(1)` (`Arc` clone) com
    /// invalidação incremental do cache de wrap e deslocamento otimista dos
    /// spans sintáticos em cache (**Camada 5**).
    #[inline]
    pub fn sync_snapshot(&mut self, buffer: &TextBuffer, events: &[TextEditEvent]) {
        self.display_map.sync_snapshot(buffer, events);
        self.syntax_cache.apply_edits_optimistic(events);
    }

    /// Atualiza o snapshot do [`DisplayMap`] em `O(1)` após avanço incremental do
    /// indexador Tier 2, preservando `WrapMap`, `syntax_cache`, seleções e dobras.
    ///
    /// Quando a indexação termina (`buffer.is_fully_indexed()`), converte qualquer
    /// âncora provisória por byte offset (`unindexed_byte_anchor`) para sua linha
    /// exata em $O(\log N)$ sem salto brusco de viewport.
    pub fn refresh_indexing_snapshot(&mut self, buffer: &TextBuffer) {
        self.display_map.sync_snapshot(buffer, &[]);
        if buffer.is_fully_indexed()
            && let Some((anchor_byte, _, align_bottom)) = self.unindexed_byte_anchor.take()
            && let Ok(pt) = buffer.try_byte_to_point(anchor_byte)
        {
            if align_bottom {
                let (_, view_h) = self.last_text_area_px;
                let lh = sanitize_line_height(20.0);
                let visible_rows = if view_h > 0.0 {
                    (view_h / lh).floor().max(1.0) as u64
                } else {
                    1
                };
                let top_row = u64::from(pt.row).saturating_sub(visible_rows.saturating_sub(1));
                self.scroll = VerticalScroll::at_row(top_row);
            } else {
                self.scroll = VerticalScroll::at_row(u64::from(pt.row));
            }
        }
    }

    /// Define ou limpa a âncora provisória por byte offset usada durante indexação
    /// parcial Tier 2 (ex.: `Ctrl+End` ou arraste de scrollbar antes da indexação concluir).
    #[inline]
    pub fn set_unindexed_byte_anchor(
        &mut self,
        anchor: Option<(koda_text::ByteOffset, u32, bool)>,
    ) {
        self.unindexed_byte_anchor = anchor;
    }

    /// Reinicia o snapshot do [`DisplayMap`] (ex.: após reload completo do disco).
    #[inline]
    pub fn reset_snapshot(&mut self, buffer: &TextBuffer) {
        self.display_map.reset_snapshot(buffer);
        self.syntax_cache.clear();
        self.unindexed_byte_anchor = None;
    }

    /// Aplica *clamp* seguro do scroll vertical após reload completo de documento,
    /// preservando a posição atual dentro do novo limite quando possível.
    #[inline]
    pub fn clamp_scroll_after_reload(&mut self, line_height_px: f32) {
        let total_lines = self.display_map.display_line_count();
        let is_fully_indexed = self.display_map.snapshot().buffer().is_fully_indexed();
        if is_fully_indexed {
            self.unindexed_byte_anchor = None;
        }
        self.scroll
            .clamp_to_document(line_height_px, total_lines, is_fully_indexed);
    }

    /// Projeta o [`SelectionSet`] desta view através de `changes` quando outra
    /// view editou o mesmo documento.
    pub fn transform_selections_for_external_edit(
        &mut self,
        changes: &ChangeSet,
        buffer: &TextBuffer,
    ) {
        let transformed = self.selections.transform(changes, Assoc::After);
        if transformed.validate_for_buffer(buffer).is_ok() {
            self.selections = transformed;
        } else {
            self.clamp_selections_to_buffer(buffer);
        }
    }

    /// Garante que todos os cursores desta view estejam dentro dos limites e em
    /// fronteiras UTF-8 válidas de `buffer`.
    pub fn clamp_selections_to_buffer(&mut self, buffer: &TextBuffer) {
        let max_len = buffer.len();
        let mut clamped = Vec::with_capacity(self.selections.len());
        for &r in self.selections.ranges() {
            let anchor = buffer
                .try_floor_char_boundary(koda_text::ByteOffset(r.anchor.0.min(max_len)))
                .unwrap_or(koda_text::ByteOffset::ZERO);
            let head = buffer
                .try_floor_char_boundary(koda_text::ByteOffset(r.head.0.min(max_len)))
                .unwrap_or(koda_text::ByteOffset::ZERO);
            clamped.push(koda_text::SelectionRange::new(anchor, head));
        }
        if let Ok(sel) = SelectionSet::new(clamped, self.selections.primary_idx()) {
            self.selections = sel;
        } else {
            self.selections = SelectionSet::default();
        }
    }

    /// Rola verticalmente por `delta_lines` (positivo desce no documento),
    /// retornando o deslocamento vertical efetivamente aplicado em pixels.
    pub fn scroll_by_lines(
        &mut self,
        delta_lines: f32,
        line_height_px: f32,
        total_lines: u32,
        is_fully_indexed: bool,
    ) -> f64 {
        let lh = sanitize_line_height(line_height_px);
        let (_, applied_dy) = self.scroll_by_pixels(
            0.0,
            f64::from(delta_lines) * f64::from(lh),
            lh,
            total_lines,
            is_fully_indexed,
        );
        applied_dy
    }

    /// Rola horizontal e verticalmente em pixels, aplicando limites seguros e
    /// retornando o deslocamento `(applied_dx, applied_dy)` efetivamente aplicado.
    pub fn scroll_by_pixels(
        &mut self,
        dx: f32,
        dy: f64,
        line_height_px: f32,
        total_lines: u32,
        is_fully_indexed: bool,
    ) -> (f32, f64) {
        let lh = sanitize_line_height(line_height_px);
        let applied_dx = if dx.is_finite() {
            if matches!(self.wrap_mode, WrapMode::None) {
                let prev_x = self.scroll_x;
                self.scroll_x = (self.scroll_x + dx).max(0.0);
                self.scroll_x - prev_x
            } else {
                self.scroll_x = 0.0;
                0.0
            }
        } else {
            0.0
        };
        let applied_dy = self
            .scroll
            .scroll_by_pixels(dy, lh, total_lines, is_fully_indexed);
        if is_fully_indexed || self.scroll.anchor_row < u64::from(total_lines) {
            self.unindexed_byte_anchor = None;
        }
        (applied_dx, applied_dy)
    }

    /// Ajusta `scroll_x` e [`Self::scroll`] para manter o cursor primário visível na
    /// área de texto atual, em `O(log N + W_viewport)`.
    ///
    /// Em arquivos Tier 2 ainda em indexação, evita leitura síncrona do arquivo
    /// inteiro posicionando a view por estimativa proporcional de byte offset.
    pub fn ensure_primary_cursor_visible(
        &mut self,
        line_height_px: f32,
        measurer: &dyn TextMeasurer,
    ) {
        let lh = sanitize_line_height(line_height_px);
        let (view_w, view_h) = self.last_text_area_px;
        if view_w <= 0.0 || view_h <= 0.0 {
            return;
        }

        let primary_head = self.selections.primary().head;
        let is_unindexed_target = {
            let buf = self.display_map.snapshot().buffer();
            !buf.is_fully_indexed()
                && buf
                    .try_byte_to_point_if_indexed(primary_head)
                    .ok()
                    .flatten()
                    .is_none()
        };

        let Ok(dp) = self
            .display_map
            .buffer_to_display_nonblocking(primary_head, &measurer)
        else {
            return;
        };

        if is_unindexed_target {
            self.unindexed_byte_anchor = Some((primary_head, dp.logical_row, true));
        } else {
            self.unindexed_byte_anchor = None;
        }

        // Ajuste vertical usando diferença inteira relativa `(dp.logical_row - anchor_row)`.
        self.scroll
            .ensure_row_visible(u64::from(dp.logical_row), view_h, lh);

        // Ajuste horizontal apenas no modo sem soft-wrap.
        if matches!(self.wrap_mode, WrapMode::None) {
            let margin = measurer.nominal_cell_width().max(1.0) * 2.0;
            if dp.x < self.scroll_x {
                self.scroll_x = (dp.x - margin).max(0.0);
            } else if dp.x + margin > self.scroll_x + view_w {
                self.scroll_x = (dp.x + margin - view_w).max(0.0);
            }
        } else {
            self.scroll_x = 0.0;
        }
    }

    /// Projeta o [`Viewport2D`] estritamente limitado à área `text_area_px`,
    /// reutilizando `self.viewport` para evitar alocações em cache quente.
    pub fn project_viewport(
        &mut self,
        text_area_px: (f32, f32),
        line_height_px: f32,
        measurer: &dyn TextMeasurer,
    ) -> io::Result<(&Viewport2D, f32)> {
        let lh = sanitize_line_height(line_height_px);
        let width = text_area_px.0.max(0.0);
        let height = text_area_px.1.max(0.0);
        self.last_text_area_px = (width, height);

        let total_lines = self.display_map.display_line_count();
        let is_fully_indexed = self.display_map.snapshot().buffer().is_fully_indexed();
        if is_fully_indexed {
            self.unindexed_byte_anchor = None;
        }
        self.scroll
            .clamp_to_document(lh, total_lines, is_fully_indexed);

        let first_row = self.scroll.anchor_row.min(u64::from(u32::MAX)) as u32;
        let subpixel_y = self.scroll.subpixel_offset_px;
        let visible_rows = if height <= 0.0 {
            0
        } else {
            ((height / lh).ceil() as u32).saturating_add(1)
        };

        let overscan = measurer.nominal_cell_width().max(1.0) * HORIZONTAL_OVERSCAN_CELLS;
        let spec = ViewportSpec {
            first_row,
            first_subrow: if matches!(self.wrap_mode, WrapMode::None) {
                0
            } else {
                self.first_subrow
            },
            visible_rows,
            scroll_x: if matches!(self.wrap_mode, WrapMode::None) {
                self.scroll_x
            } else {
                0.0
            },
            viewport_width: width,
            horizontal_overscan: overscan,
        };

        if !is_fully_indexed
            && let Some((anchor_byte, anchor_est_row, align_bottom)) = self.unindexed_byte_anchor
        {
            self.display_map.viewport_around_byte_into(
                anchor_byte,
                anchor_est_row,
                align_bottom,
                spec,
                &measurer,
                &mut self.viewport,
            )?;
            return Ok((&self.viewport, 0.0));
        }

        self.display_map
            .viewport_into(spec, &measurer, &mut self.viewport)?;
        Ok((&self.viewport, subpixel_y))
    }

    /// Converte uma posição canônica do buffer para [`DisplayPoint`] visual usando
    /// o [`DisplayMap`] desta view.
    #[inline]
    pub fn buffer_to_display(
        &mut self,
        offset: koda_text::ByteOffset,
        measurer: &dyn TextMeasurer,
    ) -> io::Result<DisplayPoint> {
        self.display_map.buffer_to_display(offset, &measurer)
    }

    /// Converte `offset` para [`DisplayPoint`] de forma estritamente não-bloqueante
    /// (estimativa proporcional em regiões Tier 2 ainda não indexadas).
    #[inline]
    pub fn buffer_to_display_nonblocking(
        &mut self,
        offset: koda_text::ByteOffset,
        measurer: &dyn TextMeasurer,
    ) -> io::Result<DisplayPoint> {
        self.display_map
            .buffer_to_display_nonblocking(offset, &measurer)
    }

    /// Converte um [`DisplayPoint`] visual de volta para [`koda_text::ByteOffset`].
    #[inline]
    pub fn display_to_buffer(
        &mut self,
        point: DisplayPoint,
        measurer: &dyn TextMeasurer,
    ) -> io::Result<koda_text::ByteOffset> {
        self.display_map.display_to_buffer(point, &measurer)
    }
}

#[inline]
fn sanitize_line_height(line_height_px: f32) -> f32 {
    if line_height_px.is_finite() && line_height_px > 0.0 {
        line_height_px
    } else {
        20.0
    }
}

#[inline]
fn sanitize_subpixel(subpixel_offset_px: f32, lh_f32: f32) -> f32 {
    if subpixel_offset_px.is_finite() && subpixel_offset_px > 0.0 && subpixel_offset_px < lh_f32 {
        subpixel_offset_px
    } else {
        0.0
    }
}

#[inline]
fn decompose_subpixel(total_sub: f64, lh: f64, lh_f32: f32) -> (i64, f32) {
    let mut row_delta = total_sub.div_euclid(lh) as i64;
    let mut next_sub = total_sub.rem_euclid(lh) as f32;
    if !next_sub.is_finite() || next_sub < 0.0 {
        next_sub = 0.0;
    } else if next_sub >= lh_f32 {
        // Caso de borda IEEE 754: `rem_euclid` de valor negativo minúsculo (ex.: `-1e-12`)
        // pode arredondar para `lh_f32` na conversão para `f32`, equivalendo a `row_delta + 1`.
        row_delta = row_delta.saturating_add(1);
        next_sub = 0.0;
    }
    (row_delta, next_sub)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_scroll_lossless_increments_at_extreme_rows_1x_and_2x_hidpi() {
        const TEST_ROWS: [u64; 5] = [838_861, 6_710_887, 13_421_773, 16_777_216, 30_000_000];
        const LINE_HEIGHTS: [f32; 2] = [20.0, 40.0]; // 1x e 2x HiDPI
        const DELTAS: [f64; 4] = [1.0, 6.96, 8.36, 15.55]; // PixelDelta, 144Hz, 120Hz, 60Hz
        const TOTAL_LINES: u32 = 40_000_000;
        const REPEAT_STEPS: usize = 200;

        for &lh in &LINE_HEIGHTS {
            let lh_f64 = f64::from(lh);
            for &start_row in &TEST_ROWS {
                for &dy in &DELTAS {
                    // 1. Passo unitário: avança sem qualquer perda de precisão ou congelamento.
                    let mut single = VerticalScroll::at_row(start_row);
                    let applied = single.scroll_by_pixels(dy, lh, TOTAL_LINES, true);
                    assert!(
                        (applied - dy).abs() < 1e-4,
                        "single step lost precision at row={start_row}, lh={lh}, dy={dy}: applied={applied}"
                    );
                    assert!(
                        single.subpixel_offset_px >= 0.0 && single.subpixel_offset_px < lh,
                        "subpixel invariant broken at row={start_row}, lh={lh}: {}",
                        single.subpixel_offset_px
                    );
                    let single_pos_delta = ((single.anchor_row as i128 - start_row as i128) as f64)
                        * lh_f64
                        + f64::from(single.subpixel_offset_px);
                    assert!(
                        (single_pos_delta - dy).abs() < 1e-4,
                        "single position delta mismatch at row={start_row}, lh={lh}, dy={dy}: got {single_pos_delta}"
                    );

                    // 2. Acúmulo contínuo de 200 passos (cruzando múltiplas fronteiras de linha) e retorno.
                    let mut scroll = VerticalScroll::at_row(start_row);
                    let mut sum_applied = 0.0f64;
                    for _ in 0..REPEAT_STEPS {
                        let step_applied = scroll.scroll_by_pixels(dy, lh, TOTAL_LINES, true);
                        assert!(
                            (step_applied - dy).abs() < 1e-4,
                            "step stalled/drifted at row={start_row}, lh={lh}, dy={dy}: applied={step_applied}"
                        );
                        assert!(scroll.subpixel_offset_px >= 0.0 && scroll.subpixel_offset_px < lh);
                        sum_applied += step_applied;
                    }
                    let expected_total = (REPEAT_STEPS as f64) * dy;
                    let actual_total = ((scroll.anchor_row as i128 - start_row as i128) as f64)
                        * lh_f64
                        + f64::from(scroll.subpixel_offset_px);
                    assert!(
                        (actual_total - expected_total).abs() < 1e-2,
                        "cumulative scroll mismatch at row={start_row}, lh={lh}, dy={dy}: expected={expected_total}, actual={actual_total}"
                    );
                    assert!(
                        (sum_applied - expected_total).abs() < 1e-2,
                        "applied sum mismatch at row={start_row}, lh={lh}, dy={dy}: expected={expected_total}, sum={sum_applied}"
                    );

                    // Retorno simétrico de 200 passos negativos deve voltar exatamente a `start_row`.
                    for _ in 0..REPEAT_STEPS {
                        let back_applied = scroll.scroll_by_pixels(-dy, lh, TOTAL_LINES, true);
                        assert!((back_applied + dy).abs() < 1e-4);
                        assert!(scroll.subpixel_offset_px >= 0.0 && scroll.subpixel_offset_px < lh);
                    }
                    let residual = ((scroll.anchor_row as i128 - start_row as i128) as f64)
                        * lh_f64
                        + f64::from(scroll.subpixel_offset_px);
                    assert!(
                        residual.abs() < 1e-2,
                        "round-trip residual too large at row={start_row}, lh={lh}, dy={dy}: residual={residual}"
                    );
                }
            }
        }
    }

    #[test]
    fn vertical_scroll_clamps_boundaries_and_protects_partial_tier2_indexing() {
        // 1. Limite superior (0): zera subpixel e retorna deslocamento efetivo.
        let mut top = VerticalScroll {
            anchor_row: 0,
            subpixel_offset_px: 3.5,
        };
        let applied = top.scroll_by_pixels(-10.0, 20.0, 100, true);
        assert_eq!(top, VerticalScroll::ZERO);
        assert!((applied - (-3.5)).abs() < 1e-6);
        assert_eq!(top.scroll_by_pixels(-5.0, 20.0, 100, true), 0.0);

        // 2. Limite inferior (`max_row = total - 1`): zera subpixel e retorna deslocamento efetivo.
        let mut bottom = VerticalScroll {
            anchor_row: 98,
            subpixel_offset_px: 15.0,
        };
        let applied = bottom.scroll_by_pixels(12.0, 20.0, 100, true);
        assert_eq!(bottom, VerticalScroll::at_row(99));
        assert!((applied - 5.0).abs() < 1e-6);
        assert_eq!(bottom.scroll_by_pixels(12.0, 20.0, 100, true), 0.0);

        // 3. Proteção Tier 2: durante indexação parcial (`is_fully_indexed == false`),
        //    não pode arremessar `anchor_row = 29_999_990` para trás até `20_111_360`.
        let mut tier2 = VerticalScroll::at_row(29_999_990);
        let a1 = tier2.scroll_by_pixels(1.0, 20.0, 20_111_361, false);
        assert_eq!(tier2.anchor_row, 29_999_990);
        assert!((tier2.subpixel_offset_px - 1.0).abs() < 1e-6);
        assert!((a1 - 1.0).abs() < 1e-6);

        let a2 = tier2.scroll_by_pixels(-25.0, 20.0, 20_111_361, false);
        assert_eq!(tier2.anchor_row, 29_999_988);
        assert!((tier2.subpixel_offset_px - 16.0).abs() < 1e-6);
        assert!((a2 - (-25.0)).abs() < 1e-6);

        // `clamp_to_document` também preserva `anchor_row` enquanto `!is_fully_indexed`.
        tier2.clamp_to_document(20.0, 20_111_361, false);
        assert_eq!(tier2.anchor_row, 29_999_988);

        // Quando a indexação finaliza (`is_fully_indexed == true`), o clamp passa a valer.
        tier2.clamp_to_document(20.0, 20_111_361, true);
        assert_eq!(tier2, VerticalScroll::at_row(20_111_360));
    }

    #[test]
    fn vertical_scroll_relative_row_math_and_f64_fraction_work_past_30m_lines() {
        const TOTAL_LINES: u32 = 30_000_050;
        for lh in [20.0_f32, 40.0_f32] {
            let mut scroll = VerticalScroll::at_row(30_000_000);
            // Linhas adjacentes acima de 2^24 (`16_777_216`) mantêm separação exata de `lh`.
            assert_eq!(scroll.row_top_offset_px(30_000_000, lh), 0.0);
            assert_eq!(scroll.row_top_offset_px(30_000_001, lh), lh);
            assert_eq!(scroll.row_top_offset_px(30_000_002, lh), 2.0 * lh);

            // `ensure_row_visible` posiciona cursor na linha 30_000_020 na borda inferior exata.
            let view_h = 10.5 * lh;
            scroll.ensure_row_visible(30_000_020, view_h, lh);
            let top = scroll.row_top_offset_px(30_000_020, lh);
            assert!(
                ((top + lh) - view_h).abs() < 1e-3,
                "cursor bottom must align with viewport bottom (lh={lh}, top={top}, view_h={view_h})"
            );

            // Subir 1 linha acima do topo atual traz a linha exatamente para `y = 0.0`.
            let above_row = scroll.anchor_row - 1;
            scroll.ensure_row_visible(above_row, view_h, lh);
            assert_eq!(scroll, VerticalScroll::at_row(above_row));

            // Round-trip de fração em `f64` distingue linhas consecutivas acima de 30M.
            let s_a = VerticalScroll {
                anchor_row: 30_000_000,
                subpixel_offset_px: 0.0,
            };
            let s_b = VerticalScroll {
                anchor_row: 30_000_001,
                subpixel_offset_px: 0.0,
            };
            let f_a = s_a.fraction(lh, TOTAL_LINES);
            let f_b = s_b.fraction(lh, TOTAL_LINES);
            assert!(
                f_b > f_a,
                "f64 fraction must distinguish row 30_000_000 vs 30_000_001"
            );
            let back_b = VerticalScroll::from_fraction(f_b, lh, TOTAL_LINES);
            let diff_px = ((back_b.anchor_row as i128 - s_b.anchor_row as i128) as f64)
                * f64::from(lh)
                + f64::from(back_b.subpixel_offset_px);
            assert!(
                diff_px.abs() < 1e-3,
                "f64 fraction round-trip error too large: {diff_px}"
            );
        }
    }

    #[test]
    fn vertical_scroll_supports_tui_unit_rows_and_u64_anchors() {
        // Modo TUI: `line_height_px = 1.0`, passos inteiros mantêm `subpixel_offset_px == 0.0`.
        let mut tui = VerticalScroll::at_row(5_000_000_000);
        let applied = tui.scroll_by_pixels(1.0, 1.0, u32::MAX, false);
        assert_eq!(applied, 1.0);
        assert_eq!(tui, VerticalScroll::at_row(5_000_000_001));
    }
}
