//! Seleção estática de backend gráfico (`ActiveSurfaceBackend`) e apresentador
//! Win32 GDI (`Win32SoftwareBackend`) sem carregar nenhuma DLL DX12/Vulkan/DXGI.

use std::sync::Arc;

use koda_core::Rgba8;
use koda_render::{
    AtlasPatch, GlyphInstance, GpuAllocatorSummary, GpuBackendPreference, QuadInstance,
    RenderError, SurfaceBackend, WgpuBackend,
};
use winit::window::Window;

/// Escolha de backend gráfico selecionada via CLI `--backend` ou variável `KODA_BACKEND`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RenderBackendChoice {
    /// Padrão nativo da plataforma (`DX12` tunado no Windows, `Metal` no macOS, `Vulkan` no
    /// Linux e em GPUs AMD no Windows).
    #[default]
    Auto,
    /// Força `wgpu` DX12.
    Dx12,
    /// Força `wgpu` Vulkan (no Windows requer a feature `wgpu-vulkan`, ligada por padrão).
    Vulkan,
    /// Renderização 2D pura em CPU (`SoftwareCanvas` + Win32 GDI `StretchDIBits`),
    /// sem carregar DLLs de driver GPU (`amdxc64`, `d3d12core`, `d3dcompiler_47`, `vulkan-1`).
    Software,
}

impl RenderBackendChoice {
    /// Interpreta uma string case-insensitive (`auto`, `dx12`, `vulkan`, `software`/`sw`/`cpu`).
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "dx12" | "d3d12" => Some(Self::Dx12),
            "vulkan" | "vk" => Some(Self::Vulkan),
            "software" | "sw" | "cpu" | "gdi" => Some(Self::Software),
            _ => None,
        }
    }

    /// Lê `KODA_BACKEND` do ambiente quando a flag `--backend` não foi informada.
    pub(crate) fn from_env() -> Self {
        std::env::var("KODA_BACKEND")
            .ok()
            .and_then(|v| Self::parse(&v))
            .unwrap_or(Self::Auto)
    }
}

/// Backend ativo em `KodaApp` via despacho estático por `enum` (proibido `Box<dyn>` no hot-path).
#[cfg_attr(
    target_os = "windows",
    expect(
        clippy::large_enum_variant,
        reason = "existe exatamente 1 instância de ActiveSurfaceBackend por processo; enum estático evita Box<dyn> no hot-path"
    )
)]
#[derive(Debug)]
pub(crate) enum ActiveSurfaceBackend {
    /// Pipeline GPU `wgpu 30` em 2 draw calls instanciados.
    Wgpu(WgpuBackend),
    /// Pipeline 2D puro em software (`SoftwareCanvas` + Win32 `StretchDIBits`).
    #[cfg(target_os = "windows")]
    Software(Win32SoftwareBackend),
}

impl ActiveSurfaceBackend {
    /// Inicializa o backend solicitado sem tocar em DLLs GPU quando `Software` é escolhido.
    pub(crate) fn new(
        choice: RenderBackendChoice,
        window: Arc<Window>,
        width: u32,
        height: u32,
        scale_factor: f32,
    ) -> Result<Self, RenderError> {
        match choice {
            RenderBackendChoice::Auto => Self::new_auto(window, width, height, scale_factor),
            RenderBackendChoice::Dx12 => WgpuBackend::new_with_preference(
                window,
                width,
                height,
                scale_factor,
                GpuBackendPreference::Dx12,
            )
            .map(Self::Wgpu),
            RenderBackendChoice::Vulkan => WgpuBackend::new_with_preference(
                window,
                width,
                height,
                scale_factor,
                GpuBackendPreference::Vulkan,
            )
            .map(Self::Wgpu),
            RenderBackendChoice::Software => {
                #[cfg(target_os = "windows")]
                {
                    Win32SoftwareBackend::new(window, width, height, scale_factor)
                        .map(Self::Software)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    Err(RenderError::CreateSurface(String::from(
                        "backend software GDI disponível apenas no Windows",
                    )))
                }
            }
        }
    }

