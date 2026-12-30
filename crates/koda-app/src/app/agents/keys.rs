//! Keyboard for the panel. Shortcuts that belong to the editor pass through.
use super::*;

use koda_agent_ui::{CaretMove, MAX_INPUT, Unit};
use koda_core::ClipboardPayload;
use winit::event::KeyEvent;
use winit::keyboard::{KeyCode, PhysicalKey};

/// Shortcut that the editor answers even while the panel has the keyboard.
/// The value tells whether attention moves to what it opens.
fn editor_shortcut(
    key: &KeyEvent,
    named: Option<NamedKey>,
    letter: Option<char>,
    shift: bool,
    covers: bool,
) -> Option<bool> {
    if let Some(n) = named {
        let function = matches!(
            n,
            NamedKey::F1
                | NamedKey::F2
                | NamedKey::F3
                | NamedKey::F4
                | NamedKey::F5
                | NamedKey::F6
                | NamedKey::F7
                | NamedKey::F8
                | NamedKey::F9
                | NamedKey::F10
                | NamedKey::F11
                | NamedKey::F12
        );
        return function.then_some(true);
    }
    let letter = letter?;
    if key.physical_key == PhysicalKey::Code(KeyCode::Backquote) {
        return Some(true);
    }
    match (letter, shift) {
        ('s', false) => Some(false),
        ('b', false) if !covers => Some(false),
        ('p' | 'o' | 'f' | 'g' | 'h' | 'w' | 't' | 'q' | ',', false)
        | ('p' | 's' | 'e' | 'f' | 'g' | 'h' | 'j' | 'm' | 'u' | 'x', true) => Some(true),
        _ => None,
    }
}

/// Keys that act on the message being written.
fn edit(v: &mut View, key: &winit::event::KeyEvent, ctrl: bool, shift: bool) {
    let unit = if ctrl { Unit::Word } else { Unit::Char };
    let Key::Named(named) = key.logical_key else {
        if !ctrl
            && let Some(s) = key.text.as_deref()
            && !s.chars().any(char::is_control)
        {
            v.insert(s);
        }
        return;
    };
    match named {
        NamedKey::Enter => v.insert("\n"),
        NamedKey::Backspace => v.erase(false, unit),
        NamedKey::Delete => v.erase(true, unit),
        NamedKey::ArrowLeft => v.travel(false, unit, shift),
        NamedKey::ArrowRight => v.travel(true, unit, shift),
        NamedKey::Home if ctrl => v.place(0, shift),
        NamedKey::End if ctrl => v.place(usize::MAX, shift),
        NamedKey::Home => v.travel(false, Unit::Line, shift),
        NamedKey::End => v.travel(true, Unit::Line, shift),
        NamedKey::ArrowUp | NamedKey::ArrowDown => {
            v.pointer = Some(CaretMove::Row {
                down: named == NamedKey::ArrowDown,
                extend: shift,
            });
        }
        _ => {
            if !ctrl
                && let Some(s) = key.text.as_deref()
                && !s.chars().any(char::is_control)
            {
                v.insert(s);
            }
        }
    }
}

