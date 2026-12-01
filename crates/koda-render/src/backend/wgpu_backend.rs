//! Implementação `wgpu 30` de [`SurfaceBackend`] com exatamente 2 draw calls instanciados.
//!
//! Invariantes arquiteturais aplicados em construção:
//! - Somente backends nativos desktop (`DX12` / `Vulkan` / `Metal`), com fallback automático.
//! - `MemoryHints::Manual` com blocos sub-alocados de 4–8 MiB.
//! - `MemoryBudgetThresholds { for_resource_creation: Some(90), for_device_loss: Some(95) }`.
//! - `SurfaceConfiguration::desired_maximum_frame_latency = 1`.
//! - Zero texturas MSAA intermediárias (`sample_count = 1`).
//! - Dois buffers instanciados dinâmicos persistentes (crescendo em potências de 2).

use core::fmt;
use core::marker::PhantomData;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use koda_core::Rgba8;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

use crate::primitives::{GlyphInstance, QuadInstance};

use super::{
    AtlasPatch, AtlasTarget, GpuAllocatorSummary, GpuBackendPreference, RenderError, SurfaceBackend,
};

/// Fonte WGSL do passe 1 (retângulos e bordas via SDF analítico).
pub const QUAD_SHADER_WGSL: &str = include_str!("../shaders/quad.wgsl");

/// Fonte WGSL do passe 2 padrão (mono R8Unorm + colorido RGBA8UnormSrgb).
pub const GLYPH_SHADER_WGSL: &str = include_str!("../shaders/glyph.wgsl");

/// Fonte WGSL do passe 2 com `DUAL_SOURCE_BLENDING` (subpixel LCD 1x + mono + colorido).
pub const GLYPH_SUBPIXEL_SHADER_WGSL: &str = include_str!("../shaders/glyph_subpixel.wgsl");

/// Capacidade inicial (em instâncias) do buffer dinâmico de quads.
const INITIAL_QUAD_CAPACITY: usize = 256;

/// Capacidade inicial (em instâncias) do buffer dinâmico de glifos.
const INITIAL_GLYPH_CAPACITY: usize = 1024;

/// Dimensão inicial do atlas monocromático na GPU (`512x512`).
const INITIAL_MONO_ATLAS_DIM: u32 = 512;

/// Teto enxuto de descritores CBV/SRV/UAV no heap *shader-visible* (ex.: DX12).
///
/// `wgpu::Limits::downlevel_defaults()` usa `1_000_000` por padrão, levando o
/// `wgpu-hal` DX12 a alocar ~32–64 MiB de GPU Dedicated para um heap onde o
/// `koda-render` vincula apenas 3 views (uniform + mono atlas + color atlas).
const MAX_NON_SAMPLER_BINDINGS: u32 = 1_024;

/// Uniforms compartilhados entre Pass 1 e Pass 2 (32 bytes, alinhados a 16 bytes).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, Pod, Zeroable)]
struct FrameUniforms {
    viewport_size: [f32; 2],
    mono_atlas_size: [f32; 2],
    color_atlas_size: [f32; 2],
    /// Bit 0 = `1` quando o swapchain usa formato `*Srgb` (shader converte sRGB -> linear).
    surface_flags: u32,
    _pad: u32,
}

const _: () = assert!(core::mem::size_of::<FrameUniforms>() == 32);

/// Buffer dinâmico persistente na GPU que cresce em potências de 2 e atualiza via `queue.write_buffer`.
struct DynamicInstanceBuffer<T: Pod> {
    label: &'static str,
    buffer: wgpu::Buffer,
    capacity: usize,
    _marker: PhantomData<T>,
}

impl<T: Pod> fmt::Debug for DynamicInstanceBuffer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynamicInstanceBuffer")
            .field("label", &self.label)
            .field("capacity", &self.capacity)
            .finish()
    }
}

impl<T: Pod> DynamicInstanceBuffer<T> {
    fn new(device: &wgpu::Device, label: &'static str, initial_capacity: usize) -> Self {
        let capacity = initial_capacity.max(1).next_power_of_two();
        let buffer = Self::allocate(device, label, capacity);
        Self {
            label,
            buffer,
            capacity,
            _marker: PhantomData,
        }
    }

