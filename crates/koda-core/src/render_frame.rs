//! Estruturas de quadro de renderização headless ([`RenderFrame`]).
//!
//! Produzido por [`crate::EditorCore::build_render_frame`] estritamente sobre as
//! linhas e spans já recortados pelo [`koda_text::Viewport2D`] (`O(log N + W_viewport)`),
//! pronto para tradução direta nos 2 draw calls instanciados (`QuadInstance` +
//! `GlyphInstance`) de `koda-render`, sem qualquer dependência de GPU ou tipografia.

use core::ops::Range;

use compact_str::CompactString;
use koda_text::{ByteOffset, VisualSpanKind};

use crate::arena::{DocumentId, PaneId, TermId, ViewId};
use crate::cell::ScreenCell;
use crate::document::{LineEnding, Tier2IndexingState};
use crate::file_icon::FileIconKind;
use crate::folding::FoldIndicator;
use crate::hit_test::{OverlayButtonId, WorkspaceSearchButtonId};
use crate::layout::{BottomDockMode, SidebarMode};
use crate::lsp::{DiagnosticCounts, DiagnosticSeverity};
use crate::overlay::PickerKind;
use crate::terminal::TerminalCursorShape;
use crate::theme::{Rgba8, Style};
use crate::trust::TrustState;
use crate::workspace::PaneItem;

/// Retângulo bidimensional em coordenadas de pixels do viewport.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Coordenada horizontal do canto superior esquerdo (pixels).
    pub x: f32,
    /// Coordenada vertical do canto superior esquerdo (pixels).
    pub y: f32,
    /// Largura do retângulo (pixels, `>= 0.0`).
    pub width: f32,
    /// Altura do retângulo (pixels, `>= 0.0`).
    pub height: f32,
}

impl Rect {
    /// Retângulo vazio na origem.
    pub const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };

    /// Constrói um [`Rect`] garantindo dimensões não negativas.
    #[inline]
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width: width.max(0.0),
            height: height.max(0.0),
        }
    }

    /// Coordenada horizontal da borda direita (`x + width`).
    #[inline]
    pub fn right(self) -> f32 {
        self.x + self.width
    }

    /// Coordenada vertical da borda inferior (`y + height`).
    #[inline]
    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    /// Indica se o retângulo possui área nula.
    #[inline]
    pub fn is_empty(self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    /// Verifica se o ponto `(px, py)` está contido em `[x, right) x [y, bottom)`.
    #[inline]
    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
}

/// Trecho visual estilizado pertencente a uma linha visível do viewport 2D.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderSpan {
    /// Classificação do span vinda de `koda-text` (`Text`, `Tab`, etc.).
    pub kind: VisualSpanKind,
    /// Intervalo canônico em bytes no [`koda_text::TextBuffer`].
    pub byte_range: Range<ByteOffset>,
    /// Texto UTF-8 recortado à janela visível.
    pub text: CompactString,
    /// Posição horizontal em pixels no sistema de coordenadas do frame.
    pub x: f32,
    /// Largura horizontal medida em pixels.
    pub width: f32,
    /// Estilo visual resolvido pelo [`crate::Theme`].
    pub style: Style,
}

/// Linha visual recortada pronta para consumo pelo backend de renderização.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderRow {
    /// Linha lógica 0-based no documento.
    pub logical_row: u32,
    /// Sublinha visual 0-based dentro de `logical_row` (`0` sem soft-wrap).
    pub wrap_subrow: u32,
    /// Posição vertical (topo da linha) em pixels no frame.
    pub y: f32,
    /// Altura da linha em pixels.
    pub height: f32,
    /// Indica se o cursor primário da view está sobre esta linha lógica.
    pub is_active_line: bool,
    /// Indicador opcional de dobra (`▾` expandida / `▸` recolhida) na calha da gutter.
    pub fold_indicator: Option<FoldIndicator>,
    /// Spans horizontais recortados à área de texto visível.
    pub spans: Vec<RenderSpan>,
}

/// Retângulo destacado de seleção de texto recortado ao viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SelectionRect {
    /// Geometria do destaque em coordenadas de viewport.
    pub rect: Rect,
    /// Cor resolvida pelo tema (`ThemeRole::SelectionBg`).
    pub color: Rgba8,
}

/// Retângulo destacado de uma ocorrência de busca recortada ao viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchHighlightRect {
    /// Geometria do destaque em coordenadas de viewport.
    pub rect: Rect,
    /// Cor de preenchimento.
    pub fill: Rgba8,
    /// Cor opcional de borda (usada na ocorrência atual).
    pub border: Option<Rgba8>,
    /// Indica se corresponde à ocorrência atualmente focada.
    pub is_current: bool,
}

/// Segmento horizontal de *undercurl* de diagnóstico LSP projetado sobre uma linha visível.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiagnosticUndercurlRect {
    /// Geometria horizontal da faixa na linha visual (`rect.y` e `rect.height` correspondem à linha).
    pub rect: Rect,
    /// Cor semântica resolvida pelo tema conforme [`Self::severity`].
    pub color: Rgba8,
    /// Severidade canônica do diagnóstico (`Error`, `Warning`, `Information`, `Hint`).
    pub severity: DiagnosticSeverity,
}

/// Modalidade geométrica de um marcador de diff Git na calha (gutter).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitGutterMarkerKind {
    /// Barra vertical sólida de linhas adicionadas.
    Added,
    /// Barra vertical sólida de linhas modificadas.
    Modified,
    /// Triângulo SDF apontando para a direita indicando remoção de linhas.
    Deleted,
}

/// Marcador de diff Git projetado na calha de um painel (Pass 1, `QuadInstance` 32 B).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GitGutterMarkerVisual {
    /// Geometria do marcador em coordenadas do viewport (dentro de `gutter_rect`).
    pub rect: Rect,
    /// Modalidade geométrica (`Added`, `Modified` ou `Deleted`).
    pub kind: GitGutterMarkerKind,
    /// Cor semântica resolvida pelo tema (`GitGutterAdded`/`Modified`/`Deleted`).
    pub color: Rgba8,
}

/// Anotação esmaecida de *inline blame* Git projetada após o final da linha ativa (Pass 2).
#[derive(Debug, Clone, PartialEq)]
pub struct InlineBlameVisual {
    /// Coordenada X em pixels após o fim do conteúdo da linha ativa.
    pub x: f32,
    /// Coordenada Y em pixels (topo da linha ativa).
    pub y: f32,
    /// Altura da linha em pixels.
    pub height: f32,
    /// Texto compacto formatado (`"Autor (sha) • resumo"` ou `"You • Not Committed Yet"`).
    pub text: CompactString,
    /// Estilo esmaecido/itálico resolvido pelo tema (`ThemeRole::GitInlineBlameFg`).
    pub style: Style,
}

/// Representação geométrica de um cursor visível no painel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorVisual {
    /// Geometria do cursor em coordenadas de viewport.
    pub rect: Rect,
    /// Indica se este é o cursor primário da view.
    pub is_primary: bool,
    /// Cor resolvida pelo tema (`CursorPrimary` / `CursorSecondary`).
    pub color: Rgba8,
}

