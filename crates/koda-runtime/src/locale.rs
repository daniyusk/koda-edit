//! Interface language: the user's choice, or the language of the operating system.

use koda_core::EditorConfig;
use koda_core::i18n::{Lang, set_lang};

/// Applies the language of `config`, following the system when it is set to `auto`.
pub fn apply_language(config: &EditorConfig) {
    set_lang(config.language.unwrap_or_else(system_lang));
}

/// Applies the language only when a new configuration changes it.
pub fn update_language(previous: &EditorConfig, next: &EditorConfig) {
    if previous.language != next.language {
        apply_language(next);
    }
}

/// Language of the operating system, or English when it is not available in Koda.
#[must_use]
pub fn system_lang() -> Lang {
    from_env()
        .or_else(from_system)
        .and_then(|tag| Lang::from_tag(&tag))
        .unwrap_or_default()
}

fn from_env() -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|v| !v.is_empty())
        .filter(|v| !cfg!(windows) && !v.starts_with("C.") && v != "C" && v != "POSIX")
}

#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "consulta somente leitura do locale do usuário via GetUserDefaultLocaleName"
)]
fn from_system() -> Option<String> {
    /// `LOCALE_NAME_MAX_LENGTH`.
    const MAX: usize = 85;
    let mut name = [0u16; MAX];
    // SAFETY: `name` é gravável, vive até o retorno e a capacidade informada é a real.
    let len = unsafe {
        windows_sys::Win32::Globalization::GetUserDefaultLocaleName(name.as_mut_ptr(), MAX as i32)
    };
    let len = usize::try_from(len).ok()?.checked_sub(1)?;
    name.get(..len).map(String::from_utf16_lossy)
}

#[cfg(not(windows))]
fn from_system() -> Option<String> {
    None
}
