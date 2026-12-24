//! Emissão dos overlays flutuantes (Find/Replace, paletas, cartões LSP e diálogos) nos
//! mesmos 2 draw calls instanciados do restante da cena.

use koda_core::chrome_layout::CONTROL_CORNER_RADIUS_PX;
use koda_core::{
    CompletionOverlayFrame, DirtyConfirmOverlayFrame, FileOpPromptFrame, FindReplaceOverlayFrame,
    HoverCardFrame, OverlayButtonId, OverlayButtonVisual, PaneConflictBannerFrame,
    PathPickerOverlayFrame, PickerItemVisual, PickerOverlayFrame, Rect, RenameOverlayFrame, Rgba8,
    SignatureHelpCardFrame,
};

use crate::icons::IconId;
use crate::label::Align;
use crate::primitives::QuadInstance;
use crate::scene::SceneBuilder;
use crate::text::{FontStyleKey, TextSystem};

/// Recuo horizontal do conteúdo de uma linha de lista flutuante.
const ROW_PAD_X: f32 = 10.0;
/// Folga entre o rótulo e o detalhe alinhado à direita.
const DETAIL_GAP: f32 = 12.0;

const UI: FontStyleKey = FontStyleKey::UI;
const UI_BOLD: FontStyleKey = FontStyleKey::UI_BOLD;
const CODE: FontStyleKey = FontStyleKey::code(false);

/// Ícone que substitui o rótulo textual de um botão compacto.
const fn button_icon(id: OverlayButtonId) -> Option<IconId> {
    match id {
        OverlayButtonId::FindPrev => Some(IconId::ArrowUp),
        OverlayButtonId::FindNext => Some(IconId::ArrowDown),
        OverlayButtonId::FindClose => Some(IconId::Close),
        _ => None,
    }
}

/// `r` recuado `left` e `right` pixels nas laterais.
fn inset_x(r: Rect, left: f32, right: f32) -> Rect {
    Rect::new(r.x + left, r.y, (r.width - left - right).max(0.0), r.height)
}

impl SceneBuilder {
    fn overlay_sf(&self) -> f32 {
        self.scale_factor.max(1.0)
    }

    pub(crate) fn emit_find_replace_overlay(
        &mut self,
        find: &FindReplaceOverlayFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        self.emit_popover_surface(find.bounds, find.bg, find.border_color, self.overlay_sf());
        self.emit_mini_input_occluded(&find.query_input, text, lcd, false);
        if let Some(ref repl) = find.replace_input {
            self.emit_mini_input_occluded(repl, text, lcd, false);
        }
        self.emit_label(
            text,
            &find.counter_text,
            UI,
            find.counter_rect,
            Align::Center,
            find.counter_fg,
            lcd,
            false,
        );
        self.emit_overlay_buttons(&find.buttons, text, lcd);
    }

    pub(crate) fn emit_picker_overlay(
        &mut self,
        picker: &PickerOverlayFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let sf = self.overlay_sf();
        self.emit_popover_surface(picker.bounds, picker.bg, picker.border_color, sf);
        self.emit_mini_input_occluded(&picker.input, text, lcd, false);
        self.emit_label(
            text,
            &picker.status_text,
            UI,
            inset_x(picker.status_rect, 0.0, 4.0 * sf),
            Align::Right,
            picker.status_fg,
            lcd,
            false,
        );
        for item in &picker.items {
            self.emit_picker_item_row(item, text, lcd);
        }
    }

    fn emit_row_bg(&mut self, r: Rect, bg: Option<Rgba8>) {
        if let Some(bg) = bg {
            self.quads.push(QuadInstance::rounded(
                r.x,
                r.y,
                r.width,
                r.height,
                bg,
                CONTROL_CORNER_RADIUS_PX,
            ));
        }
    }

    fn emit_picker_item_row(&mut self, item: &PickerItemVisual, text: &mut TextSystem, lcd: bool) {
        let sf = self.overlay_sf();
        self.emit_row_bg(item.rect, item.bg);
        let mut content = inset_x(item.rect, ROW_PAD_X * sf, ROW_PAD_X * sf);
        if let Some(detail) = item.detail.as_deref().filter(|d| !d.is_empty()) {
            let used = self.emit_label(
                text,
                detail,
                UI,
                content,
                Align::Right,
                item.detail_fg,
                lcd,
                false,
            );
            content.width = (content.width - used - DETAIL_GAP * sf).max(0.0);
        }
        self.emit_matched_label(
            &item.label,
            &item.match_indices,
            true,
            content,
            [item.fg, item.match_fg],
            text,
            lcd,
        );
    }

