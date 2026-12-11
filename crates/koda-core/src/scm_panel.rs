//! Estado do painel Git na barra lateral: lista de alterações por seção, histórico
//! paginado com grafo, mensagem de commit e seleção por teclado.
//!
//! As linhas ([`ScmRow`]) são reconstruídas somente quando chega um novo status ou
//! página de histórico; a construção do frame apenas fatia a janela visível.

use compact_str::CompactString;

use crate::overlay::MiniInput;
use crate::scm::{
    ScmCommitFileEntry, ScmCommitRow, ScmEntryKind, ScmFailure, ScmFileEntry, ScmLogFilter,
    ScmStatusSnapshot,
};

/// Página padrão do histórico.
pub const SCM_HISTORY_PAGE: usize = 100;
/// Teto máximo de commits retidos em memória no histórico paginado do painel Git.
pub const MAX_SCM_HISTORY_COMMITS: usize = 5_000;

/// Comandos do painel Git compartilhados por menus, paleta, botões e atalhos.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScmCommand {
    /// Mostra o painel Git e atualiza o status.
    ShowPanel,
    /// Recarrega status (e histórico, se visível).
    Refresh,
    /// Stage do arquivo selecionado.
    StageSelected,
    /// Unstage do arquivo selecionado.
    UnstageSelected,
    /// Stage de todas as alterações.
    StageAll,
    /// Unstage de tudo.
    UnstageAll,
    /// Commit das alterações staged com a mensagem do painel.
    Commit,
    /// Seletor de branches (trocar / criar).
    PickBranch,
    /// Aba de alterações.
    ShowChanges,
    /// Aba de histórico (todas as referências).
    ShowHistory,
    /// Histórico do arquivo ativo.
    FileHistory,
    /// Histórico de uma branch escolhida no seletor.
    BranchHistory,
    /// Remove filtros do histórico.
    ClearHistoryFilter,
    /// Abre o diff da linha selecionada.
    OpenSelectedDiff,
}

/// Aba do painel Git.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum ScmView {
    /// Alterações e commit.
    #[default]
    Changes,
    /// Histórico com grafo.
    History,
}

/// Seção da lista de alterações.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScmSection {
    /// Conflitos de merge.
    Conflicts,
    /// Alterações staged.
    Staged,
    /// Alterações não staged.
    Changes,
    /// Arquivos não rastreados.
    Untracked,
}

impl ScmSection {
    /// Título exibido.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Conflicts => "Merge Conflicts",
            Self::Staged => "Staged Changes",
            Self::Changes => "Changes",
            Self::Untracked => "Untracked",
        }
    }

    const ALL: [Self; 4] = [
        Self::Conflicts,
        Self::Staged,
        Self::Changes,
        Self::Untracked,
    ];
}

/// Linha lógica do painel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScmRow {
    /// Cabeçalho de seção com contagem.
    Section {
        /// Seção.
        section: ScmSection,
        /// Arquivos na seção.
        count: u32,
    },
    /// Arquivo de uma seção (índice em `status.files`).
    File {
        /// Seção.
        section: ScmSection,
        /// Índice do arquivo.
        entry: u32,
    },
    /// Commit do histórico (índice em `history`).
    Commit(u32),
    /// Arquivo do commit expandido (índice em `commit_files`).
    CommitFile(u32),
    /// Carregar próxima página do histórico.
    LoadMore,
}

