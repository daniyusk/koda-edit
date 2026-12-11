//! Projeção zero-alocação do chrome do editor (abas, explorador, barra de status e
//! *tooltip*) nos mesmos 2 draw calls instanciados (`QuadInstance` + `GlyphInstance`).
//!
//! Ícones vetoriais são instâncias de glifo comuns amostradas do atlas (rasterizadas
//! uma única vez por tamanho em [`crate::icons`]); textos longos são truncados com
//! reticências sobre o *shaping* já existente, sem buffers novos por frame.

use koda_core::{
    FileIconKind, Rect, Rgba8, SidebarFrame, StatusBarFrame, TabBarFrame, TabItemVisual,
    TooltipFrame, TrustState, WorkspaceSearchButtonId, WorkspaceSearchButtonVisual,
    chrome_layout::{
        CONTROL_CORNER_RADIUS_PX, ChromeMetrics, STATUS_SEGMENT_COUNT, StatusSegment,
        compute_sidebar_row_geometry, compute_status_bar_layout, write_status_bar_extras,
    },
};

use crate::icons::{IconId, file_icon_tint};
use crate::primitives::{GlyphInstance, QuadInstance};
use crate::scene::{
    SceneBuilder, clip_glyph_rect, clip_rect, compute_baseline_y, rect_intersects_any,
};
use crate::text::{FontStyleKey, TextSystem};

/// Reticências usadas no truncamento de rótulos.
const ELLIPSIS: &str = "\u{2026}";

/// Aplica opacidade relativa (`0..=255`) a uma cor.
#[inline]
const fn with_alpha(c: Rgba8, alpha: u8) -> Rgba8 {
    Rgba8::rgba(c.r, c.g, c.b, ((c.a as u16 * alpha as u16) / 255) as u8)
}

/// Estilo tipográfico regular.
const REGULAR: FontStyleKey = FontStyleKey {
    bold: false,
    italic: false,
};

/// Escala física efetiva do chrome (`>= 1.0`).
#[inline]
fn ui_scale(chrome: &ChromeMetrics, builder_scale: f32) -> f32 {
    chrome.scale_factor.max(builder_scale).max(1.0)
}

impl SceneBuilder {
    /// Emite o ícone `icon` centralizado em `(cx, cy)` com lado `size` px, tingido por
    /// `color` (ícones de traço) ou com suas cores próprias (marca `K`).
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn emit_icon(
        &mut self,
        text: &mut TextSystem,
        icon: IconId,
        cx: f32,
        cy: f32,
        size: f32,
        color: Rgba8,
        clip: Rect,
        occlude: bool,
    ) {
        if size < 4.0 || clip.is_empty() {
            return;
        }
        let size_px = size.round().clamp(4.0, 256.0) as u16;
        let Some(cached) = text.get_or_rasterize_icon(icon, size_px) else {
            return;
        };
        let w = f32::from(cached.width);
        let h = f32::from(cached.height);
        let x = (cx - w * 0.5).round();
        let y = (cy - h * 0.5).round();
        if occlude
            && !self.overlay_occluders.is_empty()
            && rect_intersects_any(Rect::new(x, y, w, h), &self.overlay_occluders)
        {
            return;
        }
        let tint = if icon.is_color() {
            Rgba8::rgba(255, 255, 255, color.a)
        } else {
            color
        };
        if let Some((pos, uv)) = clip_glyph_rect([x, y, w, h], cached.uv_rect, cached.kind, clip) {
            self.glyphs
                .push(GlyphInstance::new(pos, uv, tint, cached.kind));
        }
    }

