//! Desktop event and focus routing.
use super::*;

use koda_agent_ui::{COMPOSER_MIN, CaretMove, MAX_INPUT, SIDEBAR_DEFAULT, Unit};
use koda_core::ClipboardPayload;
use winit::window::CursorIcon;

const DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(400);

fn resize_cursor(axis: ResizeAxis) -> CursorIcon {
    match axis {
        ResizeAxis::Sidebar => CursorIcon::EwResize,
        ResizeAxis::Composer => CursorIcon::NsResize,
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
    pub(in crate::app) fn open_agents(&mut self) {
        self.agent_action(Action::Open);
    }
    fn set_agent_cursor(&mut self, icon: CursorIcon) {
        if self.cursor_icon != Some(icon)
            && let Some(w) = self.session.host().window.as_ref()
        {
            w.set_cursor(icon);
            self.cursor_icon = Some(icon);
        }
    }
    /// Update hover and cursor from the last painted layout. Returns whether something changed.
    fn hover_agents(&mut self) -> bool {
        let (x, y) = self.cursor_pos_px;
        let v = &mut self.agents.view;
        let edge = v.resize_hit(x, y);
        let target = if edge.is_some() {
            None
        } else {
            v.targets.hit(x, y)
        };
        let changed = edge != v.hovered_resize || target != v.hovered;
        v.hovered_resize = edge;
        v.hovered = target;
        self.set_agent_cursor(match (edge, target) {
            (Some(axis), _) => resize_cursor(axis),
            (None, Some(Action::Input)) => CursorIcon::Text,
            (None, Some(_)) => CursorIcon::Pointer,
            (None, None) => CursorIcon::Default,
        });
        changed
    }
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
    fn agent_action(&mut self, action: Action) {
        let trusted = self.session.workspace_trust() == WorkspaceTrustState::Trusted;
        self.agents.sync(self.session.workspace_root(), trusted);
        if let Err(e) = self.agents.act(action, self.session.editor()) {
            self.agents.view.notice = e;
        }
        self.session.host_mut().dirty |= DirtyFlags::CONTENT;
        if action == Action::Open {
            self.session.cancel_hover_dwell();
            self.scroller.cancel();
            self.left_button_down = false;
            self.pending_layout_drag = None;
        }
    }
    pub(in crate::app) fn drain_agents(&mut self) {
        if self.agents.root.as_os_str().is_empty() {
            return;
        }
        let trusted = self.session.workspace_trust() == WorkspaceTrustState::Trusted;
        self.agents.sync(self.session.workspace_root(), trusted);
        if self.agents.poll() && self.agents.view.open {
            self.session.host_mut().dirty |= DirtyFlags::AGENTS;
        }
    }
    pub(in crate::app) fn agent_input(&mut self, event: &WindowEvent) -> bool {
        if self.session.editor().active_overlay_kind().is_some() {
            return false;
        }
        if let WindowEvent::KeyboardInput { event: key, .. } = event
            && key.state == ElementState::Pressed
            && !key.repeat
            && self.modifiers.contains(Modifiers::CTRL | Modifiers::SHIFT)
            && key
                .logical_key
                .to_text()
                .is_some_and(|s| s.eq_ignore_ascii_case("i"))
        {
            self.agent_action(if self.agents.view.open {
                Action::Back
            } else {
                Action::Open
            });
            return true;
        }
        if !self.agents.view.open {
            if let WindowEvent::MouseInput {
                button: MouseButton::Left,
                state: ElementState::Pressed,
                ..
            } = event
                && self
                    .session
                    .render_frame()
                    .top_bar
                    .as_ref()
                    .and_then(launcher)
                    .is_some_and(|r| r.contains(self.cursor_pos_px.0, self.cursor_pos_px.1))
            {
                self.agent_action(Action::Open);
                return true;
            }
            return false;
        }
        let scale = self.session.render_frame().chrome.effective_scale.max(1.0);
        let mut action = None;
        let mut keyboard = false;
        match event {
            WindowEvent::CloseRequested => {
                self.agents.view.open = false;
                self.agents.view.active_drag = None;
                self.agents.stop();
                return false;
            }
            WindowEvent::Focused(false) => {
                let v = &mut self.agents.view;
                v.active_drag = None;
                v.selecting = false;
                v.sidebar_pull = 0.0;
                self.session.host_mut().dirty |= DirtyFlags::AGENTS;
                return false;
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos_px = (position.x as f32, position.y as f32);
                let (x, y) = self.cursor_pos_px;
                let v = &mut self.agents.view;
                if let Some(drag) = v.active_drag {
                    let dx = (x - drag.start_px.0) / scale;
                    let dy = (y - drag.start_px.1) / scale;
                    match drag.axis {
                        ResizeAxis::Sidebar => v.drag_sidebar(drag.start_val + dx),
                        ResizeAxis::Composer => {
                            v.composer_height = (drag.start_val - dy).clamp(COMPOSER_MIN, 320.0);
                        }
                    }
                    self.set_agent_cursor(resize_cursor(drag.axis));
                } else if v.selecting {
                    v.pointer = Some(CaretMove::At { x, y, extend: true });
                } else if !self.hover_agents() {
                    return true;
                }
            }
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state: ElementState::Pressed,
                ..
            } => {
                let (x, y) = self.cursor_pos_px;
                let v = &mut self.agents.view;
                let now = Instant::now();
                let double = self.agents.last_press.is_some_and(|(at, px, py)| {
                    now.duration_since(at) < DOUBLE_CLICK
                        && (px - x).abs().max((py - y).abs()) < 5.0 * scale
                });
                self.agents.last_press = (!double).then_some((now, x, y));
                if let Some(axis) = v.resize_hit(x, y) {
                    if double {
                        match axis {
                            ResizeAxis::Sidebar => v.sidebar_width = SIDEBAR_DEFAULT,
                            ResizeAxis::Composer => v.composer_height = 0.0,
                        }
                    } else {
                        v.active_drag = Some(ActiveDrag {
                            axis,
                            start_px: (x, y),
                            start_val: match axis {
                                ResizeAxis::Sidebar => v.effective_sidebar_width(),
                                ResizeAxis::Composer => v.effective_composer_height(),
                            },
                        });
                    }
                    self.set_agent_cursor(resize_cursor(axis));
                    self.session.host_mut().dirty |= DirtyFlags::AGENTS;
                    return true;
                }
                action = v.targets.hit(x, y);
                if v.manager
                    && !v.popup_rect.contains(x, y)
                    && !matches!(action, Some(Action::Models))
                {
                    v.manager = false;
                    v.confirm_clear = false;
                    v.confirm_download = false;
                    action = None;
                } else if v.sidebar_overlay
                    && !v.sidebar_rect.contains(x, y)
                    && action != Some(Action::ToggleSidebar)
                {
                    v.sidebar_overlay = false;
                    action = None;
                } else if v.picker && !matches!(action, Some(Action::Pick(_) | Action::Mode)) {
                    v.picker = false;
                    action = None;
                } else if action == Some(Action::Input) && !v.busy {
                    if double {
                        v.select_word();
                    } else {
                        let extend = self.modifiers.contains(Modifiers::SHIFT);
                        v.pointer = Some(CaretMove::At { x, y, extend });
                        v.selecting = true;
                    }
                    v.suggestions.clear();
                    action = None;
                }
            }
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state: ElementState::Released,
                ..
            } => {
                let v = &mut self.agents.view;
                v.selecting = false;
                v.sidebar_pull = 0.0;
                if v.active_drag.take().is_some() {
                    self.hover_agents();
                    self.session.host_mut().dirty |= DirtyFlags::AGENTS;
                }
                return true;
            }
            WindowEvent::MouseInput { .. } | WindowEvent::DroppedFile(_) => return true,
            WindowEvent::MouseWheel { delta, .. } => {
                let v = &mut self.agents.view;
                let amount = match delta {
                    MouseScrollDelta::LineDelta(_, y) => *y * 3.,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 22.,
                };
                let n = if amount.abs() < 1. {
                    amount.signum()
                } else {
                    amount.round()
                } as isize;
                if v.manager {
                    if v.popup_rect
                        .contains(self.cursor_pos_px.0, self.cursor_pos_px.1)
                    {
                        v.model_scroll = v.model_scroll.saturating_add_signed(-n);
                    }
                } else if !v.sidebar_rect.is_empty()
                    && v.sidebar_rect
                        .contains(self.cursor_pos_px.0, self.cursor_pos_px.1)
                {
                    v.sidebar_scroll = v.sidebar_scroll.saturating_add_signed(-n);
                } else {
                    v.scroll = v.scroll.saturating_add_signed(n);
                }
            }
            WindowEvent::Ime(Ime::Commit(s))
                if !self.agents.view.busy && !self.agents.view.manager =>
            {
                self.agents.view.preedit.clear();
                self.agents.view.insert(s);
                self.agents.suggest();
            }
            WindowEvent::Ime(Ime::Preedit(s, _)) => self.agents.view.preedit.clone_from(s),
            WindowEvent::Ime(_) => return true,
            WindowEvent::KeyboardInput { event: key, .. } => {
                if key.state != ElementState::Pressed {
                    return true;
                }
                let v = &mut self.agents.view;
                let ctrl = self
                    .modifiers
                    .intersects(Modifiers::CTRL | Modifiers::SUPER);
                let named = match &key.logical_key {
                    Key::Named(n) => Some(*n),
                    _ => None,
                };
                let shift = self.modifiers.contains(Modifiers::SHIFT);
                let letter = key
                    .logical_key
                    .to_text()
                    .filter(|_| ctrl && !self.modifiers.contains(Modifiers::ALT))
                    .and_then(|s| s.chars().next())
                    .map(|c| c.to_ascii_lowercase());
                // Commands typed on the keyboard take effect without a transition.
                keyboard = true;
                match (named, letter) {
                    (Some(NamedKey::Escape), _) => {
                        if v.manager {
                            action = Some(Action::Chat);
                        } else if v.picker || !v.suggestions.is_empty() || v.sidebar_overlay {
                            v.picker = false;
                            v.suggestions.clear();
                            v.sidebar_overlay = false;
                        } else {
                            action = Some(if v.busy { Action::Stop } else { Action::Back });
                        }
                    }
                    (Some(NamedKey::PageUp), _) if v.manager => {
                        v.model_scroll = v.model_scroll.saturating_sub(5);
                    }
                    (Some(NamedKey::PageDown), _) if v.manager => v.model_scroll += 5,
                    (Some(NamedKey::PageUp), _) => v.scroll += 8,
                    (Some(NamedKey::PageDown), _) => v.scroll = v.scroll.saturating_sub(8),
                    (_, Some('b')) => action = Some(Action::ToggleSidebar),
                    (_, Some('n')) if !v.busy => action = Some(Action::New),
                    (_, Some('m')) => action = Some(Action::Models),
                    (Some(NamedKey::Enter), _) if v.approval && ctrl && !key.repeat => {
                        action = Some(Action::Accept);
                    }
                    _ if v.manager || v.busy || v.picker || v.sidebar_overlay => return true,
                    (
                        Some(
                            n @ (NamedKey::ArrowUp
                            | NamedKey::ArrowDown
                            | NamedKey::Enter
                            | NamedKey::Tab),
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
            }
            _ => return false,
        }
        if let Some(action) = action {
            self.agent_action(action);
        } else {
            self.session.host_mut().dirty |= DirtyFlags::AGENTS;
        }
        if keyboard {
            self.agents.view.skip_motion();
        }
        true
    }
}
