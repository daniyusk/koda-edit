//! Faixa à direita do código, reservada pelo host para um painel próprio.
//!
//! O núcleo só conhece a medida: abas, painéis BSP e painel inferior se reorganizam ao
//! lado dela. O conteúdo é desenhado e operado por quem a reservou.

use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Largura lógica mínima do código ao lado da faixa.
pub const RIGHT_DOCK_MIN_CODE_PX: f32 = 340.0;
/// Espaço lógico mínimo para a faixa ser útil. Abaixo disso ela não aparece.
pub const RIGHT_DOCK_MIN_PX: f32 = 300.0;

/// Separa `requested` pixels físicos à direita de `workspace`.
///
/// `sidebar_w` é a largura já ocupada à esquerda. Quando não cabem o código e a faixa,
/// devolve a área inteira e `None`, para o host decidir outra apresentação.
#[must_use]
pub fn split_right_dock(
    metrics: &ChromeMetrics,
    workspace: Rect,
    sidebar_w: f32,
    requested: f32,
) -> (Rect, Option<Rect>) {
    if metrics.cell_mode || requested < 1.0 || workspace.is_empty() {
        return (workspace, None);
    }
    let sf = metrics.effective_scale.max(1.0);
    let room = workspace.width - sidebar_w - RIGHT_DOCK_MIN_CODE_PX * sf;
    if room < RIGHT_DOCK_MIN_PX * sf {
        return (workspace, None);
    }
    let w = requested.min(room).round();
    let left = Rect::new(
        workspace.x,
        workspace.y,
        workspace.width - w,
        workspace.height,
    );
    let dock = Rect::new(left.right(), workspace.y, w, workspace.height);
    (left, Some(dock))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_takes_the_requested_width_and_never_crushes_the_code() {
        let m = ChromeMetrics::default();
        let area = Rect::new(52.0, 40.0, 1228.0, 700.0);
        let (code, dock) = split_right_dock(&m, area, 212.0, 384.0);
        let dock = dock.expect("há espaço");
        assert_eq!(dock.width, 384.0);
        assert_eq!(code.right(), dock.x);
        assert_eq!(dock.right(), area.right());

        let (code, dock) = split_right_dock(&m, area, 212.0, 5000.0);
        assert_eq!(code.width - 212.0, RIGHT_DOCK_MIN_CODE_PX);
        assert!(dock.is_some());

        let narrow = Rect::new(0.0, 40.0, 640.0, 700.0);
        assert_eq!(split_right_dock(&m, narrow, 212.0, 384.0), (narrow, None));
        assert_eq!(split_right_dock(&m, area, 212.0, 0.0), (area, None));
    }
}
