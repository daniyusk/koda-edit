//! Projeção do painel Git ([`ScmPanelFrame`]) nos mesmos 2 draw calls (quads + glifos).
//! O grafo do histórico é desenhado com quads: meios-segmentos por célula e o nó como
//! círculo SDF (anel em commits de merge).

use koda_core::chrome_layout::{CONTROL_CORNER_RADIUS_PX, ChromeMetrics, compute_scm_row_geometry};
use koda_core::scm_frame::{ScmButtonId, ScmPanelFrame, ScmRowKind, ScmRowVisual};
use koda_core::{Rect, Rgba8, SCM_GRAPH_DOWN, SCM_GRAPH_LEFT, SCM_GRAPH_RIGHT, SCM_GRAPH_UP};

use crate::icons::IconId;
use crate::menu_scene::{BOLD, REGULAR, with_alpha};
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, clip_rect, compute_baseline_y};
use crate::text::TextSystem;

impl SceneBuilder {
    /// Emite o conteúdo do painel Git (o cabeçalho com as abas já foi emitido).
    pub(crate) fn emit_scm_panel(
        &mut self,
        p: &ScmPanelFrame,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let metrics = text.metrics();
        for b in &p.buttons {
            self.emit_scm_button(p, b, chrome, text, subpixel_lcd);
        }
        if p.input_visible {
            self.emit_mini_input_occluded(&p.input, text, subpixel_lcd, true);
        }
        if !p.filter_rect.is_empty() {
            let by = compute_baseline_y(
                p.filter_rect.y,
                p.filter_rect.height,
                metrics.ascent,
                metrics.descent,
            );
            self.emit_text_fit(
                text,
                p.text(p.filter_label),
                BOLD,
                p.filter_rect.x,
                by,
                p.filter_rect.width,
                p.fg,
                p.filter_rect,
                subpixel_lcd,
                true,
            );
        }
        if !p.notice_rect.is_empty() {
            self.emit_scm_notice(p, text, subpixel_lcd);
        }
        for row in &p.rows {
            self.emit_scm_row(p, row, chrome, text, subpixel_lcd);
        }
        if let Some(sb) = p.scrollbar_v
            && !sb.thumb_rect.is_empty()
        {
            let r = sb.thumb_rect;
            self.quads.push(QuadInstance::rounded(
                r.x,
                r.y,
                r.width,
                r.height,
                sb.thumb_color,
                (r.width * 0.45).min(4.0),
            ));
        }
    }

    fn emit_scm_button(
        &mut self,
        p: &ScmPanelFrame,
        b: &koda_core::scm_frame::ScmButtonVisual,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let r = b.rect;
        let metrics = text.metrics();
        let primary = matches!(b.id, ScmButtonId::Commit | ScmButtonId::TrustWorkspace);
        let is_tab = matches!(b.id, ScmButtonId::ViewChanges | ScmButtonId::ViewHistory);
        let (bg, border, fg) = if !b.enabled {
            (p.button_bg, p.divider_color, with_alpha(p.dim_fg, 0x90))
        } else if primary && b.is_active {
            (p.accent, p.accent, p.background)
        } else if b.is_active {
            (p.background, p.accent, p.fg)
        } else {
            let bg = if b.is_hovered {
                with_alpha(p.accent, 0x30)
            } else {
                p.button_bg
            };
            (bg, p.divider_color, p.fg)
        };
        if is_tab {
            if b.is_hovered && !b.is_active {
                self.quads.push(QuadInstance::rounded(
                    r.x,
                    r.y,
                    r.width,
                    r.height,
                    with_alpha(p.accent, 0x20),
                    CONTROL_CORNER_RADIUS_PX,
                ));
            }
            if b.is_active {
                // Sublinhado + negrito: a aba ativa não depende só da cor.
                let h = (2.0 * chrome.effective_scale).round().max(1.0);
                self.quads.push(QuadInstance::solid(
                    r.x,
                    r.bottom() - h,
                    r.width,
                    h,
                    p.accent,
                ));
            }
        } else {
            self.quads.push(QuadInstance::bordered(
                [r.x, r.y, r.width, r.height],
                bg,
                border,
                if b.is_hovered { 1.5 } else { 1.0 },
                CONTROL_CORNER_RADIUS_PX,
            ));
        }
        let mut x = r.x + (chrome.sidebar_header_tab_pad_x * 0.5).max(2.0);
        let label = p.text(b.label);
        let icon = match b.id {
            ScmButtonId::Branch => Some(IconId::Branch),
            ScmButtonId::Refresh => Some(IconId::Refresh),
            _ => None,
        };
        if let Some(icon) = icon
            && chrome.icon_size > 0.0
        {
            let size = chrome.icon_size;
            let cx = if b.id == ScmButtonId::Refresh {
                r.x + r.width * 0.5
            } else {
                x + size * 0.5
            };
            self.emit_icon(text, icon, cx, r.y + r.height * 0.5, size, fg, r, true);
            if b.id == ScmButtonId::Refresh {
                return;
            }
            x += size + chrome.status_bar_icon_gap;
        }
        let style = if b.is_active { BOLD } else { REGULAR };
        let by = compute_baseline_y(r.y, r.height, metrics.ascent, metrics.descent);
        if icon.is_none() {
            let w = text.shape_into(label, style, &mut self.shaped_scratch);
            x = r.x + ((r.width - w) * 0.5).max(2.0);
        }
        self.emit_text_fit(
            text,
            label,
            style,
            x,
            by,
            r.right() - x - 2.0,
            fg,
            r,
            subpixel_lcd,
            true,
        );
    }