/// Sobreposição visual da composição IME (preedit) ancorada no cursor primário.
#[derive(Debug, Clone, PartialEq)]
pub struct ImePreeditVisual {
    /// Coordenada X em pixels onde o preedit inicia.
    pub origin_x: f32,
    /// Coordenada Y em pixels (topo da linha) do preedit.
    pub origin_y: f32,
    /// Texto provisório em composição.
    pub text: CompactString,
    /// Intervalo opcional `(start, end)` em bytes do sub-cursor dentro de `text`.
    pub cursor_bytes: Option<(usize, usize)>,
    /// Estilo do texto/fundo resolvido pelo tema.
    pub style: Style,
    /// Cor da linha de sublinhado do preedit (`ThemeRole::PreeditUnderline`).
    pub underline_color: Rgba8,
}

/// Geometria visual da barra de rolagem vertical de um painel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollbarVisual {
    /// Retângulo da trilha vertical completa.
    pub track_rect: Rect,
    /// Retângulo do indicador (*thumb*) proporcional.
    pub thumb_rect: Rect,
    /// Cor da trilha.
    pub track_color: Rgba8,
    /// Cor do indicador (*thumb*).
    pub thumb_color: Rgba8,
    /// Indica se o cálculo está usando proporção `byte_offset / total_bytes` (Tier 2 indexando).
    pub byte_proportional: bool,
}

/// Aba individual projetada dentro de uma [`TabBarFrame`].
#[derive(Debug, Clone, PartialEq)]
pub struct TabItemVisual {
    /// Índice da aba dentro do painel folha.
    pub index: usize,
    /// Item associado (`Editor(ViewId)` ou `Terminal(TermId)`).
    pub item: PaneItem,
    /// Retângulo completo da aba na barra.
    pub rect: Rect,
    /// Retângulo do botão de fechamento (`×`).
    pub close_rect: Rect,
    /// Título exibido (nome do arquivo ou `"[untitled]"`).
    pub title: CompactString,
    /// Indica se o documento desta aba possui alterações não salvas.
    pub is_modified: bool,
    /// Indica se esta é a aba ativa do painel.
    pub is_active: bool,
    /// Indica se o ponteiro está sobre a aba (corpo ou botão `×`).
    pub is_hovered: bool,
    /// Indica se o ponteiro está exatamente sobre o botão `×` desta aba.
    pub is_close_hovered: bool,
    /// Mostra o botão `×` nesta aba.
    pub show_close: bool,
    /// Tipo de ícone do arquivo/terminal exibido antes do título.
    pub icon: FileIconKind,
    /// Cor de fundo da aba.
    pub bg: Rgba8,
    /// Cor do texto da aba.
    pub fg: Rgba8,
}

/// Linha de destaque sobre um divisor redimensionável.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DividerHighlight {
    /// Retângulo da linha.
    pub rect: Rect,
    /// Cor da linha.
    pub color: Rgba8,
}

/// Barra de abas projetada no topo de um painel BSP folha.
#[derive(Debug, Clone, PartialEq)]
pub struct TabBarFrame {
    /// Painel folha dono desta barra de abas.
    pub pane_id: PaneId,
    /// Indica se este painel detém o foco ativo.
    pub is_focused: bool,
    /// Retângulo completo da barra de abas (usado como clip rect horizontal).
    pub rect: Rect,
    /// Cor de fundo da barra de abas.
    pub background: Rgba8,
    /// Cor da borda inferior separadora.
    pub border_color: Rgba8,
    /// Cor do filete superior de destaque da aba ativa.
    pub accent_color: Rgba8,
    /// Cor de fundo da aba inativa sob o ponteiro.
    pub hover_bg: Rgba8,
    /// Abas ordenadas do painel.
    pub tabs: Vec<TabItemVisual>,
}

/// Projeção visual de um campo de texto [`crate::MiniInput`] em um overlay.
#[derive(Debug, Clone, PartialEq)]
pub struct MiniInputVisual {
    /// Retângulo externo da caixa de entrada.
    pub box_rect: Rect,
    /// Retângulo interno de texto (clip rect).
    pub text_rect: Rect,
    /// Texto atual digitado.
    pub text: CompactString,
    /// Placeholder exibido quando vazio.
    pub placeholder: CompactString,
    /// Posição X do cursor relativa à origem do viewport (quando focado).
    pub cursor_rect: Option<Rect>,
    /// Retângulo de seleção dentro do campo, se houver.
    pub selection_rect: Option<Rect>,
    /// Indica se o campo detém foco de teclado.
    pub is_focused: bool,
    /// Cor de fundo da caixa de entrada.
    pub bg: Rgba8,
    /// Cor da borda da caixa de entrada.
    pub border_color: Rgba8,
    /// Cor do texto principal.
    pub fg: Rgba8,
    /// Cor do placeholder.
    pub placeholder_fg: Rgba8,
    /// Cor do cursor.
    pub cursor_color: Rgba8,
    /// Cor da seleção.
    pub selection_color: Rgba8,
}

/// Botão visual interativo dentro de um overlay.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayButtonVisual {
    /// Identificador semântico do botão.
    pub id: OverlayButtonId,
    /// Retângulo do botão.
    pub rect: Rect,
    /// Rótulo curto (`"Aa"`, `".*"`, `"↑"`, `"↓"`, `"Replace"`, `"All"`, `"×"`).
    pub label: CompactString,
    /// Indica estado pressionado/ativo (ex.: Case Sensitive ligado).
    pub is_active: bool,
    /// Cor de fundo do botão.
    pub bg: Rgba8,
    /// Cor da borda do botão.
    pub border_color: Rgba8,
    /// Cor do texto do botão.
    pub fg: Rgba8,
}

/// Projeção visual da barra flutuante de Find / Replace (`Ctrl+F` / `Ctrl+H`).
#[derive(Debug, Clone, PartialEq)]
pub struct FindReplaceOverlayFrame {
    /// Retângulo externo do painel flutuante (usado para oclusão de glifos de fundo).
    pub bounds: Rect,
    /// Cor de fundo opaca do painel.
    pub bg: Rgba8,
    /// Cor da borda SDF do painel.
    pub border_color: Rgba8,
    /// Campo de busca.
    pub query_input: MiniInputVisual,
    /// Campo de substituição (presente quando `show_replace == true`).
    pub replace_input: Option<MiniInputVisual>,
    /// Contador/status exibido ao lado do campo de busca (`"3/42"`, `"Invalid regex"`).
    pub counter_text: CompactString,
    /// Retângulo do contador de ocorrências.
    pub counter_rect: Rect,
    /// Cor do texto do contador (vermelho em erro de regex).
    pub counter_fg: Rgba8,
    /// Botões clicáveis da barra.
    pub buttons: Vec<OverlayButtonVisual>,
}

