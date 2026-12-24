//! Platform-specific OS integrations for `koda-app` desktop UI.

pub(crate) mod dialog;
#[cfg(all(target_os = "windows", feature = "wgpu-vulkan"))]
pub(crate) mod display_gpu;
