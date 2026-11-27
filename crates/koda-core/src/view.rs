//! Estado de visualização independente ([`View`]) sobre um [`Document`].
//!
//! Múltiplas [`View`]s podem apontar para o mesmo [`DocumentId`] (ex.: painéis
//! divididos em BSP), mantendo cada uma seu próprio [`SelectionSet`] multi-cursor,
//! [`DisplayMap`], [`Viewport2D`] reutilizável, deslocamento 2D (`scroll_x`,
//! `scroll_y`), [`WrapMode`] e composição IME (`ime_preedit`).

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
    /// Deslocamento vertical em pixels a partir do topo do documento.
    pub scroll_y: f32,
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
            scroll_y: 0.0,
            first_subrow: 0,
            wrap_mode: WrapMode::None,
            ime_preedit: None,
            preferred_x: None,
            last_text_area_px: (800.0, 600.0),
            syntax_cache: ViewportHighlightCache::default(),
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

    /// Reinicia o snapshot do [`DisplayMap`] (ex.: após reload completo do disco).
    #[inline]
    pub fn reset_snapshot(&mut self, buffer: &TextBuffer) {
        self.display_map.reset_snapshot(buffer);
        self.syntax_cache.clear();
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

    /// Rola verticalmente por `delta_lines` (positivo desce no documento).
    pub fn scroll_by_lines(&mut self, delta_lines: f32, line_height_px: f32, total_lines: u32) {
        let lh = sanitize_line_height(line_height_px);
        self.scroll_by_pixels(0.0, delta_lines * lh, lh, total_lines);
    }

    /// Rola horizontal e verticalmente em pixels, aplicando limites seguros.
    pub fn scroll_by_pixels(
        &mut self,
        dx: f32,
        dy: f32,
        line_height_px: f32,
        total_lines: u32,
    ) {
        let lh = sanitize_line_height(line_height_px);
        let max_y = (total_lines.saturating_sub(1) as f32) * lh;
        if dx.is_finite() {
            if matches!(self.wrap_mode, WrapMode::None) {
                self.scroll_x = (self.scroll_x + dx).max(0.0);
            } else {
                self.scroll_x = 0.0;
            }
        }
        if dy.is_finite() {
            self.scroll_y = (self.scroll_y + dy).clamp(0.0, max_y);
        }
    }

    /// Ajusta `scroll_x` e `scroll_y` para manter o cursor primário visível na
    /// área de texto atual, em `O(log N + W_viewport)`.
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
        let Ok(dp) = self.display_map.buffer_to_display(primary_head, &measurer) else {
            return;
        };

        // Ajuste vertical.
        let cursor_top = (dp.logical_row as f32) * lh;
        let cursor_bottom = cursor_top + lh;
        if cursor_top < self.scroll_y {
            self.scroll_y = cursor_top;
        } else if cursor_bottom > self.scroll_y + view_h {
            self.scroll_y = (cursor_bottom - view_h).max(0.0);
        }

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
        let max_scroll_y = (total_lines.saturating_sub(1) as f32) * lh;
        self.scroll_y = self.scroll_y.clamp(0.0, max_scroll_y);

        let first_row = (self.scroll_y / lh).floor().max(0.0) as u32;
        let subpixel_y = self.scroll_y - (first_row as f32) * lh;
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