/// Linha individual visível na lista de um Picker (`Command Palette` / `Quick Open`).
#[derive(Debug, Clone, PartialEq)]
pub struct PickerItemVisual {
    /// Índice absoluto em `PickerState::items`.
    pub index: usize,
    /// Retângulo da linha no overlay.
    pub rect: Rect,
    /// Texto principal do item.
    pub label: CompactString,
    /// Detalhe secundário alinhado à direita (atalho ou diretório).
    pub detail: Option<CompactString>,
    /// Índices de caractere (0-based ordenados) destacados em `match_fg`.
    pub match_indices: Vec<u32>,
    /// Indica se este item está selecionado.
    pub is_selected: bool,
    /// Cor de fundo do item (quando selecionado).
    pub bg: Option<Rgba8>,
    /// Cor do texto normal.
    pub fg: Rgba8,
    /// Cor de destaque dos caracteres casados.
    pub match_fg: Rgba8,
    /// Cor do detalhe secundário.
    pub detail_fg: Rgba8,
}

/// Projeção visual do modal `Command Palette` (`Ctrl+Shift+P`) ou `Quick Open` (`Ctrl+P`).
#[derive(Debug, Clone, PartialEq)]
pub struct PickerOverlayFrame {
    /// Modalidade do picker.
    pub kind: PickerKind,
    /// Retângulo externo do painel modal (usado para oclusão de glifos de fundo).
    pub bounds: Rect,
    /// Cor de fundo opaca do painel.
    pub bg: Rgba8,
    /// Cor da borda SDF do painel.
    pub border_color: Rgba8,
    /// Campo de consulta no topo do modal.
    pub input: MiniInputVisual,
    /// Texto de contagem/indexação no cabeçalho (`"12 / 1842"`, `"Indexing..."`).
    pub status_text: CompactString,
    /// Retângulo do texto de status do cabeçalho.
    pub status_rect: Rect,
    /// Cor do texto de status do cabeçalho.
    pub status_fg: Rgba8,
    /// Itens visíveis da lista recortados à janela do modal.
    pub items: Vec<PickerItemVisual>,
}

/// Item individual visível no popup de autocomplete LSP.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionItemVisual {
    /// Índice na lista filtrada (`CompletionSession::filtered`).
    pub filtered_index: usize,
    /// Retângulo da linha no popup.
    pub rect: Rect,
    /// Rótulo principal do símbolo.
    pub label: CompactString,
    /// Sigla curta da categoria LSP (ex.: `"fn"`, `"struct"`, `"mod"`, `"var"`).
    pub kind_badge: CompactString,
    /// Detalhe secundário alinhado à direita (assinatura ou caminho de auto-import).
    pub detail: Option<CompactString>,
    /// Índices de caractere (0-based ordenados) destacados em `match_fg`.
    pub match_indices: Vec<u32>,
    /// Indica se este item está selecionado.
    pub is_selected: bool,
    /// Cor de fundo quando selecionado.
    pub bg: Option<Rgba8>,
    /// Cor do texto principal.
    pub fg: Rgba8,
    /// Cor de destaque dos caracteres casados pelo `frizbee`.
    pub match_fg: Rgba8,
    /// Cor da sigla de categoria.
    pub badge_fg: Rgba8,
    /// Cor do detalhe secundário.
    pub detail_fg: Rgba8,
}

/// Projeção visual do popup de autocomplete LSP ancorado sob/sobre o cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionOverlayFrame {
    /// Retângulo externo opaco (usado para oclusão de glifos no Pass 2).
    pub bounds: Rect,
    /// Cor de fundo opaca do painel.
    pub bg: Rgba8,
    /// Cor da borda SDF.
    pub border_color: Rgba8,
    /// Itens visíveis recortados à janela do popup.
    pub items: Vec<CompletionItemVisual>,
    /// Linha de resumo/documentação do item selecionado no rodapé do popup, se houver.
    pub footer_detail: Option<CompactString>,
    /// Retângulo reservado ao rodapé de detalhe.
    pub footer_rect: Option<Rect>,
    /// Cor do texto do rodapé.
    pub footer_fg: Rgba8,
}

/// Linha textual formatada dentro de um cartão flutuante [`HoverCardFrame`].
#[derive(Debug, Clone, PartialEq)]
pub struct HoverLineVisual {
    /// Texto da linha já recortado/quebrado à largura do cartão.
    pub text: CompactString,
    /// Retângulo da linha.
    pub rect: Rect,
    /// Indica bloco de código (recebe fundo `code_bg`).
    pub is_code: bool,
    /// Cor do texto.
    pub fg: Rgba8,
}

/// Cartão flutuante leve para `textDocument/hover` (`Ctrl+K Ctrl+I` ou mouse dwell).
#[derive(Debug, Clone, PartialEq)]
pub struct HoverCardFrame {
    /// Retângulo externo opaco (usado para oclusão de glifos no Pass 2).
    pub bounds: Rect,
    /// Cor de fundo opaca do cartão.
    pub bg: Rgba8,
    /// Cor da borda SDF do cartão.
    pub border_color: Rgba8,
    /// Cor de fundo para linhas dentro de blocos de código.
    pub code_bg: Rgba8,
    /// Linhas formatadas do conteúdo do hover.
    pub lines: Vec<HoverLineVisual>,
}

/// Cartão flutuante leve para `textDocument/signatureHelp` destacando `activeParameter`.
#[derive(Debug, Clone, PartialEq)]
pub struct SignatureHelpCardFrame {
    /// Retângulo externo opaco (usado para oclusão de glifos no Pass 2).
    pub bounds: Rect,
    /// Cor de fundo opaca do cartão.
    pub bg: Rgba8,
    /// Cor da borda SDF do cartão.
    pub border_color: Rgba8,
    /// Texto completo da assinatura ativa.
    pub signature_label: CompactString,
    /// Retângulo da linha da assinatura.
    pub signature_rect: Rect,
    /// Faixa de bytes `(start, end)` do parâmetro ativo dentro de `signature_label`.
    pub active_param_byte_range: Option<(usize, usize)>,
    /// Cor padrão do texto da assinatura.
    pub fg: Rgba8,
    /// Cor de destaque do parâmetro ativo (`ThemeRole::SignatureActiveParamFg`).
    pub active_param_fg: Rgba8,
    /// Linha opcional de documentação do parâmetro/assinatura.
    pub doc_line: Option<CompactString>,
    /// Retângulo da documentação opcional.
    pub doc_rect: Option<Rect>,
    /// Cor da documentação secundária.
    pub doc_fg: Rgba8,
}

/// Prompt inline leve para renomeação semântica multi-arquivo (`F2`).
#[derive(Debug, Clone, PartialEq)]
pub struct RenameOverlayFrame {
    /// Retângulo externo opaco do prompt.
    pub bounds: Rect,
    /// Cor de fundo opaca.
    pub bg: Rgba8,
    /// Cor da borda SDF.
    pub border_color: Rgba8,
    /// Rótulo curto de cabeçalho (`"Rename Symbol (Enter / Esc)"`).
    pub title: CompactString,
    /// Retângulo do título.
    pub title_rect: Rect,
    /// Cor do título.
    pub title_fg: Rgba8,
    /// Campo de entrada do novo nome.
    pub input: MiniInputVisual,
}

