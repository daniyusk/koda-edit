//! Message box: attachments, draft and the row of controls below it.
use super::draft::{CHIPS_H, Draft};
use super::*;

const TOOL: f32 = 40.;
const SEND: f32 = 42.;

impl Paint<'_> {
    pub(super) fn composer(&mut self, v: &mut View, draft: &Draft, area: [f32; 4]) {
        let [x, y, w, h] = area;
        let r = self.rect(x, y, w, h);
        let border = if is_resizing(v, ResizeAxis::Composer) {
            self.bar.accent
        } else if v.focused {
            self.tint(self.bar.fg, 112)
        } else {
            self.tones.edge
        };
        self.card(r, self.tones.surface, border, 18.);
        self.press(r, Action::Input);
        let mut top = y + 9.;
        if draft.chips {
            self.attachments(v, x, top + 6., w);
            top += CHIPS_H;
        }
        let controls = y + h - 9. - SEND;
        let text = [x + 21., top + 10., w - 42., controls - 8. - top - 10.];
        self.draft_text(v, &draft.rows, text);
        self.controls(v, x + 9., controls, w - 18.);
    }

    fn attachments(&mut self, v: &View, x: f32, y: f32, w: f32) {
        let bar = self.bar;
        let surface = self.tones.surface;
        let mut cx = x + 15.;
        let offered = v.offered_file();
        let count = v.attachments.len() + usize::from(offered.is_some());
        let each = ((w - 30.) / count.max(1) as f32 - 6.).clamp(56., 220.);
        for (i, name) in v.attachments.iter().enumerate() {
            let cw = (self.text_w(name, REGULAR) + 44.).min(each);
            let chip = self.rect(cx, y, cw, 34.);
            let hovered = self.hover == Some(Action::Remove(i));
            self.fill(chip, self.tones.line, 10.);
            let r = self.rect(cx + 10., y, cw - 42., 34.);
            self.small(r, name, bar.fg, Align::Left);
            if hovered {
                let r = self.rect(cx + cw - 30., y + 5., 24., 24.);
                self.fill(r, self.tint_on(bar.fg, 40, surface), 7.);
            }
            self.symbol(
                IconId::Close,
                self.rect(cx + cw - 24., y + 11., 12., 12.),
                if hovered { bar.fg } else { bar.dim_fg },
            );
            self.press(chip, Action::Remove(i));
            cx += cw + 6.;
        }
        // The file being read. Outlined, because it is only sent after a click.
        if let Some(path) = offered {
            let name = path.rsplit('/').next().unwrap_or(path);
            let cw = (self.text_w(name, REGULAR) * SMALL / BODY + 42.).min(each);
            let chip = self.rect(cx, y, cw, 34.);
            let hovered = self.hover == Some(Action::AttachOpen);
            let fill = if hovered { self.tones.line } else { surface };
            self.card(chip, fill, self.tones.edge, 10.);
            let ink = if hovered {
                bar.fg
            } else {
                self.tint_on(bar.fg, 180, surface)
            };
            self.symbol(IconId::Plus, self.rect(cx + 10., y + 11., 12., 12.), ink);
            let r = self.rect(cx + 28., y, cw - 38., 34.);
            self.small(r, name, ink, Align::Left);
            self.press(chip, Action::AttachOpen);
        }
    }

    fn controls(&mut self, v: &View, x: f32, y: f32, w: f32) {
        let surface = self.tones.surface;
        let send_x = x + w - SEND;
        self.send(v, send_x, y);
        let y = y + (SEND - TOOL) * 0.5;

        let mut left = x;
        if v.trusted && !v.busy {
            let r = self.rect(left, y, TOOL, TOOL);
            self.icon_button(r, Action::Attach, IconId::Plus, surface);
            left += TOOL + 4.;
        }
        let mode = tr(MODES[v.mode]);
        let mode_w = self.text_w(mode, REGULAR) + 38.;
        let r = self.rect(left, y, mode_w, TOOL);
        self.menu_button(r, Action::Mode, mode, v.picker, None);
        left += mode_w + 4.;

        let name = match v.model() {
            Some(_) if v.auto => tr("Automatic"),
            Some(m) => m.title.as_str(),
            None => tr("Choose a model"),
        };
        let warn = !v.busy_storage && v.model().is_none_or(|m| !m.ready);
        let dot = if warn { 14. } else { 0. };
        let model_w = (self.text_w(name, REGULAR) + 38. + dot).min(send_x - 4. - left);
        if model_w >= 70. {
            let r = self.rect(send_x - 4. - model_w, y, model_w, TOOL);
            let dot = warn.then_some(self.bar.warning_fg);
            self.menu_button(r, Action::Models, name, v.manager, dot);
        }
    }

    /// Quiet text button that opens a menu.
    fn menu_button(&mut self, r: Rect, a: Action, text: &str, open: bool, dot: Option<Rgba8>) {
        let bar = self.bar;
        let hovered = self.hover == Some(a) || open;
        if hovered {
            self.fill(r, self.tint_on(bar.fg, 24, self.tones.surface), 12.);
        }
        self.press(r, a);
        let c = if hovered {
            bar.fg
        } else {
            self.tint_on(bar.fg, 200, self.tones.surface)
        };
        let s = self.s;
        let mut x = r.x + 11. * s;
        if let Some(dot) = dot {
            let y = (r.y + r.height * 0.5 - 3. * s).round();
            self.fill(Rect::new(x, y, 6. * s, 6. * s), dot, 3.);
            x += 14. * s;
        }
        let end = r.right() - 24. * s;
        self.label(Rect::new(x, r.y, end - x, r.height), text, c, false);
        let side = 11. * s;
        let y = r.y + (r.height - side) * 0.5;
        let r = Rect::new(r.right() - 21. * s, y, side, side);
        self.symbol(IconId::ChevronDown, r, c);
    }

    fn send(&mut self, v: &View, x: f32, y: f32) {
        let bar = self.bar;
        let r = self.rect(x, y, SEND, SEND);
        if v.busy {
            let hovered = self.hover == Some(Action::Stop);
            let fill = if hovered { bar.accent } else { bar.fg };
            self.fill(r, fill, 14.);
            let inner = self.rect(x + 14.5, y + 14.5, 13., 13.);
            self.fill(inner, contrast_on(fill), 3.);
            self.press(r, Action::Stop);
            return;
        }
        let ready = !v.draft.trim().is_empty();
        let hovered = self.hover == Some(Action::Send);
        let (fill, ink) = match (ready, hovered) {
            (true, false) => (bar.accent, contrast_on(bar.accent)),
            (true, true) => (bar.fg, contrast_on(bar.fg)),
            (false, _) => (self.tones.line, self.tones.faint),
        };
        self.fill(r, fill, 14.);
        self.symbol(IconId::ArrowUp, self.rect(x + 12., y + 12., 18., 18.), ink);
        self.press(r, Action::Send);
    }
}
