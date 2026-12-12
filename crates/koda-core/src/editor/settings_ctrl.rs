//! Controlador e construtor de quadro zero-alocação da página nativa de Configurações
//! (`PaneItem::Settings`), aberta como aba ao lado dos arquivos abertos.

use std::fmt::Write as _;

use koda_text::TextMeasurer;

use crate::action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::arena::PaneId;
use crate::chrome_layout::ChromeMetrics;
use crate::config::ThemePreset;
use crate::effect::CoreEffect;
use crate::hit_test::{DragState, HitTarget};
use crate::input::ImeEvent;
use crate::keymap::{EditorMode, FocusTarget, KeyResolution};
use crate::render_frame::{Rect, ScrollbarVisual};
use crate::settings_page::{
    SettingsChipVisual, SettingsControlId, SettingsHit, SettingsPageFrame, SettingsRowVisual,
};
use crate::theme::{Theme, ThemeRole, syntax_role};

use super::EditorCore;
use super::overlay_stack::apply_mini_input_key;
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

fn put_arena_fmt(arena: &mut String, args: std::fmt::Arguments<'_>) -> (u32, u32) {
    let start = arena.len() as u32;
    let _ = arena.write_fmt(args);
    (start, arena.len() as u32 - start)
}

impl EditorCore {
    /// Abre (ou foca) a aba nativa de Configurações (`PaneItem::Settings`) no painel ativo.
    pub(crate) fn open_or_focus_settings_tab(&mut self) {
        if self.overlays.menu().is_some() {
            self.close_menu();
        }
        self.workspace.open_or_focus_settings();
        self.input.set_focus(FocusTarget::Settings);
        self.input.set_mode(EditorMode::Normal);
        let st = self.dock.settings_page_mut();
        st.filter_focused = true;
        st.focused_control = None;
    }

    /// Constrói o [`SettingsPageFrame`] de `pane_id` dentro de `bounds` (0 alocações/frame).
    pub(crate) fn build_settings_page_frame(
        &mut self,
        metrics: &ChromeMetrics,
        pane_id: PaneId,
        bounds: Rect,
        is_focused: bool,
        measurer: &dyn TextMeasurer,
    ) -> SettingsPageFrame {
        let sf = metrics.effective_scale.max(1.0);
        let pad_x = if metrics.cell_mode {
            1.0
        } else {
            (24.0 * sf).round()
        };
        let header_h = if metrics.cell_mode {
            2.0
        } else {
            (54.0 * sf).round()
        };
        let header_rect = Rect::new(
            bounds.x,
            bounds.y,
            bounds.width,
            header_h.min(bounds.height),
        );
        let body_y = header_rect.bottom();
        let body_h = (bounds.bottom() - body_y).max(0.0);
        let sb_w = if metrics.cell_mode {
            1.0
        } else {
            metrics.scrollbar_width.max(8.0)
        };
        let body_w = (bounds.width - sb_w).max(0.0);
        let body_rect = Rect::new(bounds.x, body_y, body_w, body_h);
        let max_col_w = if metrics.cell_mode {
            (body_w - 2.0).max(1.0)
        } else {
            (920.0 * sf).min((body_w - pad_x * 2.0).max(0.0))
        };
        let content_x = if metrics.cell_mode {
            bounds.x + 1.0
        } else {
            bounds.x + pad_x.max(((body_w - max_col_w) * 0.5).round())
        };

        let open_btn_w = if metrics.cell_mode {
            18.0f32.min((max_col_w * 0.35).max(8.0))
        } else {
            (132.0 * sf).round().min((max_col_w * 0.35).max(0.0))
        };
        let btn_h = if metrics.cell_mode {
            1.0
        } else {
            (28.0 * sf).round()
        };
        let gap = if metrics.cell_mode {
            1.0
        } else {
            (10.0 * sf).round()
        };
        let title_w = if metrics.cell_mode {
            9.0
        } else {
            (96.0 * sf).round().min(max_col_w * 0.25)
        };
        let header_ctrl_y = if metrics.cell_mode {
            header_rect.y
        } else {
            header_rect.y + ((header_rect.height - btn_h) * 0.5).round()
        };
        let open_btn_rect = Rect::new(
            (content_x + max_col_w - open_btn_w).max(content_x),
            header_ctrl_y,
            open_btn_w,
            btn_h,
        );
        let filter_x = content_x + title_w + gap;
        let filter_w = (open_btn_rect.x - gap - filter_x).max(0.0);
        let filter_box = Rect::new(filter_x, header_ctrl_y, filter_w, btn_h);

        let theme = *self.session.theme();
        let cfg = self.session.config_arc();
        let sys_dark = self.session.system_dark();
        let inline_blame = self.session.inline_blame_enabled();
        let hovered = self.dock.settings_page().hovered;
        let focused_ctrl = if is_focused && !self.dock.settings_page().filter_focused {
            self.dock.settings_page().focused_control
        } else {
            None
        };
        let filter_focused = is_focused && self.dock.settings_page().filter_focused;

        let mut frame = self.scratch.take_settings_page();
        frame.pane_id = pane_id;
        frame.bounds = bounds;
        frame.body_rect = body_rect;
        frame.header_rect = header_rect;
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
            rect: open_btn_rect,
            label: "Open config.toml",
            active: false,
            hovered: hovered == Some(SettingsControlId::OpenConfigToml),
            focused: focused_ctrl == Some(SettingsControlId::OpenConfigToml),
            swatch: None,
        };

