//! Construção dos quadros da barra superior, Activity Bar, tela inicial e menu aberto,
//! com registro das regiões de hit-testing correspondentes (0 alocações/frame).

use compact_str::CompactString;
use koda_text::TextMeasurer;

use crate::chrome_frame::{
    ChromeControlFrame, MenuItemFrame, TOP_BAR_TITLE_INLINE_CAP, TopBarFrame, WelcomeActionFrame,
    WelcomeRecentFrame,
};
use crate::chrome_ids::{ChromeButtonId, ChromeIcon, WelcomeAction};
use crate::chrome_layout::{
    ChromeMetrics, RAIL_FOOTER_BUTTON_COUNT, RAIL_TOP_BUTTON_COUNT, TOP_BAR_BUTTON_COUNT,
    TOP_BAR_NAV_COUNT, compute_menu_geometry, compute_top_bar_layout, compute_welcome_layout,
};
use crate::hit_test::HitTarget;
use crate::layout::{BottomDockMode, SidebarMode};
use crate::menu::MenuId;
use crate::render_frame::{OverlayFrame, Rect, RenderFrame};
use crate::shortcut_label::{ShortcutStyle, shortcut_label};
use crate::theme::ThemeRole;
use crate::workspace::PaneItem;

use super::EditorCore;
use super::actions::command_id_to_action;

const TOP_BAR_NAV: [(ChromeButtonId, ChromeIcon); TOP_BAR_NAV_COUNT] = [
    (ChromeButtonId::NavigateBack, ChromeIcon::ArrowLeft),
    (ChromeButtonId::NavigateForward, ChromeIcon::ArrowRight),
];

const TOP_BAR_BUTTONS: [(ChromeButtonId, ChromeIcon); TOP_BAR_BUTTON_COUNT] = [
    (ChromeButtonId::ToggleSidebar, ChromeIcon::PanelLeft),
    (ChromeButtonId::ToggleBottomPanel, ChromeIcon::PanelBottom),
    (ChromeButtonId::SplitRight, ChromeIcon::SplitRight),
    (ChromeButtonId::OpenSettingsMenu, ChromeIcon::Settings),
];

const RAIL_TOP_PANELS: [(ChromeButtonId, ChromeIcon); RAIL_TOP_BUTTON_COUNT] = [
    (ChromeButtonId::ShowExplorer, ChromeIcon::Files),
    (ChromeButtonId::WorkspaceSearch, ChromeIcon::Search),
    (ChromeButtonId::ShowSourceControl, ChromeIcon::SourceControl),
    (ChromeButtonId::ShowProblems, ChromeIcon::Problems),
];

const RAIL_FOOTER_ACTIONS: [(ChromeButtonId, ChromeIcon); RAIL_FOOTER_BUTTON_COUNT] = [
    (ChromeButtonId::ManageTrust, ChromeIcon::Shield),
    (ChromeButtonId::OpenSettingsMenu, ChromeIcon::Settings),
];

const WELCOME_ACTIONS: [(WelcomeAction, &str, ChromeIcon); 3] = [
    (
        WelcomeAction::OpenFolder,
        "Open Folder…",
        ChromeIcon::FolderOpen,
    ),
    (WelcomeAction::OpenFile, "Open File…", ChromeIcon::File),
    (WelcomeAction::NewFile, "New Text File", ChromeIcon::NewFile),
];

const QUICK_OPEN_HINT: &str = if cfg!(target_os = "macos") {
    "⌃P"
} else {
    "Ctrl+P"
};

/// Copia um prefixo UTF-8 válido de `src` para `dst`, devolvendo a quantidade de bytes copiados.
fn copy_utf8_prefix(src: &str, dst: &mut [u8; TOP_BAR_TITLE_INLINE_CAP]) -> u8 {
    let mut len = src.len().min(TOP_BAR_TITLE_INLINE_CAP);
    while len > 0 && !src.is_char_boundary(len) {
        len -= 1;
    }
    dst[..len].copy_from_slice(&src.as_bytes()[..len]);
    len as u8
}

