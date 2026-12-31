//! Menus anchored to the composer: modes, models and `@` suggestions.
use super::*;

const ROW: f32 = 44.;
/// Row with a second line that explains it.
const TALL: f32 = 54.;
const HEAD: f32 = 32.;
const FOOT: f32 = 48.;
const WIDTH: f32 = 330.;
const MAX_H: f32 = 330.;

/// One row of the model menu. Both sources share the list, so changing is a single click.
#[derive(Clone, Copy)]
enum Item {
    Head(bool),
    Automatic(bool),
    Model(usize),
}

fn items(v: &View) -> impl Iterator<Item = Item> + '_ {
    [true, false].into_iter().flat_map(move |local| {
        let any = v.models.iter().any(|m| m.local == local);
        any.then_some([Item::Head(local), Item::Automatic(local)])
            .into_iter()
            .flatten()
            .chain(
                v.models
                    .iter()
                    .enumerate()
                    .filter(move |(_, m)| m.local == local)
                    .map(|(i, _)| Item::Model(i)),
            )
    })
}

fn height(item: Item) -> f32 {
    if matches!(item, Item::Head(_)) {
        HEAD
    } else {
        TALL
    }
}

/// Areas of the menus on screen, in the order they are painted.
pub(super) struct Menus {
    mentions: Option<[f32; 4]>,
    modes: Option<[f32; 4]>,
    models: Option<[f32; 4]>,
}