/// Prompt modal para operações de arquivo no Explorador (`Create` / `Rename` / `Trash` / `Permanent Delete`).
#[derive(Debug, Clone, PartialEq)]
pub struct FileOpPromptFrame {
    /// Retângulo externo opaco do prompt (usado para oclusão no Pass 2).
    pub bounds: Rect,
    /// Cor de fundo opaca do painel.
    pub bg: Rgba8,
    /// Cor da borda SDF (vermelha em confirmação de exclusão permanente).
    pub border_color: Rgba8,
    /// Título do prompt.
    pub title: CompactString,
    /// Retângulo do título.
    pub title_rect: Rect,
    /// Cor do título.
    pub title_fg: Rgba8,
    /// Descrição / aviso contextual (ex.: caminho alvo ou instrução de dupla confirmação).
    pub message: CompactString,
    /// Retângulo da descrição.
    pub message_rect: Rect,
    /// Cor da descrição.
    pub message_fg: Rgba8,
    /// Campo de entrada opcional (`Create`, `Rename` ou passo 2 de `DeletePermanent`).
    pub input: Option<MiniInputVisual>,
    /// Mensagem de erro de validação inline, se houver.
    pub error: Option<CompactString>,
    /// Retângulo do erro inline.
    pub error_rect: Option<Rect>,
    /// Cor do erro inline.
    pub error_fg: Rgba8,
    /// Botões clicáveis (`Confirm` / `Cancel`).
    pub buttons: Vec<OverlayButtonVisual>,
}

/// Projeção visual do modal de confirmação de documentos sujos (`OverlayKind::DirtyConfirm`).
#[derive(Debug, Clone, PartialEq)]
pub struct DirtyConfirmOverlayFrame {
    /// Retângulo externo opaco do modal (usado para oclusão no Pass 2).
    pub bounds: Rect,
    /// Cor de fundo opaca do painel.
    pub bg: Rgba8,
    /// Cor da borda SDF de destaque.
    pub border_color: Rgba8,
    /// Título do modal (`"Unsaved Changes"`).
    pub title: CompactString,
    /// Retângulo do título.
    pub title_rect: Rect,
    /// Cor do título.
    pub title_fg: Rgba8,
    /// Mensagem contextual pré-formatada (armazenada em `String` para reciclagem zero-alloc).
    pub message: String,
    /// Retângulo da mensagem.
    pub message_rect: Rect,
    /// Cor da mensagem.
    pub message_fg: Rgba8,
    /// Botões fixos em ordem (`Save`, `Save All`, `Don't Save`, `Cancel`).
    pub buttons: [OverlayButtonVisual; 4],
}

/// Projeção visual do seletor modal headless de arquivos/pastas (`OverlayKind::PathPicker`).
#[derive(Debug, Clone, PartialEq)]
pub struct PathPickerOverlayFrame {
    /// Retângulo externo opaco do painel modal (usado para oclusão no Pass 2).
    pub bounds: Rect,
    /// Cor de fundo opaca do painel.
    pub bg: Rgba8,
    /// Cor da borda SDF do painel.
    pub border_color: Rgba8,
    /// Título curto (`"Open File"`, `"Open Folder"`, `"Save As"`).
    pub title: CompactString,
    /// Retângulo do título no topo do modal.
    pub title_rect: Rect,
    /// Cor do título.
    pub title_fg: Rgba8,
    /// Campo de caminho editável (`MiniInput`).
    pub input: MiniInputVisual,
    /// Contagem/progresso no cabeçalho (reciclado sem realocação).
    pub status_text: String,
    /// Retângulo do status no cabeçalho.
    pub status_rect: Rect,
    /// Cor do status.
    pub status_fg: Rgba8,
    /// Mensagem de erro inline opcional.
    pub error: Option<CompactString>,
    /// Retângulo do erro inline.
    pub error_rect: Option<Rect>,
    /// Cor do erro inline.
    pub error_fg: Rgba8,
    /// Itens visíveis filtrados via `frizbee`, reciclados em `FrameScratch::picker_item_pool`.
    pub items: Vec<PickerItemVisual>,
    /// Botões fixos de rodapé (`Hidden`, `Confirm`, `Cancel`).
    pub buttons: [OverlayButtonVisual; 3],
}

/// Linha individual visível projetada dentro da [`SidebarFrame`].
#[derive(Debug, Clone, PartialEq)]
pub struct SidebarRowVisual {
    /// Índice na lista ativa (`visible_rows` ou `filtered_rows`).
    pub visible_index: usize,
    /// Retângulo completo da linha na lista da sidebar.
    pub rect: Rect,
    /// Profundidade visual 0-based para indentação e guias verticais.
    pub depth: u16,
    /// Rótulo exibido (nome ou cadeia compactada `"src/workers"`).
    pub label: CompactString,
    /// Índices de caractere (0-based ordenados) casados pelo filtro `frizbee`.
    pub match_indices: Vec<u32>,
    /// `true` para diretório.
    pub is_dir: bool,
    /// `true` para diretório expandido (`▾`), `false` recolhido (`▸`).
    pub is_expanded: bool,
    /// `true` para link simbólico.
    pub is_symlink: bool,
    /// `true` quando bloqueado por ciclo `(dev, ino)`.
    pub is_cycle: bool,
    /// `true` quando classificado como ignorado (`.gitignore`).
    pub is_ignored: bool,
    /// `true` quando esta linha é o nó selecionado.
    pub is_selected: bool,
    /// `true` quando o ponteiro do mouse está sobre esta linha.
    pub is_hovered: bool,
    /// Badge opcional de status Git (`'M'`, `'A'`, `'D'`, `'U'`, `'!'`) com cor semântica.
    pub git_badge: Option<(char, Rgba8)>,
    /// Cor de fundo opcional da linha (seleção ou hover).
    pub bg: Option<Rgba8>,
    /// Cor do rótulo da linha.
    pub fg: Rgba8,
    /// Cor do chevron `▸`/`▾` ou indicador de symlink.
    pub chevron_fg: Rgba8,
    /// Tipo de ícone (pasta aberta/fechada ou tipo de arquivo) exibido após o chevron.
    pub icon: FileIconKind,
    /// `true` quando o arquivo desta linha é o documento ativo no editor.
    pub is_active_document: bool,
}

/// Botão interativo e `Copy` do painel de busca global no workspace (zero alocações por frame).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkspaceSearchButtonVisual {
    /// Identificador semântico para roteamento de clique.
    pub id: WorkspaceSearchButtonId,
    /// Retângulo do botão.
    pub rect: Rect,
    /// Rótulo curto estático (`"Aa"`, `".*"`, `"Rep"`, `"Replace All"`, `"Dock"`, `"×"`, etc.).
    pub label: &'static str,
    /// Indica estado ativo/pressionado ou aba atualmente selecionada.
    pub is_active: bool,
    /// Cor de fundo do botão.
    pub bg: Rgba8,
    /// Cor da borda do botão.
    pub border_color: Rgba8,
    /// Cor do texto do botão.
    pub fg: Rgba8,
}

