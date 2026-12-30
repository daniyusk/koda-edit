//! Desktop Agents tab, built with the same atlas, glyphs and two instance buffers as the editor.
use crate::label::Align;
use crate::menu_scene::{BOLD, REGULAR, with_alpha};
use crate::scene::compute_baseline_y;
use crate::{
    FontStyleKey, IconId, QuadInstance, RenderError, SceneBuilder, SurfaceBackend, TextSystem,
};
use koda_agent_ui::{
    Action, EXAMPLES, MODE_HINTS, MODES, ResizeAxis, Role, Targets, View, launcher,
};
use koda_core::i18n::tr;
use koda_core::{Rect, RenderFrame, Rgba8, TopBarFrame, blend_over};

mod composer;
mod feed;
mod feedback;
mod layout;
mod popover;
mod sidebar;

pub use feedback::{AgentPaintFeedback, prepare_agents_view};

const HEADER_H: f32 = 46.;

impl SceneBuilder {
    pub(crate) fn emit_agent_launcher(
        &mut self,
        bar: &TopBarFrame,
        text: &mut TextSystem,
        _lcd: bool,
    ) {
        if let Some(r) = launcher(bar) {
            let icon_sz = (r.width.min(r.height) * 0.56).round().clamp(14.0, 28.0);
            self.emit_icon(
                text,
                IconId::Agents,
                r.x + r.width * 0.5,
                r.y + r.height * 0.5,
                icon_sz,
                bar.dim_fg,
                r,
                true,
            );
        }
    }

    /// Present the dedicated tab without mutating `view` or projecting underlying editor panes.
    pub fn render_agents(
        &mut self,
        view: &View,
        feedback: &mut AgentPaintFeedback,
        frame: &RenderFrame,
        text: &mut TextSystem,
        backend: &mut dyn SurfaceBackend,
    ) -> Result<(), RenderError> {
        let Some(bar) = &frame.top_bar else {
            return self.render_to_backend(frame, text, backend);
        };
        self.quads.clear();
        self.glyphs.clear();
        self.overlay_occluders.clear();
        text.begin_frame();
        let s = frame.chrome.effective_scale.max(1.0);
        self.set_scale_factor(s);
        feedback.reset();
        let mut paint = Paint {
            scene: self,
            text,
            bar,
            targets: &mut feedback.targets,
            resize_zones: &mut feedback.resize_zones,
            cursor: &mut feedback.cursor,
            popup_rect: &mut feedback.popup_rect,
            sidebar_rect: &mut feedback.sidebar_rect,
            clamped_scroll: &mut feedback.clamped_scroll,
            clamped_model_scroll: &mut feedback.clamped_model_scroll,
            clamped_sidebar_scroll: &mut feedback.clamped_sidebar_scroll,
            resolved_caret: &mut feedback.resolved_caret,
            clear_sidebar_overlay: &mut feedback.clear_sidebar_overlay,
            tones: Tones::new(bar, frame.clear_color),
            lcd: backend.supports_subpixel_lcd(),
            occlude: false,
            s,
            bg: frame.clear_color,
            hover: view.hovered,
            w: frame.viewport_px.0 / s,
            h: frame.viewport_px.1 / s,
            dx: 0.,
            dy: 0.,
            fade: 1.,
        };
        paint.draw(view);
        text.flush_atlas(backend)?;
        backend.render_frame(frame.clear_color, &self.quads, &self.glyphs)
    }
}

/// Neutral surfaces derived from the active theme, so every theme gets the same hierarchy.
#[derive(Clone, Copy)]
struct Tones {
    /// Composer, code and diffs.
    surface: Rgba8,
    /// Menus above everything else.
    raised: Rgba8,
    /// Least important text that must still be readable.
    faint: Rgba8,
}

impl Tones {
    fn new(bar: &TopBarFrame, bg: Rgba8) -> Self {
        Self {
            surface: blend_over(with_alpha(bar.fg, 10), bg),
            raised: blend_over(with_alpha(bar.fg, 18), bg),
            faint: blend_over(with_alpha(bar.dim_fg, 225), bg),
        }
    }
    fn faint_on(&self, ready: bool, dim: Rgba8) -> Rgba8 {
        if ready { dim } else { self.faint }
    }
}