impl EditorCore {
    /// Constrói a barra superior e a Activity Bar lateral em `rect`/`rail` (0 alocações).
    pub(super) fn build_top_bar_frame(
        &mut self,
        metrics: &ChromeMetrics,
        rect: Rect,
        rail: Rect,
        measurer: &dyn TextMeasurer,
    ) -> TopBarFrame {
        let mut widths = [0.0f32; MenuId::BAR.len()];
        for (w, menu) in widths.iter_mut().zip(MenuId::BAR) {
            *w = measurer.fit_prefix(menu.label(), 0.0, f32::MAX).1;
        }
        let lateral = !rail.is_empty();
        let layout = compute_top_bar_layout(metrics, rect, widths);
        let row_h = (rail.width * 0.92).round();
        let inset = (4.0 * metrics.effective_scale).round();
        let slot_h = (row_h - (4.0 * metrics.effective_scale).round()).max(0.0);
        let slot_w = (rail.width - 2.0 * inset).max(0.0);
        let rail_top_slot = |index: usize| {
            Rect::new(
                rail.x + inset,
                rail.y + inset + row_h * index as f32,
                slot_w,
                slot_h,
            )
        };
        let rail_bottom_slot = |index: usize| {
            let from_bottom = (RAIL_FOOTER_BUTTON_COUNT - index) as f32;
            Rect::new(
                rail.x + inset,
                (rail.bottom() - inset - row_h * from_bottom).max(rail.y),
                slot_w,
                slot_h,
            )
        };

        let hovered = self.input.hovered_chrome();
        let open_menu = self.overlays.menu().map(|m| (m.menu, m.is_context));

        let mut menus = [ChromeControlFrame::EMPTY; MenuId::BAR.len()];
        for ((slot, menu), r) in menus.iter_mut().zip(MenuId::BAR).zip(layout.menus) {
            let id = ChromeButtonId::Menu(menu);
            *slot = ChromeControlFrame {
                id,
                rect: r,
                icon: menu.bar_icon(),
                hovered: hovered == Some(id),
                active: open_menu == Some((menu, false)),
                enabled: true,
            };
        }

        let can_back = self.session.nav_history().can_go_back();
        let can_fwd = self.session.nav_history().can_go_forward();
        let mut nav_buttons = [ChromeControlFrame::EMPTY; TOP_BAR_NAV_COUNT];
        for ((slot, (id, icon)), r) in nav_buttons
            .iter_mut()
            .zip(TOP_BAR_NAV)
            .zip(layout.nav_buttons)
        {
            let enabled = match id {
                ChromeButtonId::NavigateBack => can_back,
                ChromeButtonId::NavigateForward => can_fwd,
                _ => true,
            };
            *slot = ChromeControlFrame {
                id,
                rect: r,
                icon: Some(icon),
                hovered: enabled && hovered == Some(id),
                active: false,
                enabled,
            };
        }

        let sidebar = self.dock.sidebar_dock();
        let sidebar_on = sidebar.visible;
        let bottom = self.dock.bottom_dock();
        let bottom_on =
            bottom.visible && (bottom.mode != BottomDockMode::Terminal || !bottom.tabs.is_empty());

        let mut panel_buttons = [ChromeControlFrame::EMPTY; RAIL_TOP_BUTTON_COUNT];
        let mut rail_footer_buttons = [ChromeControlFrame::EMPTY; RAIL_FOOTER_BUTTON_COUNT];
        if lateral {
            for (i, (id, icon)) in RAIL_TOP_PANELS.into_iter().enumerate() {
                let active = match id {
                    ChromeButtonId::ShowExplorer => {
                        sidebar_on && sidebar.mode == SidebarMode::Explorer
                    }
                    ChromeButtonId::WorkspaceSearch => {
                        (sidebar_on && sidebar.mode == SidebarMode::Search)
                            || (bottom_on && bottom.mode == BottomDockMode::Search)
                    }
                    ChromeButtonId::ShowSourceControl => {
                        sidebar_on && sidebar.mode == SidebarMode::Git
                    }
                    ChromeButtonId::ShowProblems => {
                        bottom_on && bottom.mode == BottomDockMode::Problems
                    }
                    _ => false,
                };
                panel_buttons[i] = ChromeControlFrame {
                    id,
                    rect: rail_top_slot(i),
                    icon: Some(icon),
                    hovered: hovered == Some(id),
                    active,
                    enabled: true,
                };
            }
            let trusted = self.session.trust_state().is_trusted();
            for (i, (id, icon)) in RAIL_FOOTER_ACTIONS.into_iter().enumerate() {
                let active = match id {
                    ChromeButtonId::ManageTrust => trusted,
                    ChromeButtonId::OpenSettingsMenu => {
                        open_menu.is_some_and(|(m, _)| m == MenuId::Settings)
                    }
                    _ => false,
                };
                rail_footer_buttons[i] = ChromeControlFrame {
                    id,
                    rect: rail_bottom_slot(i),
                    icon: Some(icon),
                    hovered: hovered == Some(id),
                    active,
                    enabled: true,
                };
            }
        }

        let settings_open = open_menu.is_some_and(|(m, _)| m == MenuId::Settings);
        let mut buttons = [ChromeControlFrame::EMPTY; TOP_BAR_BUTTON_COUNT];
        for ((slot, (id, icon)), r) in buttons.iter_mut().zip(TOP_BAR_BUTTONS).zip(layout.buttons) {
            *slot = ChromeControlFrame {
                id,
                rect: r,
                icon: Some(icon),
                hovered: hovered == Some(id),
                active: match id {
                    ChromeButtonId::ToggleSidebar => sidebar_on,
                    ChromeButtonId::ToggleBottomPanel => bottom_on,
                    ChromeButtonId::OpenSettingsMenu => settings_open,
                    _ => false,
                },
                enabled: true,
            };
        }

        let quick_open = ChromeControlFrame {
            id: ChromeButtonId::QuickOpen,
            rect: layout.quick_open,
            icon: Some(ChromeIcon::Search),
            hovered: hovered == Some(ChromeButtonId::QuickOpen),
            active: false,
            enabled: true,
        };

        let mut quick_open_title = [0u8; TOP_BAR_TITLE_INLINE_CAP];
        let quick_open_title_len = self
            .session
            .workspace_root()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map_or(0, |name| copy_utf8_prefix(name, &mut quick_open_title));

        let hit = self.input.hit_layout_mut();
        for c in menus
            .iter()
            .chain(&nav_buttons)
            .chain(&panel_buttons)
            .chain(&rail_footer_buttons)
            .chain(&buttons)
            .chain([&quick_open])
        {
            if c.rect.width > 0.0 && c.enabled {
                hit.push_tab(c.rect, HitTarget::Chrome(c.id));
            }
        }

        let theme = self.session.theme();
        TopBarFrame {
            rect,
            brand: layout.brand,
            menus,
            menu_labels: layout.menu_labels,
            nav_buttons,
            rail,
            panel_buttons,
            rail_footer_buttons,
            quick_open,
            quick_open_title,
            quick_open_title_len,
            quick_open_label: "Search files by name",
            quick_open_hint: QUICK_OPEN_HINT,
            buttons,
            bg: theme.bg_or_fg(ThemeRole::TabBarBg),
            border_color: theme.bg_or_fg(ThemeRole::PaneDivider),
            fg: theme.style(ThemeRole::EditorFg).fg,
            dim_fg: theme.style(ThemeRole::TabInactiveFg).fg,
            hover_bg: theme.bg_or_fg(ThemeRole::SidebarHoverBg),
            active_bg: theme.bg_or_fg(ThemeRole::SidebarSelectedBg),
            input_bg: theme.bg_or_fg(ThemeRole::OverlayInputBg),
            accent: theme.style(ThemeRole::TabAccent).fg,
            warning_fg: theme.style(ThemeRole::DiagnosticWarning).fg,
        }
    }

