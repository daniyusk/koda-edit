//! Cache plano de geometria interativa ([`HitLayout`]), rastreador determinístico
//! de múltiplos cliques ([`ClickTracker`]) e máquina de estado de arraste ([`DragState`]).
//!
//! O [`HitLayout`] é reconstruído a cada [`crate::EditorCore::build_render_frame`]
//! e consultado em ordem reversa de Z-order:
//! `overlays -> abas -> divisores BSP -> scrollbars -> gutter -> área de texto`.

use core::ops::Range;

use koda_text::{ByteOffset, TextMeasurer, VisualSpanKind};

use crate::arena::{BspNodeId, DocumentId, PaneId, TermId, ViewId};
use crate::overlay::FindField;
use crate::render_frame::Rect;
use crate::search_panel::SearchPanelField;
use crate::workspace::SplitAxis;

/// Intervalo máximo em milissegundos entre cliques consecutivos para compor
/// duplo ou triplo clique.
pub const MULTI_CLICK_MAX_DT_MS: u64 = 400;

/// Distância euclidiana máxima em pixels entre cliques consecutivos para compor
/// duplo ou triplo clique.
pub const MULTI_CLICK_MAX_DIST_PX: f32 = 4.0;

/// Margem extra (em pixels de cada lado) aplicada ao retângulo de hit dos divisores BSP.
pub const DIVIDER_HIT_SLOP_PX: f32 = 3.0;

/// Identificador de botão clicável dentro de um overlay (ex.: barra Find/Replace).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OverlayButtonId {
    /// Alternar sensibilidade a maiúsculas (`Aa`).
    FindCaseSensitive,
    /// Alternar modo expressão regular (`.*`).
    FindRegex,
    /// Ocorrência anterior (`↑`).
    FindPrev,
    /// Próxima ocorrência (`↓`).
    FindNext,
    /// Substituir ocorrência atual.
    ReplaceCurrent,
    /// Substituir todas as ocorrências.
    ReplaceAll,
    /// Fechar barra de busca.
    FindClose,
    /// Confirmar operação de arquivo no prompt (`Create` / `Rename` / `Delete`).
    FileOpConfirm,
    /// Cancelar operação de arquivo no prompt.
    FileOpCancel,
    /// Salvar o documento sujo atual no modal `DirtyConfirm`.
    DirtyConfirmSave,
    /// Salvar o documento atual e todos os demais sujos na fila `DirtyConfirm`.
    DirtyConfirmSaveAll,
    /// Descartar alterações não salvas do documento atual em `DirtyConfirm`.
    DirtyConfirmDontSave,
    /// Cancelar o fechamento em `DirtyConfirm`.
    DirtyConfirmCancel,
    /// Alternar exibição de arquivos ocultos no `PathPicker`.
    PathPickerToggleHidden,
    /// Confirmar o caminho/seleção atual no `PathPicker`.
    PathPickerConfirm,
    /// Cancelar o `PathPicker`.
    PathPickerCancel,
}

/// Identificador de botão ou aba interativa dentro do painel de busca global (`Pilar 3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkspaceSearchButtonId {
    /// Alternar modo Explorador de Arquivos (`Explorer`) na sidebar.
    SwitchToExplorer,
    /// Alternar modo Busca Global (`Search`) na sidebar ou dock inferior.
    SwitchToSearch,
    /// Alternar modo Terminal Integrado (`Terminal`) no `BottomDock`.
    SwitchToTerminal,
    /// Alternar para o painel Git (*source control*) na sidebar.
    SwitchToGit,
    /// Alternar acoplamento entre barra lateral esquerda e `BottomDock`.
    ToggleLocation,
    /// Fechar ou ocultar o painel de busca global.
    Close,
    /// Exibir ou ocultar campo e preview inline de substituição.
    ToggleReplace,
    /// Alternar sensibilidade a maiúsculas/minúsculas (`Aa`).
    CaseSensitive,
    /// Alternar busca por expressão regular (`.*`).
    Regex,
    /// Executar `Replace All in Workspace` transacional nos itens marcados.
    ReplaceAll,
}

