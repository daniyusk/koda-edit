//! Definições vetoriais estáticas dos ícones do chrome.
//!
//! Todos os ícones de interface usam a mesma grade óptica `16×16`, traço único
//! [`STROKE_UNITS`] com terminações e junções arredondadas, garantindo espessura
//! e tamanho óptico consistentes entre árvore, abas, cabeçalho e barra de status.
//! A marca `K` reproduz os quatro planos do logotipo oficial do Koda.

/// Espessura do traço em unidades da grade `16×16` (≈ `1.4 px` em `16 px`).
pub(crate) const STROKE_UNITS: f32 = 1.4;

/// Tamanho da grade de desenho dos ícones de interface.
pub(crate) const ICON_GRID_UNITS: f32 = 16.0;

/// Modo de pintura de uma camada vetorial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Paint {
    /// Contorno com o traço padrão [`STROKE_UNITS`].
    Stroke,
    /// Preenchimento *non-zero*.
    Fill,
}

/// Camada de um ícone: dados de path SVG + modo de pintura + cor opcional (`0xRRGGBB`)
/// usada apenas por ícones policromáticos (a marca `K`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Layer {
    pub(crate) d: &'static str,
    pub(crate) paint: Paint,
    pub(crate) rgb: u32,
}

const fn s(d: &'static str) -> Layer {
    Layer {
        d,
        paint: Paint::Stroke,
        rgb: 0,
    }
}

const fn f(d: &'static str) -> Layer {
    Layer {
        d,
        paint: Paint::Fill,
        rgb: 0,
    }
}

const fn c(d: &'static str, rgb: u32) -> Layer {
    Layer {
        d,
        paint: Paint::Fill,
        rgb,
    }
}

// Same silhouette as packaging/icons/koda-agents.svg. Tint at composition time.
pub(crate) const AGENTS: &[Layer] = &[f(
    "M1.2 2.25 Q1.2 1.6 1.85 1.6 H3.25 Q3.9 1.6 3.9 2.25 V13.75 Q3.9 14.4 3.25 14.4 H1.85 Q1.2 14.4 1.2 13.75 Z M5.28 7.36 L9.75 1.95 Q10.05 1.6 10.55 1.6 H12.65 Q13.15 1.6 12.82 2.04 L8.15 8 L12.82 13.96 Q13.15 14.4 12.65 14.4 H10.55 Q10.05 14.4 9.75 14.05 L5.28 8.64 Q4.72 8 5.28 7.36 Z M12.5 5.45 C12.78 7.12 13.38 7.72 15.05 8 C13.38 8.28 12.78 8.88 12.5 10.55 C12.22 8.88 11.62 8.28 9.95 8 C11.62 7.72 12.22 7.12 12.5 5.45 Z",
)];
pub(crate) const CHAT: &[Layer] = &[s(
    "M2 3.9 Q2 2.2 3.7 2.2 H12.3 Q14 2.2 14 3.9 V10 Q14 11.7 12.3 11.7 H7.4 L3.6 14 V11.7 Q2 11.7 2 10 Z",
)];
pub(crate) const LAYERS: &[Layer] = &[s(
    "M1.6 5 L8 1.8 L14.4 5 L8 8.2 Z M1.6 8.3 L8 11.4 L14.4 8.3 M1.6 11.4 L8 14.5 L14.4 11.4",
)];
pub(crate) const CHIP: &[Layer] = &[s(
    "M4.5 3 H11.5 Q13 3 13 4.5 V11.5 Q13 13 11.5 13 H4.5 Q3 13 3 11.5 V4.5 Q3 3 4.5 3 Z M6 6 H10 V10 H6 Z M6 1 V3 M10 1 V3 M6 13 V15 M10 13 V15 M1 6 H3 M1 10 H3 M13 6 H15 M13 10 H15",
)];
pub(crate) const PENCIL: &[Layer] = &[s(
    "M2 14 L3 10.2 L11.1 2.1 Q12.1 1.1 13.7 2.7 Q14.9 3.9 13.9 4.9 L5.8 13 Z M9.7 3.5 L12.5 6.3",
)];
pub(crate) const STEPS: &[Layer] = &[s(
    "M6.8 3 H14 M6.8 8 H14 M6.8 13 H14 M1 3 L2.2 4.2 L4.2 1.8 M1 8 L2.2 9.2 L4.2 6.8 M1.8 13 H3",
)];