    /// `true` quando o editor mostra apenas um documento vazio, limpo e sem caminho.
    pub(crate) fn welcome_visible(&self) -> bool {
        let mut panes = self.workspace.panes().iter();
        let (Some((_, pane)), None) = (panes.next(), panes.next()) else {
            return false;
        };
        let [PaneItem::Editor(view_id)] = pane.tabs.as_slice() else {
            return false;
        };
        self.workspace
            .view(*view_id)
            .and_then(|v| self.workspace.document(v.doc_id()))
            .is_some_and(|d| {
                d.path().is_none()
                    && !d.is_modified()
                    && d.buffer().is_empty()
                    && d.display_title().is_none()
            })
    }

    /// Constrói a tela inicial sobre `area` reciclando o quadro anterior.
    pub(super) fn build_welcome_frame(
        &mut self,
        metrics: &ChromeMetrics,
        area: Rect,
        out: &mut RenderFrame,
    ) {
        let mut w = self.scratch.take_welcome();
        let recent_total = self.welcome_recent_paths().count();
        let layout = compute_welcome_layout(metrics, area, recent_total);
        let hovered = self.input.hovered_chrome();

        w.actions.truncate(WELCOME_ACTIONS.len());
        for (i, ((action, label, icon), r)) in
            WELCOME_ACTIONS.iter().zip(layout.actions).enumerate()
        {
            let id = ChromeButtonId::Welcome(*action);
            let control = ChromeControlFrame {
                id,
                rect: r,
                icon: Some(*icon),
                hovered: hovered == Some(id),
                active: false,
                enabled: true,
            };
            if let Some(slot) = w.actions.get_mut(i) {
                slot.control = control;
                slot.label = label;
            } else {
                let shortcut = id
                    .command_id()
                    .and_then(command_id_to_action)
                    .and_then(|a| {
                        shortcut_label(self.input.key_resolver(), &a, ShortcutStyle::native())
                    })
                    .unwrap_or_default();
                w.actions.push(WelcomeActionFrame {
                    control,
                    label,
                    shortcut,
                });
            }
            self.input
                .hit_layout_mut()
                .push_overlay(r, HitTarget::Chrome(id));
        }

        w.recents.truncate(layout.recent_count);
        let mut idx = 0usize;
        for path in self
            .session
            .session_state()
            .recent_picker_items
            .iter()
            .map(|it| it.id.as_str())
            .filter(|p| {
                self.session
                    .workspace_root()
                    .is_none_or(|cur| !crate::workspace::paths_match(cur, std::path::Path::new(p)))
            })
            .take(layout.recent_count)
        {
            let id = ChromeButtonId::WelcomeRecent(u8::try_from(idx).unwrap_or(u8::MAX));
            let rect = layout.recents[idx];
            let name = std::path::Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(path);
            let control = ChromeControlFrame {
                id,
                rect,
                icon: Some(ChromeIcon::Recent),
                hovered: hovered == Some(id),
                active: false,
                enabled: true,
            };
            if let Some(slot) = w.recents.get_mut(idx) {
                slot.control = control;
                if slot.name != name {
                    slot.name.clear();
                    slot.name.push_str(name);
                }
                crate::workspace::write_display_path_if_changed(path, &mut slot.path);
            } else {
                let mut shown = CompactString::default();
                crate::workspace::write_display_path_if_changed(path, &mut shown);
                w.recents.push(WelcomeRecentFrame {
                    control,
                    name: CompactString::new(name),
                    path: shown,
                });
            }
            self.input
                .hit_layout_mut()
                .push_overlay(rect, HitTarget::Chrome(id));
            idx += 1;
        }

        let theme = self.session.theme();
        w.area = area;
        w.logo = layout.logo;
        w.title = layout.title;
        w.subtitle = layout.subtitle;
        w.start_header = layout.start_header;
        w.recent_header = if idx > 0 {
            layout.recent_header
        } else {
            Rect::default()
        };
        w.fg = theme.style(ThemeRole::EditorFg).fg;
        w.dim_fg = theme.style(ThemeRole::GutterFg).fg;
        w.link_fg = theme.style(ThemeRole::TabAccent).fg;
        w.hover_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        out.welcome = Some(w);
    }