/// Linha visível individual (`Copy`, zero alocações) projetada pelo painel de busca global.
///
/// Todas as strings (caminhos, snippets de linha e previews de substituição)
/// referenciam fatias contíguas em [`WorkspaceSearchPanelFrame::text_arena`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkspaceSearchRowVisual {
    /// Índice na lista achatada [`crate::WorkspaceSearchState::visible_rows`].
    pub visible_index: usize,
    /// Retângulo externo da linha.
    pub rect: Rect,
    /// Retângulo clicável do checkbox (`[x]` / `[-]` / `[ ]`).
    pub checkbox_rect: Rect,
    /// `true` quando representa cabeçalho de arquivo; `false` para linha de ocorrência.
    pub is_file_header: bool,
    /// Estado de expansão em cabeçalhos de arquivo (`▸`/`▾`).
    pub is_expanded: bool,
    /// Estado marcado (`[x]`) para substituição global.
    pub is_checked: bool,
    /// Estado parcial (`[-]`) em cabeçalho com apenas parte das ocorrências marcadas.
    pub is_indeterminate: bool,
    /// Linha selecionada no teclado.
    pub is_selected: bool,
    /// Linha sob o ponteiro do mouse.
    pub is_hovered: bool,
    /// Origem de buffer vivo com edições não salvas (`*`).
    pub is_dirty: bool,
    /// Arquivo marcado como `stale` / conflito na última tentativa de replace.
    pub is_stale: bool,
    /// Número 1-based da linha (em `MatchRow`) ou contagem de matches (em `FileHeader`).
    pub line_or_count: u32,
    /// Intervalo `(offset, len)` em [`WorkspaceSearchPanelFrame::text_arena`] do texto base.
    pub text_range: (u32, u32),
    /// Intervalo `(offset, len)` dentro da fatia `text_range` destacando o termo casado.
    pub highlight_range: (u16, u16),
    /// Intervalo `(offset, len)` em [`WorkspaceSearchPanelFrame::text_arena`] com preview inline de substituição.
    pub replace_range: (u32, u32),
    /// Fundo opcional (seleção ou hover).
    pub bg: Option<Rgba8>,
    /// Cor principal do texto.
    pub fg: Rgba8,
    /// Cor de destaque do trecho casado ou contagem.
    pub match_fg: Rgba8,
    /// Cor de realce de adição/preview da substituição.
    pub replace_fg: Rgba8,
    /// Cor secundária para prefixos `Ln:` / caminhos esmaecidos / bordas de checkbox.
    pub dim_fg: Rgba8,
}

/// Quadro visual completo reciclável do painel de busca e substituição global (`Pilar 3`).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceSearchPanelFrame {
    /// Retângulo externo total ocupado pelo painel (sidebar ou `BottomDock`).
    pub bounds: Rect,
    /// Retângulo do cabeçalho superior.
    pub header_rect: Rect,
    /// Retângulo útil rolável da lista virtualizada de resultados.
    pub list_rect: Rect,
    /// Retângulo da faixa compacta de status/resumo.
    pub status_rect: Rect,
    /// Caixas `MiniInputVisual` recicladas: `[0]=Query, [1]=Replace, [2]=Include, [3]=Exclude`.
    pub inputs: [MiniInputVisual; 4],
    /// Máscara de visibilidade por índice em [`Self::inputs`].
    pub visible_inputs: [bool; 4],
    /// Botões visuais `Copy` com capacidades recicladas no `FrameScratch`.
    pub buttons: Vec<WorkspaceSearchButtonVisual>,
    /// Arena UTF-8 contígua reciclável contendo todas as strings das linhas visíveis.
    pub text_arena: String,
    /// Texto de resumo/erro reciclado sem realocações.
    pub status_text: String,
    /// Linhas visíveis recortadas `visible_rows[first_vis..last_vis]`.
    pub rows: Vec<WorkspaceSearchRowVisual>,
    /// Scrollbar vertical opcional quando o conteúdo excede `list_rect.height`.
    pub scrollbar_v: Option<ScrollbarVisual>,
    /// Cor de fundo do painel.
    pub background: Rgba8,
    /// Cor de bordas/divisores internos.
    pub divider_color: Rgba8,
    /// Cor padrão do texto de cabeçalho.
    pub header_fg: Rgba8,
    /// Cor do texto de resumo (ou vermelho em erro de regex).
    pub status_fg: Rgba8,
    /// Cor de destaque de match.
    pub match_fg: Rgba8,
    /// Cor de destaque de fundo de match.
    pub match_bg: Rgba8,
    /// Cor do preview de substituição inline.
    pub replace_fg: Rgba8,
    /// Cor de realce de foco ativo.
    pub accent_color: Rgba8,
    /// Cor de erro semântico.
    pub error_fg: Rgba8,
    /// `true` quando `FocusTarget::WorkspaceSearch` detém foco de teclado.
    pub is_focused: bool,
}

impl WorkspaceSearchPanelFrame {
    /// Retorna a fatia base de texto de uma linha visual a partir de [`Self::text_arena`].
    #[inline]
    #[must_use]
    pub fn row_text(&self, row: &WorkspaceSearchRowVisual) -> &str {
        let start = row.text_range.0 as usize;
        let end = start
            .saturating_add(row.text_range.1 as usize)
            .min(self.text_arena.len());
        self.text_arena.get(start..end).unwrap_or("")
    }

    /// Retorna a fatia formatada de preview de substituição inline, se houver.
    #[inline]
    #[must_use]
    pub fn row_replace_preview(&self, row: &WorkspaceSearchRowVisual) -> &str {
        if row.replace_range.1 == 0 {
            return "";
        }
        let start = row.replace_range.0 as usize;
        let end = start
            .saturating_add(row.replace_range.1 as usize)
            .min(self.text_arena.len());
        self.text_arena.get(start..end).unwrap_or("")
    }
}