        let hl = self.input.hit_layout_mut();
        hl.push_settings(bounds, HitTarget::Settings(SettingsHit::Area));
        hl.push_settings(
            open_btn_rect,
            HitTarget::Settings(SettingsHit::Control(SettingsControlId::OpenConfigToml)),
        );

        update_mini_input_visual_with(
            &mut frame.filter,
            &theme,
            metrics,
            &self.dock.settings_page().filter,
            filter_box,
            filter_focused,
            frame.surface_bg,
            frame.border_color,
            frame.fg,
            frame.dim_fg,
            measurer,
        );
        hl.push_settings(
            filter_box,
            HitTarget::Settings(SettingsHit::FilterInput {
                text_rect: frame.filter.text_rect,
            }),
        );

        // Construção declarativa dos blocos filtráveis com reciclagem 0-alloc.
        let scroll_y = self.dock.settings_page().scroll_y;
        let section_h = if metrics.cell_mode {
            1.0
        } else {
            (28.0 * sf).round()
        };
        let row_h = if metrics.cell_mode {
            2.0
        } else {
            (54.0 * sf).round()
        };
        let card_h = if metrics.cell_mode {
            1.0
        } else {
            (36.0 * sf).round()
        };
        let row_gap = if metrics.cell_mode {
            0.0
        } else {
            (6.0 * sf).round()
        };
        let top_pad = if metrics.cell_mode {
            1.0
        } else {
            (10.0 * sf).round()
        };

