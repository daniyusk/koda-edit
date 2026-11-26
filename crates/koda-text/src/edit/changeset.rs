//! Operação canônica [`ChangeSet`], composição, inversão, aplicação em passagem
//! única e emissão determinística de [`TextEditEvent`].

use core::ops::Range as ByteRange;

use compact_str::CompactString;

use crate::tree::{ByteOffset, Point, PointUtf16, TextBuffer};

use super::EditError;

/// Operação elementar de um [`ChangeSet`] canônico.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Operation {
    /// Mantém `n` bytes inalterados do documento de origem.
    Retain(usize),
    /// Remove `n` bytes do documento de origem.
    Delete(usize),
    /// Insere `text` no documento de destino.
    Insert(CompactString),
}

/// Afinidade utilizada ao projetar um [`ByteOffset`] através de um [`ChangeSet`]
/// quando o deslocamento coincide com uma inserção ou remoção.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Assoc {
    /// Posiciona antes do texto inserido (ou no início da região substituída).
    Before,
    /// Posiciona após o texto inserido (ou no fim da região substituída).
    After,
}

/// Evento incremental emitido determinísticamente para cada hunk aplicado em
/// uma transação, pronto para alimentar `tree_sitter::InputEdit` e LSP `didChange`.
///
/// Quando uma transação multi-cursor emite múltiplos eventos no mesmo vetor,
/// cada evento descreve as coordenadas no estado do documento imediatamente
/// após a aplicação do evento anterior (ordem sequencial crescente).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEditEvent {
    /// Deslocamento inicial em bytes UTF-8 da edição.
    pub start_byte: ByteOffset,
    /// Deslocamento final antigo em bytes UTF-8 (antes da edição).
    pub old_end_byte: ByteOffset,
    /// Deslocamento final novo em bytes UTF-8 (após a edição).
    pub new_end_byte: ByteOffset,
    /// Coordenada `(row, col_byte)` inicial da edição.
    pub start_point: Point,
    /// Coordenada `(row, col_byte)` final antiga (antes da edição).
    pub old_end_point: Point,
    /// Coordenada `(row, col_byte)` final nova (após a edição).
    pub new_end_point: Point,
    /// Coordenada `(row, col_utf16)` inicial para sincronização LSP.
    pub start_utf16: PointUtf16,
    /// Coordenada `(row, col_utf16)` final antiga para sincronização LSP.
    pub old_end_utf16: PointUtf16,
    /// Texto UTF-8 inserido neste hunk (vazio em deleções puras).
    pub inserted_text: CompactString,
}

/// Construtor incremental que garante a forma canônica de [`ChangeSet`]:
///
/// 1. Operações de tamanho zero (`Retain(0)`, `Delete(0)`, `Insert("")`) são omitidas.
/// 2. Operações adjacentes da mesma variante são fundidas.
/// 3. Em substituições adjacentes, `Delete` precede sempre `Insert`.
#[derive(Debug, Default, Clone)]
pub struct ChangeSetBuilder {
    ops: Vec<Operation>,
    len_before: usize,
    len_after: usize,
}

