//! Estado, histórico de navegação (`←`/`→`), log de saída limitado e quadro zero-alocação
//! do painel inferior unificado (`PROBLEMS` / `OUTPUT` / `TERMINAL`).

use std::collections::VecDeque;
use std::path::PathBuf;

use compact_str::CompactString;
use koda_text::ByteOffset;

use crate::arena::DocumentId;
use crate::lsp::DiagnosticSeverity;
use crate::overlay::MiniInput;
use crate::render_frame::{MiniInputVisual, Rect, ScrollbarVisual};
use crate::theme::Rgba8;

/// Limite máximo de linhas retidas no buffer circular da aba `OUTPUT`.
pub const MAX_OUTPUT_LOG_LINES: usize = 512;

/// Limite máximo de entradas no histórico de navegação (`←` / `→`).
pub const MAX_NAV_HISTORY_ENTRIES: usize = 64;

/// Localização registrada no histórico de navegação (`←` / `→`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavLocation {
    /// Documento associado na sessão atual.
    pub doc_id: DocumentId,
    /// Caminho opcional em disco (permite reabrir caso a aba tenha sido fechada).
    pub path: Option<PathBuf>,
    /// Offset UTF-8 canônico no documento.
    pub offset: ByteOffset,
}

/// Histórico limitado de navegação estilo navegador/IDE (`Back` / `Forward`).
#[derive(Debug, Default, Clone)]
pub struct NavHistory {
    entries: Vec<NavLocation>,
    cursor: usize,
}

impl NavHistory {
    /// Registra `loc` truncando o ramo `Forward` quando diferente da posição atual.
    pub fn record(&mut self, loc: NavLocation) {
        if let Some(cur) = self.entries.get(self.cursor)
            && cur.doc_id == loc.doc_id
            && cur.offset == loc.offset
        {
            return;
        }
        if self.cursor + 1 < self.entries.len() {
            self.entries.truncate(self.cursor + 1);
        }
        if self.entries.len() >= MAX_NAV_HISTORY_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(loc);
        self.cursor = self.entries.len().saturating_sub(1);
    }

    /// Atualiza o offset da entrada corrente sem empilhar novo salto.
    pub fn sync_current(&mut self, loc: NavLocation) {
        if self.entries.is_empty() {
            self.entries.push(loc);
            self.cursor = 0;
        } else if let Some(slot) = self.entries.get_mut(self.cursor) {
            *slot = loc;
        }
    }

    /// `true` quando há posição anterior disponível (`←`).
    #[inline]
    #[must_use]
    pub fn can_go_back(&self) -> bool {
        self.cursor > 0 && !self.entries.is_empty()
    }

    /// `true` quando há posição posterior disponível (`→`).
    #[inline]
    #[must_use]
    pub fn can_go_forward(&self) -> bool {
        !self.entries.is_empty() && self.cursor + 1 < self.entries.len()
    }

    /// Recua uma posição e devolve o destino.
    pub fn step_back(&mut self, current: Option<NavLocation>) -> Option<NavLocation> {
        if let Some(cur) = current {
            if self.entries.is_empty() {
                return None;
            }
            // Se o cursor do editor se afastou do último marco gravado, salva onde estamos.
            if self
                .entries
                .get(self.cursor)
                .is_some_and(|e| e.doc_id != cur.doc_id || e.offset != cur.offset)
            {
                self.record(cur);
            }
        }
        if !self.can_go_back() {
            return None;
        }
        self.cursor -= 1;
        self.entries.get(self.cursor).cloned()
    }

    /// Avança uma posição e devolve o destino.
    pub fn step_forward(&mut self) -> Option<NavLocation> {
        if !self.can_go_forward() {
            return None;
        }
        self.cursor += 1;
        self.entries.get(self.cursor).cloned()
    }

    /// Limpa todo o histórico (ex.: ao fechar o workspace).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.cursor = 0;
    }
}

/// Log circular limitado da sessão exibido na aba `OUTPUT`.
#[derive(Debug, Default, Clone)]
pub struct OutputLog {
    entries: VecDeque<CompactString>,
    pub(crate) targets: VecDeque<Option<(PathBuf, u32)>>,
    seq: u64,
}

