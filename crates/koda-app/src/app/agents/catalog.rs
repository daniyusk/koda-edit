//! Model registry, hardware and workspace inventory. Called on a background thread.
use super::*;

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

pub(super) struct Catalog {
    pub(super) registry: Registry,
    pub(super) hw: Hardware,
    pub(super) inventory: Inventory,
    pub(super) cache: PathBuf,
    pub(super) items: Vec<String>,
    pub(super) reachable: Vec<String>,
    pub(super) message: String,
}

fn probe_loopback(base_url: &str) -> bool {
    let rest = base_url
        .strip_prefix("http://")
        .or_else(|| base_url.strip_prefix("https://"))
        .unwrap_or("");
    let authority = rest.split('/').next().unwrap_or("");
    let default_port = if base_url.starts_with("https://") {
        443
    } else {
        80
    };
    let (host, port) = if let Some(ipv6) = authority.strip_prefix('[') {
        let Some((h, tail)) = ipv6.split_once(']') else {
            return false;
        };
        let p = tail
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(default_port);
        (h, p)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let Ok(port) = p.parse::<u16>() else {
            return false;
        };
        (h, port)
    } else {
        (authority, default_port)
    };
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return false;
    }
    let addrs: Vec<SocketAddr> = match (host, port).to_socket_addrs() {
        Ok(it) => it.filter(|a| a.ip().is_loopback()).take(2).collect(),
        Err(_) => return false,
    };
    addrs
        .into_iter()
        .any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok())
}
pub(super) enum Update {
    Load,
    Clear(u64),
    Trim(u64),
    Download(Download, u64),
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("Cancelled".into())
    } else {
        Ok(())
    }
}

pub(super) fn load(
    root: PathBuf,
    trusted: bool,
    op: Update,
    cancel: Arc<AtomicBool>,
) -> Result<Catalog, String> {
    check_cancelled(&cancel)?;
    let data = koda_runtime::default_koda_data_dir();
    let registry = Registry::load(&data.join("models.toml"))?;
    check_cancelled(&cancel)?;
    let cache = data.join("models");
    let storage = Storage::new(cache.clone(), registry.max_disk_bytes);
    let hw = Hardware::detect();
    check_cancelled(&cancel)?;
    let message = match op {
        Update::Load => String::new(),
        Update::Clear(limit) if limit == registry.max_disk_bytes => format!(
            "Cleared {:.1} MiB from Koda cache",
            storage.cleanup()? as f64 / 1_048_576.
        ),
        Update::Trim(limit) if limit == registry.max_disk_bytes => format!(
            "Trimmed {:.1} MiB from Koda cache",
            storage.trim()? as f64 / 1_048_576.
        ),
        Update::Download(spec, limit)
            if limit == registry.max_disk_bytes
                && registry
                    .models
                    .iter()
                    .any(|m| m.download.as_ref() == Some(&spec)) =>
        {
            if !registry
                .models
                .iter()
                .any(|m| m.download.as_ref() == Some(&spec) && m.fits(&hw))
            {
                return Err("Insufficient free memory for this quantization".into());
            }
            let file = storage.download(&spec, &cancel, |_| {})?;
            format!(
                "Verified {} · Load this file in your local daemon",
                file.name
            )
        }
        _ => return Err("The registry changed. Refresh before continuing.".into()),
    };
    check_cancelled(&cancel)?;
    let inventory = storage.scan()?;
    let mut items = Vec::new();
    if trusted {
        check_cancelled(&cancel)?;
        let tools = Toolbox::new(root).with_cancel(Arc::clone(&cancel));
        items = tools.entries("").unwrap_or_default();
        let mut i = 0;
        while i < items.len() && items.len() < 2048 && i < 128 {
            check_cancelled(&cancel)?;
            let folder = &items[i];
            if let Some(dir) = folder.strip_suffix('/')
                && dir.matches('/').count() < 4
                && let Ok(rows) = tools.entries(dir)
            {
                items.extend(rows.into_iter().take(2048 - items.len()));
            }
            i += 1;
        }
        items.sort();
    }
    let mut reachable = Vec::new();
    let mut seen_urls = Vec::new();
    for m in &registry.models {
        check_cancelled(&cancel)?;
        if m.local && !seen_urls.iter().any(|u| u == &m.base_url) {
            seen_urls.push(m.base_url.clone());
            if probe_loopback(&m.base_url) {
                reachable.push(m.base_url.clone());
            }
        }
    }
    Ok(Catalog {
        registry,
        hw,
        inventory,
        cache,
        items,
        reachable,
        message,
    })
}

pub(super) fn gib(n: u64) -> f64 {
    n as f64 / 1_073_741_824.
}
pub(super) fn memory(free: Option<u64>, total: Option<u64>) -> String {
    match (free, total) {
        (Some(n), Some(t)) => format!("{:.1}/{:.1} GiB", gib(n), gib(t)),
        (Some(n), None) => format!("{:.1} GiB", gib(n)),
        _ => "n/a".into(),
    }
}
