//! Virtualização estritamente 2D e projeção de coordenadas visuais.
//!
//! Compõe [`DisplayMap`] (`BufferSnapshot -> InlayMap -> TabMap -> WrapMap -> Viewport2D`)
//! sob o contrato tipográfico injetável [`TextMeasurer`], garantindo
//! complexidade `O(log N + W_viewport)` sem materialização horizontal ilimitada.

pub mod inlay_map;
pub mod measurer;
pub mod tab_map;
pub mod viewport;
pub mod wrap_map;

pub use inlay_map::{
    DEFAULT_INLAY_MAX_BYTES, DEFAULT_INLAY_MAX_LINE_BYTES, InlayMap, SharedInlayLabels,
};
pub use measurer::{MonospaceMeasurer, TextMeasurer};
pub use tab_map::{TabMap, VisualSpan, VisualSpanKind};
pub use viewport::{
    BufferSnapshot, COMPACT_LINE_THRESHOLD_BYTES, DisplayMap, DisplayPoint, MAX_LOCAL_QUERY_BYTES,
    Viewport2D, ViewportMetrics, ViewportSpec, VisualRow, try_next_word_boundary,
    try_prev_word_boundary, try_word_range_at,
};
pub use wrap_map::{
    EXACT_WRAP_MAX_LINE_BYTES, FAST_WRAP_SEGMENT_BYTES, WrapMap, WrapMode, WrapRegime,
};