/// Alvo lógico resolvido por [`HitLayout::hit_test`] em ordem reversa de Z-order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HitTarget {
    /// Show sibling files via quick open.
    Breadcrumb(crate::PaneId),
    /// Click the current declaration to open the symbol picker.
    Outline(crate::PaneId),
    /// Jump to a relative position in the document.
    Minimap(crate::PaneId, Rect, u32),
    /// Alvo dentro do painel Git.
    Scm(crate::scm_frame::ScmHit),
    /// Button on an inline comparison.
    DiffAction {
        /// Comparison document.
        doc_id: crate::DocumentId,
        /// Index of the change.
        hunk: usize,
        /// Requested operation.
        action: crate::diff_view::DiffAction,
    },
    /// Alvo dentro da lista de extensões.
    Extensions(crate::extensions_panel::ExtensionsHit),
    /// Alvo dentro das abas `PROBLEMS` / `OUTPUT` ou cabeçalho de modos do painel inferior.
    BottomPanel(crate::bottom_panel::BottomPanelHit),
    /// Alvo dentro da página nativa de Configurações (`PaneItem::Settings`).
    Settings(crate::settings_page::SettingsHit),
    /// Controle do chrome (barra superior, tela inicial, cabeçalho do Explorador).
    Chrome(crate::chrome_ids::ChromeButtonId),
    /// Entrada `n` do menu aberto.
    MenuItem(usize),
    /// Área fora do menu aberto (fecha o menu).
    MenuBackdrop,
    /// Campo de entrada da barra Find/Replace.
    FindInput {
        /// Campo clicado (`Query` ou `Replace`).
        field: FindField,
        /// Retângulo interno de texto do campo.
        text_rect: Rect,
    },
    /// Botão clicável dentro do overlay Find/Replace.
    OverlayButton(OverlayButtonId),
    /// Campo de entrada de texto do Picker (`Command Palette` / `Quick Open`).
    PickerInput {
        /// Retângulo interno de texto do campo.
        text_rect: Rect,
    },
    /// Item da lista do Picker (índice absoluto em `PickerState::items`).
    PickerItem(usize),
    /// Campo de caminho editável do `PathPicker`.
    PathPickerInput {
        /// Retângulo interno de texto do campo.
        text_rect: Rect,
    },
    /// Item da lista do `PathPicker` (índice absoluto em `PathPickerState::picker.items`).
    PathPickerItem(usize),
    /// Item da lista do popup de Autocomplete LSP (índice absoluto em `CompletionSession::filtered`).
    CompletionItem(usize),
    /// Campo de entrada do prompt inline de Rename (`F2`).
    RenameInput {
        /// Retângulo interno de texto do campo.
        text_rect: Rect,
    },
    /// Campo de entrada do prompt de operações de arquivo (`Create` / `Rename` / `DeletePermanent`).
    FileOpPromptInput {
        /// Retângulo interno de texto do campo.
        text_rect: Rect,
    },
    /// Área neutra de um painel de overlay (consome clique sem repassar ao editor).
    OverlayPanel,
    /// Clique fora do Picker modal (fecha o picker).
    PickerBackdrop,
    /// Divisor vertical de `1 px` da barra lateral ortogonal (`SidebarDock`).
    SidebarDivider {
        /// Retângulo total do workspace (para calcular nova largura lógica durante arraste).
        workspace_bounds: Rect,
    },
    /// Thumb da barra de rolagem vertical da barra lateral.
    SidebarScrollbarThumb {
        /// Retângulo da trilha completa.
        track_rect: Rect,
        /// Retângulo atual do thumb.
        thumb_rect: Rect,
    },
    /// Trilha (fora do thumb) da barra de rolagem vertical da barra lateral.
    SidebarScrollbarTrack {
        /// Retângulo da trilha completa.
        track_rect: Rect,
    },
    /// Campo de filtro rápido inline (`/`) dentro da barra lateral.
    SidebarFilterInput {
        /// Retângulo interno de texto do filtro.
        text_rect: Rect,
    },
    /// Linha visível de arquivo/pasta na barra lateral.
    SidebarRow {
        /// Índice na lista atualmente projetada (`visible_rows` ou `filtered_rows`).
        visible_index: usize,
        /// Identificador do nó na arena [`crate::FileTreeState`].
        node_id: u32,
        /// `true` quando o clique incidiu diretamente sobre a região do chevron `▸`/`▾`.
        is_chevron: bool,
    },
    /// Campo livre na barra de abas ou conteúdo do painel de busca global.
    WorkspaceSearchArea,
    /// Caixa editável (`Query` / `Replace` / `Include` / `Exclude`) do painel de busca global.
    WorkspaceSearchInput {
        /// Sub-campo clicado.
        field: SearchPanelField,
        /// Retângulo interno de texto do campo.
        text_rect: Rect,
    },
    /// Botão ou aba interativa do painel de busca global (`Sidebar` ou `BottomDock`).
    WorkspaceSearchButton(WorkspaceSearchButtonId),
    /// Linha visível de arquivo ou ocorrência no painel de busca global.
    WorkspaceSearchRow {
        /// Índice em `WorkspaceSearchState::visible_rows`.
        visible_index: usize,
        /// `true` quando o clique acertou o checkbox `[x]` / `[-]` / `[ ]`.
        is_checkbox: bool,
        /// `true` quando o clique acertou o chevron `▸`/`▾` do grupo de arquivo.
        is_chevron: bool,
    },
    /// Thumb da barra de rolagem vertical da lista de busca global.
    WorkspaceSearchScrollbarThumb {
        /// Retângulo da trilha completa.
        track_rect: Rect,
        /// Retângulo atual do thumb.
        thumb_rect: Rect,
    },
    /// Trilha (fora do thumb) da scrollbar vertical da lista de busca global.
    WorkspaceSearchScrollbarTrack {
        /// Retângulo da trilha completa.
        track_rect: Rect,
    },
    /// Área livre da barra lateral (foca a sidebar sem ativar linha).
    SidebarArea,
    /// Divisor horizontal acima do painel inferior de terminal (`BottomDock`).
    BottomDockDivider {
        /// Retângulo direito do workspace (`sidebar_right..viewport_right`).
        area_bounds: Rect,
    },
    /// Botão `×` de fechamento em uma aba do `BottomDock`.
    BottomDockTabClose {
        /// Índice da aba no dock inferior.
        tab_index: usize,
    },
    /// Corpo de uma aba de terminal no `BottomDock`.
    BottomDockTabItem {
        /// Índice da aba no dock inferior.
        tab_index: usize,
        /// Retângulo da aba na barra.
        rect: Rect,
    },
    /// Área livre da barra de abas do `BottomDock`.
    BottomDockTabBar,
    /// Área de células de um terminal integrado (em `BottomDock` ou painel BSP).
    TerminalArea {
        /// Identificador da sessão de terminal.
        term_id: TermId,
        /// Painel BSP dono, ou `None` quando no `BottomDock`.
        pane_id: Option<PaneId>,
        /// Retângulo útil das células do terminal.
        content_rect: Rect,
        /// Largura nominal de uma célula em pixels.
        cell_w: f32,
        /// Altura nominal de uma linha em pixels.
        cell_h: f32,
    },
    /// Botão `×` de fechamento em uma aba de um painel BSP.
    TabClose {
        /// Painel folha dono da aba.
        pane_id: PaneId,
        /// Índice da aba no painel.
        tab_index: usize,
    },
    /// Corpo de uma aba clicável/arrastável.
    TabItem {
        /// Painel folha dono da aba.
        pane_id: PaneId,
        /// Índice da aba no painel.
        tab_index: usize,
        /// Retângulo da aba na barra.
        rect: Rect,
    },
    /// Área livre da barra de abas.
    TabBar {
        /// Painel folha dono da barra.
        pane_id: PaneId,
    },
    /// Barra de aviso não bloqueante de conflito externo em disco no topo do painel.
    PaneConflictBanner {
        /// Painel que exibe o banner.
        pane_id: PaneId,
    },
    /// Botão interativo do banner não bloqueante de conflito externo (`Reload` / `Keep` / `View Diff`).
    PaneConflictButton {
        /// Painel clicado.
        pane_id: PaneId,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Ação do botão clicado.
        action: crate::render_frame::ConflictBannerAction,
    },
    /// Divisor entre sub-árvores BSP.
    PaneDivider {
        /// Nó `Split` correspondente na arena BSP.
        node_id: BspNodeId,
        /// Eixo de divisão do split.
        axis: SplitAxis,
        /// Retângulo total do nó `Split` para recalcular `ratio`.
        split_bounds: Rect,
    },
    /// Thumb da barra de rolagem vertical.
    ScrollbarThumb {
        /// Painel folha dono da scrollbar.
        pane_id: PaneId,
        /// View rolada pela scrollbar.
        view_id: ViewId,
        /// Retângulo da trilha completa.
        track_rect: Rect,
        /// Retângulo atual do thumb.
        thumb_rect: Rect,
    },
    /// Trilha (fora do thumb) da barra de rolagem vertical.
    ScrollbarTrack {
        /// Painel folha dono da scrollbar.
        pane_id: PaneId,
        /// View rolada pela scrollbar.
        view_id: ViewId,
        /// Retângulo da trilha completa.
        track_rect: Rect,
    },
    /// Calha de números de linha (gutter).
    Gutter {
        /// Painel folha dono do gutter.
        pane_id: PaneId,
        /// View correspondente.
        view_id: ViewId,
    },
    /// Área útil de texto de um painel folha.
    TextArea {
        /// Painel folha clicado.
        pane_id: PaneId,
        /// View correspondente.
        view_id: ViewId,
        /// Retângulo de texto do painel.
        text_rect: Rect,
    },
}