    fn allocate(device: &wgpu::Device, label: &'static str, capacity: usize) -> wgpu::Buffer {
        let byte_size = (capacity * core::mem::size_of::<T>()) as u64;
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: byte_size,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, data: &[T]) {
        if data.is_empty() {
            return;
        }
        if data.len() > self.capacity {
            self.capacity = data.len().next_power_of_two();
            self.buffer = Self::allocate(device, self.label, self.capacity);
        }
        queue.write_buffer(&self.buffer, 0, bytemuck::cast_slice(data));
    }

    #[inline]
    fn buffer(&self) -> &wgpu::Buffer {
        &self.buffer
    }
}

/// Textura 2D de atlas gerenciada pela GPU com metadados de tamanho e formato.
struct GpuAtlasTexture {
    label: &'static str,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    format: wgpu::TextureFormat,
    size: (u32, u32),
    bytes_per_texel: u32,
    /// Indica se a textura colorida ainda é o placeholder 1×1 (sem VRAM alocada para 512×512).
    is_placeholder: bool,
}

impl fmt::Debug for GpuAtlasTexture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpuAtlasTexture")
            .field("label", &self.label)
            .field("format", &self.format)
            .field("size", &self.size)
            .field("is_placeholder", &self.is_placeholder)
            .finish()
    }
}

impl GpuAtlasTexture {
    fn create(
        device: &wgpu::Device,
        label: &'static str,
        format: wgpu::TextureFormat,
        size: (u32, u32),
        bytes_per_texel: u32,
        is_placeholder: bool,
    ) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: size.0.max(1),
                height: size.1.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            label,
            texture,
            view,
            format,
            size: (size.0.max(1), size.1.max(1)),
            bytes_per_texel,
            is_placeholder,
        }
    }

    /// Redimensiona a textura GPU preservando os texels anteriores via `copy_texture_to_texture`.
    /// Retorna `true` se a textura foi recriada (exigindo reconstrução do bind group).
    fn ensure_size(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        required: (u32, u32),
    ) -> bool {
        let req_w = required.0.max(1);
        let req_h = required.1.max(1);
        if !self.is_placeholder && req_w <= self.size.0 && req_h <= self.size.1 {
            return false;
        }
        let new_w = if self.is_placeholder {
            req_w
        } else {
            self.size.0.max(req_w)
        };
        let new_h = if self.is_placeholder {
            req_h
        } else {
            self.size.1.max(req_h)
        };

        let next = Self::create(
            device,
            self.label,
            self.format,
            (new_w, new_h),
            self.bytes_per_texel,
            false,
        );

        if !self.is_placeholder {
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("koda-atlas-grow-copy"),
            });
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &next.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: self.size.0,
                    height: self.size.1,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit(core::iter::once(encoder.finish()));
        }

        *self = next;
        true
    }

    fn write_patch(
        &self,
        queue: &wgpu::Queue,
        origin: (u32, u32),
        size: (u32, u32),
        data: &[u8],
    ) {
        if size.0 == 0 || size.1 == 0 || data.is_empty() {
            return;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: origin.0,
                    y: origin.1,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size.0 * self.bytes_per_texel),
                rows_per_image: Some(size.1),
            },
            wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
        );
    }
}

/// Motor de apresentação GPU `wgpu 30` em 2 draw calls instanciados.
pub struct WgpuBackend {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_config: wgpu::SurfaceConfiguration,
    scale_factor: f32,
    dual_source_supported: bool,
    active_backend: wgpu::Backend,

    uniform_buffer: wgpu::Buffer,
    uniform_bind_group_layout: wgpu::BindGroupLayout,
    uniform_bind_group: wgpu::BindGroup,

    atlas_bind_group_layout: wgpu::BindGroupLayout,
    atlas_sampler: wgpu::Sampler,
    mono_atlas: GpuAtlasTexture,
    color_atlas: GpuAtlasTexture,
    atlas_bind_group: wgpu::BindGroup,

    quad_pipeline: wgpu::RenderPipeline,
    glyph_pipeline: wgpu::RenderPipeline,
    glyph_subpixel_pipeline: Option<wgpu::RenderPipeline>,

    quad_buffer: DynamicInstanceBuffer<QuadInstance>,
    glyph_buffer: DynamicInstanceBuffer<GlyphInstance>,
}

