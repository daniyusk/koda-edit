//! Preparação de layout e retorno geométrico imutável da aba Agents.
use koda_agent_ui::{Advances, ResizeAxis, Targets, View};
use koda_core::{Rect, RenderFrame};

use crate::TextSystem;

/// Resultado geométrico produzido por [`crate::SceneBuilder::render_agents`] sem mutar [`View`].
///
/// Reutilizado entre frames pelo host (`koda-app`) para preservar alocações em zero.
#[derive(Debug, Default)]
pub struct AgentPaintFeedback {
    /// Alvos clicáveis da última pintura.
    pub targets: Targets,
    /// Zonas interativas de redimensionamento da sidebar e do compositor.
    pub resize_zones: Vec<(Rect, ResizeAxis)>,
    /// Retângulo do cursor de texto para ancoragem do IME.
    pub cursor: Rect,
    /// Retângulo do menu suspenso de modelos, se aberto.
    pub popup_rect: Rect,
    /// Retângulo da barra lateral de sessões, se visível.
    pub sidebar_rect: Rect,
    /// Scroll da conversa limitado ao intervalo válido, quando recalculado.
    pub clamped_scroll: Option<usize>,
    /// Scroll do menu de modelos limitado ao intervalo válido, quando aberto.
    pub clamped_model_scroll: Option<usize>,
    /// Scroll da lista de sessões limitado ao intervalo válido, quando visível.
    pub clamped_sidebar_scroll: Option<usize>,
    /// Posição de cursor resolvida a partir de um [`koda_agent_ui::CaretMove`] pendente.
    pub resolved_caret: Option<(usize, bool)>,
    /// Solicita fechar a gaveta lateral quando a janela fica estreita demais.
    pub clear_sidebar_overlay: bool,
}

impl AgentPaintFeedback {
    /// Reinicia o feedback para um novo frame preservando a capacidade alocada.
    pub fn reset(&mut self) {
        self.targets.clear();
        self.resize_zones.clear();
        self.cursor = Rect::default();
        self.popup_rect = Rect::default();
        self.sidebar_rect = Rect::default();
        self.clamped_scroll = None;
        self.clamped_model_scroll = None;
        self.clamped_sidebar_scroll = None;
        self.resolved_caret = None;
        self.clear_sidebar_overlay = false;
    }

    /// Aplica os resultados geométricos sobre `view` fora do passe de pintura.
    pub fn apply_to(&mut self, view: &mut View) {
        core::mem::swap(&mut view.targets, &mut self.targets);
        core::mem::swap(&mut view.resize_zones, &mut self.resize_zones);
        view.cursor = self.cursor;
        view.popup_rect = self.popup_rect;
        view.sidebar_rect = self.sidebar_rect;
        if let Some(scroll) = self.clamped_scroll {
            view.scroll = scroll;
        }
        if let Some(scroll) = self.clamped_model_scroll {
            view.model_scroll = scroll;
        }
        if let Some(scroll) = self.clamped_sidebar_scroll {
            view.sidebar_scroll = scroll;
        }
        if let Some((offset, extend)) = self.resolved_caret.take() {
            view.pointer = None;
            view.place(offset, extend);
        }
        if self.clear_sidebar_overlay {
            view.sidebar_overlay = false;
        }
    }
}

/// Atualiza métricas responsivas, tabela de avanços e quebra de linhas de `view`
/// **antes** do passe de renderização imutável [`crate::SceneBuilder::render_agents`].
pub fn prepare_agents_view(view: &mut View, frame: &RenderFrame, text: &mut TextSystem) {
    let s = frame.chrome.effective_scale.max(1.0);
    let w = frame.viewport_px.0 / s;
    let compact = w < 680.;
    view.drawer_width = (w - 44.).clamp(216., 288.);
    if view.compact != compact {
        view.compact = compact;
        view.sidebar_overlay = false;
        view.skip_motion();
    }
    view.settle_if_needed();

    let font_gen = text.generation();
    let key = [
        (font_gen & 0xFFFF_FFFF) as u32,
        (font_gen >> 32) as u32,
        text.metrics().cell_width.to_bits(),
    ];
    if view.font_key != key {
        view.font_key = key;
        let ascii = text.ascii_ui_advances();
        let other = (ascii[usize::from(b'n')].max(text.metrics().cell_width) * 1.08).max(1.0);
        let mono = text.metrics().cell_width.max(1.0);
        view.set_advances(Advances { ascii, other, mono });
    }

    let shown = view
        .sidebar_shown()
        .min(w * if compact { 0.9 } else { 0.5 });
    let main_x = if compact { 0. } else { shown.round() };
    let main_w = w - main_x;
    let pad = if main_w < 520. { 14. } else { 32. };
    let col_w = (main_w - pad * 2.).clamp(1., 760.);
    if !view.entries.is_empty() {
        view.reflow_to((col_w - 28.) * s);
    }
}