/// Quadro visual do Explorador de Arquivos Virtualizado (`SidebarDock`), projetado nos
/// mesmos 2 draw calls GPU (`QuadInstance` 32 B + `GlyphInstance` 32 B) com `clip_rect` estrito.
#[derive(Debug, Clone, PartialEq)]
pub struct SidebarFrame {
    /// Conteúdo atualmente projetado na barra lateral (`Explorer` ou `Search`).
    pub mode: SidebarMode,
    /// Abas clicáveis do cabeçalho da barra lateral (`[Files, Search, Git]`).
    pub mode_tabs:
        [Option<WorkspaceSearchButtonVisual>; crate::chrome_layout::SIDEBAR_MODE_TAB_COUNT],
    /// Conteúdo completo do painel de busca global quando `mode == SidebarMode::Search`.
    pub search_panel: Option<WorkspaceSearchPanelFrame>,
    /// Painel Git quando `mode == SidebarMode::Git`.
    pub scm_panel: Option<crate::scm_frame::ScmPanelFrame>,
    /// Extensões quando `mode == SidebarMode::Extensions`.
    pub extensions_panel: Option<crate::extensions_panel::ExtensionsPanelFrame>,
    /// Retângulo total da barra lateral.
    pub bounds: Rect,
    /// Retângulo do cabeçalho superior (nome do workspace).
    pub header_rect: Rect,
    /// Título do cabeçalho (ex.: `"KODA-EDIT"`).
    pub header_title: CompactString,
    /// Slot da marca `K` do Koda no cabeçalho (vazio em modo célula ou sem espaço).
    pub brand_rect: Rect,
    /// Área do título do workspace à direita das abas do cabeçalho (modo pixel).
    pub title_rect: Rect,
    /// Campo de filtro rápido inline (`/`), quando ativo.
    pub filter_input: Option<MiniInputVisual>,
    /// Retângulo da área rolável de linhas da árvore (clip rect estrito).
    pub list_rect: Rect,
    /// Retângulo do divisor vertical de `1 px` separando sidebar e área BSP.
    pub divider_rect: Rect,
    /// Cor de fundo da barra lateral.
    pub background: Rgba8,
    /// Cor do divisor e guias sutis de indentação.
    pub divider_color: Rgba8,
    /// Cor do título do cabeçalho.
    pub header_fg: Rgba8,
    /// Cor de destaque dos caracteres casados pelo `frizbee`.
    pub match_fg: Rgba8,
    /// Indica se o teclado está focado na barra lateral (`FocusTarget::Sidebar`).
    pub is_focused: bool,
    /// Cor de acento do indicador de foco no topo da sidebar.
    pub accent_color: Rgba8,
    /// Apenas as linhas visíveis no viewport (fatia `O(1)` de `visible_rows` / `filtered_rows`).
    pub rows: Vec<SidebarRowVisual>,
    /// Barra de rolagem vertical da sidebar, quando o conteúdo excede `list_rect.height`.
    pub scrollbar_v: Option<ScrollbarVisual>,
    /// Ações do cabeçalho do Explorador (`rect` vazio quando ocultas).
    pub header_actions:
        [crate::ChromeControlFrame; crate::chrome_layout::EXPLORER_HEADER_ACTION_COUNT],
    /// Botão `Open Folder` quando nenhuma pasta está aberta (modo pixel).
    pub open_folder: Option<crate::ChromeControlFrame>,
}

/// Quadro visual de um overlay flutuante exportado em [`RenderFrame::overlays`].
#[derive(Debug, Clone, PartialEq)]
pub enum OverlayFrame {
    /// Barra flutuante de Find / Replace.
    FindReplace(FindReplaceOverlayFrame),
    /// Modal de Command Palette, Quick Open, Locations ou Code Actions.
    Picker(PickerOverlayFrame),
    /// Popup flutuante de Autocomplete LSP.
    Completion(CompletionOverlayFrame),
    /// Cartão flutuante de documentação `Hover`.
    Hover(HoverCardFrame),
    /// Cartão flutuante de `SignatureHelp`.
    SignatureHelp(SignatureHelpCardFrame),
    /// Prompt inline de `Rename` (`F2`).
    Rename(RenameOverlayFrame),
    /// Prompt modal de operações de arquivo do explorador (`Create` / `Rename` / `Delete`).
    FileOpPrompt(FileOpPromptFrame),
    /// Confirmação determinística para fechamento de documentos sujos (`PendingCloseQueue`).
    DirtyConfirm(DirtyConfirmOverlayFrame),
    /// Seletor headless de arquivos e diretórios (`PathPicker`).
    PathPicker(PathPickerOverlayFrame),
    /// Menu suspenso da barra superior ou de contexto.
    Menu(crate::chrome_frame::MenuOverlayFrame),
}

impl OverlayFrame {
    /// Retângulo externo opaco ocupado pelo overlay (para oclusão no Pass 2).
    #[inline]
    pub const fn bounds(&self) -> Rect {
        match self {
            Self::FindReplace(f) => f.bounds,
            Self::Picker(p) => p.bounds,
            Self::Completion(c) => c.bounds,
            Self::Hover(h) => h.bounds,
            Self::SignatureHelp(s) => s.bounds,
            Self::Rename(r) => r.bounds,
            Self::FileOpPrompt(fp) => fp.bounds,
            Self::DirtyConfirm(dc) => dc.bounds,
            Self::PathPicker(pp) => pp.bounds,
            Self::Menu(m) => m.bounds,
        }
    }
}

/// Background tint below a code row or word.
#[derive(Debug, Clone, PartialEq)]
pub struct LineFill {
    /// Visible region.
    pub rect: Rect,
    /// Theme tint.
    pub color: Rgba8,
}
/// Heading and actions for a visible change.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffBarVisual {
    /// Heading area.
    pub label_rect: Rect,
    /// Line range and context.
    pub label: compact_str::CompactString,
    /// Text colour.
    pub fg: Rgba8,
    /// Button fill.
    pub button_bg: Rgba8,
    /// Button edge.
    pub button_border: Rgba8,
    /// Visible actions.
    pub buttons: [Option<(Rect, &'static str)>; 3],
}

/// Quadro renderizável de um painel BSP folha individual.
#[derive(Debug, Clone, PartialEq)]
pub struct PaneRenderFrame {
    /// Identificador do painel folha na árvore BSP.
    pub pane_id: PaneId,
    /// Identificador da view associada.
    pub view_id: ViewId,
    /// Identificador do documento exibido.
    pub doc_id: DocumentId,
    /// Indica se este painel detém o foco ativo.
    pub is_focused: bool,
    /// Retângulo total alocado ao painel na árvore BSP (incluindo barra de abas).
    pub bounds: Rect,
    /// Retângulo da calha de números de linha (gutter).
    pub gutter_rect: Rect,
    /// Retângulo da área útil de texto (clipping scissor).
    pub text_rect: Rect,
    /// Cor de fundo da área de texto.
    pub background: Rgba8,
    /// Cor de fundo da calha (gutter).
    pub gutter_bg: Rgba8,
    /// Cor dos números de linha no gutter.
    pub gutter_fg: Rgba8,
    /// Cor destacada do número da linha ativa no gutter.
    pub gutter_active_fg: Rgba8,
    /// Cor de fundo da linha ativa.
    pub active_line_bg: Rgba8,
    /// Linhas lógicas de uma mudança em revisão. Vazio quando não há nenhuma.
    pub review_rows: std::ops::Range<u32>,
    /// Cor da faixa sobre [`Self::review_rows`].
    pub review_bg: Rgba8,
    /// Total de linhas lógicas no documento (para formatação de gutter / scrollbar).
    pub total_logical_lines: u32,
    /// Linhas visíveis recortadas em 2D.
    pub rows: Vec<RenderRow>,
    /// Destaques de ocorrências de busca visíveis no painel.
    pub search_matches: Vec<SearchHighlightRect>,
    /// Segmentos de *undercurl* de diagnósticos LSP visíveis no painel (ordenados por prioridade).
    pub diagnostic_undercurls: Vec<DiagnosticUndercurlRect>,
    /// Marcadores de diff Git visíveis na calha do painel (barras + triângulos SDF).
    pub git_gutter_markers: Vec<GitGutterMarkerVisual>,
    /// Visible tints.
    pub line_fills: Vec<LineFill>,
    /// Inline comparison headings.
    pub diff_bars: Vec<DiffBarVisual>,
    /// Before and after numbers in viewport order.
    pub diff_numbers: Vec<(u32, u32)>,
    /// Width of each comparison column.
    pub diff_digits: u32,
    /// Source navigation controls.
    pub navigation: Option<crate::navigation::NavigationFrame>,
    /// Anotação esmaecida de *inline blame* Git na linha ativa, quando habilitada e disponível.
    pub inline_blame: Option<InlineBlameVisual>,
    /// Retângulos de seleção visíveis no painel.
    pub selections: Vec<SelectionRect>,
    /// Cursores visíveis no painel.
    pub cursors: Vec<CursorVisual>,
    /// Composição IME ativa neste painel, quando presente.
    pub ime_preedit: Option<ImePreeditVisual>,
    /// Banner não bloqueante de conflito externo em disco no topo do painel, quando ativo.
    pub conflict_banner: Option<PaneConflictBannerFrame>,
    /// Barra de rolagem vertical do painel, quando habilitada.
    pub scrollbar_v: Option<ScrollbarVisual>,
}

/// Ação de botão no banner não bloqueante de conflito externo em disco.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConflictBannerAction {
    /// Recarregar conteúdo do disco via `ChangeSet` reversível no topo do `History`.
    ReloadFromDisk,
    /// Manter alterações locais e dispensar o aviso.
    KeepLocal,
    /// Abrir aba somente-leitura com diff unificado `imara-diff`.
    ViewDiff,
}

