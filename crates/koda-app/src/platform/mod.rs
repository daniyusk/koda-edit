//! Platform-specific OS integrations for `koda-app` desktop UI.

pub(crate) mod dialog;
#[cfg(all(target_os = "windows", feature = "wgpu-vulkan"))]
pub(crate) mod display_gpu;

/// Lê a preferência nativa no início e ao recuperar foco, nunca durante a renderização.
pub(crate) fn animations_enabled() -> bool {
    let reduced = std::env::var_os("KODA_REDUCED_MOTION").is_some_and(|v| v == "1");
    #[cfg(windows)]
    let system_allows = client_area_animations_enabled();
    #[cfg(not(windows))]
    let system_allows = true;
    !reduced && system_allows
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "consulta somente leitura de preferência visual ao user32"
)]
fn client_area_animations_enabled() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut enabled: windows_sys::core::BOOL = 0;
    // SAFETY: SPI_GETCLIENTAREAANIMATION requer um BOOL gravável e alinhado. A variável
    // local vive até o retorno da chamada síncrona e os dois parâmetros reservados são zero.
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut enabled).cast(), 0)
    };
    ok != 0 && enabled != 0
}
