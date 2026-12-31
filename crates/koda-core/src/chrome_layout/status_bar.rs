//! Formatação pura e zero-alocação da barra de status ([`StatusBarFrame`]).
//!
//! Unifica o conteúdo exibido por GPU (`koda-render`) e TUI (`koda-tui`),
//! garantindo exibição consistente de progresso Tier 2 (`indexing_state`),
//! branch Git, status de arquivo modificado, contagem de erros LSP, chords e cursor.

use core::fmt::Write as _;

use crate::document::Tier2IndexingState;
use crate::i18n::tr;
use crate::render_frame::{Rect, StatusBarFrame};

use super::ChromeMetrics;

/// Preenche `left_out` e `right_out` reutilizando sua capacidade pré-alocada
/// (0 alocações por frame em regime estacionário).
pub fn format_status_bar_segments(
    status: &StatusBarFrame,
    left_out: &mut String,
    right_out: &mut String,
) {
    format_status_bar_left(status, left_out);
    format_status_bar_right(status, right_out);
}

/// Formata o segmento principal esquerdo da barra de status em `left_out`.
pub fn format_status_bar_left(status: &StatusBarFrame, left_out: &mut String) {
    left_out.clear();
    if let Some(ref branch) = status.git_branch
        && !branch.is_empty()
    {
        let _ = write!(left_out, "[{branch}]  ");
    }
    left_out.push_str(&status.document_name);
    if status.is_modified {
        left_out.push_str(" *");
    }
    write_status_bar_extras(status, left_out);
}

/// Acrescenta a `out` as informações transitórias da barra de status (chord pendente,
/// progresso de indexação Tier 2, diagnósticos LSP, status LSP e preview de link),
/// cada item prefixado por dois espaços (sem limpar `out`, zero alocações em regime).
pub fn write_status_bar_extras(status: &StatusBarFrame, out: &mut String) {
    let left_out = out;
    if let Some(ref chord) = status.pending_chord {
        let _ = write!(left_out, "  [{chord}]");
    }
    match &status.indexing_state {
        Tier2IndexingState::NotApplicable | Tier2IndexingState::Complete => {}
        Tier2IndexingState::InProgress {
            indexed_pieces,
            total_pieces,
        } => {
            let _ = write!(
                left_out,
                "  {} {indexed_pieces}/{total_pieces}",
                tr("Indexing")
            );
        }
        Tier2IndexingState::Failed(msg) => {
            let _ = write!(left_out, "  {}: {msg}", tr("Index error"));
        }
    }
    if !status.diagnostic_counts.is_empty() {
        let c = &status.diagnostic_counts;
        for (n, one, many) in [
            (c.errors, "error", "errors"),
            (c.warnings, "warning", "warnings"),
        ] {
            if n > 0 {
                let _ = write!(left_out, "  {n} {}", tr(if n == 1 { one } else { many }));
            }
        }
    }
    if let Some(ref lsp) = status.lsp_status
        && !lsp.is_empty()
    {
        let _ = write!(left_out, "  [{lsp}]");
    }
    if let Some(ref link) = status.link_preview
        && !link.is_empty()
    {
        let _ = write!(left_out, "  -> {link}");
    }
}

/// Appends `Ln 3, Col 9 (2 cursors)` in the language in use.
pub fn write_cursor_position(status: &StatusBarFrame, out: &mut String) {
    let (line, col) = (status.cursor_line, status.cursor_col);
    let _ = write!(out, "{} {line}, {} {col}", tr("Ln"), tr("Col"));
    if status.cursor_count > 1 {
        let _ = write!(out, " ({} {})", status.cursor_count, tr("cursors"));
    }
}

/// Formata o segmento direito da barra de status (`Ln/Col`, multi-cursor, EOL e sintaxe).
pub fn format_status_bar_right(status: &StatusBarFrame, right_out: &mut String) {
    right_out.clear();
    write_cursor_position(status, right_out);
    let _ = write!(right_out, "  {}", status.line_ending.label());
    if !status.syntax_label.is_empty() {
        let _ = write!(right_out, "  {}", status.syntax_label);
    }
}

/// Segmentos semânticos da barra de status, em ordem visual.
///
/// Esquerda: `Trust → Branch → File → Extras`; direita: `Cursor → Eol → Language`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusSegment {
    /// Aviso de *Workspace Trust* (`Restricted` / `Stale Config`).
    Trust = 0,
    /// Branch ou SHA curto do `HEAD` Git.
    Branch = 1,
    /// Ícone + nome do documento ativo (+ indicador de alterações).
    File = 2,
    /// Informações transitórias (chord, indexação, diagnósticos, LSP, link, erro de config).
    Extras = 3,
    /// `Ln X, Col Y` (+ contagem de cursores).
    Cursor = 4,
    /// Terminação de linha (`LF` / `CRLF`).
    Eol = 5,
    /// Linguagem / modo sintático ativo.
    Language = 6,
}

/// Quantidade total de [`StatusSegment`]s.
pub const STATUS_SEGMENT_COUNT: usize = 7;

