//! Tipos canônicos de célula de terminal (`ScreenCell` de 24 B `Copy`) e cor empacotada (`PackedColor`).
//!
//! Compartilhados entre o frontend terminal (`koda-tui`) e o emulador de
//! terminal integrado (`koda-term`) sem duplicação de código nem acoplamento de UI.
//!
//! Mantém o invariante inegociável de tamanho em 64 bits:
//! `const _: () = assert!(std::mem::size_of::<ScreenCell>() == 24);`

use bitflags::bitflags;

use crate::theme::{Rgba8, StyleAttrs};

/// Índice sentinela em [`ScreenCell::inline_len`] indicando armazenamento na arena de overflow.
pub const OVERFLOW_LEN_SENTINEL: u8 = u8::MAX;

/// Mistura `src` sobre `dst` usando aritmética inteira pura (sem `f32`).
#[inline]
#[must_use]
pub const fn blend_over(src: Rgba8, dst: Rgba8) -> Rgba8 {
    match src.a {
        0 => dst,
        255 => src,
        alpha => {
            let a = alpha as u16;
            let inv = 255 - a;
            let r = ((src.r as u16 * a + dst.r as u16 * inv + 127) / 255) as u8;
            let g = ((src.g as u16 * a + dst.g as u16 * inv + 127) / 255) as u8;
            let b = ((src.b as u16 * a + dst.b as u16 * inv + 127) / 255) as u8;
            Rgba8::rgb(r, g, b)
        }
    }
}

/// Cor empacotada em 4 bytes (`0` = cor padrão do terminal; `0x01RRGGBB` = RGB explícito).
#[repr(transparent)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PackedColor(pub u32);

impl PackedColor {
    /// Cor padrão do terminal (reset SGR `39` / `49` / `59`).
    pub const DEFAULT: Self = Self(0);

    /// Empacota uma cor RGB explícita em 32 bits.
    #[inline]
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self(0x0100_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
    }

    /// Converte um [`Rgba8`] opaco ou transparente sobre `fallback_bg`.
    #[inline]
    #[must_use]
    pub const fn from_rgba_on(color: Rgba8, fallback_bg: Rgba8) -> Self {
        let resolved = blend_over(color, fallback_bg);
        Self::rgb(resolved.r, resolved.g, resolved.b)
    }

    /// Indica se representa a cor padrão do terminal (sem RGB explícito).
    #[inline]
    #[must_use]
    pub const fn is_default(self) -> bool {
        (self.0 & 0x0100_0000) == 0
    }

    /// Extrai `(r, g, b)` caso não seja [`Self::DEFAULT`].
    #[inline]
    #[must_use]
    pub const fn to_rgb(self) -> Option<(u8, u8, u8)> {
        if self.is_default() {
            None
        } else {
            Some((
                ((self.0 >> 16) & 0xFF) as u8,
                ((self.0 >> 8) & 0xFF) as u8,
                (self.0 & 0xFF) as u8,
            ))
        }
    }
}

bitflags! {
    /// Flags compactas de atributo visual e estado de largura da célula (`u16`).
    #[repr(transparent)]
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct CellFlags: u16 {
        /// Segunda coluna reservada de um caractere de largura dupla.
        const CONTINUATION     = 1 << 0;
        /// Primeira coluna de um caractere de largura dupla (2 células).
        const WIDE             = 1 << 1;
        /// Grafema complexo/não-ASCII que exige `CUP` absoluto na próxima célula para evitar drift.
        const COMPLEX_GRAPHEME = 1 << 2;
        /// Peso negrito (`SGR 1`).
        const BOLD             = 1 << 3;
        /// Itálico (`SGR 3`).
        const ITALIC           = 1 << 4;
        /// Sublinhado simples (`SGR 4`).
        const UNDERLINE        = 1 << 5;
        /// Sublinhado ondulado (`SGR 4:3`).
        const UNDERCURL        = 1 << 6;
        /// Tachado (`SGR 9`).
        const STRIKE           = 1 << 7;
        /// Vídeo reverso (`SGR 7`).
        const REVERSE          = 1 << 8;
        /// Esmaecido (`SGR 2`).
        const DIM              = 1 << 9;
    }
}

impl CellFlags {
    /// Converte [`StyleAttrs`] para [`CellFlags`] tipográficos.
    #[inline]
    #[must_use]
    pub const fn from_style_attrs(attrs: StyleAttrs) -> Self {
        let mut out = Self::empty().bits();
        if attrs.contains(StyleAttrs::BOLD) {
            out |= Self::BOLD.bits();
        }
        if attrs.contains(StyleAttrs::ITALIC) {
            out |= Self::ITALIC.bits();
        }
        if attrs.contains(StyleAttrs::UNDERLINE) {
            out |= Self::UNDERLINE.bits();
        }
        if attrs.contains(StyleAttrs::STRIKETHROUGH) {
            out |= Self::STRIKE.bits();
        }
        if attrs.contains(StyleAttrs::DIM) {
            out |= Self::DIM.bits();
        }
        Self::from_bits_retain(out)
    }

    /// Retorna apenas os bits tipográficos SGR relevantes para comparação de estilo.
    #[inline]
    #[must_use]
    pub const fn sgr_mask(self) -> Self {
        Self::from_bits_retain(
            self.bits()
                & (Self::BOLD.bits()
                    | Self::ITALIC.bits()
                    | Self::UNDERLINE.bits()
                    | Self::UNDERCURL.bits()
                    | Self::STRIKE.bits()
                    | Self::REVERSE.bits()
                    | Self::DIM.bits()),
        )
    }
}