impl KodaApp {
    fn paste_into_agents(&mut self) {
        if self.agents.clipboard.is_some() {
            return;
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let sender = ClipboardPasteSender::new(tx, self.agents.wake.clone());
        if matches!(
            self.session.host_mut().request_clipboard_paste(sender),
            Some(Ok(()))
        ) {
            self.agents.clipboard = Some(rx);
        }
    }

    /// Show the code again, because the shortcut acts on it.
    fn uncover_code(&mut self) {
        let v = &mut self.agents.view;
        if v.covers {
            if v.expanded {
                v.expanded = false;
            } else {
                v.open = false;
            }
            v.skip_motion();
        }
        v.blur();
        self.sync_agent_dock();
        self.session.host_mut().dirty |= DirtyFlags::CONTENT;
    }

    /// Ctrl+Shift+I opens the copilot, moves the keyboard to it, and closes it when already
    /// there. Ctrl+Shift+A goes to the Agents tab and back.
    fn is_agents_shortcut(&self, key: &KeyEvent, letter: &str) -> bool {
        self.modifiers.contains(Modifiers::CTRL | Modifiers::SHIFT)
            && !self.modifiers.contains(Modifiers::ALT)
            && key
                .logical_key
                .to_text()
                .is_some_and(|s| s.eq_ignore_ascii_case(letter))
    }

    pub(super) fn agent_key(&mut self, key: &KeyEvent) -> bool {
        if key.state == ElementState::Pressed && self.is_agents_shortcut(key, "a") {
            if !key.repeat {
                let v = &self.agents.view;
                let agents = !(v.open && v.expanded);
                if !self.agents_have_keyboard() {
                    self.agent_action(Action::Open);
                }
                self.agent_action(Action::Expand(agents));
            }
            return true;
        }
        if key.state == ElementState::Pressed && self.is_agents_shortcut(key, "i") {
            if !key.repeat {
                let close = self.agents_have_keyboard();
                self.agent_action(if close { Action::Back } else { Action::Open });
                self.agents.view.skip_motion();
            }
            return true;
        }
        if !self.agents_have_keyboard() {
            return false;
        }
        if key.state != ElementState::Pressed {
            return true;
        }
        // AltGr arrives as Ctrl+Alt on some layouts, and it types characters.
        let ctrl = self
            .modifiers
            .intersects(Modifiers::CTRL | Modifiers::SUPER)
            && !self.modifiers.contains(Modifiers::ALT);
        let v = &mut self.agents.view;
        let named = match &key.logical_key {
            Key::Named(n) => Some(*n),
            _ => None,
        };
        let shift = self.modifiers.contains(Modifiers::SHIFT);
        let letter = key
            .logical_key
            .to_text()
            .filter(|_| ctrl)
            .and_then(|s| s.chars().next())
            .map(|c| c.to_ascii_lowercase());
        if let Some(follow) = editor_shortcut(key, named, letter, shift, v.covers) {
            if follow {
                self.uncover_code();
            }
            return false;
        }
        let v = &mut self.agents.view;
        let mut action = None;
        match (named, letter) {
            (Some(NamedKey::Escape), _) => {
                if v.manager {
                    action = Some(Action::Chat);
                } else if v.picker || !v.suggestions.is_empty() || v.sidebar_overlay {
                    v.picker = false;
                    v.suggestions.clear();
                    v.sidebar_overlay = false;
                } else {
                    if v.busy {
                        action = Some(Action::Stop);
                    } else if v.covers {
                        action = Some(Action::Back);
                    } else {
                        v.blur();
                    }
                }
            }
            (Some(NamedKey::PageUp), _) if v.manager => {
                v.model_scroll = v.model_scroll.saturating_sub(5);
            }
            (Some(NamedKey::PageDown), _) if v.manager => v.model_scroll += 5,
            (Some(NamedKey::PageUp), _) => v.scroll += 8,
            (Some(NamedKey::PageDown), _) => v.scroll = v.scroll.saturating_sub(8),
            (_, Some('b')) if v.covers => action = Some(Action::ToggleSidebar),
            (_, Some('n')) if !v.busy => action = Some(Action::New),
            (_, Some('m')) => action = Some(Action::Models),
            (Some(NamedKey::Enter), _) if v.approval && ctrl && !key.repeat => {
                action = Some(Action::Accept);
            }
            _ if v.manager || v.busy || v.picker || v.sidebar_overlay => return true,
            (
                Some(
                    n @ (NamedKey::ArrowUp | NamedKey::ArrowDown | NamedKey::Enter | NamedKey::Tab),
                ),
                _,
            ) if !v.suggestions.is_empty() => {
                let count = v.suggestions.len();
                match n {
                    NamedKey::ArrowUp => {
                        v.suggestion = (v.suggestion + count - 1) % count;
                    }
                    NamedKey::ArrowDown => v.suggestion = (v.suggestion + 1) % count,
                    _ => action = Some(Action::Suggest(v.suggestion)),
                }
            }
            (Some(NamedKey::Enter), _) if !shift => {
                if !key.repeat {
                    action = Some(Action::Send);
                }
            }
            (Some(NamedKey::Tab), _) => {
                let n = MODES.len();
                let step = if shift { n - 1 } else { 1 };
                action = Some(Action::Pick((v.mode + step) % n));
            }
            (_, Some('a')) => v.select_all(),
            (_, Some('v')) => self.paste_into_agents(),
            (_, Some(c @ ('c' | 'x'))) => {
                if let Some(text) = v.selected_text() {
                    let copy = ClipboardPayload::Inline(text.into());
                    if c == 'x' {
                        v.delete_selection();
                    }
                    let _ = self.session.host_mut().set_clipboard(&copy, MAX_INPUT);
                }
            }
            _ => {
                edit(v, key, ctrl, shift);
                self.agents.suggest();
            }
        }
        // Commands typed on the keyboard take effect without a transition.
        if let Some(action) = action {
            self.agent_action(action);
        } else {
            self.session.host_mut().dirty |= DirtyFlags::AGENTS;
        }
        self.agents.view.skip_motion();
        true
    }
}
