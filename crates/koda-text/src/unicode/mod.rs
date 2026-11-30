//! Kernels SWAR/SIMD sob demanda e cursor de *grapheme clusters*.
//!
//! Provê contagem rápida de quebras de linha, métricas UTF-8/UTF-16 e
//! navegação por limites de grafemas sem materializar linhas inteiras.

pub mod grapheme;
pub mod swar;
pub mod word;

pub use grapheme::{
    next_grapheme_boundary, prev_grapheme_boundary, try_next_grapheme_boundary,
    try_prev_grapheme_boundary,
};
pub use swar::{
    SliceMetrics, count_byte_borrow_free, count_byte_borrow_free_u64, count_utf8_chars,
    count_utf8_chars_u64, count_utf16_surrogates_u64, count_utf16_units, scan_str_metrics,
    scan_utf8_metrics,
};
pub use word::{
    MAX_LOCAL_QUERY_BYTES, try_next_word_boundary, try_prev_word_boundary, try_word_range_at,
};
