//! Trait [`SurfaceBackend`], backend headless [`NullBackend`] e implementação GPU [`WgpuBackend`].
//!
//! Encapsula toda a interação com `wgpu 30`:
//! - Inicialização com fallback entre backends primários (`DX12` / `Vulkan` / `Metal`).
//! - `MemoryHints::Manual` com blocos sub-alocados de 4–8 MiB.
//! - `MemoryBudgetThresholds { for_resource_creation: Some(90), for_device_loss: Some(95) }`.
//! - `SurfaceConfiguration` com `desired_maximum_frame_latency: 1`.
//! - Submissão estrita em até **2 draw calls instanciados por frame** (`QuadInstance` + `GlyphInstance`),
//!   com zero texturas MSAA intermediárias.

pub mod software;
pub mod wgpu_backend;

use core::fmt;

use koda_core::Rgba8;

pub use crate::primitives::{GlyphAtlasKind, GlyphInstance, QuadInstance};
pub use software::SoftwareCanvas;
pub use wgpu_backend::WgpuBackend;

/// Preferência explícita de backend GPU para [`WgpuBackend::new_with_preference`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuBackendPreference {
    /// Seleção automática nativa da plataforma (`DX12` no Windows, `Metal` no macOS, `Vulkan` no Linux).
    #[default]
    Auto,
    /// Força DirectX 12 (`wgpu::Backends::DX12`).
    Dx12,
    /// Força Vulkan (`wgpu::Backends::VULKAN`; no Windows requer feature `wgpu-vulkan`).
    Vulkan,
}

/// Resumo de sub-alocações do alocador GPU (`gpu-allocator`) reportado pelo `wgpu`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuAllocatorSummary {
    /// Bytes efetivamente ocupados por buffers e texturas ativos.
    pub allocated_bytes: u64,
    /// Bytes totais reservados em blocos pelo alocador GPU.
    pub reserved_bytes: u64,
    /// Quantidade de alocações ativas.
    pub allocation_count: usize,
    /// Quantidade de blocos de memória GPU reservados.
    pub block_count: usize,
}

/// Identifica qual textura de atlas GPU recebe um [`AtlasPatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AtlasTarget {
    /// Atlas monocromático `R8Unorm` (também armazena máscaras subpixel LCD 3x largas).
    Mono,
    /// Atlas policromático `Rgba8UnormSrgb` (alocado sob demanda para emojis `COLRv0`/`COLRv1`).
    Color,
}

/// Atualização retangular (ou realocação com preservação de conteúdo) de um atlas na GPU.
#[derive(Debug, Clone, Copy)]
pub struct AtlasPatch<'a> {
    /// Textura alvo (`Mono` ou `Color`).
    pub target: AtlasTarget,
    /// Dimensão total atual do atlas `(width, height)` em texels.
    ///
    /// Caso seja maior do que a textura alocada na GPU, o backend realoca a textura
    /// preservando o quadrante anterior via cópia GPU→GPU antes de gravar `data`.
    pub atlas_size: (u32, u32),
    /// Origem destino `(x, y)` em texels.
    pub origin: (u32, u32),
    /// Dimensões `(width, height)` do retângulo em texels.
    pub size: (u32, u32),
    /// Bytes compactos (`width * height` para `Mono`, `width * height * 4` para `Color`).
    pub data: &'a [u8],
}

/// Erros retornados pela fronteira [`SurfaceBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    /// Falha ao criar a superfície nativa para a janela.
    CreateSurface(String),
    /// Nenhum adaptador GPU compatível encontrado nos backends primários.
    NoAdapter,
    /// Falha ao requisitar dispositivo lógico e fila da GPU.
    RequestDevice(String),
    /// Superfície incompatível com o adaptador selecionado.
    IncompatibleSurface,
    /// A textura da swapchain ficou desatualizada ou perdida (superfície reconfigurada).
    SurfaceLost,
    /// Timeout ao adquirir o próximo frame da swapchain.
    SurfaceTimeout,
    /// Pressão de memória / falta de VRAM reportada pela GPU.
    OutOfMemory,
    /// Patch de atlas com dimensões ou tamanho de buffer inválidos.
    InvalidAtlasPatch(&'static str),
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateSurface(msg) => write!(f, "failed to create GPU surface: {msg}"),
            Self::NoAdapter => write!(f, "no compatible primary GPU adapter found"),
            Self::RequestDevice(msg) => write!(f, "failed to request GPU device: {msg}"),
            Self::IncompatibleSurface => {
                write!(f, "GPU surface has no supported formats or present modes")
            }
            Self::SurfaceLost => write!(f, "GPU swapchain surface was lost or outdated"),
            Self::SurfaceTimeout => write!(f, "timed out acquiring next swapchain frame"),
            Self::OutOfMemory => write!(f, "GPU reported out-of-memory error"),
            Self::InvalidAtlasPatch(msg) => write!(f, "invalid glyph atlas patch: {msg}"),
        }
    }
}

impl std::error::Error for RenderError {}

/// Fronteira abstrata de apresentação GPU.
///
/// Isola toda a lógica de `wgpu` da construção de cena e do sistema tipográfico,
/// permitindo testes determinísticos em CI headless via [`NullBackend`].
pub trait SurfaceBackend {
    /// Atualiza as dimensões físicas da superfície e o fator de escala (HiDPI).
    fn resize(&mut self, width: u32, height: u32, scale_factor: f32) -> Result<(), RenderError>;

