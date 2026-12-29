//! Consultas sob demanda. Desconhecido é diferente de zero para a UI.

/// Snapshot de capacidade. Valores de memória em bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hardware {
    /// Paralelismo disponível para este processo.
    pub cpu_threads: usize,
    /// Memória física ainda utilizável.
    pub ram_available: Option<u64>,
    /// Memória física instalada.
    pub ram_total: Option<u64>,
    /// Orçamento local restante da GPU ou memória livre reportada pelo driver.
    pub vram_available: Option<u64>,
    /// Memória dedicada. GPUs com memória unificada usam a RAM do sistema.
    pub vram_total: Option<u64>,
    /// Adaptador selecionado ou origem da medição.
    pub gpu: Option<String>,
}

const GIB: u64 = 1 << 30;

impl Hardware {
    /// Detecta apenas recursos. Não carrega modelo nem inicializa inferência.
    pub fn detect() -> Self {
        let mut hw = Self {
            cpu_threads: std::thread::available_parallelism().map_or(1, usize::from),
            ..Self::default()
        };
        platform(&mut hw);
        hw
    }

    /// Heurística conservadora com folga para KV cache, runtime e editor.
    pub fn recommendation(&self) -> &'static str {
        match self.capacity() {
            None => "Check free memory before loading GGUF",
            Some(n) if n >= 7 * GIB => "7B · Q4_K_M",
            Some(n) if n >= 4 * GIB => "3B · Q4_K_M",
            Some(n) if n >= 2 * GIB => "1.5B · IQ4_XS",
            Some(_) => "Free memory or select a cloud provider",
        }
    }

    pub(crate) fn capacity(&self) -> Option<u64> {
        self.ram_available.max(self.vram_available)
    }
}

#[cfg(windows)]
fn platform(hw: &mut Hardware) {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
        DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIFactory1,
    };
    use windows::core::Interface;
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: ponteiro gravável e tamanho da estrutura inicializados conforme a API.
    if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 {
        hw.ram_available = Some(mem.ullAvailPhys);
        hw.ram_total = Some(mem.ullTotalPhys);
    }
    // SAFETY: a interface COM vem de DXGI e é liberada pelo wrapper no mesmo worker.
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return;
    };
    for index in 0..32 {
        // SAFETY: a fábrica continua viva durante a enumeração. DXGI valida o índice.
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        // SAFETY: o wrapper reserva e inicializa a estrutura de descrição do adaptador.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let total = desc.DedicatedVideoMemory as u64;
        if hw.vram_total.is_some_and(|old| old >= total) {
            continue;
        }
        let name = &desc.Description;
        let n = name.iter().position(|v| *v == 0).unwrap_or(name.len());
        hw.gpu = Some(String::from_utf16_lossy(&name[..n]));
        hw.vram_total = Some(total);
        hw.vram_available = None;
        if let Ok(gpu) = adapter.cast::<IDXGIAdapter3>() {
            let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            // SAFETY: nó zero da GPU e ponteiro gravável para uma estrutura local válida.
            if unsafe { gpu.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) }
                .is_ok()
            {
                // DXGI informa o orçamento do processo, não o uso global de terceiros.
                hw.vram_available = Some(info.Budget.saturating_sub(info.CurrentUsage).min(total));
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn platform(hw: &mut Hardware) {
    use std::fs;

    if let Ok(data) = fs::read_to_string("/proc/meminfo") {
        let field = |key| {
            data.lines()
                .find_map(|l| l.strip_prefix(key))?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        };
        hw.ram_available = field("MemAvailable:");
        hw.ram_total = field("MemTotal:");
    }
    // amdgpu expõe o mesmo pool tanto para Vulkan quanto para ROCm.
    for i in 0..32 {
        let base = format!("/sys/class/drm/card{i}/device");
        let read = |key| {
            fs::read_to_string(format!("{base}/{key}"))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        };
        if let Some(total) = read("mem_info_vram_total")
            && total > hw.vram_total.unwrap_or(0)
        {
            hw.gpu = Some(format!("DRM card{i}"));
            hw.vram_total = Some(total);
            hw.vram_available = read("mem_info_vram_used").map(|used| total.saturating_sub(used));
        }
    }
    if let Ok(output) = std::process::Command::new("/usr/bin/nvidia-smi")
        .args([
            "--query-gpu=memory.total,memory.free",
            "--format=csv,noheader,nounits",
        ])
        .output()
        && output.status.success()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mib = |n: &str| n.trim().parse::<u64>().ok()?.checked_mul(1 << 20);
            if let Some((t, f)) = line.split_once(',')
                && let (Some(total), Some(free)) = (mib(t), mib(f))
                && total > hw.vram_total.unwrap_or(0)
            {
                hw.gpu = Some("NVIDIA".into());
                hw.vram_total = Some(total);
                hw.vram_available = Some(free.min(total));
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn platform(hw: &mut Hardware) {
    let sys = |cmd: &str, args: &[&str]| {
        let out = std::process::Command::new(cmd).args(args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    hw.ram_total = sys("/usr/sbin/sysctl", &["-n", "hw.memsize"]).and_then(|v| v.parse().ok());
    if let Some(stats) = sys("/usr/bin/vm_stat", &[]) {
        let page = stats.lines().next().and_then(|header| {
            header
                .split_whitespace()
                .find_map(|v| v.parse::<u64>().ok())
        });
        let pages = |key| {
            stats
                .lines()
                .find_map(|l| l.strip_prefix(key))?
                .trim()
                .trim_end_matches('.')
                .parse::<u64>()
                .ok()
        };
        if let (Some(size), Some(free), Some(inactive)) =
            (page, pages("Pages free:"), pages("Pages inactive:"))
        {
            hw.ram_available = free.saturating_add(inactive).checked_mul(size);
        }
    }
    if cfg!(target_arch = "aarch64") {
        hw.gpu = Some("Metal · unified memory".into());
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn platform(_: &mut Hardware) {}
