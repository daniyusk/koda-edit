//! Placement of the header, conversation, composer and menus for the available size.
use super::*;

/// Room for the greeting above the composer and the examples below it.
const GREETING_H: f32 = 58.;
const EXAMPLES_H: f32 = 48.;

/// Message attached to the top of the composer.
enum Strip {
    None,
    Approval,
    Notice,
    Undo,
    Activity,
}

impl Paint<'_> {
    pub(super) fn draw(&mut self, v: &View) {
        let bar = self.bar;
        let compact = v.compact;
        *self.popup_rect = Rect::default();
        *self.sidebar_rect = Rect::default();
        if self.w < 300. || self.h < 340. {
            *self.clear_sidebar_overlay = true;
            let title = tr("Editor");
            let w = self.text_w(title, REGULAR) + 24.;
            self.text_button(
                self.rect(8., 8., w, 30.),
                Action::Back,
                title,
                self.bg,
                false,
            );
            self.label(
                self.rect(20., 48., self.w - 32., 24.),
                tr("Enlarge this window to use Agents"),
                bar.dim_fg,
                false,
            );
            return;
        }

        let shown = v
            .sidebar_shown()
            .min(self.w * if compact { 0.9 } else { 0.5 });
        let main_x = if compact { 0. } else { shown.round() };
        let main_w = self.w - main_x;
        let pad = if main_w < 520. { 14. } else { 32. };
        let col_w = (main_w - pad * 2.).clamp(1., 760.);
        let col_x = main_x + ((main_w - col_w) * 0.5).floor();

        // The composer decides where everything else goes.
        let note = self.footnote(v);
        let bottom = self.h - if note.is_some() { 30. } else { 16. };
        let max_h = (self.h * 0.46).clamp(100., 320.);
        let (draft, comp_h) = self.measure_draft(v, col_w, max_h);
        let docked_y = bottom - comp_h;
        let spare = docked_y - HEADER_H - GREETING_H - EXAMPLES_H;
        let free_y = (HEADER_H + GREETING_H + spare * 0.42).min(docked_y);
        let comp_y = (free_y + (docked_y - free_y) * v.composer_docked()).round();
        let comp = [col_x, comp_y, col_w, comp_h];

        let mentions = (!v.suggestions.is_empty()).then(|| self.mentions_area(v, comp));
        let modes = (v.modes_shown() > 0.).then(|| self.modes_area(comp));
        let models = (v.models_shown() > 0.).then(|| self.models_area(v, comp));
        for area in [mentions, modes, models].into_iter().flatten() {
            let [x, y, w, h] = area;
            let r = self.rect(x, y, w, h);
            self.scene.overlay_occluders.push(r);
            self.occlude = true;
        }
        if compact && shown > 0. {
            let r = self.rect(0., 0., shown, self.h);
            self.scene.overlay_occluders.push(r);
            self.occlude = true;
        }

        if !compact && shown > 0. {
            *self.sidebar_rect = self.rect(0., 0., shown, self.h);
            let w = v.effective_sidebar_width().max(shown);
            self.sidebar(v, shown, w);
        }
        self.header(v, main_x, main_w);
        if v.entries.is_empty() {
            self.greeting(v, comp, free_y - HEADER_H >= GREETING_H);
        } else {
            let strip = self.strip(v, comp);
            self.feed(v, col_x, col_w, HEADER_H + 14., comp_y - strip - 12.);
        }
        if let Some(text) = note {
            self.label_center(
                self.rect(col_x, bottom + 5., col_w, 20.),
                text,
                self.tones.faint,
                false,
            );
        }
        self.composer(v, &draft, comp);
        self.recycle_draft(draft);
        self.handles(v, shown, comp);

        self.occlude = false;
        if let Some(area) = mentions {
            self.mentions_menu(v, area);
        }
        if let Some(area) = modes {
            self.enter(v.modes_shown(), area, comp);
            self.modes_menu(v, area);
        }
        if let Some(area) = models {
            self.enter(v.models_shown(), area, comp);
            *self.popup_rect = self.rect(area[0], area[1], area[2], area[3]);
            self.models_menu(v, area);
        }
        self.enter(1., comp, comp);

        if compact && shown > 0. {
            let open = (shown / v.drawer_width).min(1.);
            self.fill(
                self.rect(shown, 0., self.w - shown, self.h),
                with_alpha(Rgba8::rgb(0, 0, 0), (open * 120.) as u8),
                0.,
            );
            *self.sidebar_rect = self.rect(0., 0., shown, self.h);
            let w = v.drawer_width;
            self.sidebar(v, shown, w);
        }
    }

    /// Menus grow out of the composer edge they are attached to.
    fn enter(&mut self, progress: f32, area: [f32; 4], comp: [f32; 4]) {
        self.fade = progress;
        let away = if area[1] < comp[1] { 6. } else { -6. };
        self.dy = (1. - progress) * away;
    }

    fn handles(&mut self, v: &View, shown: f32, comp: [f32; 4]) {
        let menu = v.manager || v.picker;
        if !v.compact && (shown > 0. || v.active_drag.is_some()) {
            let dragging = v.active_drag.is_some_and(|d| d.axis == ResizeAxis::Sidebar);
            let (c, w) = if dragging {
                (self.bar.accent, 2.)
            } else if is_resizing(v, ResizeAxis::Sidebar) {
                (self.tint(self.bar.fg, 110), 2.)
            } else {
                (self.bar.border_color, 1.)
            };
            self.fill(self.rect(shown - w, 0., w, self.h), c, 0.);
            if !menu && (!v.sidebar_hidden || dragging) {
                self.resize_zones
                    .push((self.rect(shown - 5., 0., 10., self.h), ResizeAxis::Sidebar));
            }
        }
        if !menu && self.h >= 450. {
            let [x, y, w, _] = comp;
            self.resize_zones.push((
                self.rect(x + 14., y - 4., w - 28., 8.),
                ResizeAxis::Composer,
            ));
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
        (self.h >= 420.).then(|| koda_core::i18n::tr_static(text))
    }

    fn header(&mut self, v: &View, x: f32, w: f32) {
        let bar = self.bar;
        let mut left = x + 10.;
        if v.compact || v.sidebar_hidden {
            for (action, icon) in [
                (Action::ToggleSidebar, IconId::PanelLeft),
                (Action::New, IconId::Pencil),
            ] {
                self.icon_button(self.rect(left, 8., 30., 30.), action, icon, self.bg);
                left += 32.;
            }
        }
        left += 10.;

        let back = tr("Back to editor");
        let mut right = x + w - 10.;
        if w < 420. {
            self.icon_button(
                self.rect(right - 30., 8., 30., 30.),
                Action::Back,
                IconId::Close,
                self.bg,
            );
            right -= 38.;
        } else {
            let bw = self.text_w(back, REGULAR) + 24.;
            self.text_button(
                self.rect(right - bw, 8., bw, 30.),
                Action::Back,
                back,
                self.bg,
                false,
            );
            right -= bw + 10.;
        }
        if v.entries.is_empty() {
            return;
        }
        if w >= 560. && !v.stats.is_empty() {
            let sw = self.text_w(&v.stats, REGULAR) + 2.;
            let c = if v.usage > 0.9 {
                bar.warning_fg
            } else {
                self.tones.faint
            };
            self.label(self.rect(right - sw, 8., sw, 30.), &v.stats, c, false);
            right -= sw + 16.;
        }
        let title = v
            .sessions
            .iter()
            .find(|s| s.active)
            .map_or("New session", |s| s.title.as_str());
        self.label(
            self.rect(left, 8., right - left, 30.),
            tr(title),
            bar.fg,
            false,
        );
    }

    fn greeting(&mut self, v: &View, comp: [f32; 4], room: bool) {
        let [x, y, w, h] = comp;
        if room {
            let mut title = core::mem::take(&mut self.scene.scratch_left);
            format_greeting_into(
                tr("What should we work on in {}?"),
                workspace_name(self.bar),
                &mut title,
            );
            self.heading(self.rect(x + 2., y - 54., w - 4., 34.), &title, 1.7);
            self.scene.scratch_left = title;
        }
        // The same place shows why a message could not be sent.
        let text = if v.notice.is_empty() || v.manager {
            v.activity.as_str()
        } else {
            v.notice.as_str()
        };
        let top = y + h + 12.;
        if !text.is_empty() {
            let c = if v.notice.is_empty() {
                self.bar.dim_fg
            } else {
                self.bar.warning_fg
            };
            self.label(self.rect(x + 6., top, w - 12., 28.), tr(text), c, false);
            return;
        }
        if top + 28. > self.h || !v.draft.is_empty() {
            return;
        }
        let mut left = x;
        for (i, title) in EXAMPLES.iter().enumerate() {
            let title = tr(title);
            let bw = self.text_w(title, REGULAR) + 24.;
            if left + bw > x + w {
                break;
            }
            let r = self.rect(left, top, bw, 28.);
            self.text_button(r, Action::Example(i), title, self.bg, false);
            left += bw + 4.;
        }
    }

    /// Draw what is attached to the composer and return the height it takes above it.
    fn strip(&mut self, v: &View, comp: [f32; 4]) -> f32 {
        let [x, y, w, _] = comp;
        let bar = self.bar;
        let kind = if v.approval {
            Strip::Approval
        } else if !v.notice.is_empty() && !v.manager {
            Strip::Notice
        } else if v.can_undo && !v.busy {
            Strip::Undo
        } else if !v.activity.is_empty() {
            Strip::Activity
        } else {
            Strip::None
        };
        let (x, w) = (x + 12., w - 24.);
        let row = y - 36.;
        match kind {
            Strip::None => return 0.,
            Strip::Activity => {
                self.label(
                    self.rect(x + 4., y - 32., w, 24.),
                    tr(&v.activity),
                    bar.dim_fg,
                    false,
                );
                return 30.;
            }
            _ => {}
        }
        // The lower part stays behind the composer.
        let surface = self.tint(bar.fg, 16);
        self.card(
            self.rect(x, y - 40., w, 56.),
            surface,
            self.tint(bar.fg, 34),
            12.,
        );
        let mut right = x + w - 6.;
        let mut button = |p: &mut Self, a, title: &str, main| {
            let bw = p.text_w(title, if main { BOLD } else { REGULAR }) + 24.;
            let r = p.rect(right - bw, row, bw, 28.);
            p.text_button(r, a, title, surface, main);
            right -= bw + 4.;
        };
        match kind {
            Strip::Approval => {
                let diff = v.entries.back().filter(|b| b.role == Role::Diff);
                let (yes, no) = if diff.is_some() {
                    ("Apply", "Discard")
                } else {
                    ("Allow", "Deny")
                };
                button(self, Action::Accept, tr(yes), true);
                button(self, Action::Reject, tr(no), false);
                let room = right - x - 20.;
                let r = self.rect(x + 14., row, room, 28.);
                if !v.notice.is_empty() {
                    self.label(r, tr(&v.notice), bar.warning_fg, false);
                } else if let Some(b) = diff {
                    let path = b.text.lines().next().unwrap_or_default();
                    self.label(r, path, bar.fg, false);
                } else {
                    self.label(r, tr("Review the request before continuing"), bar.fg, false);
                }
            }
            Strip::Undo => {
                button(self, Action::Revert, tr("Undo"), false);
                let r = self.rect(x + 14., row, right - x - 20., 28.);
                self.label(r, tr("Change applied"), bar.dim_fg, false);
            }
            _ => {
                self.symbol(
                    IconId::Warning,
                    self.rect(x + 13., row + 7., 14., 14.),
                    bar.warning_fg,
                );
                let r = self.rect(x + 35., row, w - 48., 28.);
                self.label(r, tr(&v.notice), bar.fg, false);
            }
        }
        40.
    }
}

/// Formata `template` substituindo `{}` por `workspace` dentro do buffer reutilizável `out`.
fn format_greeting_into(template: &str, workspace: &str, out: &mut String) {
    out.clear();
    if let Some((prefix, suffix)) = template.split_once("{}") {
        out.push_str(prefix);
        out.push_str(workspace);
        out.push_str(suffix);
    } else {
        out.push_str(template);
    }
}

#[cfg(test)]
mod tests {
    use super::format_greeting_into;

    #[test]
    fn format_greeting_into_reuses_buffer_without_heap_realloc() {
        let mut buf = String::with_capacity(128);
        let ptr = buf.as_ptr();
        let cap = buf.capacity();
        format_greeting_into("What should we work on in {}?", "koda-edit", &mut buf);
        assert_eq!(buf, "What should we work on in koda-edit?");
        assert_eq!(buf.as_ptr(), ptr);
        assert_eq!(buf.capacity(), cap);
    }
}
