//! Desktop Agents panel, built with the same atlas, glyphs and two instance buffers as the editor.
use crate::label::Align;
use crate::menu_scene::{BOLD, REGULAR, with_alpha};
use crate::scene::{clip_rect, compute_baseline_y};
use crate::{
    FontStyleKey, IconId, QuadInstance, RenderError, SceneBuilder, SurfaceBackend, TextSystem,
};
use koda_agent_ui::{Action, EXAMPLES, MODE_HINTS, MODES, ResizeAxis, Role, View, launcher};
use koda_core::i18n::tr;
use koda_core::{Rect, RenderFrame, Rgba8, TopBarFrame, blend_over};
use std::ops::Range;

mod composer;
mod draft;
mod empty;
mod feed;
mod feedback;
mod gate;
mod layout;
mod popover;
mod prose;
mod sidebar;

pub use feedback::{AgentPaintFeedback, prepare_agents_view};

use koda_agent_ui::COMPOSER_MIN;

/// Text sizes of the panel relative to the interface and code fonts.
const BODY: f32 = 15. / 14.;
const SMALL: f32 = 1.;
const CODE: f32 = 13. / 14.5;
/// Height of a line of text.
const LINE: f32 = 22.;
const MONO: FontStyleKey = FontStyleKey {
    ui: false,
    bold: false,
    italic: false,
};

fn zoom_of(style: FontStyleKey) -> f32 {
    if style.ui { BODY } else { CODE }
}

/// Where the panel goes when it covers the code: everything between the fixed bars.
fn workspace(frame: &RenderFrame, bar: &TopBarFrame) -> Rect {
    let (x, y) = (bar.rail.right(), bar.rect.bottom());
    let bottom = frame
        .status_bar
        .as_ref()
        .map_or(frame.viewport_px.1, |s| s.rect.y);
    Rect::new(
        x,
        y,
        (frame.viewport_px.0 - x).max(0.),
        (bottom - y).max(0.),
    )
}

/// Panel on screen: beside the code, over the workspace, or on the way between the two.
/// Both share the right edge, so the panel grows from where it already is.
fn panel_area(view: &View, frame: &RenderFrame, bar: &TopBarFrame) -> Rect {
    let whole = workspace(frame, bar);
    let Some(dock) = frame.right_dock else {
        return whole;
    };
    let t = view.full_shown();
    let mix = |a: f32, b: f32| (a + (b - a) * t).round();
    let (x, y) = (mix(dock.x, whole.x), mix(dock.y, whole.y));
    Rect::new(
        x,
        y,
        (mix(dock.right(), whole.right()) - x).max(0.),
        (mix(dock.bottom(), whole.bottom()) - y).max(0.),
    )
}

impl SceneBuilder {
    pub(crate) fn emit_agent_launcher(
        &mut self,
        bar: &TopBarFrame,
        text: &mut TextSystem,
        view: Option<&View>,
    ) {
        let Some(r) = launcher(bar) else {
            return;
        };
        let open = view.is_some_and(|v| v.open);
        let hovered = view.is_some_and(|v| v.hovered == Some(Action::Open));
        if open || hovered {
            let fill = if open { bar.active_bg } else { bar.hover_bg };
            let radius = (r.width * 0.275).round();
            self.quads.push(QuadInstance::rounded(
                r.x, r.y, r.width, r.height, fill, radius,
            ));
        }
        let icon_sz = (r.width * 0.55).round();
        self.emit_icon(
            text,
            IconId::Agents,
            r.x + r.width * 0.5,
            r.y + r.height * 0.5,
            icon_sz,
            match (open, hovered) {
                (true, false) => bar.accent,
                (true, true) => bar.fg,
                _ => bar.dim_fg,
            },
            r,
            true,
        );
    }

    /// Hide the code below a panel that covers it. Call before emitting the editor.
    pub(crate) fn cover_with_agents(&mut self, view: &View, frame: &RenderFrame) {
        let Some(bar) = frame.top_bar.as_ref().filter(|_| view.open) else {
            return;
        };
        if frame.right_dock.is_none() || view.full_shown() > 0. {
            self.overlay_occluders.push(panel_area(view, frame, bar));
        }
    }

