//! Mistura e contraste de cores em `const fn`, usados para derivar os papéis da interface
//! a partir das paletas embutidas sem alterar os tons originais de cada preset.

use super::Rgba8;

/// Contraste mínimo (WCAG AA) de textos secundários sobre as superfícies do chrome.
pub(super) const MIN_TEXT_CONTRAST: f32 = 4.5;

/// Interpola `base` → `over` com peso `t` (`0..=255`), produzindo uma cor opaca.
pub(super) const fn mix(base: Rgba8, over: Rgba8, t: u8) -> Rgba8 {
    const fn channel(a: u8, b: u8, t: u8) -> u8 {
        ((a as u32 * (255 - t as u32) + b as u32 * t as u32 + 127) / 255) as u8
    }
    Rgba8::rgb(
        channel(base.r, over.r, t),
        channel(base.g, over.g, t),
        channel(base.b, over.b, t),
    )
}

/// Aproxima `fg` de `strong` só o necessário para atingir [`MIN_TEXT_CONTRAST`] sobre `bg`.
pub(super) const fn readable_on(bg: Rgba8, fg: Rgba8, strong: Rgba8) -> Rgba8 {
    let mut t = 0u8;
    while t < 240 {
        let candidate = mix(fg, strong, t);
        if contrast_ratio(bg, candidate) >= MIN_TEXT_CONTRAST {
            return candidate;
        }
        t += 12;
    }
    strong
}

/// Razão de contraste WCAG entre duas cores opacas.
pub(super) const fn contrast_ratio(a: Rgba8, b: Rgba8) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

const fn luminance(c: Rgba8) -> f32 {
    /// Aproximação cúbica de sRGB → linear (erro < 0,3 %), pois `powf` não é `const`.
    const fn linear(c: u8) -> f32 {
        let x = c as f32 / 255.0;
        x * (x * (x * 0.305_306 + 0.682_171_1) + 0.012_522_878)
    }
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThemePreset;
    use crate::theme::{Theme, ThemeRole};

    #[test]
    fn contrast_ratio_matches_wcag_reference_points() {
        let black = Rgba8::rgb(0, 0, 0);
        let white = Rgba8::rgb(255, 255, 255);
        assert!((contrast_ratio(black, white) - 21.0).abs() < 0.1);
        assert!((contrast_ratio(white, white) - 1.0).abs() < 1e-6);
        // #767676 sobre branco é o cinza-limite clássico do nível AA (4,54:1).
        assert!((contrast_ratio(Rgba8::rgb(0x76, 0x76, 0x76), white) - 4.54).abs() < 0.08);
    }

    #[test]
    fn every_preset_keeps_chrome_text_readable_on_its_surface() {
        let pairs = [
            (ThemeRole::StatusBarFg, ThemeRole::StatusBarBg),
            (ThemeRole::TabInactiveFg, ThemeRole::TabBarBg),
            (ThemeRole::TabInactiveFg, ThemeRole::OverlayBg),
            (ThemeRole::TabInactiveFg, ThemeRole::OverlayInputBg),
            (ThemeRole::SidebarFg, ThemeRole::SidebarBg),
            (ThemeRole::SidebarFg, ThemeRole::SidebarSelectedBg),
            (ThemeRole::SidebarFg, ThemeRole::SidebarHoverBg),
            (ThemeRole::SidebarHeaderFg, ThemeRole::SidebarBg),
            (
                ThemeRole::OverlayItemSelectedBg,
                ThemeRole::OverlayItemSelectedBg,
            ),
        ];
        for &preset in ThemePreset::ALL {
            for dark in [true, false] {
                let theme = Theme::for_preset(preset, dark);
                for (fg, bg) in pairs {
                    let ratio = contrast_ratio(theme.bg_or_fg(bg), theme.style(fg).fg);
                    assert!(
                        ratio >= MIN_TEXT_CONTRAST - 0.05,
                        "{preset:?} (dark={dark}): {fg:?} sobre {bg:?} = {ratio:.2}"
                    );
                }
            }
        }
    }
}
