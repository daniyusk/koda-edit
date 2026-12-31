//! Pointer and focus routing. The panel and the code are both live, so each event goes to the
//! side it belongs to: the pointer decides by position, the keyboard by the last click.
use super::*;

use koda_agent_ui::{COMPOSER_MIN, CaretMove, SIDEBAR_DEFAULT};
use koda_core::InputEvent;
use winit::window::CursorIcon;

const DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(400);

fn resize_cursor(axis: ResizeAxis) -> CursorIcon {
    match axis {
        ResizeAxis::Dock | ResizeAxis::Sidebar => CursorIcon::EwResize,
        ResizeAxis::Composer => CursorIcon::NsResize,
    }
}

/// Whether the point belongs to the panel as it was last painted.
pub(super) fn over_panel(v: &View, x: f32, y: f32) -> bool {
    v.open && (v.area.contains(x, y) || v.resize_hit(x, y).is_some())
}

impl KodaApp {
    pub(in crate::app) fn open_agents(&mut self) {
        self.agent_action(Action::Open);
    }

    /// The panel has the keyboard, and nothing of the editor is above it.
    pub(in crate::app) fn agents_have_keyboard(&self) -> bool {
        let v = &self.agents.view;
        v.open && v.focused && self.session.editor().active_overlay_kind().is_none()
    }

    fn set_agent_cursor(&mut self, icon: CursorIcon) {
        if self.cursor_icon != Some(icon)
            && let Some(w) = self.session.host().window.as_ref()
        {
            w.set_cursor(icon);
            self.cursor_icon = Some(icon);
        }
    }

    fn redraw_agents(&mut self) {
        self.session.host_mut().dirty |= DirtyFlags::AGENTS;
    }

