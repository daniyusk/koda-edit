//! Frame of the Extensions view.

use koda_text::TextMeasurer;

use crate::chrome_frame::ChromeControlFrame;
use crate::chrome_ids::{ChromeButtonId, ChromeIcon};
use crate::chrome_layout::{
    ChromeMetrics, compute_explorer_header_actions, compute_sidebar_chrome,
};
use crate::extensions_panel::{ExtensionRowVisual, ExtensionsHit, ExtensionsPanelFrame};
use crate::hit_test::HitTarget;
use crate::i18n::tr;
use crate::layout::SidebarMode;
use crate::render_frame::{Rect, ScrollbarVisual, SidebarFrame};
use crate::theme::ThemeRole;

use super::EditorCore;
use super::render_build::update_mini_input_visual_with;
use super::render_build_chrome::build_sidebar_header_tabs;
use super::render_build_scm_rows::put;

impl EditorCore {
    pub(super) fn build_extensions_sidebar(
        &mut self,
        metrics: &ChromeMetrics,
        sidebar_rect: Rect,
        divider_rect: Rect,
        workspace_bounds: Rect,
        has_desktop_rail: bool,
        measurer: &dyn TextMeasurer,
    ) -> SidebarFrame {
        let is_focused = self.extensions_has_focus();
        let mut p = self.scratch.take_extensions_panel();
        let mut sb = self.scratch.take_sidebar_frame();
        let theme = self.session.theme();
        let geom = compute_sidebar_chrome(metrics, sidebar_rect, true, 0);
        let filter_rect = geom.filter_box_rect.unwrap_or(Rect::ZERO);

        p.background = theme.bg_or_fg(ThemeRole::SidebarBg);
        p.fg = theme.style(ThemeRole::SidebarFg).fg;
        p.dim_fg = theme.style(ThemeRole::SidebarIgnoredFg).fg;
        p.warning_fg = theme.style(ThemeRole::DiagnosticWarning).fg;
        sb.background = p.background;
        sb.divider_color = theme.bg_or_fg(ThemeRole::PaneDivider);
        sb.header_fg = theme.style(ThemeRole::SidebarHeaderFg).fg;
        sb.match_fg = theme.style(ThemeRole::OverlayMatchFg).fg;
        sb.accent_color = theme.style(ThemeRole::TabAccent).fg;
        update_mini_input_visual_with(
            &mut p.filter,
            theme,
            metrics,
            &self.dock.extensions().filter,
            filter_rect,
            is_focused,
            theme.bg_or_fg(ThemeRole::OverlayInputBg),
            if is_focused {
                sb.accent_color
            } else {
                sb.divider_color
            },
            p.fg,
            p.dim_fg,
            measurer,
        );

        // Header: actions on the right, then the title or the view tabs.
        let slots = compute_explorer_header_actions(metrics, geom.header_rect);
        let hovered = self.input.hovered_chrome();
        let mut limit = geom.header_rect.right();
        for ((slot, rect), (id, icon)) in sb
            .header_actions
            .iter_mut()
            .rev()
            .zip(slots.into_iter().rev())
            .zip([
                (ChromeButtonId::RefreshExtensions, ChromeIcon::Refresh),
                (ChromeButtonId::InstallExtension, ChromeIcon::Plus),
            ])
        {
            if rect.is_empty() {
                continue;
            }
            limit = limit.min(rect.x);
            *slot = ChromeControlFrame {
                id,
                rect,
                icon: Some(icon),
                hovered: hovered == Some(id),
                active: false,
                enabled: true,
            };
        }
        let tabs = build_sidebar_header_tabs(
            metrics,
            geom.header_rect,
            limit,
            theme,
            SidebarMode::Extensions,
            has_desktop_rail,
        );

        let hl = self.input.hit_layout_mut();
        hl.set_sidebar_bounds(Some(sidebar_rect));
        hl.push_sidebar(sidebar_rect, HitTarget::Extensions(ExtensionsHit::Area));
        hl.push_sidebar_divider(divider_rect, workspace_bounds);
        for tab in tabs.tabs.iter().flatten() {
            hl.push_sidebar(tab.rect, HitTarget::WorkspaceSearchButton(tab.id));
        }
        for action in &sb.header_actions {
            if !action.rect.is_empty() {
                hl.push_sidebar(action.rect, HitTarget::Chrome(action.id));
            }
        }
        hl.push_sidebar(
            p.filter.box_rect,
            HitTarget::Extensions(ExtensionsHit::Filter {
                text_rect: p.filter.text_rect,
            }),
        );

        self.populate_extension_rows(metrics, geom.list_rect, &mut p);

        sb.mode = SidebarMode::Extensions;
        sb.mode_tabs = tabs.tabs;
        sb.brand_rect = tabs.brand_rect;
        sb.title_rect = tabs.title_rect;
        sb.bounds = sidebar_rect;
        sb.header_rect = geom.header_rect;
        sb.header_title.clear();
        sb.header_title.push_str(tr("EXTENSIONS"));
        sb.filter_input = None;
        sb.list_rect = p.list_rect;
        sb.divider_rect = divider_rect;
        sb.is_focused = is_focused;
        sb.extensions_panel = Some(p);
        sb
    }