    /// Emite `label` a partir de `x` limitado a `max_w`, truncando com `…` quando
    /// necessário. Retorna a largura efetivamente ocupada.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn emit_text_fit(
        &mut self,
        text: &mut TextSystem,
        label: &str,
        style: FontStyleKey,
        x: f32,
        baseline_y: f32,
        max_w: f32,
        color: Rgba8,
        clip: Rect,
        subpixel_lcd: bool,
        occlude: bool,
    ) -> f32 {
        if max_w <= 1.0 || label.is_empty() {
            return 0.0;
        }
        let full_w = text.shape_into(label, style, &mut self.shaped_scratch);
        let eff_clip = clip_rect(Rect::new(x, clip.y, max_w, clip.height), clip);
        let Some(eff_clip) = eff_clip else {
            return 0.0;
        };
        if full_w <= max_w + 0.01 {
            self.emit_shaped_glyphs(x, baseline_y, color, eff_clip, text, subpixel_lcd, occlude);
            return full_w;
        }
        let ell_w = text.shape_into(ELLIPSIS, style, &mut self.ellipsis_scratch);
        let budget = (max_w - ell_w).max(0.0);
        let mut kept_w = 0.0;
        let mut keep = 0;
        for g in &self.shaped_scratch {
            if kept_w + g.x_advance > budget {
                break;
            }
            kept_w += g.x_advance;
            keep += 1;
        }
        self.shaped_scratch.truncate(keep);
        self.emit_shaped_glyphs(x, baseline_y, color, eff_clip, text, subpixel_lcd, occlude);
        self.shaped_scratch.clear();
        self.shaped_scratch
            .extend_from_slice(&self.ellipsis_scratch);
        self.emit_shaped_glyphs(
            x + kept_w,
            baseline_y,
            color,
            eff_clip,
            text,
            subpixel_lcd,
            occlude,
        );
        (kept_w + ell_w).min(max_w)
    }

    // ------------------------------------------------------------------
    // Abas
    // ------------------------------------------------------------------

    /// Emite uma barra de abas (`ícone → título → indicador/×`) com aba ativa em
    /// fundo de editor e traço fino verde-lima.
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
        let sf = ui_scale(chrome, self.scale_factor);
        self.quads.push(QuadInstance::solid(
            bar.rect.x,
            bar.rect.y,
            bar.rect.width,
            bar.rect.height,
            bar.background,
        ));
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
        let accent_h = (2.0 * sf).round().max(2.0);

        for (i, tab) in bar.tabs.iter().enumerate() {
            let Some(clipped_tab) = clip_rect(tab.rect, bar.rect) else {
                continue;
            };
            if tab.is_active || tab.is_hovered {
                self.quads.push(QuadInstance::solid(
                    clipped_tab.x,
                    clipped_tab.y,
                    clipped_tab.width,
                    clipped_tab.height,
                    tab.bg,
                ));
            }
            if tab.is_active {
                let accent = if bar.is_focused {
                    bar.accent_color
                } else {
                    with_alpha(bar.accent_color, 0x8C)
                };
                self.quads.push(QuadInstance::solid(
                    clipped_tab.x,
                    clipped_tab.y,
                    clipped_tab.width,
                    accent_h,
                    accent,
                ));
            }
            // Divisor fino entre abas inativas (oculto junto à aba ativa).
            let next_active = bar.tabs.get(i + 1).is_some_and(|t| t.is_active);
            if !tab.is_active
                && !next_active
                && let Some(sep) = clip_rect(
                    Rect::new(
                        tab.rect.right() - 1.0,
                        tab.rect.y + tab.rect.height * 0.25,
                        1.0,
                        tab.rect.height * 0.5,
                    ),
                    bar.rect,
                )
            {
                self.quads.push(QuadInstance::solid(
                    sep.x,
                    sep.y,
                    sep.width,
                    sep.height,
                    bar.border_color,
                ));
            }

            if chrome.cell_mode || chrome.tab_icon_w <= 0.0 {
                self.emit_tab_label_legacy(tab, chrome, bar.rect, baseline_y, text, subpixel_lcd);
                continue;
            }
            self.emit_tab_contents(tab, chrome, bar.rect, baseline_y, sf, text, subpixel_lcd);
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn emit_tab_contents(
        &mut self,
        tab: &TabItemVisual,
        chrome: &ChromeMetrics,
        bar_rect: Rect,
        baseline_y: f32,
        sf: f32,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let Some(clip) = clip_rect(tab.rect, bar_rect) else {
            return;
        };
        let icon_x = tab.rect.x + chrome.tab_pad_x;
        let cy = tab.rect.y + tab.rect.height * 0.5;
        let icon_tint = if tab.is_active || tab.is_hovered {
            file_icon_tint(tab.icon)
        } else {
            with_alpha(file_icon_tint(tab.icon), 0xB4)
        };
        self.emit_icon(
            text,
            IconId::for_file(tab.icon),
            icon_x + chrome.tab_icon_w * 0.5,
            cy,
            chrome.icon_size,
            icon_tint,
            clip,
            true,
        );

        let label_x = icon_x + chrome.tab_icon_w + chrome.tab_icon_gap;
        let label_limit = tab.close_rect.x - chrome.tab_close_gap;
        self.emit_text_fit(
            text,
            &tab.title,
            REGULAR,
            label_x,
            baseline_y,
            (label_limit - label_x).max(0.0),
            tab.fg,
            clip,
            subpixel_lcd,
            true,
        );

        // Slot fixo de `×` / indicador: o título nunca se desloca com o estado.
        let Some(close_clip) = clip_rect(tab.close_rect, bar_rect) else {
            return;
        };
        let ccx = tab.close_rect.x + tab.close_rect.width * 0.5;
        let ccy = tab.close_rect.y + tab.close_rect.height * 0.5;
        if tab.is_close_hovered {
            self.quads.push(QuadInstance::rounded(
                close_clip.x,
                close_clip.y,
                close_clip.width,
                close_clip.height,
                Rgba8::rgba(0xFF, 0xFF, 0xFF, 0x1A),
                (4.0 * sf).round(),
            ));
        }
        let glyph_size = (chrome.icon_size * 0.875).round();
        if tab.is_modified && !tab.is_hovered {
            self.emit_icon(
                text,
                IconId::DirtyDot,
                ccx,
                ccy,
                glyph_size,
                tab.fg,
                close_clip,
                true,
            );
        } else if tab.is_active || tab.is_hovered {
            self.emit_icon(
                text,
                IconId::Close,
                ccx,
                ccy,
                glyph_size,
                tab.fg,
                close_clip,
                true,
            );
        }
    }

    /// Rótulo de aba do modo célula/sem ícones (título + ` •` + `×`).
    fn emit_tab_label_legacy(
        &mut self,
        tab: &TabItemVisual,
        chrome: &ChromeMetrics,
        bar_rect: Rect,
        baseline_y: f32,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let label_clip = Rect::new(
            tab.rect.x + chrome.tab_label_inset_x,
            tab.rect.y,
            (tab.close_rect.x - tab.rect.x - chrome.tab_close_gap).max(0.0),
            tab.rect.height,
        );
        if let Some(eff_clip) = clip_rect(label_clip, bar_rect) {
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
        if let Some(close_clip) = clip_rect(tab.close_rect, bar_rect) {
            let close_w = text.shape_into("×", REGULAR, &mut self.shaped_scratch);
            let cx = tab.close_rect.x + (tab.close_rect.width - close_w) * 0.5;
            self.emit_shaped_glyphs(cx, baseline_y, tab.fg, close_clip, text, subpixel_lcd, true);
        }
    }

    // ------------------------------------------------------------------
    // Cabeçalho da sidebar (marca + abas Files / Search)
    // ------------------------------------------------------------------

    /// Emite a marca `K` do Koda centralizada em `rect`.
    pub(crate) fn emit_brand(&mut self, rect: Rect, chrome: &ChromeMetrics, text: &mut TextSystem) {
        if rect.is_empty() || chrome.icon_size <= 0.0 {
            return;
        }
        let size = (chrome.icon_size * 1.125).round();
        self.emit_icon(
            text,
            IconId::Brand,
            rect.x + rect.width * 0.5,
            rect.y + rect.height * 0.5,
            size,
            Rgba8::rgba(255, 255, 255, 255),
            rect,
            true,
        );
    }

    /// Emite uma aba alternadora de modo (`Files` / `Search` / `Terminal`) no estilo de
    /// cabeçalho: ícone + rótulo, sublinhado verde-lima quando ativa.
    /// Botão de ícone compacto do cabeçalho da busca (`Dock`/`Side` e `×`), sem
    /// moldura: apenas o glifo centralizado, no mesmo tom das abas inativas.
    /// Retorna `false` quando o botão não é um botão de ícone.
    pub(crate) fn emit_header_icon_button(
        &mut self,
        btn: &WorkspaceSearchButtonVisual,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
    ) -> bool {
        let icon = match btn.id {
            // O núcleo rotula o destino: `"Dock"` (painel na lateral) / `"Side"` (no dock).
            WorkspaceSearchButtonId::ToggleLocation if btn.label == "Side" => IconId::PanelLeft,
            WorkspaceSearchButtonId::ToggleLocation => IconId::PanelBottom,
            WorkspaceSearchButtonId::Close => IconId::Close,
            _ => return false,
        };
        let r = btn.rect;
        let size = chrome.icon_size.max(12.0);
        self.emit_icon(
            text,
            icon,
            r.x + r.width * 0.5,
            r.y + r.height * 0.5,
            size,
            btn.fg,
            r,
            true,
        );
        true
    }

    pub(crate) fn emit_header_mode_tab(
        &mut self,
        tab: &WorkspaceSearchButtonVisual,
        chrome: &ChromeMetrics,
        accent: Rgba8,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let r = tab.rect;
        if r.is_empty() {
            return;
        }
        let sf = ui_scale(chrome, self.scale_factor);
        let metrics = text.metrics();
        let icon = match tab.id {
            WorkspaceSearchButtonId::SwitchToExplorer => Some(IconId::Files),
            WorkspaceSearchButtonId::SwitchToSearch => Some(IconId::Search),
            WorkspaceSearchButtonId::SwitchToTerminal => Some(IconId::Shell),
            WorkspaceSearchButtonId::SwitchToGit => Some(IconId::Branch),
            _ => None,
        };
        let label_w = text.shape_into(tab.label, REGULAR, &mut self.shaped_scratch);
        let icon_w = chrome.icon_size + chrome.status_bar_icon_gap;
        let has_icon = icon.is_some() && chrome.icon_size > 0.0;
        // Sem espaço para `ícone + rótulo`, a aba vira somente ícone (layout compacto).
        let icon_only = has_icon && label_w + icon_w > r.width;
        let content_w = if icon_only {
            chrome.icon_size
        } else {
            label_w + if has_icon { icon_w } else { 0.0 }
        };
        let x0 = r.x + ((r.width - content_w) * 0.5).max(0.0);
        let fg = if tab.is_active {
            tab.fg
        } else {
            with_alpha(tab.fg, 0xC8)
        };
        if let (true, Some(icon)) = (has_icon, icon) {
            self.emit_icon(
                text,
                icon,
                x0 + chrome.icon_size * 0.5,
                r.y + r.height * 0.5,
                chrome.icon_size,
                if tab.is_active { accent } else { fg },
                r,
                true,
            );
        }
        if !icon_only {
            let by = compute_baseline_y(r.y, r.height, metrics.ascent, metrics.descent);
            let tx = x0 + if has_icon { icon_w } else { 0.0 };
            text.shape_into(tab.label, REGULAR, &mut self.shaped_scratch);
            self.emit_shaped_glyphs(tx, by, fg, r, text, subpixel_lcd, true);
        }
        if tab.is_active {
            let line_h = (2.0 * sf).round().max(2.0);
            let inset = (4.0 * sf).round();
            self.quads.push(QuadInstance::rounded(
                r.x + inset,
                r.bottom() - line_h,
                (r.width - inset * 2.0).max(1.0),
                line_h,
                accent,
                line_h * 0.5,
            ));
        }
    }

    // ------------------------------------------------------------------
    // Explorador de arquivos
    // ------------------------------------------------------------------

    /// Emite a sidebar do Explorador (`chevron → ícone → nome`), com documento ativo em
    /// azul-escuro, hover discreto e contorno verde-lima para o foco de teclado.
    pub(crate) fn emit_sidebar(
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
            if sidebar.title_rect.is_empty() {
                self.emit_brand(sidebar.brand_rect, chrome, text);
            } else {
                self.emit_sidebar_header(sidebar, chrome, text, subpixel_lcd);
            }
            self.emit_sidebar_divider(sidebar, chrome);
            return;
        }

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
        }
        self.emit_sidebar_divider(sidebar, chrome);
        self.emit_sidebar_header(sidebar, chrome, text, subpixel_lcd);
        if let Some(ref scm) = sidebar.scm_panel {
            self.emit_scm_panel(scm, chrome, text, subpixel_lcd);
            return;
        }
        self.emit_sidebar_controls(sidebar, chrome, text, subpixel_lcd);

        if let Some(ref filter) = sidebar.filter_input {
            self.emit_mini_input_occluded(filter, text, subpixel_lcd, true);
        }

        for row in &sidebar.rows {
            self.emit_sidebar_row(row, sidebar, chrome, text, subpixel_lcd);
        }

        if let Some(sb) = sidebar.scrollbar_v {
            if !sb.track_rect.is_empty() {
                self.quads.push(QuadInstance::solid(
                    sb.track_rect.x,
                    sb.track_rect.y,
                    sb.track_rect.width,
                    sb.track_rect.height,
                    sidebar.background,
                ));
            }
            if !sb.thumb_rect.is_empty() {
                let sf = chrome.effective_scale.max(1.0);
                let w = sb.thumb_rect.width.min((6.0 * sf).round()).max(3.0);
                let x = (sb.thumb_rect.x + (sb.thumb_rect.width - w) * 0.5).round();
                let radius = (w * 0.5).min(4.0);
                self.quads.push(QuadInstance::rounded(
                    x,
                    sb.thumb_rect.y,
                    w,
                    sb.thumb_rect.height,
                    sb.thumb_color,
                    radius,
                ));
            }
        }
    }

    fn emit_sidebar_divider(&mut self, sidebar: &SidebarFrame, chrome: &ChromeMetrics) {
        if !sidebar.divider_rect.is_empty() {
            // Divisória fina de 1 px centrada na faixa de arraste.
            let d = sidebar.divider_rect;
            let x = (d.x + (d.width - 1.0) * 0.5).round();
            self.quads.push(QuadInstance::solid(
                x,
                d.y,
                1.0,
                d.height,
                sidebar.divider_color,
            ));
            self.emit_resize_grip(d, sidebar.header_fg, chrome);
        }
    }

    fn emit_sidebar_header(
        &mut self,
        sidebar: &SidebarFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let header = sidebar.header_rect;
        if header.is_empty() {
            return;
        }
        let metrics = text.metrics();
        if chrome.cell_mode || sidebar.mode_tabs[0].is_none() {
            // Cabeçalho legado: título do workspace + botão `Search` à direita.
            let pad_x = chrome.sidebar_pad_x;
            let header_clip = if !sidebar.title_rect.is_empty() {
                sidebar.title_rect
            } else {
                Rect::new(
                    header.x + pad_x,
                    header.y,
                    (header.width - pad_x * 2.0).max(0.0),
                    header.height,
                )
            };
            let by = compute_baseline_y(header.y, header.height, metrics.ascent, metrics.descent);
            self.emit_text_fit(
                text,
                &sidebar.header_title,
                REGULAR,
                header_clip.x,
                by,
                sidebar.mode_tabs[1].map_or(header_clip.width, |t| {
                    (t.rect.x - header_clip.x - pad_x).max(0.0)
                }),
                sidebar.header_fg,
                header_clip,
                subpixel_lcd,
                true,
            );
            if let Some(tab) = sidebar.mode_tabs[1] {
                self.emit_header_mode_tab(&tab, chrome, sidebar.accent_color, text, subpixel_lcd);
            }
            return;
        }

        self.emit_brand(sidebar.brand_rect, chrome, text);
        for tab in sidebar.mode_tabs.iter().flatten() {
            self.emit_header_mode_tab(tab, chrome, sidebar.accent_color, text, subpixel_lcd);
        }
        // Nome do workspace discreto, alinhado à direita da área livre.
        let title = sidebar.title_rect;
        if title.width > chrome.icon_size * 2.5 && !sidebar.header_title.is_empty() {
            let by = compute_baseline_y(title.y, title.height, metrics.ascent, metrics.descent);
            let full_w = text.shape_into(&sidebar.header_title, REGULAR, &mut self.shaped_scratch);
            let x = (title.right() - full_w).max(title.x);
            self.emit_text_fit(
                text,
                &sidebar.header_title,
                REGULAR,
                x,
                by,
                title.right() - x,
                with_alpha(sidebar.header_fg, 0xB0),
                title,
                subpixel_lcd,
                true,
            );
        }
    }

    fn emit_sidebar_row(
        &mut self,
        row: &koda_core::SidebarRowVisual,
        sidebar: &SidebarFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let Some(clipped_row) = clip_rect(row.rect, sidebar.list_rect) else {
            return;
        };
        let sf = ui_scale(chrome, self.scale_factor);
        let pixel = !chrome.cell_mode;
        let inset = if pixel { (4.0 * sf).round() } else { 0.0 };
        let radius = if pixel { (4.0 * sf).round() } else { 0.0 };
        let pill = Rect::new(
            clipped_row.x + inset,
            clipped_row.y,
            (clipped_row.width - inset * 2.0).max(0.0),
            clipped_row.height,
        );
        if let Some(bg) = row.bg {
            self.quads.push(QuadInstance::rounded(
                pill.x,
                pill.y,
                pill.width,
                pill.height,
                bg,
                radius,
            ));
        }
        // Foco de teclado: contorno verde-lima distinto da seleção azul do documento ativo.
        if row.is_selected && sidebar.is_focused {
            self.quads.push(QuadInstance::bordered(
                [pill.x, pill.y, pill.width, pill.height],
                Rgba8::TRANSPARENT,
                sidebar.accent_color,
                1.0,
                radius,
            ));
        }

        let geom = compute_sidebar_row_geometry(
            chrome,
            sidebar.list_rect,
            row.rect,
            row.depth,
            row.git_badge.is_some(),
        );

        // Guias verticais discretas de indentação por nível (alinhadas ao centro do chevron).
        let guide_color = with_alpha(sidebar.divider_color, 0x90);
        for lvl in 0..row.depth {
            let gx = (sidebar.list_rect.x
                + chrome.sidebar_pad_x
                + f32::from(lvl) * chrome.sidebar_indent_step
                + chrome.sidebar_chevron_w * 0.5)
                .round();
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

        let metrics = text.metrics();
        let baseline_y =
            compute_baseline_y(row.rect.y, row.rect.height, metrics.ascent, metrics.descent);
        let cy = row.rect.y + row.rect.height * 0.5;

        // 1. Seta de expansão.
        if row.is_dir && !row.is_cycle && pixel {
            let chevron = if row.is_expanded {
                IconId::ChevronDown
            } else {
                IconId::ChevronRight
            };
            self.emit_icon(
                text,
                chevron,
                geom.chevron_x + chrome.sidebar_chevron_w * 0.5,
                cy,
                chrome.icon_size,
                row.chevron_fg,
                clipped_row,
                true,
            );
        } else if row.is_dir || row.is_symlink {
            let marker = if row.is_cycle {
                "⊗"
            } else if row.is_dir {
                if row.is_expanded { "▾" } else { "▸" }
            } else {
                "↪"
            };
            let marker_w = text.shape_into(marker, REGULAR, &mut self.shaped_scratch);
            let mx = geom.chevron_x + (chrome.sidebar_chevron_w - marker_w).max(0.0) * 0.5;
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

        // 2. Ícone do tipo de arquivo / pasta.
        if !geom.icon_rect.is_empty() {
            let mut tint = file_icon_tint(row.icon);
            if row.is_ignored {
                tint = with_alpha(tint, 0x80);
            }
            self.emit_icon(
                text,
                IconId::for_file(row.icon),
                geom.icon_rect.x + geom.icon_rect.width * 0.5,
                cy,
                chrome.icon_size,
                tint,
                clipped_row,
                true,
            );
        }

        // 3. Badge Git alinhado à direita.
        if let Some((badge_ch, badge_color)) = row.git_badge {
            let mut tmp = [0u8; 4];
            let badge_str = badge_ch.encode_utf8(&mut tmp);
            let bw = text.shape_into(badge_str, REGULAR, &mut self.shaped_scratch);
            let bx = (sidebar.list_rect.right() - chrome.sidebar_pad_x - bw).max(geom.label_x);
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

        // 4. Nome com reticências (o nome completo aparece no tooltip).
        let label_max_w = (geom.label_limit_x - geom.label_x).max(0.0);
        let Some(label_clip) = clip_rect(
            Rect::new(geom.label_x, row.rect.y, label_max_w, row.rect.height),
            sidebar.list_rect,
        ) else {
            return;
        };
        if !row.match_indices.is_empty() {
            self.emit_fuzzy_highlighted_label_occluded(
                &row.label,
                &row.match_indices,
                geom.label_x,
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
                bold: false,
                italic: row.is_symlink,
            };
            self.emit_text_fit(
                text,
                &row.label,
                style,
                geom.label_x,
                baseline_y,
                label_max_w,
                row.fg,
                label_clip,
                subpixel_lcd,
                true,
            );
        }
    }

    // ------------------------------------------------------------------
    // Barra de status
    // ------------------------------------------------------------------

    /// Emite a barra de status: `Trust → Branch → Arquivo` à esquerda e
    /// `Ln/Col → EOL → Linguagem` à direita, com degradação responsiva.
    pub(crate) fn emit_status_bar(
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
        let bg = status.style.bg.unwrap_or(Rgba8::from_hex_rgb(0x111317));
        let r = status.rect;
        self.quads
            .push(QuadInstance::solid(r.x, r.y, r.width, r.height, bg));
        self.quads
            .push(QuadInstance::solid(r.x, r.y, r.width, 1.0, divider_color));

        let style_key = FontStyleKey::from_style_attrs(status.style.attrs);
        let metrics = text.metrics();
        let baseline_y = compute_baseline_y(r.y, r.height, metrics.ascent, metrics.descent);
        let sf = ui_scale(chrome, self.scale_factor);
        let icon = chrome.status_icon_size;
        let icon_slot = if icon > 0.0 {
            icon + chrome.status_bar_icon_gap
        } else {
            0.0
        };
        let trust_pad = (6.0 * sf).round();

        // Textos dos segmentos (sem alocações: fatias do frame + 2 buffers reciclados).
        let trust_label = status.trust_state.status_label().unwrap_or("");
        let branch = status
            .git_branch
            .as_deref()
            .map_or("", |b| b.strip_prefix("git:").unwrap_or(b));
        self.scratch_left.clear();
        write_status_bar_extras(status, &mut self.scratch_left);
        if let Some(ref err) = status.config_error {
            self.scratch_left.push_str("  ");
            self.scratch_left.push_str(err);
        }
        let extras_start = self.scratch_left.len() - self.scratch_left.trim_start().len();
        self.scratch_right.clear();
        {
            use core::fmt::Write as _;
            let _ = write!(
                self.scratch_right,
                "Ln {}, Col {}",
                status.cursor_line, status.cursor_col
            );
            if status.cursor_count > 1 {
                let _ = write!(self.scratch_right, " ({} cursors)", status.cursor_count);
            }
        }
        let dirty_w = if status.is_modified {
            (icon * 0.75).round() + chrome.status_bar_icon_gap
        } else {
            0.0
        };

        let mut measure = |s: &str, sb: &mut Self| -> f32 {
            if s.is_empty() {
                0.0
            } else {
                text.shape_into(s, style_key, &mut sb.shaped_scratch)
            }
        };
        let mut natural = [0.0_f32; STATUS_SEGMENT_COUNT];
        let trust_text_w = measure(trust_label, self);
        if trust_text_w > 0.0 {
            natural[StatusSegment::Trust as usize] = trust_text_w + icon_slot + trust_pad * 2.0;
        }
        let branch_w = measure(branch, self);
        if branch_w > 0.0 {
            natural[StatusSegment::Branch as usize] = branch_w + icon_slot;
        }
        let doc_w = measure(&status.document_name, self);
        natural[StatusSegment::File as usize] = doc_w + icon_slot + dirty_w;
        let extras = &self.scratch_left[extras_start..];
        let extras_owned_w = if extras.is_empty() {
            0.0
        } else {
            text.shape_into(extras, style_key, &mut self.shaped_scratch)
        };
        natural[StatusSegment::Extras as usize] = extras_owned_w;
        let cursor_w = text.shape_into(&self.scratch_right, style_key, &mut self.shaped_scratch);
        natural[StatusSegment::Cursor as usize] = cursor_w;
        let eol = status.line_ending.label();
        natural[StatusSegment::Eol as usize] =
            text.shape_into(eol, style_key, &mut self.shaped_scratch);
        if !status.syntax_label.is_empty() {
            natural[StatusSegment::Language as usize] =
                text.shape_into(&status.syntax_label, style_key, &mut self.shaped_scratch)
                    + icon_slot;
        }
        let min_file_w = icon_slot + dirty_w + chrome.cell_w * 4.0;
        let layout = compute_status_bar_layout(chrome, r, natural, min_file_w);

        let fg = status.style.fg;
        let dim = with_alpha(fg, 0xB8);
        let cy = r.y + r.height * 0.5;

        // Trust: pílula âmbar (ou vermelha em `Stale Config`) com ícone + texto.
        if let Some(slot) = layout.slot(StatusSegment::Trust) {
            let color = match status.trust_state {
                TrustState::StaleConfig => status.error_fg,
                TrustState::Restricted | TrustState::Trusted => status.warning_fg,
            };
            let pill_h = (r.height - (6.0 * sf).round()).max(1.0);
            self.quads.push(QuadInstance::rounded(
                slot.x,
                r.y + (r.height - pill_h) * 0.5,
                slot.width,
                pill_h,
                with_alpha(color, 0x2E),
                CONTROL_CORNER_RADIUS_PX * sf,
            ));
            let x = slot.x + trust_pad;
            self.emit_icon(
                text,
                IconId::Warning,
                x + icon * 0.5,
                cy,
                icon,
                color,
                slot,
                true,
            );
            self.emit_text_fit(
                text,
                trust_label,
                style_key,
                x + icon_slot,
                baseline_y,
                (slot.right() - trust_pad - x - icon_slot).max(0.0),
                color,
                slot,
                subpixel_lcd,
                true,
            );
        }
        if let Some(slot) = layout.slot(StatusSegment::Branch) {
            self.emit_icon(
                text,
                IconId::Branch,
                slot.x + icon * 0.5,
                cy,
                icon,
                dim,
                slot,
                true,
            );
            self.emit_text_fit(
                text,
                branch,
                style_key,
                slot.x + icon_slot,
                baseline_y,
                slot.width - icon_slot,
                fg,
                slot,
                subpixel_lcd,
                true,
            );
        }
        if let Some(slot) = layout.slot(StatusSegment::File) {
            self.emit_icon(
                text,
                IconId::for_file(status.file_icon),
                slot.x + icon * 0.5,
                cy,
                icon,
                file_icon_tint(status.file_icon),
                slot,
                true,
            );
            let name_w = self.emit_text_fit(
                text,
                &status.document_name,
                style_key,
                slot.x + icon_slot,
                baseline_y,
                (slot.width - icon_slot - dirty_w).max(0.0),
                fg,
                slot,
                subpixel_lcd,
                true,
            );
            if status.is_modified {
                let dot = (icon * 0.75).round();
                self.emit_icon(
                    text,
                    IconId::DirtyDot,
                    slot.x + icon_slot + name_w + chrome.status_bar_icon_gap + dot * 0.5,
                    cy,
                    dot,
                    fg,
                    slot,
                    true,
                );
            }
        }
        if let Some(slot) = layout.slot(StatusSegment::Extras) {
            let color = if status.config_error.is_some() {
                status.error_fg
            } else {
                dim
            };
            let extras_len = self.scratch_left.len();
            // Reaproveita `scratch_right` (já emitido abaixo) evitando empréstimo duplo.
            let start = extras_start.min(extras_len);
            let mut owned = core::mem::take(&mut self.scratch_left);
            self.emit_text_fit(
                text,
                &owned[start..],
                style_key,
                slot.x,
                baseline_y,
                slot.width,
                color,
                slot,
                subpixel_lcd,
                true,
            );
            owned.clear();
            self.scratch_left = owned;
        }
        if let Some(slot) = layout.slot(StatusSegment::Cursor) {
            let owned = core::mem::take(&mut self.scratch_right);
            self.emit_text_fit(
                text,
                &owned,
                style_key,
                slot.x,
                baseline_y,
                slot.width + 1.0,
                fg,
                slot,
                subpixel_lcd,
                true,
            );
            self.scratch_right = owned;
        }
        if let Some(slot) = layout.slot(StatusSegment::Eol) {
            self.emit_text_fit(
                text,
                eol,
                style_key,
                slot.x,
                baseline_y,
                slot.width + 1.0,
                fg,
                slot,
                subpixel_lcd,
                true,
            );
        }
        if let Some(slot) = layout.slot(StatusSegment::Language) {
            let lang_icon = if status.file_icon == FileIconKind::File {
                IconId::File
            } else {
                IconId::for_file(status.file_icon)
            };
            self.emit_icon(
                text,
                lang_icon,
                slot.x + icon * 0.5,
                cy,
                icon,
                dim,
                slot,
                true,
            );
            self.emit_text_fit(
                text,
                &status.syntax_label,
                style_key,
                slot.x + icon_slot,
                baseline_y,
                slot.width - icon_slot + 1.0,
                fg,
                slot,
                subpixel_lcd,
                true,
            );
        }
    }

    // ------------------------------------------------------------------
    // Tooltip
    // ------------------------------------------------------------------

    /// Emite a dica flutuante acima de todo o chrome.
    pub(crate) fn emit_tooltip(
        &mut self,
        tip: &TooltipFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let b = tip.bounds;
        if b.is_empty() || tip.text.is_empty() {
            return;
        }
        self.quads.push(QuadInstance::bordered(
            [b.x, b.y, b.width, b.height],
            tip.bg,
            tip.border_color,
            1.0,
            CONTROL_CORNER_RADIUS_PX,
        ));
        let metrics = text.metrics();
        let by = compute_baseline_y(b.y, b.height, metrics.ascent, metrics.descent);
        let pad = ((b.width - text.shape_into(&tip.text, REGULAR, &mut self.shaped_scratch)) * 0.5)
            .max(0.0);
        self.emit_text_fit(
            text,
            &tip.text,
            REGULAR,
            b.x + pad,
            by,
            (b.width - pad * 2.0).max(0.0) + 0.5,
            tip.fg,
            b,
            subpixel_lcd,
            false,
        );
    }
}