impl OutputLog {
    /// Acrescenta uma mensagem não vazia respeitando [`MAX_OUTPUT_LOG_LINES`].
    pub fn push(&mut self, msg: &str) {
        let trimmed = msg.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.entries.back().is_some_and(|last| {
            last.split_once("] ")
                .is_some_and(|(_, body)| body == trimmed)
        }) {
            return;
        }
        self.seq = self.seq.wrapping_add(1);
        if self.entries.len() >= MAX_OUTPUT_LOG_LINES {
            self.entries.pop_front();
            self.targets.pop_front();
        }
        self.targets.push_back(None);
        self.entries
            .push_back(compact_str::format_compact!("[#{:04}] {trimmed}", self.seq));
    }

    /// Fatia iterável das entradas registradas (da mais antiga para a mais recente).
    #[inline]
    pub fn entries(&self) -> &VecDeque<CompactString> {
        &self.entries
    }

    /// Limpa todas as linhas registradas.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.targets.clear();
    }
}

/// Origem de uma entrada da aba `PROBLEMS` para resolução em `O(1)` das linhas visíveis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemSource {
    /// Índice na lista de diagnósticos de `config.toml`.
    Config(u32),
    /// Identificador geracional do diagnóstico LSP na `MarkTree` do documento.
    Lsp(koda_text::MarkId),
}

/// Destino navegável de uma linha da aba `PROBLEMS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProblemTarget {
    /// Documento aberto dono do diagnóstico (`None` para erro em `config.toml`).
    pub doc_id: Option<DocumentId>,
    /// Offset em bytes UTF-8 do início do diagnóstico.
    pub offset: ByteOffset,
    /// Origem exata para evitar revarrer documentos e `MarkTree` na emissão das linhas visíveis.
    pub source: ProblemSource,
}

/// Estado interativo das abas `PROBLEMS` e `OUTPUT` dentro do `BottomDock`.
#[derive(Debug, Clone)]
pub struct BottomPanelState {
    /// Campo `Filter (e.g. text)` compartilhado por `PROBLEMS` e `OUTPUT`.
    pub filter: MiniInput,
    /// `true` quando o teclado digita no campo `filter`.
    pub filter_focused: bool,
    /// Linha selecionada na lista ativa.
    pub selected_row: usize,
    /// Primeira linha visível na lista ativa.
    pub scroll_row: usize,
    /// Quantidade de linhas visíveis no último frame.
    pub last_visible_rows: usize,
    /// Linha sob o ponteiro.
    pub hovered_row: Option<usize>,
    /// Aba de modo (`PROBLEMS`, `OUTPUT`, `TERMINAL`) sob o ponteiro.
    pub hovered_mode_tab: Option<crate::layout::BottomDockMode>,
    /// Aba de terminal sob o ponteiro: `(tab_index, on_close)`.
    pub hovered_term_tab: Option<(usize, bool)>,
    /// Altura lógica anterior salva quando o painel está maximizado (`None` = tamanho normal).
    pub saved_restore_height: Option<f32>,
    /// Destinos resolvidos das linhas atualmente filtradas em `PROBLEMS`.
    pub problem_targets: Vec<ProblemTarget>,
    /// Índices filtrados recicláveis da aba `OUTPUT` (evita dupla varredura por frame).
    pub(crate) output_filtered_indices: Vec<usize>,
}

impl Default for BottomPanelState {
    fn default() -> Self {
        Self {
            filter: MiniInput::new("Filter (e.g. text)"),
            filter_focused: false,
            selected_row: 0,
            scroll_row: 0,
            last_visible_rows: 1,
            hovered_row: None,
            hovered_mode_tab: None,
            hovered_term_tab: None,
            saved_restore_height: None,
            problem_targets: Vec::new(),
            output_filtered_indices: Vec::new(),
        }
    }
}

impl BottomPanelState {
    /// Acesso simultâneo ao texto do filtro e ao vetor reciclável de destinos (split borrow).
    #[inline]
    pub(crate) fn filter_and_targets_mut(&mut self) -> (&str, &mut Vec<ProblemTarget>) {
        (self.filter.text(), &mut self.problem_targets)
    }

