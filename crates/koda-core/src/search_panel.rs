//! Estado headless SoA+Arenas da busca e substituição global (`Ctrl+Shift+F` / `Ctrl+Shift+H`).
//!
//! Armazena grupos de arquivo, ocorrências, lista achatada visível e arenas de
//! strings em exatamente 5 `Vec`s contíguos (`files`, `matches`, `visible_rows`,
//! `path_arena`, `preview_arena`) com projeção virtualizada `O(1)` e zero
//! alocações por frame.

use crate::i18n::tr;
use core::fmt::Write as _;
use std::path::PathBuf;

use compact_str::CompactString;

use crate::arena::{ArenaKey, DocumentId};
use crate::overlay::MiniInput;
use crate::search_protocol::{FileFingerprint, SearchFileBatch, SearchFileFlags, SearchMatchFlags};
use crate::view::VerticalScroll;

/// Largura máxima em bytes dos previews armazenados em `preview_arena`.
pub const MAX_WORKSPACE_SEARCH_PREVIEW_BYTES: usize = 160;
/// Delay padrão de debounce (ms) durante digitação nos campos do painel.
pub const WORKSPACE_SEARCH_DEBOUNCE_MS: u64 = 100;
/// Limite máximo configurável permitido para `max_workspace_search_matches`.
pub const MAX_WORKSPACE_SEARCH_MATCH_CAP: usize = 50_000;

/// Entrada compacta (`32 B`) representando um arquivo nos resultados de busca global.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchFileGroup {
    /// Deslocamento inicial em bytes dentro de `path_arena`.
    pub path_offset: u32,
    /// Índice inicial do intervalo contíguo em `matches`.
    pub first_match: u32,
    /// Total de ocorrências pertencentes a este arquivo em `matches`.
    pub match_count: u32,
    /// Quantidade de ocorrências atualmente marcadas (`SearchMatchFlags::SELECTED`).
    pub selected_count: u32,
    /// Índice bruto do [`DocumentId`] quando originado de buffer aberto (`0` caso contrário).
    pub doc_index: u32,
    /// Geração não-nula do [`DocumentId`] (`0` indica arquivo fechado em disco).
    pub doc_gen: u32,
    /// Comprimento total em bytes do caminho em `path_arena`.
    pub path_len: u16,
    /// Prefixo em bytes a ocultar para exibição relativa ao workspace.
    pub display_prefix_len: u16,
    /// Flags compactas de expansão, origem e estado do arquivo.
    pub flags: SearchFileFlags,
    /// Campo reservado para alinhamento explícito a 32 bytes.
    pub _reserved: u16,
}

const _: () = assert!(core::mem::size_of::<SearchFileGroup>() == 32);

impl SearchFileGroup {
    /// Reconstrói o [`DocumentId`] associado caso este grupo venha de buffer vivo.
    #[inline]
    #[must_use]
    pub fn doc_id(self) -> Option<DocumentId> {
        core::num::NonZeroU32::new(self.doc_gen)
            .map(|slot_gen| DocumentId::from_parts(self.doc_index, slot_gen))
    }

    /// Indica se o grupo está expandido exibindo suas linhas de match.
    #[inline]
    #[must_use]
    pub const fn is_expanded(self) -> bool {
        self.flags.contains(SearchFileFlags::EXPANDED)
    }

    /// Indica se todas as ocorrências do arquivo estão marcadas (`[x]`).
    #[inline]
    #[must_use]
    pub const fn is_all_selected(self) -> bool {
        self.match_count > 0 && self.selected_count == self.match_count
    }

    /// Indica seleção parcial (`[-]`) entre ocorrências do arquivo.
    #[inline]
    #[must_use]
    pub const fn is_partially_selected(self) -> bool {
        self.selected_count > 0 && self.selected_count < self.match_count
    }
}

/// Entrada compacta (`32 B`) representando uma ocorrência individual na busca global.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatchRow {
    /// Deslocamento absoluto em bytes do início do casamento no documento/arquivo.
    pub byte_start: u64,
    /// Índice do grupo pai em `WorkspaceSearchState::files`.
    pub file_idx: u32,
    /// Número 1-based da linha lógica.
    pub line_number: u32,
    /// Deslocamento em bytes do recorte de preview dentro de `preview_arena`.
    pub preview_offset: u32,
    /// Comprimento exato do casamento original em bytes.
    pub match_len: u32,
    /// Comprimento em bytes do recorte em `preview_arena` (`<= 160 B`).
    pub preview_len: u16,
    /// Deslocamento relativo do início do casamento dentro do recorte de preview.
    pub preview_match_start: u16,
    /// Comprimento visível do casamento dentro do recorte de preview.
    pub preview_match_len: u16,
    /// Bitflags de seleção e status de substituição.
    pub flags: SearchMatchFlags,
}

const _: () = assert!(core::mem::size_of::<SearchMatchRow>() == 32);

impl SearchMatchRow {
    /// Indica se esta ocorrência está selecionada (`[x]`) para `Replace All`.
    #[inline]
    #[must_use]
    pub const fn is_selected(self) -> bool {
        self.flags.contains(SearchMatchFlags::SELECTED)
    }
}