impl fmt::Debug for WgpuBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WgpuBackend")
            .field("active_backend", &self.active_backend)
            .field("width", &self.surface_config.width)
            .field("height", &self.surface_config.height)
            .field("format", &self.surface_config.format)
            .field("scale_factor", &self.scale_factor)
            .field("dual_source_supported", &self.dual_source_supported)
            .field("mono_atlas", &self.mono_atlas)
            .field("color_atlas", &self.color_atlas)
            .field("quad_buffer", &self.quad_buffer)
            .field("glyph_buffer", &self.glyph_buffer)
            .finish()
    }
}

/// Classificação compacta do backend nativo ativo em [`WgpuBackend`] sem expor tipos `wgpu`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WgpuBackendKind {
    /// DirectX 12 (Windows).
    Dx12,
    /// Vulkan (Linux / Windows opt-in).
    Vulkan,
    /// Metal (macOS).
    Metal,
    /// Outro backend reportado pelo `wgpu`.
    Other,
}

impl WgpuBackend {
    /// Inicializa o [`WgpuBackend`] para qualquer janela compatível com
    /// `raw-window-handle` (`HasWindowHandle + HasDisplayHandle`), utilizando
    /// o backend GPU nativo da plataforma (`DX12` / `Metal` / `Vulkan`).
    pub fn new<W>(
        window: Arc<W>,
        width: u32,
        height: u32,
        scale_factor: f32,
    ) -> Result<Self, RenderError>
    where
        W: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static,
    {
        Self::new_with_preference(
            window,
            width,
            height,
            scale_factor,
            GpuBackendPreference::Auto,
        )
    }

    /// Inicializa o [`WgpuBackend`] respeitando a [`GpuBackendPreference`] solicitada.
    pub fn new_with_preference<W>(
        window: Arc<W>,
        width: u32,
        height: u32,
        scale_factor: f32,
        preference: GpuBackendPreference,
    ) -> Result<Self, RenderError>
    where
        W: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static,
    {
        let mut last_err = RenderError::NoAdapter;

        for &backends in backends_for_preference(preference) {
            match Self::try_init_with_backend(
                Arc::clone(&window),
                width,
                height,
                scale_factor,
                backends,
            ) {
                Ok(backend) => return Ok(backend),
                Err(err) => {
                    last_err = err;
                }
            }
        }

        Err(last_err)
    }

    /// Retorna o backend nativo selecionado (`Dx12`, `Vulkan` ou `Metal`).
    #[inline]
    pub const fn active_backend(&self) -> wgpu::Backend {
        self.active_backend
    }

    /// Retorna a classificação compacta do backend nativo ativo sem acoplar o chamador a `wgpu`.
    #[inline]
    pub const fn active_backend_kind(&self) -> WgpuBackendKind {
        match self.active_backend {
            wgpu::Backend::Dx12 => WgpuBackendKind::Dx12,
            wgpu::Backend::Vulkan => WgpuBackendKind::Vulkan,
            wgpu::Backend::Metal => WgpuBackendKind::Metal,
            _ => WgpuBackendKind::Other,
        }
    }

    /// Retorna o formato atual da swapchain configurada.
    #[inline]
    pub const fn surface_format(&self) -> wgpu::TextureFormat {
        self.surface_config.format
    }

    /// Consulta o relatório do sub-alocador GPU (`gpu-allocator`) quando suportado pelo backend.
    pub fn allocator_report(&self) -> Option<GpuAllocatorSummary> {
        let report = self.device.generate_allocator_report()?;
        Some(GpuAllocatorSummary {
            allocated_bytes: report.total_allocated_bytes,
            reserved_bytes: report.total_reserved_bytes,
            allocation_count: report.allocations.len(),
            block_count: report.blocks.len(),
        })
    }