    /// Acesso simultâneo ao texto do filtro e aos índices recicláveis de `OUTPUT` (split borrow).
    #[inline]
    pub(crate) fn filter_and_output_indices_mut(&mut self) -> (&str, &mut Vec<usize>) {
        (self.filter.text(), &mut self.output_filtered_indices)
    }

    /// Move a seleção em `delta` linhas dentro de `total_rows`.
    pub fn move_selection(&mut self, delta: isize, total_rows: usize) {
        if total_rows == 0 {
            self.selected_row = 0;
            self.scroll_row = 0;
            return;
        }
        let max = total_rows.saturating_sub(1) as isize;
        self.selected_row =
            (self.selected_row.min(max as usize) as isize + delta).clamp(0, max) as usize;
        self.clamp_scroll(total_rows);
    }

    /// Rola a janela visível em `delta` linhas.
    pub fn scroll_by(&mut self, delta: isize, total_rows: usize) {
        let vis = self.last_visible_rows.max(1);
        let max_scroll = total_rows.saturating_sub(vis) as isize;
        self.scroll_row = (self.scroll_row as isize + delta).clamp(0, max_scroll) as usize;
    }

    /// Mantém `selected_row` visível.
    pub fn clamp_scroll(&mut self, total_rows: usize) {
        if total_rows == 0 {
            self.selected_row = 0;
            self.scroll_row = 0;
            return;
        }
        self.selected_row = self.selected_row.min(total_rows - 1);
        let vis = self.last_visible_rows.max(1);
        if self.selected_row < self.scroll_row {
            self.scroll_row = self.selected_row;
        } else if self.selected_row >= self.scroll_row + vis {
            self.scroll_row = self.selected_row + 1 - vis;
        }
        self.scroll_row = self.scroll_row.min(total_rows.saturating_sub(vis));
    }
}

/// Alvo clicável específico das abas `PROBLEMS` / `OUTPUT` e do cabeçalho do painel inferior.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BottomPanelHit {
    /// Fundo neutro da lista (foca o painel inferior e tira foco do campo de filtro).
    Area,
    /// Aba de modo (`Problems`, `Output`, `Terminal`).
    ModeTab(crate::layout::BottomDockMode),
    /// Campo `Filter` no cabeçalho.
    FilterInput {
        /// Retângulo interno de texto.
        text_rect: Rect,
    },
    /// Linha `row` da lista de `PROBLEMS` ou `OUTPUT`.
    Row(u32),
    /// Trilho da barra de rolagem da lista.
    ScrollbarTrack {
        /// Trilho completo.
        track_rect: Rect,
    },
}

/// Linha visível (`Copy`, zero alocações) em `PROBLEMS` ou `OUTPUT`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BottomPanelRowVisual {
    /// Retângulo da linha.
    pub rect: Rect,
    /// Índice lógico na lista filtrada.
    pub row: u32,
    /// Severidade opcional (`Some` em `PROBLEMS`, `None` em `OUTPUT`).
    pub severity: Option<DiagnosticSeverity>,
    /// Cor do ícone/selo de severidade.
    pub severity_fg: Rgba8,
    /// Fatia `(offset, len)` em [`BottomPanelListFrame::text_arena`] do texto principal.
    pub primary: (u32, u32),
    /// Fatia `(offset, len)` em [`BottomPanelListFrame::text_arena`] da localização/detalhe à direita.
    pub secondary: (u32, u32),
    /// Cor do texto principal.
    pub fg: Rgba8,
    /// Fundo (seleção ou hover).
    pub bg: Option<Rgba8>,
    /// Linha atualmente selecionada.
    pub is_selected: bool,
}

