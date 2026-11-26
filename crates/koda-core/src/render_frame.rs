//! Estruturas de quadro de renderização headless ([`RenderFrame`]).
//!
//! Produzido por [`crate::EditorCore::build_render_frame`] estritamente sobre as
//! linhas e spans já recortados pelo [`koda_text::Viewport2D`] (`O(log N + W_viewport)`),
//! pronto para tradução direta nos 2 draw calls instanciados (`QuadInstance` +
//! `GlyphInstance`) de `koda-render`, sem qualquer dependência de GPU ou tipografia.

use core::ops::Range;

use compact_str::CompactString;
use koda_text::{ByteOffset, VisualSpanKind};

use crate::arena::{DocumentId, PaneId, ViewId};
use crate::document::{LineEnding, Tier2IndexingState};
use crate::theme::{Rgba8, Style};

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
    /// Retângulo total alocado ao painel na árvore BSP.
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
    /// Total de linhas lógicas no documento (para formatação de gutter / scrollbar).
    pub total_logical_lines: u32,
    /// Linhas visíveis recortadas em 2D.
    pub rows: Vec<RenderRow>,
    /// Retângulos de seleção visíveis no painel.
    pub selections: Vec<SelectionRect>,
    /// Cursores visíveis no painel.
    pub cursors: Vec<CursorVisual>,
    /// Composição IME ativa neste painel, quando presente.
    pub ime_preedit: Option<ImePreeditVisual>,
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
    /// Rótulo do prefixo de chord pendente, quando o `KeyResolver` aguarda continuação.
    pub pending_chord: Option<CompactString>,
    /// Estado atual da indexação incremental Tier 2 do documento ativo.
    pub indexing_state: Tier2IndexingState,
}

/// Quadro completo e independente de GPU produzido por [`crate::EditorCore::build_render_frame`].
#[derive(Debug, Clone, PartialEq)]
pub struct RenderFrame {
    /// Dimensões totais do viewport em pixels `(width, height)`.
    pub viewport_px: (f32, f32),
    /// Cor de limpeza do fundo da janela.
    pub clear_color: Rgba8,
    /// Cor dos divisores entre painéis BSP.
    pub divider_color: Rgba8,
    /// Retângulos dos divisores BSP entre painéis divididos.
    pub dividers: Vec<Rect>,
    /// Painéis folha visíveis com suas linhas, seleções, cursores e preedit.
    pub panes: Vec<PaneRenderFrame>,
    /// Barra de status inferior (omitida apenas se a altura do viewport for insuficiente).
    pub status_bar: Option<StatusBarFrame>,
}
