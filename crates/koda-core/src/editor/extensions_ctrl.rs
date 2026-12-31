//! Keyboard, pointer and commands of the Extensions view.

use compact_str::CompactString;
use koda_text::TextMeasurer;

use crate::action::{CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::effect::{CoreEffect, RuntimeEffect};
use crate::extensions_panel::{
    ExtensionItem, ExtensionsCommand, ExtensionsHit, ExtensionsPanelState,
};
use crate::hit_test::HitTarget;
use crate::input::ImeEvent;
use crate::keymap::FocusTarget;
use crate::layout::SidebarMode;

use super::EditorCore;
use super::overlay_stack::apply_mini_input_key;

impl EditorCore {
    /// State of the Extensions view.
    #[must_use]
    pub fn extensions_panel(&self) -> &ExtensionsPanelState {
        self.dock.extensions()
    }

    /// Runs an [`ExtensionsCommand`].
    pub(crate) fn execute_extensions_command(
        &mut self,
        cmd: ExtensionsCommand,
        effects: &mut Vec<CoreEffect>,
    ) {
        match cmd {
            ExtensionsCommand::Show => {
                let dock = self.dock.sidebar_dock_mut();
                dock.set_visible(true);
                dock.mode = SidebarMode::Extensions;
                self.dock.file_tree_mut().clear_filter();
                self.input.set_focus(FocusTarget::Extensions);
                effects.push(RuntimeEffect::ListExtensions { reload: false }.into());
            }
            ExtensionsCommand::Refresh => {
                effects.push(RuntimeEffect::ListExtensions { reload: true }.into());
            }
            ExtensionsCommand::Toggle | ExtensionsCommand::Remove => {
                use crate::extensions_panel::ExtensionSource;
                let panel = self.dock.extensions();
                let Some(item) = panel.row(panel.selected) else {
                    return;
                };
                if !matches!(
                    item.source,
                    ExtensionSource::User | ExtensionSource::Disabled
                ) {
                    self.session
                        .set_status_notice("Only user installations can be changed");
                    return;
                }
                effects.push(
                    RuntimeEffect::ManageExtension {
                        manifest: item.manifest.clone(),
                        remove: cmd == ExtensionsCommand::Remove,
                    }
                    .into(),
                );
            }
            ExtensionsCommand::Install => self.request_install_extension(effects),
        }
    }

    /// `true` when the keyboard belongs to the view.
    pub(crate) fn extensions_has_focus(&self) -> bool {
        self.input.focus() == FocusTarget::Extensions
            && self.dock.sidebar_dock().visible
            && self.dock.sidebar_dock().mode == SidebarMode::Extensions
    }

    /// Handles a key; `false` lets global shortcuts run.
    pub(crate) fn handle_extensions_key(
        &mut self,
        stroke: KeyStroke,
        text: Option<&str>,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        let mods = stroke.mods;
        let key = stroke.normalized_key();
        let editing =
            matches!(key, CoreKey::Character('a' | 'c' | 'x' | 'v')) && mods == Modifiers::CTRL;
        let alt_gr = mods.contains(Modifiers::CTRL)
            && mods.contains(Modifiers::ALT)
            && text.is_some_and(|t| !t.chars().all(char::is_control));
        if mods.intersects(Modifiers::CTRL | Modifiers::ALT | Modifiers::SUPER)
            && !editing
            && !alt_gr
        {
            return false;
        }
        let panel = self.dock.extensions_mut();
        let page = panel.fits.max(1) as isize;
        match key {
            CoreKey::Named(NamedKey::ArrowUp) => panel.move_selection(-1),
            CoreKey::Named(NamedKey::ArrowDown) => panel.move_selection(1),
            CoreKey::Named(NamedKey::PageUp) => panel.move_selection(-page),
            CoreKey::Named(NamedKey::PageDown) => panel.move_selection(page),
            CoreKey::Named(NamedKey::Enter) => {
                let row = panel.selected;
                self.open_extension_manifest(row, effects);
            }
            CoreKey::Named(NamedKey::Escape) if panel.filter.text().is_empty() => {
                self.input.set_focus(FocusTarget::Editor);
            }
            CoreKey::Named(NamedKey::Escape) => {
                panel.filter.set_text("", false);
                panel.apply_filter();
            }
            CoreKey::Named(NamedKey::F(5)) => {
                self.execute_extensions_command(ExtensionsCommand::Refresh, effects);
            }
            CoreKey::Named(NamedKey::F(_)) => return false,
            _ => {
                let before = panel.filter.text().len();
                let (changed, clipboard) = apply_mini_input_key(&mut panel.filter, stroke, text);
                if changed || panel.filter.text().len() != before {
                    panel.apply_filter();
                }
                if let Some(effect) = clipboard {
                    self.session.push_clipboard_effect(effect, effects);
                }
            }
        }
        true
    }

    /// Text composed by an input method in the filter.
    pub(crate) fn handle_extensions_ime(&mut self, event: ImeEvent) {
        let panel = self.dock.extensions_mut();
        match event {
            ImeEvent::Commit(text) => {
                panel.filter.set_preedit(None);
                panel.filter.insert_str(&text);
                panel.apply_filter();
            }
            ImeEvent::Preedit { text, .. } => {
                panel.filter.set_preedit((!text.is_empty()).then_some(text));
            }
            _ => {}
        }
    }

    /// Text pasted in the filter.
    pub(crate) fn paste_into_extensions_filter(&mut self, text: &str) {
        let panel = self.dock.extensions_mut();
        if panel.filter.insert_str(text) {
            panel.apply_filter();
        }
    }

    /// Handles a click; `true` when the target belongs to the view.
    pub(crate) fn handle_extensions_pointer(
        &mut self,
        target: HitTarget,
        (x, y): (f32, f32),
        extend: bool,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) -> bool {
        let HitTarget::Extensions(hit) = target else {
            return false;
        };
        self.input.reset_clicks();
        self.overlays.close_modal();
        self.input.set_focus(FocusTarget::Extensions);
        let panel = self.dock.extensions_mut();
        match hit {
            ExtensionsHit::Area => {}
            ExtensionsHit::Row(row) => {
                panel.selected = row as usize;
                self.open_extension_manifest(row as usize, effects);
            }
            ExtensionsHit::Filter { text_rect } => {
                let offset = measurer.hit_test_x(panel.filter.text(), text_rect.x, x);
                panel.filter.set_cursor_clamped(offset, extend);
            }
            ExtensionsHit::Track { track_rect } => {
                let at = ((y - track_rect.y) / track_rect.height.max(1.0)).clamp(0.0, 1.0);
                let max = panel.len().saturating_sub(panel.fits.max(1));
                panel.scroll_row = (at * max as f32).round() as usize;
            }
        }
        true
    }

    /// Updates the row under the pointer.
    pub(crate) fn update_extensions_hover(&mut self, hit: Option<HitTarget>) {
        self.dock.extensions_mut().hovered = match hit {
            Some(HitTarget::Extensions(ExtensionsHit::Row(row))) => Some(row as usize),
            _ => None,
        };
    }

    /// Receives the list built by the host.
    pub(crate) fn handle_extensions_listed(
        &mut self,
        items: Vec<ExtensionItem>,
        notice: Option<CompactString>,
    ) {
        self.dock.extensions_mut().set_items(items);
        if let Some(notice) = notice {
            self.session.set_status_notice(notice);
        }
    }

    fn open_extension_manifest(&mut self, row: usize, effects: &mut Vec<CoreEffect>) {
        if let Some(item) = self.dock.extensions().row(row) {
            let path = item.manifest.clone();
            effects.push(RuntimeEffect::OpenFile { path }.into());
        }
    }
}
