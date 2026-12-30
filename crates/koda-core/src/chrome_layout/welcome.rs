//! Geometria pura da tela inicial exibida sobre um documento vazio sem caminho.

use crate::render_frame::Rect;

use super::ChromeMetrics;

/// Máximo de workspaces recentes listados na tela inicial.
pub const MAX_WELCOME_RECENTS: usize = 5;

/// Quantidade de ações primárias da tela inicial.
pub const WELCOME_ACTION_COUNT: usize = 3;

/// Retângulos resolvidos da tela inicial.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WelcomeLayout {
    /// Marca `K` (largura `0.0` quando a área é baixa demais).
    pub logo: Rect,
    /// Linha do título.
    pub title: Rect,
    /// Linha do subtítulo.
    pub subtitle: Rect,
    /// Botões `Open Folder`, `Open File`, `New Text File`.
    pub actions: [Rect; WELCOME_ACTION_COUNT],
    /// Cabeçalho da seção `Recent` (largura `0.0` sem recentes).
    pub recent_header: Rect,
    /// Linhas de workspaces recentes (apenas `recent_count` válidas).
    pub recents: [Rect; MAX_WELCOME_RECENTS],
    /// Quantidade de linhas recentes que couberam na área.
    pub recent_count: usize,
}

/// Calcula a tela inicial centralizada em `area` com até `recents` entradas recentes.
#[must_use]
pub fn compute_welcome_layout(
    metrics: &ChromeMetrics,
    area: Rect,
    recents: usize,
) -> WelcomeLayout {
    let s = metrics.effective_scale;
    let width = (384.0 * s)
        .min((area.width - 32.0 * s).max(area.width * 0.8))
        .floor();
    let x = (area.x + (area.width - width) * 0.5).round();
    let gap = (4.0 * s).round();
    let line = metrics.line_height.max(20.0 * s).ceil();
    let row = (44.0 * s)
        .max(line + 14.0 * s)
        .ceil()
        .min(((area.height - 2.0 * gap) / 3.0).floor().max(0.0));
    let actions_h = 3.0 * row + 2.0 * gap;
    let mut free = (area.height - actions_h - 24.0 * s).max(0.0);
    let side = (64.0 * s).round();
    let title_w = (100.0 * s).round();
    let brand_w = side + (16.0 * s).round() + title_w;
    let show_brand = width >= side && free >= side + 24.0 * s;
    let show_title = show_brand && width >= brand_w;
    if show_brand {
        free -= side + 24.0 * s;
    }
    let show_subtitle = show_title && width >= 280.0 * s && free >= line + 14.0 * s;
    if show_subtitle {
        free -= line + 14.0 * s;
    }
    let recent_h = (34.0 * s).max(line + 8.0 * s).ceil();
    let recent_gap = (20.0 * s).round();
    let available = ((free - recent_gap) / recent_h).floor().max(0.0) as usize;
    let recent_count = recents
        .min(MAX_WELCOME_RECENTS)
        .min(available.saturating_sub(1));
    if recent_count > 0 {
        free -= recent_gap + (recent_count + 1) as f32 * recent_h;
    }

    let mut y =
        area.y + ((area.height - actions_h).clamp(0.0, 24.0 * s) * 0.5 + free * 0.45).floor();
    let mut logo = Rect::default();
    let mut title = Rect::default();
    let mut subtitle = Rect::default();
    if show_brand {
        let group = if show_title { brand_w } else { side };
        let left = (x + (width - group) * 0.5).round();
        logo = Rect::new(left, y, side, side);
        if show_title {
            title = Rect::new(left + group - title_w, y, title_w, side);
        }
        y += side;
        if show_subtitle {
            y += 14.0 * s;
            subtitle = Rect::new(x, y, width, line);
            y += line;
        }
        y += 24.0 * s;
    }
    let actions = std::array::from_fn(|i| Rect::new(x, y + i as f32 * (row + gap), width, row));
    y += actions_h;
    let mut recent_header = Rect::default();
    let mut rows = [Rect::default(); MAX_WELCOME_RECENTS];
    if recent_count > 0 {
        y += recent_gap;
        recent_header = Rect::new(x, y, width, recent_h);
        for slot in rows.iter_mut().take(recent_count) {
            y += recent_h;
            *slot = Rect::new(x, y, width, recent_h);
        }
    }
    WelcomeLayout {
        logo,
        title,
        subtitle,
        actions,
        recent_header,
        recents: rows,
        recent_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welcome_controls_fit_the_viewport_at_all_scales() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let m = ChromeMetrics {
                effective_scale: scale,
                ..ChromeMetrics::default()
            };
            for (width, height) in [
                (260.0, 130.0),
                (320.0, 600.0),
                (390.0, 760.0),
                (900.0, 920.0),
            ] {
                let area = Rect::new(47.0, 31.0, width, height);
                let w = compute_welcome_layout(&m, area, 99);
                assert!(w.recent_count <= MAX_WELCOME_RECENTS);
                assert_eq!(w.recent_count == 0, w.recent_header.is_empty());
                if !w.title.is_empty() {
                    assert!(w.title.x > w.logo.right());
                    assert!(w.title.right() <= area.right());
                }
                let mut bottom = area.y;
                for r in [w.logo, w.subtitle]
                    .into_iter()
                    .chain(w.actions)
                    .chain([w.recent_header])
                    .chain(w.recents)
                {
                    if r.is_empty() {
                        continue;
                    }
                    assert!(r.x >= area.x && r.right() <= area.right());
                    assert!(r.y >= bottom && r.bottom() <= area.bottom());
                    bottom = r.bottom();
                }
                assert!(w.actions.iter().all(|r| !r.is_empty()));
            }
        }
    }

    #[test]
    fn short_area_drops_logo_and_recents_but_keeps_actions() {
        let m = ChromeMetrics::default();
        let tall = compute_welcome_layout(&m, Rect::new(0.0, 0.0, 900.0, 800.0), 3);
        assert!(tall.logo.width > 0.0);
        assert_eq!(tall.recent_count, 3);
        let short = compute_welcome_layout(&m, Rect::new(0.0, 0.0, 900.0, 200.0), 3);
        assert_eq!(short.logo.width, 0.0);
        assert!(short.actions[2].bottom() <= 200.0 + 1.0);
    }
}
