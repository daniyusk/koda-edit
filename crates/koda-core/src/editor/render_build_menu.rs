//! Construção dos quadros da barra superior, da tela inicial e do menu aberto, com
//! registro das regiões de hit-testing correspondentes.

use compact_str::CompactString;
use koda_text::TextMeasurer;

use crate::chrome_frame::{
    ChromeControlFrame, MenuItemFrame, TopBarFrame, WelcomeActionFrame, WelcomeRecentFrame,
};
use crate::chrome_ids::{ChromeButtonId, ChromeIcon, WelcomeAction};
use crate::chrome_layout::{
    ChromeMetrics, compute_menu_geometry, compute_top_bar_layout, compute_welcome_layout,
};
use crate::hit_test::HitTarget;
use crate::menu::MenuId;
use crate::render_frame::{OverlayFrame, Rect, RenderFrame};
use crate::shortcut_label::{ShortcutStyle, shortcut_label};
use crate::theme::ThemeRole;
use crate::workspace::PaneItem;

use super::EditorCore;
use super::actions::command_id_to_action;

const TOP_BAR_BUTTONS: [(ChromeButtonId, ChromeIcon); 3] = [
    (ChromeButtonId::ToggleSidebar, ChromeIcon::PanelLeft),
    (ChromeButtonId::SplitRight, ChromeIcon::SplitRight),
    (ChromeButtonId::ToggleTerminal, ChromeIcon::Terminal),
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

impl EditorCore {
    /// Constrói a barra superior em `rect` (sem alocações).
    pub(super) fn build_top_bar_frame(
        &mut self,
        metrics: &ChromeMetrics,
        rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> TopBarFrame {
        let mut widths = [0.0f32; MenuId::BAR.len()];
        for (w, menu) in widths.iter_mut().zip(MenuId::BAR) {
            *w = measurer.fit_prefix(menu.label(), 0.0, f32::MAX).1;
        }
        let layout = compute_top_bar_layout(metrics, rect, widths);
        let hovered = self.input.hovered_chrome();
        let open_menu = self
            .overlays
            .menu()
            .filter(|m| !m.is_context)
            .map(|m| m.menu);

        let mut menus = [ChromeControlFrame::EMPTY; MenuId::BAR.len()];
        for ((slot, menu), r) in menus.iter_mut().zip(MenuId::BAR).zip(layout.menus) {
            let id = ChromeButtonId::Menu(menu);
            *slot = ChromeControlFrame {
                id,
                rect: r,
                icon: None,
                hovered: hovered == Some(id),
                active: open_menu == Some(menu),
            };
        }
        let sidebar_on = self.dock.sidebar_dock().visible;
        let terminal_on = self.dock.bottom_dock().visible;
        let mut buttons = [ChromeControlFrame::EMPTY; 3];
        for ((slot, (id, icon)), r) in buttons.iter_mut().zip(TOP_BAR_BUTTONS).zip(layout.buttons) {
            *slot = ChromeControlFrame {
                id,
                rect: r,
                icon: Some(icon),
                hovered: hovered == Some(id),
                active: match id {
                    ChromeButtonId::ToggleSidebar => sidebar_on,
                    ChromeButtonId::ToggleTerminal => terminal_on,
                    _ => false,
                },
            };
        }
        let quick_open = ChromeControlFrame {
            id: ChromeButtonId::QuickOpen,
            rect: layout.quick_open,
            icon: Some(ChromeIcon::Search),
            hovered: hovered == Some(ChromeButtonId::QuickOpen),
            active: false,
        };

        let hit = self.input.hit_layout_mut();
        for c in menus.iter().chain(buttons.iter()).chain([&quick_open]) {
            if c.rect.width > 0.0 {
                hit.push_tab(c.rect, HitTarget::Chrome(c.id));
            }
        }

        let theme = self.session.theme();
        TopBarFrame {
            rect,
            brand: layout.brand,
            menus,
            quick_open,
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
                (Some(i), Some(bar)) => (bar.menus[i].rect.x, bar.rect.bottom()),
                (Some(_), None) => (viewport.x, viewport.y),
                (None, _) => menu.anchor,
            }
        };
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
        let geom = compute_menu_geometry(
            metrics,
            anchor,
            viewport,
            menu.items.len() - seps,
            seps,
            max_label,
            max_shortcut,
        );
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
        if let Some(bar) = out.top_bar.as_ref() {
            for c in &bar.menus {
                hit.push_overlay(c.rect, HitTarget::Chrome(c.id));
            }
        }
        hit.push_overlay(geom.bounds, HitTarget::OverlayPanel);
        for (i, it) in overlay.items.iter().enumerate() {
            if !it.is_separator && it.enabled {
                hit.push_overlay(it.rect, HitTarget::MenuItem(i));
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
        if matches!(id, ChromeButtonId::Menu(_)) || self.overlays.menu().is_some() {
            return None;
        }
        let top = frame
            .top_bar
            .iter()
            .flat_map(|bar| bar.buttons.iter().chain([&bar.quick_open]));
        let side = frame
            .sidebar
            .iter()
            .flat_map(|sb| sb.header_actions.iter().chain(sb.open_folder.as_ref()));
        let rect = top
            .chain(side)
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