    /// Rótulo com as letras casadas pela busca em destaque.
    #[expect(clippy::too_many_arguments)]
    fn emit_matched_label(
        &mut self,
        label: &str,
        match_indices: &[u32],
        ui: bool,
        r: Rect,
        [fg, match_fg]: [Rgba8; 2],
        text: &mut TextSystem,
        lcd: bool,
    ) {
        if match_indices.is_empty() {
            let style = if ui { UI } else { CODE };
            self.emit_label(text, label, style, r, Align::Left, fg, lcd, false);
        } else if !r.is_empty() {
            let baseline_y = text.baseline_in(r, ui);
            self.emit_fuzzy_highlighted_label_occluded(
                label,
                match_indices,
                ui,
                r.x,
                baseline_y,
                fg,
                match_fg,
                r,
                text,
                lcd,
                false,
            );
        }
    }

    pub(crate) fn emit_completion_overlay(
        &mut self,
        comp: &CompletionOverlayFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let sf = self.overlay_sf();
        self.emit_popover_surface(comp.bounds, comp.bg, comp.border_color, sf);
        let badge_w = (text.metrics().cell_width * 5.2).max(38.0 * sf).round();
        let pad = 8.0 * sf;

        for item in &comp.items {
            self.emit_row_bg(item.rect, item.bg);
            let badge = Rect::new(item.rect.x + pad, item.rect.y, badge_w, item.rect.height);
            self.emit_label(
                text,
                &item.kind_badge,
                CODE,
                badge,
                Align::Left,
                item.badge_fg,
                lcd,
                false,
            );
            let mut content = inset_x(item.rect, pad + badge_w, pad);
            if let Some(detail) = item.detail.as_deref().filter(|d| !d.is_empty()) {
                // O nome da sugestão tem prioridade sobre a assinatura.
                let half = content.width * 0.5;
                let detail_rect = inset_x(content, half, 0.0);
                let used = self.emit_label(
                    text,
                    detail,
                    CODE,
                    detail_rect,
                    Align::Right,
                    item.detail_fg,
                    lcd,
                    false,
                );
                content.width = (content.width - used - DETAIL_GAP * sf).max(0.0);
            }
            self.emit_matched_label(
                &item.label,
                &item.match_indices,
                false,
                content,
                [item.fg, item.match_fg],
                text,
                lcd,
            );
        }

        if let (Some(footer_text), Some(footer_rect)) = (&comp.footer_detail, comp.footer_rect) {
            self.quads.push(QuadInstance::solid(
                comp.bounds.x + pad,
                footer_rect.y - 1.0,
                (comp.bounds.width - pad * 2.0).max(0.0),
                1.0,
                comp.border_color,
            ));
            self.emit_label(
                text,
                footer_text,
                CODE,
                inset_x(footer_rect, pad, pad),
                Align::Left,
                comp.footer_fg,
                lcd,
                false,
            );
        }
    }

    pub(crate) fn emit_hover_card(
        &mut self,
        hover: &HoverCardFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let sf = self.overlay_sf();
        self.emit_popover_surface(hover.bounds, hover.bg, hover.border_color, sf);
        for line in &hover.lines {
            if line.is_code {
                self.quads.push(QuadInstance::solid(
                    line.rect.x - 2.0 * sf,
                    line.rect.y,
                    line.rect.width + 4.0 * sf,
                    line.rect.height,
                    hover.code_bg,
                ));
            }
            let style = if line.is_code { CODE } else { UI };
            self.emit_label(
                text,
                &line.text,
                style,
                line.rect,
                Align::Left,
                line.fg,
                lcd,
                false,
            );
        }
    }

    pub(crate) fn emit_signature_help_card(
        &mut self,
        sig: &SignatureHelpCardFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        self.emit_popover_surface(sig.bounds, sig.bg, sig.border_color, self.overlay_sf());

        let label = sig.signature_label.as_str();
        let (a, b) = sig
            .active_param_byte_range
            .filter(|&(a, b)| a < b && label.get(a..b).is_some())
            .unwrap_or((label.len(), label.len()));
        let mut rest = sig.signature_rect;
        for (segment, color, bold) in [
            (&label[..a], sig.fg, false),
            (&label[a..b], sig.active_param_fg, true),
            (&label[b..], sig.fg, false),
        ] {
            let style = FontStyleKey::code(bold);
            let used = self.emit_label(text, segment, style, rest, Align::Left, color, lcd, false);
            rest = inset_x(rest, used, 0.0);
        }

        if let (Some(doc_line), Some(doc_rect)) = (&sig.doc_line, sig.doc_rect) {
            self.emit_label(
                text,
                doc_line,
                UI,
                doc_rect,
                Align::Left,
                sig.doc_fg,
                lcd,
                false,
            );
        }
    }

    pub(crate) fn emit_rename_overlay(
        &mut self,
        rename: &RenameOverlayFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let sf = self.overlay_sf();
        self.emit_popover_surface(rename.bounds, rename.bg, rename.border_color, sf);
        self.emit_label(
            text,
            &rename.title,
            UI,
            rename.title_rect,
            Align::Left,
            rename.title_fg,
            lcd,
            false,
        );
        self.emit_mini_input_occluded(&rename.input, text, lcd, false);
    }