    /// Escolha automática: `DX12` / `Metal` / `Vulkan` conforme a plataforma, exceto em GPUs
    /// AMD no Windows, onde `Vulkan` é tentado antes do `DX12`. Se nenhum backend GPU
    /// inicializar em hardware antigo no Windows, degrada automaticamente para Software GDI.
    ///
    /// Medido em uma Radeon integrada: após o primeiro frame, uma thread do driver DX12 da AMD
    /// (`amdxc64.dll`) fica em `Sleep(0)` + `WaitForSingleObject(0)` e ocupa um núcleo inteiro
    /// com o editor parado. O mesmo frame em Vulkan deixa a CPU em 0% (emenda do ADR-007).
    fn new_auto(
        window: Arc<Window>,
        width: u32,
        height: u32,
        scale_factor: f32,
    ) -> Result<Self, RenderError> {
        #[cfg(all(target_os = "windows", feature = "wgpu-vulkan"))]
        let (is_amd, vulkan_enabled) = (crate::platform::display_gpu::primary_display_is_amd(), true);
        #[cfg(not(all(target_os = "windows", feature = "wgpu-vulkan")))]
        let (is_amd, vulkan_enabled) = (false, false);

        resolve_auto_order(
            is_amd,
            vulkan_enabled,
            |preference| {
                WgpuBackend::new_with_preference(
                    Arc::clone(&window),
                    width,
                    height,
                    scale_factor,
                    preference,
                )
                .map(Self::Wgpu)
            },
            || {
                #[cfg(target_os = "windows")]
                {
                    eprintln!(
                        "koda: nenhum backend GPU disponível; usando renderizador Software GDI"
                    );
                    Win32SoftwareBackend::new(Arc::clone(&window), width, height, scale_factor)
                        .map(Self::Software)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    Err(RenderError::CreateSurface(String::from(
                        "nenhum backend GPU disponível nesta plataforma",
                    )))
                }
            },
        )
    }

    /// Indica se o backend ativo renderiza em software (CPU), sem aceleração GPU.
    #[expect(
        dead_code,
        reason = "consumido pela política de animações reduzidas na etapa seguinte"
    )]
    #[must_use]
    pub(crate) fn is_software(&self) -> bool {
        match self {
            Self::Wgpu(_) => false,
            #[cfg(target_os = "windows")]
            Self::Software(_) => true,
        }
    }

    /// Nome curto do backend ativo para telemetria local `--metrics`.
    pub(crate) fn backend_label(&self) -> &'static str {
        match self {
            Self::Wgpu(w) => match w.active_backend_kind() {
                koda_render::backend::wgpu_backend::WgpuBackendKind::Dx12 => "Dx12",
                koda_render::backend::wgpu_backend::WgpuBackendKind::Vulkan => "Vulkan",
                koda_render::backend::wgpu_backend::WgpuBackendKind::Metal => "Metal",
                koda_render::backend::wgpu_backend::WgpuBackendKind::Other => "Other",
            },
            #[cfg(target_os = "windows")]
            Self::Software(_) => "Software2D",
        }
    }

    /// Formato de superfície para telemetria local `--metrics`.
    pub(crate) fn surface_format_label(&self) -> String {
        match self {
            Self::Wgpu(w) => format!("{:?}", w.surface_format()),
            #[cfg(target_os = "windows")]
            Self::Software(_) => String::from("Bgra8SrgbCpu"),
        }
    }

    /// Relatório do sub-alocador GPU (`wgpu`), ou `None` no backend software.
    pub(crate) fn allocator_report(&self) -> Option<GpuAllocatorSummary> {
        match self {
            Self::Wgpu(w) => w.allocator_report(),
            #[cfg(target_os = "windows")]
            Self::Software(_) => None,
        }
    }
}