    fn try_init_with_backend<W>(
        window: Arc<W>,
        width: u32,
        height: u32,
        scale_factor: f32,
        backends: wgpu::Backends,
    ) -> Result<Self, RenderError>
    where
        W: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static,
    {
        let mut instance_desc = wgpu::InstanceDescriptor::new_without_display_handle();
        instance_desc.backends = backends;
        instance_desc.memory_budget_thresholds = wgpu::MemoryBudgetThresholds {
            for_resource_creation: Some(90),
            for_device_loss: Some(95),
        };
        let instance = wgpu::Instance::new(instance_desc);

        let surface = instance
            .create_surface(window)
            .map_err(|e| RenderError::CreateSurface(e.to_string()))?;

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: false,
            compatible_surface: Some(&surface),
            apply_limit_buckets: false,
        }))
        .map_err(|_| RenderError::NoAdapter)?;

        let active_backend = adapter.get_info().backend;
        let dual_source_supported = adapter
            .features()
            .contains(wgpu::Features::DUAL_SOURCE_BLENDING);
        let required_features = if dual_source_supported {
            wgpu::Features::DUAL_SOURCE_BLENDING
        } else {
            wgpu::Features::empty()
        };

        let mut required_limits =
            wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits());
        required_limits.max_non_sampler_bindings = required_limits
            .max_non_sampler_bindings
            .min(MAX_NON_SAMPLER_BINDINGS);

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("koda-render-device"),
            required_features,
            required_limits,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::Manual {
                suballocated_device_memory_block_size: (4 * 1024 * 1024)..(8 * 1024 * 1024),
            },
            trace: wgpu::Trace::Off,
        }))
        .map_err(|e| RenderError::RequestDevice(e.to_string()))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .or_else(|| caps.formats.first().copied())
            .ok_or(RenderError::IncompatibleSurface)?;

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            wgpu::PresentMode::Fifo
        } else {
            caps.present_modes
                .first()
                .copied()
                .ok_or(RenderError::IncompatibleSurface)?
        };

        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Opaque);

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode,
            desired_maximum_frame_latency: 1,
            alpha_mode,
            view_formats: Vec::new(),
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &surface_config);

        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("koda-frame-uniforms"),
            size: core::mem::size_of::<FrameUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let uniform_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("koda-uniform-bgl"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(
                            core::mem::size_of::<FrameUniforms>() as u64,
                        ),
                    },
                    count: None,
                }],
            });

        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("koda-uniform-bg"),
            layout: &uniform_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        let atlas_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("koda-atlas-bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let atlas_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("koda-atlas-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let mono_atlas = GpuAtlasTexture::create(
            &device,
            "koda-mono-atlas",
            wgpu::TextureFormat::R8Unorm,
            (INITIAL_MONO_ATLAS_DIM, INITIAL_MONO_ATLAS_DIM),
            1,
            false,
        );
        // Atlas colorido inicia como placeholder 1x1 (4 bytes) até o primeiro emoji colorido.
        let color_atlas = GpuAtlasTexture::create(
            &device,
            "koda-color-atlas",
            wgpu::TextureFormat::Rgba8UnormSrgb,
            (1, 1),
            4,
            true,
        );
        let atlas_bind_group = Self::create_atlas_bind_group(
            &device,
            &atlas_bind_group_layout,
            &mono_atlas.view,
            &color_atlas.view,
            &atlas_sampler,
        );

        let valid_scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };

        let quad_pipeline = create_quad_pipeline(&device, format, &uniform_bind_group_layout);
        let glyph_pipeline = create_glyph_pipeline(
            &device,
            format,
            &uniform_bind_group_layout,
            &atlas_bind_group_layout,
        );
        // Compila o 3º shader (subpixel LCD dual-source) somente se a escala inicial for 1.0x;
        // em monitores HiDPI (> 1x), evita compilação FXC/SPIR-V e PSO desnecessários no startup.
        let glyph_subpixel_pipeline = (dual_source_supported && (valid_scale - 1.0).abs() < 1e-3)
            .then(|| {
                create_glyph_subpixel_pipeline(
                    &device,
                    format,
                    &uniform_bind_group_layout,
                    &atlas_bind_group_layout,
                )
            });

        let quad_buffer = DynamicInstanceBuffer::new(
            &device,
            "koda-quad-instances",
            INITIAL_QUAD_CAPACITY,
        );
        let glyph_buffer = DynamicInstanceBuffer::new(
            &device,
            "koda-glyph-instances",
            INITIAL_GLYPH_CAPACITY,
        );

        Ok(Self {
            surface,
            device,
            queue,
            surface_config,
            scale_factor: valid_scale,
            dual_source_supported,
            active_backend,
            uniform_buffer,
            uniform_bind_group_layout,
            uniform_bind_group,
            atlas_bind_group_layout,
            atlas_sampler,
            mono_atlas,
            color_atlas,
            atlas_bind_group,
            quad_pipeline,
            glyph_pipeline,
            glyph_subpixel_pipeline,
            quad_buffer,
            glyph_buffer,
        })
    }

    fn create_atlas_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        mono_view: &wgpu::TextureView,
        color_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("koda-atlas-bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(mono_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(color_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }

    fn write_frame_uniforms(&self) {
        let uniforms = FrameUniforms {
            viewport_size: [
                self.surface_config.width as f32,
                self.surface_config.height as f32,
            ],
            mono_atlas_size: [self.mono_atlas.size.0 as f32, self.mono_atlas.size.1 as f32],
            color_atlas_size: [
                self.color_atlas.size.0 as f32,
                self.color_atlas.size.1 as f32,
            ],
            surface_flags: u32::from(self.surface_config.format.is_srgb()),
            _pad: 0,
        };
        self.queue
            .write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
    }
}

