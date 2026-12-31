//! Interruptible motion. The host supplies a clock and schedules only active frames.
use super::{Role, View};
use std::time::{Duration, Instant};

/// Narrowest docked sidebar, in logical pixels.
pub const SIDEBAR_MIN: f32 = 180.0;
/// Widest docked sidebar, in logical pixels.
pub const SIDEBAR_MAX: f32 = 420.0;
/// Width used until the user drags the edge, and restored by a double click.
pub const SIDEBAR_DEFAULT: f32 = 248.0;
/// Dragging the edge left of this point closes the sidebar.
const SIDEBAR_COLLAPSE: f32 = 110.0;
/// Response of everything that moves between the copilot and Agents, so it reads as one object.
const TRAVEL: f32 = 0.42;
/// One full cycle of the working icon, in seconds.
const BREATH: f32 = 1.4;
/// The icon changes slowly, so a dozen frames per second are enough.
const BREATH_FRAME: Duration = Duration::from_millis(80);

/// Critically damped spring. It has no fixed duration, so a new target never causes a jump.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Spring {
    pub(super) pos: f32,
    vel: f32,
    target: f32,
}

impl Spring {
    fn snap(&mut self, target: f32) {
        *self = Self {
            pos: target,
            vel: 0.0,
            target,
        };
    }

    /// Exact solution over `dt`, so a slow frame lands where many quick ones would.
    fn step(&mut self, target: f32, response: f32, dt: f32, rest: f32) -> bool {
        self.target = target;
        let omega = std::f32::consts::TAU / response;
        let gap = self.pos - target;
        let slope = self.vel + omega * gap;
        let decay = (-omega * dt).exp();
        self.pos = target + (gap + slope * dt) * decay;
        self.vel = (self.vel - omega * slope * dt) * decay;
        if (self.pos - target).abs() < rest && self.vel.abs() < rest * 20.0 {
            self.snap(target);
        }
        self.pos != target
    }
}

/// Every moving part of the tab. Targets always come from the view state.
#[derive(Debug, Default)]
pub(super) struct Motion {
    primed: bool,
    last: Option<Instant>,
    due: Option<Instant>,
    side: Spring,
    models: Spring,
    modes: Spring,
    dock: Spring,
    gate: Spring,
    /// 0 beside the code, 1 over the whole workspace.
    full: Spring,
    fold: Option<Fold>,
    /// Phase of the icon shown while the agent works, in seconds.
    breath: f32,
}

#[derive(Debug)]
struct Fold {
    id: u64,
    opening: bool,
    spring: Spring,
}

/// Progressive resistance past a limit.
fn resist(over: f32) -> f32 {
    const REACH: f32 = 90.0;
    over * 0.55 * REACH / (REACH + 0.55 * over.abs())
}

impl View {
    /// Sidebar width chosen by the user, in logical pixels.
    pub fn effective_sidebar_width(&self) -> f32 {
        if self.sidebar_width <= 0.0 {
            SIDEBAR_DEFAULT
        } else {
            self.sidebar_width.clamp(SIDEBAR_MIN, SIDEBAR_MAX)
        }
    }

    /// Follow the pointer while dragging the sidebar edge.
    pub fn drag_sidebar(&mut self, raw: f32) {
        self.sidebar_hidden = raw < SIDEBAR_COLLAPSE;
        if self.sidebar_hidden {
            self.sidebar_pull = 0.0;
            return;
        }
        self.sidebar_width = raw.clamp(SIDEBAR_MIN, SIDEBAR_MAX);
        self.sidebar_pull = resist(raw - self.sidebar_width);
    }

    fn sidebar_target(&self) -> f32 {
        if self.compact {
            if self.sidebar_overlay {
                self.drawer_width
            } else {
                0.0
            }
        } else if self.sidebar_hidden {
            0.0
        } else {
            self.effective_sidebar_width() + self.sidebar_pull
        }
    }

    fn targets_for_motion(&self) -> [f32; 6] {
        let on = |open: bool| if open { 1.0 } else { 0.0 };
        [
            self.sidebar_target(),
            on(self.manager),
            on(self.picker),
            on(!self.entries.is_empty()),
            on(self.approval),
            on(self.expanded),
        ]
    }

    /// Jump to the final state. Used for keyboard commands, session changes and still images.
    pub fn settle(&mut self) {
        let [side, models, modes, dock, gate, full] = self.targets_for_motion();
        self.finish_fold();
        let m = &mut self.motion;
        m.side.snap(side);
        m.models.snap(models);
        m.modes.snap(modes);
        m.dock.snap(dock);
        m.gate.snap(gate);
        m.full.snap(full);
        m.primed = true;
        m.last = None;
        m.due = None;
    }

    /// Skip the transition of the change being made now.
    pub fn skip_motion(&mut self) {
        self.motion.primed = false;
    }

    /// Settle a view that has not been sampled yet, such as a session that was just restored.
    pub fn settle_if_needed(&mut self) {
        if !self.motion.primed {
            self.settle();
        }
    }