    /// Emit the panel over the editor and under its floating overlays.
    pub(crate) fn emit_agents(
        &mut self,
        view: &View,
        feedback: &mut AgentPaintFeedback,
        frame: &RenderFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        feedback.reset();
        let Some(bar) = frame.top_bar.as_ref().filter(|_| view.open) else {
            return;
        };
        let floating = frame.overlays.len() + usize::from(frame.tooltip.is_some());
        self.overlay_occluders.truncate(floating);
        let s = frame.chrome.effective_scale.max(1.0);
        let bg = bar.input_bg;
        let mut paint = Paint {
            scene: self,
            text,
            bar,
            out: feedback,
            tones: Tones::new(bar, bg),
            lcd,
            occlude: floating > 0,
            s,
            bg,
            hover: view.hovered,
            ox: view.area.x,
            oy: view.area.y,
            w: view.area.width / s,
            h: view.area.height / s,
            whole: workspace(frame, bar).width / s,
            side: frame.right_dock.map(|r| r.width / s),
            dx: 0.,
            dy: 0.,
            fade: 1.,
            clip: None,
            floating,
            blocked: !frame.overlays.is_empty(),
        };
        paint.draw(view);
        self.overlay_occluders.truncate(floating);
    }

    /// Present the editor and the panel in a single frame, with the same two draw calls.
    ///
    /// `view` stays untouched: call [`prepare_agents_view`] before, and
    /// [`AgentPaintFeedback::apply_to`] after.
    pub fn render_agents(
        &mut self,
        view: &View,
        feedback: &mut AgentPaintFeedback,
        frame: &RenderFrame,
        text: &mut TextSystem,
        backend: &mut dyn SurfaceBackend,
    ) -> Result<(), RenderError> {
        self.set_scale_factor(backend.scale_factor());
        let lcd = backend.supports_subpixel_lcd();
        self.build_with(frame, Some((view, feedback)), text, lcd);
        text.flush_atlas(backend)?;
        backend.render_frame(frame.clear_color, &self.quads, &self.glyphs)
    }
}

/// Neutral surfaces derived from the active theme, so every theme gets the same hierarchy.
#[derive(Clone, Copy)]
struct Tones {
    /// Code, diffs and command output.
    card: Rgba8,
    /// Composer.
    surface: Rgba8,
    /// Menus above everything else.
    raised: Rgba8,
    /// Hairlines around cards.
    line: Rgba8,
    /// Edge of the composer and of secondary buttons.
    edge: Rgba8,
    /// Least important text that must still be readable.
    faint: Rgba8,
}

impl Tones {
    fn new(bar: &TopBarFrame, bg: Rgba8) -> Self {
        let over = |alpha| blend_over(with_alpha(bar.fg, alpha), bg);
        Self {
            card: over(6),
            surface: over(12),
            raised: over(19),
            line: over(30),
            edge: over(44),
            faint: over(150),
        }
    }
}

struct Paint<'a> {
    scene: &'a mut SceneBuilder,
    text: &'a mut TextSystem,
    bar: &'a TopBarFrame,
    /// Geometry handed back to the host. The view itself is read only here.
    out: &'a mut AgentPaintFeedback,
    tones: Tones,
    lcd: bool,
    occlude: bool,
    s: f32,
    /// Origin of the panel in physical pixels.
    ox: f32,
    oy: f32,
    w: f32,
    h: f32,
    /// Width of the Agents tab, and of the copilot when it fits beside the code.
    whole: f32,
    side: Option<f32>,
    bg: Rgba8,
    hover: Option<Action>,
    /// Offset and opacity of the part being animated.
    dx: f32,
    dy: f32,
    fade: f32,
    /// Limits of the scrolling or sliding part being drawn.
    clip: Option<Rect>,
    /// Overlays of the editor that stay above the panel.
    floating: usize,
    /// An overlay has the attention, so the panel keeps its own menus closed.
    blocked: bool,
}

fn workspace_name(bar: &TopBarFrame) -> &str {
    if bar.quick_open_title_len == 0 {
        tr("Workspace")
    } else {
        bar.resolved_quick_open_text()
    }
}

fn contrast_on(fill: Rgba8) -> Rgba8 {
    if u16::from(fill.g) * 2 + u16::from(fill.r) > 410 {
        Rgba8::rgb(9, 10, 9)
    } else {
        Rgba8::rgb(255, 255, 255)
    }
}

fn is_resizing(v: &View, axis: ResizeAxis) -> bool {
    v.hovered_resize == Some(axis) || v.active_drag.is_some_and(|d| d.axis == axis)
}