impl SurfaceBackend for WgpuBackend {
    fn resize(&mut self, width: u32, height: u32, scale_factor: f32) -> Result<(), RenderError> {
        let w = width.max(1);
        let h = height.max(1);
        if scale_factor.is_finite() && scale_factor > 0.0 {
            self.scale_factor = scale_factor;
        }
        if self.surface_config.width != w || self.surface_config.height != h {
            self.surface_config.width = w;
            self.surface_config.height = h;
            self.surface.configure(&self.device, &self.surface_config);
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

        let recreated = match patch.target {
            AtlasTarget::Mono => {
                let r = self
                    .mono_atlas
                    .ensure_size(&self.device, &self.queue, patch.atlas_size);
                self.mono_atlas
                    .write_patch(&self.queue, patch.origin, patch.size, patch.data);
                r
            }
            AtlasTarget::Color => {
                let r = self
                    .color_atlas
                    .ensure_size(&self.device, &self.queue, patch.atlas_size);
                self.color_atlas
                    .write_patch(&self.queue, patch.origin, patch.size, patch.data);
                r
            }
        };

        if recreated {
            self.atlas_bind_group = Self::create_atlas_bind_group(
                &self.device,
                &self.atlas_bind_group_layout,
                &self.mono_atlas.view,
                &self.color_atlas.view,
                &self.atlas_sampler,
            );
        }

        Ok(())
    }

    fn render_frame(
        &mut self,
        clear_color: Rgba8,
        quads: &[QuadInstance],
        glyphs: &[GlyphInstance],
    ) -> Result<(), RenderError> {
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.surface_config);
                return Err(RenderError::SurfaceLost);
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Err(RenderError::SurfaceTimeout);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(RenderError::IncompatibleSurface);
            }
        };

        self.write_frame_uniforms();
        self.quad_buffer.upload(&self.device, &self.queue, quads);
        self.glyph_buffer.upload(&self.device, &self.queue, glyphs);

        let use_subpixel = !glyphs.is_empty() && self.supports_subpixel_lcd();
        if use_subpixel && self.glyph_subpixel_pipeline.is_none() {
            self.glyph_subpixel_pipeline = Some(create_glyph_subpixel_pipeline(
                &self.device,
                self.surface_config.format,
                &self.uniform_bind_group_layout,
                &self.atlas_bind_group_layout,
            ));
        }

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let clear = rgba8_to_wgpu_clear(clear_color, self.surface_config.format.is_srgb());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("koda-frame-encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("koda-2dc-render-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            // Draw Call 1: Quads instanciados com SDF analítico (cantos arredondados e bordas).
            if !quads.is_empty() {
                pass.set_pipeline(&self.quad_pipeline);
                pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                pass.set_vertex_buffer(0, self.quad_buffer.buffer().slice(..));
                pass.draw(0..6, 0..quads.len() as u32);
            }

            // Draw Call 2: Glifos instanciados (mono, subpixel LCD 1x ou colorido COLRv0/COLRv1).
            if !glyphs.is_empty() {
                let pipeline = match (&self.glyph_subpixel_pipeline, use_subpixel) {
                    (Some(sub), true) => sub,
                    _ => &self.glyph_pipeline,
                };
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                pass.set_bind_group(1, &self.atlas_bind_group, &[]);
                pass.set_vertex_buffer(0, self.glyph_buffer.buffer().slice(..));
                pass.draw(0..6, 0..glyphs.len() as u32);
            }
        }

        self.queue.submit(core::iter::once(encoder.finish()));
        self.queue.present(frame);
        Ok(())
    }

    fn supports_subpixel_lcd(&self) -> bool {
        self.dual_source_supported && (self.scale_factor - 1.0).abs() < 1e-3
    }

    fn scale_factor(&self) -> f32 {
        self.scale_factor
    }
}

