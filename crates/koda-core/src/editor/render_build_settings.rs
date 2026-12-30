//! Construção zero-alocação do [`SettingsPageFrame`] (`PaneItem::Settings`),
//! consumindo a geometria pura de [`crate::chrome_layout::settings`].

use std::fmt::Write as _;

use koda_text::TextMeasurer;

use crate::arena::PaneId;
use crate::chrome_layout::{
    ChromeMetrics, SettingsPageGeometry, compute_settings_page_geometry,
    compute_settings_scrollbar_rects, compute_theme_grid_metrics,
};
use crate::config::ThemePreset;
use crate::hit_test::HitTarget;
use crate::i18n::{Lang, tr, tr_static};
use crate::render_frame::{Rect, ScrollbarVisual};
use crate::settings_page::{
    SettingsChipVisual, SettingsControlId, SettingsHit, SettingsPageFrame, SettingsRowVisual,
};
use crate::tab_style::{TabClose, TabHighlight, TabWidth};
use crate::theme::{Theme, ThemeRole, syntax_role};

use super::EditorCore;
use super::render_build::update_mini_input_visual_with;

#[inline]
fn contains_ascii_icase(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let nb = needle.as_bytes();
    let hb = haystack.as_bytes();
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

#[inline]
fn matches_query(query: &str, a: &str, b: &str) -> bool {
    contains_ascii_icase(a, query) || contains_ascii_icase(b, query)
}

fn put_arena_fmt(arena: &mut String, args: std::fmt::Arguments<'_>) -> (u32, u32) {
    let start = arena.len() as u32;
    let _ = arena.write_fmt(args);
    (start, arena.len() as u32 - start)
}

/// Horizontal padding inside a chip, in logical pixels.
const CHIP_PAD_PX: f32 = 11.0;
/// Narrowest chip, in logical pixels.
const CHIP_MIN_PX: f32 = 34.0;

struct SettingsBuildCtx<'a> {
    metrics: &'a ChromeMetrics,
    geom: SettingsPageGeometry,
    scroll_y: f32,
    hovered: Option<SettingsControlId>,
    focused_ctrl: Option<SettingsControlId>,
    query: &'a str,
    arena: &'a mut String,
    rows: &'a mut Vec<SettingsRowVisual>,
    nav_controls: &'a mut Vec<(SettingsControlId, f32, f32)>,
    measurer: &'a dyn TextMeasurer,
    section: Option<&'static str>,
    hl: &'a mut crate::HitLayout,
}