struct Paint<'a> {
    scene: &'a mut SceneBuilder,
    text: &'a mut TextSystem,
    bar: &'a TopBarFrame,
    targets: &'a mut Targets,
    resize_zones: &'a mut Vec<(Rect, ResizeAxis)>,
    cursor: &'a mut Rect,
    popup_rect: &'a mut Rect,
    sidebar_rect: &'a mut Rect,
    clamped_scroll: &'a mut Option<usize>,
    clamped_model_scroll: &'a mut Option<usize>,
    clamped_sidebar_scroll: &'a mut Option<usize>,
    resolved_caret: &'a mut Option<(usize, bool)>,
    clear_sidebar_overlay: &'a mut bool,
    tones: Tones,
    lcd: bool,
    occlude: bool,
    s: f32,
    w: f32,
    h: f32,
    bg: Rgba8,
    hover: Option<Action>,
    /// Offset and opacity of the part being animated.
    dx: f32,
    dy: f32,
    fade: f32,
}

fn workspace_name(bar: &TopBarFrame) -> &str {
    if bar.quick_open_title_len == 0 {
        tr("Workspace")
    } else {
        bar.resolved_quick_open_text()
    }
}

fn contrast_on(accent: Rgba8) -> Rgba8 {
    if u16::from(accent.g) * 2 + u16::from(accent.r) > 410 {
        Rgba8::rgb(17, 19, 23)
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
            ((x + self.dx) * self.s).round(),
            ((y + self.dy) * self.s).round(),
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
    fn fill(&mut self, r: Rect, c: Rgba8, radius: f32) {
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
    /// Draw one line and return its width in logical pixels.
    fn aligned(&mut self, r: Rect, s: &str, c: Rgba8, bold: bool, align: Align) -> f32 {
        let c = self.shade(c);
        self.scene.emit_label(
            self.text,
            s,
            if bold { BOLD } else { REGULAR },
            r,
            align,
            c,
            self.lcd,
            self.occlude,
        ) / self.s
    }
    fn label(&mut self, r: Rect, s: &str, c: Rgba8, bold: bool) -> f32 {
        self.aligned(r, s, c, bold, Align::Left)
    }
    fn label_right(&mut self, r: Rect, s: &str, c: Rgba8) {
        self.aligned(r, s, c, false, Align::Right);
    }
    fn label_center(&mut self, r: Rect, s: &str, c: Rgba8, bold: bool) {
        self.aligned(r, s, c, bold, Align::Center);
    }
    /// Width in logical pixels.
    fn text_w(&mut self, s: &str, style: FontStyleKey) -> f32 {
        self.text
            .shape_into(s, style, &mut self.scene.shaped_scratch)
            / self.s
    }
    fn symbol(&mut self, icon: IconId, r: Rect, c: Rgba8) {
        let c = self.shade(c);
        self.scene.emit_icon(
            self.text,
            icon,
            r.x + r.width / 2.,
            r.y + r.height / 2.,
            r.height.min(r.width),
            c,
            r,
            self.occlude,
        );
    }
    fn icon_button(&mut self, r: Rect, a: Action, icon: IconId, surface: Rgba8) {
        let hovered = self.hover == Some(a);
        if hovered {
            self.fill(r, self.tint_on(self.bar.fg, 22, surface), 7.);
        }
        self.targets.add(r, a);
        let side = 16. * self.s;
        self.symbol(
            icon,
            Rect::new(
                r.x + (r.width - side) * 0.5,
                r.y + (r.height - side) * 0.5,
                side,
                side,
            ),
            if hovered {
                self.bar.fg
            } else {
                self.bar.dim_fg
            },
        );
    }
    /// Text button. The filled variant is reserved for the main action on screen.
    fn text_button(&mut self, r: Rect, a: Action, title: &str, surface: Rgba8, main: bool) {
        let hovered = self.hover == Some(a);
        let (accent, fg) = (self.bar.accent, self.bar.fg);
        if main {
            let c = if hovered {
                self.tint(accent, 224)
            } else {
                accent
            };
            self.fill(r, c, 7.);
        } else if hovered {
            self.fill(r, self.tint_on(fg, 24, surface), 7.);
        }
        self.targets.add(r, a);
        let ink = if main {
            contrast_on(accent)
        } else if hovered {
            fg
        } else {
            self.tint_on(fg, 200, surface)
        };
        self.label_center(r, title, ink, main);
    }
    fn heading(&mut self, r: Rect, s: &str, max_scale: f32) {
        let m = self.text.ui_metrics();
        let w = self
            .text
            .shape_into(s, BOLD, &mut self.scene.shaped_scratch);
        let scale = (r.width / w.max(1.))
            .min(r.height / (m.ascent + m.descent).max(1.))
            .min(max_scale);
        let by = compute_baseline_y(r.y, r.height, m.ascent * scale, m.descent * scale);
        let c = self.shade(self.bar.fg);
        self.scene
            .emit_scaled_glyphs(r.x, by, c, r, self.text, self.lcd, self.occlude, scale);
    }
}