/// Span horizontal recortado ao `Viewport2D` retido para `TextMeasurer::hit_test_x`.
///
/// Referencia sua fatia UTF-8 via `text_range` dentro de [`HitPaneRows::text_buf`],
/// eliminando o clone duplicado de `CompactString` entre `RenderSpan` e `HitSpan`.
#[derive(Debug, Clone, PartialEq)]
pub struct HitSpan {
    /// Classificação do span (`Text`, `Tab`, etc.).
    pub kind: VisualSpanKind,
    /// Intervalo canônico em bytes UTF-8 no buffer.
    pub byte_range: Range<ByteOffset>,
    /// Posição horizontal inicial no documento (antes de subtrair `scroll_x`).
    pub doc_x_start: f32,
    /// Posição horizontal final no documento.
    pub doc_x_end: f32,
    /// Faixa em bytes da fatia UTF-8 dentro de [`HitPaneRows::text_buf`].
    pub text_range: Range<usize>,
}

/// Linha visual recortada retida no [`HitLayout`] para hit-testing preciso.
#[derive(Debug, Clone, PartialEq)]
pub struct HitRow {
    /// Linha lógica 0-based.
    pub logical_row: u32,
    /// Sublinha visual 0-based.
    pub wrap_subrow: u32,
    /// Topo da linha em pixels do viewport.
    pub y: f32,
    /// Altura da linha em pixels.
    pub height: f32,
    /// Intervalo visível de bytes nesta linha.
    pub byte_range: Range<ByteOffset>,
    /// Coordenada horizontal inicial no documento.
    pub doc_x_start: f32,
    /// Coordenada horizontal final no documento.
    pub doc_x_end: f32,
    /// Spans recortados ao `Viewport2D`.
    pub spans: Vec<HitSpan>,
}

/// Geometria de texto retida por painel no [`HitLayout`].
#[derive(Debug, Clone, PartialEq)]
pub struct HitPaneRows {
    /// Painel folha.
    pub pane_id: PaneId,
    /// View ativa do painel.
    pub view_id: ViewId,
    /// Retângulo da calha de números de linha.
    pub gutter_rect: Rect,
    /// Retângulo da área útil de texto.
    pub text_rect: Rect,
    /// Deslocamento horizontal (`scroll_x`) utilizado na projeção.
    pub scroll_x: f32,
    /// Arena UTF-8 contígua compartilhada por todos os [`HitSpan`] deste painel (reutilizada entre frames).
    pub text_buf: String,
    /// Linhas visíveis recortadas.
    pub rows: Vec<HitRow>,
}

impl HitPaneRows {
    /// Retorna a fatia UTF-8 recortada associada a `span` a partir de [`Self::text_buf`].
    #[inline]
    #[must_use]
    pub fn span_text(&self, span: &HitSpan) -> &str {
        self.text_buf.get(span.text_range.clone()).unwrap_or("")
    }

    /// Encontra a [`HitRow`] mais próxima de `y` (clamped para cima/baixo durante drag).
    pub fn row_at_y(&self, y: f32) -> Option<&HitRow> {
        if self.rows.is_empty() {
            return None;
        }
        if y < self.rows[0].y {
            return Some(&self.rows[0]);
        }
        for row in &self.rows {
            if y >= row.y && y < row.y + row.height {
                return Some(row);
            }
        }
        self.rows.last()
    }

    /// Resolve o alvo clicado em `(x, y)` distinguindo texto normal ([`koda_text::HitTarget::Text`])
    /// de clique sobre o placeholder `…` de uma dobra fechada ([`koda_text::HitTarget::FoldPlaceholder`]).
    pub fn hit_test_text_target(
        &self,
        x: f32,
        y: f32,
        measurer: &dyn TextMeasurer,
    ) -> Option<(u32, koda_text::HitTarget)> {
        let row = self.row_at_y(y)?;
        let doc_x = (x - self.text_rect.x) + self.scroll_x;

        if row.spans.is_empty() {
            return Some((
                row.logical_row,
                koda_text::HitTarget::Text(row.byte_range.start),
            ));
        }

        if doc_x <= row.spans[0].doc_x_start {
            return Some((
                row.logical_row,
                koda_text::HitTarget::Text(row.spans[0].byte_range.start),
            ));
        }

        for span in &row.spans {
            if doc_x <= span.doc_x_end {
                if let Some(fold_id) = span.kind.fold_id() {
                    if doc_x >= span.doc_x_start {
                        return Some((
                            row.logical_row,
                            koda_text::HitTarget::FoldPlaceholder(fold_id),
                        ));
                    }
                    return Some((
                        row.logical_row,
                        koda_text::HitTarget::Text(span.byte_range.start),
                    ));
                }
                if span.kind.is_inlay() {
                    return Some((
                        row.logical_row,
                        koda_text::HitTarget::Text(span.byte_range.start),
                    ));
                }
                if span.kind == VisualSpanKind::Tab {
                    let mid = (span.doc_x_start + span.doc_x_end) * 0.5;
                    let off = if doc_x < mid {
                        span.byte_range.start
                    } else {
                        span.byte_range.end
                    };
                    return Some((row.logical_row, koda_text::HitTarget::Text(off)));
                }
                let rel = measurer.hit_test_x(self.span_text(span), span.doc_x_start, doc_x);
                let clamped_rel = rel.min(span.byte_range.end.0 - span.byte_range.start.0);
                return Some((
                    row.logical_row,
                    koda_text::HitTarget::Text(ByteOffset(span.byte_range.start.0 + clamped_rel)),
                ));
            }
        }

        let last = row.spans.last()?;
        Some((
            row.logical_row,
            koda_text::HitTarget::Text(last.byte_range.end),
        ))
    }