impl SurfaceBackend for ActiveSurfaceBackend {
    fn resize(&mut self, width: u32, height: u32, scale_factor: f32) -> Result<(), RenderError> {
        match self {
            Self::Wgpu(w) => w.resize(width, height, scale_factor),
            #[cfg(target_os = "windows")]
            Self::Software(s) => s.resize(width, height, scale_factor),
        }
    }

    fn upload_atlas_patch(&mut self, patch: AtlasPatch<'_>) -> Result<(), RenderError> {
        match self {
            Self::Wgpu(w) => w.upload_atlas_patch(patch),
            #[cfg(target_os = "windows")]
            Self::Software(s) => s.upload_atlas_patch(patch),
        }
    }

    fn render_frame(
        &mut self,
        clear_color: Rgba8,
        quads: &[QuadInstance],
        glyphs: &[GlyphInstance],
    ) -> Result<(), RenderError> {
        match self {
            Self::Wgpu(w) => w.render_frame(clear_color, quads, glyphs),
            #[cfg(target_os = "windows")]
            Self::Software(s) => s.render_frame(clear_color, quads, glyphs),
        }
    }

    fn supports_subpixel_lcd(&self) -> bool {
        match self {
            Self::Wgpu(w) => w.supports_subpixel_lcd(),
            #[cfg(target_os = "windows")]
            Self::Software(s) => s.supports_subpixel_lcd(),
        }
    }

    fn scale_factor(&self) -> f32 {
        match self {
            Self::Wgpu(w) => w.scale_factor(),
            #[cfg(target_os = "windows")]
            Self::Software(s) => s.scale_factor(),
        }
    }
}

#[cfg(target_os = "windows")]
#[derive(Debug)]
pub(crate) struct Win32SoftwareBackend {
    _window: Arc<Window>,
    hwnd: windows_sys::Win32::Foundation::HWND,
    canvas: koda_render::SoftwareCanvas,
}

#[cfg(target_os = "windows")]
impl Win32SoftwareBackend {
    pub(crate) fn new(
        window: Arc<Window>,
        width: u32,
        height: u32,
        scale_factor: f32,
    ) -> Result<Self, RenderError> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        let handle = window
            .window_handle()
            .map_err(|e| RenderError::CreateSurface(e.to_string()))?;
        let hwnd = match handle.as_raw() {
            RawWindowHandle::Win32(win32) => {
                win32.hwnd.get() as windows_sys::Win32::Foundation::HWND
            }
            _ => {
                return Err(RenderError::CreateSurface(String::from(
                    "handle de janela não é Win32 HWND",
                )));
            }
        };

        Ok(Self {
            _window: window,
            hwnd,
            canvas: koda_render::SoftwareCanvas::new(width, height, scale_factor),
        })
    }
}

#[cfg(target_os = "windows")]
impl SurfaceBackend for Win32SoftwareBackend {
    fn resize(&mut self, width: u32, height: u32, scale_factor: f32) -> Result<(), RenderError> {
        self.canvas.resize(width, height, scale_factor)
    }

    fn upload_atlas_patch(&mut self, patch: AtlasPatch<'_>) -> Result<(), RenderError> {
        self.canvas.upload_atlas_patch(patch)
    }

    fn render_frame(
        &mut self,
        clear_color: Rgba8,
        quads: &[QuadInstance],
        glyphs: &[GlyphInstance],
    ) -> Result<(), RenderError> {
        self.canvas.render_frame(clear_color, quads, glyphs)?;
        let (w, h) = self.canvas.dimensions();
        present_bgra_to_hwnd(self.hwnd, w, h, self.canvas.pixels_bgra())
    }

    fn supports_subpixel_lcd(&self) -> bool {
        self.canvas.supports_subpixel_lcd()
    }

    fn scale_factor(&self) -> f32 {
        self.canvas.scale_factor()
    }
}

