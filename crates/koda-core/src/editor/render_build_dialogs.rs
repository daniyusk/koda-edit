//! Construção zero-alloc dos quadros visuais e hit-targets de
//! [`OverlayKind::DirtyConfirm`] e [`OverlayKind::PathPicker`].

use crate::i18n::tr_static;
use compact_str::CompactString;
use koda_text::TextMeasurer;

use crate::chrome_layout::{
    ChromeMetrics, compute_dirty_confirm_overlay_geometry, compute_path_picker_overlay_geometry,
};
use crate::hit_test::{HitTarget, OverlayButtonId};
use crate::overlay::OverlayKind;
use crate::pending_close::DirtyConfirmChoice;
use crate::render_frame::{OverlayButtonVisual, OverlayFrame, Rect};
use crate::theme::ThemeRole;

use super::EditorCore;
use super::render_build::{build_recycled_picker_item_visual, update_mini_input_visual_with};

impl EditorCore {
    /// Constrói o quadro visual do modal `OverlayKind::DirtyConfirm` reutilizando o pool do `FrameScratch`.
    pub(crate) fn build_dirty_confirm_overlay(
        &mut self,
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
    ) -> Option<OverlayFrame> {
        let dc = self.overlays.dirty_confirm()?;
        let button_labels = DirtyConfirmChoice::ALL.map(|c| tr_static(c.label()));
        let geom = compute_dirty_confirm_overlay_geometry(metrics, workspace_rect, button_labels)?;

        let theme = self.session.theme();
        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let border_color = theme.style(ThemeRole::OverlayBorder).fg;
        let active_border = theme.style(ThemeRole::TabAccent).fg;
        let btn_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let selected_bg = theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg);
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let muted_fg = theme.style(ThemeRole::TabInactiveFg).fg;

        let button_ids = [
            OverlayButtonId::DirtyConfirmSave,
            OverlayButtonId::DirtyConfirmSaveAll,
            OverlayButtonId::DirtyConfirmDontSave,
            OverlayButtonId::DirtyConfirmCancel,
        ];

        let hit_layout = self.input.hit_layout_mut();
        hit_layout.push_overlay(workspace_rect, HitTarget::PickerBackdrop);
        hit_layout.push_overlay(geom.bounds, HitTarget::OverlayPanel);

        let mut frame = self.scratch.take_dirty_confirm_overlay();
        frame.bounds = geom.bounds;
        frame.bg = bg;
        frame.border_color = border_color;
        frame.title.clear();
        frame.title.push_str(&dc.title);
        frame.title_rect = geom.title_rect;
        frame.title_fg = fg;
        if frame.message != dc.message {
            frame.message.clear();
            frame.message.push_str(&dc.message);
        }
        frame.message_rect = geom.message_rect;
        frame.message_fg = muted_fg;

        for (i, choice) in DirtyConfirmChoice::ALL.iter().enumerate() {
            let rect = geom.buttons[i];
            let id = button_ids[i];
            let is_active = dc.focused == *choice;
            hit_layout.push_overlay(rect, HitTarget::OverlayButton(id));
            frame.buttons[i] = OverlayButtonVisual {
                id,
                rect,
                label: CompactString::const_new(tr_static(choice.label())),
                is_active,
                bg: if is_active { selected_bg } else { btn_bg },
                border_color: if is_active {
                    active_border
                } else {
                    border_color
                },
                fg,
            };
        }