    /// Resolve o [`ByteOffset`] exato clicado em `(x, y)` usando estritamente
    /// `TextMeasurer::hit_test_x` sobre a fatia recortada pelo `Viewport2D`.
    pub fn hit_test_text(
        &self,
        x: f32,
        y: f32,
        measurer: &dyn TextMeasurer,
    ) -> Option<(u32, ByteOffset)> {
        let row = self.row_at_y(y)?;
        let doc_x = (x - self.text_rect.x) + self.scroll_x;

        if row.spans.is_empty() {
            return Some((row.logical_row, row.byte_range.start));
        }

        if doc_x <= row.spans[0].doc_x_start {
            return Some((row.logical_row, row.spans[0].byte_range.start));
        }

        for span in &row.spans {
            if doc_x <= span.doc_x_end {
                if span.kind.is_inlay() {
                    // Inlay Hint virtual mapeia qualquer clique diretamente para o `ByteOffset` real da âncora.
                    return Some((row.logical_row, span.byte_range.start));
                }
                if span.kind == VisualSpanKind::Tab || span.kind.is_fold_placeholder() {
                    let mid = (span.doc_x_start + span.doc_x_end) * 0.5;
                    let off = if doc_x < mid {
                        span.byte_range.start
                    } else {
                        span.byte_range.end
                    };
                    return Some((row.logical_row, off));
                }
                let rel = measurer.hit_test_x(self.span_text(span), span.doc_x_start, doc_x);
                let clamped_rel = rel.min(span.byte_range.end.0 - span.byte_range.start.0);
                return Some((
                    row.logical_row,
                    ByteOffset(span.byte_range.start.0 + clamped_rel),
                ));
            }
        }

        let last = row.spans.last()?;
        Some((row.logical_row, last.byte_range.end))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct HitRegion {
    rect: Rect,
    target: HitTarget,
}

/// Cache plano de hit-testing retido a cada `build_render_frame`.
///
/// Armazena regiões separadas por camada de Z-order para resolução determinística
/// em ordem reversa (`overlays -> abas -> scrollbars -> divisores -> gutter -> texto`).
#[derive(Debug, Default, Clone)]
pub struct HitLayout {
    overlay_regions: Vec<HitRegion>,
    tab_regions: Vec<HitRegion>,
    divider_regions: Vec<HitRegion>,
    scrollbar_regions: Vec<HitRegion>,
    sidebar_regions: Vec<HitRegion>,
    search_panel_regions: Vec<HitRegion>,
    terminal_regions: Vec<HitRegion>,
    sidebar_bounds: Option<Rect>,
    bottom_dock_bounds: Option<Rect>,
    pane_rows: Vec<HitPaneRows>,
    pane_rows_pool: Vec<HitPaneRows>,
    row_pool: Vec<HitRow>,
    desktop_divider_slop: Option<f32>,
    generation: u64,
}

impl HitLayout {
    /// Geração monotônica incrementada a cada reconstrução de quadro (`clear()`).
    #[inline]
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Limpa todas as camadas reciclando `HitPaneRows`, `HitRow` e suas arenas
    /// (`text_buf` / `spans`) para zero alocações em regime estacionário.
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.overlay_regions.clear();
        self.tab_regions.clear();
        self.divider_regions.clear();
        self.scrollbar_regions.clear();
        self.sidebar_regions.clear();
        self.search_panel_regions.clear();
        self.terminal_regions.clear();
        self.sidebar_bounds = None;
        self.bottom_dock_bounds = None;
        while let Some(mut pane) = self.pane_rows.pop() {
            pane.text_buf.clear();
            while let Some(mut row) = pane.rows.pop() {
                row.spans.clear();
                self.row_pool.push(row);
            }
            self.pane_rows_pool.push(pane);
        }
    }

    /// Retira um [`HitPaneRows`] reciclado do pool (preservando capacidades de `rows` e `text_buf`).
    pub(crate) fn take_recycled_pane_rows(
        &mut self,
        pane_id: PaneId,
        view_id: ViewId,
        gutter_rect: Rect,
        text_rect: Rect,
        scroll_x: f32,
    ) -> HitPaneRows {
        if let Some(mut pane) = self.pane_rows_pool.pop() {
            pane.pane_id = pane_id;
            pane.view_id = view_id;
            pane.gutter_rect = gutter_rect;
            pane.text_rect = text_rect;
            pane.scroll_x = scroll_x;
            pane.text_buf.clear();
            pane.rows.clear();
            pane
        } else {
            HitPaneRows {
                pane_id,
                view_id,
                gutter_rect,
                text_rect,
                scroll_x,
                text_buf: String::new(),
                rows: Vec::new(),
            }
        }
    }

    /// Retira uma [`HitRow`] reciclada do pool (preservando capacidade de `spans`).
    #[inline]
    pub(crate) fn take_recycled_row(&mut self) -> HitRow {
        if let Some(mut row) = self.row_pool.pop() {
            row.spans.clear();
            row
        } else {
            HitRow {
                logical_row: 0,
                wrap_subrow: 0,
                y: 0.0,
                height: 0.0,
                byte_range: ByteOffset::ZERO..ByteOffset::ZERO,
                doc_x_start: 0.0,
                doc_x_end: 0.0,
                spans: Vec::new(),
            }
        }
    }

    /// Registra o retângulo externo da barra lateral (para roteamento de scroll/hover).
    #[inline]
    pub fn set_sidebar_bounds(&mut self, rect: Option<Rect>) {
        self.sidebar_bounds = rect.filter(|r| !r.is_empty());
    }

    /// Retorna o retângulo externo atual da barra lateral, se visível.
    #[inline]
    #[must_use]
    pub const fn sidebar_bounds(&self) -> Option<Rect> {
        self.sidebar_bounds
    }

    /// Registra o retângulo externo atual do `BottomDock` (para roteamento de scroll/hover).
    #[inline]
    pub fn set_bottom_dock_bounds(&mut self, rect: Option<Rect>) {
        self.bottom_dock_bounds = rect.filter(|r| !r.is_empty());
    }

    /// Ajusta a folga de hit de divisores em modo desktop conforme o fator de escala.
    #[inline]
    pub fn set_desktop_divider_slop(&mut self, scale: Option<f32>) {
        self.desktop_divider_slop = scale;
    }

    #[inline]
    fn divider_slop(&self) -> f32 {
        self.desktop_divider_slop
            .map_or(DIVIDER_HIT_SLOP_PX, |s| (6.0 * s).max(DIVIDER_HIT_SLOP_PX))
    }

    /// Retorna o retângulo externo atual do `BottomDock`, se visível.
    #[inline]
    #[must_use]
    pub const fn bottom_dock_bounds(&self) -> Option<Rect> {
        self.bottom_dock_bounds
    }

    /// Registra uma região interativa do painel de busca global (`Sidebar` ou `BottomDock`).
    pub fn push_search_panel(&mut self, rect: Rect, target: HitTarget) {
        if !rect.is_empty() {
            self.search_panel_regions.push(HitRegion { rect, target });
        }
    }

    /// Registra trilha e thumb da scrollbar vertical da lista de busca global.
    pub fn push_search_scrollbar(&mut self, track_rect: Rect, thumb_rect: Rect) {
        if !track_rect.is_empty() {
            self.scrollbar_regions.push(HitRegion {
                rect: track_rect,
                target: HitTarget::WorkspaceSearchScrollbarTrack { track_rect },
            });
        }
        if !thumb_rect.is_empty() {
            self.scrollbar_regions.push(HitRegion {
                rect: thumb_rect,
                target: HitTarget::WorkspaceSearchScrollbarThumb {
                    track_rect,
                    thumb_rect,
                },
            });
        }
    }

    /// Registra uma região interativa dentro da barra lateral.
    pub fn push_sidebar(&mut self, rect: Rect, target: HitTarget) {
        if !rect.is_empty() {
            self.sidebar_regions.push(HitRegion { rect, target });
        }
    }

    /// Registra o divisor vertical de `1 px` da barra lateral com margem de hit [`DIVIDER_HIT_SLOP_PX`].
    pub fn push_sidebar_divider(&mut self, visual_rect: Rect, workspace_bounds: Rect) {
        let slop = self.divider_slop();
        let hit_rect = Rect::new(
            visual_rect.x - slop,
            visual_rect.y,
            visual_rect.width + slop * 2.0,
            visual_rect.height,
        );
        if !hit_rect.is_empty() {
            self.divider_regions.push(HitRegion {
                rect: hit_rect,
                target: HitTarget::SidebarDivider { workspace_bounds },
            });
        }
    }

    /// Registra trilha e thumb da scrollbar vertical da barra lateral.
    pub fn push_sidebar_scrollbar(&mut self, track_rect: Rect, thumb_rect: Rect) {
        if !track_rect.is_empty() {
            self.scrollbar_regions.push(HitRegion {
                rect: track_rect,
                target: HitTarget::SidebarScrollbarTrack { track_rect },
            });
        }
        if !thumb_rect.is_empty() {
            self.scrollbar_regions.push(HitRegion {
                rect: thumb_rect,
                target: HitTarget::SidebarScrollbarThumb {
                    track_rect,
                    thumb_rect,
                },
            });
        }
    }

    /// Registra uma região de overlay (camada mais alta).
    pub fn push_overlay(&mut self, rect: Rect, target: HitTarget) {
        if !rect.is_empty() {
            self.overlay_regions.push(HitRegion { rect, target });
        }
    }

    /// Registra uma região de área de terminal (abaixo de overlays/abas/divisores).
    pub fn push_terminal_area(
        &mut self,
        term_id: TermId,
        pane_id: Option<PaneId>,
        content_rect: Rect,
        cell_w: f32,
        cell_h: f32,
    ) {
        if !content_rect.is_empty() {
            self.terminal_regions.push(HitRegion {
                rect: content_rect,
                target: HitTarget::TerminalArea {
                    term_id,
                    pane_id,
                    content_rect,
                    cell_w,
                    cell_h,
                },
            });
        }
    }

    /// Registra uma região clicável da página nativa de Configurações (`PaneItem::Settings`).
    pub fn push_settings(&mut self, rect: Rect, target: HitTarget) {
        if !rect.is_empty() {
            self.terminal_regions.push(HitRegion { rect, target });
        }
    }

    /// Registra o divisor horizontal do `BottomDock` com margem de hit [`DIVIDER_HIT_SLOP_PX`].
    pub fn push_bottom_dock_divider(&mut self, visual_rect: Rect, area_bounds: Rect) {
        let slop = self.divider_slop();
        let hit_rect = Rect::new(
            visual_rect.x,
            visual_rect.y - slop,
            visual_rect.width,
            visual_rect.height + slop * 2.0,
        );
        if !hit_rect.is_empty() {
            self.divider_regions.push(HitRegion {
                rect: hit_rect,
                target: HitTarget::BottomDockDivider { area_bounds },
            });
        }
    }

    /// Área de clique do divisor `id` no último frame.
    #[must_use]
    pub fn divider_rect(&self, id: DividerId) -> Option<Rect> {
        self.divider_regions
            .iter()
            .find(|r| DividerId::of(&r.target) == Some(id))
            .map(|r| r.rect)
    }

    /// Registra uma região da barra de abas.
    pub fn push_tab(&mut self, rect: Rect, target: HitTarget) {
        if !rect.is_empty() {
            self.tab_regions.push(HitRegion { rect, target });
        }
    }

    /// Registra um divisor BSP expandido com [`DIVIDER_HIT_SLOP_PX`].
    pub fn push_divider(
        &mut self,
        visual_rect: Rect,
        node_id: BspNodeId,
        axis: SplitAxis,
        split_bounds: Rect,
    ) {
        let slop = self.divider_slop();
        let hit_rect = match axis {
            SplitAxis::Horizontal => Rect::new(
                visual_rect.x - slop,
                visual_rect.y,
                visual_rect.width + slop * 2.0,
                visual_rect.height,
            ),
            SplitAxis::Vertical => Rect::new(
                visual_rect.x,
                visual_rect.y - slop,
                visual_rect.width,
                visual_rect.height + slop * 2.0,
            ),
        };
        if !hit_rect.is_empty() {
            self.divider_regions.push(HitRegion {
                rect: hit_rect,
                target: HitTarget::PaneDivider {
                    node_id,
                    axis,
                    split_bounds,
                },
            });
        }
    }

    /// Registra trilha e thumb de scrollbar vertical de um painel.
    pub fn push_scrollbar(
        &mut self,
        pane_id: PaneId,
        view_id: ViewId,
        track_rect: Rect,
        thumb_rect: Rect,
    ) {
        if !track_rect.is_empty() {
            self.scrollbar_regions.push(HitRegion {
                rect: track_rect,
                target: HitTarget::ScrollbarTrack {
                    pane_id,
                    view_id,
                    track_rect,
                },
            });
        }
        if !thumb_rect.is_empty() {
            self.scrollbar_regions.push(HitRegion {
                rect: thumb_rect,
                target: HitTarget::ScrollbarThumb {
                    pane_id,
                    view_id,
                    track_rect,
                    thumb_rect,
                },
            });
        }
    }

    /// Registra a geometria de gutter e linhas visíveis recortadas de um painel.
    pub fn push_pane_rows(&mut self, pane: HitPaneRows) {
        self.pane_rows.push(pane);
    }

    /// Consulta os dados de linhas recortadas para `pane_id`.
    pub fn pane_rows(&self, pane_id: PaneId) -> Option<&HitPaneRows> {
        self.pane_rows.iter().find(|p| p.pane_id == pane_id)
    }

    /// Lista os retângulos das abas registradas para `pane_id` (útil para arraste/reordenação).
    pub fn tab_items_for_pane(&self, pane_id: PaneId) -> Vec<(usize, Rect)> {
        self.tab_regions
            .iter()
            .filter_map(|r| match r.target {
                HitTarget::TabItem {
                    pane_id: pid,
                    tab_index,
                    rect,
                } if pid == pane_id => Some((tab_index, rect)),
                _ => None,
            })
            .collect()
    }

    /// Retorna o retângulo registrado da aba `tab_index` para `pane_id` (`None` = `BottomDock`).
    #[must_use]
    pub fn tab_rect_for(&self, pane_id: Option<PaneId>, tab_index: usize) -> Option<Rect> {
        self.tab_regions.iter().rev().find_map(|r| match r.target {
            HitTarget::TabItem {
                pane_id: pid,
                tab_index: idx,
                rect,
            } if pane_id == Some(pid) && idx == tab_index => Some(rect),
            HitTarget::BottomDockTabItem {
                tab_index: idx,
                rect,
            } if pane_id.is_none() && idx == tab_index => Some(rect),
            _ => None,
        })
    }

    /// Resolve o alvo de reordenação horizontal para `pane_id` (`None` = `BottomDock`)
    /// com tolerância vertical de ±48 px e clamp nas extremidades esquerda/direita (0 alocações).
    #[must_use]
    pub fn tab_drop_target(
        &self,
        pane_id: Option<PaneId>,
        x: f32,
        y: f32,
    ) -> Option<(usize, Rect)> {
        const VERTICAL_TOLERANCE_PX: f32 = 48.0;
        let mut band_top = f32::INFINITY;
        let mut band_bottom = f32::NEG_INFINITY;
        let mut leftmost: Option<(usize, Rect)> = None;
        let mut rightmost: Option<(usize, Rect)> = None;
        let mut exact: Option<(usize, Rect)> = None;

        for r in &self.tab_regions {
            let (idx, tab_rect) = match r.target {
                HitTarget::TabItem {
                    pane_id: pid,
                    tab_index,
                    rect,
                } if pane_id == Some(pid) => (tab_index, rect),
                HitTarget::BottomDockTabItem { tab_index, rect } if pane_id.is_none() => {
                    (tab_index, rect)
                }
                _ => continue,
            };
            band_top = band_top.min(r.rect.y);
            band_bottom = band_bottom.max(r.rect.bottom());
            if leftmost.is_none_or(|(_, lr)| tab_rect.x < lr.x) {
                leftmost = Some((idx, tab_rect));
            }
            if rightmost.is_none_or(|(_, rr)| tab_rect.right() > rr.right()) {
                rightmost = Some((idx, tab_rect));
            }
            if x >= r.rect.x && x < r.rect.right() {
                exact = Some((idx, tab_rect));
            }
        }

        if band_top > band_bottom
            || y < band_top - VERTICAL_TOLERANCE_PX
            || y > band_bottom + VERTICAL_TOLERANCE_PX
        {
            return None;
        }
        if let Some(hit) = exact {
            return Some(hit);
        }
        if let Some(first) = leftmost
            && x < first.1.x
        {
            return Some(first);
        }
        if let Some(last) = rightmost
            && x >= last.1.right()
        {
            return Some(last);
        }
        None
    }

    /// Retorna o índice da aba sob `(x, y)` para `pane_id` (`None` = abas do `BottomDock`).
    #[must_use]
    pub fn tab_index_at(&self, pane_id: Option<PaneId>, x: f32, y: f32) -> Option<usize> {
        self.tab_drop_target(pane_id, x, y).map(|(idx, _)| idx)
    }

    /// Executa hit-testing determinístico em ordem reversa de Z-order:
    /// `overlays -> abas -> scrollbars -> divisores -> sidebar -> busca -> terminal -> gutter -> texto`.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<HitTarget> {
        if let Some(region) = self
            .overlay_regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(x, y))
        {
            return Some(region.target);
        }
        if let Some(region) = self
            .tab_regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(x, y))
        {
            return Some(region.target);
        }
        if let Some(region) = self
            .scrollbar_regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(x, y))
        {
            return Some(region.target);
        }
        if let Some(region) = self
            .divider_regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(x, y))
        {
            return Some(region.target);
        }
        if let Some(region) = self
            .sidebar_regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(x, y))
        {
            return Some(region.target);
        }
        if let Some(region) = self
            .search_panel_regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(x, y))
        {
            return Some(region.target);
        }
        if let Some(region) = self
            .terminal_regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(x, y))
        {
            return Some(region.target);
        }
        for pane in self.pane_rows.iter().rev() {
            if pane.gutter_rect.contains(x, y) {
                return Some(HitTarget::Gutter {
                    pane_id: pane.pane_id,
                    view_id: pane.view_id,
                });
            }
            if pane.text_rect.contains(x, y) {
                return Some(HitTarget::TextArea {
                    pane_id: pane.pane_id,
                    view_id: pane.view_id,
                    text_rect: pane.text_rect,
                });
            }
        }
        None
    }
}

