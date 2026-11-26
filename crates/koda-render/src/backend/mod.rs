//! Trait `SurfaceBackend` e implementação de superfície `wgpu`.
//!
//! Encapsula a inicialização de `wgpu` com `MemoryHints::Manual` (blocos de
//! 4–8 MiB), `desired_maximum_frame_latency: 1`, exclusão de `gles`/`webgpu`
//! no build desktop padrão e submissão estrita em 2 draw calls instanciados.