    fn emit_scm_notice(&mut self, p: &ScmPanelFrame, text: &mut TextSystem, subpixel_lcd: bool) {
        let r = p.notice_rect;
        let metrics = text.metrics();
        let fg = if p.notice_is_error {
            p.error_fg
        } else {
            p.dim_fg
        };
        let line_h = (r.height * 0.5).max(1.0);
        let notice = p.text(p.notice);
        // Quebra simples em duas linhas no último espaço que cabe.
        let full_w = text.shape_into(notice, REGULAR, &mut self.shaped_scratch);
        let mut split = notice.len();
        if full_w > r.width {
            for (i, _) in notice.match_indices(' ') {
                if text.shape_into(&notice[..i], REGULAR, &mut self.shaped_scratch) > r.width {
                    break;
                }
                split = i;
            }
        }
        let (a, b) = notice.split_at(split);
        for (i, line) in [a, b.trim_start()].into_iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let y = r.y + line_h * i as f32;
            let by = compute_baseline_y(y, line_h, metrics.ascent, metrics.descent);
            self.emit_text_fit(
                text,
                line,
                REGULAR,
                r.x,
                by,
                r.width,
                fg,
                r,
                subpixel_lcd,
                true,
            );
        }
    }

    fn emit_scm_row(
        &mut self,
        p: &ScmPanelFrame,
        row: &ScmRowVisual,
        chrome: &ChromeMetrics,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        let Some(clip) = clip_rect(row.rect, p.list_rect) else {
            return;
        };
        let metrics = text.metrics();
        if let Some(bg) = row.bg {
            self.quads.push(QuadInstance::solid(
                clip.x,
                clip.y,
                clip.width,
                clip.height,
                bg,
            ));
        }
        if row.is_selected && p.is_focused {
            let w = (2.0 * chrome.effective_scale).round().max(1.0);
            self.quads.push(QuadInstance::solid(
                clip.x,
                clip.y,
                w,
                clip.height,
                p.accent,
            ));
        }
        let lanes = if row.kind == ScmRowKind::Commit {
            row.graph.width.max(row.graph.node + 1)
        } else {
            0
        };
        let g = compute_scm_row_geometry(
            chrome,
            row.rect,
            row.indent,
            lanes,
            row.badge != 0,
            row.action.is_some(),
        );
        if lanes > 0 {
            self.emit_scm_graph(p, row, clip);
        }
        let by = compute_baseline_y(row.rect.y, row.rect.height, metrics.ascent, metrics.descent);
        let style = if row.kind == ScmRowKind::Section {
            BOLD
        } else {
            REGULAR
        };
        let mut x = g.label_x;
        let limit = g.label_limit_x;
        // Decorações de refs (`HEAD -> main, origin/main`) antes do assunto.
        let refs = p.text(row.refs);
        if !refs.is_empty() {
            let w = self.emit_text_fit(
                text,
                refs,
                BOLD,
                x,
                by,
                (limit - x) * 0.45,
                p.accent,
                clip,
                subpixel_lcd,
                true,
            );
            x += w + chrome.tab_cell_w;
        }
        let w = self.emit_text_fit(
            text,
            p.text(row.label),
            style,
            x,
            by,
            (limit - x).max(0.0),
            row.fg,
            clip,
            subpixel_lcd,
            true,
        );
        x += w + chrome.tab_cell_w;
        let detail = p.text(row.detail);
        if !detail.is_empty() && x < limit {
            self.emit_text_fit(
                text,
                detail,
                REGULAR,
                x,
                by,
                limit - x,
                p.dim_fg,
                clip,
                subpixel_lcd,
                true,
            );
        }
        if row.badge != 0 && !g.badge_rect.is_empty() {
            let mut buf = [0u8; 4];
            let s = char::from(row.badge).encode_utf8(&mut buf);
            let bw = text.shape_into(s, BOLD, &mut self.shaped_scratch);
            let bx = g.badge_rect.x + ((g.badge_rect.width - bw) * 0.5).max(0.0);
            self.emit_text_fit(
                text,
                s,
                BOLD,
                bx,
                by,
                g.badge_rect.width,
                row.badge_fg,
                clip,
                subpixel_lcd,
                true,
            );
        }
        if let Some(stage) = row.action
            && !g.action_rect.is_empty()
            && (row.bg.is_some() || row.is_selected)
        {
            let a = g.action_rect;
            let s = if stage { "+" } else { "−" };
            self.quads.push(QuadInstance::rounded(
                a.x + 2.0,
                a.y + 2.0,
                a.width - 4.0,
                a.height - 4.0,
                with_alpha(p.accent, 0x30),
                CONTROL_CORNER_RADIUS_PX,
            ));
            let sw = text.shape_into(s, BOLD, &mut self.shaped_scratch);
            let sx = a.x + ((a.width - sw) * 0.5).max(0.0);
            self.emit_text_fit(
                text,
                s,
                BOLD,
                sx,
                by,
                a.width,
                p.fg,
                clip,
                subpixel_lcd,
                true,
            );
        }
    }

    fn emit_scm_graph(&mut self, p: &ScmPanelFrame, row: &ScmRowVisual, clip: Rect) {
        let lw = p.lane_w.max(4.0);
        let thick = (lw * 0.16).clamp(1.5, 3.0).round();
        let top = row.rect.y;
        let mid = row.rect.y + row.rect.height * 0.5;
        let bottom = row.rect.bottom();
        let width = usize::from(row.graph.width.max(row.graph.node + 1)).min(row.graph.cells.len());
        let color = |c: usize| p.lane_colors[c % p.lane_colors.len()];
        let seg = |quads: &mut Vec<QuadInstance>, x: f32, y: f32, w: f32, h: f32, c: Rgba8| {
            if let Some(r) = clip_rect(Rect::new(x, y, w, h), clip) {
                quads.push(QuadInstance::solid(r.x, r.y, r.width, r.height, c));
            }
        };
        for c in 0..width {
            let bits = row.graph.cells[c];
            if bits == 0 {
                continue;
            }
            let cx = row.graph_rect.x + (c as f32 + 0.5) * lw;
            let col = color(c);
            let hx = (cx - thick * 0.5).round();
            if bits & SCM_GRAPH_UP != 0 {
                seg(&mut self.quads, hx, top, thick, mid - top, col);
            }
            if bits & SCM_GRAPH_DOWN != 0 {
                seg(&mut self.quads, hx, mid, thick, bottom - mid, col);
            }
            let hy = (mid - thick * 0.5).round();
            let node_col = color(usize::from(row.graph.node));
            if bits & SCM_GRAPH_LEFT != 0 {
                seg(
                    &mut self.quads,
                    cx - lw * 0.5,
                    hy,
                    lw * 0.5 + thick * 0.5,
                    thick,
                    node_col,
                );
            }
            if bits & SCM_GRAPH_RIGHT != 0 {
                seg(
                    &mut self.quads,
                    cx - thick * 0.5,
                    hy,
                    lw * 0.5 + thick * 0.5,
                    thick,
                    node_col,
                );
            }
        }
        let n = usize::from(row.graph.node);
        let cx = row.graph_rect.x + (n as f32 + 0.5) * lw;
        let d = (lw * 0.62).clamp(6.0, row.rect.height * 0.6).round();
        let (x, y) = (cx - d * 0.5, mid - d * 0.5);
        if row.graph.is_merge {
            self.quads.push(QuadInstance::bordered(
                [x, y, d, d],
                p.background,
                color(n),
                thick,
                d * 0.5,
            ));
        } else {
            self.quads
                .push(QuadInstance::rounded(x, y, d, d, color(n), d * 0.5));
        }
    }
}
