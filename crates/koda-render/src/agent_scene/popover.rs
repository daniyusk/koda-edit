//! Menus anchored to the composer: modes, models and `@` suggestions.
use super::*;

const ROW: f32 = 32.;
const HEAD: f32 = 28.;
const FOOT: f32 = 44.;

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
        ROW
    }
}

impl Paint<'_> {
    /// Place a menu above the composer, or below it when there is more room there.
    fn anchor(&self, comp: [f32; 4], w: f32, h: f32, right: bool) -> [f32; 4] {
        let [cx, cy, cw, ch] = comp;
        let above = cy - 8. - 10.;
        let below = self.h - (cy + ch) - 8. - 10.;
        let (y, h) = if h <= above || above >= below {
            let h = h.min(above.max(60.));
            (cy - 8. - h, h)
        } else {
            (cy + ch + 8., h.min(below))
        };
        let w = w.min(cw);
        let x = if right { cx + cw - w } else { cx };
        [x.round(), y.round(), w, h.round()]
    }

    pub(super) fn modes_area(&self, comp: [f32; 4]) -> [f32; 4] {
        self.anchor(comp, 320., 12. + MODES.len() as f32 * 48., false)
    }

    pub(super) fn models_area(&self, v: &View, comp: [f32; 4]) -> [f32; 4] {
        let list: f32 = items(v).map(height).sum();
        self.anchor(comp, 400., (list + FOOT + 14.).min(460.), true)
    }

    pub(super) fn mentions_area(&self, v: &View, comp: [f32; 4]) -> [f32; 4] {
        let h = 12. + v.suggestions.len() as f32 * ROW;
        self.anchor(comp, 440., h, false)
    }

    fn sheet(&mut self, area: [f32; 4]) {
        let [x, y, w, h] = area;
        self.card(
            self.rect(x, y, w, h),
            self.tones.raised,
            self.tint(self.bar.fg, 44),
            12.,
        );
    }

    fn row(&mut self, area: [f32; 4], a: Action, selected: bool, live: bool) -> bool {
        let [x, y, w, h] = area;
        let r = self.rect(x, y, w, h);
        let hovered = live && self.hover == Some(a);
        if hovered || selected {
            let alpha = if hovered { 26 } else { 14 };
            self.fill(r, self.tint_on(self.bar.fg, alpha, self.tones.raised), 7.);
        }
        if live {
            self.targets.add(r, a);
        }
        hovered
    }

    pub(super) fn modes_menu(&mut self, v: &View, area: [f32; 4]) {
        let bar = self.bar;
        self.sheet(area);
        let [x, y, w, h] = area;
        for (i, name) in MODES.iter().enumerate() {
            let ry = y + 6. + i as f32 * 48.;
            if ry + 48. > y + h {
                break;
            }
            self.row([x + 6., ry, w - 12., 46.], Action::Pick(i), false, v.picker);
            self.label(
                self.rect(x + 18., ry + 5., w - 60., 20.),
                tr(name),
                bar.fg,
                true,
            );
            self.label(
                self.rect(x + 18., ry + 23., w - 60., 18.),
                tr(MODE_HINTS[i]),
                bar.dim_fg,
                false,
            );
            if i == v.mode {
                self.symbol(
                    IconId::Check,
                    self.rect(x + w - 32., ry + 16., 14., 14.),
                    bar.fg,
                );
            }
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
                [x + 6., ry, w - 12., ROW - 2.],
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
            self.symbol(icon, self.rect(x + 16., ry + 8., 14., 14.), bar.dim_fg);
            // The file name first, then where it lives.
            let path = choice.trim_end_matches('/');
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            let used = self.label(
                self.rect(x + 40., ry, w - 56., ROW - 2.),
                name,
                bar.fg,
                false,
            );
            self.label(
                self.rect(x + 50. + used, ry, w - 66. - used, ROW - 2.),
                dir,
                bar.dim_fg,
                false,
            );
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
        *self.clamped_model_scroll = Some(model_scroll);

        let mut ry = top;
        for item in items(v).skip(model_scroll) {
            let ih = height(item);
            if ry + ih > bottom + 0.5 {
                break;
            }
            match item {
                Item::Head(local) => {
                    self.label(
                        self.rect(x + 18., ry + 4., w - 36., ih - 4.),
                        tr(if local { "On this computer" } else { "Cloud" }),
                        bar.dim_fg,
                        false,
                    );
                }
                Item::Automatic(local) => {
                    let on = v.auto && v.local == local;
                    self.model_row(
                        [x, ry, w, ih],
                        Action::Automatic(local),
                        tr("Automatic"),
                        tr("Best fit for each mode"),
                        on,
                        true,
                        v.manager,
                    );
                }
                Item::Model(i) => {
                    let m = &v.models[i];
                    let detail = match (m.ready, m.local) {
                        (true, _) => m.detail.as_str(),
                        (false, true) => tr("Not running"),
                        (false, false) => tr("No API key"),
                    };
                    let on = !v.auto && v.selected == Some(i);
                    self.model_row(
                        [x, ry, w, ih],
                        Action::Select(i),
                        &m.name,
                        detail,
                        on,
                        m.ready,
                        v.manager,
                    );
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

    #[expect(clippy::too_many_arguments)]
    fn model_row(
        &mut self,
        area: [f32; 4],
        a: Action,
        name: &str,
        detail: &str,
        on: bool,
        ready: bool,
        live: bool,
    ) {
        let [x, y, w, h] = area;
        let bar = self.bar;
        self.row([x + 6., y, w - 12., h - 2.], a, false, live);
        let used = self.label(
            self.rect(x + 18., y, w * 0.5, h - 2.),
            name,
            if ready { bar.fg } else { bar.dim_fg },
            false,
        );
        self.label(
            self.rect(x + 30. + used, y, w - used - 66., h - 2.),
            detail,
            self.tones.faint_on(ready, bar.dim_fg),
            false,
        );
        if on {
            self.symbol(
                IconId::Check,
                self.rect(x + w - 32., y + 8., 14., 14.),
                bar.fg,
            );
        }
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
                self.rect(right - 28., y + 8., 28., 28.),
                Action::Refresh,
                IconId::Refresh,
                raised,
            );
        }
        right -= 34.;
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
            let bw = self
                .text
                .shape_into(title, REGULAR, &mut self.scene.shaped_scratch)
                / self.s
                + 20.;
            let r = self.rect(right - bw, y + 8., bw, 28.);
            let hovered = self.hover == Some(a);
            if hovered {
                self.fill(r, self.tint_on(bar.fg, 26, raised), 7.);
            }
            if v.manager {
                self.targets.add(r, a);
            }
            self.label_center(r, title, if hovered { bar.fg } else { bar.dim_fg }, false);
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
        self.label(self.rect(x + 18., y, right - x - 22., FOOT), text, c, false);
    }
}
