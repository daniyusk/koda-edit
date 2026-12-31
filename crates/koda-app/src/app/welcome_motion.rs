//! Animação local à janela. Os controles permanecem com a geometria de clique do core.

use std::time::{Duration, Instant};

use koda_core::chrome_layout::{MAX_WELCOME_RECENTS, WELCOME_ACTION_COUNT};
use koda_core::{MenuId, OverlayFrame, RenderFrame};

const ROWS: usize = WELCOME_ACTION_COUNT + MAX_WELCOME_RECENTS;
const INTRO: Duration = Duration::from_millis(380);
const HOVER: Duration = Duration::from_millis(130);

#[derive(Debug, Clone, Copy, Default)]
struct Highlight {
    from: f32,
    target: f32,
    started: Option<Instant>,
}

impl Highlight {
    fn sample(&mut self, now: Instant, hovered: bool, animate: bool) -> f32 {
        let target = if hovered { 1.0 } else { 0.0 };
        if !animate {
            self.started = None;
            self.target = target;
            return target;
        }

        let mut value = self.target;
        if let Some(start) = self.started {
            let elapsed = now.saturating_duration_since(start);
            if elapsed >= HOVER {
                self.started = None;
            } else {
                let remaining = 1.0 - elapsed.as_secs_f32() / HOVER.as_secs_f32();
                value += (self.from - self.target) * remaining * remaining * remaining;
            }
        }
        if target != self.target {
            // Inverte a curva no valor atual, mesmo com várias trocas rápidas de linha.
            self.from = value;
            self.target = target;
            self.started = (value != target).then_some(now);
        }
        value
    }
}

#[derive(Debug, Clone, Copy)]
enum Intro {
    Pending,
    FirstFrame,
    Playing(Instant),
    Done,
}

#[derive(Debug)]
pub(super) struct WelcomeMotion {
    enabled: bool,
    intro: Intro,
    rows: [Highlight; ROWS],
    interval: Duration,
    deadline: Option<Instant>,
}