pub(crate) const CHEVRON_RIGHT: &[Layer] = &[s("M6.25 4 L10.25 8 L6.25 12")];
pub(crate) const CHEVRON_DOWN: &[Layer] = &[s("M4 6.25 L8 10.25 L12 6.25")];

pub(crate) const FOLDER: &[Layer] = &[s(
    "M1.75 4.25 A1 1 0 0 1 2.75 3.25 H6.25 L7.75 4.75 H13.25 A1 1 0 0 1 14.25 5.75 V12 A1 1 0 0 1 13.25 13 H2.75 A1 1 0 0 1 1.75 12 Z",
)];
pub(crate) const FOLDER_OPEN: &[Layer] = &[
    s("M1.75 12 V4.25 A1 1 0 0 1 2.75 3.25 H6.25 L7.75 4.75 H12.25 A1 1 0 0 1 13.25 5.75 V7.25"),
    s(
        "M1.75 12.6 L3.55 8.05 A1.1 1.1 0 0 1 4.55 7.35 H14.05 A0.6 0.6 0 0 1 14.6 8.2 L12.85 12.4 A1 1 0 0 1 11.9 13 H2.35 A0.6 0.6 0 0 1 1.75 12.6 Z",
    ),
];

const FILE_OUTLINE: &str = "M3.75 2.75 A1 1 0 0 1 4.75 1.75 H9.25 L12.75 5.25 V13.25 A1 1 0 0 1 11.75 14.25 H4.75 A1 1 0 0 1 3.75 13.25 Z M9.25 1.75 V5.25 H12.75";
pub(crate) const FILE: &[Layer] = &[s(FILE_OUTLINE)];
pub(crate) const TEXT: &[Layer] = &[s(FILE_OUTLINE), s("M6 8.5 H10.5 M6 11 H9.5")];

pub(crate) const RUST: &[Layer] = &[
    s(
        "M12.93 7.18 L14.55 7.22 L14.55 8.78 L12.93 8.82 L12.07 10.91 L13.18 12.09 L12.09 13.18 L10.91 12.07 L8.82 12.93 L8.78 14.55 L7.22 14.55 L7.18 12.93 L5.09 12.07 L3.91 13.18 L2.82 12.09 L3.93 10.91 L3.07 8.82 L1.45 8.78 L1.45 7.22 L3.07 7.18 L3.93 5.09 L2.82 3.91 L3.91 2.82 L5.09 3.93 L7.18 3.07 L7.22 1.45 L8.78 1.45 L8.82 3.07 L10.91 3.93 L12.09 2.82 L13.18 3.91 L12.07 5.09 Z",
    ),
    s("M6 8 A2 2 0 1 0 10 8 A2 2 0 1 0 6 8 Z"),
];

pub(crate) const TOML: &[Layer] = &[
    s("M5.5 2.5 H3.25 V13.5 H5.5 M10.5 2.5 H12.75 V13.5 H10.5"),
    s("M6.5 6 H9.5 M6.5 10 H9.5"),
];

pub(crate) const MARKDOWN: &[Layer] = &[
    s(
        "M2.75 3.5 H13.25 A1 1 0 0 1 14.25 4.5 V11.5 A1 1 0 0 1 13.25 12.5 H2.75 A1 1 0 0 1 1.75 11.5 V4.5 A1 1 0 0 1 2.75 3.5 Z",
    ),
    s("M4.25 10 V6 L6.25 8.25 L8.25 6 V10"),
    s("M11.25 6 V10 M9.85 8.65 L11.25 10.05 L12.65 8.65"),
];

pub(crate) const JSON: &[Layer] = &[s(
    "M6 2.75 C4.75 2.75 4.25 3.25 4.25 4.5 V6.5 C4.25 7.4 3.75 8 2.75 8 C3.75 8 4.25 8.6 4.25 9.5 V11.5 C4.25 12.75 4.75 13.25 6 13.25 M10 2.75 C11.25 2.75 11.75 3.25 11.75 4.5 V6.5 C11.75 7.4 12.25 8 13.25 8 C12.25 8 11.75 8.6 11.75 9.5 V11.5 C11.75 12.75 11.25 13.25 10 13.25",
)];