    /// Constrói o menu aberto (se houver) e suas regiões de hit-testing no topo do Z-order.
    pub(super) fn build_menu_overlay(
        &mut self,
        metrics: &ChromeMetrics,
        viewport: Rect,
        measurer: &dyn TextMeasurer,
        out: &mut RenderFrame,
    ) {
        let Some(menu) = self.overlays.menu() else {
            return;
        };
        let anchor = if menu.is_context {
            menu.anchor
        } else {
            match (menu.menu.bar_index(), out.top_bar.as_ref()) {
                (Some(i), Some(bar)) if !bar.menus[i].rect.is_empty() => {
                    (bar.menus[i].rect.x, bar.rect.bottom())
                }
                (Some(_), Some(bar)) => (viewport.x, bar.rect.bottom()),
                (Some(_), None) => (viewport.x, viewport.y),
                (None, _) => menu.anchor,
            }
        };
        let is_trust = menu.menu == MenuId::WorkspaceTrust;
        let icon_slot = if metrics.icon_size > 0.0 {
            metrics.icon_size + metrics.sidebar_icon_gap
        } else {
            0.0
        };
        let mut max_label = 0.0f32;
        let mut max_shortcut = 0.0f32;
        let mut seps = 0usize;
        for it in &menu.items {
            if it.is_separator() {
                seps += 1;
                continue;
            }
            max_label = max_label.max(measurer.fit_prefix(it.label, 0.0, f32::MAX).1 + icon_slot);
            max_shortcut = max_shortcut.max(measurer.fit_prefix(&it.shortcut, 0.0, f32::MAX).1);
        }
        let caption_rows = 1 + crate::menu::WORKSPACE_TRUST_DESCRIPTION.len();
        if is_trust {
            max_label = crate::menu::WORKSPACE_TRUST_DESCRIPTION
                .into_iter()
                .fold(max_label, |w, line| {
                    w.max(measurer.fit_prefix(line, 0.0, f32::MAX).1)
                });
            max_label += metrics.menu_pad_x * 2.0;
        }
        let mut geom = compute_menu_geometry(
            metrics,
            anchor,
            viewport,
            menu.items.len() - seps + if is_trust { caption_rows } else { 0 },
            seps,
            max_label,
            max_shortcut,
        );
        if is_trust {
            let x = (viewport.x + (viewport.width - geom.bounds.width) * 0.5).round();
            let y = (viewport.y + (viewport.height - geom.bounds.height) * 0.42).round();
            geom.label_x += x - geom.bounds.x;
            geom.shortcut_right += x - geom.bounds.x;
            geom.first_y = y + metrics.menu_pad_y + metrics.menu_item_h * caption_rows as f32;
            geom.bounds.x = x;
            geom.bounds.y = y;
        }
        let mut overlay = self.scratch.take_menu_overlay();
        overlay.items.truncate(menu.items.len());
        let mut y = geom.first_y;
        for (i, it) in menu.items.iter().enumerate() {
            let h = if it.is_separator() {
                metrics.menu_sep_h
            } else {
                metrics.menu_item_h
            };
            let rect = Rect::new(geom.bounds.x, y, geom.bounds.width, h);
            let selected = menu.selected == Some(i);
            let is_separator = it.is_separator();
            let icon = crate::menu::menu_icon(it.command);
            if let Some(slot) = overlay.items.get_mut(i) {
                slot.rect = rect;
                slot.label = it.label;
                if slot.shortcut != it.shortcut {
                    slot.shortcut.clear();
                    slot.shortcut.push_str(&it.shortcut);
                }
                slot.enabled = it.enabled;
                slot.selected = selected;
                slot.is_separator = is_separator;
                slot.icon = icon;
            } else {
                overlay.items.push(MenuItemFrame {
                    rect,
                    label: it.label,
                    shortcut: it.shortcut.clone(),
                    enabled: it.enabled,
                    selected,
                    is_separator,
                    icon,
                });
            }
            y += h;
        }
        let menu_id = menu.menu;

        let hit = self.input.hit_layout_mut();
        hit.push_overlay(viewport, HitTarget::MenuBackdrop);
        if !is_trust && let Some(bar) = out.top_bar.as_ref() {
            for c in &bar.menus {
                hit.push_overlay(c.rect, HitTarget::Chrome(c.id));
            }
        }
        hit.push_overlay(geom.bounds, HitTarget::OverlayPanel);
        for (i, it) in overlay.items.iter().enumerate() {
            if !it.is_separator
                && it.enabled
                && let Some(rect) = crate::chrome_layout::intersect_rect(it.rect, geom.bounds)
            {
                hit.push_overlay(rect, HitTarget::MenuItem(i));
            }
        }

        let theme = self.session.theme();
        overlay.bounds = geom.bounds;
        overlay.menu = menu_id;
        overlay.label_x = geom.label_x + icon_slot;
        overlay.icon_cx = geom.label_x + metrics.icon_size * 0.5;
        overlay.shortcut_right = geom.shortcut_right;
        overlay.bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        overlay.border_color = theme.style(ThemeRole::OverlayBorder).fg;
        overlay.fg = theme.style(ThemeRole::EditorFg).fg;
        overlay.dim_fg = theme.style(ThemeRole::GutterFg).fg;
        overlay.disabled_fg = theme.style(ThemeRole::SidebarIgnoredFg).fg;
        overlay.selected_bg = theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg);
        overlay.accent = theme.style(ThemeRole::TabAccent).fg;
        overlay.separator_color = theme.bg_or_fg(ThemeRole::PaneDivider);
        out.overlays.push(OverlayFrame::Menu(overlay));
    }

    /// Escreve em `out` o nome acessível + atalho (em cache) do botão do chrome sob o ponteiro.
    pub(super) fn chrome_tooltip_text(
        &mut self,
        frame: &RenderFrame,
        out: &mut CompactString,
    ) -> Option<Rect> {
        let id = self.input.hovered_chrome()?;
        if self.overlays.menu().is_some() {
            return None;
        }
        let top = frame.top_bar.iter().flat_map(|bar| {
            bar.buttons
                .iter()
                .chain(&bar.nav_buttons)
                .chain(&bar.panel_buttons)
                .chain(&bar.rail_footer_buttons)
                .chain(bar.menus.iter().filter(|_| !bar.menu_labels))
                .chain([&bar.quick_open])
        });
        let side = frame
            .sidebar
            .iter()
            .flat_map(|sb| sb.header_actions.iter().chain(sb.open_folder.as_ref()));
        let bottom = frame
            .bottom_dock
            .iter()
            .flat_map(|dock| dock.header_actions.iter());
        let rect = top
            .chain(side)
            .chain(bottom)
            .find(|c| c.id == id && !c.rect.is_empty())?
            .rect;
        let cached = self.input.hovered_chrome_tooltip();
        if cached.is_empty() {
            return None;
        }
        out.clear();
        out.push_str(cached);
        Some(rect)
    }
}