    /// Envia uma região retangular de texels (e redimensiona a textura GPU quando necessário).
    fn upload_atlas_patch(&mut self, patch: AtlasPatch<'_>) -> Result<(), RenderError>;

    /// Renderiza um frame completo em no máximo 2 draw calls instanciados (`quads` e `glyphs`).
    fn render_frame(
        &mut self,
        clear_color: Rgba8,
        quads: &[QuadInstance],
        glyphs: &[GlyphInstance],
    ) -> Result<(), RenderError>;

    /// Indica se o backend suporta subpixel LCD via `DUAL_SOURCE_BLENDING` na escala atual (`1.0`).
    fn supports_subpixel_lcd(&self) -> bool {
        false
    }

    /// Retorna o fator de escala de exibição atual.
    fn scale_factor(&self) -> f32 {
        1.0
    }
}

/// Registro de um upload de patch observado pelo [`NullBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedAtlasPatch {
    /// Textura alvo.
    pub target: AtlasTarget,
    /// Dimensão total do atlas informada no patch.
    pub atlas_size: (u32, u32),
    /// Origem `(x, y)` em texels.
    pub origin: (u32, u32),
    /// Dimensão `(width, height)` em texels.
    pub size: (u32, u32),
    /// Quantidade de bytes enviados.
    pub byte_len: usize,
}

/// Backend nulo em memória para testes determinísticos sem GPU nem janela.
#[derive(Debug, Clone)]
pub struct NullBackend {
    /// Largura atual configurada.
    pub width: u32,
    /// Altura atual configurada.
    pub height: u32,
    /// Fator de escala configurado.
    pub scale_factor: f32,
    /// Simula suporte a `DUAL_SOURCE_BLENDING` para testes de subpixel LCD.
    pub dual_source_supported: bool,
    /// Histórico de patches enviados ao atlas.
    pub uploaded_patches: Vec<RecordedAtlasPatch>,
    /// Total de frames renderizados.
    pub frame_count: u64,
    /// Última cor de limpeza submetida.
    pub last_clear_color: Rgba8,
    /// Último lote de quads submetido (Draw Call 1).
    pub last_quads: Vec<QuadInstance>,
    /// Último lote de glifos submetido (Draw Call 2).
    pub last_glyphs: Vec<GlyphInstance>,
}

impl Default for NullBackend {
    fn default() -> Self {
        Self::new(800, 600, 1.0)
    }
}

impl NullBackend {
    /// Cria um [`NullBackend`] com dimensões e fator de escala iniciais.
    pub fn new(width: u32, height: u32, scale_factor: f32) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
            scale_factor: if scale_factor.is_finite() && scale_factor > 0.0 {
                scale_factor
            } else {
                1.0
            },
            dual_source_supported: false,
            uploaded_patches: Vec::new(),
            frame_count: 0,
            last_clear_color: Rgba8::TRANSPARENT,
            last_quads: Vec::new(),
            last_glyphs: Vec::new(),
        }
    }
}

impl SurfaceBackend for NullBackend {
    fn resize(&mut self, width: u32, height: u32, scale_factor: f32) -> Result<(), RenderError> {
        self.width = width.max(1);
        self.height = height.max(1);
        if scale_factor.is_finite() && scale_factor > 0.0 {
            self.scale_factor = scale_factor;
        }
        Ok(())
    }

    fn upload_atlas_patch(&mut self, patch: AtlasPatch<'_>) -> Result<(), RenderError> {
        let bytes_per_texel = match patch.target {
            AtlasTarget::Mono => 1usize,
            AtlasTarget::Color => 4usize,
        };
        let expected = (patch.size.0 as usize)
            .saturating_mul(patch.size.1 as usize)
            .saturating_mul(bytes_per_texel);
        if patch.data.len() != expected {
            return Err(RenderError::InvalidAtlasPatch(
                "patch byte length does not match width * height * bpp",
            ));
        }
        if patch.origin.0.saturating_add(patch.size.0) > patch.atlas_size.0
            || patch.origin.1.saturating_add(patch.size.1) > patch.atlas_size.1
        {
            return Err(RenderError::InvalidAtlasPatch(
                "patch rect exceeds declared atlas_size",
            ));
        }
        self.uploaded_patches.push(RecordedAtlasPatch {
            target: patch.target,
            atlas_size: patch.atlas_size,
            origin: patch.origin,
            size: patch.size,
            byte_len: patch.data.len(),
        });
        Ok(())
    }

    fn render_frame(
        &mut self,
        clear_color: Rgba8,
        quads: &[QuadInstance],
        glyphs: &[GlyphInstance],
    ) -> Result<(), RenderError> {
        self.frame_count = self.frame_count.saturating_add(1);
        self.last_clear_color = clear_color;
        self.last_quads.clear();
        self.last_quads.extend_from_slice(quads);
        self.last_glyphs.clear();
        self.last_glyphs.extend_from_slice(glyphs);
        Ok(())
    }

    fn supports_subpixel_lcd(&self) -> bool {
        self.dual_source_supported && (self.scale_factor - 1.0).abs() < 1e-3
    }

    fn scale_factor(&self) -> f32 {
        self.scale_factor
    }
}
