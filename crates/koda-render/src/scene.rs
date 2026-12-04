//! Construtor de cena zero-alocação ([`SceneBuilder`]).
//!
//! Traduz o [`RenderFrame`] headless produzido pelo `koda-core` em exatamente dois
//! slices planos (`&[QuadInstance]` e `&[GlyphInstance]`), reutilizando `Vec`s e
//! buffers temporários entre frames para zero alocações na heap no caminho quente.
//!
//! Executa recorte geométrico/UV exato por painel BSP e oclusão em CPU de glifos
//! sob overlays opacos para que abas, scrollbars, destaques de busca e overlays
//! continuem sendo desenhados nos exatamente **2 draw calls** instanciados por frame.

use core::fmt::Write;

use koda_core::{
    CompletionOverlayFrame, DirtyConfirmOverlayFrame, FileOpPromptFrame, FindReplaceOverlayFrame,
    FoldIndicator, GitGutterMarkerKind, HoverCardFrame, MiniInputVisual, OverlayButtonVisual,
    OverlayFrame, PaneConflictBannerFrame, PaneRenderFrame, PathPickerOverlayFrame,
    PickerItemVisual, PickerOverlayFrame, Rect, RenameOverlayFrame, RenderFrame, Rgba8,
    SidebarFrame, SignatureHelpCardFrame, StatusBarFrame, StyleAttrs, TabBarFrame, TrustState,
    chrome_layout::{
        CONTROL_CORNER_RADIUS_PX, ChromeMetrics, GUTTER_RIGHT_PADDING_PX, OVERLAY_CORNER_RADIUS_PX,
        compute_gutter_slots, compute_sidebar_row_geometry, format_status_bar_segments,
    },
};
use koda_text::VisualSpanKind;

use crate::backend::{RenderError, SurfaceBackend};
use crate::primitives::{GlyphAtlasKind, GlyphInstance, QuadInstance};
use crate::text::{FontStyleKey, ShapedGlyph, TextSystem};

/// Raio sutil dos retângulos de seleção e busca (pixels).
pub(crate) const SELECTION_CORNER_RADIUS_PX: f32 = 2.0;

/// Raio sutil dos cursores (pixels).
pub(crate) const CURSOR_CORNER_RADIUS_PX: f32 = 0.5;

/// Comprimento de onda lógico base do *undercurl* SDF (em 1x = `8.0 px`, em 2x = `16.0 px`).
pub(crate) const BASE_UNDERCURL_WAVELENGTH_PX: f32 = 8.0;

/// Altura lógica base da faixa de *undercurl* SDF (escalada por DPI).
pub(crate) const BASE_UNDERCURL_HEIGHT_PX: f32 = 4.5;

/// Espessura lógica base do traço do *undercurl* SDF (escalada por DPI).
pub(crate) const BASE_UNDERCURL_STROKE_PX: f32 = 1.25;

/// Construtor de instâncias GPU reutilizável entre frames.
#[derive(Debug)]
pub struct SceneBuilder {
    pub(crate) quads: Vec<QuadInstance>,
    glyphs: Vec<GlyphInstance>,
    overlay_occluders: Vec<Rect>,
    scratch_left: String,
    scratch_right: String,
    pub(crate) shaped_scratch: Vec<ShapedGlyph>,
    pub(crate) cursor_visible: bool,
    pub(crate) scale_factor: f32,
}

impl Default for SceneBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl SceneBuilder {
    /// Cria um [`SceneBuilder`] com buffers pré-alocados para o caminho quente.
    pub fn new() -> Self {
        Self {
            quads: Vec::with_capacity(512),
            glyphs: Vec::with_capacity(4096),
            overlay_occluders: Vec::with_capacity(4),
            scratch_left: String::with_capacity(128),
            scratch_right: String::with_capacity(64),
            shaped_scratch: Vec::with_capacity(256),
            cursor_visible: true,
            scale_factor: 1.0,
        }
    }