        let mut cursor_y = body_rect.y + top_pad - scroll_y;
        {
            let (query, nav_controls) = self.dock.settings_page_mut().filter_and_nav_mut();
            nav_controls.clear();
            let matches_query = |a: &str, b: &str| -> bool {
                contains_ascii_icase(a, query) || contains_ascii_icase(b, query)
            };

            // Helper local para adicionar uma linha de configuração apenas se visível.
            let push_setting_row = |cursor_y: &mut f32,
                                    title: &'static str,
                                    description: &'static str,
                                    value_fmt: Option<std::fmt::Arguments<'_>>,
                                    specs: &[(SettingsControlId, &'static str, bool, f32)],
                                    arena: &mut String,
                                    rows: &mut Vec<SettingsRowVisual>,
                                    nav_controls: &mut Vec<(SettingsControlId, f32, f32)>,
                                    hl: &mut crate::HitLayout| {
                let rect = Rect::new(content_x, *cursor_y, max_col_w, row_h);
                let content_top = rect.y + scroll_y - body_rect.y;
                let content_bottom = content_top + row_h;
                for &(id, _, _, _) in specs.iter().take(4) {
                    nav_controls.push((id, content_top, content_bottom));
                }
                *cursor_y += row_h + row_gap;
                if rect.bottom() < body_rect.y || rect.y > body_rect.bottom() {
                    return;
                }
                let value = value_fmt.map_or((0, 0), |args| put_arena_fmt(arena, args));
                let mut buttons = [None, None, None, None];
                let chip_h = if metrics.cell_mode {
                    1.0
                } else {
                    (28.0 * sf).round()
                };
                let chip_y = if metrics.cell_mode {
                    rect.y
                } else {
                    rect.y + ((rect.height - chip_h) * 0.5).round()
                };
                let chip_gap = if metrics.cell_mode {
                    1.0
                } else {
                    (6.0 * sf).round()
                };
                let mut rx = rect.right();
                for (slot_idx, &(id, label, active, width_px)) in specs.iter().rev().enumerate() {
                    let target_slot = specs.len() - 1 - slot_idx;
                    if target_slot >= 4 {
                        continue;
                    }
                    let w = if metrics.cell_mode {
                        (label.chars().count() as f32 + 2.0).max(3.0)
                    } else {
                        (width_px * sf).round()
                    };
                    rx -= w;
                    let crect = Rect::new(rx.max(rect.x), chip_y, w, chip_h);
                    rx -= chip_gap;
                    buttons[target_slot] = Some(SettingsChipVisual {
                        id,
                        rect: crect,
                        label,
                        active,
                        hovered: hovered == Some(id),
                        focused: focused_ctrl == Some(id),
                        swatch: None,
                    });
                    if crect.bottom() >= body_rect.y && crect.y <= body_rect.bottom() {
                        hl.push_settings(crect, HitTarget::Settings(SettingsHit::Control(id)));
                    }
                }
                rows.push(SettingsRowVisual::SettingItem {
                    rect,
                    title,
                    description,
                    value,
                    buttons,
                });
            };

            // 1. Seção Appearance.
            let show_appearance = matches_query("Appearance", "System Light Dark Theme Mode");
            if show_appearance {
                let rect = Rect::new(content_x, cursor_y, max_col_w, section_h);
                cursor_y += section_h + row_gap;
                if rect.bottom() >= body_rect.y && rect.y <= body_rect.bottom() {
                    frame.rows.push(SettingsRowVisual::SectionHeader {
                        rect,
                        title: "Appearance",
                    });
                }
                push_setting_row(
                    &mut cursor_y,
                    "Appearance Mode",
                    "Switch between System (follows Windows/OS), Light and Dark.",
                    Some(format_args!("{}", cfg.theme.display_name())),
                    &[
                        (
                            SettingsControlId::ThemeModeSystem,
                            "System",
                            cfg.theme == ThemePreset::System,
                            66.0,
                        ),
                        (
                            SettingsControlId::ThemeModeLight,
                            "Light",
                            cfg.theme == ThemePreset::Light,
                            56.0,
                        ),
                        (
                            SettingsControlId::ThemeModeDark,
                            "Dark",
                            cfg.theme == ThemePreset::Dark,
                            56.0,
                        ),
                    ],
                    &mut frame.text_arena,
                    &mut frame.rows,
                    nav_controls,
                    hl,
                );
            }

            // 2. Grade de 22 presets de tema com swatches ao vivo.
            let matching_presets_count = ThemePreset::ALL
                .iter()
                .filter(|&&p| {
                    matches_query("Color Theme", p.display_name())
                        || matches_query(p.as_str(), p.category_label())
                })
                .count();
            if matching_presets_count > 0 {
                let sec_rect = Rect::new(content_x, cursor_y, max_col_w, section_h);
                cursor_y += section_h + row_gap;
                if sec_rect.bottom() >= body_rect.y && sec_rect.y <= body_rect.bottom() {
                    frame.rows.push(SettingsRowVisual::SectionHeader {
                        rect: sec_rect,
                        title: "Color Theme Presets",
                    });
                }
                let cols: usize = if metrics.cell_mode || max_col_w < 540.0 * sf {
                    1
                } else if max_col_w < 780.0 * sf {
                    2
                } else {
                    3
                };
                let card_gap = if metrics.cell_mode {
                    1.0
                } else {
                    (8.0 * sf).round()
                };
                let card_w = ((max_col_w - card_gap * (cols.saturating_sub(1)) as f32)
                    / cols as f32)
                    .floor()
                    .max(40.0);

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
                    if !(matches_query("Color Theme", preset.display_name())
                        || matches_query(preset.as_str(), preset.category_label()))
                    {
                        continue;
                    }
                    let cx = content_x + col_idx as f32 * (card_w + card_gap);
                    let crect = Rect::new(cx, cursor_y, card_w, card_h);
                    let pt = Theme::for_preset(preset, sys_dark);
                    let swatch = Some([
                        pt.bg_or_fg(ThemeRole::EditorBg),
                        pt.style(ThemeRole::TabAccent).fg,
                        pt.style(ThemeRole::Syntax(syntax_role::KEYWORD)).fg,
                    ]);
                    let cid = SettingsControlId::ThemePreset(preset);
                    let card_top = crect.y + scroll_y - body_rect.y;
                    nav_controls.push((cid, card_top, card_top + card_h));
                    row_cards[col_idx] = SettingsChipVisual {
                        id: cid,
                        rect: crect,
                        label: preset.display_name(),
                        active: cfg.theme == preset,
                        hovered: hovered == Some(cid),
                        focused: focused_ctrl == Some(cid),
                        swatch,
                    };
                    if crect.bottom() >= body_rect.y && crect.y <= body_rect.bottom() {
                        hl.push_settings(crect, HitTarget::Settings(SettingsHit::Control(cid)));
                    }
                    col_idx += 1;
                    if col_idx == cols {
                        if crect.bottom() >= body_rect.y && crect.y <= body_rect.bottom() {
                            frame.rows.push(SettingsRowVisual::ThemeCardRow {
                                count: col_idx as u8,
                                cards: row_cards,
                            });
                        }
                        cursor_y += card_h + row_gap;
                        col_idx = 0;
                        row_cards = [empty_card; 3];
                    }
                }
                if col_idx > 0 {
                    let crect = row_cards[0].rect;
                    if crect.bottom() >= body_rect.y && crect.y <= body_rect.bottom() {
                        frame.rows.push(SettingsRowVisual::ThemeCardRow {
                            count: col_idx as u8,
                            cards: row_cards,
                        });
                    }
                    cursor_y += card_h + row_gap;
                }
            }

            // 3. Seção Editor.
            let show_font = matches_query("Font Size", "Controls the editor font size in pixels");
            let show_tab = matches_query("Tab Size", "Number of spaces a tab is equal to");
            let show_wrap =
                matches_query("Word Wrap", "Wrap long lines within the editor viewport");
            let show_fmt = matches_query("Format on Save", "Format the document before saving");
            let show_blink = matches_query("Cursor Blink", "Enable cursor blinking animation");
            let show_smooth = matches_query("Smooth Scrolling", "Smooth vertical scrolling");
            if show_font || show_tab || show_wrap || show_fmt || show_blink || show_smooth {
                let sec_rect = Rect::new(content_x, cursor_y, max_col_w, section_h);
                cursor_y += section_h + row_gap;
                if sec_rect.bottom() >= body_rect.y && sec_rect.y <= body_rect.bottom() {
                    frame.rows.push(SettingsRowVisual::SectionHeader {
                        rect: sec_rect,
                        title: "Editor",
                    });
                }
                if show_font {
                    push_setting_row(
                        &mut cursor_y,
                        "Font Size",
                        "Controls the font size in pixels for code and UI.",
                        Some(format_args!("{} px", cfg.font_size_px.round() as i32)),
                        &[
                            (SettingsControlId::FontSizeDown, "−", false, 34.0),
                            (SettingsControlId::FontSizeUp, "+", false, 34.0),
                            (
                                SettingsControlId::FontSizeReset,
                                "Reset",
                                (cfg.font_size_px - 14.0).abs() < 0.25,
                                56.0,
                            ),
                        ],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
                if show_tab {
                    push_setting_row(
                        &mut cursor_y,
                        "Tab Size",
                        "The number of spaces a tab is equal to.",
                        Some(format_args!("{} spaces", cfg.tab_size)),
                        &[
                            (SettingsControlId::TabSize(2), "2", cfg.tab_size == 2, 38.0),
                            (SettingsControlId::TabSize(4), "4", cfg.tab_size == 4, 38.0),
                            (SettingsControlId::TabSize(8), "8", cfg.tab_size == 8, 38.0),
                        ],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
                if show_wrap {
                    push_setting_row(
                        &mut cursor_y,
                        "Word Wrap",
                        "Controls how long lines should wrap inside the viewport.",
                        None,
                        &[(
                            SettingsControlId::ToggleWordWrap,
                            if cfg.word_wrap { "On" } else { "Off" },
                            cfg.word_wrap,
                            56.0,
                        )],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
                if show_fmt {
                    push_setting_row(
                        &mut cursor_y,
                        "Format on Save",
                        "Automatically format files when saving with Ctrl+S.",
                        None,
                        &[(
                            SettingsControlId::ToggleFormatOnSave,
                            if cfg.format_on_save { "On" } else { "Off" },
                            cfg.format_on_save,
                            56.0,
                        )],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
                if show_blink {
                    push_setting_row(
                        &mut cursor_y,
                        "Cursor Blink",
                        "Controls whether the text cursor blinks when idle.",
                        None,
                        &[(
                            SettingsControlId::ToggleCursorBlink,
                            if cfg.cursor_blink { "On" } else { "Off" },
                            cfg.cursor_blink,
                            56.0,
                        )],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
                if show_smooth {
                    push_setting_row(
                        &mut cursor_y,
                        "Smooth Scrolling",
                        "Interpolate mouse wheel scrolling for fluid motion.",
                        None,
                        &[(
                            SettingsControlId::ToggleSmoothScroll,
                            if cfg.smooth_scroll { "On" } else { "Off" },
                            cfg.smooth_scroll,
                            56.0,
                        )],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
            }

            // 4. Seção Workbench & Git.
            let show_status = matches_query("Status Bar", "Show bottom status bar");
            let show_compact = matches_query("Compact Folders", "Auto fold single-child folders");
            let show_blame =
                matches_query("Git Inline Blame", "Show inline git blame on active line");
            let show_trust = matches_query("Workspace Trust", "Manage restricted or trusted mode");
            if show_status || show_compact || show_blame || show_trust {
                let sec_rect = Rect::new(content_x, cursor_y, max_col_w, section_h);
                cursor_y += section_h + row_gap;
                if sec_rect.bottom() >= body_rect.y && sec_rect.y <= body_rect.bottom() {
                    frame.rows.push(SettingsRowVisual::SectionHeader {
                        rect: sec_rect,
                        title: "Workbench & Git",
                    });
                }
                if show_status {
                    let status_on = cfg.status_bar_visible && cfg.status_bar_height_px > 0.0;
                    push_setting_row(
                        &mut cursor_y,
                        "Status Bar Visibility",
                        "Show or hide the bottom status bar.",
                        None,
                        &[(
                            SettingsControlId::ToggleStatusBar,
                            if status_on { "Shown" } else { "Hidden" },
                            status_on,
                            68.0,
                        )],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
                if show_compact {
                    push_setting_row(
                        &mut cursor_y,
                        "Explorer: Compact Folders",
                        "Render single-child directories in compact form (a/b/c).",
                        None,
                        &[(
                            SettingsControlId::ToggleAutoFoldDirs,
                            if cfg.auto_fold_dirs { "On" } else { "Off" },
                            cfg.auto_fold_dirs,
                            56.0,
                        )],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
                if show_blame {
                    push_setting_row(
                        &mut cursor_y,
                        "Git: Inline Blame",
                        "Display subtle commit author and summary on the cursor line.",
                        None,
                        &[(
                            SettingsControlId::ToggleInlineBlame,
                            if inline_blame { "On" } else { "Off" },
                            inline_blame,
                            56.0,
                        )],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
                if show_trust {
                    let trusted = self.session.trust_state().is_trusted();
                    push_setting_row(
                        &mut cursor_y,
                        "Workspace Trust",
                        "Control whether Git writes, LSP and plugins run for this folder.",
                        Some(format_args!(
                            "{}",
                            if trusted { "Trusted" } else { "Restricted" }
                        )),
                        &[(SettingsControlId::ManageTrust, "Manage…", trusted, 78.0)],
                        &mut frame.text_arena,
                        &mut frame.rows,
                        nav_controls,
                        hl,
                    );
                }
            }
        }

        let content_height = (cursor_y + scroll_y - body_rect.y + top_pad).max(0.0);
        {
            let st = self.dock.settings_page_mut();
            st.content_height = content_height;
            st.viewport_height = body_rect.height;
            st.clamp_scroll();
        }
        let max_scroll = (content_height - body_rect.height).max(0.0);
        if max_scroll > 1.0 && body_rect.height > 8.0 {
            let track = Rect::new(body_rect.right(), body_rect.y, sb_w, body_rect.height);
            let thumb_h = (track.height * body_rect.height / content_height.max(1.0))
                .clamp(metrics.min_scrollbar_thumb.min(track.height), track.height);
            let frac = (self.dock.settings_page().scroll_y / max_scroll).clamp(0.0, 1.0);
            let thumb = Rect::new(
                track.x + 1.0,
                track.y + frac * (track.height - thumb_h).max(0.0),
                (track.width - 2.0).max(2.0),
                thumb_h,
            );
            hl.push_settings(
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

    pub(crate) fn handle_settings_pointer_down(
        &mut self,
        hit: SettingsHit,
        x: f32,
        y: f32,
        mods: Modifiers,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.input.set_focus(FocusTarget::Settings);
        self.input.set_mode(EditorMode::Normal);
        match hit {
            SettingsHit::Area => {
                let st = self.dock.settings_page_mut();
                st.filter_focused = false;
                st.focused_control = None;
            }
            SettingsHit::FilterInput { text_rect } => {
                let st = self.dock.settings_page_mut();
                st.filter_focused = true;
                st.focused_control = None;
                let off = measurer.hit_test_x(st.filter.text(), text_rect.x, x);
                st.filter
                    .set_cursor_clamped(off, mods.contains(Modifiers::SHIFT));
            }
            SettingsHit::Control(id) => {
                let st = self.dock.settings_page_mut();
                st.filter_focused = false;
                st.focused_control = Some(id);
                self.activate_settings_control(id, measurer, effects);
            }
            SettingsHit::ScrollbarTrack { track_rect } => {
                let frac = ((y - track_rect.y) / track_rect.height.max(1.0)).clamp(0.0, 1.0);
                let st = self.dock.settings_page_mut();
                let max_scroll = (st.content_height - st.viewport_height).max(0.0);
                st.scroll_y = frac * max_scroll;
                self.input
                    .set_drag_state(Some(DragState::SettingsScrollbar { track_rect }));
            }
        }
    }

    pub(crate) fn activate_settings_control(
        &mut self,
        id: SettingsControlId,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match id {
            SettingsControlId::FilterInput => {
                self.dock.settings_page_mut().filter_focused = true;
            }
            SettingsControlId::ThemeModeSystem => {
                self.execute_action(Action::SetTheme(ThemePreset::System), measurer, effects);
            }
            SettingsControlId::ThemeModeLight => {
                self.execute_action(Action::SetTheme(ThemePreset::Light), measurer, effects);
            }
            SettingsControlId::ThemeModeDark => {
                self.execute_action(Action::SetTheme(ThemePreset::Dark), measurer, effects);
            }
            SettingsControlId::ThemePreset(preset) => {
                self.execute_action(Action::SetTheme(preset), measurer, effects);
            }
            SettingsControlId::FontSizeDown => {
                self.execute_action(Action::FontSizeDecrease, measurer, effects);
            }
            SettingsControlId::FontSizeUp => {
                self.execute_action(Action::FontSizeIncrease, measurer, effects);
            }
            SettingsControlId::FontSizeReset => {
                self.execute_action(Action::FontSizeReset, measurer, effects);
            }
            SettingsControlId::TabSize(n) => {
                self.mutate_config_and_notify(|c| c.tab_size = n, effects);
                effects.push(
                    crate::effect::RuntimeEffect::PersistConfigUpdate(
                        crate::ConfigSettingPatch::TabSize(n),
                    )
                    .into(),
                );
            }
            SettingsControlId::ToggleWordWrap => {
                self.execute_action(Action::ToggleWordWrap, measurer, effects);
            }
            SettingsControlId::ToggleFormatOnSave => {
                self.execute_action(Action::ToggleFormatOnSave, measurer, effects);
            }
            SettingsControlId::ToggleCursorBlink => {
                self.execute_action(Action::ToggleCursorBlink, measurer, effects);
            }
            SettingsControlId::ToggleSmoothScroll => {
                self.execute_action(Action::ToggleSmoothScroll, measurer, effects);
            }
            SettingsControlId::ToggleStatusBar => {
                self.execute_action(Action::ToggleStatusBar, measurer, effects);
            }
            SettingsControlId::ToggleInlineBlame => {
                self.execute_action(Action::ToggleInlineBlame, measurer, effects);
            }
            SettingsControlId::ToggleAutoFoldDirs => {
                let next = !self.session.config().auto_fold_dirs;
                self.mutate_config_and_notify(|c| c.auto_fold_dirs = next, effects);
                effects.push(
                    crate::effect::RuntimeEffect::PersistConfigUpdate(
                        crate::ConfigSettingPatch::AutoFoldDirs(next),
                    )
                    .into(),
                );
            }
            SettingsControlId::OpenConfigToml => {
                self.execute_action(Action::OpenConfig, measurer, effects);
            }
            SettingsControlId::ManageTrust => {
                self.execute_action(Action::ManageWorkspaceTrust, measurer, effects);
            }
        }
    }

    fn step_settings_focus(&mut self, delta: isize, measurer: &dyn TextMeasurer) {
        if self.dock.settings_page().nav_controls.is_empty() {
            let _ = self.build_render_frame(self.input.viewport_px(), measurer);
        }
        let st = self.dock.settings_page_mut();
        if st.nav_controls.is_empty() {
            st.filter_focused = true;
            st.focused_control = None;
            return;
        }
        let len = st.nav_controls.len();
        if st.filter_focused {
            if delta > 0 {
                let (id, y0, y1) = st.nav_controls[0];
                st.filter_focused = false;
                st.focused_control = Some(id);
                st.scroll_to_reveal(y0, y1);
            } else if delta < 0 {
                let (id, y0, y1) = st.nav_controls[len - 1];
                st.filter_focused = false;
                st.focused_control = Some(id);
                st.scroll_to_reveal(y0, y1);
            }
            return;
        }
        let cur_idx = st
            .focused_control
            .and_then(|id| st.nav_controls.iter().position(|(c, _, _)| *c == id));
        match cur_idx {
            Some(idx) => {
                let next = idx as isize + delta;
                if next < 0 || next as usize >= len {
                    st.filter_focused = true;
                    st.focused_control = None;
                    st.scroll_y = 0.0;
                } else {
                    let (id, y0, y1) = st.nav_controls[next as usize];
                    st.focused_control = Some(id);
                    st.scroll_to_reveal(y0, y1);
                }
            }
            None => {
                let idx = if delta >= 0 { 0 } else { len - 1 };
                let (id, y0, y1) = st.nav_controls[idx];
                st.focused_control = Some(id);
                st.scroll_to_reveal(y0, y1);
            }
        }
    }

    pub(crate) fn handle_settings_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let ctrl = stroke.mods.contains(Modifiers::CTRL);
        let alt = stroke.mods.contains(Modifiers::ALT);
        let shift = stroke.mods.contains(Modifiers::SHIFT);

        match stroke.normalized_key() {
            CoreKey::Named(NamedKey::Tab) if !ctrl && !alt => {
                self.step_settings_focus(if shift { -1 } else { 1 }, measurer);
                return;
            }
            CoreKey::Named(NamedKey::ArrowDown) if !ctrl && !alt => {
                self.step_settings_focus(1, measurer);
                return;
            }
            CoreKey::Named(NamedKey::ArrowUp) if !ctrl && !alt => {
                if !self.dock.settings_page().filter_focused {
                    self.step_settings_focus(-1, measurer);
                }
                return;
            }
            CoreKey::Named(NamedKey::ArrowRight)
                if !ctrl && !alt && !self.dock.settings_page().filter_focused =>
            {
                self.step_settings_focus(1, measurer);
                return;
            }
            CoreKey::Named(NamedKey::ArrowLeft)
                if !ctrl && !alt && !self.dock.settings_page().filter_focused =>
            {
                self.step_settings_focus(-1, measurer);
                return;
            }
            CoreKey::Named(NamedKey::Enter | NamedKey::Space) | CoreKey::Character(' ')
                if !ctrl && !alt && !self.dock.settings_page().filter_focused =>
            {
                if let Some(id) = self.dock.settings_page().focused_control {
                    self.activate_settings_control(id, measurer, effects);
                    return;
                }
            }
            CoreKey::Character('/')
                if stroke.mods.is_empty() && !self.dock.settings_page().filter_focused =>
            {
                let st = self.dock.settings_page_mut();
                st.filter_focused = true;
                st.focused_control = None;
                return;
            }
            CoreKey::Named(NamedKey::Escape) if stroke.mods.is_empty() => {
                let st = self.dock.settings_page_mut();
                if st.filter_focused {
                    if !st.filter.text().is_empty() {
                        st.filter.clear();
                        st.scroll_y = 0.0;
                    } else {
                        st.filter_focused = false;
                    }
                    return;
                }
                if st.focused_control.is_some() {
                    st.focused_control = None;
                    return;
                }
            }
            _ => {}
        }

        if self.dock.settings_page().filter_focused {
            let (changed, clip_eff) =
                apply_mini_input_key(&mut self.dock.settings_page_mut().filter, stroke, text);
            let had_clip_eff = clip_eff.is_some();
            if let Some(eff) = clip_eff {
                let (clip, seq) = self.session.clipboard_slots_mut();
                super::overlay_stack::push_clipboard_effect_into(clip, seq, eff, effects);
            }
            if changed {
                let st = self.dock.settings_page_mut();
                st.scroll_y = 0.0;
                st.focused_control = None;
                return;
            }
            let input_nav_or_clip = had_clip_eff
                || matches!(
                    stroke.normalized_key(),
                    CoreKey::Named(
                        NamedKey::Backspace
                            | NamedKey::Delete
                            | NamedKey::ArrowLeft
                            | NamedKey::ArrowRight
                            | NamedKey::Home
                            | NamedKey::End
                    )
                )
                || (ctrl
                    && !alt
                    && matches!(
                        stroke.normalized_key(),
                        CoreKey::Character('a' | 'c' | 'x' | 'v')
                    ));
            if input_nav_or_clip {
                return;
            }
        }

        match stroke.key {
            CoreKey::Named(NamedKey::PageDown) => {
                let step = self.dock.settings_page().viewport_height * 0.75;
                self.dock.settings_page_mut().scroll_by(step);
                return;
            }
            CoreKey::Named(NamedKey::PageUp) => {
                let step = self.dock.settings_page().viewport_height * 0.75;
                self.dock.settings_page_mut().scroll_by(-step);
                return;
            }
            _ => {}
        }

        let ctx = self.key_context();
        if let KeyResolution::Action(action) = self.input.resolve_key(stroke, text, ctx) {
            self.execute_action(action, measurer, effects);
        }
    }

    pub(crate) fn handle_settings_ime(&mut self, ime_event: ImeEvent) {
        if !self.dock.settings_page().filter_focused {
            return;
        }
        match ime_event {
            ImeEvent::Preedit { text, .. } => {
                self.dock.settings_page_mut().filter.set_preedit(Some(text));
            }
            ImeEvent::Commit(text) => {
                let f = &mut self.dock.settings_page_mut().filter;
                f.set_preedit(None);
                if f.insert_str(&text) {
                    self.dock.settings_page_mut().scroll_y = 0.0;
                }
            }
            ImeEvent::Disabled => {
                self.dock.settings_page_mut().filter.set_preedit(None);
            }
            ImeEvent::Enabled => {}
        }
    }
}
