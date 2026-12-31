//! Placement of the header, conversation, composer and menus for the available size.
use super::*;
use koda_core::i18n::tr_static;

pub(super) const HEADER_H: f32 = 44.;
/// Size of the icon buttons in the header.
const TOOL: f32 = 32.;

/// Where the conversation changes from one arrangement to the other. It is invisible there, so
/// the text is wrapped again only once per trip and never while someone reads it.
const SWAP: f32 = 0.4;
/// The starting points of Agents arrive after the composer has left their place.
const IDEAS: f32 = 0.7;

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Horizontal placement of everything, resolved before anything is painted.
pub(super) struct Columns {
    /// The sessions take their own room instead of covering the panel.
    pub(super) beside: bool,
    /// Visible width of the sessions.
    pub(super) shown: f32,
    /// The arrangement of the copilot is on screen, not the one of the Agents tab.
    copilot: bool,
    /// Column of the conversation and the composer at each end of the way.
    full: (f32, f32),
    side: (f32, f32),
}

impl Columns {
    /// `whole` and `side` are the widths of the Agents tab and of the copilot, `w` the current one.
    pub(super) fn new(v: &View, whole: f32, side: Option<f32>, w: f32) -> Self {
        let t = side.map_or(1., |_| v.full_shown());
        let shown = v.sidebar_shown().min(w * 0.9);
        // On the way back the sessions leave with the edge, not as a drawer over the panel.
        let beside = !v.compact || (side.is_some() && t > 0.);
        let sessions = match (beside, t > 0. && t < 1.) {
            (true, true) if whole < 680. || v.sidebar_hidden => 0.,
            (true, true) => v.effective_sidebar_width(),
            (true, false) => shown.round(),
            (false, _) => 0.,
        };
        Self {
            beside,
            shown,
            copilot: t < SWAP,
            full: column(sessions, whole.max(w) - sessions),
            side: column(0., side.unwrap_or(w)),
        }
    }

    /// Width of the lines of the conversation. It only changes where the text is invisible.
    pub(super) fn feed_width(&self) -> f32 {
        (if self.copilot {
            self.side.1
        } else {
            self.full.1
        }) - 12.
    }
}

/// Column of the conversation and the composer inside `w`, after `x`.
fn column(x: f32, w: f32) -> (f32, f32) {
    let col = (w - if w < 520. { 24. } else { 64. }).clamp(1., 760.);
    (x + ((w - col) * 0.5).floor(), col)
}

