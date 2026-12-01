//! Formatação pura e zero-alocação da barra de status ([`StatusBarFrame`]).
//!
//! Unifica o conteúdo exibido por GPU (`koda-render`) e TUI (`koda-tui`),
//! garantindo exibição consistente de progresso Tier 2 (`indexing_state`),
//! branch Git, status de arquivo modificado, contagem de erros LSP, chords e cursor.

use core::fmt::Write as _;

use crate::document::Tier2IndexingState;
use crate::render_frame::StatusBarFrame;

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
    if let Some(ref chord) = status.pending_chord {
        let _ = write!(left_out, "  [{chord}]");
    }
    match &status.indexing_state {
        Tier2IndexingState::NotApplicable | Tier2IndexingState::Complete => {}
        Tier2IndexingState::InProgress {
            indexed_pieces,
            total_pieces,
        } => {
            let _ = write!(left_out, "  Indexing {indexed_pieces}/{total_pieces}");
        }
        Tier2IndexingState::Failed(msg) => {
            let _ = write!(left_out, "  Index error: {msg}");
        }
    }
    if !status.diagnostic_counts.is_empty() {
        let _ = write!(
            left_out,
            "  E:{} W:{}",
            status.diagnostic_counts.errors, status.diagnostic_counts.warnings
        );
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

/// Formata o segmento direito da barra de status (`Ln/Col`, multi-cursor, EOL e sintaxe).
pub fn format_status_bar_right(status: &StatusBarFrame, right_out: &mut String) {
    right_out.clear();
    let _ = write!(
        right_out,
        "Ln {}, Col {}",
        status.cursor_line, status.cursor_col
    );
    if status.cursor_count > 1 {
        let _ = write!(right_out, " ({} cursors)", status.cursor_count);
    }
    let _ = write!(right_out, "  {}", status.line_ending.label());
    if !status.syntax_label.is_empty() {
        let _ = write!(right_out, "  {}", status.syntax_label);
    }
}