impl ChangeSetBuilder {
    /// Cria um construtor vazio.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Cria um construtor com capacidade pré-alocada para `cap` operações.
    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            ops: Vec::with_capacity(cap),
            len_before: 0,
            len_after: 0,
        }
    }

    /// Mantém `n` bytes inalterados.
    #[inline]
    pub fn retain(&mut self, n: usize) -> &mut Self {
        if n == 0 {
            return self;
        }
        self.len_before += n;
        self.len_after += n;
        if let Some(Operation::Retain(prev)) = self.ops.last_mut() {
            *prev += n;
        } else {
            self.ops.push(Operation::Retain(n));
        }
        self
    }

    /// Remove `n` bytes do documento de origem, mantendo a ordem canônica
    /// `Delete` antes de `Insert`.
    #[inline]
    pub fn delete(&mut self, n: usize) -> &mut Self {
        if n == 0 {
            return self;
        }
        self.len_before += n;
        let trailing_insert = if matches!(self.ops.last(), Some(Operation::Insert(_))) {
            self.ops.pop()
        } else {
            None
        };

        if let Some(Operation::Delete(prev)) = self.ops.last_mut() {
            *prev += n;
        } else {
            self.ops.push(Operation::Delete(n));
        }

        if let Some(ins) = trailing_insert {
            self.ops.push(ins);
        }
        self
    }

    /// Insere `text` no documento de destino.
    #[inline]
    pub fn insert(&mut self, text: &str) -> &mut Self {
        if text.is_empty() {
            return self;
        }
        self.len_after += text.len();
        if let Some(Operation::Insert(prev)) = self.ops.last_mut() {
            prev.push_str(text);
        } else {
            self.ops.push(Operation::Insert(CompactString::new(text)));
        }
        self
    }

    /// Insere um [`CompactString`] já construído sem realocar quando possível.
    #[inline]
    pub fn insert_compact(&mut self, text: CompactString) -> &mut Self {
        if text.is_empty() {
            return self;
        }
        self.len_after += text.len();
        if let Some(Operation::Insert(prev)) = self.ops.last_mut() {
            prev.push_str(&text);
        } else {
            self.ops.push(Operation::Insert(text));
        }
        self
    }

    /// Finaliza e retorna o [`ChangeSet`] canônico.
    #[inline]
    pub fn finish(self) -> ChangeSet {
        ChangeSet {
            ops: self.ops,
            len_before: self.len_before,
            len_after: self.len_after,
        }
    }
}

/// Representação canônica, composável e invertível de uma transformação de texto.
///
/// Opera exclusivamente sobre comprimentos em bytes UTF-8 (`ByteOffset`), sem
/// jamais reter snapshots da B+ Tree (Invariante 6).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChangeSet {
    ops: Vec<Operation>,
    len_before: usize,
    len_after: usize,
}

impl ChangeSet {
    /// Cria um [`ChangeSet`] identidade para um documento de `doc_len` bytes.
    #[inline]
    pub fn identity(doc_len: usize) -> Self {
        let mut builder = ChangeSetBuilder::with_capacity(usize::from(doc_len > 0));
        builder.retain(doc_len);
        builder.finish()
    }

