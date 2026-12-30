//! Controlador de estado e entrada (ponteiro, teclado, IME e ativação) da página nativa de
//! Configurações (`PaneItem::Settings`). A construção zero-alocação do quadro vive em
//! [`super::render_build_settings`].

use koda_text::TextMeasurer;

use crate::ConfigSettingPatch;
use crate::action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::config::ThemePreset;
use crate::effect::CoreEffect;
use crate::hit_test::DragState;
use crate::input::ImeEvent;
use crate::keymap::{EditorMode, FocusTarget, KeyResolution};
use crate::settings_page::{SettingsControlId, SettingsHit};

use super::EditorCore;
use super::overlay_stack::apply_mini_input_key;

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

    /// Aplica a preferência agora e grava em `config.toml`.
    fn save_setting(
        &mut self,
        patch: ConfigSettingPatch,
        apply: impl FnOnce(&mut crate::EditorConfig),
        effects: &mut Vec<CoreEffect>,
    ) {
        self.mutate_config_and_notify(apply, effects);
        effects.push(crate::effect::RuntimeEffect::PersistConfigUpdate(patch).into());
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
                self.save_setting(ConfigSettingPatch::TabSize(n), |c| c.tab_size = n, effects);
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
                self.save_setting(
                    ConfigSettingPatch::AutoFoldDirs(next),
                    |c| c.auto_fold_dirs = next,
                    effects,
                );
            }
            SettingsControlId::Language(lang) => self.save_setting(
                ConfigSettingPatch::Language(lang),
                |c| c.language = lang,
                effects,
            ),
            SettingsControlId::TabWidth(v) => {
                self.save_setting(
                    ConfigSettingPatch::TabWidth(v),
                    |c| c.tabs.width = v,
                    effects,
                );
            }
            SettingsControlId::TabClose(v) => {
                self.save_setting(
                    ConfigSettingPatch::TabClose(v),
                    |c| c.tabs.close = v,
                    effects,
                );
            }
            SettingsControlId::TabHighlight(v) => self.save_setting(
                ConfigSettingPatch::TabHighlight(v),
                |c| c.tabs.highlight = v,
                effects,
            ),
            SettingsControlId::ToggleTabIcons => {
                let v = !self.session.config().tabs.icons;
                self.save_setting(
                    ConfigSettingPatch::TabIcons(v),
                    |c| c.tabs.icons = v,
                    effects,
                );
            }
            SettingsControlId::ToggleTabCompact => {
                let v = !self.session.config().tabs.compact;
                self.save_setting(
                    ConfigSettingPatch::TabCompact(v),
                    |c| c.tabs.compact = v,
                    effects,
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