    fn populate_extension_rows(
        &mut self,
        metrics: &ChromeMetrics,
        area: Rect,
        p: &mut ExtensionsPanelFrame,
    ) {
        let row_h = if metrics.cell_mode {
            2.0
        } else {
            (metrics.sidebar_row_h * 2.0).round()
        };
        let panel = self.dock.extensions_mut();
        panel.fits = (area.height / row_h).floor().max(1.0) as usize;
        panel.scroll_by(0);
        let panel = self.dock.extensions();
        let (total, first) = (panel.len(), panel.scroll_row);
        let overflows = total > panel.fits;
        let width = if overflows {
            (area.width - metrics.sidebar_sb_w).max(0.0)
        } else {
            area.width
        };
        p.list_rect = Rect::new(area.x, area.y, width, area.height);

        if total == 0 {
            let text = if !panel.loaded {
                "Loading…"
            } else if panel.items().is_empty() {
                "No extensions yet. Use + to install one from a folder."
            } else {
                "No extension matches this search."
            };
            p.notice.push_str(tr(text));
            let pad = metrics.sidebar_pad_x;
            p.notice_rect = Rect::new(
                area.x + pad,
                area.y,
                (area.width - pad * 2.0).max(0.0),
                (metrics.sidebar_row_h * 2.0).min(area.height),
            );
        }

        let theme = self.session.theme();
        let hl = self.input.hit_layout_mut();
        for i in first..total {
            let y = area.y + (i - first) as f32 * row_h;
            if y >= area.bottom() {
                break;
            }
            let Some(item) = panel.row(i) else { break };
            let rect = Rect::new(area.x, y, width, row_h.min(area.bottom() - y));
            let name = put(&mut p.arena, &item.name);
            let version = put(&mut p.arena, &item.version);
            let start = p.arena.len() as u32;
            if !item.error.is_empty() {
                p.arena.push_str(&item.error);
            } else if !item.missing.is_empty() {
                p.arena.push_str(tr("Not found: "));
                p.arena.push_str(&item.missing);
            } else {
                p.arena.push_str(tr(item.source.label()));
                if !item.provides.is_empty() {
                    p.arena.push_str(" · ");
                    p.arena.push_str(&item.provides);
                }
            }
            p.rows.push(ExtensionRowVisual {
                rect,
                icon: item.icon,
                name,
                version,
                detail: (start, p.arena.len() as u32 - start),
                warns: !item.error.is_empty(),
                bg: if i == panel.selected {
                    Some(theme.bg_or_fg(ThemeRole::SidebarSelectedBg))
                } else {
                    (panel.hovered == Some(i)).then(|| theme.bg_or_fg(ThemeRole::SidebarHoverBg))
                },
            });
            hl.push_sidebar(rect, HitTarget::Extensions(ExtensionsHit::Row(i as u32)));
        }

        if overflows && width > 0.0 {
            let track = Rect::new(area.x + width, area.y, metrics.sidebar_sb_w, area.height);
            let thumb_h = (track.height * panel.fits as f32 / total as f32)
                .clamp(metrics.sidebar_min_thumb.min(track.height), track.height);
            let at = first as f32 / (total - panel.fits) as f32;
            hl.push_sidebar(
                track,
                HitTarget::Extensions(ExtensionsHit::Track { track_rect: track }),
            );
            p.scrollbar = Some(ScrollbarVisual {
                track_rect: track,
                thumb_rect: Rect::new(
                    track.x + 1.0,
                    track.y + at * (track.height - thumb_h),
                    (track.width - 2.0).max(1.0),
                    thumb_h,
                ),
                track_color: theme.bg_or_fg(ThemeRole::ScrollbarTrack),
                thumb_color: theme.bg_or_fg(ThemeRole::ScrollbarThumb),
                byte_proportional: false,
            });
        }
    }
}