impl SettingsBuildCtx<'_> {
    fn push_section_header(&mut self, cursor_y: &mut f32, title: &'static str) {
        let rect = Rect::new(
            self.geom.content_x,
            *cursor_y,
            self.geom.max_col_w,
            self.geom.section_h,
        );
        *cursor_y += self.geom.section_h + self.geom.row_gap;
        if rect.bottom() >= self.geom.body_rect.y && rect.y <= self.geom.body_rect.bottom() {
            self.rows.push(SettingsRowVisual::SectionHeader {
                rect,
                title: tr_static(title),
            });
        }
    }

    /// Starts a section. Its header is only drawn if a row matches the search.
    fn begin(&mut self, section: &'static str) {
        self.section = Some(section);
    }

    fn toggle(
        &mut self,
        cursor_y: &mut f32,
        title: &'static str,
        description: &'static str,
        id: SettingsControlId,
        on: bool,
    ) {
        let label = if on { "On" } else { "Off" };
        self.row(cursor_y, title, description, None, &[(id, label, on)]);
    }

    fn row(
        &mut self,
        cursor_y: &mut f32,
        title: &'static str,
        description: &'static str,
        value_fmt: Option<std::fmt::Arguments<'_>>,
        specs: &[(SettingsControlId, &'static str, bool)],
    ) {
        // A pessoa pode buscar no idioma da interface ou pelo nome original.
        let original = matches_query(self.query, title, description);
        let (title, description) = (tr_static(title), tr_static(description));
        if !original && !matches_query(self.query, title, description) {
            return;
        }
        if let Some(section) = self.section.take() {
            self.push_section_header(cursor_y, section);
        }
        let rect = Rect::new(
            self.geom.content_x,
            *cursor_y,
            self.geom.max_col_w,
            self.geom.row_h,
        );
        let content_top = rect.y + self.scroll_y - self.geom.body_rect.y;
        let content_bottom = content_top + self.geom.row_h;
        for &(id, _, _) in specs.iter().take(4) {
            self.nav_controls.push((id, content_top, content_bottom));
        }
        *cursor_y += self.geom.row_h + self.geom.row_gap;
        if rect.bottom() < self.geom.body_rect.y || rect.y > self.geom.body_rect.bottom() {
            return;
        }
        let value = value_fmt.map_or((0, 0), |args| put_arena_fmt(self.arena, args));
        let mut buttons = [None, None, None, None];
        let chip_y = if self.metrics.cell_mode {
            rect.y
        } else {
            rect.y + ((rect.height - self.geom.chip_h) * 0.5).round()
        };
        let mut rx = rect.right();
        for (slot_idx, &(id, label, active)) in specs.iter().rev().enumerate() {
            let target_slot = specs.len() - 1 - slot_idx;
            if target_slot >= 4 {
                continue;
            }
            let label = tr_static(label);
            let w = if self.metrics.cell_mode {
                (label.chars().count() as f32 + 2.0).max(3.0)
            } else {
                (self.measurer.label_width(label) + CHIP_PAD_PX * 2.0 * self.geom.scale)
                    .max(CHIP_MIN_PX * self.geom.scale)
                    .ceil()
            };
            rx -= w;
            let crect = Rect::new(rx.max(rect.x), chip_y, w, self.geom.chip_h);
            rx -= self.geom.chip_gap;
            buttons[target_slot] = Some(SettingsChipVisual {
                id,
                rect: crect,
                label,
                active,
                hovered: self.hovered == Some(id),
                focused: self.focused_ctrl == Some(id),
                swatch: None,
            });
            if crect.bottom() >= self.geom.body_rect.y && crect.y <= self.geom.body_rect.bottom() {
                self.hl
                    .push_settings(crect, HitTarget::Settings(SettingsHit::Control(id)));
            }
        }
        self.rows.push(SettingsRowVisual::SettingItem {
            rect,
            title,
            description,
            value,
            buttons,
        });
    }

    fn push_theme_grid(&mut self, cursor_y: &mut f32, active_theme: ThemePreset, sys_dark: bool) {
        let matching = ThemePreset::ALL.iter().any(|&p| {
            matches_query(self.query, "Color Theme Presets", p.display_name())
                || matches_query(self.query, p.as_str(), p.category_label())
        });
        if !matching {
            return;
        }
        self.push_section_header(cursor_y, "Color Theme Presets");
        let grid = compute_theme_grid_metrics(self.metrics, &self.geom);
        let empty_card = SettingsChipVisual {
            id: SettingsControlId::ThemePreset(ThemePreset::Dark),
            rect: Rect::ZERO,
            label: "",
            active: false,
            hovered: false,
            focused: false,
            swatch: None,
        };
        let mut row_cards = [empty_card; 3];
        let mut col_idx = 0usize;

        for &preset in ThemePreset::ALL {
            if !(matches_query(self.query, "Color Theme Presets", preset.display_name())
                || matches_query(self.query, preset.as_str(), preset.category_label()))
            {
                continue;
            }
            let cx = self.geom.content_x + col_idx as f32 * (grid.card_w + grid.card_gap);
            let crect = Rect::new(cx, *cursor_y, grid.card_w, self.geom.card_h);
            let pt = Theme::for_preset(preset, sys_dark);
            let swatch = Some([
                pt.bg_or_fg(ThemeRole::EditorBg),
                pt.style(ThemeRole::TabAccent).fg,
                pt.style(ThemeRole::Syntax(syntax_role::KEYWORD)).fg,
            ]);
            let cid = SettingsControlId::ThemePreset(preset);
            let card_top = crect.y + self.scroll_y - self.geom.body_rect.y;
            self.nav_controls
                .push((cid, card_top, card_top + self.geom.card_h));
            row_cards[col_idx] = SettingsChipVisual {
                id: cid,
                rect: crect,
                label: tr_static(preset.display_name()),
                active: active_theme == preset,
                hovered: self.hovered == Some(cid),
                focused: self.focused_ctrl == Some(cid),
                swatch,
            };
            if crect.bottom() >= self.geom.body_rect.y && crect.y <= self.geom.body_rect.bottom() {
                self.hl
                    .push_settings(crect, HitTarget::Settings(SettingsHit::Control(cid)));
            }
            col_idx += 1;
            if col_idx == grid.cols {
                if crect.bottom() >= self.geom.body_rect.y
                    && crect.y <= self.geom.body_rect.bottom()
                {
                    self.rows.push(SettingsRowVisual::ThemeCardRow {
                        count: col_idx as u8,
                        cards: row_cards,
                    });
                }
                *cursor_y += self.geom.card_h + self.geom.row_gap;
                col_idx = 0;
                row_cards = [empty_card; 3];
            }
        }
        if col_idx > 0 {
            let crect = row_cards[0].rect;
            if crect.bottom() >= self.geom.body_rect.y && crect.y <= self.geom.body_rect.bottom() {
                self.rows.push(SettingsRowVisual::ThemeCardRow {
                    count: col_idx as u8,
                    cards: row_cards,
                });
            }
            *cursor_y += self.geom.card_h + self.geom.row_gap;
        }
    }
}

impl EditorCore {
    /// Constrói o [`SettingsPageFrame`] de `pane_id` dentro de `bounds` (0 alocações/frame).
    pub(crate) fn build_settings_page_frame(
        &mut self,
        metrics: &ChromeMetrics,
        pane_id: PaneId,
        bounds: Rect,
        is_focused: bool,
        measurer: &dyn TextMeasurer,
    ) -> SettingsPageFrame {
        let geom = compute_settings_page_geometry(metrics, bounds);
        let theme = *self.session.theme();
        let cfg = self.session.config_arc();
        let sys_dark = self.session.system_dark();
        let inline_blame = self.session.inline_blame_enabled();
        let trusted = self.session.trust_state().is_trusted();
        let hovered = self.dock.settings_page().hovered;
        let focused_ctrl = if is_focused && !self.dock.settings_page().filter_focused {
            self.dock.settings_page().focused_control
        } else {
            None
        };
        let filter_focused = is_focused && self.dock.settings_page().filter_focused;
        let scroll_y = self.dock.settings_page().scroll_y;

        let mut frame = self.scratch.take_settings_page();
        frame.pane_id = pane_id;
        frame.bounds = bounds;
        frame.body_rect = geom.body_rect;
        frame.header_rect = geom.header_rect;
        frame.background = theme.bg_or_fg(ThemeRole::EditorBg);
        frame.surface_bg = theme.bg_or_fg(ThemeRole::SidebarBg);
        frame.border_color = theme.bg_or_fg(ThemeRole::PaneDivider);
        frame.fg = theme.style(ThemeRole::EditorFg).fg;
        frame.dim_fg = theme.style(ThemeRole::GutterFg).fg;
        frame.accent = theme.style(ThemeRole::TabAccent).fg;
        frame.hover_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        frame.selected_bg = theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        frame.is_focused = is_focused;
        frame.open_config_btn = SettingsChipVisual {
            id: SettingsControlId::OpenConfigToml,
            rect: geom.open_btn_rect,
            label: tr_static("Open config.toml"),
            active: false,
            hovered: hovered == Some(SettingsControlId::OpenConfigToml),
            focused: focused_ctrl == Some(SettingsControlId::OpenConfigToml),
            swatch: None,
        };

        let hl = self.input.hit_layout_mut();
        hl.push_settings(bounds, HitTarget::Settings(SettingsHit::Area));
        hl.push_settings(
            geom.open_btn_rect,
            HitTarget::Settings(SettingsHit::Control(SettingsControlId::OpenConfigToml)),
        );
        update_mini_input_visual_with(
            &mut frame.filter,
            &theme,
            metrics,
            &self.dock.settings_page().filter,
            geom.filter_box,
            filter_focused,
            frame.surface_bg,
            frame.border_color,
            frame.fg,
            frame.dim_fg,
            measurer,
        );
        hl.push_settings(
            geom.filter_box,
            HitTarget::Settings(SettingsHit::FilterInput {
                text_rect: frame.filter.text_rect,
            }),
        );

        let mut cursor_y = geom.body_rect.y + geom.top_pad - scroll_y;
        {
            let (query, nav_controls) = self.dock.settings_page_mut().filter_and_nav_mut();
            nav_controls.clear();
            let mut ctx = SettingsBuildCtx {
                metrics,
                geom,
                scroll_y,
                hovered,
                focused_ctrl,
                query,
                arena: &mut frame.text_arena,
                rows: &mut frame.rows,
                nav_controls,
                measurer,
                section: None,
                hl,
            };

            let y = &mut cursor_y;
            ctx.begin("Appearance");
            ctx.row(
                y,
                "Appearance Mode",
                "Switch between System (follows Windows/OS), Light and Dark.",
                Some(format_args!("{}", tr(cfg.theme.display_name()))),
                &[
                    (
                        SettingsControlId::ThemeModeSystem,
                        "System",
                        cfg.theme == ThemePreset::System,
                    ),
                    (
                        SettingsControlId::ThemeModeLight,
                        "Light",
                        cfg.theme == ThemePreset::Light,
                    ),
                    (
                        SettingsControlId::ThemeModeDark,
                        "Dark",
                        cfg.theme == ThemePreset::Dark,
                    ),
                ],
            );
            let language = |l: Option<Lang>| {
                (
                    SettingsControlId::Language(l),
                    l.map_or("System", Lang::native_name),
                    cfg.language == l,
                )
            };
            ctx.row(
                y,
                "Language",
                "Language of menus, panels and messages. Changes right away.",
                None,
                &[
                    language(None),
                    language(Some(Lang::En)),
                    language(Some(Lang::PtBr)),
                ],
            );

            ctx.begin("Tabs");
            let tabs = cfg.tabs;
            let width = |v, label| (SettingsControlId::TabWidth(v), label, tabs.width == v);
            ctx.row(
                y,
                "Tab Width",
                "Follow the file name, or give every tab the same width.",
                None,
                &[
                    width(TabWidth::Fit, "Fit to name"),
                    width(TabWidth::Fixed, "Equal"),
                ],
            );
            let close = |v, label| (SettingsControlId::TabClose(v), label, tabs.close == v);
            ctx.row(
                y,
                "Close Button",
                "When hidden, close a tab with the middle mouse button or Ctrl+W.",
                None,
                &[
                    close(TabClose::Hover, "On hover"),
                    close(TabClose::Always, "Always"),
                    close(TabClose::Hidden, "Hidden"),
                ],
            );
            let line = |v, label| {
                (
                    SettingsControlId::TabHighlight(v),
                    label,
                    tabs.highlight == v,
                )
            };
            ctx.row(
                y,
                "Active Tab Line",
                "Where the line that marks the active tab is drawn.",
                None,
                &[
                    line(TabHighlight::Top, "Top"),
                    line(TabHighlight::Bottom, "Bottom"),
                    line(TabHighlight::None, "None"),
                ],
            );
            ctx.toggle(
                y,
                "Tab Icons",
                "Show the file type icon before the name.",
                SettingsControlId::ToggleTabIcons,
                tabs.icons,
            );
            ctx.toggle(
                y,
                "Compact Tabs",
                "Use a lower tab bar and leave more room for code.",
                SettingsControlId::ToggleTabCompact,
                tabs.compact,
            );

            ctx.push_theme_grid(y, cfg.theme, sys_dark);

            ctx.begin("Editor");
            ctx.row(
                y,
                "Font Size",
                "Controls the font size in pixels for code and UI.",
                Some(format_args!("{} px", cfg.font_size_px.round() as i32)),
                &[
                    (SettingsControlId::FontSizeDown, "−", false),
                    (SettingsControlId::FontSizeUp, "+", false),
                    (SettingsControlId::FontSizeReset, "Reset", false),
                ],
            );
            ctx.row(
                y,
                "Tab Size",
                "The number of spaces a tab is equal to.",
                Some(format_args!("{} {}", cfg.tab_size, tr("spaces"))),
                &[
                    (SettingsControlId::TabSize(2), "2", cfg.tab_size == 2),
                    (SettingsControlId::TabSize(4), "4", cfg.tab_size == 4),
                    (SettingsControlId::TabSize(8), "8", cfg.tab_size == 8),
                ],
            );
            ctx.toggle(
                y,
                "Word Wrap",
                "Controls how long lines should wrap inside the viewport.",
                SettingsControlId::ToggleWordWrap,
                cfg.word_wrap,
            );
            ctx.toggle(
                y,
                "Format on Save",
                "Automatically format files when saving with Ctrl+S.",
                SettingsControlId::ToggleFormatOnSave,
                cfg.format_on_save,
            );
            ctx.toggle(
                y,
                "Cursor Blink",
                "Controls whether the text cursor blinks when idle.",
                SettingsControlId::ToggleCursorBlink,
                cfg.cursor_blink,
            );
            ctx.toggle(
                y,
                "Smooth Scrolling",
                "Interpolate mouse wheel scrolling for fluid motion.",
                SettingsControlId::ToggleSmoothScroll,
                cfg.smooth_scroll,
            );

            ctx.begin("Workbench & Git");
            let status_on = cfg.status_bar_visible && cfg.status_bar_height_px > 0.0;
            ctx.row(
                y,
                "Status Bar Visibility",
                "Show or hide the bottom status bar.",
                None,
                &[(
                    SettingsControlId::ToggleStatusBar,
                    if status_on { "Shown" } else { "Hidden" },
                    status_on,
                )],
            );
            ctx.toggle(
                y,
                "Explorer: Compact Folders",
                "Render single-child directories in compact form (a/b/c).",
                SettingsControlId::ToggleAutoFoldDirs,
                cfg.auto_fold_dirs,
            );
            ctx.toggle(
                y,
                "Git: Inline Blame",
                "Display subtle commit author and summary on the cursor line.",
                SettingsControlId::ToggleInlineBlame,
                inline_blame,
            );
            ctx.row(
                y,
                "Workspace Trust",
                "Control whether Git writes, LSP and plugins run for this folder.",
                Some(format_args!(
                    "{}",
                    tr(if trusted { "Trusted" } else { "Restricted" })
                )),
                &[(SettingsControlId::ManageTrust, "Manage…", trusted)],
            );
        }

        let content_height = (cursor_y + scroll_y - geom.body_rect.y + geom.top_pad).max(0.0);
        {
            let st = self.dock.settings_page_mut();
            st.content_height = content_height;
            st.viewport_height = geom.body_rect.height;
            st.clamp_scroll();
        }
        let cur_scroll = self.dock.settings_page().scroll_y;
        if let Some((track, thumb)) =
            compute_settings_scrollbar_rects(metrics, &geom, content_height, cur_scroll)
        {
            self.input.hit_layout_mut().push_settings(
                track,
                HitTarget::Settings(SettingsHit::ScrollbarTrack { track_rect: track }),
            );
            frame.scrollbar_v = Some(ScrollbarVisual {
                track_rect: track,
                thumb_rect: thumb,
                track_color: theme.bg_or_fg(ThemeRole::ScrollbarTrack),
                thumb_color: theme.bg_or_fg(ThemeRole::ScrollbarThumb),
                byte_proportional: false,
            });
        }

        frame
    }
}
