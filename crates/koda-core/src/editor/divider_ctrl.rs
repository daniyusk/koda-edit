//! Resizing of the side bar, the bottom panel and split panes.
//!
//! The divider follows the pointer from the exact point where it was grabbed. Pulling the
//! side bar well below its minimum closes it, and the same drag can open it again.

use crate::chrome_layout::ChromeMetrics;
use crate::hit_test::{DividerId, DragState, HitTarget};
use crate::keymap::FocusTarget;
use crate::render_frame::{DividerHighlight, Rect};
use crate::search_panel::WorkspaceSearchLocation;
use crate::theme::ThemeRole;
use crate::workspace::SplitAxis;

use super::EditorCore;

/// Side bar width, as a fraction of the minimum, below which a drag closes it.
const COLLAPSE_FRACTION: f32 = 0.6;
/// Two presses within this time count as a double click.
const DOUBLE_CLICK_MS: u64 = 400;
/// Side bar width in terminal columns after a reset.
const DEFAULT_CELLS: f32 = 28.0;
/// Highlight thickness in logical pixels.
const HIGHLIGHT_PX: f32 = 2.0;

impl EditorCore {
    fn divider_scale(&self) -> f32 {
        ChromeMetrics::from_config(self.session.config(), 1.0).effective_scale
    }

    /// Starts a resize, or resets the size on a double click.
    pub(super) fn press_divider(&mut self, hit: HitTarget, x: f32, y: f32, timestamp_ms: u64) {
        let Some(id) = DividerId::of(&hit) else {
            return;
        };
        self.input.reset_clicks();
        if self
            .input
            .divider_pressed(id, timestamp_ms, DOUBLE_CLICK_MS, (x, y))
        {
            self.reset_divider(id);
            return;
        }
        let scale = self.divider_scale();
        let center = self.input.hit_layout().divider_rect(id);
        let drag = match hit {
            HitTarget::SidebarDivider { workspace_bounds } => {
                let dock = self.dock.sidebar_dock();
                let edge = dock
                    .split_rect(workspace_bounds, scale)
                    .1
                    .map_or(x, |r| r.x);
                DragState::SidebarDivider {
                    workspace_bounds,
                    grab: x - edge,
                    start_width: dock.width_logical_px,
                }
            }
            HitTarget::BottomDockDivider { area_bounds } => DragState::BottomDockDivider {
                area_bounds,
                grab: center.map_or(0.0, |r| y - (r.y + r.height * 0.5)),
            },
            HitTarget::PaneDivider {
                node_id,
                axis,
                split_bounds,
            } => DragState::PaneDivider {
                node_id,
                axis,
                split_bounds,
                grab: center.map_or(0.0, |r| match axis {
                    SplitAxis::Horizontal => x - (r.x + r.width * 0.5),
                    SplitAxis::Vertical => y - (r.y + r.height * 0.5),
                }),
            },
            _ => return,
        };
        self.input.set_drag_state(Some(drag));
    }

    fn reset_divider(&mut self, id: DividerId) {
        match id {
            DividerId::Sidebar => {
                let logical = self.session.config().sidebar_width_px;
                let dock = self.dock.sidebar_dock_mut();
                dock.set_width_logical(if dock.min_width_px < 100.0 {
                    DEFAULT_CELLS
                } else {
                    logical
                });
            }
            DividerId::BottomDock => {
                let logical = self.session.config().terminal.default_height_px;
                self.dock.bottom_panel_mut().saved_restore_height = None;
                let dock = self.dock.bottom_dock_mut();
                if dock.min_height_px >= 20.0 {
                    dock.set_height_logical(logical);
                }
            }
            DividerId::Pane(node) => {
                self.workspace.set_split_ratio(node, 0.5);
            }
        }
    }

    /// Moves the side bar edge to `x`, closing or reopening it at the threshold.
    pub(super) fn drag_sidebar(&mut self, x: f32, bounds: Rect, grab: f32, start_width: f32) {
        let scale = self.divider_scale();
        let edge = x - grab;
        let open = {
            let dock = self.dock.sidebar_dock_mut();
            let open = (edge - bounds.x) / scale >= dock.min_width_px * COLLAPSE_FRACTION;
            dock.set_visible(open);
            if open {
                dock.resize_from_pointer_x_in_bounds(edge, bounds, scale);
            } else {
                // Opening it later brings back the width it had before this drag.
                dock.set_width_logical(start_width);
            }
            open
        };
        if !open {
            self.leave_hidden_sidebar();
        }
    }

    /// Returns keyboard focus to the editor after the side bar closes.
    pub(super) fn leave_hidden_sidebar(&mut self) {
        let in_sidebar = match self.input.focus() {
            FocusTarget::Sidebar | FocusTarget::Scm | FocusTarget::Extensions => true,
            FocusTarget::WorkspaceSearch => {
                self.dock.workspace_search().location() == WorkspaceSearchLocation::Sidebar
            }
            _ => false,
        };
        if in_sidebar {
            self.dock.file_tree_mut().clear_filter();
            self.input.set_focus(FocusTarget::Editor);
        }
    }

    /// Divider under the pointer or being dragged.
    #[must_use]
    pub const fn hovered_divider(&self) -> Option<DividerId> {
        self.input.hovered_divider()
    }

    /// Line drawn over the divider in use, so the grab area is visible.
    pub(super) fn divider_highlight(&self, metrics: &ChromeMetrics) -> Option<DividerHighlight> {
        if metrics.cell_mode {
            return None;
        }
        let dragged = self.input.drag_state().and_then(DividerId::of_drag);
        let hovered = self
            .input
            .drag_state()
            .is_none()
            .then(|| self.input.hovered_divider())
            .flatten();
        let id = dragged.or(hovered)?;
        let hit = self.input.hit_layout().divider_rect(id)?;
        let t = (HIGHLIGHT_PX * metrics.effective_scale).round().max(2.0);
        let rect = if hit.width < hit.height {
            Rect::new(
                (hit.x + (hit.width - t) * 0.5).round(),
                hit.y,
                t,
                hit.height,
            )
        } else {
            Rect::new(
                hit.x,
                (hit.y + (hit.height - t) * 0.5).round(),
                hit.width,
                t,
            )
        };
        let theme = self.session.theme();
        let color = if dragged.is_some() {
            theme.style(ThemeRole::TabAccent).fg
        } else {
            let mut c = theme.style(ThemeRole::GutterFg).fg;
            c.a = 0xA0;
            c
        };
        Some(DividerHighlight { rect, color })
    }
}