impl ConflictBannerAction {
    /// Rótulo curto exibido no botão do banner.
    #[inline]
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ReloadFromDisk => "Reload from Disk",
            Self::KeepLocal => "Keep Local",
            Self::ViewDiff => "View Diff",
        }
    }
}

/// Botão clicável dentro de [`PaneConflictBannerFrame`] (sem alocações na heap).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConflictBannerButtonVisual {
    /// Ação executada ao clicar neste botão.
    pub action: ConflictBannerAction,
    /// Retângulo delimitador do botão em pixels/células.
    pub rect: Rect,
    /// Texto curto do botão.
    pub label: &'static str,
    /// Cor de fundo do botão.
    pub bg: Rgba8,
    /// Cor da borda do botão.
    pub border_color: Rgba8,
    /// Cor do texto do botão.
    pub fg: Rgba8,
}

/// Banner não bloqueante no topo do `Pane` para resolução de conflito externo em disco.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneConflictBannerFrame {
    /// Documento associado ao banner.
    pub doc_id: DocumentId,
    /// Retângulo completo da barra de aviso.
    pub bounds: Rect,
    /// Retângulo da mensagem informativa à esquerda.
    pub message_rect: Rect,
    /// Texto curto descritivo estático (zero alocações).
    pub message: &'static str,
    /// Cor de fundo da faixa de aviso.
    pub bg: Rgba8,
    /// Cor da borda inferior separadora.
    pub border_color: Rgba8,
    /// Cor do texto da mensagem.
    pub fg: Rgba8,
    /// Botões visíveis à direita (`0..button_count as usize`).
    pub buttons: [ConflictBannerButtonVisual; 3],
    /// Quantidade de botões ativos em `buttons` (`1..=3`).
    pub button_count: u8,
}

/// Quadro semântico da barra de status na base do viewport.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusBarFrame {
    /// Retângulo ocupado pela barra de status.
    pub rect: Rect,
    /// Estilo resolvido pelo tema (`StatusBarFg` / `StatusBarBg`).
    pub style: Style,
    /// Nome de exibição do documento ativo (ou `"[untitled]"`).
    pub document_name: CompactString,
    /// Indica se o documento ativo possui alterações não salvas.
    pub is_modified: bool,
    /// Número 1-based da linha do cursor primário.
    pub cursor_line: u32,
    /// Número 1-based da coluna em bytes do cursor primário.
    pub cursor_col: u32,
    /// Total de cursores ativos na view focada.
    pub cursor_count: usize,
    /// Convenção de terminação de linha do documento ativo.
    pub line_ending: LineEnding,
    /// Rótulo do modo sintático ativo (ex.: `"Rust"`, `"TOML"`, `"JSON"`, `"Plain"`, `"Plain (Large)"`).
    pub syntax_label: CompactString,
    /// Rótulo do prefixo de chord pendente, quando o `KeyResolver` aguarda continuação.
    pub pending_chord: Option<CompactString>,
    /// Estado atual da indexação incremental Tier 2 do documento ativo.
    pub indexing_state: Tier2IndexingState,
    /// Resumo do primeiro diagnóstico de erro no `config.toml`, se houver.
    pub config_error: Option<CompactString>,
    /// Cor de destaque para mensagens de erro na barra de status.
    pub error_fg: Rgba8,
    /// Cor de destaque para avisos na barra de status (ex.: `[⚠ Restricted]`).
    pub warning_fg: Rgba8,
    /// Estado atual de *Workspace Trust* (`Restricted`, `Trusted` ou `StaleConfig`).
    pub trust_state: TrustState,
    /// Contadores agregados de diagnósticos LSP no documento ativo.
    pub diagnostic_counts: DiagnosticCounts,
    /// Status/progresso LSP compacto (ex.: `"rust-analyzer: Indexing"`, `"LSP: Offline"`).
    pub lsp_status: Option<CompactString>,
    /// Branch ou SHA curto do `HEAD` Git lido passivamente (ex.: `"git:main"`), inclusive em `Restricted`.
    pub git_branch: Option<CompactString>,
    /// Mensagem de preview opcional na barra de status (ex.: URI `OSC 8` ou `arquivo:linha` sob `Ctrl+Hover`).
    pub link_preview: Option<CompactString>,
    /// Ícone do tipo do documento ativo (usado junto ao nome e ao rótulo de linguagem).
    pub file_icon: FileIconKind,
}

/// Dica flutuante (*tooltip*) não interativa ancorada a um elemento do chrome sob o ponteiro.
///
/// Exibe o caminho completo de abas e o nome completo de itens truncados na árvore.
/// Backends sem suporte (ex.: `koda-tui`) podem ignorá-la sem perda de função.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TooltipFrame {
    /// Retângulo final do balão já ajustado ao viewport.
    pub bounds: Rect,
    /// Texto exibido em uma única linha.
    pub text: CompactString,
    /// Cor de fundo do balão.
    pub bg: Rgba8,
    /// Cor da borda de `1 px`.
    pub border_color: Rgba8,
    /// Cor do texto.
    pub fg: Rgba8,
}