/// Estado completo do painel Git.
#[derive(Debug, Clone)]
pub struct ScmPanelState {
    /// Aba ativa.
    pub view: ScmView,
    /// Último status recebido (ou falha).
    pub status: Option<Result<ScmStatusSnapshot, ScmFailure>>,
    /// Mensagem de commit.
    pub commit_input: MiniInput,
    /// Teclado está no campo de mensagem (e não na lista).
    pub input_focused: bool,
    /// Commits carregados.
    pub history: Vec<ScmCommitRow>,
    /// Falha da última página.
    pub history_error: Option<ScmFailure>,
    /// Filtro ativo do histórico.
    pub history_filter: ScmLogFilter,
    /// Não há mais páginas.
    pub history_exhausted: bool,
    /// Página em carregamento.
    pub history_loading: bool,
    /// Geração da consulta de histórico (descarta páginas obsoletas).
    pub history_generation: u64,
    /// Documento somente leitura reutilizado para exibir diffs.
    pub diff_doc: Option<crate::DocumentId>,
    /// Commit expandido e seus arquivos.
    pub expanded_commit: Option<(CompactString, Vec<ScmCommitFileEntry>)>,
    /// Linhas lógicas da aba ativa.
    pub rows: Vec<ScmRow>,
    /// Linha selecionada.
    pub selected: usize,
    /// Primeira linha visível.
    pub scroll_row: usize,
    /// Altura da lista no último frame (para manter a seleção visível).
    pub last_visible_rows: usize,
    /// Operação de escrita em andamento.
    pub busy: bool,
    /// Linha sob o ponteiro.
    pub hovered_row: Option<usize>,
    /// Botão sob o ponteiro.
    pub hovered_button: Option<crate::scm_frame::ScmButtonId>,
    /// Itens completos do seletor de branches.
    pub branch_items: Vec<crate::overlay::PickerItem>,
    /// O seletor de branches escolhe filtro de histórico (e não troca de branch).
    pub branch_picker_filters: bool,
    /// Troca recusada pelo git aguardando escolha `Stash & Switch` / `Cancel`.
    pub pending_switch: Option<(CompactString, bool, bool)>,
}

impl Default for ScmPanelState {
    fn default() -> Self {
        Self {
            view: ScmView::Changes,
            status: None,
            commit_input: MiniInput::new("Message (Ctrl+Enter to commit)"),
            input_focused: false,
            history: Vec::new(),
            history_error: None,
            history_filter: ScmLogFilter::default(),
            history_exhausted: false,
            history_loading: false,
            history_generation: 0,
            diff_doc: None,
            expanded_commit: None,
            rows: Vec::new(),
            selected: 0,
            scroll_row: 0,
            last_visible_rows: 0,
            busy: false,
            hovered_row: None,
            hovered_button: None,
            branch_items: Vec::new(),
            branch_picker_filters: false,
            pending_switch: None,
        }
    }
}

impl ScmPanelState {
    /// Status válido, se houver.
    #[must_use]
    pub fn snapshot(&self) -> Option<&ScmStatusSnapshot> {
        self.status.as_ref().and_then(|s| s.as_ref().ok())
    }

    /// Arquivo da linha `row`, se for uma linha de arquivo.
    #[must_use]
    pub fn file_at(&self, row: usize) -> Option<(ScmSection, &ScmFileEntry)> {
        match self.rows.get(row)? {
            ScmRow::File { section, entry } => {
                Some((*section, self.snapshot()?.files.get(*entry as usize)?))
            }
            _ => None,
        }
    }

    /// Quantidade de arquivos staged.
    #[must_use]
    pub fn staged_count(&self) -> usize {
        self.snapshot()
            .map_or(0, |s| s.files.iter().filter(|f| f.is_staged()).count())
    }

    /// Reconstrói [`Self::rows`] para a aba ativa preservando a seleção quando possível.
    pub fn rebuild_rows(&mut self) {
        let previous = self.rows.get(self.selected).copied();
        self.rows.clear();
        match self.view {
            ScmView::Changes => self.build_change_rows(),
            ScmView::History => self.build_history_rows(),
        }
        self.selected = previous
            .and_then(|p| self.rows.iter().position(|r| *r == p))
            .unwrap_or(self.selected)
            .min(self.rows.len().saturating_sub(1));
        self.clamp_scroll();
    }

    fn build_change_rows(&mut self) {
        let Some(Ok(status)) = &self.status else {
            return;
        };
        for section in ScmSection::ALL {
            let start = self.rows.len();
            self.rows.push(ScmRow::Section { section, count: 0 });
            for (i, f) in status.files.iter().enumerate() {
                if file_in_section(f, section) {
                    self.rows.push(ScmRow::File {
                        section,
                        entry: i as u32,
                    });
                }
            }
            let count = (self.rows.len() - start - 1) as u32;
            if count == 0 {
                self.rows.truncate(start);
            } else {
                self.rows[start] = ScmRow::Section { section, count };
            }
        }
    }