    fn finish_fold(&mut self) {
        if let Some(fold) = self.motion.fold.take()
            && let Some(b) = self.entries.iter_mut().find(|b| b.id == fold.id)
        {
            b.folded = !fold.opening;
        }
    }

    /// Sidebar width on screen, in logical pixels.
    pub fn sidebar_shown(&self) -> f32 {
        self.motion.side.pos.max(0.0)
    }
    /// Model list visibility, from 0 to 1.
    pub fn models_shown(&self) -> f32 {
        self.motion.models.pos.clamp(0.0, 1.0)
    }
    /// Mode menu visibility, from 0 to 1.
    pub fn modes_shown(&self) -> f32 {
        self.motion.modes.pos.clamp(0.0, 1.0)
    }
    /// How far the question rose from behind the composer, from 0 to 1.
    pub fn gate_shown(&self) -> f32 {
        self.motion.gate.pos.clamp(0.0, 1.0)
    }
    /// How far the panel went from the copilot, 0, to the Agents tab, 1.
    pub fn full_shown(&self) -> f32 {
        self.motion.full.pos.clamp(0.0, 1.0)
    }
    /// The panel is on its way between the two tabs.
    pub fn is_travelling(&self) -> bool {
        self.motion.full.pos != self.motion.full.target
    }
    /// Brightness of the icon shown while the agent works, from 0 to 1.
    pub fn pulse(&self) -> f32 {
        let turn = self.motion.breath / BREATH * std::f32::consts::TAU;
        0.5 + 0.5 * turn.cos()
    }
    /// Composer position: 0 in the middle of an empty session, 1 at the bottom.
    pub fn composer_docked(&self) -> f32 {
        self.motion.dock.pos.clamp(0.0, 1.0)
    }

    /// Toggle one activity. Reduced motion settles in a single frame.
    pub fn toggle(&mut self, id: u64, animate: bool) {
        // Reversing the same row continues from the opacity on screen.
        let from = self.motion.fold.as_ref().filter(|f| f.id == id);
        let from = from.map(|f| (f.spring, f.opening));
        self.finish_fold();
        let Some(b) = self.entries.iter_mut().find(|b| b.id == id) else {
            return;
        };
        if !matches!(b.role, Role::Tool | Role::Progress | Role::Warning) {
            return;
        }
        let opening = from.map_or(b.folded, |(_, opening)| !opening);
        b.folded = !opening;
        if animate && b.row_count() > 1 {
            b.folded = false;
            let start = if opening { 0.0 } else { 1.0 };
            let mut spring = Spring::default();
            spring.snap(start);
            self.motion.fold = Some(Fold {
                id,
                opening,
                spring: from.map_or(spring, |(s, _)| s),
            });
        }
    }

    /// Fractional opacity for lines after the always-visible summary.
    pub fn detail_alpha(&self, id: u64) -> u8 {
        self.motion
            .fold
            .as_ref()
            .filter(|f| f.id == id)
            .map_or(255, |f| (f.spring.pos.clamp(0.0, 1.0) * 255.0) as u8)
    }

    /// Return the next redraw deadline. No timer runs while the tab is hidden.
    pub fn motion_deadline(&self) -> Option<Instant> {
        self.motion.due.filter(|_| self.open)
    }