const ROUNDED_SQUARE: &str = "M3.5 2.25 H12.5 A1.25 1.25 0 0 1 13.75 3.5 V12.5 A1.25 1.25 0 0 1 12.5 13.75 H3.5 A1.25 1.25 0 0 1 2.25 12.5 V3.5 A1.25 1.25 0 0 1 3.5 2.25 Z";
pub(crate) const TYPESCRIPT: &[Layer] = &[s(ROUNDED_SQUARE), s("M5.25 6.75 H9.75 M7.5 6.75 V11")];
pub(crate) const JAVASCRIPT: &[Layer] = &[
    s(ROUNDED_SQUARE),
    s("M9.25 6.5 V9.75 A1.6 1.6 0 0 1 6.05 9.75"),
];
pub(crate) const SHELL: &[Layer] = &[
    s(ROUNDED_SQUARE),
    s("M5 6.25 L7.25 8.25 L5 10.25 M8.75 10.5 H11.25"),
];

pub(crate) const PYTHON: &[Layer] = &[
    s(
        "M4 5 C4 3 5 2.25 8 2.25 C11 2.25 12 3 12 4.75 V7 C12 8 11.25 8.75 10.25 8.75 H5.75 C4.75 8.75 4 9.5 4 10.5 V11.25 C4 13 5 13.75 8 13.75 C11 13.75 12 13 12 11",
    ),
    f("M5.45 4.75 A0.8 0.8 0 1 0 7.05 4.75 A0.8 0.8 0 1 0 5.45 4.75 Z"),
    f("M8.95 11.25 A0.8 0.8 0 1 0 10.55 11.25 A0.8 0.8 0 1 0 8.95 11.25 Z"),
];

pub(crate) const C_FAMILY: &[Layer] = &[s("M11.6 5 A4.5 4.5 0 1 0 11.6 11")];
pub(crate) const HTML: &[Layer] = &[s(
    "M5.25 4.5 L1.75 8 L5.25 11.5 M10.75 4.5 L14.25 8 L10.75 11.5 M9.1 3 L6.9 13",
)];
pub(crate) const CSS: &[Layer] = &[s(
    "M6.5 2.5 L5.25 13.5 M10.75 2.5 L9.5 13.5 M3 6 H13.25 M2.5 10 H12.75",
)];

pub(crate) const CONFIG: &[Layer] = &[
    s("M2.5 4.25 H13.5 M2.5 8 H13.5 M2.5 11.75 H13.5"),
    f("M3.5 4.25 A1.5 1.5 0 1 0 6.5 4.25 A1.5 1.5 0 1 0 3.5 4.25 Z"),
    f("M9 8 A1.5 1.5 0 1 0 12 8 A1.5 1.5 0 1 0 9 8 Z"),
    f("M5 11.75 A1.5 1.5 0 1 0 8 11.75 A1.5 1.5 0 1 0 5 11.75 Z"),
];

pub(crate) const LOCK: &[Layer] = &[
    s(
        "M4.75 7.25 H11.25 A0.75 0.75 0 0 1 12 8 V13 A0.75 0.75 0 0 1 11.25 13.75 H4.75 A0.75 0.75 0 0 1 4 13 V8 A0.75 0.75 0 0 1 4.75 7.25 Z",
    ),
    s("M5.75 7.25 V5.25 A2.25 2.25 0 0 1 10.25 5.25 V7.25"),
];

pub(crate) const BRANCH: &[Layer] = &[
    s("M3.5 3.5 A1.5 1.5 0 1 0 6.5 3.5 A1.5 1.5 0 1 0 3.5 3.5 Z"),
    s("M3.5 12.5 A1.5 1.5 0 1 0 6.5 12.5 A1.5 1.5 0 1 0 3.5 12.5 Z"),
    s("M9.5 4.5 A1.5 1.5 0 1 0 12.5 4.5 A1.5 1.5 0 1 0 9.5 4.5 Z"),
    s("M5 5 V11 M11 6 C11 9 5 8.25 5 11"),
];