    fn build_history_rows(&mut self) {
        for (i, c) in self.history.iter().enumerate() {
            self.rows.push(ScmRow::Commit(i as u32));
            if let Some((oid, files)) = &self.expanded_commit
                && *oid == c.oid
            {
                self.rows
                    .extend((0..files.len() as u32).map(ScmRow::CommitFile));
            }
        }
        if !self.history_exhausted
            && !self.history.is_empty()
            && self.history.len() < MAX_SCM_HISTORY_COMMITS
        {
            self.rows.push(ScmRow::LoadMore);
        }
    }

    /// Move a seleção em `delta` linhas.
    pub fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let max = self.rows.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
        self.clamp_scroll();
    }

    /// Mantém a seleção dentro da janela visível.
    pub fn clamp_scroll(&mut self) {
        let vis = self.last_visible_rows.max(1);
        if self.selected < self.scroll_row {
            self.scroll_row = self.selected;
        } else if self.selected >= self.scroll_row + vis {
            self.scroll_row = self.selected + 1 - vis;
        }
        let max_scroll = self.rows.len().saturating_sub(vis);
        self.scroll_row = self.scroll_row.min(max_scroll);
    }

    /// Rola a lista em `delta` linhas.
    pub fn scroll_by(&mut self, delta: isize) {
        let vis = self.last_visible_rows.max(1);
        let max_scroll = self.rows.len().saturating_sub(vis) as isize;
        self.scroll_row = (self.scroll_row as isize + delta).clamp(0, max_scroll) as usize;
    }

    /// Reinicia o histórico (novo filtro ou refresh).
    pub fn reset_history(&mut self) {
        self.history_generation = self.history_generation.wrapping_add(1);
        self.history_loading = false;
        self.history.clear();
        self.history_error = None;
        self.history_exhausted = false;
        self.expanded_commit = None;
    }

    /// Limpa todo o estado do painel ao fechar/trocar workspace ou revogar confiança,
    /// incrementando `history_generation` para descartar páginas em voo do workspace anterior.
    pub fn reset_for_workspace(&mut self) {
        let next_gen = self.history_generation.wrapping_add(1);
        *self = Self::default();
        self.history_generation = next_gen;
    }
}

/// Um arquivo pertence a `section` (um arquivo `MM` aparece em Staged e Changes).
#[must_use]
pub fn file_in_section(f: &ScmFileEntry, section: ScmSection) -> bool {
    match section {
        ScmSection::Conflicts => f.kind == ScmEntryKind::Conflict,
        ScmSection::Staged => f.is_staged(),
        ScmSection::Changes => f.is_unstaged(),
        ScmSection::Untracked => f.kind == ScmEntryKind::Untracked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, index: u8, worktree: u8, kind: ScmEntryKind) -> ScmFileEntry {
        ScmFileEntry {
            path: path.into(),
            orig_path: None,
            index,
            worktree,
            kind,
        }
    }

    #[test]
    fn sections_split_staged_unstaged_and_skip_empty() {
        let mut st = ScmPanelState {
            status: Some(Ok(ScmStatusSnapshot {
                files: vec![
                    file("both.rs", b'M', b'M', ScmEntryKind::Tracked),
                    file("new.txt", b'?', b'?', ScmEntryKind::Untracked),
                ],
                ..ScmStatusSnapshot::default()
            })),
            ..ScmPanelState::default()
        };
        st.rebuild_rows();
        let sections: Vec<_> = st
            .rows
            .iter()
            .filter_map(|r| match r {
                ScmRow::Section { section, count } => Some((*section, *count)),
                _ => None,
            })
            .collect();
        assert_eq!(
            sections,
            vec![
                (ScmSection::Staged, 1),
                (ScmSection::Changes, 1),
                (ScmSection::Untracked, 1)
            ]
        );
        assert_eq!(st.rows.len(), 6);
        assert_eq!(st.staged_count(), 1);
        st.selected = 5;
        st.move_selection(10);
        assert_eq!(st.selected, 5);
    }
}
