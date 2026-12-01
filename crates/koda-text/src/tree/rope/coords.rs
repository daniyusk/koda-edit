//! Consultas e conversões de coordenadas (`ByteOffset`, `Point`, `PointUtf16`),
//! fronteiras UTF-8, intervalos de linha e indentação limitada.

use core::ops::Range;
use std::io;

use crate::storage::reader::FileId;

use super::super::node::LeafNode;
use super::super::summary::{ByteOffset, Point, PointUtf16};
use super::TextBuffer;
use super::coords_walk::{
    CoordTarget, find_leaf_at, find_piece_in_slice, find_target_in_root,
    utf16_units_prefix_bypass_lru, walk_offset_metrics,
};
use super::cursor::CursorSegment;

impl TextBuffer {
    /// Verifica em $O(\log N)$ se `offset` é uma fronteira válida de caractere
    /// UTF-8 dentro de `0..=self.len()`, tratando erros de I/O no Tier 2 via [`io::Result`].
    pub fn try_is_char_boundary(&self, offset: ByteOffset) -> io::Result<bool> {
        let target = offset.0;
        let total = self.len();
        if target > total {
            return Ok(false);
        }
        if target == 0 || target == total {
            return Ok(true);
        }

        let (leaf, local) = find_leaf_at(&self.root, target);
        match leaf {
            LeafNode::Inline { .. } => Ok(leaf
                .as_inline_str()
                .expect("variante Inline")
                .is_char_boundary(local)),
            LeafNode::FilePieces { pieces, .. } => {
                let (piece, piece_local) = find_piece_in_slice(pieces, local);
                if piece_local == 0 || piece_local == piece.len() {
                    return Ok(true);
                }
                let storage = self.require_storage()?;
                let b = storage.read_single_byte(
                    FileId(piece.file_id),
                    piece.file_offset + piece_local as u64,
                )?;
                Ok((b & 0xC0) != 0x80)
            }
        }
    }

    /// Verifica em $O(\log N)$ se `offset` é uma fronteira válida de edição:
    /// fronteira UTF-8 válida em `0..=self.len()` **e** sem dividir um par `\r\n`.
    pub fn try_is_valid_edit_boundary(&self, offset: ByteOffset) -> io::Result<bool> {
        let target = offset.0;
        let total = self.len();
        if target > total {
            return Ok(false);
        }
        if target == 0 || target == total {
            return Ok(true);
        }
        if !self.try_is_char_boundary(offset)? {
            return Ok(false);
        }
        // Verifica se `target` cai exatamente entre `\r` (target - 1) e `\n` (target).
        let mut pair = [0u8; 2];
        let mut cursor = self.leaf_cursor_at(target - 1);
        let mut filled = 0usize;
        let mut pos = target - 1;
        while filled < 2 {
            let (seg, chunk_start) = cursor.current_segment();
            let rel = pos.saturating_sub(chunk_start);
            match seg {
                CursorSegment::Inline(bytes) => {
                    let avail = bytes.len().saturating_sub(rel);
                    let take = (2 - filled).min(avail);
                    pair[filled..filled + take].copy_from_slice(&bytes[rel..rel + take]);
                    filled += take;
                    pos += take;
                }
                CursorSegment::FilePiece(piece) => {
                    let storage = self.require_storage()?;
                    let avail = piece.len().saturating_sub(rel);
                    let take = (2 - filled).min(avail);
                    let reader = storage.get_reader(FileId(piece.file_id))?;
                    reader.read_exact_at(
                        piece.file_offset + rel as u64,
                        &mut pair[filled..filled + take],
                    )?;
                    filled += take;
                    pos += take;
                }
            }
            if filled < 2 && !cursor.step_forward() {
                break;
            }
        }
        Ok(!(filled == 2 && pair[0] == b'\r' && pair[1] == b'\n'))
    }

    /// Verifica em $O(\log N)$ se `offset` é uma fronteira válida de caractere
    /// UTF-8 dentro de `0..=self.len()`.
    ///
    /// Para tratamento explícito de erros de I/O no Tier 2, prefira [`Self::try_is_char_boundary`].
    pub fn is_char_boundary(&self, offset: ByteOffset) -> bool {
        self.try_is_char_boundary(offset)
            .expect("erro de I/O em is_char_boundary; use try_is_char_boundary para Tier 2")
    }

