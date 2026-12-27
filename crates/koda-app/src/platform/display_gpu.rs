//! Identificação barata do fabricante da GPU que atende o monitor primário no Windows.
//!
//! Usa apenas `EnumDisplayDevicesW` (user32, já carregado): nenhuma DLL de driver
//! (`amdxc64`, `d3d12core`, `vulkan-1`) é tocada antes de escolher o backend.

use windows_sys::Win32::Graphics::Gdi::{
    DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, EnumDisplayDevicesW,
};

/// Prefixo PCI da AMD em `DISPLAY_DEVICEW::DeviceID` (`PCI\VEN_1002&DEV_...`).
const AMD_PCI_VENDOR: &str = "VEN_1002";

/// Teto defensivo de adaptadores enumerados (o Windows expõe poucas saídas por GPU).
const MAX_DISPLAY_DEVICES: u32 = 32;

/// Indica se o monitor primário é atendido por uma GPU AMD.
pub(crate) fn primary_display_is_amd() -> bool {
    (0..MAX_DISPLAY_DEVICES)
        .map_while(display_device)
        .find(|dev| dev.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0)
        .is_some_and(|dev| is_amd_device_id(&dev.DeviceID))
}

#[expect(
    unsafe_code,
    reason = "consulta somente leitura ao user32 com struct POD local de tamanho declarado em `cb`"
)]
fn display_device(index: u32) -> Option<DISPLAY_DEVICEW> {
    let mut dev = DISPLAY_DEVICEW {
        cb: core::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: `lpDevice` nulo é aceito para enumerar adaptadores; `dev` é uma struct POD
    // viva e gravável com `cb` igual ao seu tamanho, como exige `EnumDisplayDevicesW`.
    let found = unsafe { EnumDisplayDevicesW(core::ptr::null(), index, &mut dev, 0) };
    (found != 0).then_some(dev)
}

fn is_amd_device_id(raw: &[u16]) -> bool {
    let len = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    String::from_utf16_lossy(&raw[..len])
        .to_ascii_uppercase()
        .contains(AMD_PCI_VENDOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0, 0x41]).collect()
    }

    #[test]
    fn device_id_matches_only_the_amd_pci_vendor() {
        assert!(is_amd_device_id(&wide("PCI\\VEN_1002&DEV_15E7&REV_C1")));
        assert!(is_amd_device_id(&wide("pci\\ven_1002&dev_73bf")));
        assert!(!is_amd_device_id(&wide("PCI\\VEN_10DE&DEV_1002")));
        assert!(!is_amd_device_id(&wide("PCI\\VEN_8086&DEV_46A6")));
        assert!(!is_amd_device_id(&[]));
    }

    #[test]
    fn primary_display_query_never_panics() {
        let _ = primary_display_is_amd();
    }
}