/// Granularidade inicial preservada durante uma seleção por arraste (*drag-selection*).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SelectionGranularity {
    /// Seleção caractere a caractere (1º clique).
    #[default]
    Char,
    /// Seleção por palavra com teto rígido de ±512 B (2º clique).
    Word,
    /// Seleção por linha lógica sem materialização (3º clique).
    Line,
}

/// Divisor redimensionável da janela.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DividerId {
    /// Borda da barra lateral.
    Sidebar,
    /// Borda superior do painel inferior.
    BottomDock,
    /// Divisor entre dois painéis do editor.
    Pane(BspNodeId),
}

impl DividerId {
    /// Divisor atingido por um clique ou hover.
    #[must_use]
    pub const fn of(hit: &HitTarget) -> Option<Self> {
        match hit {
            HitTarget::SidebarDivider { .. } => Some(Self::Sidebar),
            HitTarget::BottomDockDivider { .. } => Some(Self::BottomDock),
            HitTarget::PaneDivider { node_id, .. } => Some(Self::Pane(*node_id)),
            _ => None,
        }
    }

    /// Divisor sendo arrastado.
    #[must_use]
    pub const fn of_drag(drag: &DragState) -> Option<Self> {
        match drag {
            DragState::SidebarDivider { .. } => Some(Self::Sidebar),
            DragState::BottomDockDivider { .. } => Some(Self::BottomDock),
            DragState::PaneDivider { node_id, .. } => Some(Self::Pane(*node_id)),
            _ => None,
        }
    }
}