    /// Advance before presentation. Long stalls take one larger step.
    pub fn sample_motion(&mut self, now: Instant, enabled: bool, interval: Duration) {
        let working = self.busy && !self.approval && enabled;
        if !enabled || !self.motion.primed {
            self.settle();
            self.motion.due = working.then(|| now + BREATH_FRAME);
            return;
        }
        let [side, models, modes, dock, gate, full] = self.targets_for_motion();
        let held = self.active_drag.is_some() && !self.sidebar_hidden;
        let m = &mut self.motion;
        let dt = m
            .last
            .map_or(interval, |t| now.saturating_duration_since(t))
            .as_secs_f32();
        // One to one with the pointer, unless the sidebar is still catching up after reopening.
        if held && (m.side.pos - side).abs() < 48.0 {
            m.side.snap(side);
        }
        let closing = |open: f32| if open > 0.0 { 0.22 } else { 0.14 };
        let mut active = m.full.step(full, TRAVEL, dt, 0.001);
        let response = match (held, active) {
            (true, _) => 0.16,
            (_, true) => TRAVEL,
            _ => 0.3,
        };
        active |= m.side.step(side, response, dt, 0.4);
        active |= m.models.step(models, closing(models), dt, 0.004);
        active |= m.modes.step(modes, closing(modes), dt, 0.004);
        active |= m.dock.step(dock, 0.42, dt, 0.001);
        active |= m.gate.step(gate, 0.36, dt, 0.004);
        let mut folded = false;
        if let Some(fold) = &mut m.fold {
            let target = if fold.opening { 1.0 } else { 0.0 };
            folded = !fold.spring.step(target, closing(target), dt, 0.01);
            active |= !folded;
        }
        if working {
            m.breath = (m.breath + dt.min(0.2)) % BREATH;
        }
        m.last = (active || working).then_some(now);
        m.due = match (active, working) {
            (true, _) => Some(now + interval),
            (false, true) => Some(now + BREATH_FRAME),
            (false, false) => None,
        };
        if folded {
            self.finish_fold();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const FRAME: Duration = Duration::from_millis(8);

    fn run(v: &mut View, from: Instant, frames: u32) -> Instant {
        let mut t = from;
        for _ in 0..frames {
            t += FRAME;
            v.sample_motion(t, true, FRAME);
        }
        t
    }

    #[test]
    fn transition_settles_and_never_polls_while_hidden() {
        let mut v = View::default();
        v.reflow(50);
        v.push(Role::Progress, "Planning\nModel requested");
        v.settle();
        let id = v.entries[0].id;
        let t = Instant::now();
        v.toggle(id, true);
        v.sample_motion(t, true, FRAME);
        assert!(v.motion_deadline().is_none());
        v.open = true;
        let t = run(&mut v, t, 3);
        assert!((1..255).contains(&v.detail_alpha(id)));
        assert!(v.motion_deadline().is_some());
        run(&mut v, t, 120);
        assert!(v.motion_deadline().is_none());
        assert_eq!(v.entries[0].lines().len(), 2);
        v.toggle(id, false);
        assert_eq!(v.entries[0].lines().len(), 1);
    }

    #[test]
    fn reversing_midway_continues_from_the_screen() {
        let mut v = View {
            open: true,
            ..View::default()
        };
        v.settle();
        let start = v.sidebar_shown();
        assert_eq!(start, SIDEBAR_DEFAULT);
        v.sidebar_hidden = true;
        let t = run(&mut v, Instant::now(), 6);
        let halfway = v.sidebar_shown();
        assert!(halfway > 0.0 && halfway < start);
        v.sidebar_hidden = false;
        let t = run(&mut v, t, 1);
        assert!((v.sidebar_shown() - halfway).abs() < 40.0);
        run(&mut v, t, 200);
        assert_eq!(v.sidebar_shown(), start);
        assert!(v.motion_deadline().is_none());
    }

    #[test]
    fn the_way_to_agents_can_be_turned_back_and_then_rests() {
        let mut v = View {
            open: true,
            ..View::default()
        };
        v.settle();
        assert_eq!(v.full_shown(), 0.0);
        v.expanded = true;
        let t = run(&mut v, Instant::now(), 12);
        let halfway = v.full_shown();
        assert!(halfway > 0.1 && halfway < 0.9 && v.is_travelling());
        v.expanded = false;
        let t = run(&mut v, t, 1);
        assert!((v.full_shown() - halfway).abs() < 0.1);
        let t = run(&mut v, t, 200);
        assert_eq!(v.full_shown(), 0.0);
        assert!(!v.is_travelling() && v.motion_deadline().is_none());
        // Reduced motion goes straight to the other tab.
        v.expanded = true;
        v.sample_motion(t, false, FRAME);
        assert_eq!(v.full_shown(), 1.0);
        assert!(v.motion_deadline().is_none());
    }

    #[test]
    fn dragging_resists_collapses_and_comes_back() {
        let mut v = View {
            open: true,
            ..View::default()
        };
        v.settle();
        v.active_drag = Some(crate::ActiveDrag {
            axis: crate::ResizeAxis::Sidebar,
            start_px: (0.0, 0.0),
            start_val: SIDEBAR_DEFAULT,
        });
        v.drag_sidebar(300.0);
        let t = run(&mut v, Instant::now(), 8);
        assert_eq!(v.sidebar_shown(), 300.0);
        v.drag_sidebar(SIDEBAR_MAX + 200.0);
        let t = run(&mut v, t, 60);
        assert!(v.sidebar_shown() > SIDEBAR_MAX && v.sidebar_shown() < SIDEBAR_MAX + 90.0);
        v.drag_sidebar(40.0);
        assert!(v.sidebar_hidden);
        let t = run(&mut v, t, 200);
        assert_eq!(v.sidebar_shown(), 0.0);
        v.drag_sidebar(260.0);
        v.active_drag = None;
        run(&mut v, t, 200);
        assert_eq!(v.sidebar_shown(), 260.0);
    }

    #[test]
    fn reduced_motion_and_keyboard_changes_are_immediate() {
        let mut v = View {
            open: true,
            ..View::default()
        };
        v.settle();
        v.manager = true;
        v.sample_motion(Instant::now(), false, FRAME);
        assert_eq!(v.models_shown(), 1.0);
        v.manager = false;
        v.skip_motion();
        v.sample_motion(Instant::now(), true, FRAME);
        assert_eq!(v.models_shown(), 0.0);
        assert!(v.motion_deadline().is_none());
    }
}
