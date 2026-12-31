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
    FoldIndicator, GitGutterMarkerKind, MiniInputVisual, OverlayFrame, PaneRenderFrame, Rect,
    RenderFrame, Rgba8, StyleAttrs,
    chrome_layout::{CONTROL_CORNER_RADIUS_PX, ChromeMetrics, compute_gutter_slots},
};
use koda_text::VisualSpanKind;

use crate::backend::{RenderError, SurfaceBackend};
use crate::label::Align;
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
    pub(crate) glyphs: Vec<GlyphInstance>,
    pub(crate) overlay_occluders: Vec<Rect>,
    pub(crate) scratch_left: String,
    pub(crate) scratch_right: String,
    pub(crate) shaped_scratch: Vec<ShapedGlyph>,
    pub(crate) ellipsis_scratch: Vec<ShapedGlyph>,
    pub(crate) cursor_visible: bool,
    pub(crate) scale_factor: f32,
    pub(crate) welcome_motion: Option<(f32, [f32; 8])>,
    #[cfg(feature = "agents")]
    pub(crate) agent_heights_scratch: Vec<f32>,
    #[cfg(feature = "agents")]
    pub(crate) agent_draft_rows: Vec<core::ops::Range<usize>>,
    /// Linhas quebradas devolvidas pelo painel, prontas para o próximo quadro.
    #[cfg(feature = "agents")]
    pub(crate) agent_rows: Vec<Vec<core::ops::Range<usize>>>,
    #[cfg(feature = "agents")]
    pub(crate) agent_title: String,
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
            ellipsis_scratch: Vec::with_capacity(4),
            cursor_visible: true,
            scale_factor: 1.0,
            welcome_motion: None,
            #[cfg(feature = "agents")]
            agent_heights_scratch: Vec::with_capacity(64),
            #[cfg(feature = "agents")]
            agent_draft_rows: Vec::with_capacity(16),
            #[cfg(feature = "agents")]
            agent_rows: Vec::with_capacity(8),
            #[cfg(feature = "agents")]
            agent_title: String::new(),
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
        self.build_with(
            frame,
            #[cfg(feature = "agents")]
            None,
            text,
            subpixel_lcd,
        );
        (&self.quads, &self.glyphs)
    }

    /// Monta a mesma cena com o painel de Agentes, quando aberto, sob os overlays.
    pub(crate) fn build_with(
        &mut self,
        frame: &RenderFrame,
        #[cfg(feature = "agents")] mut agents: Option<(
            &koda_agent_ui::View,
            &mut crate::AgentPaintFeedback,
        )>,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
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
        if let Some(ref tip) = frame.tooltip
            && !tip.bounds.is_empty()
        {
            self.overlay_occluders.push(tip.bounds);
        }
        #[cfg(feature = "agents")]
        if let Some((view, _)) = &agents {
            self.cover_with_agents(view, frame);
        }

        // 0. Barra lateral ortogonal do Explorador de Arquivos (`SidebarDock` — mesmos 2 draw calls).
        if let Some(ref sidebar) = frame.sidebar {
            self.emit_sidebar(sidebar, &frame.chrome, text, subpixel_lcd);
        }

        // 1. Painéis folha BSP (texto, gutter, busca, seleções, cursores, scrollbar).
        for pane in &frame.panes {
            self.emit_pane(pane, &frame.chrome, text, subpixel_lcd);
        }
        for term in &frame.terminal_panes {
            self.emit_term_pane(term, text, subpixel_lcd);
        }
        for page in &frame.settings_pages {
            self.emit_settings_page(page, &frame.chrome, text, subpixel_lcd);
        }
        if let Some(ref welcome) = frame.welcome {
            self.emit_welcome(
                welcome,
                &frame.chrome,
                frame.clear_color,
                text,
                subpixel_lcd,
            );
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

        if let Some(line) = frame.divider_highlight {
            let r = line.rect;
            self.quads
                .push(QuadInstance::solid(r.x, r.y, r.width, r.height, line.color));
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

        // 4b. Barra superior (menus e ações frequentes).
        if let Some(ref bar) = frame.top_bar {
            self.emit_top_bar(bar, &frame.chrome, text, subpixel_lcd);
            #[cfg(feature = "agents")]
            self.emit_agent_launcher(bar, text, agents.as_ref().map(|(view, _)| *view));
        }
        #[cfg(feature = "agents")]
        if let Some((view, feedback)) = agents.as_mut() {
            self.emit_agents(view, feedback, frame, text, subpixel_lcd);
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
                OverlayFrame::Menu(m) => {
                    if m.menu == koda_core::menu::MenuId::WorkspaceTrust {
                        self.quads.push(QuadInstance::solid(
                            0.0,
                            0.0,
                            frame.viewport_px.0,
                            frame.viewport_px.1,
                            Rgba8::rgba(0, 0, 0, 115),
                        ));
                    }
                    self.emit_menu_overlay(m, &frame.chrome, text, subpixel_lcd);
                }
            }
        }

        // 6. Dica flutuante (*tooltip*) acima de tudo.
        if let Some(ref tip) = frame.tooltip {
            self.emit_tooltip(tip, text, subpixel_lcd);
        }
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

    fn emit_pane(
        &mut self,
        pane: &PaneRenderFrame,
        chrome: &ChromeMetrics,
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
        }

        if let Some(ref banner) = pane.conflict_banner {
            self.emit_pane_conflict_banner(banner, text, subpixel_lcd);
        }

        let metrics = text.metrics();

        // 2. Destaque de linha ativa e números de linha no gutter.
        for (index, row) in pane.rows.iter().enumerate() {
            // A faixa da linha ativa atravessa calha e código como uma peça só.
            let row_x = if pane.gutter_rect.is_empty() {
                pane.text_rect.x
            } else {
                pane.gutter_rect.x
            };
            let row_area = Rect::new(
                row_x,
                pane.text_rect.y,
                pane.text_rect.right() - row_x,
                pane.text_rect.height,
            );
            let review = pane.review_rows.contains(&row.logical_row);
            if (row.is_active_line || review)
                && let Some(clipped) = clip_rect(
                    Rect::new(row_x, row.y, row_area.width, row.height),
                    row_area,
                )
            {
                self.quads.push(QuadInstance::solid(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    if review {
                        pane.review_bg
                    } else {
                        pane.active_line_bg
                    },
                ));
            }

            let baseline_y = compute_baseline_y(row.y, row.height, metrics.ascent, metrics.descent);

            if row.wrap_subrow == 0 && !pane.gutter_rect.is_empty() {
                let fold_slots = compute_gutter_slots(chrome, pane.gutter_rect);
                self.scratch_left.clear();
                if let Some(&pair) = pane.diff_numbers.get(index) {
                    crate::diff_scene::write_diff_numbers(
                        &mut self.scratch_left,
                        pair,
                        pane.diff_digits,
                    );
                } else {
                    let _ = write!(self.scratch_left, "{}", row.logical_row.saturating_add(1));
                }

                let style = FontStyleKey::code(row.is_active_line);
                let color = if row.is_active_line {
                    pane.gutter_active_fg
                } else {
                    pane.gutter_fg
                };

                let num_width =
                    text.shape_into(&self.scratch_left, style, &mut self.shaped_scratch);
                let num_x = (fold_slots.fold_hit_x - chrome.gutter_number_gap() - num_width)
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
        self.emit_navigation(pane, text, subpixel_lcd);
        self.emit_line_fills(pane);
        self.emit_diff_bars(pane, text, subpixel_lcd);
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

        // 8. Barra de rolagem vertical (thumb minimalista via SDF).
        if let Some(sb) = pane.scrollbar_v
            && !sb.thumb_rect.is_empty()
        {
            let r = sb.thumb_rect;
            let sf = self.scale_factor.max(1.0);
            let w = r.width.min((6.0 * sf).round()).max(3.0);
            let x = (r.x + (r.width - w) * 0.5).round();
            self.quads.push(QuadInstance::rounded(
                x,
                r.y,
                w,
                r.height,
                sb.thumb_color,
                (w * 0.5).min(4.0),
            ));
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn emit_fuzzy_highlighted_label_occluded(
        &mut self,
        label: &str,
        match_indices: &[u32],
        ui: bool,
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
                    ui,
                    ..FontStyleKey::default()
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
                ui,
                ..FontStyleKey::default()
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

        // O texto digitado segue a fonte de código, a mesma do hit-testing do cursor.
        if input.text.is_empty() {
            // Folga para o cursor não cobrir a primeira letra da dica.
            let gap = (3.0 * self.scale_factor.max(1.0)).round();
            let r = input.text_rect;
            let r = Rect::new(r.x + gap, r.y, (r.width - gap).max(0.0), r.height);
            self.emit_label(
                text,
                &input.placeholder,
                FontStyleKey::UI,
                r,
                Align::Left,
                input.placeholder_fg,
                subpixel_lcd,
                occlude_by_overlays,
            );
        } else {
            let baseline_y = text.baseline_in(input.text_rect, false);
            text.shape_into(
                &input.text,
                FontStyleKey::code(false),
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                input.text_rect.x,
                baseline_y,
                input.fg,
                input.text_rect,
                text,
                subpixel_lcd,
                occlude_by_overlays,
            );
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
        self.emit_scaled_glyphs(
            origin_x,
            baseline_y,
            color,
            clip,
            text,
            subpixel_lcd,
            occlude_by_overlays,
            1.0,
        );
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn emit_scaled_glyphs(
        &mut self,
        origin_x: f32,
        baseline_y: f32,
        color: Rgba8,
        clip: Rect,
        text: &mut TextSystem,
        subpixel_lcd: bool,
        occlude_by_overlays: bool,
        scale: f32,
    ) {
        if clip.is_empty() || self.shaped_scratch.is_empty() {
            return;
        }

        let mut pen_x = origin_x;
        let baseline = baseline_y.round();

        for i in 0..self.shaped_scratch.len() {
            let sg = self.shaped_scratch[i];
            let gx = pen_x + sg.x_offset * scale;
            let gy = baseline - sg.y_offset * scale;
            pen_x += sg.x_advance * scale;

            if gx + sg.x_advance * scale + 64.0 < clip.x || gx - 64.0 > clip.right() {
                continue;
            }

            let Some(cached) = text.get_or_rasterize_scaled_glyph(
                sg.font_id,
                sg.glyph_id,
                gx,
                subpixel_lcd,
                color,
                scale,
            ) else {
                continue;
            };

            let quad_x = gx.floor() + f32::from(cached.left);
            let quad_y = gy - f32::from(cached.top);
            let quad_w = f32::from(cached.width);
            let quad_h = f32::from(cached.height);

            // Oclusão em CPU contra retângulos opacos de overlays: evita vazamento de
            // glifos de fundo sobre painéis flutuantes no Pass 2 sem criar draw calls extras.
            // Um glifo parcialmente coberto mantém só a faixa fora do painel.
            let mut clip = clip;
            if occlude_by_overlays && !self.overlay_occluders.is_empty() {
                let glyph = Rect::new(quad_x, quad_y, quad_w, quad_h);
                let Some(visible) = unoccluded_part(glyph, &self.overlay_occluders)
                    .and_then(|part| clip_rect(part, clip))
                else {
                    continue;
                };
                clip = visible;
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
pub(crate) fn rect_intersects_any(r: Rect, occluders: &[Rect]) -> bool {
    for &o in occluders {
        if r.x < o.right() && r.right() > o.x && r.y < o.bottom() && r.bottom() > o.y {
            return true;
        }
    }
    false
}

/// Maior faixa retangular de `r` fora de todos os `occluders` (`None` se nada sobra).
fn unoccluded_part(mut r: Rect, occluders: &[Rect]) -> Option<Rect> {
    for o in occluders {
        let Some(hit) = clip_rect(r, *o) else {
            continue;
        };
        let strips = [
            Rect::new(r.x, r.y, r.width, hit.y - r.y),
            Rect::new(r.x, hit.bottom(), r.width, r.bottom() - hit.bottom()),
            Rect::new(r.x, r.y, hit.x - r.x, r.height),
            Rect::new(hit.right(), r.y, r.right() - hit.right(), r.height),
        ];
        r = strips
            .into_iter()
            .max_by(|a, b| (a.width * a.height).total_cmp(&(b.width * b.height)))
            .filter(|s| s.width > 0.0 && s.height > 0.0)?;
    }
    Some(r)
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
pub(crate) fn clip_glyph_rect(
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

#[cfg(test)]
mod occlusion_tests {
    use super::{Rect, unoccluded_part};

    #[test]
    fn partially_covered_glyph_keeps_only_the_strip_outside_the_popover() {
        let popover = Rect::new(0.0, 10.0, 100.0, 50.0);
        let cut = |r| unoccluded_part(r, &[popover]);
        let above = Rect::new(20.0, 4.0, 8.0, 12.0);
        assert_eq!(cut(above), Some(Rect::new(20.0, 4.0, 8.0, 6.0)));
        let below = Rect::new(20.0, 55.0, 8.0, 12.0);
        assert_eq!(cut(below), Some(Rect::new(20.0, 60.0, 8.0, 7.0)));
        assert_eq!(cut(Rect::new(20.0, 20.0, 8.0, 12.0)), None);
        let outside = Rect::new(120.0, 20.0, 8.0, 12.0);
        assert_eq!(cut(outside), Some(outside));
    }
}