    /// Constrói um [`ChangeSet`] a partir de uma lista de substituições
    /// `(intervalo_bytes, texto_inserido)` sobre um documento de `doc_len` bytes.
    ///
    /// As edições são ordenadas por `(start, end)` e validadas contra limites
    /// e sobreposições, eliminando qualquer risco de *underflow* de índice.
    pub fn from_edits<'a, I>(doc_len: usize, edits: I) -> Result<Self, EditError>
    where
        I: IntoIterator<Item = (ByteRange<ByteOffset>, &'a str)>,
    {
        let mut sorted: Vec<(ByteRange<ByteOffset>, &'a str)> = edits.into_iter().collect();
        sorted.sort_by_key(|(r, _)| (r.start, r.end));

        let mut builder = ChangeSetBuilder::with_capacity(sorted.len() * 3 + 1);
        let mut cursor = 0usize;

        for (range, text) in sorted {
            if range.start > range.end {
                return Err(EditError::InvalidRange {
                    start: range.start,
                    end: range.end,
                });
            }
            if range.end.0 > doc_len {
                return Err(EditError::OutOfBounds {
                    offset: range.end,
                    len: doc_len,
                });
            }
            if range.start.0 < cursor {
                return Err(EditError::OverlappingEdits {
                    prev_end: ByteOffset(cursor),
                    next_start: range.start,
                });
            }

            builder.retain(range.start.0 - cursor);
            builder.delete(range.end.0 - range.start.0);
            builder.insert(text);
            cursor = range.end.0;
        }

        builder.retain(doc_len - cursor);
        Ok(builder.finish())
    }

    /// Retorna as operações canônicas deste [`ChangeSet`].
    #[inline]
    pub fn ops(&self) -> &[Operation] {
        &self.ops
    }

    /// Comprimento esperado do documento de entrada (em bytes UTF-8).
    #[inline]
    pub const fn len_before(&self) -> usize {
        self.len_before
    }

    /// Comprimento resultante do documento de saída (em bytes UTF-8).
    #[inline]
    pub const fn len_after(&self) -> usize {
        self.len_after
    }

    /// Retorna `true` se este [`ChangeSet`] não realiza nenhuma inserção nem deleção.
    #[inline]
    pub fn is_identity(&self) -> bool {
        self.ops
            .iter()
            .all(|op| matches!(op, Operation::Retain(_)))
    }

    /// Retorna `true` se o [`ChangeSet`] contém apenas inserções (além de `Retain`).
    #[inline]
    pub fn is_pure_insert(&self) -> bool {
        let mut has_insert = false;
        for op in &self.ops {
            match op {
                Operation::Retain(_) => {}
                Operation::Delete(_) => return false,
                Operation::Insert(_) => has_insert = true,
            }
        }
        has_insert
    }

    /// Retorna `true` se o [`ChangeSet`] contém apenas deleções (além de `Retain`).
    #[inline]
    pub fn is_pure_delete(&self) -> bool {
        let mut has_delete = false;
        for op in &self.ops {
            match op {
                Operation::Retain(_) => {}
                Operation::Delete(_) => has_delete = true,
                Operation::Insert(_) => return false,
            }
        }
        has_delete
    }

    /// Retorna `true` se qualquer `Insert` deste [`ChangeSet`] contém `\n` ou `\r`.
    #[inline]
    pub fn inserts_newline(&self) -> bool {
        self.ops.iter().any(|op| match op {
            Operation::Insert(s) => s.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r'),
            _ => false,
        })
    }

    /// Compõe `self` (aplicado primeiro) seguido de `other` (aplicado depois) em
    /// um único [`ChangeSet`] canônico equivalente.
    ///
    /// Propriedade algébrica: `apply(apply(doc, self), other) == apply(doc, self.compose(other))`.
    pub fn compose(&self, other: &Self) -> Result<Self, EditError> {
        if self.len_after != other.len_before {
            return Err(EditError::LengthMismatch {
                expected: self.len_after,
                actual: other.len_before,
            });
        }

        let mut builder = ChangeSetBuilder::with_capacity(self.ops.len() + other.ops.len());
        let mut iter_a = self.ops.iter();
        let mut iter_b = other.ops.iter();
        let mut cur_a = iter_a.next().map(OpSlice::from_op);
        let mut cur_b = iter_b.next().map(OpSlice::from_op);

        loop {
            match (cur_a, cur_b) {
                (Some(OpSlice::Delete(n)), _) => {
                    builder.delete(n);
                    cur_a = iter_a.next().map(OpSlice::from_op);
                }
                (_, Some(OpSlice::Insert(s))) => {
                    builder.insert(s);
                    cur_b = iter_b.next().map(OpSlice::from_op);
                }
                (None, None) => break,
                (Some(OpSlice::Retain(na)), Some(OpSlice::Retain(nb))) => {
                    let take = na.min(nb);
                    builder.retain(take);
                    cur_a = advance_retain(na, take, &mut iter_a);
                    cur_b = advance_retain(nb, take, &mut iter_b);
                }
                (Some(OpSlice::Retain(na)), Some(OpSlice::Delete(nb))) => {
                    let take = na.min(nb);
                    builder.delete(take);
                    cur_a = advance_retain(na, take, &mut iter_a);
                    cur_b = advance_delete(nb, take, &mut iter_b);
                }
                (Some(OpSlice::Insert(sa)), Some(OpSlice::Retain(nb))) => {
                    let take = sa.len().min(nb);
                    if !sa.is_char_boundary(take) {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(take),
                        });
                    }
                    builder.insert(&sa[..take]);
                    cur_a = advance_insert(sa, take, &mut iter_a);
                    cur_b = advance_retain(nb, take, &mut iter_b);
                }
                (Some(OpSlice::Insert(sa)), Some(OpSlice::Delete(nb))) => {
                    let take = sa.len().min(nb);
                    if !sa.is_char_boundary(take) {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(take),
                        });
                    }
                    // Inserção de `self` cancelada pela deleção de `other`.
                    cur_a = advance_insert(sa, take, &mut iter_a);
                    cur_b = advance_delete(nb, take, &mut iter_b);
                }
                _ => {
                    return Err(EditError::LengthMismatch {
                        expected: self.len_after,
                        actual: other.len_before,
                    });
                }
            }
        }

        Ok(builder.finish())
    }

    /// Calcula o [`ChangeSet`] inverso exato de `self` em relação ao documento
    /// `before` (estado anterior à aplicação), copiando apenas os trechos
    /// deletados para [`CompactString`] sem reter snapshots da B+ Tree.
    pub fn invert(&self, before: &TextBuffer) -> Result<Self, EditError> {
        if self.len_before != before.len() {
            return Err(EditError::LengthMismatch {
                expected: self.len_before,
                actual: before.len(),
            });
        }

        let mut builder = ChangeSetBuilder::with_capacity(self.ops.len());
        let mut pos = 0usize;

        for op in &self.ops {
            match op {
                Operation::Retain(n) => {
                    builder.retain(*n);
                    pos += *n;
                }
                Operation::Delete(n) => {
                    let start = ByteOffset(pos);
                    let end = ByteOffset(pos + *n);
                    if !before.try_is_char_boundary(start)? {
                        return Err(EditError::InvalidUtf8Boundary { offset: start });
                    }
                    if !before.try_is_char_boundary(end)? {
                        return Err(EditError::InvalidUtf8Boundary { offset: end });
                    }
                    let mut deleted = CompactString::with_capacity(*n);
                    for chunk in before.try_chunks_in_range(start..end)? {
                        let chunk = chunk?;
                        deleted.push_str(chunk.as_str());
                    }
                    builder.insert_compact(deleted);
                    pos += *n;
                }
                Operation::Insert(text) => {
                    builder.delete(text.len());
                }
            }
        }

        Ok(builder.finish())
    }

    /// Projeta um [`ByteOffset`] do documento anterior para o documento posterior
    /// segundo a afinidade `assoc`.
    pub fn map_offset(&self, offset: ByteOffset, assoc: Assoc) -> ByteOffset {
        let mut target = offset.0.min(self.len_before);
        let mut old_pos = 0usize;
        let mut new_pos = 0usize;

        for op in &self.ops {
            match op {
                Operation::Retain(n) => {
                    if target < old_pos + *n || (target == old_pos + *n && assoc == Assoc::Before) {
                        return ByteOffset(new_pos + (target - old_pos));
                    }
                    old_pos += *n;
                    new_pos += *n;
                }
                Operation::Delete(n) => {
                    if target <= old_pos + *n {
                        if assoc == Assoc::Before {
                            return ByteOffset(new_pos);
                        }
                        // Com `Assoc::After`, uma posição dentro ou no fim de uma
                        // deleção acompanha qualquer `Insert` imediatamente adjacente.
                        old_pos += *n;
                        target = old_pos;
                    } else {
                        old_pos += *n;
                    }
                }
                Operation::Insert(text) => {
                    if target == old_pos && assoc == Assoc::Before {
                        return ByteOffset(new_pos);
                    }
                    new_pos += text.len();
                }
            }
        }

        ByteOffset(new_pos)
    }

    /// Aplica este [`ChangeSet`] sobre `buffer` em passagem única ordenada,
    /// retornando os [`TextEditEvent`] emitidos determinísticamente.
    ///
    /// Em caso de erro (fronteira UTF-8 inválida ou falha de I/O no Tier 2),
    /// restaura o estado anterior de `buffer` em $O(1)$ via snapshot CoW
    /// efêmero (garantia forte de atomicidade).
    pub fn apply(&self, buffer: &mut TextBuffer) -> Result<Vec<TextEditEvent>, EditError> {
        if self.len_before != buffer.len() {
            return Err(EditError::LengthMismatch {
                expected: self.len_before,
                actual: buffer.len(),
            });
        }

        if self.is_identity() {
            return Ok(Vec::new());
        }

        // Valida todas as fronteiras UTF-8 antes de qualquer mutação.
        let mut check_pos = 0usize;
        for op in &self.ops {
            match op {
                Operation::Retain(n) => check_pos += *n,
                Operation::Delete(n) => {
                    let start = ByteOffset(check_pos);
                    let end = ByteOffset(check_pos + *n);
                    if !buffer.try_is_char_boundary(start)? {
                        return Err(EditError::InvalidUtf8Boundary { offset: start });
                    }
                    if !buffer.try_is_char_boundary(end)? {
                        return Err(EditError::InvalidUtf8Boundary { offset: end });
                    }
                    check_pos += *n;
                }
                Operation::Insert(_) => {
                    let start = ByteOffset(check_pos);
                    if !buffer.try_is_char_boundary(start)? {
                        return Err(EditError::InvalidUtf8Boundary { offset: start });
                    }
                }
            }
        }

        // Snapshot CoW O(1) efêmero usado exclusivamente para rollback em caso de erro de I/O.
        let rollback = buffer.clone();
        match self.apply_validated_inner(buffer) {
            Ok(events) => Ok(events),
            Err(err) => {
                *buffer = rollback;
                Err(err)
            }
        }
    }

    fn apply_validated_inner(
        &self,
        buffer: &mut TextBuffer,
    ) -> Result<Vec<TextEditEvent>, EditError> {
        let mut events = Vec::new();
        let mut cur_offset = 0usize;
        let mut idx = 0usize;

        while idx < self.ops.len() {
            match &self.ops[idx] {
                Operation::Retain(n) => {
                    cur_offset += *n;
                    idx += 1;
                }
                Operation::Delete(del_len) => {
                    let inserted = match self.ops.get(idx + 1) {
                        Some(Operation::Insert(text)) => {
                            idx += 2;
                            text.clone()
                        }
                        _ => {
                            idx += 1;
                            CompactString::default()
                        }
                    };
                    let event = apply_hunk(buffer, cur_offset, *del_len, inserted)?;
                    cur_offset = event.new_end_byte.0;
                    events.push(event);
                }
                Operation::Insert(text) => {
                    let event = apply_hunk(buffer, cur_offset, 0, text.clone())?;
                    cur_offset = event.new_end_byte.0;
                    events.push(event);
                    idx += 1;
                }
            }
        }

        Ok(events)
    }
}