/// Rastreador 100% determinístico de clique simples / duplo / triplo baseado em
/// `timestamp_ms: u64` (`dt <= 400 ms`, `dist <= 4 px`), sem dependência de relógio do SO.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ClickTracker {
    last_timestamp_ms: Option<u64>,
    last_pos: (f32, f32),
    last_pane: Option<PaneId>,
    click_count: u8,
}

impl ClickTracker {
    /// Registra um novo clique em `(x, y)` no instante `timestamp_ms` sobre `pane_id`
    /// e retorna a contagem atual (`1`, `2` ou `3`) e a [`SelectionGranularity`].
    pub fn register_click(
        &mut self,
        pane_id: PaneId,
        x: f32,
        y: f32,
        timestamp_ms: u64,
    ) -> (u8, SelectionGranularity) {
        let same_sequence = self.last_pane == Some(pane_id)
            && self.last_timestamp_ms.is_some_and(|prev| {
                timestamp_ms >= prev && timestamp_ms.saturating_sub(prev) <= MULTI_CLICK_MAX_DT_MS
            })
            && (x - self.last_pos.0).hypot(y - self.last_pos.1) <= MULTI_CLICK_MAX_DIST_PX;

        self.click_count = if same_sequence {
            match self.click_count {
                1 => 2,
                2 => 3,
                _ => 1,
            }
        } else {
            1
        };
        self.last_timestamp_ms = Some(timestamp_ms);
        self.last_pos = (x, y);
        self.last_pane = Some(pane_id);

        let granularity = match self.click_count {
            2 => SelectionGranularity::Word,
            3 => SelectionGranularity::Line,
            _ => SelectionGranularity::Char,
        };
        (self.click_count, granularity)
    }