    pub(crate) fn emit_file_op_prompt_overlay(
        &mut self,
        prompt: &FileOpPromptFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let sf = self.overlay_sf();
        self.emit_popover_surface(prompt.bounds, prompt.bg, prompt.border_color, sf);
        for (label, style, r, color) in [
            (
                prompt.title.as_str(),
                UI_BOLD,
                prompt.title_rect,
                prompt.title_fg,
            ),
            (
                prompt.message.as_str(),
                UI,
                prompt.message_rect,
                prompt.message_fg,
            ),
        ] {
            self.emit_label(text, label, style, r, Align::Left, color, lcd, false);
        }
        if let Some(ref input) = prompt.input {
            self.emit_mini_input_occluded(input, text, lcd, false);
        }
        if let (Some(error), Some(r)) = (&prompt.error, prompt.error_rect) {
            self.emit_label(text, error, UI, r, Align::Left, prompt.error_fg, lcd, false);
        }
        self.emit_overlay_buttons(&prompt.buttons, text, lcd);
    }

    pub(crate) fn emit_dirty_confirm_overlay(
        &mut self,
        dc: &DirtyConfirmOverlayFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        self.emit_popover_surface(dc.bounds, dc.bg, dc.border_color, self.overlay_sf());
        for (label, style, r, color) in [
            (dc.title.as_str(), UI_BOLD, dc.title_rect, dc.title_fg),
            (dc.message.as_str(), UI, dc.message_rect, dc.message_fg),
        ] {
            self.emit_label(text, label, style, r, Align::Left, color, lcd, false);
        }
        self.emit_overlay_buttons(&dc.buttons, text, lcd);
    }

    pub(crate) fn emit_path_picker_overlay(
        &mut self,
        pp: &PathPickerOverlayFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let sf = self.overlay_sf();
        self.emit_popover_surface(pp.bounds, pp.bg, pp.border_color, sf);
        let status_rect = inset_x(pp.status_rect, 0.0, 4.0 * sf);
        for (label, style, r, align, color) in [
            (
                pp.title.as_str(),
                UI_BOLD,
                pp.title_rect,
                Align::Left,
                pp.title_fg,
            ),
            (
                pp.status_text.as_str(),
                UI,
                status_rect,
                Align::Right,
                pp.status_fg,
            ),
        ] {
            self.emit_label(text, label, style, r, align, color, lcd, false);
        }
        self.emit_mini_input_occluded(&pp.input, text, lcd, false);
        if let (Some(error), Some(r)) = (&pp.error, pp.error_rect) {
            self.emit_label(text, error, UI, r, Align::Left, pp.error_fg, lcd, false);
        }
        for item in &pp.items {
            self.emit_picker_item_row(item, text, lcd);
        }
        self.emit_overlay_buttons(&pp.buttons, text, lcd);
    }

    pub(crate) fn emit_pane_conflict_banner(
        &mut self,
        banner: &PaneConflictBannerFrame,
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let b = banner.bounds;
        if b.is_empty() {
            return;
        }
        self.quads
            .push(QuadInstance::solid(b.x, b.y, b.width, b.height, banner.bg));
        self.quads.push(QuadInstance::solid(
            b.x,
            (b.bottom() - 1.0).max(b.y),
            b.width,
            1.0,
            banner.border_color,
        ));
        self.emit_label(
            text,
            banner.message,
            UI,
            banner.message_rect,
            Align::Left,
            banner.fg,
            lcd,
            false,
        );
        let count = usize::from(banner.button_count).min(banner.buttons.len());
        for btn in &banner.buttons[..count] {
            self.emit_button_surface(btn.rect, btn.bg, btn.border_color);
            self.emit_label(
                text,
                btn.label,
                UI,
                btn.rect,
                Align::Center,
                btn.fg,
                lcd,
                false,
            );
        }
    }

    /// Fundo arredondado com borda de 1 px compartilhado pelos botões de overlay.
    pub(crate) fn emit_button_surface(&mut self, r: Rect, bg: Rgba8, border: Rgba8) {
        if !r.is_empty() {
            self.quads.push(QuadInstance::bordered(
                [r.x, r.y, r.width, r.height],
                bg,
                border,
                1.0,
                CONTROL_CORNER_RADIUS_PX,
            ));
        }
    }

    fn emit_overlay_buttons(
        &mut self,
        buttons: &[OverlayButtonVisual],
        text: &mut TextSystem,
        lcd: bool,
    ) {
        let icon_size = (16.0 * self.overlay_sf()).round();
        for btn in buttons {
            let r = btn.rect;
            if let Some(icon) = button_icon(btn.id) {
                let (cx, cy) = (r.x + r.width * 0.5, r.y + r.height * 0.5);
                self.emit_icon(text, icon, cx, cy, icon_size, btn.fg, r, false);
                continue;
            }
            self.emit_button_surface(r, btn.bg, btn.border_color);
            let style = FontStyleKey::ui(btn.is_active);
            self.emit_label(
                text,
                &btn.label,
                style,
                r,
                Align::Center,
                btn.fg,
                lcd,
                false,
            );
        }
    }
}