impl Paint<'_> {
    fn rect(&self, x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::new(
            ((x + self.dx) * self.s + self.ox).round(),
            ((y + self.dy) * self.s + self.oy).round(),
            (w.max(0.) * self.s).round(),
            (h.max(0.) * self.s).round(),
        )
    }
    fn tint(&self, c: Rgba8, alpha: u8) -> Rgba8 {
        blend_over(with_alpha(c, alpha), self.bg)
    }
    fn tint_on(&self, c: Rgba8, alpha: u8, surface: Rgba8) -> Rgba8 {
        blend_over(with_alpha(c, alpha), surface)
    }
    /// Apply the opacity of the part being animated.
    fn shade(&self, c: Rgba8) -> Rgba8 {
        if self.fade >= 1. {
            c
        } else {
            with_alpha(c, (f32::from(c.a) * self.fade.max(0.)) as u8)
        }
    }
    /// Visible part of `r` while something scrolls or slides.
    fn seen(&self, r: Rect) -> Rect {
        match self.clip {
            Some(clip) => clip_rect(r, clip).unwrap_or_default(),
            None => r,
        }
    }
    /// Cut a surface that slides past the left or right edge. Vertical cuts stay hidden
    /// below the surfaces painted afterwards.
    fn cut(&self, mut r: Rect) -> Rect {
        if let Some(clip) = self.clip {
            let right = r.right().min(clip.right());
            r.x = r.x.max(clip.x);
            r.width = (right - r.x).max(0.);
        }
        r
    }
    /// Make the visible part of a control respond to the pointer.
    fn press(&mut self, r: Rect, a: Action) {
        let r = self.seen(r);
        self.out.targets.add(r, a);
    }
    fn fill(&mut self, r: Rect, c: Rgba8, radius: f32) {
        let r = self.cut(r);
        if !r.is_empty() {
            let c = self.shade(c);
            self.scene.quads.push(QuadInstance::rounded(
                r.x,
                r.y,
                r.width,
                r.height,
                c,
                radius * self.s,
            ));
        }
    }
    fn card(&mut self, r: Rect, fill: Rgba8, border: Rgba8, radius: f32) {
        let r = self.cut(r);
        if !r.is_empty() {
            let (fill, border) = (self.shade(fill), self.shade(border));
            self.scene.quads.push(QuadInstance::bordered(
                [r.x, r.y, r.width, r.height],
                fill,
                border,
                self.s.round().max(1.0),
                radius * self.s,
            ));
        }
    }
    /// Draw one line, cut with an ellipsis when it does not fit. Returns physical pixels.
    fn put(
        &mut self,
        r: Rect,
        s: &str,
        style: FontStyleKey,
        c: Rgba8,
        align: Align,
        zoom: f32,
    ) -> f32 {
        if r.is_empty() || s.is_empty() {
            return 0.;
        }
        let clip = self.seen(r);
        if clip.is_empty() {
            return 0.;
        }
        let c = self.shade(c);
        let m = if style.ui {
            self.text.ui_metrics()
        } else {
            self.text.metrics()
        };
        let by = compute_baseline_y(r.y, r.height, m.ascent * zoom, m.descent * zoom);
        let full = self
            .text
            .shape_into(s, style, &mut self.scene.shaped_scratch)
            * zoom;
        let free = r.width - full;
        let x = match align {
            Align::Left => r.x,
            Align::Center => (r.x + free * 0.5).round().max(r.x),
            Align::Right => (r.x + free).floor().max(r.x),
        };
        let (text, lcd, occlude) = (&mut *self.text, self.lcd, self.occlude);
        if free >= -0.5 {
            self.scene
                .emit_scaled_glyphs(x, by, c, clip, text, lcd, occlude, zoom);
            return full;
        }
        let dots = text.shape_into("…", style, &mut self.scene.ellipsis_scratch) * zoom;
        let budget = (r.width - dots).max(0.);
        let (mut kept, mut keep) = (0., 0);
        for g in &self.scene.shaped_scratch {
            if kept + g.x_advance * zoom > budget {
                break;
            }
            kept += g.x_advance * zoom;
            keep += 1;
        }
        self.scene.shaped_scratch.truncate(keep);
        self.scene
            .emit_scaled_glyphs(x, by, c, clip, text, lcd, occlude, zoom);
        self.scene.shaped_scratch.clear();
        let SceneBuilder {
            shaped_scratch,
            ellipsis_scratch,
            ..
        } = &mut *self.scene;
        shaped_scratch.extend_from_slice(ellipsis_scratch);
        self.scene
            .emit_scaled_glyphs(x + kept, by, c, clip, text, lcd, occlude, zoom);
        (kept + dots).min(r.width)
    }
    /// Draw one line of body text and return its width in logical pixels.
    fn label(&mut self, r: Rect, s: &str, c: Rgba8, bold: bool) -> f32 {
        self.put(
            r,
            s,
            if bold { BOLD } else { REGULAR },
            c,
            Align::Left,
            BODY,
        ) / self.s
    }
    /// Secondary text, one step smaller.
    fn small(&mut self, r: Rect, s: &str, c: Rgba8, align: Align) -> f32 {
        self.put(r, s, REGULAR, c, align, SMALL) / self.s
    }
    fn label_center(&mut self, r: Rect, s: &str, c: Rgba8, bold: bool) {
        let style = if bold { BOLD } else { REGULAR };
        self.put(r, s, style, c, Align::Center, BODY);
    }
    /// Width of body text or code, in logical pixels.
    fn text_w(&mut self, s: &str, style: FontStyleKey) -> f32 {
        self.text
            .shape_into(s, style, &mut self.scene.shaped_scratch)
            * zoom_of(style)
            / self.s
    }
    /// Break a paragraph at spaces. A word wider than the line gets its own row.
    fn wrap(&mut self, s: &str, style: FontStyleKey, zoom: f32, w: f32) -> Vec<Range<usize>> {
        let limit = w * self.s / zoom;
        self.text
            .shape_into(s, style, &mut self.scene.shaped_scratch);
        let mut rows = self.scene.agent_rows.pop().unwrap_or_default();
        rows.clear();
        let (mut start, mut width) = (0, 0.);
        let mut space: Option<(usize, f32)> = None;
        for g in &self.scene.shaped_scratch {
            let at = g.cluster_byte as usize;
            if s[at..].starts_with(' ') {
                space = Some((at, width + g.x_advance));
            }
            width += g.x_advance;
            if width > limit
                && let Some((cut, used)) = space.take()
                && cut > start
            {
                rows.push(start..cut);
                start = cut + 1;
                width -= used;
            }
        }
        rows.push(start..s.len());
        rows
    }
    /// Give the rows of [`Self::wrap`] back, so the next frame does not allocate them again.
    fn recycle(&mut self, rows: Vec<Range<usize>>) {
        if rows.capacity() > 0 && self.scene.agent_rows.len() < 8 {
            self.scene.agent_rows.push(rows);
        }
    }
    /// Greeting of an empty session, in a buffer that goes back to `agent_title`.
    fn greeting(&mut self) -> String {
        let mut out = std::mem::take(&mut self.scene.agent_title);
        out.clear();
        let text = tr("What should we work on in {}?");
        let (before, after) = text.split_once("{}").unwrap_or((text, ""));
        for part in [before, workspace_name(self.bar), after] {
            out.push_str(part);
        }
        out
    }
    fn symbol(&mut self, icon: IconId, r: Rect, c: Rgba8) {
        let clip = self.seen(r);
        let c = self.shade(c);
        self.scene.emit_icon(
            self.text,
            icon,
            r.x + r.width / 2.,
            r.y + r.height / 2.,
            r.height.min(r.width),
            c,
            clip,
            self.occlude,
        );
    }
    fn icon_button(&mut self, r: Rect, a: Action, icon: IconId, surface: Rgba8) {
        let hovered = self.hover == Some(a);
        if hovered {
            self.fill(r, self.tint_on(self.bar.fg, 24, surface), 11.);
        }
        self.press(r, a);
        let side = (18. * self.s).round();
        self.symbol(
            icon,
            Rect::new(
                (r.x + (r.width - side) * 0.5).round(),
                (r.y + (r.height - side) * 0.5).round(),
                side,
                side,
            ),
            if hovered {
                self.bar.fg
            } else {
                self.tint_on(self.bar.fg, 200, surface)
            },
        );
    }
    /// Text button without a frame.
    fn text_button(&mut self, r: Rect, a: Action, title: &str, surface: Rgba8) {
        let hovered = self.hover == Some(a);
        let fg = self.bar.fg;
        if hovered {
            self.fill(r, self.tint_on(fg, 24, surface), 11.);
        }
        self.press(r, a);
        let ink = if hovered {
            fg
        } else {
            self.tint_on(fg, 207, surface)
        };
        self.label_center(r, title, ink, false);
    }
    /// Framed choice. The filled variant is reserved for the main action on screen.
    fn choice(&mut self, r: Rect, a: Action, title: &str, main: bool) {
        let hovered = self.hover == Some(a);
        let (accent, fg) = (self.bar.accent, self.bar.fg);
        let ink = if hovered || main {
            let fill = if hovered { fg } else { accent };
            self.fill(r, fill, 12.);
            contrast_on(fill)
        } else {
            self.card(r, self.bg, self.tones.edge, 12.);
            fg
        };
        self.press(r, a);
        let style = if main { BOLD } else { REGULAR };
        self.put(r, title, style, ink, Align::Center, SMALL);
    }
}