fn apply_hunk(
    buffer: &mut TextBuffer,
    cur_offset: usize,
    del_len: usize,
    inserted_text: CompactString,
) -> Result<TextEditEvent, EditError> {
    let start_byte = ByteOffset(cur_offset);
    let old_end_byte = ByteOffset(cur_offset + del_len);
    let new_end_byte = ByteOffset(cur_offset + inserted_text.len());

    let start_point = buffer.try_byte_to_point(start_byte)?;
    let old_end_point = if del_len == 0 {
        start_point
    } else {
        buffer.try_byte_to_point(old_end_byte)?
    };
    let start_utf16 = buffer.try_byte_to_point_utf16(start_byte)?;
    let old_end_utf16 = if del_len == 0 {
        start_utf16
    } else {
        buffer.try_byte_to_point_utf16(old_end_byte)?
    };

    if del_len > 0 {
        buffer.try_remove(start_byte..old_end_byte)?;
    }
    if !inserted_text.is_empty() {
        buffer.try_insert(start_byte, &inserted_text)?;
    }

    let new_end_point = if inserted_text.is_empty() {
        start_point
    } else {
        buffer.try_byte_to_point(new_end_byte)?
    };

    Ok(TextEditEvent {
        start_byte,
        old_end_byte,
        new_end_byte,
        start_point,
        old_end_point,
        new_end_point,
        start_utf16,
        old_end_utf16,
        inserted_text,
    })
}