pub(crate) const LICENSE: &[Layer] = &[
    s("M4.25 6 A3.75 3.75 0 1 0 11.75 6 A3.75 3.75 0 1 0 4.25 6 Z"),
    s("M5.9 9.1 L5 14 L8 12.6 L11 14 L10.1 9.1"),
];

pub(crate) const IMAGE: &[Layer] = &[
    s(
        "M2.75 2.75 H13.25 A1 1 0 0 1 14.25 3.75 V12.25 A1 1 0 0 1 13.25 13.25 H2.75 A1 1 0 0 1 1.75 12.25 V3.75 A1 1 0 0 1 2.75 2.75 Z",
    ),
    s("M2 11.25 L5.5 7.75 L8.5 10.75 L10.25 9 L14 12.75"),
    f("M9.4 5.6 A1.1 1.1 0 1 0 11.6 5.6 A1.1 1.1 0 1 0 9.4 5.6 Z"),
];

pub(crate) const FILES: &[Layer] = &[s(
    "M5.25 1.75 H9.75 L13.25 5.25 V11.25 A1 1 0 0 1 12.25 12.25 H5.25 A1 1 0 0 1 4.25 11.25 V2.75 A1 1 0 0 1 5.25 1.75 Z M9.75 1.75 V5.25 H13.25 M2.25 4.75 V13.25 A1 1 0 0 0 3.25 14.25 H10.25",
)];
pub(crate) const SEARCH: &[Layer] = &[s(
    "M2.5 7 A4.5 4.5 0 1 0 11.5 7 A4.5 4.5 0 1 0 2.5 7 Z M10.4 10.4 L13.75 13.75",
)];
pub(crate) const WARNING: &[Layer] = &[
    s("M8 2.4 L14.2 13.1 H1.8 Z"),
    s("M8 6.4 V9.2"),
    f("M7.2 11.15 A0.8 0.8 0 1 0 8.8 11.15 A0.8 0.8 0 1 0 7.2 11.15 Z"),
];
pub(crate) const CLOSE: &[Layer] = &[s("M4.75 4.75 L11.25 11.25 M11.25 4.75 L4.75 11.25")];
/// Painel ancorado embaixo (mover a busca para o dock inferior).
pub(crate) const PANEL_BOTTOM: &[Layer] = &[
    s(
        "M3.5 2.5 H12.5 A1.5 1.5 0 0 1 14 4 V12 A1.5 1.5 0 0 1 12.5 13.5 H3.5 A1.5 1.5 0 0 1 2 12 V4 A1.5 1.5 0 0 1 3.5 2.5 Z",
    ),
    f("M2.6 9.4 H13.4 V12 A0.9 0.9 0 0 1 12.5 12.9 H3.5 A0.9 0.9 0 0 1 2.6 12 Z"),
];
/// Painel ancorado à esquerda (mover a busca de volta para a lateral).
pub(crate) const PANEL_LEFT: &[Layer] = &[
    s(
        "M3.5 2.5 H12.5 A1.5 1.5 0 0 1 14 4 V12 A1.5 1.5 0 0 1 12.5 13.5 H3.5 A1.5 1.5 0 0 1 2 12 V4 A1.5 1.5 0 0 1 3.5 2.5 Z",
    ),
    f("M3.5 3.1 H6.4 V12.9 H3.5 A0.9 0.9 0 0 1 2.6 12 V4 A0.9 0.9 0 0 1 3.5 3.1 Z"),
];
/// Moldura arredondada compartilhada por ícones de painel (divisão, terminal).
const FRAME: &str = "M3.5 2.5 H12.5 A1.5 1.5 0 0 1 14 4 V12 A1.5 1.5 0 0 1 12.5 13.5 H3.5 A1.5 1.5 0 0 1 2 12 V4 A1.5 1.5 0 0 1 3.5 2.5 Z";
/// Editor dividido à direita.
pub(crate) const SPLIT_RIGHT: &[Layer] = &[s(FRAME), s("M8 2.75 V13.25")];
/// Terminal integrado (prompt `>_`).
pub(crate) const TERMINAL: &[Layer] =
    &[s(FRAME), s("M5 6.25 L7 8.25 L5 10.25"), s("M8.5 10.25 H11")];
