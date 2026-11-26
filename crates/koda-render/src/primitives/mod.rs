//! Primitivas compactas de instância GPU (`QuadInstance` e `GlyphInstance`).
//!
//! Ambas as estruturas seguem o contrato estático de compilação de 32 bytes
//! (`#[repr(C)]`, zero padding implícito), com avaliação analítica de cantos
//! arredondados via SDF no fragment shader e zero texturas MSAA intermediárias.