/// Aba clicável do cabeçalho do painel inferior (`PROBLEMS`, `OUTPUT`, `TERMINAL`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BottomModeTabVisual {
    /// Modo ativado ao clicar na aba.
    pub mode: crate::layout::BottomDockMode,
    /// Retângulo clicável.
    pub rect: Rect,
    /// Rótulo base (`"PROBLEMS"`, `"OUTPUT"`, `"TERMINAL"`).
    pub label: &'static str,
    /// Contagem opcional exibida em selo (ex.: total de diagnósticos em `PROBLEMS`).
    pub badge_count: u32,
    /// Aba ativa.
    pub is_active: bool,
    /// Ponteiro sobre a aba.
    pub is_hovered: bool,
}

/// Quadro reciclável das listas `PROBLEMS` e `OUTPUT` (0 alocações/frame).
#[derive(Debug, Clone, PartialEq)]
pub struct BottomPanelListFrame {
    /// Área total abaixo do cabeçalho do dock.
    pub bounds: Rect,
    /// Área útil das linhas.
    pub list_rect: Rect,
    /// Arena de texto reciclada para todas as fatias visíveis.
    pub text_arena: String,
    /// Campo de filtro no cabeçalho (`box_rect.is_empty()` quando oculto).
    pub filter: MiniInputVisual,
    /// Mensagem de estado vazio (`(0, 0)` quando há linhas).
    pub empty_notice: (u32, u32),
    /// Linhas recortadas à janela visível.
    pub rows: Vec<BottomPanelRowVisual>,
    /// Barra de rolagem vertical opcional.
    pub scrollbar_v: Option<ScrollbarVisual>,
    /// Fundo da lista.
    pub background: Rgba8,
    /// Texto padrão.
    pub fg: Rgba8,
    /// Texto secundário.
    pub dim_fg: Rgba8,
    /// Cor de destaque (foco).
    pub accent: Rgba8,
    /// O painel detém foco de teclado.
    pub is_focused: bool,
}

impl BottomPanelListFrame {
    /// Fatia UTF-8 armazenada em [`Self::text_arena`].
    #[inline]
    #[must_use]
    pub fn text(&self, range: (u32, u32)) -> &str {
        let start = range.0 as usize;
        let end = start
            .saturating_add(range.1 as usize)
            .min(self.text_arena.len());
        self.text_arena.get(start..end).unwrap_or("")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::Arena;

    #[test]
    fn nav_history_records_steps_back_forward_and_truncates_branch() {
        let mut docs: Arena<DocumentId, u8> = Arena::default();
        let d1 = docs.insert(1);
        let d2 = docs.insert(2);
        let d3 = docs.insert(3);

        let mut hist = NavHistory::default();
        assert!(!hist.can_go_back());
        assert!(!hist.can_go_forward());

        hist.record(NavLocation {
            doc_id: d1,
            path: None,
            offset: ByteOffset(10),
        });
        // Duplicate at same position is ignored.
        hist.record(NavLocation {
            doc_id: d1,
            path: None,
            offset: ByteOffset(10),
        });
        hist.record(NavLocation {
            doc_id: d2,
            path: None,
            offset: ByteOffset(42),
        });
        assert!(hist.can_go_back());
        assert!(!hist.can_go_forward());

        let back = hist.step_back(None).expect("back location");
        assert_eq!(back.doc_id, d1);
        assert_eq!(back.offset, ByteOffset(10));
        assert!(!hist.can_go_back());
        assert!(hist.can_go_forward());

        // Recording a new jump from an earlier cursor truncates the forward branch.
        hist.record(NavLocation {
            doc_id: d3,
            path: None,
            offset: ByteOffset(99),
        });
        assert!(hist.can_go_back());
        assert!(!hist.can_go_forward());
    }

    #[test]
    fn output_log_deduplicates_consecutive_and_respects_ring_cap() {
        let mut log = OutputLog::default();
        log.push("   ");
        assert!(log.entries().is_empty());

        log.push("LSP ready");
        log.push("LSP ready");
        assert_eq!(log.entries().len(), 1);
        assert!(log.entries()[0].ends_with("LSP ready"));

        for i in 0..(MAX_OUTPUT_LOG_LINES + 20) {
            log.push(&format!("event-{i}"));
        }
        assert_eq!(log.entries().len(), MAX_OUTPUT_LOG_LINES);

        log.clear();
        assert!(log.entries().is_empty());
    }
}