        Some(OverlayFrame::DirtyConfirm(frame))
    }

    /// Constrói o quadro visual do seletor modal headless `OverlayKind::PathPicker` sem alocações em regime estacionário.
    pub(crate) fn build_path_picker_overlay(
        &mut self,
        metrics: &ChromeMetrics,
        workspace_rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<OverlayFrame> {
        let pp = self.overlays.path_picker()?;
        let geom = compute_path_picker_overlay_geometry(
            metrics,
            workspace_rect,
            pp.picker.items.len(),
            pp.error.is_some(),
            &pp.confirm_label,
        )?;
        let bounds = geom.bounds;

        let theme = self.session.theme();
        let bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        let border = theme.style(ThemeRole::OverlayBorder).fg;
        let active_border = theme.style(ThemeRole::TabAccent).fg;
        let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let sel_bg = theme.bg_or_fg(ThemeRole::OverlayItemSelectedBg);
        let fg = theme.style(ThemeRole::EditorFg).fg;
        let match_fg = theme.style(ThemeRole::OverlayMatchFg).fg;
        let detail_fg = theme.style(ThemeRole::TabInactiveFg).fg;
        let error_fg = theme.style(ThemeRole::ErrorFg).fg;

        let visible_count = pp
            .picker
            .items
            .len()
            .saturating_sub(pp.picker.scroll_offset)
            .min(geom.max_visible_rows);

        let hit_layout = self.input.hit_layout_mut();
        hit_layout.push_overlay(workspace_rect, HitTarget::PickerBackdrop);
        hit_layout.push_overlay(bounds, HitTarget::OverlayPanel);

        let mut frame = self.scratch.take_path_picker_overlay();
        frame.bounds = bounds;
        frame.bg = bg;
        frame.border_color = border;
        frame.title.clear();
        frame.title.push_str(&pp.title);
        frame.title_rect = geom.title_rect;
        frame.title_fg = fg;

        update_mini_input_visual_with(
            &mut frame.input,
            theme,
            metrics,
            &pp.picker.input,
            geom.input_box,
            true,
            input_bg,
            active_border,
            fg,
            detail_fg,
            measurer,
        );
        hit_layout.push_overlay(
            frame.input.box_rect,
            HitTarget::PathPickerInput {
                text_rect: frame.input.text_rect,
            },
        );

        if frame.status_text != pp.status_text {
            frame.status_text.clear();
            frame.status_text.push_str(&pp.status_text);
        }
        frame.status_rect = geom.status_rect;
        frame.status_fg = detail_fg;
        frame.error = pp.error.clone();
        frame.error_rect = geom.error_rect;
        frame.error_fg = error_fg;

        for row_i in 0..visible_count {
            let abs_idx = pp.picker.scroll_offset + row_i;
            let Some(item) = pp.picker.items.get(abs_idx) else {
                break;
            };
            let item_rect = Rect::new(
                geom.item_x,
                geom.list_y + (row_i as f32) * geom.item_h,
                geom.item_w,
                geom.item_h,
            );
            let is_selected = abs_idx == pp.picker.selected_index;
            hit_layout.push_overlay(item_rect, HitTarget::PathPickerItem(abs_idx));
            let vis = build_recycled_picker_item_visual(
                &mut self.scratch,
                abs_idx,
                item_rect,
                item,
                is_selected,
                sel_bg,
                fg,
                match_fg,
                detail_fg,
            );
            frame.items.push(vis);
        }

        let hidden_label = if metrics.cell_mode {
            CompactString::const_new(tr_static("Hidden"))
        } else if pp.show_hidden {
            CompactString::const_new(tr_static("Hide .*"))
        } else {
            CompactString::const_new(tr_static("Show .*"))
        };
        let specs = [
            (
                OverlayButtonId::PathPickerToggleHidden,
                hidden_label,
                pp.show_hidden,
            ),
            (
                OverlayButtonId::PathPickerConfirm,
                pp.confirm_label.clone(),
                true,
            ),
            (
                OverlayButtonId::PathPickerCancel,
                CompactString::const_new(tr_static("Cancel")),
                false,
            ),
        ];
        for (i, (id, label, is_active)) in specs.into_iter().enumerate() {
            let rect = geom.buttons[i];
            hit_layout.push_overlay(rect, HitTarget::OverlayButton(id));
            frame.buttons[i] = OverlayButtonVisual {
                id,
                rect,
                label,
                is_active,
                bg: if is_active { sel_bg } else { input_bg },
                border_color: if is_active { active_border } else { border },
                fg,
            };
        }

        Some(OverlayFrame::PathPicker(frame))
    }
}

/// Garante alinhamento com [`OverlayKind::DirtyConfirm`] / [`OverlayKind::PathPicker`].
const _: fn(OverlayKind) -> bool =
    |k| matches!(k, OverlayKind::DirtyConfirm | OverlayKind::PathPicker);