impl Paint<'_> {
    /// Place a menu above the composer, or below it when there is more room there.
    fn anchor(&self, comp: [f32; 4], h: f32, right: bool) -> [f32; 4] {
        let [cx, cy, cw, ch] = comp;
        let above = cy - 8. - 10.;
        let below = self.h - (cy + ch) - 8. - 10.;
        let (y, h) = if h <= above || above >= below {
            let h = h.min(above.max(60.));
            (cy - 8. - h, h)
        } else {
            (cy + ch + 8., h.min(below))
        };
        let w = WIDTH.min(self.w - 16.);
        let left = if right { cx + 60. } else { cx };
        let x = left.min(cx + cw - w).max(8.);
        [x.round(), y.round(), w, h.round()]
    }

    /// Hide the text below the menus that are about to be painted.
    pub(super) fn reserve_menus(&mut self, v: &View, comp: [f32; 4]) -> Menus {
        let free = !self.blocked;
        let suggestions = 12. + v.suggestions.len() as f32 * ROW;
        let modes = 12. + MODES.len() as f32 * TALL;
        let list: f32 = items(v).map(height).sum();
        let menus = Menus {
            mentions: (free && !v.suggestions.is_empty())
                .then(|| self.anchor(comp, suggestions.min(MAX_H), false)),
            modes: (free && v.modes_shown() > 0.).then(|| self.anchor(comp, modes, false)),
            models: (free && v.models_shown() > 0.)
                .then(|| self.anchor(comp, (list + 12.).min(MAX_H) + FOOT, true)),
        };
        for [x, y, w, h] in [menus.mentions, menus.modes, menus.models]
            .into_iter()
            .flatten()
        {
            let r = self.rect(x, y, w, h);
            self.scene.overlay_occluders.push(r);
            self.occlude = true;
        }
        menus
    }

    pub(super) fn paint_menus(&mut self, v: &View, menus: Menus, comp: [f32; 4]) {
        // Only the overlays of the editor may still cover what comes next.
        self.scene.overlay_occluders.truncate(self.floating);
        self.occlude = self.floating > 0;
        if let Some(area) = menus.mentions {
            self.mentions_menu(v, area);
        }
        if let Some(area) = menus.modes {
            self.enter(v.modes_shown(), area, comp);
            self.modes_menu(v, area);
        }
        if let Some(area) = menus.models {
            self.enter(v.models_shown(), area, comp);
            self.out.popup_rect = self.rect(area[0], area[1], area[2], area[3]);
            self.models_menu(v, area);
        }
        self.fade = 1.;
        self.dy = 0.;
    }

    /// Menus grow out of the composer edge they are attached to.
    fn enter(&mut self, progress: f32, area: [f32; 4], comp: [f32; 4]) {
        self.fade = progress;
        let away = if area[1] < comp[1] { 6. } else { -6. };
        self.dy = (1. - progress) * away;
    }

    fn sheet(&mut self, area: [f32; 4]) {
        let [x, y, w, h] = area;
        self.card(
            self.rect(x, y, w, h),
            self.tones.raised,
            self.tint(self.bar.fg, 52),
            16.,
        );
    }

    fn row(&mut self, area: [f32; 4], a: Action, selected: bool, live: bool) -> bool {
        let [x, y, w, h] = area;
        let r = self.rect(x, y, w, h);
        let hovered = live && self.hover == Some(a);
        if hovered || selected {
            let alpha = if hovered { 28 } else { 16 };
            self.fill(r, self.tint_on(self.bar.fg, alpha, self.tones.raised), 11.);
        }
        if live {
            self.press(r, a);
        }
        hovered
    }

    pub(super) fn modes_menu(&mut self, v: &View, area: [f32; 4]) {
        self.sheet(area);
        let [x, y, w, h] = area;
        for (i, name) in MODES.iter().enumerate() {
            let ry = y + 6. + i as f32 * TALL;
            if ry + TALL > y + h {
                break;
            }
            let text = (tr(name), tr(MODE_HINTS[i]));
            let state = (i == v.mode, true, v.picker);
            self.choice_row([x, ry, w, TALL], Action::Pick(i), text, state);
        }
    }

    /// Name, explanation below it and a check on the current choice.
    /// `state` is current, available and accepting clicks.
    fn choice_row(
        &mut self,
        area: [f32; 4],
        a: Action,
        (name, detail): (&str, &str),
        (on, ready, live): (bool, bool, bool),
    ) {
        let [x, y, w, h] = area;
        let bar = self.bar;
        self.row([x + 6., y, w - 12., h], a, false, live);
        let c = if ready { bar.fg } else { bar.dim_fg };
        self.label(self.rect(x + 18., y + 7., w - 60., 21.), name, c, false);
        let c = if ready { bar.dim_fg } else { bar.warning_fg };
        let r = self.rect(x + 18., y + 27., w - 34., 20.);
        self.small(r, detail, c, Align::Left);
        if on {
            let r = self.rect(x + w - 36., y + 9., 16., 16.);
            self.symbol(IconId::Check, r, bar.accent);
        }
    }

    pub(super) fn mentions_menu(&mut self, v: &View, area: [f32; 4]) {
        let bar = self.bar;
        self.sheet(area);
        let [x, y, w, h] = area;
        let rows = ((h - 12.) / ROW).floor().max(1.) as usize;
        let start = (v.suggestion + 1).saturating_sub(rows);
        for (i, choice) in v.suggestions.iter().enumerate().skip(start).take(rows) {
            let ry = y + 6. + (i - start) as f32 * ROW;
            self.row(
                [x + 6., ry, w - 12., ROW],
                Action::Suggest(i),
                i == v.suggestion,
                true,
            );
            let icon = match choice.as_str() {
                "terminal" => IconId::Terminal,
                "git" => IconId::Branch,
                dir if dir.ends_with('/') => IconId::Folder,
                _ => IconId::File,
            };
            self.symbol(icon, self.rect(x + 18., ry + 14., 16., 16.), bar.dim_fg);
            // The file name first, then where it lives.
            let path = choice.trim_end_matches('/');
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            let r = self.rect(x + 44., ry, w - 60., ROW);
            let used = self.label(r, name, bar.fg, false);
            let r = self.rect(x + 52. + used, ry, w - 68. - used, ROW);
            self.small(r, dir, bar.dim_fg, Align::Left);
        }
    }

    pub(super) fn models_menu(&mut self, v: &View, area: [f32; 4]) {
        let bar = self.bar;
        let raised = self.tones.raised;
        self.sheet(area);
        let [x, y, w, h] = area;
        let (top, bottom) = (y + 6., y + h - FOOT);
        let total = items(v).count();
        let mut room = bottom - top;
        // Last start that still fills the list, reusing `SceneBuilder` scratch buffer.
        self.scene.agent_heights_scratch.clear();
        self.scene
            .agent_heights_scratch
            .extend(items(v).map(height));
        while self
            .scene
            .agent_heights_scratch
            .last()
            .is_some_and(|last| *last <= room)
        {
            room -= self.scene.agent_heights_scratch.pop().unwrap_or(0.);
        }
        let last_start = self.scene.agent_heights_scratch.len();
        let model_scroll = v.model_scroll.min(last_start);
        self.out.clamped_model_scroll = Some(model_scroll);

        let mut ry = top;
        for item in items(v).skip(model_scroll) {
            let ih = height(item);
            if ry + ih > bottom + 0.5 {
                break;
            }
            match item {
                Item::Head(local) => {
                    let r = self.rect(x + 18., ry + 6., w - 36., ih - 8.);
                    let text = tr(if local { "On this computer" } else { "Cloud" });
                    self.small(r, text, bar.dim_fg, Align::Left);
                }
                Item::Automatic(local) => {
                    let hint = if local {
                        "Picks a local model for the mode"
                    } else {
                        "Picks a cloud model for the mode"
                    };
                    let state = (v.auto && v.local == local, true, v.manager);
                    let text = (tr("Automatic"), tr(hint));
                    self.choice_row([x, ry, w, ih], Action::Automatic(local), text, state);
                }
                Item::Model(i) => {
                    let m = &v.models[i];
                    let detail = match (m.ready, m.local) {
                        (true, _) => m.provider.as_str(),
                        (false, true) => tr("Not running"),
                        (false, false) => tr("No API key"),
                    };
                    let state = (!v.auto && v.selected == Some(i), m.ready, v.manager);
                    let text = (m.title.as_str(), detail);
                    self.choice_row([x, ry, w, ih], Action::Select(i), text, state);
                }
            }
            ry += ih;
        }
        if last_start > 0 {
            let track = bottom - top;
            let thumb = (track * (total - last_start) as f32 / total as f32).max(24.);
            let at = model_scroll as f32 / last_start as f32;
            self.fill(
                self.rect(x + w - 5., top + (track - thumb) * at, 3., thumb),
                self.tint_on(bar.fg, 60, raised),
                1.5,
            );
        }
        self.models_footer(v, [x, bottom, w, FOOT]);
    }

    fn models_footer(&mut self, v: &View, area: [f32; 4]) {
        let [x, y, w, _] = area;
        let bar = self.bar;
        let raised = self.tones.raised;
        self.fill(
            self.rect(x + 1., y, w - 2., 1.),
            self.tint_on(bar.fg, 22, raised),
            0.,
        );
        let mut right = x + w - 8.;
        if v.manager {
            self.icon_button(
                self.rect(right - 32., y + 8., 32., 32.),
                Action::Refresh,
                IconId::Refresh,
                raised,
            );
        }
        right -= 36.;
        let action = if v.download_active {
            Some((Action::CancelDownload, "Cancel"))
        } else if v.confirm_download {
            Some((Action::Download, "Confirm download"))
        } else if v.confirm_clear {
            Some((Action::Clear, "Confirm removal"))
        } else if v.model().is_some_and(|m| m.downloadable) {
            Some((Action::Download, "Download"))
        } else if v.disk_fraction > 1. {
            Some((Action::Clear, "Free up space"))
        } else if v.disk_fraction > 0.001 {
            Some((Action::Clear, "Clear cache"))
        } else {
            None
        };
        if let Some((a, title)) = action {
            let title = tr(title);
            let bw = self.text_w(title, REGULAR) + 20.;
            let r = self.rect(right - bw, y + 8., bw, 32.);
            if v.manager {
                self.text_button(r, a, title, raised);
            }
            right -= bw + 8.;
        }
        let (text, c) = if !v.notice.is_empty() {
            (tr(&v.notice), bar.warning_fg)
        } else if v.busy_storage {
            (tr("Checking models…"), bar.dim_fg)
        } else if v.disk_fraction > 0.001 {
            (v.disk.as_str(), bar.dim_fg)
        } else {
            (v.hardware.as_str(), bar.dim_fg)
        };
        let r = self.rect(x + 18., y, right - x - 22., FOOT);
        self.small(r, text, c, Align::Left);
    }
}