    /// Reinicia o rastreador (ex.: clique em outro elemento ou perda de foco).
    #[inline]
    pub fn reset(&mut self) {
        self.last_timestamp_ms = None;
        self.last_pane = None;
        self.click_count = 0;
    }
}

/// Estado ativo de uma operação de arraste com o botão primário do mouse.
#[derive(Debug, Clone, PartialEq)]
pub enum DragState {
    /// Box selection with `Alt+Shift` held: one selection per line between the anchor
    /// and the pointer, cut at the same horizontal positions.
    ColumnSelection {
        /// Pane where the drag started.
        pane_id: PaneId,
        /// View where the drag started.
        view_id: ViewId,
        /// Corner where the button went down.
        anchor: ByteOffset,
    },
    /// Seleção de texto preservando a granularidade inicial (`Char | Word | Line`).
    TextSelection {
        /// Painel folha onde o drag iniciou.
        pane_id: PaneId,
        /// View onde o drag iniciou.
        view_id: ViewId,
        /// Granularidade inicial travada no `PointerDown`.
        granularity: SelectionGranularity,
        /// Intervalo âncora inicial (ponto, palavra ou linha do clique original).
        anchor_range: Range<ByteOffset>,
        /// Última posição do ponteiro em pixels do viewport.
        last_pos: (f32, f32),
        /// Indica se o timer de auto-scroll está agendado no host.
        auto_scroll_active: bool,
    },
    /// Arraste do thumb da barra de rolagem vertical.
    ScrollbarThumb {
        /// Painel folha.
        pane_id: PaneId,
        /// View rolada.
        view_id: ViewId,
        /// Retângulo da trilha vertical.
        track_rect: Rect,
        /// Altura do thumb no início do arraste.
        thumb_height: f32,
        /// Deslocamento vertical entre o ponto clicado e o topo do thumb.
        grab_offset_y: f32,
    },
    /// Arraste do divisor vertical de `1 px` da barra lateral ortogonal (`SidebarDock`).
    SidebarDivider {
        /// Retângulo total do workspace para calcular a largura lógica clamped em `[160, 520]`.
        workspace_bounds: Rect,
        /// Distância entre o ponto agarrado e a borda da barra.
        grab: f32,
        /// Largura lógica antes do arraste, restaurada se ele fechar a barra.
        start_width: f32,
    },
    /// Arraste do thumb da scrollbar vertical da barra lateral.
    SidebarScrollbarThumb {
        /// Retângulo da trilha vertical.
        track_rect: Rect,
        /// Altura do thumb no início do arraste.
        thumb_height: f32,
        /// Deslocamento vertical entre o clique e o topo do thumb.
        grab_offset_y: f32,
    },
    /// Arraste do thumb da scrollbar vertical do painel de busca global.
    WorkspaceSearchScrollbarThumb {
        /// Retângulo da trilha vertical.
        track_rect: Rect,
        /// Altura do thumb no início do arraste.
        thumb_height: f32,
        /// Deslocamento vertical entre o clique e o topo do thumb.
        grab_offset_y: f32,
    },
    /// Arraste de um divisor BSP para redimensionar sub-árvores.
    PaneDivider {
        /// Nó `Split` redimensionado.
        node_id: BspNodeId,
        /// Eixo de partição.
        axis: SplitAxis,
        /// Retângulo total do nó `Split`.
        split_bounds: Rect,
        /// Distância entre o ponto agarrado e o centro do divisor.
        grab: f32,
    },
    /// Arraste do divisor horizontal do painel inferior de terminal (`BottomDock`).
    BottomDockDivider {
        /// Retângulo total da região onde o dock reside.
        area_bounds: Rect,
        /// Distância entre o ponto agarrado e o centro do divisor.
        grab: f32,
    },
    /// Seleção linear por mouse sobre células de um terminal integrado.
    TerminalSelection {
        /// Sessão de terminal onde a seleção iniciou.
        term_id: TermId,
        /// Retângulo útil das células do terminal.
        content_rect: Rect,
        /// Largura nominal de célula.
        cell_w: f32,
        /// Altura nominal de linha.
        cell_h: f32,
    },
    /// Reordenação horizontal de uma aba no editor ou no terminal inferior.
    TabReorder {
        /// Painel folha dono das abas, ou terminal inferior quando ausente.
        pane_id: Option<PaneId>,
        /// Identidade da aba, estável mesmo quando outra aba é fechada durante o arraste.
        item: crate::workspace::PaneItem,
        /// Posição X onde o drag começou ou efetuou a última troca.
        start_x: f32,
        /// Geração do [`HitLayout`] em que ocorreu a última troca (evita trocas com geometria obsoleta).
        last_swap_gen: Option<u64>,
    },
    /// Arraste no trilho da barra de rolagem vertical da página de Configurações.
    SettingsScrollbar {
        /// Retângulo da trilha vertical.
        track_rect: Rect,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::{Arena, PaneId};

    #[test]
    fn click_tracker_detects_single_double_triple_and_resets_on_timeout_or_distance() {
        let mut panes: Arena<PaneId, ()> = Arena::new();
        let p1 = panes.insert(());
        let p2 = panes.insert(());
        let mut tracker = ClickTracker::default();

        assert_eq!(
            tracker.register_click(p1, 100.0, 50.0, 1000),
            (1, SelectionGranularity::Char)
        );
        assert_eq!(
            tracker.register_click(p1, 102.0, 51.0, 1300),
            (2, SelectionGranularity::Word)
        );
        assert_eq!(
            tracker.register_click(p1, 101.0, 52.0, 1650),
            (3, SelectionGranularity::Line)
        );
        // 4º clique reinicia em 1.
        assert_eq!(
            tracker.register_click(p1, 101.0, 52.0, 1800),
            (1, SelectionGranularity::Char)
        );

        // Ultrapassa 400 ms -> reinicia em 1.
        assert_eq!(
            tracker.register_click(p1, 101.0, 52.0, 2201),
            (1, SelectionGranularity::Char)
        );
        // Ultrapassa 4 px -> reinicia em 1.
        assert_eq!(
            tracker.register_click(p1, 106.0, 52.0, 2300),
            (1, SelectionGranularity::Char)
        );
        // Outro painel -> reinicia em 1.
        assert_eq!(
            tracker.register_click(p2, 106.0, 52.0, 2350),
            (1, SelectionGranularity::Char)
        );
    }

    #[test]
    fn hit_layout_respects_reverse_z_order() {
        let mut panes: Arena<PaneId, ()> = Arena::new();
        let mut views: Arena<ViewId, ()> = Arena::new();
        let p = panes.insert(());
        let v = views.insert(());

        let mut layout = HitLayout::default();
        layout.push_pane_rows(HitPaneRows {
            pane_id: p,
            view_id: v,
            gutter_rect: Rect::new(0.0, 30.0, 40.0, 300.0),
            text_rect: Rect::new(40.0, 30.0, 500.0, 300.0),
            scroll_x: 0.0,
            text_buf: String::new(),
            rows: Vec::new(),
        });
        layout.push_tab(
            Rect::new(0.0, 0.0, 120.0, 30.0),
            HitTarget::TabItem {
                pane_id: p,
                tab_index: 0,
                rect: Rect::new(0.0, 0.0, 120.0, 30.0),
            },
        );
        layout.push_tab(
            Rect::new(100.0, 5.0, 16.0, 20.0),
            HitTarget::TabClose {
                pane_id: p,
                tab_index: 0,
            },
        );
        layout.push_overlay(Rect::new(50.0, 20.0, 200.0, 80.0), HitTarget::OverlayPanel);

        // Sobreposição: overlay vence sobre tab e texto.
        assert_eq!(layout.hit_test(105.0, 25.0), Some(HitTarget::OverlayPanel));
        // Fora do overlay: botão de fechar aba vence sobre o corpo da aba.
        assert_eq!(
            layout.hit_test(105.0, 10.0),
            Some(HitTarget::TabClose {
                pane_id: p,
                tab_index: 0
            })
        );
        // Gutter abaixo do overlay.
        assert_eq!(
            layout.hit_test(10.0, 150.0),
            Some(HitTarget::Gutter {
                pane_id: p,
                view_id: v
            })
        );
        // Área de texto abaixo do overlay.
        assert!(matches!(
            layout.hit_test(200.0, 200.0),
            Some(HitTarget::TextArea { .. })
        ));
    }
}