/// Novo arquivo (folha com `+`).
pub(crate) const NEW_FILE: &[Layer] = &[
    s("M8.25 14.25 H4.25 A1 1 0 0 1 3.25 13.25 V2.75 A1 1 0 0 1 4.25 1.75 H9.25 L12.75 5.25 V8.25"),
    s("M9.25 1.75 V5.25 H12.75"),
    s("M12 10.25 V14.75 M9.75 12.5 H14.25"),
];
/// Nova pasta (pasta com `+`).
pub(crate) const NEW_FOLDER: &[Layer] = &[
    s(
        "M8 13 H2.75 A1 1 0 0 1 1.75 12 V4.25 A1 1 0 0 1 2.75 3.25 H6.25 L7.75 4.75 H13.25 A1 1 0 0 1 14.25 5.75 V8",
    ),
    s("M12 9.75 V14.25 M9.75 12 H14.25"),
];
/// Atualizar (seta circular).
pub(crate) const REFRESH: &[Layer] = &[
    s("M12.9 6 A5.25 5.25 0 1 0 13.25 8.5"),
    s("M13.25 2.75 V6 H10"),
];
/// Recolher todas as pastas.
pub(crate) const COLLAPSE_ALL: &[Layer] = &[
    s("M5.5 2.25 H12.75 A1 1 0 0 1 13.75 3.25 V10.5"),
    s(
        "M3.25 4.75 H10.25 A1 1 0 0 1 11.25 5.75 V12.75 A1 1 0 0 1 10.25 13.75 H3.25 A1 1 0 0 1 2.25 12.75 V5.75 A1 1 0 0 1 3.25 4.75 Z",
    ),
    s("M4.5 9.25 H9"),
];
/// Adicionar (`+`).
pub(crate) const PLUS: &[Layer] = &[s("M8 3.25 V12.75 M3.25 8 H12.75")];
/// Remover (`−`).
pub(crate) const MINUS: &[Layer] = &[s("M3.25 8 H12.75")];
/// Confirmar (`✓`).
pub(crate) const CHECK: &[Layer] = &[s("M3 8.5 L6.5 12 L13 4.5")];
/// Histórico / recentes (relógio com seta).
pub(crate) const HISTORY: &[Layer] = &[
    s("M2.75 8 A5.25 5.25 0 1 0 4.3 4.3"),
    s("M2.25 2.5 V5.25 H5"),
    s("M8 5.25 V8.25 L10 9.75"),
];
pub(crate) const DIRTY_DOT: &[Layer] = &[f(
    "M4.75 8 A3.25 3.25 0 1 0 11.25 8 A3.25 3.25 0 1 0 4.75 8 Z",
)];

/// Caixa de visualização `(x, y, w, h)` da marca (mesma grade de `packaging/icons/koda.svg`).
pub(crate) const BRAND_VIEWBOX: (f32, f32, f32, f32) = (0.0, 0.0, 64.0, 64.0);

/// Marca do Koda: um `K` formado pelo cursor de texto (`|`) e pelo sinal de código (`<`).
///
/// O bloco leva o próprio fundo, então o contraste não depende do tema. Haste e topo caem em
/// múltiplos de 4 unidades, isto é, em pixels inteiros a 16 px.
pub(crate) const BRAND: &[Layer] = &[
    c(
        "M0 15 Q0 0 15 0 L49 0 Q64 0 64 15 L64 49 Q64 64 49 64 L15 64 Q0 64 0 49 Z",
        0xA3E76D,
    ),
    c(
        "M12 13.2 Q12 12 13.2 12 L18.8 12 Q20 12 20 13.2 L20 50.8 Q20 52 18.8 52 L13.2 52 Q12 52 12 50.8 Z",
        0x111317,
    ),
    c(
        "M24.85 32.85 Q24 32 24.85 31.15 L43.15 12.85 Q44 12 45.2 12 L53.8 12 Q55 12 54.15 12.85 L35.85 31.15 Q35 32 35.85 32.85 L54.15 51.15 Q55 52 53.8 52 L45.2 52 Q44 52 43.15 51.15 Z",
        0x111317,
    ),
];

