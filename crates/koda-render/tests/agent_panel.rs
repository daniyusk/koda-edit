//! The panel beside the code and the Agents tab are one object that travels between two places.
use koda_agent_ui::{Action, Role, View};
use koda_core::chrome_layout::desktop_config;
use koda_core::{EditorConfig, EditorCore, RenderFrame};
use koda_render::{
    AgentPaintFeedback, FontConfig, FontTextMeasurer, SceneBuilder, SoftwareCanvas, TextSystem,
    prepare_agents_view,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SIZE: (u32, u32) = (1280, 800);
const FRAME: Duration = Duration::from_micros(16_667);

struct Stage {
    frame: RenderFrame,
    scene: SceneBuilder,
    text: TextSystem,
    canvas: SoftwareCanvas,
    feedback: AgentPaintFeedback,
}

impl Stage {
    fn new(view: &View) -> Self {
        let text = TextSystem::new(FontConfig::default());
        let measurer = FontTextMeasurer::from_shared_fonts(text.shared_fonts());
        let mut core = EditorCore::new();
        core.apply_config(Arc::new(desktop_config(
            &EditorConfig::default(),
            1.0,
            text.metrics().line_height,
        )));
        core.reserve_host_button();
        core.set_right_dock_px(view.effective_dock_width());
        let mut frame = RenderFrame::default();
        core.build_render_frame_into((SIZE.0 as f32, SIZE.1 as f32), &measurer, &mut frame);
        assert!(frame.right_dock.is_some());
        Self {
            frame,
            scene: SceneBuilder::new(),
            text,
            canvas: SoftwareCanvas::new(SIZE.0, SIZE.1, 1.0),
            feedback: AgentPaintFeedback::default(),
        }
    }

    fn paint(&mut self, view: &mut View) {
        prepare_agents_view(view, &self.frame, &mut self.text);
        self.scene
            .render_agents(
                view,
                &mut self.feedback,
                &self.frame,
                &mut self.text,
                &mut self.canvas,
            )
            .expect("software canvas");
        self.feedback.apply_to(view);
    }
}

fn opened() -> View {
    let mut v = View::default();
    v.open = true;
    v
}

/// Middle of a control as it was painted.
fn find(view: &View, action: Action) -> Option<(f32, f32)> {
    let a = view.area;
    (0..a.height as u32 / 4)
        .flat_map(|y| (0..a.width as u32 / 4).map(move |x| (x, y)))
        .map(|(x, y)| (a.x + x as f32 * 4. + 1., a.y + y as f32 * 4. + 1.))
        .find(|&(x, y)| view.targets.hit(x, y) == Some(action))
}

#[test]
fn the_panel_grows_from_its_own_edge_and_comes_back() {
    let mut v = opened();
    v.push(Role::User, "Why does this panic?");
    let mut stage = Stage::new(&v);
    stage.paint(&mut v);
    let dock = stage.frame.right_dock.expect("reserved");
    assert_eq!(v.area, dock);
    assert!(!v.covers);
    assert!(find(&v, Action::Expand(true)).is_some());

    let mut now = Instant::now();
    v.expanded = true;
    let mut last = v.area;
    for _ in 0..90 {
        now += FRAME;
        v.sample_motion(now, true, FRAME);
        stage.paint(&mut v);
        assert_eq!(v.area.right(), dock.right());
        assert!(v.area.x <= last.x, "never moves back on the way");
        assert!(v.covers);
        last = v.area;
    }
    assert!(v.motion_deadline().is_none(), "rests when it arrives");
    assert!(v.area.width > dock.width * 2.);
    assert!(!v.compact && v.sidebar_shown() > 0.);
    assert!(find(&v, Action::Expand(false)).is_some());

    v.expanded = false;
    for _ in 0..90 {
        now += FRAME;
        v.sample_motion(now, true, FRAME);
        stage.paint(&mut v);
    }
    assert_eq!(v.area, dock);
    assert!(!v.covers && v.compact && v.motion_deadline().is_none());
}

#[test]
fn reduced_motion_changes_tabs_in_one_frame() {
    let mut v = opened();
    let mut stage = Stage::new(&v);
    stage.paint(&mut v);
    v.expanded = true;
    v.sample_motion(Instant::now(), false, FRAME);
    stage.paint(&mut v);
    let full = v.area;
    v.sample_motion(Instant::now(), false, FRAME);
    stage.paint(&mut v);
    assert_eq!(v.area, full);
    assert!(v.area.width > 1000. && v.motion_deadline().is_none());
}

#[test]
fn finished_code_offers_copy_and_insert() {
    let mut v = opened();
    v.push(Role::Assistant, "```rust\nlet a = 1;\n");
    let id = v.entries[0].id;
    let mut stage = Stage::new(&v);
    stage.paint(&mut v);
    assert!(
        find(&v, Action::CopyCode(id, 0)).is_none(),
        "still arriving"
    );
    v.push(Role::Assistant, "```\n");
    stage.paint(&mut v);
    assert!(find(&v, Action::CopyCode(id, 0)).is_some());
    assert!(find(&v, Action::InsertCode(id, 0)).is_some());
}
