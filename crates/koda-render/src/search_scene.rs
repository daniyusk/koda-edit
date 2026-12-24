//! Projeção zero-alocação do [`WorkspaceSearchPanelFrame`] em exatamente 2 draw calls GPU
//! (`QuadInstance` 32 B + `GlyphInstance` 32 B).

use core::fmt::{self, Write as _};

use koda_core::{
    Rect, Rgba8, WorkspaceSearchButtonId, WorkspaceSearchPanelFrame,
    chrome_layout::{CONTROL_CORNER_RADIUS_PX, ChromeMetrics, compute_search_row_geometry},
};

use crate::icons::IconId;
use crate::menu_scene::with_alpha;
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, clip_rect, compute_baseline_y};
use crate::text::{FontStyleKey, TextSystem};

impl SceneBuilder {
    /// Emite todos os quads e glifos de [`WorkspaceSearchPanelFrame`] sem alocações na heap.
    pub(crate) fn emit_workspace_search_panel(
        &mut self,
        panel: &WorkspaceSearchPanelFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
        occlude_overlays: bool,
    ) {
        if panel.bounds.is_empty() {
            return;
        }

        // 1. Fundo, separador do cabeçalho e (modo célula) filete de acento quando focado.
        self.quads.push(QuadInstance::solid(
            panel.bounds.x,
            panel.bounds.y,
            panel.bounds.width,
            panel.bounds.height,
            panel.background,
        ));
        if !panel.header_rect.is_empty() {
            self.quads.push(QuadInstance::solid(
                panel.header_rect.x,
                (panel.header_rect.bottom() - 1.0).max(panel.header_rect.y),
                panel.header_rect.width,
                1.0,
                panel.divider_color,
            ));
            // No modo pixel o sublinhado da aba de modo já indica o foco; o filete
            // de largura total fica restrito ao modo célula.
            if panel.is_focused && chrome.cell_mode {
                self.quads.push(QuadInstance::solid(
                    panel.header_rect.x,
                    panel.header_rect.y,
                    panel.header_rect.width,
                    2.0,
                    panel.accent_color,
                ));
            }
        }

        let metrics = text.ui_metrics();
        let code_metrics = text.metrics();

        // 2. Botões e abas alternadoras de modo.
        for btn in &panel.buttons {
            if btn.rect.is_empty() {
                continue;
            }
            if !chrome.cell_mode
                && matches!(
                    btn.id,
                    WorkspaceSearchButtonId::SwitchToExplorer
                        | WorkspaceSearchButtonId::SwitchToSearch
                        | WorkspaceSearchButtonId::SwitchToTerminal
                        | WorkspaceSearchButtonId::SwitchToGit
                )
            {
                self.emit_header_mode_tab(btn, chrome, panel.accent_color, text, subpixel_lcd);
                continue;
            }
            if !chrome.cell_mode && self.emit_header_icon_button(btn, chrome, text) {
                continue;
            }
            self.quads.push(QuadInstance::bordered(
                [btn.rect.x, btn.rect.y, btn.rect.width, btn.rect.height],
                btn.bg,
                btn.border_color,
                if btn.is_active { 1.5 } else { 1.0 },
                CONTROL_CORNER_RADIUS_PX,
            ));
            if btn.id == WorkspaceSearchButtonId::ToggleReplace && !chrome.cell_mode {
                self.emit_icon(
                    text,
                    IconId::Replace,
                    btn.rect.x + btn.rect.width * 0.5,
                    btn.rect.y + btn.rect.height * 0.5,
                    chrome.icon_size,
                    btn.fg,
                    btn.rect,
                    occlude_overlays,
                );
                continue;
            }
            let bw = text.shape_into(btn.label, FontStyleKey::UI, &mut self.shaped_scratch);
            let bx = btn.rect.x + (btn.rect.width - bw).max(0.0) * 0.5;
            let by =
                compute_baseline_y(btn.rect.y, btn.rect.height, metrics.ascent, metrics.descent);
            self.emit_shaped_glyphs(
                bx,
                by,
                btn.fg,
                btn.rect,
                text,
                subpixel_lcd,
                occlude_overlays,
            );
        }

        // 3. Caixas `MiniInputVisual` recicladas (`Query`, `Replace`, `Include`, `Exclude`).
        for (idx, visible) in panel.visible_inputs.iter().enumerate() {
            if *visible {
                self.emit_mini_input_occluded(
                    &panel.inputs[idx],
                    text,
                    subpixel_lcd,
                    occlude_overlays,
                );
            }
        }

        // 4. Faixa compacta de resumo (`status_text`).
        if !panel.status_rect.is_empty() && !panel.status_text.is_empty() {
            let s_base = compute_baseline_y(
                panel.status_rect.y,
                panel.status_rect.height,
                metrics.ascent,
                metrics.descent,
            );
            text.shape_into(
                &panel.status_text,
                FontStyleKey::UI,
                &mut self.shaped_scratch,
            );
            self.emit_shaped_glyphs(
                panel.status_rect.x,
                s_base,
                panel.status_fg,
                panel.status_rect,
                text,
                subpixel_lcd,
                occlude_overlays,
            );
        }

        // 5. Linhas visíveis virtualizadas recortadas a `panel.list_rect`.
        let sf = chrome.scale_factor.max(self.scale_factor).max(1.0);
        let pad_x = chrome.sidebar_pad_x;
        let chevron_slot_w = chrome.sidebar_chevron_w;
        let mut stack_buf = StackBuf::<48>::new();

        for row in &panel.rows {
            let Some(clipped_row) = clip_rect(row.rect, panel.list_rect) else {
                continue;
            };
            let focus = (row.is_selected && panel.is_focused).then_some(panel.accent_color);
            self.emit_list_row_bg(clipped_row, row.bg, focus, sf);

            let row_geom =
                compute_search_row_geometry(chrome, panel.list_rect, row.rect, row.is_file_header);
            let row_metrics = if row.is_file_header {
                metrics
            } else {
                code_metrics
            };
            let baseline_y = compute_baseline_y(
                row.rect.y,
                row.rect.height,
                row_metrics.ascent,
                row_metrics.descent,
            );

            // Chevron em cabeçalhos de arquivo.
            if row.is_file_header && !row_geom.chevron_rect.is_empty() {
                let icon = if row.is_expanded {
                    IconId::ChevronDown
                } else {
                    IconId::ChevronRight
                };
                self.emit_icon(
                    text,
                    icon,
                    row_geom.chevron_rect.x + chevron_slot_w * 0.5,
                    row.rect.y + row.rect.height * 0.5,
                    chrome.icon_size,
                    row.dim_fg,
                    clipped_row,
                    occlude_overlays,
                );
            }

            // Checkbox `[x]` / `[-]` / `[ ]` via Quad SDF sem alocações.
            if !row_geom.checkbox_rect.is_empty() {
                let cb_size = (row_geom.checkbox_rect.height * 0.62).clamp(9.0, 14.0);
                let cb_x = row_geom.checkbox_rect.x
                    + ((row_geom.checkbox_rect.width - cb_size) * 0.5).max(0.0);
                let cb_y = row_geom.checkbox_rect.y
                    + ((row_geom.checkbox_rect.height - cb_size) * 0.5).max(0.0);
                // A marcação só decide algo ao substituir; fora disso fica neutra.
                let replacing = panel.visible_inputs[1];
                let mark = if replacing {
                    panel.accent_color
                } else {
                    row.dim_fg
                };
                self.quads.push(QuadInstance::bordered(
                    [cb_x, cb_y, cb_size, cb_size],
                    Rgba8::TRANSPARENT,
                    with_alpha(row.dim_fg, 0x90),
                    1.0,
                    3.0,
                ));
                if row.is_checked || row.is_indeterminate {
                    let icon = if row.is_checked {
                        IconId::Check
                    } else {
                        IconId::Minus
                    };
                    self.emit_icon(
                        text,
                        icon,
                        cb_x + cb_size * 0.5,
                        cb_y + cb_size * 0.5,
                        cb_size,
                        mark,
                        clipped_row,
                        occlude_overlays,
                    );
                }
            }

            let base_text = panel.row_text(row);
            let max_text_w = (row_geom.text_limit_x - row_geom.text_x).max(0.0);
            if max_text_w <= 1.0 {
                continue;
            }
            let Some(text_clip) = clip_rect(
                Rect::new(row_geom.text_x, row.rect.y, max_text_w, row.rect.height),
                panel.list_rect,
            ) else {
                continue;
            };

            let mut pen_x = row_geom.text_x;
            if row.is_file_header {
                let path_adv =
                    text.shape_into(base_text, FontStyleKey::UI_BOLD, &mut self.shaped_scratch);
                self.emit_shaped_glyphs(
                    pen_x,
                    baseline_y,
                    row.fg,
                    text_clip,
                    text,
                    subpixel_lcd,
                    occlude_overlays,
                );
                pen_x += path_adv + pad_x;

                stack_buf.clear();
                if row.is_dirty {
                    let _ = stack_buf.write_str("* ");
                }
                if row.is_stale {
                    let _ = stack_buf.write_str("[stale] ");
                }
                let _ = write!(&mut stack_buf, "({})", row.line_or_count);
                if pen_x < row_geom.text_limit_x {
                    text.shape_into(
                        stack_buf.as_str(),
                        FontStyleKey::UI,
                        &mut self.shaped_scratch,
                    );
                    self.emit_shaped_glyphs(
                        pen_x,
                        baseline_y,
                        if row.is_stale {
                            panel.error_fg
                        } else {
                            row.match_fg
                        },
                        text_clip,
                        text,
                        subpixel_lcd,
                        occlude_overlays,
                    );
                }
            } else {
                // Prefixo numérico `12: ` em pilha (zero heap).
                stack_buf.clear();
                let _ = write!(&mut stack_buf, "{}: ", row.line_or_count);
                let ln_adv = text.shape_into(
                    stack_buf.as_str(),
                    FontStyleKey::default(),
                    &mut self.shaped_scratch,
                );
                self.emit_shaped_glyphs(
                    pen_x,
                    baseline_y,
                    row.dim_fg,
                    text_clip,
                    text,
                    subpixel_lcd,
                    occlude_overlays,
                );
                pen_x += ln_adv;

                let hl_start = (row.highlight_range.0 as usize).min(base_text.len());
                let hl_end = hl_start
                    .saturating_add(row.highlight_range.1 as usize)
                    .min(base_text.len());
                let rep_preview = panel.row_replace_preview(row);
                let has_replace = !rep_preview.is_empty();

                if hl_start > 0 && base_text.is_char_boundary(hl_start) {
                    let adv = text.shape_into(
                        &base_text[..hl_start],
                        FontStyleKey::default(),
                        &mut self.shaped_scratch,
                    );
                    self.emit_shaped_glyphs(
                        pen_x,
                        baseline_y,
                        row.fg,
                        text_clip,
                        text,
                        subpixel_lcd,
                        occlude_overlays,
                    );
                    pen_x += adv;
                }

                if hl_start < hl_end
                    && base_text.is_char_boundary(hl_start)
                    && base_text.is_char_boundary(hl_end)
                {
                    let matched = &base_text[hl_start..hl_end];
                    let m_adv = text.shape_into(
                        matched,
                        FontStyleKey::code(true),
                        &mut self.shaped_scratch,
                    );
                    if let Some(bg_hl) = clip_rect(
                        Rect::new(
                            pen_x,
                            clipped_row.y + 1.0,
                            m_adv,
                            (clipped_row.height - 2.0).max(1.0),
                        ),
                        text_clip,
                    ) {
                        self.quads.push(QuadInstance::solid(
                            bg_hl.x,
                            bg_hl.y,
                            bg_hl.width,
                            bg_hl.height,
                            panel.match_bg,
                        ));
                    }
                    self.emit_shaped_glyphs(
                        pen_x,
                        baseline_y,
                        row.match_fg,
                        text_clip,
                        text,
                        subpixel_lcd,
                        occlude_overlays,
                    );
                    pen_x += m_adv;
                }

                if has_replace && pen_x < row_geom.text_limit_x {
                    let arrow_adv =
                        text.shape_into(" → ", FontStyleKey::default(), &mut self.shaped_scratch);
                    self.emit_shaped_glyphs(
                        pen_x,
                        baseline_y,
                        row.dim_fg,
                        text_clip,
                        text,
                        subpixel_lcd,
                        occlude_overlays,
                    );
                    pen_x += arrow_adv;

                    let rep_adv = text.shape_into(
                        rep_preview,
                        FontStyleKey::code(true),
                        &mut self.shaped_scratch,
                    );
                    self.emit_shaped_glyphs(
                        pen_x,
                        baseline_y,
                        row.replace_fg,
                        text_clip,
                        text,
                        subpixel_lcd,
                        occlude_overlays,
                    );
                    pen_x += rep_adv;
                }

                if hl_end < base_text.len()
                    && base_text.is_char_boundary(hl_end)
                    && pen_x < row_geom.text_limit_x
                {
                    text.shape_into(
                        &base_text[hl_end..],
                        FontStyleKey::default(),
                        &mut self.shaped_scratch,
                    );
                    self.emit_shaped_glyphs(
                        pen_x,
                        baseline_y,
                        row.fg,
                        text_clip,
                        text,
                        subpixel_lcd,
                        occlude_overlays,
                    );
                }
            }
        }

        // 6. Scrollbar vertical.
        if let Some(sb) = panel.scrollbar_v {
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
}

struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackBuf<N> {
    #[inline]
    const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.len = 0;
    }

    #[inline]
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl<const N: usize> fmt::Write for StackBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        let avail = N.saturating_sub(self.len);
        let take = bytes.len().min(avail);
        let mut valid = take;
        while valid > 0 && valid < bytes.len() && (bytes[valid] & 0b1100_0000) == 0b1000_0000 {
            valid -= 1;
        }
        self.buf[self.len..self.len + valid].copy_from_slice(&bytes[..valid]);
        self.len += valid;
        Ok(())
    }
}