/// Seleciona a lista de backends a tentar conforme [`GpuBackendPreference`].
fn backends_for_preference(preference: GpuBackendPreference) -> &'static [wgpu::Backends] {
    match preference {
        GpuBackendPreference::Auto => preferred_primary_backends(),
        GpuBackendPreference::Dx12 => &[wgpu::Backends::DX12],
        GpuBackendPreference::Vulkan => &[wgpu::Backends::VULKAN],
    }
}

/// Ordem de preferência de backends primários por plataforma com fallback automático.
fn preferred_primary_backends() -> &'static [wgpu::Backends] {
    #[cfg(all(target_os = "windows", feature = "wgpu-vulkan"))]
    {
        &[wgpu::Backends::DX12, wgpu::Backends::VULKAN]
    }
    #[cfg(all(target_os = "windows", not(feature = "wgpu-vulkan")))]
    {
        &[wgpu::Backends::DX12]
    }
    #[cfg(target_vendor = "apple")]
    {
        &[wgpu::Backends::METAL]
    }
    #[cfg(not(any(target_os = "windows", target_vendor = "apple")))]
    {
        &[wgpu::Backends::VULKAN]
    }
}

fn rgba8_to_wgpu_clear(color: Rgba8, surface_is_srgb: bool) -> wgpu::Color {
    let conv = |c: u8| -> f64 {
        let s = f64::from(c) / 255.0;
        if surface_is_srgb {
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        } else {
            s
        }
    };
    wgpu::Color {
        r: conv(color.r),
        g: conv(color.g),
        b: conv(color.b),
        a: f64::from(color.a) / 255.0,
    }
}

fn quad_instance_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: &[wgpu::VertexAttribute] = &[
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 16,
            shader_location: 1,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 20,
            shader_location: 2,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32,
            offset: 24,
            shader_location: 3,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 28,
            shader_location: 4,
        },
    ];
    wgpu::VertexBufferLayout {
        array_stride: core::mem::size_of::<QuadInstance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: ATTRS,
    }
}

fn glyph_instance_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: &[wgpu::VertexAttribute] = &[
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32x4,
            offset: 0,
            shader_location: 0,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32x2,
            offset: 16,
            shader_location: 1,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 24,
            shader_location: 2,
        },
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Uint32,
            offset: 28,
            shader_location: 3,
        },
    ];
    wgpu::VertexBufferLayout {
        array_stride: core::mem::size_of::<GlyphInstance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: ATTRS,
    }
}

fn create_quad_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    uniform_bgl: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("koda-quad-shader"),
        source: wgpu::ShaderSource::Wgsl(QUAD_SHADER_WGSL.into()),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("koda-quad-pipeline-layout"),
        bind_group_layouts: &[Some(uniform_bgl)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("koda-quad-pipeline"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(quad_instance_layout())],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn create_glyph_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    uniform_bgl: &wgpu::BindGroupLayout,
    atlas_bgl: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("koda-glyph-shader"),
        source: wgpu::ShaderSource::Wgsl(GLYPH_SHADER_WGSL.into()),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("koda-glyph-pipeline-layout"),
        bind_group_layouts: &[Some(uniform_bgl), Some(atlas_bgl)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("koda-glyph-pipeline"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(glyph_instance_layout())],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn create_glyph_subpixel_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    uniform_bgl: &wgpu::BindGroupLayout,
    atlas_bgl: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("koda-glyph-subpixel-shader"),
        source: wgpu::ShaderSource::Wgsl(GLYPH_SUBPIXEL_SHADER_WGSL.into()),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("koda-glyph-subpixel-pipeline-layout"),
        bind_group_layouts: &[Some(uniform_bgl), Some(atlas_bgl)],
        immediate_size: 0,
    });
    let dual_source_blend = wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrc1,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrc1Alpha,
            operation: wgpu::BlendOperation::Add,
        },
    };
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("koda-glyph-subpixel-pipeline"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(glyph_instance_layout())],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(dual_source_blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}