    /// Configura o fator de escala DPI usado no dimensionamento do *undercurl* SDF
    /// (sincronizado automaticamente por [`Self::render_to_backend`]).
    #[inline]
    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        if scale_factor.is_finite() && scale_factor > 0.0 {
            self.scale_factor = scale_factor;
        }
    }

    /// Retorna o fator de escala DPI atual do construtor de cena.
    #[inline]
    pub const fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// Controla a visibilidade do cursor no painel focado (ex.: ciclo de piscar).
    #[inline]
    pub fn set_cursor_visible(&mut self, visible: bool) {
        self.cursor_visible = visible;
    }

    /// Indica se os cursores do painel focado serão emitidos no próximo frame.
    #[inline]
    pub const fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    /// Retorna as capacidades atuais `(quads_cap, glyphs_cap)` dos buffers internos.
    #[inline]
    pub fn buffer_capacities(&self) -> (usize, usize) {
        (self.quads.capacity(), self.glyphs.capacity())
    }

    /// Converte `frame` nos dois slices planos `&[QuadInstance]` e `&[GlyphInstance]`.
    ///
    /// Reutiliza integralmente os vetores internos entre chamadas (zero alocações em
    /// cache quente).
    pub fn build(
        &mut self,
        frame: &RenderFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) -> (&[QuadInstance], &[GlyphInstance]) {
        self.quads.clear();
        self.glyphs.clear();
        self.overlay_occluders.clear();
        text.begin_frame();

        // Coleta retângulos opacos de overlays para ocluir glifos de fundo no Pass 2
        // mantendo estritamente os exatamente 2 draw calls instanciados por frame.
        for overlay in &frame.overlays {
            let b = overlay.bounds();
            if !b.is_empty() {
                self.overlay_occluders.push(b);
            }
        }

        // 0. Barra lateral ortogonal do Explorador de Arquivos (`SidebarDock` — mesmos 2 draw calls).
        if let Some(ref sidebar) = frame.sidebar {
            self.emit_sidebar(sidebar, &frame.chrome, text, subpixel_lcd);
        }

        // 1. Painéis folha BSP (texto, gutter, busca, seleções, cursores, scrollbar).
        for pane in &frame.panes {
            self.emit_pane(pane, &frame.chrome, frame.divider_color, text, subpixel_lcd);
        }
        for term in &frame.terminal_panes {
            self.emit_term_pane(term, text, subpixel_lcd);
        }

        // 2. Barras de abas por folha BSP.
        for tab_bar in &frame.tab_bars {
            self.emit_tab_bar(tab_bar, &frame.chrome, text, subpixel_lcd);
        }

        // 2b. Painel inferior ortogonal de terminais integrados (`BottomDock`).
        if let Some(ref dock) = frame.bottom_dock {
            self.emit_bottom_dock(dock, &frame.chrome, frame.divider_color, text, subpixel_lcd);
        }

        // 3. Divisores da árvore BSP entre painéis.
        for &divider in &frame.dividers {
            if !divider.is_empty() {
                self.quads.push(QuadInstance::solid(
                    divider.x,
                    divider.y,
                    divider.width,
                    divider.height,
                    frame.divider_color,
                ));
            }
        }

        // 4. Barra de status inferior.
        if let Some(ref status) = frame.status_bar {
            self.emit_status_bar(
                status,
                &frame.chrome,
                frame.divider_color,
                text,
                subpixel_lcd,
            );
        }

        // 5. Overlays flutuantes (Find/Replace, Picker, Completion, Hover, SignatureHelp, Rename, FileOpPrompt).
        for overlay in &frame.overlays {
            match overlay {
                OverlayFrame::FindReplace(f) => {
                    self.emit_find_replace_overlay(f, text, subpixel_lcd);
                }
                OverlayFrame::Picker(p) => {
                    self.emit_picker_overlay(p, text, subpixel_lcd);
                }
                OverlayFrame::Completion(c) => {
                    self.emit_completion_overlay(c, text, subpixel_lcd);
                }
                OverlayFrame::Hover(h) => {
                    self.emit_hover_card(h, text, subpixel_lcd);
                }
                OverlayFrame::SignatureHelp(s) => {
                    self.emit_signature_help_card(s, text, subpixel_lcd);
                }
                OverlayFrame::Rename(r) => {
                    self.emit_rename_overlay(r, text, subpixel_lcd);
                }
                OverlayFrame::FileOpPrompt(fp) => {
                    self.emit_file_op_prompt_overlay(fp, text, subpixel_lcd);
                }
                OverlayFrame::DirtyConfirm(dc) => {
                    self.emit_dirty_confirm_overlay(dc, text, subpixel_lcd);
                }
                OverlayFrame::PathPicker(pp) => {
                    self.emit_path_picker_overlay(pp, text, subpixel_lcd);
                }
            }
        }

        (&self.quads, &self.glyphs)
    }

    /// Constrói a cena, envia patches pendentes do atlas e submete o frame ao [`SurfaceBackend`].
    pub fn render_to_backend(
        &mut self,
        frame: &RenderFrame,
        text: &mut TextSystem,
        backend: &mut dyn SurfaceBackend,
    ) -> Result<(), RenderError> {
        self.set_scale_factor(backend.scale_factor());
        let subpixel_lcd = backend.supports_subpixel_lcd();
        let (quads, glyphs) = self.build(frame, text, subpixel_lcd);
        text.flush_atlas(backend)?;
        backend.render_frame(frame.clear_color, quads, glyphs)
    }

    pub(crate) fn emit_tab_bar(
        &mut self,
        bar: &TabBarFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        if bar.rect.is_empty() {
            return;
        }

        self.quads.push(QuadInstance::solid(
            bar.rect.x,
            bar.rect.y,
            bar.rect.width,
            bar.rect.height,
            bar.background,
        ));
        // Borda inferior separadora da barra de abas.
        self.quads.push(QuadInstance::solid(
            bar.rect.x,
            (bar.rect.bottom() - 1.0).max(bar.rect.y),
            bar.rect.width,
            1.0,
            bar.border_color,
        ));

        let metrics = text.metrics();
        let baseline_y =
            compute_baseline_y(bar.rect.y, bar.rect.height, metrics.ascent, metrics.descent);

        for tab in &bar.tabs {
            let Some(clipped_tab) = clip_rect(tab.rect, bar.rect) else {
                continue;
            };

            // Fundo da aba ativa + filete superior de acento.
            if tab.is_active {
                self.quads.push(QuadInstance::solid(
                    clipped_tab.x,
                    clipped_tab.y,
                    clipped_tab.width,
                    clipped_tab.height,
                    tab.bg,
                ));
                if bar.is_focused {
                    self.quads.push(QuadInstance::solid(
                        clipped_tab.x,
                        clipped_tab.y,
                        clipped_tab.width,
                        2.0,
                        bar.accent_color,
                    ));
                }
            }

            // Separador vertical direito entre abas.
            if let Some(sep) = clip_rect(
                Rect::new(tab.rect.right() - 1.0, tab.rect.y, 1.0, tab.rect.height),
                bar.rect,
            ) {
                self.quads.push(QuadInstance::solid(
                    sep.x,
                    sep.y,
                    sep.width,
                    sep.height,
                    bar.border_color,
                ));
            }

            // Rótulo da aba (recortado antes do botão `×`).
            let label_clip = Rect::new(
                tab.rect.x + chrome.tab_label_inset_x,
                tab.rect.y,
                (tab.close_rect.x - tab.rect.x - chrome.tab_close_gap).max(0.0),
                tab.rect.height,
            );
            if let Some(eff_clip) = clip_rect(label_clip, bar.rect) {
                self.scratch_left.clear();
                self.scratch_left.push_str(&tab.title);
                if tab.is_modified {
                    self.scratch_left.push_str(" •");
                }
                let style = FontStyleKey {
                    bold: tab.is_active,
                    italic: false,
                };
                text.shape_into(&self.scratch_left, style, &mut self.shaped_scratch);
                self.emit_shaped_glyphs(
                    tab.rect.x + chrome.tab_label_inset_x,
                    baseline_y,
                    tab.fg,
                    eff_clip,
                    text,
                    subpixel_lcd,
                    true,
                );
            }

            // Botão `×` de fechamento.
            if let Some(close_clip) = clip_rect(tab.close_rect, bar.rect) {
                let close_w =
                    text.shape_into("×", FontStyleKey::default(), &mut self.shaped_scratch);
                let cx = tab.close_rect.x + (tab.close_rect.width - close_w) * 0.5;
                self.emit_shaped_glyphs(
                    cx,
                    baseline_y,
                    tab.fg,
                    close_clip,
                    text,
                    subpixel_lcd,
                    true,
                );
            }
        }
    }

    fn emit_pane(
        &mut self,
        pane: &PaneRenderFrame,
        chrome: &ChromeMetrics,
        divider_color: Rgba8,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        // 1. Fundo da área de texto e fundo do gutter.
        if !pane.text_rect.is_empty() {
            self.quads.push(QuadInstance::solid(
                pane.text_rect.x,
                pane.text_rect.y,
                pane.text_rect.width,
                pane.text_rect.height,
                pane.background,
            ));
        }
        if !pane.gutter_rect.is_empty() {
            self.quads.push(QuadInstance::solid(
                pane.gutter_rect.x,
                pane.gutter_rect.y,
                pane.gutter_rect.width,
                pane.gutter_rect.height,
                pane.gutter_bg,
            ));
            self.quads.push(QuadInstance::solid(
                (pane.gutter_rect.right() - 1.0).max(pane.gutter_rect.x),
                pane.gutter_rect.y,
                1.0,
                pane.gutter_rect.height,
                divider_color,
            ));
        }

        if let Some(ref banner) = pane.conflict_banner {
            self.emit_pane_conflict_banner(banner, text, subpixel_lcd);
        }

        let metrics = text.metrics();

        // 2. Destaque de linha ativa e números de linha no gutter.
        for row in &pane.rows {
            if row.is_active_line
                && let Some(clipped) = clip_rect(
                    Rect::new(pane.text_rect.x, row.y, pane.text_rect.width, row.height),
                    pane.text_rect,
                )
            {
                self.quads.push(QuadInstance::solid(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    pane.active_line_bg,
                ));
            }

            let baseline_y = compute_baseline_y(row.y, row.height, metrics.ascent, metrics.descent);

            if row.wrap_subrow == 0 && !pane.gutter_rect.is_empty() {
                let fold_slots = compute_gutter_slots(chrome, pane.gutter_rect);
                self.scratch_left.clear();
                let _ = write!(self.scratch_left, "{}", row.logical_row.saturating_add(1));

                let style = FontStyleKey {
                    bold: row.is_active_line,
                    italic: false,
                };
                let color = if row.is_active_line {
                    pane.gutter_active_fg
                } else {
                    pane.gutter_fg
                };

                let num_width =
                    text.shape_into(&self.scratch_left, style, &mut self.shaped_scratch);
                let num_x = (fold_slots.fold_hit_x - GUTTER_RIGHT_PADDING_PX * 0.5 - num_width)
                    .max(pane.gutter_rect.x + 2.0);
                self.emit_shaped_glyphs(
                    num_x,
                    baseline_y,
                    color,
                    pane.gutter_rect,
                    text,
                    subpixel_lcd,
                    true,
                );

                if let Some(ind) = row.fold_indicator {
                    let glyph = match ind {
                        FoldIndicator::Expanded => "▾",
                        FoldIndicator::Collapsed => "▸",
                    };
                    let ind_w =
                        text.shape_into(glyph, FontStyleKey::default(), &mut self.shaped_scratch);
                    let ind_x =
                        (pane.gutter_rect.right() - fold_slots.fold_col_w * 0.5 - ind_w * 0.5)
                            .max(pane.gutter_rect.x + 2.0);
                    self.emit_shaped_glyphs(
                        ind_x,
                        baseline_y,
                        pane.gutter_fg,
                        pane.gutter_rect,
                        text,
                        subpixel_lcd,
                        true,
                    );
                }
            }
        }

        // 2b. Marcadores de diff Git na calha (barras sólidas Added/Modified + triângulo SDF Deleted).
        if !pane.git_gutter_markers.is_empty() && !pane.gutter_rect.is_empty() {
            for marker in &pane.git_gutter_markers {
                if let Some(clipped) = clip_rect(marker.rect, pane.gutter_rect) {
                    match marker.kind {
                        GitGutterMarkerKind::Added | GitGutterMarkerKind::Modified => {
                            self.quads.push(QuadInstance::solid(
                                clipped.x,
                                clipped.y,
                                clipped.width,
                                clipped.height,
                                marker.color,
                            ));
                        }
                        GitGutterMarkerKind::Deleted => {
                            self.quads.push(QuadInstance::git_delete_triangle(
                                [clipped.x, clipped.y, clipped.width, clipped.height],
                                marker.color,
                            ));
                        }
                    }
                }
            }
        }

        // 3. Destaques de busca (`MatchSpan` recortados ao viewport).
        for m in &pane.search_matches {
            if let Some(clipped) = clip_rect(m.rect, pane.text_rect) {
                if let Some(border) = m.border {
                    self.quads.push(QuadInstance::bordered(
                        [clipped.x, clipped.y, clipped.width, clipped.height],
                        m.fill,
                        border,
                        1.0,
                        SELECTION_CORNER_RADIUS_PX,
                    ));
                } else {
                    self.quads.push(QuadInstance::rounded(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        m.fill,
                        SELECTION_CORNER_RADIUS_PX,
                    ));
                }
            }
        }

        // 4. Seleções destacadas.
        for sel in &pane.selections {
            if let Some(clipped) = clip_rect(sel.rect, pane.text_rect) {
                self.quads.push(QuadInstance::rounded(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    sel.color,
                    SELECTION_CORNER_RADIUS_PX,
                ));
            }
        }

        // 4b. Undercurls SDF de diagnósticos LSP (Pass 1, QuadInstance 32 B, zero texturas extras).
        if !pane.diagnostic_undercurls.is_empty() {
            let sf = self.scale_factor.max(1.0);
            let wavelength_px = BASE_UNDERCURL_WAVELENGTH_PX * sf;
            let stroke_px = (BASE_UNDERCURL_STROKE_PX * sf).max(1.0);
            let curl_h = (BASE_UNDERCURL_HEIGHT_PX * sf).ceil().max(4.0);

            for diag in &pane.diagnostic_undercurls {
                let baseline_y = compute_baseline_y(
                    diag.rect.y,
                    diag.rect.height,
                    metrics.ascent,
                    metrics.descent,
                );
                let max_y = (diag.rect.bottom() - curl_h).max(diag.rect.y);
                let curl_y = (baseline_y + metrics.underline_offset - 0.5 * sf).min(max_y);
                let raw_rect = Rect::new(diag.rect.x, curl_y, diag.rect.width, curl_h);
                if let Some(clipped) = clip_rect(raw_rect, pane.text_rect) {
                    let phase_offset_px = (clipped.x - raw_rect.x).max(0.0);
                    self.quads.push(QuadInstance::undercurl(
                        [clipped.x, clipped.y, clipped.width, clipped.height],
                        diag.color,
                        wavelength_px,
                        stroke_px,
                        phase_offset_px,
                    ));
                }
            }
        }

        // 5. Spans visíveis do texto (decorações em Pass 1 + glifos em Pass 2).
        for row in &pane.rows {
            let baseline_y = compute_baseline_y(row.y, row.height, metrics.ascent, metrics.descent);
            for span in &row.spans {
                let is_pill = span.kind.is_inlay() || span.kind.is_fold_placeholder();
                if let Some(span_bg) = span.style.bg
                    && span_bg != pane.background
                {
                    let bg_rect = if is_pill {
                        Rect::new(span.x, row.y + 1.0, span.width, (row.height - 2.0).max(2.0))
                    } else {
                        Rect::new(span.x, row.y, span.width, row.height)
                    };
                    if let Some(clipped) = clip_rect(bg_rect, pane.text_rect) {
                        if is_pill {
                            self.quads.push(QuadInstance::rounded(
                                clipped.x,
                                clipped.y,
                                clipped.width,
                                clipped.height,
                                span_bg,
                                3.0,
                            ));
                        } else {
                            self.quads.push(QuadInstance::solid(
                                clipped.x,
                                clipped.y,
                                clipped.width,
                                clipped.height,
                                span_bg,
                            ));
                        }
                    }
                }

                let fg = apply_dim(span.style.fg, span.style.attrs);

                if span.style.attrs.contains(StyleAttrs::UNDERLINE)
                    && let Some(clipped) = clip_rect(
                        Rect::new(
                            span.x,
                            baseline_y + metrics.underline_offset,
                            span.width,
                            metrics.stroke_size,
                        ),
                        pane.text_rect,
                    )
                {
                    self.quads.push(QuadInstance::solid(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        fg,
                    ));
                }

                if span.style.attrs.contains(StyleAttrs::STRIKETHROUGH)
                    && let Some(clipped) = clip_rect(
                        Rect::new(
                            span.x,
                            baseline_y - metrics.ascent * 0.35,
                            span.width,
                            metrics.stroke_size,
                        ),
                        pane.text_rect,
                    )
                {
                    self.quads.push(QuadInstance::solid(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        fg,
                    ));
                }

                if span.kind == VisualSpanKind::Tab || span.text.is_empty() {
                    continue;
                }

                let style_key = FontStyleKey::from_style_attrs(span.style.attrs);
                text.shape_into(&span.text, style_key, &mut self.shaped_scratch);
                self.emit_shaped_glyphs(
                    span.x,
                    baseline_y,
                    fg,
                    pane.text_rect,
                    text,
                    subpixel_lcd,
                    true,
                );
            }
        }

        // 5b. Anotação esmaecida de *inline blame* Git na linha ativa (Pass 2, zero draw calls extras).
        if let Some(ref blame) = pane.inline_blame
            && !blame.text.is_empty()
        {
            let baseline_y =
                compute_baseline_y(blame.y, blame.height, metrics.ascent, metrics.descent);
            let style_key = FontStyleKey::from_style_attrs(blame.style.attrs);
            let fg = apply_dim(blame.style.fg, blame.style.attrs);
            text.shape_into(&blame.text, style_key, &mut self.shaped_scratch);
            self.emit_shaped_glyphs(
                blame.x,
                baseline_y,
                fg,
                pane.text_rect,
                text,
                subpixel_lcd,
                true,
            );
        }

        // 6. Sobreposição de composição IME (preedit).
        if let Some(ref preedit) = pane.ime_preedit
            && !preedit.text.is_empty()
        {
            let style_key = FontStyleKey::from_style_attrs(preedit.style.attrs);
            let preedit_w = text.shape_into(&preedit.text, style_key, &mut self.shaped_scratch);
            let row_h = pane.rows.first().map_or(metrics.line_height, |r| r.height);
            let baseline_y =
                compute_baseline_y(preedit.origin_y, row_h, metrics.ascent, metrics.descent);

            if let Some(bg) = preedit.style.bg
                && let Some(clipped) = clip_rect(
                    Rect::new(
                        preedit.origin_x,
                        preedit.origin_y,
                        preedit_w.max(2.0),
                        row_h,
                    ),
                    pane.text_rect,
                )
            {
                self.quads.push(QuadInstance::rounded(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    bg,
                    2.0,
                ));
            }

            if let Some(clipped) = clip_rect(
                Rect::new(
                    preedit.origin_x,
                    baseline_y + metrics.underline_offset,
                    preedit_w.max(2.0),
                    metrics.stroke_size.max(1.5),
                ),
                pane.text_rect,
            ) {
                self.quads.push(QuadInstance::solid(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    preedit.underline_color,
                ));
            }

            self.emit_shaped_glyphs(
                preedit.origin_x,
                baseline_y,
                preedit.style.fg,
                pane.text_rect,
                text,
                subpixel_lcd,
                true,
            );
        }

        // 7. Cursores (primário e secundários), respeitando foco e ciclo de piscar.
        if pane.is_focused && (self.cursor_visible || pane.ime_preedit.is_some()) {
            for cursor in &pane.cursors {
                if let Some(clipped) = clip_rect(cursor.rect, pane.text_rect) {
                    self.quads.push(QuadInstance::rounded(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        cursor.color,
                        CURSOR_CORNER_RADIUS_PX,
                    ));
                }
            }
        }

        // 8. Barra de rolagem vertical (trilha + thumb arredondado via SDF).
        if let Some(sb) = pane.scrollbar_v
            && !sb.track_rect.is_empty()
        {
            self.quads.push(QuadInstance::solid(
                sb.track_rect.x,
                sb.track_rect.y,
                sb.track_rect.width,
                sb.track_rect.height,
                sb.track_color,
            ));
            if !sb.thumb_rect.is_empty() {
                self.quads.push(QuadInstance::rounded(
                    sb.thumb_rect.x,
                    sb.thumb_rect.y,
                    sb.thumb_rect.width,
                    sb.thumb_rect.height,
                    sb.thumb_color,
                    (sb.thumb_rect.width * 0.45).max(2.0),
                ));
            }
        }
    }

    fn emit_find_replace_overlay(
        &mut self,
        find: &FindReplaceOverlayFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        // Painel flutuante opaco com cantos arredondados e borda SDF.
        self.quads.push(QuadInstance::bordered(
            [
                find.bounds.x,
                find.bounds.y,
                find.bounds.width,
                find.bounds.height,
            ],
            find.bg,
            find.border_color,
            1.0,
            OVERLAY_CORNER_RADIUS_PX,
        ));

        self.emit_mini_input(&find.query_input, text, subpixel_lcd);
        if let Some(ref repl) = find.replace_input {
            self.emit_mini_input(repl, text, subpixel_lcd);
        }

        let metrics = text.metrics();
        if !find.counter_text.is_empty() && !find.counter_rect.is_empty() {
            let baseline_y = compute_baseline_y(
                find.counter_rect.y,
                find.counter_rect.height,
                metrics.ascent,
                metrics.descent,
            );
            text.shape_into(
                &find.counter_text,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                find.counter_rect.x + 4.0,
                baseline_y,
                find.counter_fg,
                find.counter_rect,
                text,
                subpixel_lcd,
                false,
            );
        }

        for btn in &find.buttons {
            self.quads.push(QuadInstance::bordered(
                [btn.rect.x, btn.rect.y, btn.rect.width, btn.rect.height],
                btn.bg,
                btn.border_color,
                1.0,
                CONTROL_CORNER_RADIUS_PX,
            ));
            let baseline_y =
                compute_baseline_y(btn.rect.y, btn.rect.height, metrics.ascent, metrics.descent);
            let style = FontStyleKey {
                bold: btn.is_active,
                italic: false,
            };
            let label_w = text.shape_into(&btn.label, style, &mut self.shaped_scratch);
            let lx = btn.rect.x + (btn.rect.width - label_w) * 0.5;
            self.emit_shaped_glyphs(lx, baseline_y, btn.fg, btn.rect, text, subpixel_lcd, false);
        }
    }

    fn emit_picker_overlay(
        &mut self,
        picker: &PickerOverlayFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.quads.push(QuadInstance::bordered(
            [
                picker.bounds.x,
                picker.bounds.y,
                picker.bounds.width,
                picker.bounds.height,
            ],
            picker.bg,
            picker.border_color,
            1.0,
            OVERLAY_CORNER_RADIUS_PX,
        ));

        self.emit_mini_input(&picker.input, text, subpixel_lcd);

        let metrics = text.metrics();
        if !picker.status_text.is_empty() && !picker.status_rect.is_empty() {
            let baseline_y = compute_baseline_y(
                picker.status_rect.y,
                picker.status_rect.height,
                metrics.ascent,
                metrics.descent,
            );
            let sw = text.shape_into(
                &picker.status_text,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            let sx = (picker.status_rect.right() - sw - 4.0).max(picker.status_rect.x);
            self.emit_shaped_glyphs(
                sx,
                baseline_y,
                picker.status_fg,
                picker.status_rect,
                text,
                subpixel_lcd,
                false,
            );
        }

        for item in &picker.items {
            self.emit_picker_item_row(item, text, subpixel_lcd);
        }
    }

    fn emit_picker_item_row(
        &mut self,
        item: &PickerItemVisual,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let metrics = text.metrics();
        if let Some(bg) = item.bg {
            self.quads.push(QuadInstance::rounded(
                item.rect.x,
                item.rect.y,
                item.rect.width,
                item.rect.height,
                bg,
                CONTROL_CORNER_RADIUS_PX,
            ));
        }

        let baseline_y = compute_baseline_y(
            item.rect.y,
            item.rect.height,
            metrics.ascent,
            metrics.descent,
        );

        let mut label_right = item.rect.right() - 8.0;
        if let Some(ref detail) = item.detail
            && !detail.is_empty()
        {
            let dw = text.shape_into(detail, FontStyleKey::default(), &mut self.shaped_scratch);
            let dx = (item.rect.right() - 8.0 - dw).max(item.rect.x + 8.0);
            self.emit_shaped_glyphs(
                dx,
                baseline_y,
                item.detail_fg,
                item.rect,
                text,
                subpixel_lcd,
                false,
            );
            label_right = (dx - 10.0).max(item.rect.x + 8.0);
        }

        let label_clip = Rect::new(
            item.rect.x + 8.0,
            item.rect.y,
            (label_right - (item.rect.x + 8.0)).max(0.0),
            item.rect.height,
        );
        if label_clip.is_empty() {
            return;
        }

        if item.match_indices.is_empty() {
            text.shape_into(
                &item.label,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                label_clip.x,
                baseline_y,
                item.fg,
                label_clip,
                text,
                subpixel_lcd,
                false,
            );
        } else {
            self.emit_fuzzy_highlighted_label(
                &item.label,
                &item.match_indices,
                label_clip.x,
                baseline_y,
                item.fg,
                item.match_fg,
                label_clip,
                text,
                subpixel_lcd,
            );
        }
    }

    fn emit_completion_overlay(
        &mut self,
        comp: &CompletionOverlayFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.quads.push(QuadInstance::bordered(
            [
                comp.bounds.x,
                comp.bounds.y,
                comp.bounds.width,
                comp.bounds.height,
            ],
            comp.bg,
            comp.border_color,
            1.0,
            OVERLAY_CORNER_RADIUS_PX,
        ));

        let metrics = text.metrics();
        let badge_col_w = (metrics.cell_width * 5.2).max(38.0).round();

        for item in &comp.items {
            if let Some(bg) = item.bg {
                self.quads.push(QuadInstance::rounded(
                    item.rect.x,
                    item.rect.y,
                    item.rect.width,
                    item.rect.height,
                    bg,
                    CONTROL_CORNER_RADIUS_PX,
                ));
            }
            let baseline_y = compute_baseline_y(
                item.rect.y,
                item.rect.height,
                metrics.ascent,
                metrics.descent,
            );

            // Badge de categoria à esquerda (`fn`, `strc`, `mod`, ...).
            let badge_clip = Rect::new(
                item.rect.x + 6.0,
                item.rect.y,
                badge_col_w,
                item.rect.height,
            );
            text.shape_into(
                &item.kind_badge,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                badge_clip.x,
                baseline_y,
                item.badge_fg,
                badge_clip,
                text,
                subpixel_lcd,
                false,
            );

            // Detalhe secundário alinhado à direita (assinatura / auto-import).
            let mut label_right = item.rect.right() - 8.0;
            if let Some(ref detail) = item.detail
                && !detail.is_empty()
            {
                let dw = text.shape_into(detail, FontStyleKey::default(), &mut self.shaped_scratch);
                let dx = (item.rect.right() - 8.0 - dw).max(item.rect.x + badge_col_w + 16.0);
                self.emit_shaped_glyphs(
                    dx,
                    baseline_y,
                    item.detail_fg,
                    item.rect,
                    text,
                    subpixel_lcd,
                    false,
                );
                label_right = (dx - 8.0).max(item.rect.x + badge_col_w + 10.0);
            }

            let label_x = item.rect.x + badge_col_w + 10.0;
            let label_clip = Rect::new(
                label_x,
                item.rect.y,
                (label_right - label_x).max(0.0),
                item.rect.height,
            );
            if !label_clip.is_empty() {
                if item.match_indices.is_empty() {
                    text.shape_into(
                        &item.label,
                        FontStyleKey::default(),
                        &mut self.shaped_scratch,
                    );
                    self.emit_shaped_glyphs(
                        label_clip.x,
                        baseline_y,
                        item.fg,
                        label_clip,
                        text,
                        subpixel_lcd,
                        false,
                    );
                } else {
                    self.emit_fuzzy_highlighted_label(
                        &item.label,
                        &item.match_indices,
                        label_clip.x,
                        baseline_y,
                        item.fg,
                        item.match_fg,
                        label_clip,
                        text,
                        subpixel_lcd,
                    );
                }
            }
        }

        if let (Some(footer_text), Some(footer_rect)) = (&comp.footer_detail, comp.footer_rect) {
            self.quads.push(QuadInstance::solid(
                comp.bounds.x + 6.0,
                footer_rect.y - 1.0,
                (comp.bounds.width - 12.0).max(0.0),
                1.0,
                comp.border_color,
            ));
            let baseline_y = compute_baseline_y(
                footer_rect.y,
                footer_rect.height,
                metrics.ascent,
                metrics.descent,
            );
            text.shape_into(
                footer_text,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                footer_rect.x + 6.0,
                baseline_y,
                comp.footer_fg,
                footer_rect,
                text,
                subpixel_lcd,
                false,
            );
        }
    }

    fn emit_hover_card(
        &mut self,
        hover: &HoverCardFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.quads.push(QuadInstance::bordered(
            [
                hover.bounds.x,
                hover.bounds.y,
                hover.bounds.width,
                hover.bounds.height,
            ],
            hover.bg,
            hover.border_color,
            1.0,
            OVERLAY_CORNER_RADIUS_PX,
        ));

        let metrics = text.metrics();
        for line in &hover.lines {
            if line.is_code {
                self.quads.push(QuadInstance::rounded(
                    line.rect.x - 2.0,
                    line.rect.y,
                    line.rect.width + 4.0,
                    line.rect.height,
                    hover.code_bg,
                    2.0,
                ));
            }
            if line.text.is_empty() {
                continue;
            }
            let baseline_y = compute_baseline_y(
                line.rect.y,
                line.rect.height,
                metrics.ascent,
                metrics.descent,
            );
            text.shape_into(
                &line.text,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                line.rect.x,
                baseline_y,
                line.fg,
                line.rect,
                text,
                subpixel_lcd,
                false,
            );
        }
    }

    fn emit_signature_help_card(
        &mut self,
        sig: &SignatureHelpCardFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.quads.push(QuadInstance::bordered(
            [
                sig.bounds.x,
                sig.bounds.y,
                sig.bounds.width,
                sig.bounds.height,
            ],
            sig.bg,
            sig.border_color,
            1.0,
            OVERLAY_CORNER_RADIUS_PX,
        ));

        let metrics = text.metrics();
        let sig_baseline = compute_baseline_y(
            sig.signature_rect.y,
            sig.signature_rect.height,
            metrics.ascent,
            metrics.descent,
        );

        if let Some((a, b)) = sig.active_param_byte_range
            && a < b
            && b <= sig.signature_label.len()
            && sig.signature_label.is_char_boundary(a)
            && sig.signature_label.is_char_boundary(b)
        {
            let mut pen_x = sig.signature_rect.x;
            let segments = [
                (&sig.signature_label[..a], sig.fg, false),
                (&sig.signature_label[a..b], sig.active_param_fg, true),
                (&sig.signature_label[b..], sig.fg, false),
            ];
            for (seg, color, bold) in segments {
                if seg.is_empty() {
                    continue;
                }
                let adv = text.shape_into(
                    seg,
                    FontStyleKey {
                        bold,
                        italic: false,
                    },
                    &mut self.shaped_scratch,
                );
                self.emit_shaped_glyphs(
                    pen_x,
                    sig_baseline,
                    color,
                    sig.signature_rect,
                    text,
                    subpixel_lcd,
                    false,
                );
                pen_x += adv;
            }
        } else if !sig.signature_label.is_empty() {
            text.shape_into(
                &sig.signature_label,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                sig.signature_rect.x,
                sig_baseline,
                sig.fg,
                sig.signature_rect,
                text,
                subpixel_lcd,
                false,
            );
        }

        if let (Some(doc_line), Some(doc_rect)) = (&sig.doc_line, sig.doc_rect)
            && !doc_line.is_empty()
        {
            let doc_baseline =
                compute_baseline_y(doc_rect.y, doc_rect.height, metrics.ascent, metrics.descent);
            text.shape_into(doc_line, FontStyleKey::default(), &mut self.shaped_scratch);
            self.emit_shaped_glyphs(
                doc_rect.x,
                doc_baseline,
                sig.doc_fg,
                doc_rect,
                text,
                subpixel_lcd,
                false,
            );
        }
    }

    fn emit_rename_overlay(
        &mut self,
        rename: &RenameOverlayFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.quads.push(QuadInstance::bordered(
            [
                rename.bounds.x,
                rename.bounds.y,
                rename.bounds.width,
                rename.bounds.height,
            ],
            rename.bg,
            rename.border_color,
            1.0,
            OVERLAY_CORNER_RADIUS_PX,
        ));

        let metrics = text.metrics();
        let baseline_y = compute_baseline_y(
            rename.title_rect.y,
            rename.title_rect.height,
            metrics.ascent,
            metrics.descent,
        );
        text.shape_into(
            &rename.title,
            FontStyleKey::default(),
            &mut self.shaped_scratch,
        );
        self.emit_shaped_glyphs(
            rename.title_rect.x,
            baseline_y,
            rename.title_fg,
            rename.title_rect,
            text,
            subpixel_lcd,
            false,
        );

        self.emit_mini_input(&rename.input, text, subpixel_lcd);
    }

    fn emit_sidebar(
        &mut self,
        sidebar: &SidebarFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        if sidebar.bounds.is_empty() {
            return;
        }
        if let Some(ref search_panel) = sidebar.search_panel {
            self.emit_workspace_search_panel(search_panel, chrome, text, subpixel_lcd, true);
            if !sidebar.divider_rect.is_empty() {
                self.quads.push(QuadInstance::solid(
                    sidebar.divider_rect.x,
                    sidebar.divider_rect.y,
                    sidebar.divider_rect.width,
                    sidebar.divider_rect.height,
                    sidebar.divider_color,
                ));
            }
            return;
        }

        // 1. Pass 1: fundo da sidebar, separador do cabeçalho, acento de foco e divisor vertical de 1 px.
        self.quads.push(QuadInstance::solid(
            sidebar.bounds.x,
            sidebar.bounds.y,
            sidebar.bounds.width,
            sidebar.bounds.height,
            sidebar.background,
        ));
        if !sidebar.header_rect.is_empty() {
            self.quads.push(QuadInstance::solid(
                sidebar.header_rect.x,
                (sidebar.header_rect.bottom() - 1.0).max(sidebar.header_rect.y),
                sidebar.header_rect.width,
                1.0,
                sidebar.divider_color,
            ));
            if sidebar.is_focused {
                self.quads.push(QuadInstance::solid(
                    sidebar.header_rect.x,
                    sidebar.header_rect.y,
                    sidebar.header_rect.width,
                    2.0,
                    sidebar.accent_color,
                ));
            }
        }
        if !sidebar.divider_rect.is_empty() {
            self.quads.push(QuadInstance::solid(
                sidebar.divider_rect.x,
                sidebar.divider_rect.y,
                sidebar.divider_rect.width,
                sidebar.divider_rect.height,
                sidebar.divider_color,
            ));
        }

        let metrics = text.metrics();
        let sf = chrome.scale_factor.max(self.scale_factor).max(1.0);
        let pad_x = chrome.sidebar_pad_x;
        let indent_step = chrome.sidebar_indent_step;
        let chevron_slot_w = chrome.sidebar_chevron_w;

        // 2. Cabeçalho (título do workspace com `clip_rect` estrito e oclusão de overlays).
        if !sidebar.header_rect.is_empty() && !sidebar.header_title.is_empty() {
            let header_clip = Rect::new(
                sidebar.header_rect.x + pad_x,
                sidebar.header_rect.y,
                (sidebar.header_rect.width - pad_x * 2.0).max(0.0),
                sidebar.header_rect.height,
            );
            let baseline_y = compute_baseline_y(
                sidebar.header_rect.y,
                sidebar.header_rect.height,
                metrics.ascent,
                metrics.descent,
            );
            text.shape_into(
                &sidebar.header_title,
                FontStyleKey {
                    bold: true,
                    italic: false,
                },
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                header_clip.x,
                baseline_y,
                sidebar.header_fg,
                header_clip,
                text,
                subpixel_lcd,
                true,
            );
        }
        if let Some(tab) = sidebar.mode_tabs[1]
            && !tab.rect.is_empty()
        {
            self.quads.push(QuadInstance::bordered(
                [tab.rect.x, tab.rect.y, tab.rect.width, tab.rect.height],
                tab.bg,
                tab.border_color,
                1.0,
                CONTROL_CORNER_RADIUS_PX,
            ));
            let bw = text.shape_into(tab.label, FontStyleKey::default(), &mut self.shaped_scratch);
            let bx = tab.rect.x + (tab.rect.width - bw).max(0.0) * 0.5;
            let by =
                compute_baseline_y(tab.rect.y, tab.rect.height, metrics.ascent, metrics.descent);
            self.emit_shaped_glyphs(bx, by, tab.fg, tab.rect, text, subpixel_lcd, true);
        }

        // 3. Filtro rápido inline (`/`), quando ativo.
        if let Some(ref filter) = sidebar.filter_input {
            self.emit_mini_input_occluded(filter, text, subpixel_lcd, true);
        }

        // 4. Linhas visíveis recortadas estritamente a `sidebar.list_rect`.
        let guide_color = Rgba8::rgba(
            sidebar.divider_color.r,
            sidebar.divider_color.g,
            sidebar.divider_color.b,
            115,
        );
        for row in &sidebar.rows {
            let Some(clipped_row) = clip_rect(row.rect, sidebar.list_rect) else {
                continue;
            };

            if let Some(bg) = row.bg {
                self.quads.push(QuadInstance::solid(
                    clipped_row.x,
                    clipped_row.y,
                    clipped_row.width,
                    clipped_row.height,
                    bg,
                ));
                if row.is_selected && sidebar.is_focused {
                    self.quads.push(QuadInstance::solid(
                        clipped_row.x,
                        clipped_row.y,
                        (2.0 * sf).round().max(2.0),
                        clipped_row.height,
                        sidebar.accent_color,
                    ));
                }
            }

            // Guias verticais sutis de indentação por nível.
            for lvl in 0..row.depth {
                let gx = sidebar.list_rect.x + pad_x + f32::from(lvl) * indent_step + 4.0 * sf;
                if gx + 1.0 < clipped_row.right() {
                    self.quads.push(QuadInstance::solid(
                        gx,
                        clipped_row.y,
                        1.0,
                        clipped_row.height,
                        guide_color,
                    ));
                }
            }

            let baseline_y =
                compute_baseline_y(row.rect.y, row.rect.height, metrics.ascent, metrics.descent);
            let row_geom = compute_sidebar_row_geometry(
                chrome,
                sidebar.list_rect,
                row.rect,
                row.depth,
                row.git_badge.is_some(),
            );
            let item_x = row_geom.chevron_x;

            // Chevron `▸`/`▾` (pastas) ou marcador de symlink `↪`/`⊗`.
            if row.is_dir || row.is_symlink {
                let marker = if row.is_cycle {
                    "⊗"
                } else if row.is_dir {
                    if row.is_expanded { "▾" } else { "▸" }
                } else {
                    "↪"
                };
                let marker_w =
                    text.shape_into(marker, FontStyleKey::default(), &mut self.shaped_scratch);
                let mx = item_x + (chevron_slot_w - marker_w).max(0.0) * 0.5;
                self.emit_shaped_glyphs(
                    mx,
                    baseline_y,
                    row.chevron_fg,
                    clipped_row,
                    text,
                    subpixel_lcd,
                    true,
                );
            }

            // Badge de status Git alinhado à direita (`M`, `A`, `D`, `U`, `!`).
            if let Some((badge_ch, badge_color)) = row.git_badge {
                let mut tmp = [0u8; 4];
                let badge_str = badge_ch.encode_utf8(&mut tmp);
                let bw = text.shape_into(
                    badge_str,
                    FontStyleKey {
                        bold: true,
                        italic: false,
                    },
                    &mut self.shaped_scratch,
                );
                let bx = (sidebar.list_rect.right() - pad_x - bw).max(row_geom.label_x);
                self.emit_shaped_glyphs(
                    bx,
                    baseline_y,
                    badge_color,
                    clipped_row,
                    text,
                    subpixel_lcd,
                    true,
                );
            }

            // Nome do arquivo/pasta com `clip_rect` estrito antes do badge Git.
            let label_x = row_geom.label_x;
            let label_max_w = (row_geom.label_limit_x - label_x).max(0.0);
            if label_max_w > 1.0
                && let Some(label_clip) = clip_rect(
                    Rect::new(label_x, row.rect.y, label_max_w, row.rect.height),
                    sidebar.list_rect,
                )
            {
                if !row.match_indices.is_empty() {
                    self.emit_fuzzy_highlighted_label_occluded(
                        &row.label,
                        &row.match_indices,
                        label_x,
                        baseline_y,
                        row.fg,
                        sidebar.match_fg,
                        label_clip,
                        text,
                        subpixel_lcd,
                        true,
                    );
                } else {
                    let style = FontStyleKey {
                        bold: row.is_dir,
                        italic: row.is_symlink,
                    };
                    text.shape_into(&row.label, style, &mut self.shaped_scratch);
                    self.emit_shaped_glyphs(
                        label_x,
                        baseline_y,
                        row.fg,
                        label_clip,
                        text,
                        subpixel_lcd,
                        true,
                    );
                }
            }
        }

        // 5. Scrollbar vertical da sidebar (Pass 1).
        if let Some(sb) = sidebar.scrollbar_v {
            if !sb.track_rect.is_empty() {
                self.quads.push(QuadInstance::solid(
                    sb.track_rect.x,
                    sb.track_rect.y,
                    sb.track_rect.width,
                    sb.track_rect.height,
                    sb.track_color,
                ));
            }
            if !sb.thumb_rect.is_empty() {
                let radius = (sb.thumb_rect.width * 0.45).min(4.0);
                self.quads.push(QuadInstance::rounded(
                    sb.thumb_rect.x,
                    sb.thumb_rect.y,
                    sb.thumb_rect.width,
                    sb.thumb_rect.height,
                    sb.thumb_color,
                    radius,
                ));
            }
        }
    }

    fn emit_file_op_prompt_overlay(
        &mut self,
        prompt: &FileOpPromptFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.quads.push(QuadInstance::bordered(
            [
                prompt.bounds.x,
                prompt.bounds.y,
                prompt.bounds.width,
                prompt.bounds.height,
            ],
            prompt.bg,
            prompt.border_color,
            1.5,
            OVERLAY_CORNER_RADIUS_PX,
        ));

        let metrics = text.metrics();
        let title_base = compute_baseline_y(
            prompt.title_rect.y,
            prompt.title_rect.height,
            metrics.ascent,
            metrics.descent,
        );
        text.shape_into(
            &prompt.title,
            FontStyleKey {
                bold: true,
                italic: false,
            },
            &mut self.shaped_scratch,
        );
        self.emit_shaped_glyphs(
            prompt.title_rect.x,
            title_base,
            prompt.title_fg,
            prompt.title_rect,
            text,
            subpixel_lcd,
            false,
        );

        let msg_base = compute_baseline_y(
            prompt.message_rect.y,
            prompt.message_rect.height,
            metrics.ascent,
            metrics.descent,
        );
        text.shape_into(
            &prompt.message,
            FontStyleKey::default(),
            &mut self.shaped_scratch,
        );
        self.emit_shaped_glyphs(
            prompt.message_rect.x,
            msg_base,
            prompt.message_fg,
            prompt.message_rect,
            text,
            subpixel_lcd,
            false,
        );

        if let Some(ref input) = prompt.input {
            self.emit_mini_input(input, text, subpixel_lcd);
        }

        if let (Some(err_text), Some(err_rect)) = (&prompt.error, prompt.error_rect) {
            let err_base =
                compute_baseline_y(err_rect.y, err_rect.height, metrics.ascent, metrics.descent);
            text.shape_into(err_text, FontStyleKey::default(), &mut self.shaped_scratch);
            self.emit_shaped_glyphs(
                err_rect.x,
                err_base,
                prompt.error_fg,
                err_rect,
                text,
                subpixel_lcd,
                false,
            );
        }

        self.emit_overlay_buttons(&prompt.buttons, text, subpixel_lcd);
    }

    fn emit_dirty_confirm_overlay(
        &mut self,
        dc: &DirtyConfirmOverlayFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.quads.push(QuadInstance::bordered(
            [dc.bounds.x, dc.bounds.y, dc.bounds.width, dc.bounds.height],
            dc.bg,
            dc.border_color,
            1.5,
            OVERLAY_CORNER_RADIUS_PX,
        ));

        let metrics = text.metrics();
        let title_base = compute_baseline_y(
            dc.title_rect.y,
            dc.title_rect.height,
            metrics.ascent,
            metrics.descent,
        );
        text.shape_into(
            &dc.title,
            FontStyleKey {
                bold: true,
                italic: false,
            },
            &mut self.shaped_scratch,
        );
        self.emit_shaped_glyphs(
            dc.title_rect.x,
            title_base,
            dc.title_fg,
            dc.title_rect,
            text,
            subpixel_lcd,
            false,
        );

        let msg_base = compute_baseline_y(
            dc.message_rect.y,
            dc.message_rect.height,
            metrics.ascent,
            metrics.descent,
        );
        text.shape_into(
            &dc.message,
            FontStyleKey::default(),
            &mut self.shaped_scratch,
        );
        self.emit_shaped_glyphs(
            dc.message_rect.x,
            msg_base,
            dc.message_fg,
            dc.message_rect,
            text,
            subpixel_lcd,
            false,
        );

        self.emit_overlay_buttons(&dc.buttons, text, subpixel_lcd);
    }

    fn emit_path_picker_overlay(
        &mut self,
        pp: &PathPickerOverlayFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.quads.push(QuadInstance::bordered(
            [pp.bounds.x, pp.bounds.y, pp.bounds.width, pp.bounds.height],
            pp.bg,
            pp.border_color,
            1.0,
            OVERLAY_CORNER_RADIUS_PX,
        ));

        let metrics = text.metrics();
        let title_base = compute_baseline_y(
            pp.title_rect.y,
            pp.title_rect.height,
            metrics.ascent,
            metrics.descent,
        );
        text.shape_into(
            &pp.title,
            FontStyleKey {
                bold: true,
                italic: false,
            },
            &mut self.shaped_scratch,
        );
        self.emit_shaped_glyphs(
            pp.title_rect.x,
            title_base,
            pp.title_fg,
            pp.title_rect,
            text,
            subpixel_lcd,
            false,
        );

        self.emit_mini_input(&pp.input, text, subpixel_lcd);

        if !pp.status_text.is_empty() && !pp.status_rect.is_empty() {
            let status_base = compute_baseline_y(
                pp.status_rect.y,
                pp.status_rect.height,
                metrics.ascent,
                metrics.descent,
            );
            let sw = text.shape_into(
                &pp.status_text,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            let sx = (pp.status_rect.right() - sw - 4.0).max(pp.status_rect.x);
            self.emit_shaped_glyphs(
                sx,
                status_base,
                pp.status_fg,
                pp.status_rect,
                text,
                subpixel_lcd,
                false,
            );
        }

        if let (Some(err_text), Some(err_rect)) = (&pp.error, pp.error_rect) {
            let err_base =
                compute_baseline_y(err_rect.y, err_rect.height, metrics.ascent, metrics.descent);
            text.shape_into(err_text, FontStyleKey::default(), &mut self.shaped_scratch);
            self.emit_shaped_glyphs(
                err_rect.x,
                err_base,
                pp.error_fg,
                err_rect,
                text,
                subpixel_lcd,
                false,
            );
        }

        for item in &pp.items {
            self.emit_picker_item_row(item, text, subpixel_lcd);
        }

        self.emit_overlay_buttons(&pp.buttons, text, subpixel_lcd);
    }

    fn emit_pane_conflict_banner(
        &mut self,
        banner: &PaneConflictBannerFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        if banner.bounds.is_empty() {
            return;
        }
        self.quads.push(QuadInstance::solid(
            banner.bounds.x,
            banner.bounds.y,
            banner.bounds.width,
            banner.bounds.height,
            banner.bg,
        ));
        self.quads.push(QuadInstance::solid(
            banner.bounds.x,
            (banner.bounds.bottom() - 1.0).max(banner.bounds.y),
            banner.bounds.width,
            1.0,
            banner.border_color,
        ));

        let metrics = text.metrics();
        if !banner.message_rect.is_empty() {
            let baseline_y = compute_baseline_y(
                banner.message_rect.y,
                banner.message_rect.height,
                metrics.ascent,
                metrics.descent,
            );
            text.shape_into(
                banner.message,
                FontStyleKey {
                    bold: true,
                    italic: false,
                },
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                banner.message_rect.x,
                baseline_y,
                banner.fg,
                banner.message_rect,
                text,
                subpixel_lcd,
                false,
            );
        }

        let count = usize::from(banner.button_count).min(banner.buttons.len());
        for btn in &banner.buttons[..count] {
            if btn.rect.is_empty() {
                continue;
            }
            self.quads.push(QuadInstance::bordered(
                [btn.rect.x, btn.rect.y, btn.rect.width, btn.rect.height],
                btn.bg,
                btn.border_color,
                1.0,
                CONTROL_CORNER_RADIUS_PX,
            ));
            let bw = text.shape_into(btn.label, FontStyleKey::default(), &mut self.shaped_scratch);
            let bx = btn.rect.x + (btn.rect.width - bw).max(0.0) * 0.5;
            let by =
                compute_baseline_y(btn.rect.y, btn.rect.height, metrics.ascent, metrics.descent);
            self.emit_shaped_glyphs(bx, by, btn.fg, btn.rect, text, subpixel_lcd, false);
        }
    }

    fn emit_overlay_buttons(
        &mut self,
        buttons: &[OverlayButtonVisual],
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let metrics = text.metrics();
        for btn in buttons {
            self.quads.push(QuadInstance::bordered(
                [btn.rect.x, btn.rect.y, btn.rect.width, btn.rect.height],
                btn.bg,
                btn.border_color,
                if btn.is_active { 1.5 } else { 1.0 },
                CONTROL_CORNER_RADIUS_PX,
            ));
            let bw = text.shape_into(
                &btn.label,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            let bx = btn.rect.x + (btn.rect.width - bw).max(0.0) * 0.5;
            let by =
                compute_baseline_y(btn.rect.y, btn.rect.height, metrics.ascent, metrics.descent);
            self.emit_shaped_glyphs(bx, by, btn.fg, btn.rect, text, subpixel_lcd, false);
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn emit_fuzzy_highlighted_label_occluded(
        &mut self,
        label: &str,
        match_indices: &[u32],
        start_x: f32,
        baseline_y: f32,
        fg: Rgba8,
        match_fg: Rgba8,
        clip: Rect,
        text: &mut TextSystem,
        subpixel_lcd: bool,
        occlude_by_overlays: bool,
    ) {
        let mut pen_x = start_x;
        let mut run_start = 0usize;
        let mut run_matched = false;
        let mut has_run = false;

        for (char_idx, (byte_idx, _)) in label.char_indices().enumerate() {
            let is_match = match_indices.binary_search(&(char_idx as u32)).is_ok();
            if !has_run {
                run_start = byte_idx;
                run_matched = is_match;
                has_run = true;
            } else if is_match != run_matched {
                let slice = &label[run_start..byte_idx];
                let style = FontStyleKey {
                    bold: run_matched,
                    italic: false,
                };
                let adv = text.shape_into(slice, style, &mut self.shaped_scratch);
                self.emit_shaped_glyphs(
                    pen_x,
                    baseline_y,
                    if run_matched { match_fg } else { fg },
                    clip,
                    text,
                    subpixel_lcd,
                    occlude_by_overlays,
                );
                pen_x += adv;
                run_start = byte_idx;
                run_matched = is_match;
            }
        }
        if has_run && run_start < label.len() {
            let slice = &label[run_start..];
            let style = FontStyleKey {
                bold: run_matched,
                italic: false,
            };
            text.shape_into(slice, style, &mut self.shaped_scratch);
            self.emit_shaped_glyphs(
                pen_x,
                baseline_y,
                if run_matched { match_fg } else { fg },
                clip,
                text,
                subpixel_lcd,
                occlude_by_overlays,
            );
        }
    }

    pub(crate) fn emit_mini_input_occluded(
        &mut self,
        input: &MiniInputVisual,
        text: &mut TextSystem,
        subpixel_lcd: bool,
        occlude_by_overlays: bool,
    ) {
        self.quads.push(QuadInstance::bordered(
            [
                input.box_rect.x,
                input.box_rect.y,
                input.box_rect.width,
                input.box_rect.height,
            ],
            input.bg,
            input.border_color,
            if input.is_focused { 1.5 } else { 1.0 },
            CONTROL_CORNER_RADIUS_PX,
        ));

        if let Some(sel_rect) = input.selection_rect {
            self.quads.push(QuadInstance::rounded(
                sel_rect.x,
                sel_rect.y,
                sel_rect.width,
                sel_rect.height,
                input.selection_color,
                SELECTION_CORNER_RADIUS_PX,
            ));
        }

        if input.is_focused
            && self.cursor_visible
            && let Some(cursor_rect) = input.cursor_rect
        {
            self.quads.push(QuadInstance::rounded(
                cursor_rect.x,
                cursor_rect.y,
                cursor_rect.width,
                cursor_rect.height,
                input.cursor_color,
                CURSOR_CORNER_RADIUS_PX,
            ));
        }

        let metrics = text.metrics();
        let baseline_y = compute_baseline_y(
            input.text_rect.y,
            input.text_rect.height,
            metrics.ascent,
            metrics.descent,
        );
        let (display_str, color) = if input.text.is_empty() {
            (input.placeholder.as_str(), input.placeholder_fg)
        } else {
            (input.text.as_str(), input.fg)
        };
        if !display_str.is_empty() {
            text.shape_into(
                display_str,
                FontStyleKey::default(),
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                input.text_rect.x,
                baseline_y,
                color,
                input.text_rect,
                text,
                subpixel_lcd,
                occlude_by_overlays,
            );
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn emit_fuzzy_highlighted_label(
        &mut self,
        label: &str,
        match_indices: &[u32],
        start_x: f32,
        baseline_y: f32,
        fg: Rgba8,
        match_fg: Rgba8,
        clip: Rect,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.emit_fuzzy_highlighted_label_occluded(
            label,
            match_indices,
            start_x,
            baseline_y,
            fg,
            match_fg,
            clip,
            text,
            subpixel_lcd,
            false,
        );
    }

    fn emit_mini_input(
        &mut self,
        input: &MiniInputVisual,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        self.emit_mini_input_occluded(input, text, subpixel_lcd, false);
    }

    fn emit_status_bar(
        &mut self,
        status: &StatusBarFrame,
        chrome: &ChromeMetrics,
        divider_color: Rgba8,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        if status.rect.is_empty() {
            return;
        }
        let bg = status.style.bg.unwrap_or(Rgba8::from_hex_rgb(0x101216));
        self.quads.push(QuadInstance::solid(
            status.rect.x,
            status.rect.y,
            status.rect.width,
            status.rect.height,
            bg,
        ));
        self.quads.push(QuadInstance::solid(
            status.rect.x,
            status.rect.y,
            status.rect.width,
            1.0,
            divider_color,
        ));

        let metrics = text.metrics();
        let baseline_y = compute_baseline_y(
            status.rect.y,
            status.rect.height,
            metrics.ascent,
            metrics.descent,
        );
        let style_key = FontStyleKey::from_style_attrs(status.style.attrs);

        format_status_bar_segments(status, &mut self.scratch_left, &mut self.scratch_right);

        let pad_x = chrome.status_bar_pad_x;
        let right_width = text.shape_into(&self.scratch_right, style_key, &mut self.shaped_scratch);
        let right_x = (status.rect.right() - pad_x - right_width).max(status.rect.x + pad_x);
        self.emit_shaped_glyphs(
            right_x,
            baseline_y,
            status.style.fg,
            status.rect,
            text,
            subpixel_lcd,
            true,
        );

        let left_clip_w = (right_x - pad_x - status.rect.x).max(0.0);
        if left_clip_w > 0.0 {
            let left_clip = Rect::new(
                status.rect.x,
                status.rect.y,
                left_clip_w,
                status.rect.height,
            );
            let mut cursor_x = status.rect.x + pad_x;

            // Indicador visual de Workspace Trust (`[⚠ Restricted]` / `[⚠ Stale Config]`),
            // destacado em `warning_fg` ou `error_fg` no mesmo Pass 2 (zero draw call extra).
            if let Some(badge) = status.trust_state.status_badge() {
                let badge_color = match status.trust_state {
                    TrustState::StaleConfig => status.error_fg,
                    TrustState::Restricted | TrustState::Trusted => status.warning_fg,
                };
                let badge_w = text.shape_into(badge, style_key, &mut self.shaped_scratch);
                self.emit_shaped_glyphs(
                    cursor_x,
                    baseline_y,
                    badge_color,
                    left_clip,
                    text,
                    subpixel_lcd,
                    true,
                );
                cursor_x += badge_w + chrome.status_bar_badge_gap;
            }

            let left_w = text.shape_into(&self.scratch_left, style_key, &mut self.shaped_scratch);
            if cursor_x < left_clip.right() {
                let doc_clip = Rect::new(
                    cursor_x,
                    status.rect.y,
                    (left_clip.right() - cursor_x).max(0.0),
                    status.rect.height,
                );
                self.emit_shaped_glyphs(
                    cursor_x,
                    baseline_y,
                    status.style.fg,
                    doc_clip,
                    text,
                    subpixel_lcd,
                    true,
                );
            }

            // Diagnóstico de erro em `config.toml` destacado em `status.error_fg`.
            if let Some(ref cfg_err) = status.config_error {
                let err_x = cursor_x + left_w + chrome.status_bar_err_gap;
                if err_x < left_clip.right() {
                    let err_clip = Rect::new(
                        err_x,
                        status.rect.y,
                        (left_clip.right() - err_x).max(0.0),
                        status.rect.height,
                    );
                    text.shape_into(cfg_err, style_key, &mut self.shaped_scratch);
                    self.emit_shaped_glyphs(
                        err_x,
                        baseline_y,
                        status.error_fg,
                        err_clip,
                        text,
                        subpixel_lcd,
                        true,
                    );
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn emit_shaped_glyphs(
        &mut self,
        origin_x: f32,
        baseline_y: f32,
        color: Rgba8,
        clip: Rect,
        text: &mut TextSystem,
        subpixel_lcd: bool,
        occlude_by_overlays: bool,
    ) {
        if clip.is_empty() || self.shaped_scratch.is_empty() {
            return;
        }

        let mut pen_x = origin_x;
        let baseline = baseline_y.round();

        for i in 0..self.shaped_scratch.len() {
            let sg = self.shaped_scratch[i];
            let gx = pen_x + sg.x_offset;
            let gy = baseline - sg.y_offset;
            pen_x += sg.x_advance;

            if gx + sg.x_advance + 64.0 < clip.x || gx - 64.0 > clip.right() {
                continue;
            }

            let Some(cached) =
                text.get_or_rasterize_glyph(sg.font_id, sg.glyph_id, gx, subpixel_lcd, color)
            else {
                continue;
            };

            let quad_x = gx.floor() + f32::from(cached.left);
            let quad_y = gy - f32::from(cached.top);
            let quad_w = f32::from(cached.width);
            let quad_h = f32::from(cached.height);

            // Oclusão em CPU contra retângulos opacos de overlays: evita vazamento de
            // glifos de fundo sobre painéis flutuantes no Pass 2 sem criar draw calls extras.
            if occlude_by_overlays
                && !self.overlay_occluders.is_empty()
                && rect_intersects_any(
                    Rect::new(quad_x, quad_y, quad_w, quad_h),
                    &self.overlay_occluders,
                )
            {
                continue;
            }

            if let Some((clipped_pos, clipped_uv)) = clip_glyph_rect(
                [quad_x, quad_y, quad_w, quad_h],
                cached.uv_rect,
                cached.kind,
                clip,
            ) {
                self.glyphs.push(GlyphInstance::new(
                    clipped_pos,
                    clipped_uv,
                    color,
                    cached.kind,
                ));
            }
        }
    }
}

#[inline]
fn rect_intersects_any(r: Rect, occluders: &[Rect]) -> bool {
    for &o in occluders {
        if r.x < o.right() && r.right() > o.x && r.y < o.bottom() && r.bottom() > o.y {
            return true;
        }
    }
    false
}

#[inline]
pub(crate) fn compute_baseline_y(row_y: f32, row_height: f32, ascent: f32, descent: f32) -> f32 {
    let text_h = ascent + descent;
    let vertical_pad = ((row_height - text_h) * 0.5).max(0.0);
    row_y + vertical_pad + ascent
}

#[inline]
fn apply_dim(color: Rgba8, attrs: StyleAttrs) -> Rgba8 {
    if attrs.contains(StyleAttrs::DIM) {
        Rgba8::rgba(
            color.r,
            color.g,
            color.b,
            ((u16::from(color.a) * 165) / 255) as u8,
        )
    } else {
        color
    }
}

#[inline]
pub(crate) fn clip_rect(rect: Rect, clip: Rect) -> Option<Rect> {
    let x0 = rect.x.max(clip.x);
    let y0 = rect.y.max(clip.y);
    let x1 = rect.right().min(clip.right());
    let y1 = rect.bottom().min(clip.bottom());
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
    }
}

/// Recorta um glifo contra `clip`, ajustando proporcionalmente `atlas_uv_rect`
/// (respeitando passos de 3 texels horizontais para máscaras `SubpixelLcd`).
fn clip_glyph_rect(
    pos_size: [f32; 4],
    uv_rect: [u16; 4],
    kind: GlyphAtlasKind,
    clip: Rect,
) -> Option<([f32; 4], [u16; 4])> {
    let [x, y, w, h] = pos_size;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }

    let x0 = x.max(clip.x);
    let y0 = y.max(clip.y);
    let x1 = (x + w).min(clip.right());
    let y1 = (y + h).min(clip.bottom());
    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    if (x0 - x).abs() < 1e-4
        && (y0 - y).abs() < 1e-4
        && (x1 - (x + w)).abs() < 1e-4
        && (y1 - (y + h)).abs() < 1e-4
    {
        return Some((pos_size, uv_rect));
    }

    let uv_x_min = f32::from(uv_rect[0]);
    let uv_y_min = f32::from(uv_rect[1]);
    let uv_x_max = f32::from(uv_rect[2]);
    let uv_y_max = f32::from(uv_rect[3]);

    let tx0 = ((x0 - x) / w).clamp(0.0, 1.0);
    let tx1 = ((x1 - x) / w).clamp(0.0, 1.0);
    let ty0 = ((y0 - y) / h).clamp(0.0, 1.0);
    let ty1 = ((y1 - y) / h).clamp(0.0, 1.0);

    let (nu0, nu1) = if kind == GlyphAtlasKind::SubpixelLcd {
        let total_px = ((uv_x_max - uv_x_min) / 3.0).round().max(1.0);
        let px_start = (tx0 * total_px).floor();
        let px_end = (tx1 * total_px).ceil().max(px_start + 1.0).min(total_px);
        (
            (uv_x_min + px_start * 3.0).round() as u16,
            (uv_x_min + px_end * 3.0).round() as u16,
        )
    } else {
        (
            (uv_x_min + (uv_x_max - uv_x_min) * tx0).round() as u16,
            (uv_x_min + (uv_x_max - uv_x_min) * tx1).round() as u16,
        )
    };

    let nv0 = (uv_y_min + (uv_y_max - uv_y_min) * ty0).round() as u16;
    let nv1 = (uv_y_min + (uv_y_max - uv_y_min) * ty1).round() as u16;

    if nu1 <= nu0 || nv1 <= nv0 {
        return None;
    }

    Some(([x0, y0, x1 - x0, y1 - y0], [nu0, nv0, nu1, nv1]))
}
