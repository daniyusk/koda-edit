//! Fusão automática de bordas Unicode (*Box Drawing*) via máscara direcional `N | S | E | W`.

use koda_core::Rect;

/// Bitmask de conexão direcional para fusão de divisores e caixas Unicode.
pub mod dir {
    /// Conexão ao norte (acima).
    pub const N: u8 = 1 << 0;
    /// Conexão ao sul (abaixo).
    pub const S: u8 = 1 << 1;
    /// Conexão a leste (direita).
    pub const E: u8 = 1 << 2;
    /// Conexão a oeste (esquerda).
    pub const W: u8 = 1 << 3;
}

/// Converte uma máscara `N | S | E | W` no caractere Unicode *Box Drawing* correspondente.
#[inline]
#[must_use]
pub const fn mask_to_box_char(mask: u8) -> Option<char> {
    let m = mask & (dir::N | dir::S | dir::E | dir::W);
    match m {
        0 => None,
        m if m == dir::N || m == dir::S || m == (dir::N | dir::S) => Some('│'),
        m if m == dir::E || m == dir::W || m == (dir::E | dir::W) => Some('─'),
        m if m == (dir::S | dir::E) => Some('┌'),
        m if m == (dir::S | dir::W) => Some('┐'),
        m if m == (dir::N | dir::E) => Some('└'),
        m if m == (dir::N | dir::W) => Some('┘'),
        m if m == (dir::N | dir::S | dir::E) => Some('├'),
        m if m == (dir::N | dir::S | dir::W) => Some('┤'),
        m if m == (dir::S | dir::E | dir::W) => Some('┬'),
        m if m == (dir::N | dir::E | dir::W) => Some('┴'),
        _ => Some('┼'),
    }
}

/// Buffer reutilizável de máscaras de borda (`cols × rows`) com zero alocações em steady-state.
#[derive(Debug, Default, Clone)]
pub struct BoxMaskGrid {
    cols: u16,
    rows: u16,
    masks: Vec<u8>,
}

impl BoxMaskGrid {
    /// Prepara o grid de máscaras para `(cols, rows)`, limpando bits anteriores sem realocar.
    pub fn reset(&mut self, cols: u16, rows: u16) {
        let len = usize::from(cols) * usize::from(rows);
        if self.cols != cols || self.rows != rows || self.masks.len() != len {
            self.cols = cols;
            self.rows = rows;
            self.masks.resize(len, 0);
        }
        self.masks.fill(0);
    }

    /// Retorna todas as máscaras da grade linearizada.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.masks
    }

    #[inline]
    fn or_cell(&mut self, col: u16, row: u16, bits: u8) {
        if col < self.cols && row < self.rows {
            let idx = usize::from(row) * usize::from(self.cols) + usize::from(col);
            self.masks[idx] |= bits;
        }
    }

    #[inline]
    fn get_cell(&self, col: u16, row: u16) -> u8 {
        if col < self.cols && row < self.rows {
            let idx = usize::from(row) * usize::from(self.cols) + usize::from(col);
            self.masks[idx]
        } else {
            0
        }
    }

    /// Adiciona um retângulo de divisor (`Rect` de `koda_core::RenderFrame`), fundindo
    /// automaticamente segmentos horizontais e verticais em `├`, `┤`, `┬`, `┴`, `┼`.
    pub fn add_divider_rect(&mut self, rect: Rect) {
        let x0 = rect.x.round().max(0.0) as u16;
        let y0 = rect.y.round().max(0.0) as u16;
        let x1 = rect.right().round().max(0.0) as u16;
        let y1 = rect.bottom().round().max(0.0) as u16;
        let rx0 = x0.min(self.cols);
        let rx1 = x1.min(self.cols);
        let ry0 = y0.min(self.rows);
        let ry1 = y1.min(self.rows);
        let w = rx1.saturating_sub(rx0);
        let h = ry1.saturating_sub(ry0);
        if w == 0 || h == 0 {
            return;
        }

        if w <= h {
            for c in rx0..rx1 {
                for r in ry0..ry1 {
                    self.or_cell(c, r, dir::N | dir::S);
                }
            }
        } else {
            for r in ry0..ry1 {
                for c in rx0..rx1 {
                    self.or_cell(c, r, dir::E | dir::W);
                }
            }
        }
    }

    /// Conecta junções T adjacentes (quando um divisor termina exatamente encostado em outro).
    pub fn fuse_adjacent_junctions(&mut self) {
        for r in 0..self.rows {
            for c in 0..self.cols {
                let m = self.get_cell(c, r);
                if m == 0 {
                    continue;
                }
                let mut add = 0u8;
                if c > 0 && (self.get_cell(c - 1, r) & dir::E) != 0 {
                    add |= dir::W;
                }
                if c + 1 < self.cols && (self.get_cell(c + 1, r) & dir::W) != 0 {
                    add |= dir::E;
                }
                if r > 0 && (self.get_cell(c, r - 1) & dir::S) != 0 {
                    add |= dir::N;
                }
                if r + 1 < self.rows && (self.get_cell(c, r + 1) & dir::N) != 0 {
                    add |= dir::S;
                }
                if add != 0 {
                    self.or_cell(c, r, add);
                }
            }
        }
    }

    /// Adiciona o contorno de uma caixa fechada `[x0, x1) × [y0, y1)` (ex.: overlays).
    pub fn add_box(&mut self, x0: u16, y0: u16, x1: u16, y1: u16) {
        if x1 <= x0 + 1 || y1 <= y0 + 1 {
            return;
        }
        let xr = x1 - 1;
        let yb = y1 - 1;
        self.or_cell(x0, y0, dir::S | dir::E);
        self.or_cell(xr, y0, dir::S | dir::W);
        self.or_cell(x0, yb, dir::N | dir::E);
        self.or_cell(xr, yb, dir::N | dir::W);
        for c in (x0 + 1)..xr {
            self.or_cell(c, y0, dir::E | dir::W);
            self.or_cell(c, yb, dir::E | dir::W);
        }
        for r in (y0 + 1)..yb {
            self.or_cell(x0, r, dir::N | dir::S);
            self.or_cell(xr, r, dir::N | dir::S);
        }
    }
}