impl StatusSegment {
    /// Todos os segmentos em ordem visual.
    pub const ALL: [Self; STATUS_SEGMENT_COUNT] = [
        Self::Trust,
        Self::Branch,
        Self::File,
        Self::Extras,
        Self::Cursor,
        Self::Eol,
        Self::Language,
    ];

    #[inline]
    const fn is_left(self) -> bool {
        (self as u8) <= (Self::Extras as u8)
    }
}

/// Layout resolvido da barra de status: um retângulo por segmento
/// (`Rect::ZERO` quando o segmento está ausente ou foi ocultado por falta de espaço).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatusBarLayout {
    /// Retângulos indexados por `StatusSegment as usize`.
    pub slots: [Rect; STATUS_SEGMENT_COUNT],
}

impl StatusBarLayout {
    /// Retângulo do segmento (`None` quando oculto).
    #[inline]
    #[must_use]
    pub fn slot(&self, seg: StatusSegment) -> Option<Rect> {
        let r = self.slots[seg as usize];
        (r.width > 0.0).then_some(r)
    }
}

/// Distribui os segmentos da barra de status de forma responsiva e sem alocações.
///
/// `natural_w[i]` é a largura desejada do segmento `i` (`0.0` = ausente) e
/// `min_file_w` a largura mínima legível do nome do arquivo (ícone + reticências).
/// Ao faltar espaço, degrada nesta ordem: espaçamento entre grupos → informações
/// transitórias (`Extras`) → nome do arquivo (truncado até `min_file_w`) →
/// linguagem → `EOL` → branch → arquivo. O aviso de *Workspace Trust* e a posição
/// do cursor nunca são ocultados.
#[must_use]
pub fn compute_status_bar_layout(
    metrics: &ChromeMetrics,
    rect: Rect,
    natural_w: [f32; STATUS_SEGMENT_COUNT],
    min_file_w: f32,
) -> StatusBarLayout {
    // Em janelas mínimas a margem encolhe antes de esconder Trust e cursor.
    let pad = metrics.status_bar_pad_x.min(rect.width * 0.4);
    let avail = (rect.width - pad * 2.0).max(0.0);
    let mut w = natural_w.map(|v| if v.is_finite() { v.max(0.0) } else { 0.0 });

    let gaps_needed = |w: &[f32; STATUS_SEGMENT_COUNT], gap: f32| -> f32 {
        let left = StatusSegment::ALL
            .iter()
            .filter(|s| s.is_left() && w[**s as usize] > 0.0)
            .count();
        let right = StatusSegment::ALL
            .iter()
            .filter(|s| !s.is_left() && w[**s as usize] > 0.0)
            .count();
        // Gaps internos de cada lado + 1 gap mínimo entre os dois grupos.
        (left.saturating_sub(1) + right.saturating_sub(1) + 1) as f32 * gap
    };
    let total = |w: &[f32; STATUS_SEGMENT_COUNT], gap: f32| -> f32 {
        w.iter().sum::<f32>() + gaps_needed(w, gap)
    };

    // 1. Reduz o espaçamento entre grupos.
    let mut gap = metrics.status_bar_item_gap;
    if total(&w, gap) > avail {
        let fixed = w.iter().sum::<f32>();
        let units = gaps_needed(&w, 1.0).max(1.0);
        gap = ((avail - fixed) / units).clamp(metrics.status_bar_item_gap_min, gap);
    }
    // 2. Encolhe/oculta informações transitórias.
    let extras = StatusSegment::Extras as usize;
    let over = total(&w, gap) - avail;
    if over > 0.0 && w[extras] > 0.0 {
        w[extras] = (w[extras] - over).max(0.0);
        if w[extras] < min_file_w {
            w[extras] = 0.0;
        }
    }
    // 3. Trunca o nome do arquivo até a largura mínima legível.
    let file = StatusSegment::File as usize;
    let over = total(&w, gap) - avail;
    if over > 0.0 && w[file] > 0.0 {
        w[file] = (w[file] - over).max(min_file_w.min(w[file]));
    }
    // 4. Oculta segmentos de menor prioridade.
    for seg in [
        StatusSegment::Language,
        StatusSegment::Eol,
        StatusSegment::Branch,
        StatusSegment::File,
    ] {
        if total(&w, gap) <= avail {
            break;
        }
        w[seg as usize] = 0.0;
    }

    // 4.5. Se `Trust` e `Cursor` ainda excederem `avail`, encolhe o gap e divide o
    // espaço restante proporcionalmente para impedir sobreposição em janelas extremas.
    if total(&w, gap) > avail {
        let trust = StatusSegment::Trust as usize;
        let cursor = StatusSegment::Cursor as usize;
        let both = w[trust] > 0.0 && w[cursor] > 0.0;
        let sum = w[trust] + w[cursor];
        if both {
            gap = (avail - sum).clamp(0.0, gap);
            let budget = (avail - gap).max(0.0);
            if sum > budget && sum > 0.0 {
                let scale = budget / sum;
                w[trust] *= scale;
                w[cursor] *= scale;
            }
        } else {
            w[trust] = w[trust].min(avail);
            w[cursor] = w[cursor].min(avail);
        }
    }

    // 5. Posiciona: direita ancorada em `right - pad`, esquerda a partir de `pad` sem invadir a direita.
    let mut slots = [Rect::ZERO; STATUS_SEGMENT_COUNT];
    let min_x = rect.x + pad;
    let max_x = (rect.right() - pad).max(min_x);
    let mut rx = max_x;
    let mut has_right = false;
    for seg in StatusSegment::ALL.iter().rev().filter(|s| !s.is_left()) {
        let i = *seg as usize;
        if w[i] > 0.0 {
            let x0 = (rx - w[i]).max(min_x);
            let cw = (rx - x0).max(0.0);
            if cw > 0.0 {
                slots[i] = Rect::new(x0, rect.y, cw, rect.height);
                has_right = true;
            }
            rx = x0 - gap;
        }
    }
    let left_limit = if has_right { rx.max(min_x) } else { max_x };
    let mut x = min_x;
    for seg in StatusSegment::ALL.iter().filter(|s| s.is_left()) {
        let i = *seg as usize;
        if w[i] > 0.0 && x < left_limit {
            let cw = w[i].min(left_limit - x);
            if cw > 0.0 {
                slots[i] = Rect::new(x, rect.y, cw, rect.height);
                x += cw + gap;
            }
        }
    }
    StatusBarLayout { slots }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::config::EditorConfig;

    fn gpu_metrics() -> ChromeMetrics {
        let cfg = EditorConfig {
            line_height_px: 18.0,
            status_bar_height_px: 24.0,
            ..EditorConfig::default()
        };
        ChromeMetrics::from_config(&cfg, 8.0)
    }

    const NATURAL: [f32; STATUS_SEGMENT_COUNT] = [90.0, 70.0, 120.0, 60.0, 90.0, 40.0, 40.0];

    #[test]
    fn wide_bar_keeps_every_segment_in_order() {
        let m = gpu_metrics();
        let l = compute_status_bar_layout(&m, Rect::new(0.0, 0.0, 1200.0, 24.0), NATURAL, 40.0);
        for seg in StatusSegment::ALL {
            assert!(l.slot(seg).is_some(), "{seg:?}");
        }
        let trust = l.slot(StatusSegment::Trust).unwrap();
        let branch = l.slot(StatusSegment::Branch).unwrap();
        let file = l.slot(StatusSegment::File).unwrap();
        assert!(trust.right() < branch.x && branch.right() < file.x);
        let cursor = l.slot(StatusSegment::Cursor).unwrap();
        let eol = l.slot(StatusSegment::Eol).unwrap();
        let lang = l.slot(StatusSegment::Language).unwrap();
        assert!(cursor.right() < eol.x && eol.right() < lang.x);
        assert!((lang.right() - (1200.0 - m.status_bar_pad_x)).abs() < 0.01);
    }

    #[test]
    fn narrow_bar_truncates_file_before_hiding_and_never_hides_trust_or_cursor() {
        let m = gpu_metrics();
        // Sem extras: largura suficiente apenas com arquivo truncado.
        let mut nat = NATURAL;
        nat[StatusSegment::Extras as usize] = 0.0;
        let l = compute_status_bar_layout(&m, Rect::new(0.0, 0.0, 452.0, 24.0), nat, 40.0);
        let file = l
            .slot(StatusSegment::File)
            .expect("file truncated, not hidden");
        assert!(file.width < 120.0 && file.width >= 40.0);
        assert!(l.slot(StatusSegment::Language).is_some());

        // Janela muito estreita: só Trust e Cursor sobrevivem.
        let l = compute_status_bar_layout(&m, Rect::new(0.0, 0.0, 200.0, 24.0), NATURAL, 40.0);
        assert!(l.slot(StatusSegment::Trust).is_some());
        assert!(l.slot(StatusSegment::Cursor).is_some());
        assert!(l.slot(StatusSegment::Language).is_none());
        assert!(l.slot(StatusSegment::Eol).is_none());
        assert!(l.slot(StatusSegment::Branch).is_none());
        assert!(l.slot(StatusSegment::Extras).is_none());
    }

    #[test]
    fn very_narrow_bar_never_overlaps_trust_and_cursor() {
        let m = gpu_metrics();
        for width in [200.0_f32, 160.0, 120.0, 60.0, 24.0] {
            let rect = Rect::new(0.0, 0.0, width, 24.0);
            let l = compute_status_bar_layout(&m, rect, NATURAL, 40.0);
            let trust = l.slot(StatusSegment::Trust).expect("trust visible");
            let cursor = l.slot(StatusSegment::Cursor).expect("cursor visible");
            assert!(
                trust.x >= rect.x && cursor.right() <= rect.right() + 0.01,
                "width={width}: trust={trust:?} cursor={cursor:?}"
            );
            assert!(
                trust.right() <= cursor.x + 0.01,
                "width={width}: trust={trust:?} sobrepõe cursor={cursor:?}"
            );
        }
    }
}