impl WelcomeMotion {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            intro: Intro::Pending,
            rows: [Highlight::default(); ROWS],
            interval: Duration::from_nanos(16_666_667),
            deadline: None,
        }
    }

    #[cfg(feature = "agents")]
    pub(super) fn settings(&self) -> (bool, Duration) {
        (self.enabled, self.interval)
    }

    pub(super) fn set_frame_interval(&mut self, interval: Duration) {
        self.interval = interval.clamp(Duration::from_millis(4), Duration::from_millis(33));
    }

    pub(super) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.cancel();
        }
    }

    pub(super) fn cancel(&mut self) {
        self.deadline = None;
        if !matches!(self.intro, Intro::Pending) {
            self.intro = Intro::Done;
        }
        for row in &mut self.rows {
            row.started = None;
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// O carregamento inicial do atlas e do pipeline pode durar mais que a animação.
    /// O relógio só começa depois que a primeira imagem chega à superfície.
    pub(super) fn presented(&mut self, now: Instant) {
        if matches!(self.intro, Intro::FirstFrame) {
            self.intro = Intro::Playing(now);
            self.deadline = Some(now + self.interval);
        }
    }

    pub(super) fn sample(
        &mut self,
        frame: &RenderFrame,
        now: Instant,
    ) -> Option<(f32, [f32; ROWS])> {
        let Some(welcome) = &frame.welcome else {
            if !matches!(self.intro, Intro::Pending) || self.deadline.is_some() {
                self.intro = Intro::Pending;
                self.rows.fill(Highlight::default());
                self.deadline = None;
            }
            return None;
        };
        let trust = frame.overlays.iter().any(|overlay| {
            matches!(overlay, OverlayFrame::Menu(menu) if menu.menu == MenuId::WorkspaceTrust)
        });
        let mut hovered = [false; ROWS];
        if frame.overlays.is_empty() {
            let (actions, recents) = hovered.split_at_mut(WELCOME_ACTION_COUNT);
            for (item, row) in actions.iter_mut().zip(&welcome.actions) {
                *item = row.control.hovered;
            }
            for (item, row) in recents.iter_mut().zip(&welcome.recents) {
                *item = row.control.hovered;
            }
        }
        Some(self.advance(now, trust, hovered))
    }

    fn advance(&mut self, now: Instant, trust: bool, hovered: [bool; ROWS]) -> (f32, [f32; ROWS]) {
        self.deadline = None;
        if !self.enabled {
            self.intro = Intro::Done;
        } else if trust {
            self.cancel();
        }
        let reveal = match self.intro {
            Intro::Pending if trust => 0.0,
            Intro::Pending | Intro::FirstFrame => {
                self.intro = Intro::FirstFrame;
                0.0
            }
            Intro::Playing(start) if now < start + INTRO => {
                self.deadline = Some((now + self.interval).min(start + INTRO));
                now.saturating_duration_since(start).as_secs_f32() / INTRO.as_secs_f32()
            }
            Intro::Playing(_) | Intro::Done => {
                self.intro = Intro::Done;
                1.0
            }
        };

        let mut values = [0.0; ROWS];
        for (i, row) in self.rows.iter_mut().enumerate() {
            values[i] = row.sample(now, hovered[i], self.enabled && !trust);
            if let Some(start) = row.started {
                let next = (now + self.interval).min(start + HOVER);
                self.deadline = Some(self.deadline.map_or(next, |due| due.min(next)));
            }
        }
        (reveal, values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: [bool; ROWS] = [false; ROWS];

    #[test]
    fn intro_waits_for_trust_and_first_present_then_stops_without_replaying() {
        let mut motion = WelcomeMotion::new(true);
        let now = Instant::now();
        assert_eq!(motion.advance(now, true, IDLE).0, 0.0);
        motion.presented(now);
        assert_eq!(motion.next_deadline(), None);
        assert_eq!(motion.advance(now, false, IDLE).0, 0.0);
        let start = now + Duration::from_secs(1);
        motion.presented(start);
        assert_eq!(motion.next_deadline(), Some(start + motion.interval));
        assert_eq!(motion.advance(start + INTRO / 2, false, IDLE).0, 0.5);
        assert_eq!(motion.advance(start + INTRO, false, IDLE).0, 1.0);
        assert_eq!(motion.next_deadline(), None);
        assert_eq!(motion.advance(start + INTRO, true, IDLE).0, 1.0);
        assert_eq!(motion.advance(start + INTRO, false, IDLE).0, 1.0);
        assert_eq!(motion.next_deadline(), None);
    }

    #[test]
    fn hover_reverses_continuously_and_each_row_finishes_independently() {
        let mut motion = WelcomeMotion::new(true);
        let start = Instant::now();
        motion.advance(start, false, IDLE);
        motion.presented(start);
        let now = start + INTRO;
        let mut first = IDLE;
        first[0] = true;
        let mut last = IDLE;
        last[ROWS - 1] = true;
        assert_eq!(motion.advance(now, false, first).1[0], 0.0);
        let swap = now + HOVER / 2;
        let halfway = motion.advance(swap, false, first).1;
        assert_eq!(halfway[0], 0.875);
        assert_eq!(motion.advance(swap, false, last).1, halfway);
        let fading = motion.advance(swap + HOVER / 2, false, last).1;
        assert!(fading[0] > 0.0 && fading[0] < halfway[0]);
        assert_eq!(fading[ROWS - 1], 0.875);
        let done = motion.advance(swap + HOVER, false, last).1;
        assert_eq!(done[0], 0.0);
        assert_eq!(done[ROWS - 1], 1.0);
        assert_eq!(motion.next_deadline(), None);
    }

    #[test]
    fn recent_slots_follow_the_three_action_slots_even_on_a_short_list() {
        use koda_core::{ChromeControlFrame, WelcomeActionFrame, WelcomeFrame, WelcomeRecentFrame};

        let hovered = ChromeControlFrame {
            hovered: true,
            enabled: true,
            ..ChromeControlFrame::EMPTY
        };
        let frame = RenderFrame {
            welcome: Some(WelcomeFrame {
                actions: vec![WelcomeActionFrame {
                    control: hovered,
                    label: "Open",
                    shortcut: Default::default(),
                }],
                recents: vec![WelcomeRecentFrame {
                    control: hovered,
                    name: Default::default(),
                    path: Default::default(),
                }],
                ..WelcomeFrame::default()
            }),
            ..RenderFrame::default()
        };
        let mut motion = WelcomeMotion::new(false);
        assert_eq!(
            motion.sample(&frame, Instant::now()),
            Some((1.0, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0]))
        );
        assert_eq!(motion.next_deadline(), None);
    }

    #[test]
    fn occlusion_and_leaving_the_welcome_screen_drop_scheduled_ticks() {
        let mut motion = WelcomeMotion::new(true);
        let now = Instant::now();
        motion.advance(now, false, IDLE);
        motion.presented(now);
        motion.cancel();
        assert_eq!(motion.next_deadline(), None);
        assert_eq!(motion.advance(now, false, IDLE).0, 1.0);
        motion.advance(now, false, [true; ROWS]);
        assert!(motion.next_deadline().is_some());
        assert!(motion.sample(&RenderFrame::default(), now).is_none());
        assert_eq!(motion.next_deadline(), None);
    }

    #[test]
    fn reduced_motion_snaps_to_final_values_without_waking_the_loop() {
        let mut motion = WelcomeMotion::new(true);
        let now = Instant::now();
        motion.advance(now, false, IDLE);
        motion.presented(now);
        motion.set_enabled(false);
        assert_eq!(motion.advance(now, false, [true; ROWS]), (1.0, [1.0; ROWS]));
        assert_eq!(motion.advance(now, true, IDLE), (1.0, [0.0; ROWS]));
        motion.set_enabled(true);
        assert_eq!(motion.advance(now, false, IDLE).0, 1.0);
        assert_eq!(motion.next_deadline(), None);
    }
}