/// Discriminante de linha projetada na lista achatada virtualizada (`visible_rows`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchRowKind {
    /// Cabeçalho de arquivo (`index` aponta para `files`).
    FileHeader = 0,
    /// Linha de ocorrência (`index` aponta para `matches`).
    MatchRow = 1,
}

/// Item achatado visível (`8 B`) permitindo recorte `visible_rows[first..end]` em `O(1)`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchVisibleRow {
    /// Discriminante (`FileHeader` vs. `MatchRow`).
    pub kind: SearchRowKind,
    /// Flags reservadas por linha visível.
    pub flags: u8,
    /// Preenchimento explícito até 4 bytes.
    pub _pad: u16,
    /// Índice na tabela correspondente (`files` ou `matches`).
    pub index: u32,
}

const _: () = assert!(core::mem::size_of::<SearchVisibleRow>() == 8);

/// Onde o painel de busca global está acoplado atualmente.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceSearchLocation {
    /// Barra lateral esquerda ortogonal (`SidebarMode::Search`).
    #[default]
    Sidebar,
    /// Painel inferior ortogonal (`BottomDockMode::Search`).
    BottomDock,
}

/// Sub-elemento focado dentro do painel de busca global.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchPanelField {
    /// Caixa de entrada da consulta de busca.
    #[default]
    Query,
    /// Caixa de entrada do texto/template de substituição.
    Replace,
    /// Filtro glob *include* (`*.rs, crates/*`).
    Include,
    /// Filtro glob *exclude* (`target/*`).
    Exclude,
    /// Lista navegável de resultados e checkboxes.
    Results,
}

/// Guarda de revalidação transacional alinhada 1:1 com `files`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SearchFileGuard {
    /// Revisão esperada caso seja buffer vivo aberto.
    pub expected_rev: u64,
    /// Fingerprint capturado durante a busca caso seja arquivo em disco.
    pub fingerprint: Option<FileFingerprint>,
}

/// Estado completo headless SoA+Arenas da busca e substituição global no workspace.
#[derive(Debug)]
pub struct WorkspaceSearchState {
    // --- 5 Vecs contíguos obrigatórios (SoA + Arenas) ---
    files: Vec<SearchFileGroup>,
    matches: Vec<SearchMatchRow>,
    visible_rows: Vec<SearchVisibleRow>,
    path_arena: Vec<u8>,
    preview_arena: Vec<u8>,
    /// Guardas transacionais para `Replace All` (fora das arenas quentes de renderização).
    file_guards: Vec<SearchFileGuard>,

    /// Caminho raiz associado à última consulta (para resolver alvos relativos, se aplicável).
    workspace_root: Option<PathBuf>,
    /// Localização preferida (`Sidebar` ou `BottomDock`).
    location: WorkspaceSearchLocation,
    /// Sub-controle ativo no teclado.
    active_field: SearchPanelField,
    /// Campo de texto da busca.
    pub query: MiniInput,
    /// Campo de texto da substituição.
    pub replace: MiniInput,
    /// Filtro glob *include*.
    pub include_glob: MiniInput,
    /// Filtro glob *exclude*.
    pub exclude_glob: MiniInput,
    /// Exibe a caixa e preview inline de substituição (`Ctrl+Shift+H`).
    pub show_replace: bool,
    /// Exibe filtros include/exclude quando o painel comporta.
    pub show_filters: bool,
    /// Diferencia maiúsculas/minúsculas.
    pub case_sensitive: bool,
    /// Usa expressões regulares (`regex-automata`).
    pub use_regex: bool,

    search_gen: u64,
    replace_gen: u64,
    searching: bool,
    replacing: bool,
    truncated: bool,
    regex_error: Option<CompactString>,
    status_note: CompactString,
    total_selected_matches: usize,
    pending_pre_stale_count: usize,
    selected_row: Option<usize>,
    hovered_row: Option<usize>,
    scroll: VerticalScroll,
    last_list_height_px: f32,
}