/// Célula individual de tela de terminal com exatamente 24 bytes em memória (`Copy`).
///
/// Grafemas de até 8 bytes UTF-8 residem diretamente em [`Self::inline_utf8`];
/// grafemas maiores utilizam `(offset, len)` em uma arena de overflow codificados
/// nos mesmos 8 bytes com `inline_len == OVERFLOW_LEN_SENTINEL` (`u8::MAX`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenCell {
    /// Cor de primeiro plano (texto).
    pub fg: PackedColor,
    /// Cor de fundo.
    pub bg: PackedColor,
    /// Cor de sublinhado / undercurl (`CSI 58:2::R:G:B m`).
    pub ul: PackedColor,
    /// Payload UTF-8 inline (até 8 bytes) ou `(u32 offset, u32 len)` na arena de overflow.
    pub inline_utf8: [u8; 8],
    /// Flags de atributo visual, wide char e grafema complexo.
    pub flags: CellFlags,
    /// Quantidade de bytes em `inline_utf8` (`0..=8`), ou `u8::MAX` para arena de overflow.
    pub inline_len: u8,
    /// Largura visual ocupada em colunas (`0` para `CONTINUATION`, `1` ou `2`).
    pub display_width: u8,
}

const _: () = assert!(std::mem::size_of::<ScreenCell>() == 24);

impl Default for ScreenCell {
    #[inline]
    fn default() -> Self {
        Self::blank(PackedColor::DEFAULT, PackedColor::DEFAULT)
    }
}

impl ScreenCell {
    /// Cria uma célula vazia contendo `' '` com estilo limpo.
    #[inline]
    #[must_use]
    pub const fn blank(fg: PackedColor, bg: PackedColor) -> Self {
        Self {
            fg,
            bg,
            ul: PackedColor::DEFAULT,
            inline_utf8: [b' ', 0, 0, 0, 0, 0, 0, 0],
            flags: CellFlags::empty(),
            inline_len: 1,
            display_width: 1,
        }
    }

    /// Cria uma célula de continuação (segunda coluna de um wide char).
    #[inline]
    #[must_use]
    pub const fn continuation(
        fg: PackedColor,
        bg: PackedColor,
        ul: PackedColor,
        sgr: CellFlags,
    ) -> Self {
        Self {
            fg,
            bg,
            ul,
            inline_utf8: [0; 8],
            flags: CellFlags::from_bits_retain(
                sgr.sgr_mask().bits() | CellFlags::CONTINUATION.bits(),
            ),
            inline_len: 0,
            display_width: 0,
        }
    }

    /// Retorna `true` se esta célula armazena os bytes na arena de overflow.
    #[inline]
    #[must_use]
    pub const fn is_overflow(&self) -> bool {
        self.inline_len == OVERFLOW_LEN_SENTINEL
    }

    /// Decodifica `(offset, len)` na arena de overflow a partir de [`Self::inline_utf8`].
    #[inline]
    #[must_use]
    pub const fn overflow_range(&self) -> (usize, usize) {
        let off = u32::from_ne_bytes([
            self.inline_utf8[0],
            self.inline_utf8[1],
            self.inline_utf8[2],
            self.inline_utf8[3],
        ]) as usize;
        let len = u32::from_ne_bytes([
            self.inline_utf8[4],
            self.inline_utf8[5],
            self.inline_utf8[6],
            self.inline_utf8[7],
        ]) as usize;
        (off, len)
    }
}

/// Estilo de entrada para escrita de uma célula em grade de terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellStyle {
    /// Cor de texto.
    pub fg: PackedColor,
    /// Cor de fundo.
    pub bg: PackedColor,
    /// Cor de undercurl.
    pub ul: PackedColor,
    /// Flags SGR (negrito, itálico, etc.).
    pub flags: CellFlags,
}

impl Default for CellStyle {
    #[inline]
    fn default() -> Self {
        Self {
            fg: PackedColor::DEFAULT,
            bg: PackedColor::DEFAULT,
            ul: PackedColor::DEFAULT,
            flags: CellFlags::empty(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_cell_is_24_bytes_and_copy() {
        assert_eq!(std::mem::size_of::<ScreenCell>(), 24);
        let a = ScreenCell::blank(PackedColor::rgb(10, 20, 30), PackedColor::DEFAULT);
        let b = a;
        assert_eq!(a, b);
    }

    #[test]
    fn packed_color_and_style_attrs_roundtrip() {
        let c = PackedColor::from_rgba_on(Rgba8::rgba(255, 0, 0, 255), Rgba8::rgb(0, 0, 0));
        assert_eq!(c.to_rgb(), Some((255, 0, 0)));
        assert!(PackedColor::DEFAULT.is_default());
        assert_eq!(PackedColor::DEFAULT.to_rgb(), None);

        let flags = CellFlags::from_style_attrs(StyleAttrs::BOLD | StyleAttrs::ITALIC);
        assert!(flags.contains(CellFlags::BOLD));
        assert!(flags.contains(CellFlags::ITALIC));
        assert!(!flags.contains(CellFlags::WIDE));
    }
}
