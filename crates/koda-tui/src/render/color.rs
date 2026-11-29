//! Conversão de cores sRGBA, alpha blending inteiro e quantizadores RGB → 256 / ANSI-16.

use koda_core::Rgba8;

/// Níveis padrão da paleta cúbica 6×6×6 do `xterm-256color`.
const XTERM_CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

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

/// Mapeia um canal `0..=255` ao índice mais próximo (`0..=5`) do cubo `xterm-256color`.
#[inline]
const fn nearest_cube_component(v: u8) -> usize {
    if v < 48 {
        0
    } else if v < 115 {
        1
    } else if v < 155 {
        2
    } else if v < 195 {
        3
    } else if v < 235 {
        4
    } else {
        5
    }
}

/// Distância euclidiana quadrática inteira entre dois pontos RGB.
#[inline]
const fn sq_dist(r1: u8, g1: u8, b1: u8, r2: u8, g2: u8, b2: u8) -> i32 {
    let dr = r1 as i32 - r2 as i32;
    let dg = g1 as i32 - g2 as i32;
    let db = b1 as i32 - b2 as i32;
    dr * dr + dg * dg + db * db
}

/// Quantizador inteiro puro de RGB de 24 bits para índice `xterm-256color` (`16..=255`).
///
/// Compara o candidato mais próximo no cubo 6×6×6 (`16..=231`) contra a rampa
/// de cinza de 24 degraus (`232..=255`), selecionando o de menor distância
/// quadrática sem nenhuma operação em ponto flutuante.
#[inline]
#[must_use]
pub const fn rgb_to_xterm256(r: u8, g: u8, b: u8) -> u8 {
    let ri = nearest_cube_component(r);
    let gi = nearest_cube_component(g);
    let bi = nearest_cube_component(b);

    let cr = XTERM_CUBE_LEVELS[ri];
    let cg = XTERM_CUBE_LEVELS[gi];
    let cb = XTERM_CUBE_LEVELS[bi];
    let cube_idx = (16 + 36 * ri + 6 * gi + bi) as u8;
    let cube_dist = sq_dist(r, g, b, cr, cg, cb);

    let avg = (r as i32 + g as i32 + b as i32) / 3;
    let mut gray_step = (avg - 8 + 5) / 10;
    if gray_step < 0 {
        gray_step = 0;
    } else if gray_step > 23 {
        gray_step = 23;
    }
    let gray_val = (8 + gray_step * 10) as u8;
    let gray_idx = (232 + gray_step) as u8;
    let gray_dist = sq_dist(r, g, b, gray_val, gray_val, gray_val);

    if gray_dist < cube_dist {
        gray_idx
    } else {
        cube_idx
    }
}

/// Paleta aproximada ANSI-16 (`0..=15`) para fallback sem truecolor/256 cores.
const ANSI16_PALETTE: [(u8, u8, u8); 16] = [
    (0, 0, 0),       // 0: Black
    (170, 0, 0),     // 1: Red
    (0, 170, 0),     // 2: Green
    (170, 85, 0),    // 3: Yellow / Brown
    (0, 0, 170),     // 4: Blue
    (170, 0, 170),   // 5: Magenta
    (0, 170, 170),   // 6: Cyan
    (170, 170, 170), // 7: White (Light Gray)
    (85, 85, 85),    // 8: Bright Black (Dark Gray)
    (255, 85, 85),   // 9: Bright Red
    (85, 255, 85),   // 10: Bright Green
    (255, 255, 85),  // 11: Bright Yellow
    (85, 85, 255),   // 12: Bright Blue
    (255, 85, 255),  // 13: Bright Magenta
    (85, 255, 255),  // 14: Bright Cyan
    (255, 255, 255), // 15: Bright White
];

/// Quantizador inteiro puro de RGB para índice ANSI-16 (`0..=15`).
#[inline]
#[must_use]
pub const fn rgb_to_ansi16(r: u8, g: u8, b: u8) -> u8 {
    let mut best_idx = 0u8;
    let mut best_dist = i32::MAX;
    let mut i = 0usize;
    while i < 16 {
        let (pr, pg, pb) = ANSI16_PALETTE[i];
        let d = sq_dist(r, g, b, pr, pg, pb);
        if d < best_dist {
            best_dist = d;
            best_idx = i as u8;
        }
        i += 1;
    }
    best_idx
}
