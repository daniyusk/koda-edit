//! Atribuição de faixas do grafo de commits (ordem topológica), página a página.
//!
//! Cada linha produz máscaras de conectividade por coluna (`UP`, `DOWN`, `LEFT`,
//! `RIGHT`) que o renderizador GPU desenha como segmentos e o TUI como caracteres
//! de caixa. O [`GraphState`] carrega as faixas ativas entre páginas.

/// Número máximo de colunas desenhadas; faixas excedentes colapsam na última.
pub const MAX_GRAPH_LANES: usize = 12;

/// Conexão com a linha de cima.
pub const GRAPH_UP: u8 = 1 << 0;
/// Conexão com a linha de baixo.
pub const GRAPH_DOWN: u8 = 1 << 1;
/// Conexão com a coluna à esquerda (no centro da linha).
pub const GRAPH_LEFT: u8 = 1 << 2;
/// Conexão com a coluna à direita (no centro da linha).
pub const GRAPH_RIGHT: u8 = 1 << 3;

/// Linha renderizável do grafo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphRow {
    /// Coluna do nó do commit.
    pub node: u8,
    /// Colunas ocupadas (`<= MAX_GRAPH_LANES`).
    pub width: u8,
    /// Máscaras `GRAPH_*` por coluna.
    pub cells: [u8; MAX_GRAPH_LANES],
    /// Commit de merge (mais de um pai).
    pub is_merge: bool,
}

/// Faixas ativas: cada slot guarda o OID esperado naquela coluna.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphState {
    lanes: Vec<Option<String>>,
}

impl GraphState {
    /// Estado inicial vazio (primeira página).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Posiciona `oid` (com `parents`) e retorna a linha do grafo correspondente.
    pub fn advance(&mut self, oid: &str, parents: &[String]) -> GraphRow {
        let mut row = GraphRow {
            node: 0,
            width: 0,
            cells: [0; MAX_GRAPH_LANES],
            is_merge: parents.len() > 1,
        };
        let incoming: Vec<usize> = self
            .lanes
            .iter()
            .enumerate()
            .filter(|(_, l)| l.as_deref() == Some(oid))
            .map(|(i, _)| i)
            .collect();
        let node = incoming
            .first()
            .copied()
            .unwrap_or_else(|| self.free_slot(0));
        let before = self.lanes.len();
        row.node = clamp(node);

        // Metade superior: faixas que passam e faixas que terminam no nó.
        for (i, lane) in self.lanes.iter().enumerate() {
            match lane.as_deref() {
                Some(x) if x == oid => connect(&mut row, node, i, GRAPH_UP),
                Some(_) => row.cells[clamp(i) as usize] |= GRAPH_UP | GRAPH_DOWN,
                None => {}
            }
        }
        for &i in &incoming {
            self.lanes[i] = None;
        }
        if node >= self.lanes.len() {
            self.lanes.resize(node + 1, None);
        }

        // Metade inferior: o primeiro pai herda a coluna do nó; os demais abrem faixas.
        for (k, parent) in parents.iter().enumerate() {
            // O primeiro pai mantém a coluna do nó (faixas que esperam o mesmo pai
            // convergem quando ele aparecer); os demais reutilizam ou abrem faixas.
            let col = if k == 0 && self.lanes[node].is_none() {
                node
            } else {
                self.lanes
                    .iter()
                    .position(|l| l.as_deref() == Some(parent))
                    .unwrap_or_else(|| self.free_slot(node + 1))
            };
            if col >= self.lanes.len() {
                self.lanes.resize(col + 1, None);
            }
            self.lanes[col] = Some(parent.clone());
            connect(&mut row, node, col, GRAPH_DOWN);
        }
        while self.lanes.last().is_some_and(Option::is_none) {
            self.lanes.pop();
        }
        let used = self
            .lanes
            .len()
            .max(before)
            .max(node + 1)
            .min(MAX_GRAPH_LANES);
        row.width = used as u8;
        row
    }

    fn free_slot(&self, from: usize) -> usize {
        (from..self.lanes.len())
            .find(|&i| self.lanes[i].is_none())
            .unwrap_or(self.lanes.len().max(from))
    }
}

fn clamp(col: usize) -> u8 {
    col.min(MAX_GRAPH_LANES - 1) as u8
}

/// Liga a coluna `lane` ao nó `node` passando pelo centro da linha; `vertical` diz se
/// a faixa vem de cima (`GRAPH_UP`) ou segue para baixo (`GRAPH_DOWN`).
fn connect(row: &mut GraphRow, node: usize, lane: usize, vertical: u8) {
    let (n, l) = (clamp(node) as usize, clamp(lane) as usize);
    row.cells[l] |= vertical;
    if n == l {
        return;
    }
    let (lo, hi) = if n < l { (n, l) } else { (l, n) };
    row.cells[lo] |= GRAPH_RIGHT;
    row.cells[hi] |= GRAPH_LEFT;
    for c in row.cells.iter_mut().take(hi).skip(lo + 1) {
        *c |= GRAPH_LEFT | GRAPH_RIGHT;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn merge_opens_and_closes_a_lane() {
        // M(merge: A, B) -> B (feature) -> A (main) -> R (root)
        let mut g = GraphState::new();
        let m = g.advance("M", &p(&["A", "B"]));
        assert!(m.is_merge);
        assert_eq!(m.node, 0);
        assert_eq!(m.cells[0], GRAPH_DOWN | GRAPH_RIGHT);
        assert_eq!(m.cells[1], GRAPH_DOWN | GRAPH_LEFT);

        let b = g.advance("B", &p(&["R"]));
        assert_eq!(b.node, 1);
        assert_eq!(
            b.cells[0],
            GRAPH_UP | GRAPH_DOWN,
            "main lane passes through"
        );

        let a = g.advance("A", &p(&["R"]));
        assert_eq!(a.node, 0);
        // A herda R na coluna 0 e a coluna 1 (também à espera de R) converge no nó.
        let r = g.advance("R", &[]);
        assert_eq!(r.node, 0);
        assert_ne!(r.cells[1] & GRAPH_UP, 0, "second lane joins the root");
        assert_eq!(r.width, 2);
        assert!(g.lanes.is_empty(), "all lanes closed after the root");
    }

    #[test]
    fn state_carries_across_pages_and_shallow_boundary() {
        let mut g = GraphState::new();
        g.advance("C", &p(&["B"]));
        // Nova página continua do mesmo estado.
        let mut page2 = g.clone();
        let b = page2.advance("B", &p(&["A"]));
        assert_eq!(b.cells[0], GRAPH_UP | GRAPH_DOWN);
        // Fronteira rasa: commit sem pais encerra a faixa sem pendências.
        let a = page2.advance("A", &[]);
        assert_eq!(a.cells[0], GRAPH_UP);
        assert!(page2.lanes.is_empty());
    }

    #[test]
    fn unrelated_tips_get_separate_columns() {
        let mut g = GraphState::new();
        let x = g.advance("X", &p(&["X0"]));
        let y = g.advance("Y", &p(&["Y0"]));
        assert_eq!((x.node, y.node), (0, 1));
        assert_eq!(y.cells[0], GRAPH_UP | GRAPH_DOWN);
    }
}