/// Primeiro quadro da entrada da marca, antes de desenhar o sinal de código.
pub(crate) const BRAND_CURSOR: &[Layer] = &[BRAND[0], BRAND[1]];

// --- Ícones de menu (mesma grade 16×16, traço único) ---

/// Disquete.
pub(crate) const SAVE: &[Layer] = &[
    s(
        "M3.25 2.25 H10.75 L13.75 5.25 V12.75 A1 1 0 0 1 12.75 13.75 H3.25 A1 1 0 0 1 2.25 12.75 V3.25 A1 1 0 0 1 3.25 2.25 Z",
    ),
    s("M5.25 2.5 V5.75 H10 V2.5"),
    s("M4.75 13.5 V9.25 H11.25 V13.5"),
];
/// Dois disquetes empilhados.
pub(crate) const SAVE_ALL: &[Layer] = &[
    s(
        "M5.25 1.75 H11 L14.25 5 V10.25 A1 1 0 0 1 13.25 11.25 H5.25 A1 1 0 0 1 4.25 10.25 V2.75 A1 1 0 0 1 5.25 1.75 Z",
    ),
    s("M6.75 2 V4.5 H10.5 V2"),
    s("M1.75 5 V13.25 A1 1 0 0 0 2.75 14.25 H10.5"),
];
/// Seta curva para a esquerda.
pub(crate) const UNDO: &[Layer] = &[
    s("M3.25 6.5 H10 A3.5 3.5 0 0 1 10 13.5 H6"),
    s("M6 3.5 L3 6.5 L6 9.5"),
];
/// Seta curva para a direita.
pub(crate) const REDO: &[Layer] = &[
    s("M12.75 6.5 H6 A3.5 3.5 0 0 0 6 13.5 H10"),
    s("M10 3.5 L13 6.5 L10 9.5"),
];
/// Tesoura.
pub(crate) const CUT: &[Layer] = &[
    s("M2.5 11.75 A2 2 0 1 0 6.5 11.75 A2 2 0 1 0 2.5 11.75 Z"),
    s("M9.5 11.75 A2 2 0 1 0 13.5 11.75 A2 2 0 1 0 9.5 11.75 Z"),
    s("M5.9 10.3 L11.5 2.25 M10.1 10.3 L4.5 2.25"),
];
/// Duas folhas sobrepostas.
pub(crate) const COPY: &[Layer] = &[
    s(
        "M6.25 5.25 H12.75 A1 1 0 0 1 13.75 6.25 V12.75 A1 1 0 0 1 12.75 13.75 H6.25 A1 1 0 0 1 5.25 12.75 V6.25 A1 1 0 0 1 6.25 5.25 Z",
    ),
    s(
        "M10.75 2.75 V3.25 M10.75 2.75 A0.5 0.5 0 0 0 10.25 2.25 H3.25 A1 1 0 0 0 2.25 3.25 V10.25 A0.5 0.5 0 0 0 2.75 10.75",
    ),
];
/// Prancheta.
pub(crate) const PASTE: &[Layer] = &[
    s(
        "M5.25 3.25 H3.75 A1 1 0 0 0 2.75 4.25 V13.25 A1 1 0 0 0 3.75 14.25 H12.25 A1 1 0 0 0 13.25 13.25 V4.25 A1 1 0 0 0 12.25 3.25 H10.75",
    ),
    s(
        "M6 1.75 H10 A0.75 0.75 0 0 1 10.75 2.5 V4 A0.75 0.75 0 0 1 10 4.75 H6 A0.75 0.75 0 0 1 5.25 4 V2.5 A0.75 0.75 0 0 1 6 1.75 Z",
    ),
];
/// Duas setas opostas (substituir).
pub(crate) const REPLACE: &[Layer] = &[
    s("M2.75 5.25 H12.5 M10 2.75 L12.5 5.25 L10 7.75"),
    s("M13.25 10.75 H3.5 M6 8.25 L3.5 10.75 L6 13.25"),
];
/// Moldura tracejada (selecionar tudo).
pub(crate) const SELECT_ALL: &[Layer] = &[
    s(
        "M2.25 4.5 V2.25 H4.5 M7 2.25 H9 M11.5 2.25 H13.75 V4.5 M13.75 7 V9 M13.75 11.5 V13.75 H11.5 M9 13.75 H7 M4.5 13.75 H2.25 V11.5 M2.25 9 V7",
    ),
    s("M5.5 6 H10.5 M5.5 8 H10.5 M5.5 10 H8.5"),
];
/// Linhas alinhadas (formatar).
pub(crate) const FORMAT: &[Layer] = &[s(
    "M2.5 3.5 H13.5 M5 6.5 H13.5 M5 9.5 H13.5 M2.5 12.5 H13.5",
)];
/// Paleta de comandos (moldura com `>`).
pub(crate) const COMMAND_PALETTE: &[Layer] = &[
    s(FRAME),
    s("M4.75 5.25 H11.25"),
    s("M5.25 8.25 L7 9.75 L5.25 11.25"),
];
/// Editor dividido abaixo.
pub(crate) const SPLIT_DOWN: &[Layer] = &[s(FRAME), s("M2.25 8 H13.75")];
/// Quebra de linha.
pub(crate) const WORD_WRAP: &[Layer] = &[
    s("M2.5 3.5 H13.5 M2.5 12.5 H6"),
    s("M2.5 8 H11.25 A2.25 2.25 0 0 1 11.25 12.5 H8.75"),
    s("M10.25 11 L8.75 12.5 L10.25 14"),
];
/// Sair (porta com seta).
pub(crate) const EXIT: &[Layer] = &[
    s("M9.25 2.25 H3.25 A1 1 0 0 0 2.25 3.25 V12.75 A1 1 0 0 0 3.25 13.75 H9.25"),
    s("M6.25 8 H14 M11.25 5.25 L14 8 L11.25 10.75"),
];
/// Folha com `×`.
pub(crate) const CLOSE_EDITOR: &[Layer] = &[s(FRAME), s("M6 6 L10 10 M10 6 L6 10")];
/// Pasta com `×`.
pub(crate) const FOLDER_CLOSE: &[Layer] = &[
    s(
        "M8 13 H2.75 A1 1 0 0 1 1.75 12 V3.75 A1 1 0 0 1 2.75 2.75 H6 L7.5 4.25 H13.25 A1 1 0 0 1 14.25 5.25 V8",
    ),
    s("M10.5 10 L14 13.5 M14 10 L10.5 13.5"),
];
/// Seta para baixo.
pub(crate) const ARROW_DOWN: &[Layer] = &[s("M8 2.75 V13 M3.75 8.75 L8 13 L12.25 8.75")];
/// Seta para cima.
pub(crate) const ARROW_UP: &[Layer] = &[s("M8 13.25 V3 M3.75 7.25 L8 3 L12.25 7.25")];
/// Reverter (seta circular anti-horária).
pub(crate) const REVERT: &[Layer] = &[s("M3.1 6 A5.25 5.25 0 1 1 2.75 8.5"), s("M2.75 2.75 V6 H6")];
/// Pessoa (autor / blame).
pub(crate) const BLAME: &[Layer] = &[
    s("M5.5 5 A2.5 2.5 0 1 0 10.5 5 A2.5 2.5 0 1 0 5.5 5 Z"),
    s("M2.75 14 A5.25 4.5 0 0 1 13.25 14"),
];
/// Seta para a esquerda (`←`).
pub(crate) const ARROW_LEFT: &[Layer] = &[s("M13.25 8 H3 M7.25 3.75 L3 8 L7.25 12.25")];
/// Seta para a direita (`→`).
pub(crate) const ARROW_RIGHT: &[Layer] = &[s("M2.75 8 H13 M8.75 3.75 L13 8 L8.75 12.25")];
/// Tema claro/escuro (sol/lua minimalista).
pub(crate) const THEME: &[Layer] = &[
    s("M8 5.25 A2.75 2.75 0 1 0 8 10.75 A2.75 2.75 0 1 0 8 5.25 Z"),
    s(
        "M8 1.75 V3 M8 13 V14.25 M1.75 8 H3 M13 8 H14.25 M3.6 3.6 L4.5 4.5 M11.5 11.5 L12.4 12.4 M12.4 3.6 L11.5 4.5 M4.5 11.5 L3.6 12.4",
    ),
];
/// Engrenagem de configurações (`⚙`).
pub(crate) const SETTINGS: &[Layer] = &[
    s(
        "M6.5 3.45 L7 1.75 H9 L9.5 3.45 L10.55 3.85 L11.8 2.65 L13.35 4.2 L12.15 5.45 L12.55 6.5 L14.25 7 V9 L12.55 9.5 L12.15 10.55 L13.35 11.8 L11.8 13.35 L10.55 12.15 L9.5 12.55 L9 14.25 H7 L6.5 12.55 L5.45 12.15 L4.2 13.35 L2.65 11.8 L3.85 10.55 L3.45 9.5 L1.75 9 V7 L3.45 6.5 L3.85 5.45 L2.65 4.2 L4.2 2.65 L5.45 3.85 Z",
    ),
    s("M8 5.65 A2.35 2.35 0 1 0 8 10.35 A2.35 2.35 0 1 0 8 5.65 Z"),
];
/// Escudo de Workspace Trust.
pub(crate) const SHIELD: &[Layer] = &[
    s(
        "M8 1.75 L13.25 3.75 V7.75 C13.25 11 10.9 13.25 8 14.25 C5.1 13.25 2.75 11 2.75 7.75 V3.75 Z",
    ),
    s("M5.75 8 L7.25 9.5 L10.5 6.25"),
];
/// Aba `PROBLEMS` (círculo com exclamação).
pub(crate) const PROBLEMS: &[Layer] = &[
    s("M8 2 A6 6 0 1 0 8 14 A6 6 0 1 0 8 2 Z"),
    s("M8 4.75 V8.5"),
    f("M7.2 10.85 A0.8 0.8 0 1 0 8.8 10.85 A0.8 0.8 0 1 0 7.2 10.85 Z"),
];
/// Aba `OUTPUT` (linhas de log).
pub(crate) const OUTPUT: &[Layer] = &[
    s(FRAME),
    s("M4.75 5.75 H11.25 M4.75 8.25 H11.25 M4.75 10.75 H8.75"),
];
/// Extensões: três blocos encaixados e um solto.
pub(crate) const EXTENSIONS: &[Layer] = &[
    s(
        "M2.25 7.25 V4.25 A1 1 0 0 1 3.25 3.25 H6.75 A1 1 0 0 1 7.75 4.25 V13.75 H3.25 A1 1 0 0 1 2.25 12.75 V7.25 Z M2.25 8.5 H7.75 M7.75 8.5 H12 A1 1 0 0 1 13 9.5 V12.75 A1 1 0 0 1 12 13.75 H7.75",
    ),
    s(
        "M10 2.25 H13 A0.75 0.75 0 0 1 13.75 3 V6 A0.75 0.75 0 0 1 13 6.75 H10 A0.75 0.75 0 0 1 9.25 6 V3 A0.75 0.75 0 0 1 10 2.25 Z",
    ),
];
/// Mais ações (`⋯`).
pub(crate) const MORE: &[Layer] = &[
    f("M3 8 A1.1 1.1 0 1 0 5.2 8 A1.1 1.1 0 1 0 3 8 Z"),
    f("M6.9 8 A1.1 1.1 0 1 0 9.1 8 A1.1 1.1 0 1 0 6.9 8 Z"),
    f("M10.8 8 A1.1 1.1 0 1 0 13 8 A1.1 1.1 0 1 0 10.8 8 Z"),
];
/// Maximizar painel inferior (`^`).
pub(crate) const MAXIMIZE: &[Layer] = &[s("M4 10 L8 6 L12 10")];
/// Restaurar painel inferior (`v`).
pub(crate) const RESTORE: &[Layer] = &[s("M4 6 L8 10 L12 6")];
/// Limpar saída (`OUTPUT`).
pub(crate) const CLEAR_ALL: &[Layer] = &[s("M2.5 4.25 H13.5 M4.5 8 H12.5 M6.5 11.75 H11.5")];