#[cfg(target_os = "windows")]
#[expect(
    unsafe_code,
    reason = "apresentação Win32 GDI StretchDIBits sobre framebuffer BGRA32 válido mantido em SoftwareCanvas"
)]
fn present_bgra_to_hwnd(
    hwnd: windows_sys::Win32::Foundation::HWND,
    width: u32,
    height: u32,
    pixels: &[u32],
) -> Result<(), RenderError> {
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, ReleaseDC, SRCCOPY,
        StretchDIBits,
    };

    let expected = (width as usize).saturating_mul(height as usize);
    if pixels.len() < expected || width == 0 || height == 0 {
        return Ok(());
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Altura negativa indica DIB top-down (origem no canto superior esquerdo).
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: (expected * 4) as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [Default::default()],
    };

    // SAFETY: `hwnd` pertence a `self._window` vivo; `pixels` contém ao menos
    // `width * height` elementos `u32` (4 bytes BGRA por pixel) correspondendo a `bmi`.
    unsafe {
        let hdc = GetDC(hwnd);
        if hdc.is_null() {
            return Err(RenderError::SurfaceLost);
        }
        let _ = StretchDIBits(
            hdc,
            0,
            0,
            width as i32,
            height as i32,
            0,
            0,
            width as i32,
            height as i32,
            pixels.as_ptr().cast(),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        ReleaseDC(hwnd, hdc);
    }
    Ok(())
}

/// Sequência determinística de seleção automática de backend gráfico com degradação
/// graciosa para software em hardware antigo sem suporte a DX12/Vulkan.
fn resolve_auto_order<T, FW, FS>(
    is_amd: bool,
    vulkan_enabled: bool,
    mut try_wgpu: FW,
    try_sw: FS,
) -> Result<T, RenderError>
where
    FW: FnMut(GpuBackendPreference) -> Result<T, RenderError>,
    FS: FnOnce() -> Result<T, RenderError>,
{
    let gpu_result = if is_amd && vulkan_enabled {
        try_wgpu(GpuBackendPreference::Vulkan).or_else(|_| try_wgpu(GpuBackendPreference::Dx12))
    } else {
        try_wgpu(GpuBackendPreference::Auto)
    };
    gpu_result.or_else(|gpu_err| try_sw().or(Err(gpu_err)))
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use super::*;

    #[test]
    fn auto_falls_back_to_software_when_all_gpu_backends_fail() {
        let calls = RefCell::new(Vec::new());
        let chosen = resolve_auto_order(
            false,
            false,
            |pref| {
                calls.borrow_mut().push(format!("{pref:?}"));
                Err(RenderError::CreateSurface("no gpu".into()))
            },
            || {
                calls.borrow_mut().push("Software".into());
                Ok("sw")
            },
        );
        assert_eq!(chosen.expect("fallback software"), "sw");
        assert_eq!(*calls.borrow(), vec!["Auto", "Software"]);
    }

    #[test]
    fn auto_amd_tries_vulkan_then_dx12_then_software() {
        let calls = RefCell::new(Vec::new());
        let chosen = resolve_auto_order(
            true,
            true,
            |pref| {
                calls.borrow_mut().push(format!("{pref:?}"));
                Err(RenderError::CreateSurface("no gpu".into()))
            },
            || {
                calls.borrow_mut().push("Software".into());
                Ok("sw")
            },
        );
        assert_eq!(chosen.expect("fallback software"), "sw");
        assert_eq!(*calls.borrow(), vec!["Vulkan", "Dx12", "Software"]);
    }

    #[test]
    fn auto_amd_stops_on_first_working_gpu_backend() {
        let calls = RefCell::new(Vec::new());
        let chosen = resolve_auto_order(
            true,
            true,
            |pref| {
                calls.borrow_mut().push(format!("{pref:?}"));
                if pref == GpuBackendPreference::Dx12 {
                    Ok("dx12")
                } else {
                    Err(RenderError::CreateSurface("no vulkan".into()))
                }
            },
            || {
                calls.borrow_mut().push("Software".into());
                Ok("sw")
            },
        );
        assert_eq!(chosen.expect("dx12 fallback"), "dx12");
        assert_eq!(*calls.borrow(), vec!["Vulkan", "Dx12"]);
    }
}