    fn over_launcher(&self) -> bool {
        let (x, y) = self.cursor_pos_px;
        let bar = self.session.render_frame().top_bar.as_ref();
        bar.and_then(launcher).is_some_and(|r| r.contains(x, y))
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

    /// Forget what was under the pointer. Returns whether something changed.
    fn leave_agents(&mut self) -> bool {
        self.agents.pointer_inside = false;
        let v = &mut self.agents.view;
        let edge = v.hovered_resize.take().is_some();
        v.hovered.take().is_some() || edge
    }

    pub(super) fn agent_action(&mut self, action: Action) {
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
        self.run_editor_jobs();
        self.sync_agent_dock();
    }

    pub(in crate::app) fn drain_agents(&mut self) {
        if self.agents.root.as_os_str().is_empty() {
            return;
        }
        let trusted = self.session.workspace_trust() == WorkspaceTrustState::Trusted;
        self.agents.sync(self.session.workspace_root(), trusted);
        self.agents.follow_open_file(self.session.editor());
        if self.agents.poll() && self.agents.view.open {
            self.redraw_agents();
        }
        self.run_editor_jobs();
        self.sync_agent_dock();
    }

    /// Offer the event to the panel. Returns `true` when the editor must not see it.
    pub(in crate::app) fn agent_input(&mut self, event: &WindowEvent) -> bool {
        if self.session.editor().active_overlay_kind().is_some() {
            return false;
        }
        if let WindowEvent::KeyboardInput { event: key, .. } = event {
            return self.agent_key(key);
        }
        if let WindowEvent::MouseInput {
            button: MouseButton::Left,
            state: ElementState::Pressed,
            ..
        } = event
            && self.over_launcher()
        {
            self.agent_action(if self.agents.view.open {
                Action::Back
            } else {
                Action::Open
            });
            return true;
        }
        match event {
            WindowEvent::CloseRequested => self.agents.handle_close_requested(),
            WindowEvent::Focused(false) => {
                let v = &mut self.agents.view;
                v.active_drag = None;
                v.selecting = false;
                v.sidebar_pull = 0.0;
                self.redraw_agents();
                false
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.move_over_agents((position.x as f32, position.y as f32))
            }
            WindowEvent::CursorLeft { .. } => {
                if self.leave_agents() {
                    self.redraw_agents();
                }
                false
            }
            WindowEvent::MouseInput { button, state, .. } => self.press_agents(*button, *state),
            WindowEvent::MouseWheel { delta, .. } => self.scroll_agents(delta),
            WindowEvent::Ime(ime) if self.agents_have_keyboard() => {
                let v = &mut self.agents.view;
                match ime {
                    Ime::Commit(s) if !v.busy && !v.manager => {
                        v.preedit.clear();
                        v.insert(s);
                        self.agents.suggest();
                    }
                    Ime::Preedit(s, _) => v.preedit.clone_from(s),
                    _ => return true,
                }
                self.redraw_agents();
                true
            }
            _ => false,
        }
    }

    fn move_over_agents(&mut self, at: (f32, f32)) -> bool {
        // A selection or divider being dragged in the editor keeps the pointer until released.
        if self.left_button_down {
            return false;
        }
        self.cursor_pos_px = at;
        let (x, y) = at;
        let scale = self.session.render_frame().chrome.effective_scale.max(1.0);
        let v = &mut self.agents.view;
        if let Some(drag) = v.active_drag {
            let dx = (x - drag.start_px.0) / scale;
            let dy = (y - drag.start_px.1) / scale;
            match drag.axis {
                ResizeAxis::Dock => v.drag_dock(drag.start_val - dx),
                ResizeAxis::Sidebar => v.drag_sidebar(drag.start_val + dx),
                ResizeAxis::Composer => {
                    v.composer_height = (drag.start_val - dy).clamp(COMPOSER_MIN, 320.0);
                }
            }
            self.set_agent_cursor(resize_cursor(drag.axis));
            self.sync_agent_dock();
            self.redraw_agents();
            return true;
        }
        if v.selecting {
            v.pointer = Some(CaretMove::At { x, y, extend: true });
            self.redraw_agents();
            return true;
        }
        if over_panel(v, x, y) {
            if !self.agents.pointer_inside {
                self.agents.pointer_inside = true;
                self.cursor_icon = None;
                self.session.cancel_hover_dwell();
                // The editor must not keep a hover from where the pointer left it.
                self.dispatch_core_event(
                    InputEvent::PointerMove { x: -1.0, y: -1.0 },
                    DirtyFlags::CONTENT,
                );
            }
            if self.hover_agents() {
                self.redraw_agents();
            }
            return true;
        }
        if self.agents.pointer_inside {
            self.cursor_icon = None;
        }
        let target = self.over_launcher().then_some(Action::Open);
        if self.agents.view.hovered != target || self.agents.view.hovered_resize.is_some() {
            self.leave_agents();
            self.agents.view.hovered = target;
            self.redraw_agents();
        }
        self.agents.pointer_inside = false;
        if target.is_some() {
            self.set_agent_cursor(CursorIcon::Pointer);
            return true;
        }
        false
    }

    fn press_agents(&mut self, button: MouseButton, state: ElementState) -> bool {
        let (x, y) = self.cursor_pos_px;
        let v = &mut self.agents.view;
        let inside = over_panel(v, x, y);
        if state == ElementState::Released {
            let held = v.active_drag.take().is_some() | std::mem::take(&mut v.selecting);
            v.sidebar_pull = 0.0;
            if held && button == MouseButton::Left {
                self.hover_agents();
                self.redraw_agents();
                return true;
            }
            return inside && !self.left_button_down;
        }
        if !inside {
            if v.open && v.focused {
                v.blur();
                self.redraw_agents();
            }
            return false;
        }
        if button != MouseButton::Left {
            return true;
        }
        v.focused = true;
        if let Some(action) = self.press_panel(x, y) {
            self.agent_action(action);
        } else {
            self.redraw_agents();
        }
        true
    }

    fn press_panel(&mut self, x: f32, y: f32) -> Option<Action> {
        let scale = self.session.render_frame().chrome.effective_scale.max(1.0);
        let now = Instant::now();
        let double = self.agents.last_press.is_some_and(|(at, px, py)| {
            now.duration_since(at) < DOUBLE_CLICK
                && (px - x).abs().max((py - y).abs()) < 5.0 * scale
        });
        self.agents.last_press = (!double).then_some((now, x, y));
        let v = &mut self.agents.view;
        if let Some(axis) = v.resize_hit(x, y) {
            if double {
                match axis {
                    ResizeAxis::Dock => v.dock_width = 0.0,
                    ResizeAxis::Sidebar => v.sidebar_width = SIDEBAR_DEFAULT,
                    ResizeAxis::Composer => v.composer_height = 0.0,
                }
            } else {
                v.active_drag = Some(ActiveDrag {
                    axis,
                    start_px: (x, y),
                    start_val: match axis {
                        ResizeAxis::Dock => v.effective_dock_width(),
                        ResizeAxis::Sidebar => v.effective_sidebar_width(),
                        ResizeAxis::Composer => v.effective_composer_height(),
                    },
                });
            }
            self.set_agent_cursor(resize_cursor(axis));
            self.sync_agent_dock();
            return None;
        }
        let action = v.targets.hit(x, y);
        if v.manager && !v.popup_rect.contains(x, y) && action != Some(Action::Models) {
            v.close_menus();
            return None;
        }
        if v.sidebar_overlay
            && !v.sidebar_rect.contains(x, y)
            && action != Some(Action::ToggleSidebar)
        {
            v.sidebar_overlay = false;
            return None;
        }
        if v.picker && !matches!(action, Some(Action::Pick(_) | Action::Mode)) {
            v.picker = false;
            return None;
        }
        if action == Some(Action::Input) {
            if !v.busy {
                if double {
                    v.select_word();
                } else {
                    let extend = self.modifiers.contains(Modifiers::SHIFT);
                    v.pointer = Some(CaretMove::At { x, y, extend });
                    v.selecting = true;
                }
                v.suggestions.clear();
            }
            return None;
        }
        action
    }

    fn scroll_agents(&mut self, delta: &MouseScrollDelta) -> bool {
        let (x, y) = self.cursor_pos_px;
        let v = &mut self.agents.view;
        if !over_panel(v, x, y) {
            return false;
        }
        let amount = match delta {
            MouseScrollDelta::LineDelta(_, y) => *y * 3.,
            MouseScrollDelta::PixelDelta(p) => p.y as f32 / 22.,
        };
        if amount == 0. {
            return true;
        }
        let n = if amount.abs() < 1. {
            amount.signum()
        } else {
            amount.round()
        } as isize;
        if v.manager {
            if v.popup_rect.contains(x, y) {
                v.model_scroll = v.model_scroll.saturating_add_signed(-n);
            }
        } else if !v.sidebar_rect.is_empty() && v.sidebar_rect.contains(x, y) {
            v.sidebar_scroll = v.sidebar_scroll.saturating_add_signed(-n);
        } else {
            v.scroll = v.scroll.saturating_add_signed(n);
        }
        self.redraw_agents();
        true
    }
}