    /// Calcula o número exato de unidades de código UTF-16 no intervalo UTF-8
    /// `start..end`, utilizando [`TextSummary::utf16_units`] em $O(1)$ / $O(\log N)$
    /// para subárvores já indexadas e leitura posicional direta (bypass de
    /// [`LruPageCache`](crate::storage::LruPageCache)) apenas nas bordas ou peças
    /// Tier 2 ainda não indexadas.
    pub fn try_utf16_units_in_range(&self, start: usize, end: usize) -> io::Result<usize> {
        let total = self.len();
        if start > end || end > total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("intervalo UTF-8 inválido: {start}..{end} (total={total})"),
            ));
        }
        if start == end {
            return Ok(0);
        }
        if start == 0 && end == total && self.is_fully_indexed() {
            return Ok(self.summary().utf16_units);
        }
        let root_ref = self.active_root();
        let root = root_ref.as_root();
        let storage = self.storage.as_deref();
        let end_units = utf16_units_prefix_bypass_lru(root, storage, end)?;
        let start_units = utf16_units_prefix_bypass_lru(root, storage, start)?;
        Ok(end_units.saturating_sub(start_units))
    }

    /// Converte um [`ByteOffset`] em [`Point`] (`row`, `col_byte`) em $O(\log N)$
    /// (indexando peças Tier 2 pendentes sob demanda caso a consulta alcance uma
    /// região ainda não alcançada pelo worker em background).
    pub fn try_byte_to_point(&self, offset: ByteOffset) -> io::Result<Point> {
        let root_ref = self.active_root();
        let (row, col_byte, _) =
            walk_offset_metrics(root_ref.as_root(), self.storage.as_deref(), offset, true)?
                .expect("walk com allow_io_resolve=true sempre resolve");
        Ok(Point::new(row, col_byte))
    }

    /// Converte um [`ByteOffset`] em [`Point`] (`row`, `col_byte`) em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_byte_to_point`].
    pub fn byte_to_point(&self, offset: ByteOffset) -> Point {
        self.try_byte_to_point(offset)
            .expect("falha em byte_to_point; use try_byte_to_point para Tier 2")
    }

    /// Converte um [`ByteOffset`] em [`Point`] exato **somente** se todo o prefixo
    /// anterior a `offset` já estiver indexado na árvore (ou presente no cache
    /// lock-free de sumários), retornando `Ok(None)` em $O(\log N)$ sem executar
    /// leitura síncrona de regiões Tier 2 não indexadas.
    pub fn try_byte_to_point_if_indexed(&self, offset: ByteOffset) -> io::Result<Option<Point>> {
        let root_ref = self.active_root();
        let res = walk_offset_metrics(root_ref.as_root(), self.storage.as_deref(), offset, false)?;
        Ok(res.map(|(row, col_byte, _)| Point::new(row, col_byte)))
    }

    /// Localiza o intervalo `[line_start, line_end)` da linha que contém `offset`
    /// (excluindo `\n`/`\r\n`) varrendo no máximo `max_scan_bytes` para trás e
    /// para frente a partir de `offset`, sem acionar indexação síncrona de
    /// regiões Tier 2 ainda não indexadas.
    pub fn try_local_line_range_at(
        &self,
        offset: ByteOffset,
        max_scan_bytes: usize,
    ) -> io::Result<Range<ByteOffset>> {
        let total = self.len();
        if total == 0 {
            return Ok(ByteOffset::ZERO..ByteOffset::ZERO);
        }
        let clamped = self.try_floor_char_boundary(ByteOffset(offset.0.min(total)))?;
        let scan_budget = max_scan_bytes.max(1);

        // 1. Varre para trás em `[back_start..clamped)` procurando o último `\n`.
        let back_raw = clamped.0.saturating_sub(scan_budget);
        let back_start = self.try_ceil_char_boundary(ByteOffset(back_raw))?;
        let mut line_start = back_start.0;
        if back_start < clamped {
            let mut pos = back_start.0;
            for chunk_res in self.try_chunks_in_range(back_start..clamped)? {
                let chunk = chunk_res?;
                let bytes = chunk.as_bytes();
                if let Some(rel) = memchr::memrchr(b'\n', bytes) {
                    line_start = pos + rel + 1;
                }
                pos += bytes.len();
            }
        }

        // 2. Varre para frente em `[clamped..fwd_end)` procurando o primeiro `\n`.
        let fwd_raw = clamped.0.saturating_add(scan_budget).min(total);
        let fwd_end = self.try_floor_char_boundary(ByteOffset(fwd_raw))?;
        let mut line_end = fwd_end.0;
        let mut prev_was_cr = false;
        if clamped < fwd_end {
            let mut pos = clamped.0;
            for chunk_res in self.try_chunks_in_range(clamped..fwd_end)? {
                let chunk = chunk_res?;
                let bytes = chunk.as_bytes();
                if let Some(rel) = memchr::memchr(b'\n', bytes) {
                    let nl_abs = pos + rel;
                    let ends_crlf = if rel > 0 {
                        bytes[rel - 1] == b'\r'
                    } else {
                        prev_was_cr
                    };
                    line_end = if ends_crlf && nl_abs > line_start {
                        nl_abs - 1
                    } else {
                        nl_abs
                    };
                    break;
                }
                prev_was_cr = bytes.last() == Some(&b'\r');
                pos += bytes.len();
            }
        }

        if line_end < line_start {
            line_end = line_start;
        }
        Ok(ByteOffset(line_start)..ByteOffset(line_end))
    }

    /// Converte `offset` para `(Point, is_exact)` de forma estritamente não-bloqueante:
    /// - Se o prefixo até `offset` já estiver indexado, retorna `(exact_point, true)`.
    /// - Caso contrário (Tier 2 em indexação), estima `row` proporcionalmente por
    ///   `offset / total_bytes` sobre [`Self::estimated_line_count`] e calcula `col_byte`
    ///   localmente via [`Self::try_local_line_range_at`], retornando `(est_point, false)`
    ///   sem jamais ler o arquivo inteiro na thread chamadora.
    pub fn try_estimate_point_for_byte(&self, offset: ByteOffset) -> io::Result<(Point, bool)> {
        let clamped = ByteOffset(offset.0.min(self.len()));
        if let Some(exact) = self.try_byte_to_point_if_indexed(clamped)? {
            return Ok((exact, true));
        }

        let est_total = self.estimated_line_count();
        let max_row = est_total.saturating_sub(1);
        let frac = (clamped.0 as f64) / (self.len().max(1) as f64);
        let est_row = (frac * f64::from(max_row))
            .round()
            .clamp(0.0, f64::from(max_row)) as u32;
        let local_line = self.try_local_line_range_at(clamped, 4096)?;
        let col_byte = clamped
            .0
            .saturating_sub(local_line.start.0)
            .min(u32::MAX as usize) as u32;
        Ok((Point::new(est_row, col_byte), false))
    }

    /// Converte um [`Point`] (`row`, `col_byte`) em [`ByteOffset`] em $O(\log N)$
    /// com indexação sob demanda transparente caso a linha alvo esteja em peças
    /// Tier 2 ainda não indexadas pelo worker em background.
    pub fn try_point_to_byte(&self, point: Point) -> io::Result<ByteOffset> {
        let root_ref = self.active_root();
        let root = root_ref.as_root();
        let total = root.summary();
        if root.is_fully_indexed() && point.row > total.lines {
            return Ok(ByteOffset(total.bytes));
        }

        let (mut cur_bytes, mut cur_row, mut cur_col) = (0usize, 0u32, 0u32);
        Ok(find_target_in_root(
            root,
            CoordTarget::Byte(point),
            &mut cur_bytes,
            &mut cur_row,
            &mut cur_col,
            self.storage.as_deref(),
        )?
        .unwrap_or(ByteOffset(total.bytes)))
    }

    /// Converte um [`Point`] (`row`, `col_byte`) em [`ByteOffset`] em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_point_to_byte`].
    pub fn point_to_byte(&self, point: Point) -> ByteOffset {
        self.try_point_to_byte(point)
            .expect("falha em point_to_byte; use try_point_to_byte para Tier 2")
    }

    /// Converte um [`ByteOffset`] em [`PointUtf16`] (`row`, `col_utf16`) em
    /// $O(\log N)$, indexando sob demanda peças Tier 2 ainda pendentes.
    pub fn try_byte_to_point_utf16(&self, offset: ByteOffset) -> io::Result<PointUtf16> {
        let root_ref = self.active_root();
        let (row, _, col_utf16) =
            walk_offset_metrics(root_ref.as_root(), self.storage.as_deref(), offset, true)?
                .expect("walk com allow_io_resolve=true sempre resolve");
        Ok(PointUtf16::new(row, col_utf16))
    }

    /// Converte um [`ByteOffset`] em [`PointUtf16`] (`row`, `col_utf16`) em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_byte_to_point_utf16`].
    pub fn byte_to_point_utf16(&self, offset: ByteOffset) -> PointUtf16 {
        self.try_byte_to_point_utf16(offset)
            .expect("falha em byte_to_point_utf16; use try_byte_to_point_utf16 para Tier 2")
    }

    /// Converte um [`PointUtf16`] (`row`, `col_utf16`) em [`ByteOffset`] em
    /// $O(\log N)$, indexando sob demanda peças Tier 2 ainda pendentes.
    pub fn try_point_utf16_to_byte(&self, point: PointUtf16) -> io::Result<ByteOffset> {
        let root_ref = self.active_root();
        let root = root_ref.as_root();
        let total = root.summary();
        if root.is_fully_indexed() && point.row > total.lines {
            return Ok(ByteOffset(total.bytes));
        }

        let (mut cur_bytes, mut cur_row, mut cur_col_utf16) = (0usize, 0u32, 0u32);
        Ok(find_target_in_root(
            root,
            CoordTarget::Utf16(point),
            &mut cur_bytes,
            &mut cur_row,
            &mut cur_col_utf16,
            self.storage.as_deref(),
        )?
        .unwrap_or(ByteOffset(total.bytes)))
    }

    /// Converte um [`PointUtf16`] (`row`, `col_utf16`) em [`ByteOffset`] em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_point_utf16_to_byte`].
    pub fn point_utf16_to_byte(&self, point: PointUtf16) -> ByteOffset {
        self.try_point_utf16_to_byte(point)
            .expect("falha em point_utf16_to_byte; use try_point_utf16_to_byte para Tier 2")
    }

    /// Retorna a quantidade de linhas lógicas atualmente conhecidas (`summary().lines + 1`)
    /// em $O(1)$.
    ///
    /// Um documento vazio possui exatamente 1 linha lógica vazia (`row = 0`).
    #[inline]
    pub fn line_count(&self) -> u32 {
        self.summary().lines.saturating_add(1)
    }

    /// Retorna o intervalo de bytes `[line_start, line_end)` da linha lógica `row`
    /// (excluindo o terminador `\n` ou `\r\n`) em $O(\log N)$, sem jamais varrer ou
    /// materializar o conteúdo da linha.
    ///
    /// Se `row` estiver além da última linha do documento, retorna `len..len`.
    pub fn try_line_byte_range(&self, row: u32) -> io::Result<Range<ByteOffset>> {
        let total_len = self.len();
        if total_len == 0 {
            return Ok(ByteOffset::ZERO..ByteOffset::ZERO);
        }

        let fully_indexed = self.is_fully_indexed();
        let total_lines = self.summary().lines;
        if fully_indexed && row == 0 && total_lines == 0 {
            return Ok(ByteOffset::ZERO..ByteOffset(total_len));
        }

        let start = if row == 0 {
            ByteOffset::ZERO
        } else {
            self.try_point_to_byte(Point::new(row, 0))?
        };

        let next_start = if fully_indexed && row >= total_lines {
            ByteOffset(total_len)
        } else {
            self.try_point_to_byte(Point::new(row.saturating_add(1), 0))?
        };

        if next_start <= start {
            return Ok(start..start);
        }

        // Invariante 4: `\r\n` nunca é dividido entre folhas ou peças adjacentes,
        // portanto basta inspecionar os últimos 2 bytes do chunk encerrado em `next_start`.
        let (chunk, _) = self.try_chunk_ending_at(next_start.0)?;
        let bytes = chunk.as_bytes();
        let end = if bytes.ends_with(b"\n") {
            if bytes.ends_with(b"\r\n") && next_start.0 >= start.0 + 2 {
                next_start.0 - 2
            } else {
                next_start.0 - 1
            }
        } else {
            next_start.0
        };

        Ok(start..ByteOffset(end))
    }

    /// Retorna o intervalo de bytes `[line_start, line_end)` da linha lógica `row`
    /// (excluindo `\n`/`\r\n`) em $O(\log N)$.
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_line_byte_range`].
    pub fn line_byte_range(&self, row: u32) -> Range<ByteOffset> {
        self.try_line_byte_range(row)
            .expect("falha em line_byte_range; use try_line_byte_range para Tier 2")
    }

    /// Calcula a indentação visual inicial da linha `row` lendo **no máximo**
    /// `max_bytes` bytes a partir do início da linha, com **zero alocações** e
    /// imunidade total a linhas gigantes (ex.: 50 MiB sem `\n`).
    ///
    /// Retorna `(indent_cols, is_blank)`:
    /// - `indent_cols`: largura acumulada de espaços (`+1`) e tabulações (`\t`
    ///   alinhando ao próximo múltiplo de 4) até o primeiro byte não-whitespace;
    /// - `is_blank`: `true` somente quando todos os bytes da linha (até o fim da
    ///   linha, sem atingir o teto `max_bytes` prematuramente) são espaços/tabs.
    pub fn try_line_indent_bounded(
        &self,
        row: u32,
        max_bytes: usize,
    ) -> io::Result<(u32, bool)> {
        let line_range = self.try_line_byte_range(row)?;
        let line_len = line_range.end.0.saturating_sub(line_range.start.0);
        if line_len == 0 {
            return Ok((0, true));
        }
        if max_bytes == 0 {
            return Ok((0, false));
        }

        let scan_len = line_len.min(max_bytes);
        let scan_end =
            self.try_floor_char_boundary(ByteOffset(line_range.start.0 + scan_len))?;
        let mut indent_cols = 0u32;

        for chunk in self.try_chunks_in_range(line_range.start..scan_end)? {
            let chunk = chunk?;
            for &b in chunk.as_bytes() {
                match b {
                    b' ' => indent_cols = indent_cols.saturating_add(1),
                    b'\t' => {
                        let rem = indent_cols % 4;
                        indent_cols = indent_cols.saturating_add(4 - rem);
                    }
                    _ => return Ok((indent_cols, false)),
                }
            }
        }

        // A linha só é considerada totalmente em branco se toda ela coube na janela
        // analisada sem encontrar nenhum caractere não-whitespace.
        Ok((indent_cols, scan_end == line_range.end))
    }

    /// Calcula a indentação visual inicial da linha `row` lendo no máximo
    /// `max_bytes` bytes (tipicamente `128`).
    ///
    /// Para tratamento de erros de I/O em Tier 2, prefira [`Self::try_line_indent_bounded`].
    pub fn line_indent_bounded(&self, row: u32, max_bytes: usize) -> (u32, bool) {
        self.try_line_indent_bounded(row, max_bytes)
            .expect("falha em line_indent_bounded; use try_line_indent_bounded para Tier 2")
    }

    /// Retorna a maior fronteira UTF-8 válida `<= offset` (limitada a `self.len()`)
    /// em $O(\log N)$ sem ler além da folha/peça contendo `offset`.
    pub fn try_floor_char_boundary(&self, offset: ByteOffset) -> io::Result<ByteOffset> {
        self.snap_char_boundary(offset, false)
    }

    /// Retorna a menor fronteira UTF-8 válida `>= offset` (limitada a `self.len()`)
    /// em $O(\log N)$ sem ler além da folha/peça contendo `offset`.
    pub fn try_ceil_char_boundary(&self, offset: ByteOffset) -> io::Result<ByteOffset> {
        self.snap_char_boundary(offset, true)
    }

    fn snap_char_boundary(&self, offset: ByteOffset, ceil: bool) -> io::Result<ByteOffset> {
        let total = self.len();
        if offset.0 == 0 {
            return Ok(ByteOffset::ZERO);
        }
        if offset.0 >= total {
            return Ok(ByteOffset(total));
        }

        let (leaf, local) = find_leaf_at(&self.root, offset.0);
        match leaf {
            LeafNode::Inline { .. } => {
                let s = leaf.as_inline_str().expect("variante Inline");
                let chunk_start = offset.0 - local;
                let mut pos = local;
                if ceil {
                    while pos < s.len() && !s.is_char_boundary(pos) {
                        pos += 1;
                    }
                } else {
                    while pos > 0 && !s.is_char_boundary(pos) {
                        pos -= 1;
                    }
                }
                Ok(ByteOffset(chunk_start + pos))
            }
            LeafNode::FilePieces { pieces, .. } => {
                let (piece, piece_local) = find_piece_in_slice(pieces, local);
                let storage = self.require_storage()?;
                let snapped = if ceil {
                    storage.ceil_piece_char_boundary(piece, piece_local)?
                } else {
                    storage.floor_piece_char_boundary(piece, piece_local)?
                };
                Ok(ByteOffset(offset.0 - piece_local + snapped))
            }
        }
    }

    /// Anexa em `out` exclusivamente os bytes contidos na janela limitada `range`.
    ///
    /// Utilizado internamente por `edit/` e `layout/` apenas sobre fatias
    /// comprovadamente limitadas (`viewport_width + overscan`, segmentos de 4 KiB
    /// ou janelas locais de 512 B).
    pub(crate) fn try_extract_bounded_str(
        &self,
        range: Range<ByteOffset>,
        out: &mut String,
    ) -> io::Result<()> {
        if range.start == range.end {
            return Ok(());
        }
        out.reserve(range.end.0 - range.start.0);
        for chunk in self.try_chunks_in_range(range)? {
            let chunk = chunk?;
            out.push_str(chunk.as_str());
        }
        Ok(())
    }
}
