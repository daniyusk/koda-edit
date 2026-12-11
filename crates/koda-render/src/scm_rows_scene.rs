//! Emissão GPU das linhas do painel Git (arquivos, commits, badges, ações `+`/`−`)
//! e do grafo topológico nos mesmos 2 draw calls (quads + glifos).

use koda_core::chrome_layout::{CONTROL_CORNER_RADIUS_PX, ChromeMetrics, compute_scm_row_geometry};
use koda_core::scm_frame::{ScmPanelFrame, ScmRowKind, ScmRowVisual};
use koda_core::{Rect, Rgba8, SCM_GRAPH_DOWN, SCM_GRAPH_LEFT, SCM_GRAPH_RIGHT, SCM_GRAPH_UP};

use crate::menu_scene::{BOLD, REGULAR, with_alpha};
use crate::primitives::QuadInstance;
use crate::scene::{SceneBuilder, clip_rect, compute_baseline_y};
use crate::text::TextSystem;

impl SceneBuilder {
    pub(super) fn emit_scm_row(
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
        let show_action = row.action.is_some() && (row.bg.is_some() || row.is_selected);
        let g = compute_scm_row_geometry(
            chrome,
            row.rect,
            row.indent,
            lanes,
            row.badge != 0,
            show_action,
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
            let btn_rect = Rect::new(
                a.x + 2.0,
                a.y + 2.0,
                (a.width - 4.0).max(0.0),
                (a.height - 4.0).max(0.0),
            );
            if let Some(br) = clip_rect(btn_rect, clip) {
                self.quads.push(QuadInstance::rounded(
                    br.x,
                    br.y,
                    br.width,
                    br.height,
                    with_alpha(p.accent, 0x30),
                    CONTROL_CORNER_RADIUS_PX,
                ));
            }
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
        let max_d = (row.rect.height * 0.6).max(1.0);
        let d = (lw * 0.62).clamp(6.0_f32.min(max_d), max_d).round();
        let (x, y) = (cx - d * 0.5, mid - d * 0.5);
        if let Some(nr) = clip_rect(Rect::new(x, y, d, d), clip) {
            let radius = (d * 0.5).min(nr.width * 0.5).min(nr.height * 0.5);
            if row.graph.is_merge {
                self.quads.push(QuadInstance::bordered(
                    [nr.x, nr.y, nr.width, nr.height],
                    p.background,
                    color(n),
                    thick,
                    radius,
                ));
            } else {
                self.quads.push(QuadInstance::rounded(
                    nr.x,
                    nr.y,
                    nr.width,
                    nr.height,
                    color(n),
                    radius,
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use koda_core::chrome_layout::ChromeMetrics;
    use koda_core::scm_frame::{ScmPanelFrame, ScmRowKind, ScmRowVisual};
    use koda_core::{EditorConfig, MiniInputVisual, Rect, Rgba8, ScmGraphCells};

    use crate::scene::SceneBuilder;
    use crate::text::{FontConfig, TextSystem};

    #[test]
    fn scm_graph_short_row_never_panics_and_clips_nodes_and_action_buttons_to_list_rect() {
        let mut scene = SceneBuilder::new();
        let mut text = TextSystem::new(FontConfig::default());
        let chrome = ChromeMetrics::from_config(&EditorConfig::default(), 8.0);
        let list_rect = Rect::new(0.0, 40.0, 220.0, 20.0);
        let bg = Rgba8::rgba(20, 20, 24, 255);
        let fg = Rgba8::rgba(230, 230, 230, 255);
        let dim_fg = Rgba8::rgba(140, 140, 150, 255);
        let accent = Rgba8::rgba(80, 200, 120, 255);
        let mut panel = ScmPanelFrame {
            bounds: Rect::new(0.0, 0.0, 220.0, 60.0),
            text_arena: String::from("abc1234 feat: test"),
            buttons: Vec::new(),
            input: MiniInputVisual {
                box_rect: Rect::ZERO,
                text_rect: Rect::ZERO,
                text: Default::default(),
                placeholder: Default::default(),
                cursor_rect: None,
                selection_rect: None,
                is_focused: false,
                bg,
                fg,
                placeholder_fg: dim_fg,
                border_color: dim_fg,
                selection_color: accent,
                cursor_color: accent,
            },
            input_visible: false,
            filter_label: (0, 0),
            filter_rect: Rect::ZERO,
            notice: (0, 0),
            notice_rect: Rect::ZERO,
            notice_is_error: false,
            list_rect,
            rows: Vec::new(),
            scrollbar_v: None,
            lane_w: 14.0,
            lane_colors: [accent; 6],
            background: bg,
            fg,
            dim_fg,
            divider_color: dim_fg,
            accent,
            button_bg: bg,
            error_fg: fg,
            is_focused: true,
        };

        // 1) Linha de histórico com altura < 10.0 px (antes disparava panic em f32::clamp)
        //    parcialmente fora do topo de `list_rect`.
        let mut cells = [0u8; 12];
        cells[0] = koda_core::SCM_GRAPH_UP | koda_core::SCM_GRAPH_DOWN;
        let short_commit = ScmRowVisual {
            rect: Rect::new(0.0, 38.0, 220.0, 6.0),
            row: 0,
            kind: ScmRowKind::Commit,
            label: (0, 7),
            detail: (8, 10),
            refs: (0, 0),
            badge: 0,
            badge_fg: Rgba8::TRANSPARENT,
            fg,
            bg: None,
            is_selected: false,
            indent: 0,
            action: None,
            action_rect: Rect::ZERO,
            graph_rect: Rect::new(8.0, 38.0, 14.0, 6.0),
            graph: ScmGraphCells {
                width: 1,
                node: 0,
                is_merge: false,
                cells,
            },
        };
        // 2) Linha de arquivo parcialmente abaixo de `list_rect.bottom()` com botão `+`.
        let partial_file = ScmRowVisual {
            rect: Rect::new(0.0, 52.0, 220.0, 22.0),
            row: 1,
            kind: ScmRowKind::File,
            label: (0, 7),
            detail: (0, 0),
            refs: (0, 0),
            badge: b'M',
            badge_fg: accent,
            fg,
            bg: Some(Rgba8::rgba(40, 44, 52, 255)),
            is_selected: true,
            indent: 0,
            action: Some(true),
            action_rect: Rect::ZERO,
            graph_rect: Rect::ZERO,
            graph: ScmGraphCells::default(),
        };
        panel.rows.push(short_commit);
        panel.rows.push(partial_file);

        for row in &panel.rows {
            scene.emit_scm_row(&panel, row, &chrome, &mut text, false);
        }
        assert!(!scene.quads.is_empty());
        for q in &scene.quads {
            let [x, y, w, h] = q.bounds;
            assert!(x >= list_rect.x - 0.5 && x + w <= list_rect.right() + 0.5);
            assert!(
                y >= list_rect.y - 0.5 && y + h <= list_rect.bottom() + 0.5,
                "quad {q:?} vazou fora de {list_rect:?}"
            );
        }
    }
}