impl Default for WorkspaceSearchState {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspaceSearchState {
    /// Cria um estado vazio pronto para reutilização sem realocações nas arenas.
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            matches: Vec::new(),
            visible_rows: Vec::new(),
            path_arena: Vec::new(),
            preview_arena: Vec::new(),
            file_guards: Vec::new(),
            workspace_root: None,
            location: WorkspaceSearchLocation::Sidebar,
            active_field: SearchPanelField::Query,
            query: MiniInput::new("Search..."),
            replace: MiniInput::new("Replace in workspace..."),
            include_glob: MiniInput::new("Include (e.g. *.rs)"),
            exclude_glob: MiniInput::new("Exclude (e.g. target/*)"),
            show_replace: false,
            show_filters: true,
            case_sensitive: false,
            use_regex: false,
            search_gen: 0,
            replace_gen: 0,
            searching: false,
            replacing: false,
            truncated: false,
            regex_error: None,
            status_note: CompactString::default(),
            total_selected_matches: 0,
            pending_pre_stale_count: 0,
            selected_row: None,
            hovered_row: None,
            scroll: VerticalScroll::default(),
            last_list_height_px: 0.0,
        }
    }

    /// Retorna o campo de entrada atualmente selecionado para digitação/navegação.
    #[inline]
    #[must_use]
    pub const fn active_field(&self) -> SearchPanelField {
        self.active_field
    }

    /// Define o campo ativo no painel.
    #[inline]
    pub fn set_active_field(&mut self, field: SearchPanelField) {
        self.active_field = field;
    }

    /// Retorna um [`MiniInput`] editável correspondente ao campo informado, se for caixa de texto.
    #[inline]
    pub fn input_mut(&mut self, field: SearchPanelField) -> Option<&mut MiniInput> {
        match field {
            SearchPanelField::Query => Some(&mut self.query),
            SearchPanelField::Replace => Some(&mut self.replace),
            SearchPanelField::Include => Some(&mut self.include_glob),
            SearchPanelField::Exclude => Some(&mut self.exclude_glob),
            SearchPanelField::Results => None,
        }
    }

    /// Retorna referência imutável para um dos campos de texto.
    #[inline]
    #[must_use]
    pub const fn input(&self, field: SearchPanelField) -> Option<&MiniInput> {
        match field {
            SearchPanelField::Query => Some(&self.query),
            SearchPanelField::Replace => Some(&self.replace),
            SearchPanelField::Include => Some(&self.include_glob),
            SearchPanelField::Exclude => Some(&self.exclude_glob),
            SearchPanelField::Results => None,
        }
    }

    /// Avança ou retrocede entre os controles visíveis do painel via `Tab` / `Shift+Tab`.
    pub fn cycle_field(&mut self, forward: bool) {
        let mut order: [Option<SearchPanelField>; 5] = [None; 5];
        let mut len = 0usize;
        order[len] = Some(SearchPanelField::Query);
        len += 1;
        if self.show_replace {
            order[len] = Some(SearchPanelField::Replace);
            len += 1;
        }
        if self.show_filters {
            order[len] = Some(SearchPanelField::Include);
            len += 1;
            order[len] = Some(SearchPanelField::Exclude);
            len += 1;
        }
        if !self.visible_rows.is_empty() {
            order[len] = Some(SearchPanelField::Results);
            len += 1;
        }
        let current_pos = order[..len]
            .iter()
            .position(|&f| f == Some(self.active_field))
            .unwrap_or(0);
        let next_pos = if forward {
            (current_pos + 1) % len
        } else {
            (current_pos + len - 1) % len
        };
        if let Some(next) = order[next_pos] {
            self.active_field = next;
        }
    }

    /// Retorna a localização atual (`Sidebar` ou `BottomDock`).
    #[inline]
    #[must_use]
    pub const fn location(&self) -> WorkspaceSearchLocation {
        self.location
    }

    /// Define a localização do painel de busca global.
    #[inline]
    pub fn set_location(&mut self, location: WorkspaceSearchLocation) {
        self.location = location;
    }

    /// Retorna a geração monotônica atual da busca.
    #[inline]
    #[must_use]
    pub const fn search_gen(&self) -> u64 {
        self.search_gen
    }

    /// Incrementa e retorna a próxima geração de substituição transacional.
    #[inline]
    pub fn next_replace_gen(&mut self) -> u64 {
        self.replace_gen = self.replace_gen.saturating_add(1).max(1);
        self.replace_gen
    }

    /// Limpa todos os resultados mantendo capacidades alocadas das 5 arenas.
    pub fn clear_results(&mut self) {
        self.files.clear();
        self.matches.clear();
        self.visible_rows.clear();
        self.path_arena.clear();
        self.preview_arena.clear();
        self.file_guards.clear();
        self.total_selected_matches = 0;
        self.pending_pre_stale_count = 0;
        self.truncated = false;
        self.regex_error = None;
        self.status_note.clear();
        self.selected_row = None;
        self.hovered_row = None;
        self.scroll = VerticalScroll::default();
    }

    /// Inicia uma nova geração de busca limpando resultados anteriores sem desalocar arenas.
    pub fn begin_search(&mut self, root: Option<PathBuf>) -> u64 {
        self.search_gen = self.search_gen.saturating_add(1).max(1);
        self.workspace_root = root;
        self.clear_results();
        self.searching = !self.query.text().is_empty();
        self.search_gen
    }

    /// Cancela busca em andamento marcando uma nova geração vazia.
    pub fn cancel_search(&mut self) -> u64 {
        self.search_gen = self.search_gen.saturating_add(1).max(1);
        self.searching = false;
        self.search_gen
    }

    /// Cancela eventual busca em curso, limpa resultados e desvincula a raiz do workspace.
    pub fn reset_for_workspace(&mut self) -> u64 {
        let search_gen = self.cancel_search();
        self.clear_results();
        self.workspace_root = None;
        search_gen
    }

    /// Ingere um lote emitido pelo worker paralelo se `batch_gen == self.search_gen`.
    pub fn append_batch(
        &mut self,
        batch_gen: u64,
        batch_files: Vec<SearchFileBatch>,
        truncated: bool,
    ) -> bool {
        if batch_gen != self.search_gen {
            return false;
        }
        if truncated {
            self.truncated = true;
        }
        for bf in batch_files {
            if bf.matches.is_empty() {
                continue;
            }
            let file_idx_usize = self.files.len();
            let Ok(file_idx) = u32::try_from(file_idx_usize) else {
                self.truncated = true;
                break;
            };
            let path_offset = self.path_arena.len() as u32;
            let raw_path_bytes = bf.full_path.as_bytes();
            let capped_len = raw_path_bytes.len().min(u16::MAX as usize);
            let valid_len = floor_char_boundary_bytes(raw_path_bytes, capped_len);
            self.path_arena
                .extend_from_slice(&raw_path_bytes[..valid_len]);
            let path_len = valid_len as u16;
            let display_prefix_len = (bf.display_prefix_len as usize).min(valid_len) as u16;

            let first_match = self.matches.len() as u32;
            let mut match_count = 0u32;
            for bm in bf.matches {
                let preview_offset = self.preview_arena.len() as u32;
                let preview_bytes = bm.preview.as_bytes();
                let p_cap = preview_bytes.len().min(MAX_WORKSPACE_SEARCH_PREVIEW_BYTES);
                let p_valid = floor_char_boundary_bytes(preview_bytes, p_cap);
                self.preview_arena
                    .extend_from_slice(&preview_bytes[..p_valid]);
                let preview_len = p_valid as u16;
                let p_start = (bm.preview_match_start as usize).min(p_valid) as u16;
                let p_len = (bm.preview_match_len as usize)
                    .min(p_valid.saturating_sub(p_start as usize))
                    as u16;

                self.matches.push(SearchMatchRow {
                    byte_start: bm.byte_start,
                    file_idx,
                    line_number: bm.line_number,
                    preview_offset,
                    match_len: bm.match_len,
                    preview_len,
                    preview_match_start: p_start,
                    preview_match_len: p_len,
                    flags: SearchMatchFlags::SELECTED,
                });
                match_count = match_count.saturating_add(1);
                self.total_selected_matches = self.total_selected_matches.saturating_add(1);
            }

            let (doc_index, doc_gen) = match bf.doc_id {
                Some(id) => (id.index(), id.generation()),
                None => (0, 0),
            };
            let mut flags = bf.flags;
            flags.insert(SearchFileFlags::EXPANDED);

            self.files.push(SearchFileGroup {
                path_offset,
                first_match,
                match_count,
                selected_count: match_count,
                doc_index,
                doc_gen,
                path_len,
                display_prefix_len,
                flags,
                _reserved: 0,
            });
            self.file_guards.push(SearchFileGuard {
                expected_rev: bf.expected_rev,
                fingerprint: bf.fingerprint,
            });

            self.visible_rows.push(SearchVisibleRow {
                kind: SearchRowKind::FileHeader,
                flags: 0,
                _pad: 0,
                index: file_idx,
            });
            if flags.contains(SearchFileFlags::EXPANDED) {
                for rel in 0..match_count {
                    self.visible_rows.push(SearchVisibleRow {
                        kind: SearchRowKind::MatchRow,
                        flags: 0,
                        _pad: 0,
                        index: first_match + rel,
                    });
                }
            }
        }
        if self.selected_row.is_none() && !self.visible_rows.is_empty() {
            self.selected_row = Some(0);
        }
        true
    }

    /// Marca conclusão da busca se `fin_gen == self.search_gen`.
    pub fn finish_search(
        &mut self,
        fin_gen: u64,
        truncated: bool,
        regex_error: Option<String>,
    ) -> bool {
        if fin_gen != self.search_gen {
            return false;
        }
        self.searching = false;
        if truncated {
            self.truncated = true;
        }
        self.regex_error = regex_error.map(CompactString::new);
        true
    }

    /// Reconstrói `visible_rows` in-place preservando a capacidade já alocada.
    pub fn rebuild_visible_rows(&mut self) {
        let prev_selected = self
            .selected_row
            .and_then(|i| self.visible_rows.get(i).copied());
        self.visible_rows.clear();
        for (file_idx, group) in self.files.iter().enumerate() {
            let f_idx = file_idx as u32;
            self.visible_rows.push(SearchVisibleRow {
                kind: SearchRowKind::FileHeader,
                flags: 0,
                _pad: 0,
                index: f_idx,
            });
            if group.is_expanded() {
                for rel in 0..group.match_count {
                    self.visible_rows.push(SearchVisibleRow {
                        kind: SearchRowKind::MatchRow,
                        flags: 0,
                        _pad: 0,
                        index: group.first_match + rel,
                    });
                }
            }
        }
        if self.visible_rows.is_empty() {
            self.selected_row = None;
        } else if let Some(prev) = prev_selected {
            self.selected_row = self
                .visible_rows
                .iter()
                .position(|r| r.kind == prev.kind && r.index == prev.index)
                .or(Some(0));
        } else {
            self.selected_row = Some(0);
        }
    }

    /// Alterna expansão/colapso de um arquivo e reconstrói `visible_rows` sem novas alocações.
    pub fn toggle_file_expand(&mut self, file_idx: usize) -> bool {
        let Some(group) = self.files.get_mut(file_idx) else {
            return false;
        };
        group.flags.toggle(SearchFileFlags::EXPANDED);
        self.rebuild_visible_rows();
        true
    }

    /// Marca ou desmarca todas as ocorrências de `file_idx` por bitflags sem alocações.
    pub fn toggle_file_selected(&mut self, file_idx: usize) -> bool {
        let Some(group) = self.files.get(file_idx).copied() else {
            return false;
        };
        let target_select = !group.is_all_selected();
        let start = group.first_match as usize;
        let end = start
            .saturating_add(group.match_count as usize)
            .min(self.matches.len());
        let mut selected = 0u32;
        for row in &mut self.matches[start..end] {
            let was = row.is_selected();
            if target_select {
                row.flags.insert(SearchMatchFlags::SELECTED);
                selected = selected.saturating_add(1);
                if !was {
                    self.total_selected_matches = self.total_selected_matches.saturating_add(1);
                }
            } else {
                row.flags.remove(SearchMatchFlags::SELECTED);
                if was {
                    self.total_selected_matches = self.total_selected_matches.saturating_sub(1);
                }
            }
        }
        self.files[file_idx].selected_count = selected;
        true
    }

    /// Alterna bitflag `SELECTED` de uma única ocorrência sem alocações.
    pub fn toggle_match_selected(&mut self, match_idx: usize) -> bool {
        let Some(row) = self.matches.get_mut(match_idx) else {
            return false;
        };
        let file_idx = row.file_idx as usize;
        let was = row.is_selected();
        row.flags.toggle(SearchMatchFlags::SELECTED);
        if was {
            self.total_selected_matches = self.total_selected_matches.saturating_sub(1);
            if let Some(group) = self.files.get_mut(file_idx) {
                group.selected_count = group.selected_count.saturating_sub(1);
            }
        } else {
            self.total_selected_matches = self.total_selected_matches.saturating_add(1);
            if let Some(group) = self.files.get_mut(file_idx) {
                group.selected_count = group
                    .selected_count
                    .saturating_add(1)
                    .min(group.match_count);
            }
        }
        true
    }

    /// Alterna checkbox do item visível em `visible_idx` (`FileHeader` ou `MatchRow`).
    pub fn toggle_visible_row_checked(&mut self, visible_idx: usize) -> bool {
        let Some(vis) = self.visible_rows.get(visible_idx).copied() else {
            return false;
        };
        match vis.kind {
            SearchRowKind::FileHeader => self.toggle_file_selected(vis.index as usize),
            SearchRowKind::MatchRow => self.toggle_match_selected(vis.index as usize),
        }
    }

    /// Retorna caminho completo UTF-8 de `files[file_idx]`.
    #[inline]
    #[must_use]
    pub fn file_full_path(&self, file_idx: usize) -> &str {
        let Some(group) = self.files.get(file_idx) else {
            return "";
        };
        let start = group.path_offset as usize;
        let end = start
            .saturating_add(group.path_len as usize)
            .min(self.path_arena.len());
        core::str::from_utf8(&self.path_arena[start..end]).unwrap_or("")
    }

    /// Retorna caminho relativo/de exibição UTF-8 de `files[file_idx]`.
    #[inline]
    #[must_use]
    pub fn file_display_path(&self, file_idx: usize) -> &str {
        let Some(group) = self.files.get(file_idx) else {
            return "";
        };
        let start = (group.path_offset as usize)
            .saturating_add(group.display_prefix_len as usize)
            .min(self.path_arena.len());
        let end = (group.path_offset as usize)
            .saturating_add(group.path_len as usize)
            .min(self.path_arena.len());
        if start >= end {
            return self.file_full_path(file_idx);
        }
        core::str::from_utf8(&self.path_arena[start..end]).unwrap_or("")
    }

    /// Retorna trecho de preview UTF-8 de `matches[match_idx]`.
    #[inline]
    #[must_use]
    pub fn match_preview(&self, match_idx: usize) -> &str {
        let Some(m) = self.matches.get(match_idx) else {
            return "";
        };
        let start = m.preview_offset as usize;
        let end = start
            .saturating_add(m.preview_len as usize)
            .min(self.preview_arena.len());
        core::str::from_utf8(&self.preview_arena[start..end]).unwrap_or("")
    }

    /// Formata o preview inline de substituição anexando diretamente ao `out` reciclável (`0` alocações).
    pub fn append_inline_replace_preview(&self, matched_slice: &str, out: &mut String) {
        let tpl = self.replace.text();
        if !self.use_regex {
            out.push_str(tpl);
            return;
        }
        let bytes = tpl.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'$' && i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'$' => {
                        out.push('$');
                        i += 2;
                        continue;
                    }
                    b'&' | b'0' => {
                        out.push_str(matched_slice);
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            if let Some(ch) = tpl[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    /// Formata o resumo de status diretamente no `out` reciclável (`0` alocações).
    pub fn write_status_summary(&self, out: &mut String) {
        out.clear();
        if let Some(err) = &self.regex_error {
            out.push_str(tr("Regex error: "));
            out.push_str(err.as_str());
            return;
        }
        if !self.status_note.is_empty() && !self.searching {
            out.push_str(self.status_note.as_str());
            return;
        }
        let files_word = tr(if self.files.len() == 1 {
            "file"
        } else {
            "files"
        });
        if self.searching {
            let _ = write!(
                out,
                "{} {} {} {} {}",
                tr("Searching..."),
                self.matches.len(),
                tr("in"),
                self.files.len(),
                files_word
            );
            return;
        }
        if self.query.text().is_empty() {
            out.push_str(tr("Type to search"));
            return;
        }
        let plus = if self.truncated { "+" } else { "" };
        let _ = write!(
            out,
            "{}{} {} {} {}",
            self.matches.len(),
            plus,
            tr("in"),
            self.files.len(),
            files_word
        );
        if self.show_replace {
            let _ = write!(out, " ({} {})", self.total_selected_matches, tr("checked"));
        }
    }

    /// Retorna fatia `O(1)` de linhas visíveis `[first..end]`.
    #[inline]
    #[must_use]
    pub fn visible_slice(&self, first: usize, end: usize) -> &[SearchVisibleRow] {
        let lo = first.min(self.visible_rows.len());
        let hi = end.clamp(lo, self.visible_rows.len());
        &self.visible_rows[lo..hi]
    }

    /// Move a seleção na lista visível e garante visibilidade vertical.
    pub fn move_selection(&mut self, delta: isize, row_h: f32) -> Option<usize> {
        let total = self.visible_rows.len();
        if total == 0 {
            self.selected_row = None;
            return None;
        }
        let cur = self.selected_row.unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, (total - 1) as isize) as usize;
        self.selected_row = Some(next);
        self.ensure_row_visible(next, row_h);
        Some(next)
    }

    /// Seleciona primeira linha visível.
    pub fn select_first(&mut self, row_h: f32) {
        if !self.visible_rows.is_empty() {
            self.selected_row = Some(0);
            self.ensure_row_visible(0, row_h);
        }
    }

    /// Seleciona última linha visível.
    pub fn select_last(&mut self, row_h: f32) {
        if let Some(last) = self.visible_rows.len().checked_sub(1) {
            self.selected_row = Some(last);
            self.ensure_row_visible(last, row_h);
        }
    }

    /// Avança (`F4`) ou retrocede (`Shift+F4`) para a próxima/anterior ocorrência real (`MatchRow`).
    pub fn step_match(&mut self, forward: bool, row_h: f32) -> Option<(u32, u32)> {
        if self.matches.is_empty() {
            return None;
        }
        let current_match_idx = self.selected_row.and_then(|vis_i| {
            let vis = self.visible_rows.get(vis_i)?;
            match vis.kind {
                SearchRowKind::MatchRow => Some(vis.index as usize),
                SearchRowKind::FileHeader => self
                    .files
                    .get(vis.index as usize)
                    .map(|g| g.first_match as usize),
            }
        });
        let total = self.matches.len();
        let next_match = match (current_match_idx, forward) {
            (None, true) => 0,
            (None, false) => total - 1,
            (Some(cur), true) => (cur + 1) % total,
            (Some(cur), false) => (cur + total - 1) % total,
        };
        let file_idx = self.matches[next_match].file_idx;
        if let Some(group) = self.files.get_mut(file_idx as usize)
            && !group.is_expanded()
        {
            group.flags.insert(SearchFileFlags::EXPANDED);
            self.rebuild_visible_rows();
        }
        if let Some(vis_i) = self
            .visible_rows
            .iter()
            .position(|v| v.kind == SearchRowKind::MatchRow && v.index == next_match as u32)
        {
            self.selected_row = Some(vis_i);
            self.ensure_row_visible(vis_i, row_h);
        }
        Some((file_idx, next_match as u32))
    }

    /// Garante visibilidade vertical da linha visível `row_idx`.
    pub fn ensure_row_visible(&mut self, row_idx: usize, row_h: f32) {
        let rh = row_h.max(1.0);
        self.scroll
            .ensure_row_visible(row_idx as u64, self.last_list_height_px, rh);
        self.scroll.clamp_to_max(self.max_scroll(rh), rh);
    }

    /// Rola a lista por delta em pixels retornando o deslocamento aplicado.
    pub fn scroll_by_px(&mut self, delta_px: f64, row_h: f32) -> f64 {
        let rh = row_h.max(1.0);
        let max_s = self.max_scroll(rh);
        self.scroll.scroll_by_pixels_bounded(delta_px, rh, max_s)
    }

    /// Rola diretamente pela fração normalizada `[0.0, 1.0]` da scrollbar.
    pub fn scroll_to_fraction(&mut self, frac: f64, row_h: f32) {
        let rh = row_h.max(1.0);
        let target = self.max_scroll_px(rh) * frac.clamp(0.0, 1.0);
        self.scroll = VerticalScroll::from_pixels_f64(target, rh);
    }

    /// Altura máxima rolável em pixels.
    #[inline]
    #[must_use]
    pub fn max_scroll_px(&self, row_h: f32) -> f64 {
        let content_h = (self.visible_rows.len() as f64) * f64::from(row_h.max(1.0));
        (content_h - f64::from(self.last_list_height_px)).max(0.0)
    }

    /// Limite superior canônico para [`VerticalScroll::clamp_to_max`].
    #[inline]
    #[must_use]
    pub fn max_scroll(&self, row_h: f32) -> VerticalScroll {
        let rh = row_h.max(1.0);
        VerticalScroll::from_pixels_f64(self.max_scroll_px(rh), rh)
    }

    /// Fração de rolagem `[0.0, 1.0]` para projeção da scrollbar.
    #[inline]
    #[must_use]
    pub fn scroll_fraction(&self, row_h: f32) -> f64 {
        let rh = row_h.max(1.0);
        let max_s = self.max_scroll_px(rh);
        if max_s <= 0.0 {
            0.0
        } else {
            (self.scroll.total_pixels_f64(rh) / max_s).clamp(0.0, 1.0)
        }
    }

    /// Atualiza altura observada da área de resultados no último frame.
    #[inline]
    pub fn set_last_list_height_px(&mut self, height_px: f32) {
        self.last_list_height_px = height_px.max(0.0);
    }

    /// Define status operacional (ex.: resumo após substituição em massa) e encerra flag `replacing`.
    pub fn set_status_note(&mut self, note: impl Into<CompactString>, replacing: bool) {
        self.status_note = note.into();
        self.replacing = replacing;
    }

    /// Marca flag `replacing` antes de disparar `ApplyWorkspaceReplace`.
    #[inline]
    pub fn set_replacing(&mut self, replacing: bool) {
        self.replacing = replacing;
    }

    /// Registra quantidade de alvos abertos já obsoletos detectados no disparo da transação.
    #[inline]
    pub fn set_pending_pre_stale_count(&mut self, count: usize) {
        self.pending_pre_stale_count = count;
    }

    /// Consome a contagem pendente de alvos obsoletos pré-filtrados no disparo.
    #[inline]
    pub fn take_pending_pre_stale_count(&mut self) -> usize {
        core::mem::take(&mut self.pending_pre_stale_count)
    }

    /// Marca ocorrências selecionadas de `file_idx` como substituídas (`REPLACED`) e desmarca seleção.
    pub fn mark_file_selected_replaced(&mut self, file_idx: usize) {
        let Some(group) = self.files.get(file_idx).copied() else {
            return;
        };
        let start = group.first_match as usize;
        let end = start
            .saturating_add(group.match_count as usize)
            .min(self.matches.len());
        let mut unselected = 0usize;
        let mut remaining_selected = 0u32;
        for row in &mut self.matches[start..end] {
            if row.is_selected() {
                row.flags
                    .remove(SearchMatchFlags::SELECTED | SearchMatchFlags::STALE);
                row.flags.insert(SearchMatchFlags::REPLACED);
                unselected += 1;
            } else if row.flags.contains(SearchMatchFlags::SELECTED) {
                remaining_selected = remaining_selected.saturating_add(1);
            }
        }
        self.total_selected_matches = self.total_selected_matches.saturating_sub(unselected);
        if let Some(g) = self.files.get_mut(file_idx) {
            g.selected_count = remaining_selected;
            g.flags.remove(SearchFileFlags::STALE);
        }
    }

    /// Marca grupo `file_idx` e suas ocorrências selecionadas como `STALE`.
    pub fn mark_file_stale(&mut self, file_idx: usize) {
        let Some(group) = self.files.get_mut(file_idx) else {
            return;
        };
        group.flags.insert(SearchFileFlags::STALE);
        let start = group.first_match as usize;
        let end = start
            .saturating_add(group.match_count as usize)
            .min(self.matches.len());
        for row in &mut self.matches[start..end] {
            if row.is_selected() {
                row.flags.insert(SearchMatchFlags::STALE);
            }
        }
    }

    // --- Acessores de leitura para renderização e workers ---

    /// Tabela de grupos de arquivos (`32 B` por entrada).
    #[inline]
    #[must_use]
    pub fn files(&self) -> &[SearchFileGroup] {
        &self.files
    }

    /// Tabela mutável de grupos de arquivos.
    #[inline]
    pub fn files_mut(&mut self) -> &mut [SearchFileGroup] {
        &mut self.files
    }

    /// Tabela de ocorrências (`32 B` por entrada).
    #[inline]
    #[must_use]
    pub fn matches(&self) -> &[SearchMatchRow] {
        &self.matches
    }

    /// Tabela mutável de ocorrências.
    #[inline]
    pub fn matches_mut(&mut self) -> &mut [SearchMatchRow] {
        &mut self.matches
    }

    /// Lista achatada visível (`8 B` por entrada).
    #[inline]
    #[must_use]
    pub fn visible_rows(&self) -> &[SearchVisibleRow] {
        &self.visible_rows
    }

    /// Guardas transacionais alinhadas 1:1 com `files`.
    #[inline]
    #[must_use]
    pub fn file_guards(&self) -> &[SearchFileGuard] {
        &self.file_guards
    }

    /// Quantidade total de ocorrências marcadas para substituição.
    #[inline]
    #[must_use]
    pub const fn total_selected_matches(&self) -> usize {
        self.total_selected_matches
    }

    /// Linha atualmente selecionada no teclado (`visible_rows` index).
    #[inline]
    #[must_use]
    pub const fn selected_row(&self) -> Option<usize> {
        self.selected_row
    }

    /// Define linha selecionada manualmente.
    #[inline]
    pub fn set_selected_row(&mut self, row: Option<usize>) {
        self.selected_row = row.filter(|&i| i < self.visible_rows.len());
    }

    /// Linha sob o ponteiro do mouse (`visible_rows` index).
    #[inline]
    #[must_use]
    pub const fn hovered_row(&self) -> Option<usize> {
        self.hovered_row
    }

    /// Define linha sob o ponteiro do mouse.
    #[inline]
    pub fn set_hovered_row(&mut self, row: Option<usize>) {
        self.hovered_row = row;
    }

    /// Estado de rolagem vertical da lista de resultados.
    #[inline]
    #[must_use]
    pub const fn scroll(&self) -> VerticalScroll {
        self.scroll
    }

    /// Retorna `true` se há busca em andamento.
    #[inline]
    #[must_use]
    pub const fn is_searching(&self) -> bool {
        self.searching
    }

    /// Retorna `true` se há transação de replace em andamento.
    #[inline]
    #[must_use]
    pub const fn is_replacing(&self) -> bool {
        self.replacing
    }

    /// Retorna `true` se os resultados foram truncados pelo teto.
    #[inline]
    #[must_use]
    pub const fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Retorna erro de regex compilada no worker, se houver.
    #[inline]
    #[must_use]
    pub fn regex_error(&self) -> Option<&str> {
        self.regex_error.as_deref()
    }

    /// Retorna raiz associada à busca atual.
    #[inline]
    #[must_use]
    pub fn workspace_root(&self) -> Option<&std::path::Path> {
        self.workspace_root.as_deref()
    }
}

#[inline]
fn floor_char_boundary_bytes(bytes: &[u8], idx: usize) -> usize {
    let mut idx = idx.min(bytes.len());
    if idx == bytes.len() {
        return idx;
    }
    while idx > 0 && (bytes[idx] & 0b1100_0000) == 0b1000_0000 {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::Arena;
    use crate::search_protocol::SearchBatchMatch;

    fn sample_batch(path: &str, doc_id: Option<DocumentId>) -> SearchFileBatch {
        SearchFileBatch {
            full_path: path.to_owned(),
            display_prefix_len: 10,
            doc_id,
            expected_rev: 3,
            fingerprint: None,
            flags: SearchFileFlags::EXPANDED,
            matches: vec![
                SearchBatchMatch {
                    byte_start: 10,
                    match_len: 3,
                    line_number: 2,
                    preview: "fn foo() -> i32 { 1 }".to_owned(),
                    preview_match_start: 3,
                    preview_match_len: 3,
                },
                SearchBatchMatch {
                    byte_start: 42,
                    match_len: 3,
                    line_number: 7,
                    preview: "let x = foo();".to_owned(),
                    preview_match_start: 8,
                    preview_match_len: 3,
                },
            ],
        }
    }

    #[test]
    fn soa_batch_ingestion_expand_toggle_bitflags_and_navigation() {
        let mut docs: Arena<DocumentId, ()> = Arena::new();
        let d1 = docs.insert(());
        let mut st = WorkspaceSearchState::new();
        st.query.set_text("foo", false);
        let gen_id = st.begin_search(None);
        st.set_last_list_height_px(200.0);

        // Stale gen é ignorado.
        assert!(!st.append_batch(gen_id + 1, vec![sample_batch("/ws/src/a.rs", None)], false));
        assert!(st.files().is_empty());

        // Lote válido popula as 5 arenas + visible_rows em O(1).
        assert!(st.append_batch(
            gen_id,
            vec![
                sample_batch("/workspace/crates/a.rs", Some(d1)),
                sample_batch("/workspace/crates/b.rs", None),
            ],
            false,
        ));
        assert_eq!(st.files().len(), 2);
        assert_eq!(st.matches().len(), 4);
        assert_eq!(st.visible_rows().len(), 6);
        assert_eq!(st.files()[0].doc_id(), Some(d1));
        assert_eq!(st.files()[1].doc_id(), None);
        assert_eq!(st.file_display_path(0), "/crates/a.rs");
        assert_eq!(st.total_selected_matches(), 4);

        // Toggle bitflag individual e por grupo sem alocar novas arenas.
        assert!(st.toggle_match_selected(0));
        assert_eq!(st.total_selected_matches(), 3);
        assert!(st.files()[0].is_partially_selected());
        assert!(st.toggle_file_selected(0)); // -> 100% selecionado
        assert!(st.files()[0].is_all_selected());
        assert_eq!(st.total_selected_matches(), 4);
        assert!(st.toggle_file_selected(0)); // -> 0% selecionado
        assert_eq!(st.total_selected_matches(), 2);

        // Colapsa grupo 0 -> visible_rows reduz para 4 entradas (Header 0, Header 1 + 2 matches).
        assert!(st.toggle_file_expand(0));
        assert_eq!(st.visible_rows().len(), 4);

        // Navegação F4 avança entre ocorrências e reabre grupos colapsados automaticamente.
        st.set_selected_row(Some(0));
        let next = st.step_match(true, 20.0).expect("next");
        assert_eq!(next, (0, 1));
        assert!(st.files()[0].is_expanded());
        assert_eq!(st.step_match(true, 20.0), Some((1, 2)));
        assert_eq!(st.step_match(false, 20.0), Some((0, 1)));
    }

    #[test]
    fn inline_replace_preview_formats_into_existing_scratch_without_extra_types() {
        let mut st = WorkspaceSearchState::new();
        st.replace.set_text("bar_$0_$$", false);
        st.use_regex = true;
        let mut scratch = String::with_capacity(64);
        st.append_inline_replace_preview("foo", &mut scratch);
        assert_eq!(scratch, "bar_foo_$");

        scratch.clear();
        st.use_regex = false;
        st.append_inline_replace_preview("foo", &mut scratch);
        assert_eq!(scratch, "bar_$0_$$");
    }
}