#[derive(Clone, Copy)]
enum OpSlice<'a> {
    Retain(usize),
    Delete(usize),
    Insert(&'a str),
}

impl<'a> OpSlice<'a> {
    #[inline]
    fn from_op(op: &'a Operation) -> Self {
        match op {
            Operation::Retain(n) => Self::Retain(*n),
            Operation::Delete(n) => Self::Delete(*n),
            Operation::Insert(s) => Self::Insert(s.as_str()),
        }
    }
}

#[inline]
fn advance_retain<'a>(
    rem: usize,
    take: usize,
    iter: &mut core::slice::Iter<'a, Operation>,
) -> Option<OpSlice<'a>> {
    if rem > take {
        Some(OpSlice::Retain(rem - take))
    } else {
        iter.next().map(OpSlice::from_op)
    }
}

#[inline]
fn advance_delete<'a>(
    rem: usize,
    take: usize,
    iter: &mut core::slice::Iter<'a, Operation>,
) -> Option<OpSlice<'a>> {
    if rem > take {
        Some(OpSlice::Delete(rem - take))
    } else {
        iter.next().map(OpSlice::from_op)
    }
}

#[inline]
fn advance_insert<'a>(
    rem: &'a str,
    take: usize,
    iter: &mut core::slice::Iter<'a, Operation>,
) -> Option<OpSlice<'a>> {
    if rem.len() > take {
        Some(OpSlice::Insert(&rem[take..]))
    } else {
        iter.next().map(OpSlice::from_op)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_builder_orders_delete_before_insert_and_merges() {
        let mut b = ChangeSetBuilder::new();
        b.retain(0)
            .retain(2)
            .retain(3)
            .insert("ab")
            .delete(1)
            .insert("cd")
            .delete(2)
            .retain(4);
        let cs = b.finish();
        assert_eq!(
            cs.ops(),
            &[
                Operation::Retain(5),
                Operation::Delete(3),
                Operation::Insert(CompactString::new("abcd")),
                Operation::Retain(4),
            ]
        );
        assert_eq!(cs.len_before(), 12);
        assert_eq!(cs.len_after(), 13);
    }

    #[test]
    fn compose_and_invert_preserve_semantics_with_multibyte_utf8() {
        let raw = "olá 🦀 mundo\r\nsegunda linha";
        let crab_start = raw.find('🦀').expect("crab");
        let crab_end = crab_start + '🦀'.len_utf8();
        let cr_start = raw.find('\r').expect("cr");
        let original = TextBuffer::from_str(raw);
        let cs1 = ChangeSet::from_edits(
            original.len(),
            [
                (ByteOffset(crab_start)..ByteOffset(crab_end), "🚀"),
                (ByteOffset(cr_start)..ByteOffset(cr_start), "!"),
            ],
        )
        .expect("cs1");

        let inv1 = cs1.invert(&original).expect("inv1");

        let mut step_by_step = original.clone();
        let events1 = cs1.apply(&mut step_by_step).expect("apply cs1");
        assert_eq!(step_by_step.to_string(), "olá 🚀 mundo!\r\nsegunda linha");
        assert_eq!(events1.len(), 2);

        let mid = step_by_step.to_string();
        let mundo_start = mid.find("mundo").expect("mundo");
        let mundo_end = mundo_start + "mundo".len();
        let cs2 = ChangeSet::from_edits(
            step_by_step.len(),
            [
                (ByteOffset(0)..ByteOffset(crab_start), "oi "),
                (ByteOffset(mundo_start)..ByteOffset(mundo_end), "koda"),
            ],
        )
        .expect("cs2");

        let composed = cs1.compose(&cs2).expect("compose");

        cs2.apply(&mut step_by_step).expect("apply cs2");

        let mut direct = original.clone();
        composed.apply(&mut direct).expect("apply composed");
        assert_eq!(direct.to_string(), step_by_step.to_string());

        // Round-trip invert on cs1.
        let mut reverted = original.clone();
        cs1.apply(&mut reverted).expect("apply");
        inv1.apply(&mut reverted).expect("invert");
        assert_eq!(reverted.to_string(), original.to_string());
    }

    #[test]
    fn text_edit_event_reports_exact_points_and_utf16_for_emojis() {
        let mut buf = TextBuffer::from_str("a😀b\nc");
        // "a" = 1B / 1 utf16, "😀" = 4B / 2 utf16, "b" = 1B / 1 utf16.
        let cs = ChangeSet::from_edits(buf.len(), [(ByteOffset(1)..ByteOffset(5), "🦀\nx")])
            .expect("cs");
        let events = cs.apply(&mut buf).expect("apply");
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.start_byte, ByteOffset(1));
        assert_eq!(ev.old_end_byte, ByteOffset(5));
        assert_eq!(ev.new_end_byte, ByteOffset(7));
        assert_eq!(ev.start_point, Point::new(0, 1));
        assert_eq!(ev.old_end_point, Point::new(0, 5));
        assert_eq!(ev.new_end_point, Point::new(1, 1));
        assert_eq!(ev.start_utf16, PointUtf16::new(0, 1));
        assert_eq!(ev.old_end_utf16, PointUtf16::new(0, 3));
        assert_eq!(ev.inserted_text, "🦀\nx");
    }
}
