//! Question that rises from behind the composer and waits for an explicit answer.
use super::*;

const TEXT_LINE: f32 = 20.;
const BUTTON_H: f32 = 42.;
/// Part that stays behind the composer.
const TUCKED: f32 = 20.;
/// How much narrower than the composer it is, on each side.
const INSET: f32 = 12.;

#[derive(Default)]
pub(super) struct GateBox {
    title: Vec<Range<usize>>,
    detail: Vec<Range<usize>>,
    /// Height above the composer once it is fully open.
    pub(super) visible: f32,
}

impl Paint<'_> {
    pub(super) fn measure_gate(&mut self, v: &View, w: f32) -> GateBox {
        if !v.approval && v.gate_shown() <= 0. {
            return GateBox::default();
        }
        let w = w - INSET * 2.;
        let title = self.wrap(&v.gate.title, BOLD, BODY, w - 32.);
        let detail = if v.gate.detail.is_empty() {
            Vec::new()
        } else {
            self.wrap(&v.gate.detail, REGULAR, BODY, w - 32.)
        };
        let lines = (title.len() + detail.len()) as f32;
        GateBox {
            title,
            detail,
            visible: 14. + lines * TEXT_LINE + 12. + BUTTON_H + 12.,
        }
    }

    pub(super) fn recycle_gate(&mut self, gate: GateBox) {
        self.recycle(gate.title);
        self.recycle(gate.detail);
    }

    pub(super) fn gate(&mut self, v: &View, gate: &GateBox, comp: [f32; 4]) {
        let shown = v.gate_shown();
        if gate.visible <= 0. || shown <= 0. {
            return;
        }
        let bar = self.bar;
        let [x, comp_y, w, _] = comp;
        let (x, w) = (x + INSET, w - INSET * 2.);
        let y = comp_y - gate.visible * shown;
        let surface = self.tint(bar.accent, 26);
        let r = self.rect(x, y, w, comp_y - y + TUCKED);
        self.card(r, surface, bar.accent, 18.);
        // Nothing but the surface may show over the composer while it rises.
        self.clip = Some(self.rect(x, y, w, comp_y - y));
        let mut top = y + 14.;
        for row in &gate.title {
            let r = self.rect(x + 16., top, w - 32., TEXT_LINE);
            self.label(r, &v.gate.title[row.clone()], bar.fg, true);
            top += TEXT_LINE;
        }
        let soft = self.tint_on(bar.fg, 200, surface);
        for row in &gate.detail {
            let r = self.rect(x + 16., top, w - 32., TEXT_LINE);
            self.label(r, &v.gate.detail[row.clone()], soft, false);
            top += TEXT_LINE;
        }
        top += 12.;
        let mut right = x + w - 12.;
        for (action, title, main) in [
            (Action::Accept, tr(v.gate.yes), true),
            (Action::Reject, tr(v.gate.no), false),
        ] {
            let bw = self.text_w(title, BOLD) + 32.;
            let r = self.rect(right - bw, top, bw, BUTTON_H);
            let hovered = v.approval && self.hover == Some(action);
            let fill = match (main, hovered) {
                (true, false) => Some(bar.accent),
                (true, true) => Some(bar.fg),
                (false, true) => Some(self.tint_on(bar.fg, 26, surface)),
                (false, false) => None,
            };
            if let Some(fill) = fill {
                self.fill(r, fill, 12.);
            }
            if v.approval {
                self.press(r, action);
            }
            let ink = match fill {
                Some(fill) if main => contrast_on(fill),
                _ => bar.fg,
            };
            self.label_center(r, title, ink, true);
            right -= bw + 8.;
        }
        self.clip = None;
    }
}