impl Paint<'_> {
    pub(super) fn draw(&mut self, v: &View) {
        self.fill(self.rect(0., 0., self.w, self.h), self.bg, 0.);
        // 0 for the copilot beside the code, 1 for the Agents tab.
        let t = self.side.map_or(1., |_| v.full_shown());
        let travelling = t > 0. && t < 1.;
        if self.w < 280. || self.h < 260. {
            self.too_small();
            return;
        }

        let columns = Columns::new(v, self.whole, self.side, self.w);
        let Columns {
            beside,
            shown,
            copilot,
            full,
            side,
        } = columns;
        let main_x = if beside { shown.round() } else { 0. };
        let main_w = self.w - main_x;
        let empty = v.entries.is_empty();
        // The composer is the object that travels. Everything else follows it.
        let (col_x, col_w) = (
            mix(side.0, full.0, t).round(),
            mix(side.1, full.1, t).round(),
        );
        let fade = if copilot {
            1. - t / SWAP
        } else {
            (t - SWAP) / (1. - SWAP)
        };

        // The composer decides where everything else goes.
        let note = self.footnote(v);
        let bottom = self.h - if note.is_some() { 34. } else { 12. };
        let max_h = (self.h * 0.46).clamp(COMPOSER_MIN, 320.);
        let (draft, comp_h) = self.measure_draft(v, col_w, max_h);
        let docked_y = bottom - comp_h;
        let start = self.measure_start(v, full.1, comp_h, bottom);
        let agents_y = mix(start.y, docked_y, v.composer_docked());
        let comp_y = mix(docked_y, agents_y, t).round();
        let comp = [col_x, comp_y, col_w, comp_h];

        let menus = self.reserve_menus(v, comp);
        let drawer = !beside && shown > 2.;
        if drawer {
            let r = self.rect(0., 0., v.drawer_width, self.h);
            self.scene.overlay_occluders.push(r);
            self.occlude = true;
        }

        if beside && shown > 0. {
            self.out.sidebar_rect = self.rect(0., 0., shown, self.h);
            let w = v.effective_sidebar_width().max(shown);
            self.sidebar(v, shown, w);
        }
        let gate = self.measure_gate(v, col_w);
        self.fade = fade;
        if empty && copilot {
            self.welcome(v, [col_x, side.1], comp_y);
        } else if empty {
            let ideas = if travelling {
                ((t - IDEAS) / (1. - IDEAS)).max(0.)
            } else {
                1.
            };
            self.start(v, &start, comp, ideas);
        } else {
            let end = comp_y - gate.visible * v.gate_shown() - 10.;
            self.feed(v, col_x + 6., columns.feed_width(), HEADER_H, end);
            // Cards cut by the edges of the conversation end below these surfaces.
            self.fade = 1.;
            self.fill(self.rect(main_x, 0., main_w, HEADER_H), self.bg, 0.);
            self.fill(self.rect(main_x, end, main_w, self.h - end), self.bg, 0.);
        }
        self.fade = 1.;
        self.header(v, main_x, main_w, if copilot { 0. } else { fade });
        if let Some(text) = note {
            let r = self.rect(col_x, bottom + 6., col_w, 20.);
            self.small(r, text, self.tones.faint, Align::Center);
        }
        self.gate(v, &gate, comp);
        self.composer(v, &draft, comp);
        self.handles(v, if beside { shown } else { 0. }, comp);
        self.paint_menus(v, menus, comp);
        if drawer {
            self.drawer(v, shown);
        }
        self.recycle_draft(draft);
        self.recycle_start(start);
        self.recycle_gate(gate);
    }

    fn too_small(&mut self) {
        self.out.clear_sidebar_overlay = true;
        let title = tr("Editor");
        let w = self.text_w(title, REGULAR) + 24.;
        self.text_button(self.rect(8., 8., w, 30.), Action::Back, title, self.bg);
        let r = self.rect(20., 48., self.w - 32., 24.);
        let text = tr("Enlarge this window to use Agents");
        self.label(r, text, self.bar.dim_fg, false);
    }

    /// Fades in place, because sliding from the left would cross the code.
    fn drawer(&mut self, v: &View, shown: f32) {
        let w = v.drawer_width;
        let open = (shown / w).min(1.);
        let shadow = with_alpha(Rgba8::rgb(0, 0, 0), (open * 120.) as u8);
        self.fill(self.rect(0., 0., self.w, self.h), shadow, 0.);
        self.out.sidebar_rect = self.rect(0., 0., w, self.h);
        self.fade = open;
        self.sidebar(v, w, w);
        self.fade = 1.;
    }

    fn handles(&mut self, v: &View, shown: f32, comp: [f32; 4]) {
        let menu = v.manager || v.picker;
        let edge = |p: &Self, axis, rest| {
            if v.active_drag.is_some_and(|d| d.axis == axis) {
                (p.bar.accent, 2.)
            } else if is_resizing(v, axis) {
                (p.tint(p.bar.fg, 110), 2.)
            } else {
                (rest, 1.)
            }
        };
        let (c, w) = edge(self, ResizeAxis::Dock, self.tones.line);
        if !v.covers || (self.side.is_some() && v.is_travelling()) {
            self.fill(self.rect(0., 0., w, self.h), c, 0.);
        }
        let docked_sidebar = !v.compact && (shown > 0. || v.active_drag.is_some());
        if docked_sidebar {
            let (c, w) = edge(self, ResizeAxis::Sidebar, self.tones.line);
            self.fill(self.rect(shown - w, 0., w, self.h), c, 0.);
        }
        if menu {
            return;
        }
        if !v.covers {
            let r = self.rect(-4., 0., 9., self.h);
            self.out.resize_zones.push((r, ResizeAxis::Dock));
        }
        if docked_sidebar && (!v.sidebar_hidden || v.active_drag.is_some()) {
            let r = self.rect(shown - 5., 0., 10., self.h);
            self.out.resize_zones.push((r, ResizeAxis::Sidebar));
        }
        if self.h >= 450. && !v.approval {
            let [x, y, w, _] = comp;
            let r = self.rect(x + 18., y - 4., w - 36., 8.);
            self.out.resize_zones.push((r, ResizeAxis::Composer));
        }
    }

    /// Only what changes how the message is handled. Nothing is shown for a local model.
    fn footnote(&self, v: &View) -> Option<&'static str> {
        let text = if !v.trusted {
            "Restricted workspace. Tools and attachments are off"
        } else if !v.local && v.selected.is_some() {
            "Your message and attachments are sent to the cloud provider"
        } else {
            return None;
        };
        (self.h >= 420.).then(|| tr_static(text))
    }

    /// The two tabs of the same conversation. The highlight moves with the panel.
    fn tabs(&mut self, v: &View, x: f32, y: f32) -> f32 {
        const PAD: f32 = 12.;
        let t = v.full_shown();
        let titles = [tr("Side chat"), tr("Agents")];
        let w = titles.map(|s| (self.text_w(s, REGULAR) * SMALL / BODY).ceil() + PAD * 2.);
        let total = w[0] + w[1] + 4.;
        let track = self.tones.card;
        self.fill(self.rect(x, y, total, TOOL), track, 10.);
        let pill = [x + 2. + w[0] * t, mix(w[0], w[1], t)];
        let c = self.tint_on(self.bar.fg, 30, track);
        self.fill(self.rect(pill[0], y + 2., pill[1], TOOL - 4.), c, 8.);
        let mut at = x + 2.;
        for (i, title) in titles.into_iter().enumerate() {
            let action = Action::Expand(i == 1);
            let near = if i == 1 { t } else { 1. - t };
            let ink = if self.hover == Some(action) {
                255
            } else {
                mix(165., 255., near) as u8
            };
            let r = self.rect(at, y, w[i], TOOL);
            self.press(r, action);
            let ink = self.tint_on(self.bar.fg, ink, track);
            self.small(r, title, ink, Align::Center);
            at += w[i];
        }
        total
    }

    /// `detail` is the opacity of what only the Agents tab shows.
    fn header(&mut self, v: &View, x: f32, w: f32, detail: f32) {
        let bar = self.bar;
        let y = (HEADER_H - TOOL) * 0.5;
        let mut right = x + w - 6.;
        let history = v.compact || v.sidebar_hidden;
        let tools = [
            Some((Action::Back, IconId::Close)),
            history.then_some((Action::ToggleSidebar, IconId::History)),
            (history && !v.entries.is_empty() && !v.busy).then_some((Action::New, IconId::Plus)),
        ];
        for (action, icon) in tools.into_iter().flatten() {
            right -= TOOL;
            self.icon_button(self.rect(right, y, TOOL, TOOL), action, icon, self.bg);
        }
        let mut left = x + 12.;
        // Without room beside the code there is only one place for the panel.
        if self.side.is_some() {
            left += self.tabs(v, left, y) + 14.;
        }
        if detail <= 0. {
            return;
        }
        self.fade = detail;
        if w >= 620. && !v.entries.is_empty() && !v.stats.is_empty() {
            let c = if v.usage > 0.9 {
                bar.warning_fg
            } else {
                self.tones.faint
            };
            let r = self.rect(right - 220., y, 208., TOOL);
            self.small(r, &v.stats, c, Align::Right);
            right -= 220.;
        }
        let title = v
            .sessions
            .iter()
            .find(|s| s.active && !v.compact && !v.entries.is_empty())
            .map(|s| s.title.as_str())
            .or(self.side.is_none().then_some("Agents"));
        if let Some(title) = title {
            let r = self.rect(left, y, right - left - 10., TOOL);
            self.small(r, tr(title), bar.dim_fg, Align::Left);
        }
        self.fade = 1.;
    }
}