/// Quadro visual de um painel de terminal integrado (em `BottomDock` ou split BSP).
#[derive(Debug, Clone, PartialEq)]
pub struct TermPaneRenderFrame {
    /// Identificador da sessão de terminal.
    pub term_id: TermId,
    /// Painel BSP dono (`None` quando exibido no `BottomDock`).
    pub pane_id: Option<PaneId>,
    /// Indica se este terminal detém o foco de teclado (`Terminal` ou `TerminalCopyMode`).
    pub is_focused: bool,
    /// Indica se o terminal está em `TerminalCopyMode`.
    pub is_copy_mode: bool,
    /// Retângulo externo do painel de terminal.
    pub bounds: Rect,
    /// Retângulo útil da grade de células (clipping estrito).
    pub content_rect: Rect,
    /// Cor de fundo padrão do terminal.
    pub background: Rgba8,
    /// Cor padrão do texto.
    pub default_fg: Rgba8,
    /// Cor de fundo de seleções.
    pub selection_bg: Rgba8,
    /// Cor de destaque das ocorrências da busca em Copy Mode.
    pub search_match_bg: Rgba8,
    /// Cor da ocorrência atual da busca em Copy Mode.
    pub search_current_bg: Rgba8,
    /// Cor do cursor do terminal.
    pub cursor_color: Rgba8,
    /// Cor de sublinhado/link sob `Ctrl+Hover`.
    pub link_color: Rgba8,
    /// Largura da grade em colunas.
    pub cols: u16,
    /// Altura da grade em linhas.
    pub rows: u16,
    /// Largura nominal de uma célula em pixels.
    pub cell_width_px: f32,
    /// Altura nominal de uma linha em pixels.
    pub cell_height_px: f32,
    /// Células `(cols × rows)` de 24 B `Copy` recicladas por frame.
    pub cells: Vec<ScreenCell>,
    /// Arena UTF-8 de grafemas com > 8 bytes reciclada por frame.
    pub overflow_arena: Vec<u8>,
    /// Cursor visível `(col, row, shape)` do terminal ou do Copy Mode.
    pub cursor: Option<(u16, u16, TerminalCursorShape)>,
    /// Faixas horizontais selecionadas `(row, start_col, end_col_excl)`.
    pub selection_ranges: Vec<(u16, u16, u16)>,
    /// Ocorrências visíveis da busca em Copy Mode `(row, start_col, end_col_excl, is_current)`.
    pub search_match_ranges: Vec<(u16, u16, u16, bool)>,
    /// Faixa de link sublinhado sob `Ctrl+Hover` `(row, start_col, end_col_excl)`.
    pub hovered_link_span: Option<(u16, u16, u16)>,
}

/// Quadro visual completo do painel inferior ortogonal (`BottomDock`).
#[derive(Debug, Clone, PartialEq)]
pub struct BottomDockFrame {
    /// Modo de conteúdo exibido no dock inferior (`Problems`, `Output`, `Terminal` ou `Search`).
    pub mode: BottomDockMode,
    /// Abas legadas alternadoras de modo (`[Terminal, Search]`) em modo célula compacto.
    pub mode_tabs: [Option<WorkspaceSearchButtonVisual>; 2],
    /// Abas unificadas de modo (`[PROBLEMS, OUTPUT, TERMINAL]`) no cabeçalho do painel inferior.
    pub panel_tabs: [crate::bottom_panel::BottomModeTabVisual; 3],
    /// Retângulo completo da faixa de cabeçalho do painel inferior.
    pub header_rect: Rect,
    /// Cor semântica do texto/aba ativa no cabeçalho (derivada do [`crate::Theme`]).
    pub header_fg: Rgba8,
    /// Cor semântica do texto/ícone inativo no cabeçalho (derivada do [`crate::Theme`]).
    pub header_dim_fg: Rgba8,
    /// Botões de ação à direita do cabeçalho (`[Plus/Clear, Maximize/Restore, Close ×]`).
    pub header_actions: [crate::chrome_frame::ChromeControlFrame; 3],
    /// Retângulo total ocupado pelo dock.
    pub bounds: Rect,
    /// Retângulo do divisor horizontal acima do dock.
    pub divider_rect: Rect,
    /// Barra de abas das sessões PTY do dock (quando `mode == BottomDockMode::Terminal`).
    pub tab_bar: TabBarFrame,
    /// Botão desktop para abrir outra aba de terminal (espelha `header_actions[0]` em `Terminal`).
    pub new_terminal: Option<crate::chrome_frame::ChromeControlFrame>,
    /// Conteúdo do terminal ativo no dock quando `mode == BottomDockMode::Terminal`.
    pub terminal: Option<TermPaneRenderFrame>,
    /// Conteúdo virtualizado de `PROBLEMS` ou `OUTPUT` (0 alocações/frame).
    pub list_panel: Option<crate::bottom_panel::BottomPanelListFrame>,
    /// Conteúdo completo da busca global quando `mode == BottomDockMode::Search`.
    pub search_panel: Option<WorkspaceSearchPanelFrame>,
}

/// Quadro completo e independente de GPU produzido por [`crate::EditorCore::build_render_frame`].
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RenderFrame {
    /// Dimensões totais do viewport em pixels `(width, height)`.
    pub viewport_px: (f32, f32),
    /// Métricas declarativas compartilhadas para renderização GPU/TUI do chrome.
    pub chrome: crate::chrome_layout::ChromeMetrics,
    /// Cor de limpeza do fundo da janela.
    pub clear_color: Rgba8,
    /// Cor dos divisores entre painéis BSP.
    pub divider_color: Rgba8,
    /// Painel lateral ortogonal do Explorador de Arquivos Virtualizado (`SidebarDock`), quando visível.
    pub sidebar: Option<SidebarFrame>,
    /// Painel inferior ortogonal de terminais (`BottomDock`), quando visível.
    pub bottom_dock: Option<BottomDockFrame>,
    /// Faixa reservada à direita do código para um painel do host, quando visível.
    pub right_dock: Option<Rect>,
    /// Retângulos dos divisores BSP entre painéis divididos.
    pub dividers: Vec<Rect>,
    /// Destaque do divisor sob o ponteiro ou em arraste (desktop).
    pub divider_highlight: Option<DividerHighlight>,
    /// Barras de abas por painel BSP folha.
    pub tab_bars: Vec<TabBarFrame>,
    /// Painéis folha de edição visíveis com suas linhas, destaques de busca, seleções, cursores e scrollbar.
    pub panes: Vec<PaneRenderFrame>,
    /// Painéis BSP folha cuja aba ativa é um terminal integrado.
    pub terminal_panes: Vec<TermPaneRenderFrame>,
    /// Páginas nativas de Configurações abertas em abas de editor (`PaneItem::Settings`).
    pub settings_pages: Vec<crate::settings_page::SettingsPageFrame>,
    /// Barra de status inferior (omitida apenas se a altura do viewport for insuficiente).
    pub status_bar: Option<StatusBarFrame>,
    /// Overlays flutuantes em ordem de Z-order (`Find/Replace`, `Command Palette`, `Quick Open`).
    pub overlays: Vec<OverlayFrame>,
    /// Dica flutuante sob o ponteiro (abas e nomes truncados), sempre acima de tudo.
    pub tooltip: Option<TooltipFrame>,
    /// Barra superior com menus e ações frequentes (desktop), quando visível.
    pub top_bar: Option<crate::chrome_frame::TopBarFrame>,
    /// Tela inicial sobre um documento vazio sem caminho, quando visível.
    pub welcome: Option<crate::chrome_frame::WelcomeFrame>,
}
