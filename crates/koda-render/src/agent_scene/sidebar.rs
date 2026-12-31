//! Session list. Rows are plain text until hovered or active.
use super::*;

const ROW_H: f32 = 32.;
const STRIDE: f32 = 34.;
const LIST_TOP: f32 = 116.;

impl Paint<'_> {
    /// `shown` is the visible width. The content keeps its own width and slides with the edge.
    pub(super) fn sidebar(&mut self, v: &View, shown: f32, w: f32) {
        let bar = self.bar;
        let bg = bar.bg;
        self.fill(self.rect(0., 0., shown, self.h), bg, 0.);
        self.clip = Some(self.rect(0., 0., shown, self.h));
        self.dx = (shown - w).min(0.);

        self.icon_button(
            self.rect(8., 6., 32., 32.),
            Action::ToggleSidebar,
            IconId::PanelLeft,
            bg,
        );

        let new_r = self.rect(8., 50., w - 16., ROW_H);
        let new_hover = self.hover == Some(Action::New) && !v.busy;
        if new_hover {
            self.fill(new_r, self.tint_on(bar.fg, 16, bg), 8.);
        }
        let new_c = if v.busy { bar.dim_fg } else { bar.fg };
        if !v.busy {
            self.press(new_r, Action::New);
        }
        self.symbol(IconId::Pencil, self.rect(17., 58., 16., 16.), new_c);
        self.label(
            self.rect(40., 50., w - 110., ROW_H),
            tr("New session"),
            new_c,
            false,
        );
        if new_hover {
            let r = self.rect(w - 76., 50., 58., ROW_H);
            self.small(r, "Ctrl+N", bar.dim_fg, Align::Right);
        }

        let r = self.rect(18., 90., w - 36., 22.);
        self.small(r, workspace_name(bar), bar.dim_fg, Align::Left);

        let bottom = self.h - 10.;
        let visible = ((bottom - LIST_TOP) / STRIDE).floor().max(0.) as usize;
        let total = v.sessions.len();
        let sidebar_scroll = v.sidebar_scroll.min(total.saturating_sub(visible));
        self.out.clamped_sidebar_scroll = Some(sidebar_scroll);
        for (slot, item) in v
            .sessions
            .iter()
            .skip(sidebar_scroll)
            .take(visible)
            .enumerate()
        {
            let y = LIST_TOP + slot as f32 * STRIDE;
            let r = self.rect(8., y, w - 16., ROW_H);
            let hovered = self.hover == Some(Action::Session(item.id)) && !v.busy;
            if item.active || hovered {
                let alpha = if item.active { 24 } else { 14 };
                self.fill(r, self.tint_on(bar.fg, alpha, bg), 8.);
            }
            if !v.busy {
                self.press(r, Action::Session(item.id));
            }
            let running = item.active && v.busy;
            if running {
                let c = if v.approval {
                    bar.warning_fg
                } else {
                    bar.accent
                };
                self.fill(self.rect(w - 24., y + 12., 6., 6.), c, 3.);
            }
            self.label(
                self.rect(18., y, w - if running { 50. } else { 34. }, ROW_H),
                tr(&item.title),
                if item.active || hovered {
                    bar.fg
                } else {
                    self.tint_on(bar.fg, 190, bg)
                },
                false,
            );
        }
        if total > visible && visible > 0 {
            let track = bottom - LIST_TOP;
            let thumb = (track * visible as f32 / total as f32).max(20.);
            let y = LIST_TOP + (track - thumb) * sidebar_scroll as f32 / (total - visible) as f32;
            self.fill(
                self.rect(w - 5., y, 3., thumb),
                self.tint_on(bar.fg, 50, bg),
                1.5,
            );
        }

        self.dx = 0.;
        self.clip = None;
    }
}
