//! Operação canônica [`ChangeSet`], composição, inversão, aplicação em passagem
//! única e emissão determinística de [`TextEditEvent`].

use core::ops::Range as ByteRange;
use std::sync::Arc;
use std::time::Instant;

use compact_str::CompactString;

use crate::layout::BufferSnapshot;
use crate::marks::{MarkTree, MarkUndoDelta};
use crate::storage::{BackingStore, write_str_chunks_to_spill};
use crate::tree::{ByteOffset, Point, PointUtf16, TextBuffer};

use super::EditError;
use super::history::{EditKind, History, RevisionId};
use super::selection::SelectionSet;

/// Limiar padrão em bytes acima do qual uma deleção em [`ChangeSet::invert`]
/// deixa de ser materializada em `CompactString` e passa a ser representada por
/// uma fatia imutável CoW ([`SnapshotSlice`]) em $O(1)$ (`64 KiB`).
pub const MAX_UNDO_INLINE_DELETE_BYTES: usize = 64 * 1024;

/// Limiar de hunks a partir do qual [`ChangeSet::apply`] delega automaticamente
/// para `apply_bulk_single_pass` em passagem única linear (`H > 16`).
const BULK_APPLY_HUNK_THRESHOLD: usize = 16;

/// Fatia imutável *Copy-on-Write* referenciando um intervalo de bytes UTF-8
/// válidos em um [`BufferSnapshot`] compartilhado por revisão (`Arc`), sem
/// materializar o texto em `String` contígua.
#[derive(Debug, Clone)]
pub struct SnapshotSlice {
    /// Snapshot CoW imutável compartilhado via `Arc<BufferSnapshot>` por toda a revisão.
    pub snapshot: Arc<BufferSnapshot>,
    /// Intervalo de bytes UTF-8 válidos `[start, end)` dentro de `snapshot`.
    pub range: ByteRange<usize>,
}

impl SnapshotSlice {
    /// Cria uma nova fatia CoW imutável sobre `snapshot[range]`.
    #[inline]
    pub fn new(snapshot: Arc<BufferSnapshot>, range: ByteRange<usize>) -> Self {
        Self { snapshot, range }
    }

    /// Comprimento em bytes UTF-8 desta fatia.
    #[inline]
    pub const fn len(&self) -> usize {
        self.range.end.saturating_sub(self.range.start)
    }

    /// Retorna `true` se o intervalo da fatia é vazio.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.range.start >= self.range.end
    }

    /// Retorna `true` se o snapshot referenciado é respaldado por armazenamento Tier 2.
    #[inline]
    pub fn is_tier2(&self) -> bool {
        self.snapshot.buffer().is_tier2()
    }

    /// Calcula os bytes reais na heap retidos exclusivamente por esta fatia via
    /// [`TextSummary::inline_bytes`](crate::tree::TextSummary::inline_bytes) em
    /// $O(\log N)$ com zero I/O (`0 B` para fatias puras de `FilePiece`).
    #[inline]
    pub fn estimated_retained_bytes(&self) -> usize {
        self.snapshot
            .buffer()
            .inline_bytes_in_range(self.range.clone())
    }

    /// Identidade opaca do `Arc<Tier2Storage>` subjacente a esta fatia, se houver.
    #[inline]
    pub(crate) fn storage_ptr(&self) -> Option<usize> {
        self.snapshot
            .buffer()
            .storage_arc()
            .map(|s| Arc::as_ptr(s) as usize)
    }

    /// Indica se esta fatia já é respaldada por um armazenamento de spill AEAD.
    #[inline]
    pub(crate) fn is_spill_backed(&self) -> bool {
        self.snapshot
            .buffer()
            .storage_arc()
            .is_some_and(|s| s.is_spill_storage())
    }

    /// Extrai o texto UTF-8 desta fatia em streaming de I/O posicional.
    pub(crate) fn extract_text(&self) -> std::io::Result<String> {
        let mut out = String::with_capacity(self.len());
        for chunk in self
            .snapshot
            .buffer()
            .try_chunks_in_range(ByteOffset(self.range.start)..ByteOffset(self.range.end))?
        {
            out.push_str(chunk?.as_str());
        }
        Ok(out)
    }
}

impl PartialEq for SnapshotSlice {
    fn eq(&self, other: &Self) -> bool {
        if self.range == other.range
            && (Arc::ptr_eq(&self.snapshot, &other.snapshot)
                || self.snapshot.buffer().root_ptr_eq(other.snapshot.buffer()))
        {
            return true;
        }
        if self.len() != other.len() {
            return false;
        }
        if self.is_empty() {
            return true;
        }
        let Ok(mut left) = self
            .snapshot
            .buffer()
            .try_chunks_in_range(ByteOffset(self.range.start)..ByteOffset(self.range.end))
        else {
            return false;
        };
        let Ok(mut right) = other
            .snapshot
            .buffer()
            .try_chunks_in_range(ByteOffset(other.range.start)..ByteOffset(other.range.end))
        else {
            return false;
        };

        let mut a_chunk = None;
        let mut b_chunk = None;
        let mut a_pos = 0usize;
        let mut b_pos = 0usize;

        loop {
            if a_chunk.as_ref().is_none_or(|c: &crate::storage::TextChunk<'_>| a_pos >= c.len()) {
                match left.next() {
                    Some(Ok(chunk)) => {
                        a_chunk = Some(chunk);
                        a_pos = 0;
                    }
                    Some(Err(_)) => return false,
                    None => {
                        let b_done = b_chunk.as_ref().is_none_or(|c: &crate::storage::TextChunk<'_>| b_pos >= c.len());
                        return b_done && right.next().is_none();
                    }
                }
            }
            if b_chunk.as_ref().is_none_or(|c: &crate::storage::TextChunk<'_>| b_pos >= c.len()) {
                match right.next() {
                    Some(Ok(chunk)) => {
                        b_chunk = Some(chunk);
                        b_pos = 0;
                    }
                    Some(Err(_)) | None => return false,
                }
            }

            let a_slice = &a_chunk.as_ref().expect("a_chunk presente").as_bytes()[a_pos..];
            let b_slice = &b_chunk.as_ref().expect("b_chunk presente").as_bytes()[b_pos..];
            let n = a_slice.len().min(b_slice.len());
            if a_slice[..n] != b_slice[..n] {
                return false;
            }
            a_pos += n;
            b_pos += n;
        }
    }
}

impl Eq for SnapshotSlice {}

/// Representação de um trecho deletado capturado durante [`ChangeSet::invert`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeletedPayload {
    /// Texto curto materializado inline (`<= MAX_UNDO_INLINE_DELETE_BYTES`).
    Inline(CompactString),
    /// Fatia imutável CoW de um [`BufferSnapshot`] compartilhado por revisão.
    SnapshotSlice {
        /// Snapshot CoW imutável compartilhado via `Arc<BufferSnapshot>`.
        snapshot: Arc<BufferSnapshot>,
        /// Intervalo de bytes UTF-8 válidos `[start, end)` dentro de `snapshot`.
        range: ByteRange<usize>,
    },
}

/// Alias de compatibilidade para [`DeletedPayload`].
pub type DeletedSpan = DeletedPayload;

impl DeletedPayload {
    /// Comprimento em bytes UTF-8 do trecho deletado.
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Inline(s) => s.len(),
            Self::SnapshotSlice { range, .. } => range.end.saturating_sub(range.start),
        }
    }

    /// Retorna `true` se o trecho deletado é vazio.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Operação elementar de um [`ChangeSet`] canônico.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    /// Mantém `n` bytes inalterados do documento de origem.
    Retain(usize),
    /// Remove `n` bytes do documento de origem.
    Delete(usize),
    /// Insere `text` inline no documento de destino.
    Insert(CompactString),
    /// Insere uma fatia imutável CoW de um [`TextBuffer`] anterior sem materializar
    /// grandes deleções (ex.: `Ctrl+A` em 915 MiB) em `String` contígua.
    InsertSlice(Box<SnapshotSlice>),
}

impl Operation {
    /// Retorna o comprimento em bytes se esta operação for uma inserção
    /// (`Insert` ou `InsertSlice`), ou `None` caso contrário.
    #[inline]
    pub fn inserted_len(&self) -> Option<usize> {
        match self {
            Self::Insert(s) => Some(s.len()),
            Self::InsertSlice(slice) => Some(slice.len()),
            Self::Retain(_) | Self::Delete(_) => None,
        }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<Operation>() == 24);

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
    /// Texto UTF-8 inserido neste hunk (vazio em deleções puras ou quando o hunk
    /// reinseriu uma fatia CoW [`SnapshotSlice`] sem materialização em `String`).
    pub inserted_text: CompactString,
}

impl TextEditEvent {
    /// Retorna `true` quando o texto inserido foi omitido intencionalmente (ex.:
    /// Undo de uma deleção massiva via [`SnapshotSlice`]) para evitar alocar
    /// centenas de megabytes em RAM.
    #[inline]
    pub fn is_inserted_text_omitted(&self) -> bool {
        self.inserted_text.len() != self.new_end_byte.0.saturating_sub(self.start_byte.0)
    }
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
    /// `Delete` antes de qualquer `Insert` / `InsertSlice`.
    #[inline]
    pub fn delete(&mut self, n: usize) -> &mut Self {
        if n == 0 {
            return self;
        }
        self.len_before += n;

        // Mantém a ordem canônica `Delete` antes de todas as inserções adjacentes.
        let mut trailing_inserts = Vec::new();
        while matches!(
            self.ops.last(),
            Some(Operation::Insert(_) | Operation::InsertSlice(_))
        ) {
            if let Some(op) = self.ops.pop() {
                trailing_inserts.push(op);
            }
        }

        if let Some(Operation::Delete(prev)) = self.ops.last_mut() {
            *prev += n;
        } else {
            self.ops.push(Operation::Delete(n));
        }

        for ins in trailing_inserts.into_iter().rev() {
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

    /// Insere uma fatia imutável CoW `snapshot[range]` sem materializar texto em
    /// `String`, fundindo fatias contíguas provenientes do mesmo snapshot.
    #[inline]
    pub fn insert_slice(&mut self, snapshot: Arc<BufferSnapshot>, range: ByteRange<usize>) -> &mut Self {
        if range.start >= range.end {
            return self;
        }
        let slice_len = range.end - range.start;
        self.len_after += slice_len;
        if let Some(Operation::InsertSlice(prev)) = self.ops.last_mut()
            && (Arc::ptr_eq(&prev.snapshot, &snapshot)
                || prev.snapshot.buffer().root_ptr_eq(snapshot.buffer()))
            && prev.range.end == range.start
        {
            prev.range.end = range.end;
            return self;
        }
        self.ops
            .push(Operation::InsertSlice(Box::new(SnapshotSlice::new(
                snapshot, range,
            ))));
        self
    }

    /// Insere um [`DeletedPayload`] (inline ou [`SnapshotSlice`]).
    #[inline]
    pub fn insert_deleted_span(&mut self, span: DeletedPayload) -> &mut Self {
        match span {
            DeletedPayload::Inline(text) => self.insert_compact(text),
            DeletedPayload::SnapshotSlice { snapshot, range } => self.insert_slice(snapshot, range),
        }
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
/// Opera exclusivamente sobre comprimentos em bytes UTF-8 (`ByteOffset`), usando
/// `CompactString` para edições normais e fatias CoW [`SnapshotSlice`] sob demanda
/// apenas para deleções gigantes acima de [`MAX_UNDO_INLINE_DELETE_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeSet {
    ops: Vec<Operation>,
    len_before: usize,
    len_after: usize,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<ChangeSet>() == 40);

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
                Operation::Insert(_) | Operation::InsertSlice(_) => has_insert = true,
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
                Operation::Insert(_) | Operation::InsertSlice(_) => return false,
            }
        }
        has_delete
    }

    /// Retorna `true` se qualquer inserção deste [`ChangeSet`] contém `\n` ou `\r`
    /// (retorna `true` conservadoramente para [`Operation::InsertSlice`] sem ler disco).
    #[inline]
    pub fn inserts_newline(&self) -> bool {
        self.ops.iter().any(|op| match op {
            Operation::Insert(s) => s.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r'),
            Operation::InsertSlice(_) => true,
            Operation::Retain(_) | Operation::Delete(_) => false,
        })
    }

    /// Retorna `true` se este [`ChangeSet`] contém ao menos uma fatia CoW
    /// [`Operation::InsertSlice`].
    #[inline]
    pub fn has_snapshot_slices(&self) -> bool {
        self.ops
            .iter()
            .any(|op| matches!(op, Operation::InsertSlice(_)))
    }

    /// Coleta em `out` os ponteiros opacos únicos de `Tier2Storage` pré-save retidos
    /// por `InsertSlice` que difiram de `active_ptr` (ignorando armazenamentos de spill AEAD).
    pub(crate) fn collect_presave_storage_ptrs(
        &self,
        active_ptr: Option<usize>,
        out: &mut Vec<usize>,
    ) {
        for op in &self.ops {
            if let Operation::InsertSlice(slice) = op
                && !slice.is_spill_backed()
                && let Some(ptr) = slice.storage_ptr()
                && Some(ptr) != active_ptr
                && !out.contains(&ptr)
            {
                out.push(ptr);
            }
        }
    }

    /// Desvincula fatias [`SnapshotSlice`] que referenciem gerações `Tier2Storage`
    /// expiradas (`!= active_ptr` e fora de `keep_ptrs`), convertendo para payload
    /// Tier 1 independente até `max_extract_bytes`. Retorna `true` se todas as
    /// referências expiradas neste `ChangeSet` puderam ser liberadas.
    pub(crate) fn detach_expired_storages(
        &mut self,
        active_ptr: Option<usize>,
        keep_ptrs: &[usize],
        max_inline_bytes: usize,
        max_extract_bytes: usize,
    ) -> bool {
        let mut all_detached = true;
        for op in &mut self.ops {
            let Operation::InsertSlice(slice) = op else {
                continue;
            };
            if slice.is_spill_backed() {
                continue;
            }
            let Some(ptr) = slice.storage_ptr() else {
                continue;
            };
            if Some(ptr) == active_ptr || keep_ptrs.contains(&ptr) {
                continue;
            }
            if slice.len() > max_extract_bytes {
                all_detached = false;
                continue;
            }
            let Ok(text) = slice.extract_text() else {
                all_detached = false;
                continue;
            };
            if text.len() <= max_inline_bytes {
                *op = Operation::Insert(CompactString::from(text));
            } else {
                let detached_buf = TextBuffer::from_str(&text);
                let detached = Arc::new(BufferSnapshot::from_buffer(&detached_buf, 0));
                let len = text.len();
                **slice = SnapshotSlice::new(detached, 0..len);
            }
        }
        all_detached
    }

    /// Indica se este [`ChangeSet`] contém payloads em RAM (ou pré-save) elegíveis
    /// para transbordo para o [`BackingStore`].
    #[must_use]
    pub fn has_spillable_payloads(&self) -> bool {
        self.ops.iter().any(|op| match op {
            Operation::Insert(s) => s.is_heap_allocated(),
            Operation::InsertSlice(slice) => {
                slice.estimated_retained_bytes() > 0 || !slice.is_spill_backed()
            }
            Operation::Retain(_) | Operation::Delete(_) => false,
        })
    }

    /// Transborda payloads residentes em RAM deste [`ChangeSet`] para frames de 64 KiB
    /// cifrados no [`BackingStore`], retornando um [`ChangeSet`] equivalente cujas
    /// inserções pesadas apontam diretamente para [`LeafNode::FilePieces`](crate::tree::node::LeafNode).
    pub fn spill_to_store(&self, store: &Arc<BackingStore>) -> std::io::Result<Self> {
        let mut builder = ChangeSetBuilder::with_capacity(self.ops.len());
        for op in &self.ops {
            match op {
                Operation::Retain(n) => {
                    builder.retain(*n);
                }
                Operation::Delete(n) => {
                    builder.delete(*n);
                }
                Operation::Insert(s) => {
                    if s.is_heap_allocated() {
                        let stream = write_str_chunks_to_spill(store, [Ok(s.as_str())])?;
                        let buf = TextBuffer::from_spill_stream(stream);
                        let snap = Arc::new(BufferSnapshot::from_buffer(&buf, 0));
                        builder.insert_slice(snap, 0..s.len());
                    } else {
                        builder.insert_compact(s.clone());
                    }
                }
                Operation::InsertSlice(slice) => {
                    if slice.estimated_retained_bytes() == 0 && slice.is_spill_backed() {
                        builder.insert_slice(Arc::clone(&slice.snapshot), slice.range.clone());
                    } else if slice.is_empty() {
                        // Fatia vazia é no-op.
                    } else {
                        let chunks = slice.snapshot.buffer().try_chunks_in_range(
                            ByteOffset(slice.range.start)..ByteOffset(slice.range.end),
                        )?;
                        let stream = write_str_chunks_to_spill(store, chunks)?;
                        let buf = TextBuffer::from_spill_stream(stream);
                        let snap = Arc::new(BufferSnapshot::from_buffer(&buf, 0));
                        builder.insert_slice(snap, 0..slice.len());
                    }
                }
            }
        }
        Ok(builder.finish())
    }

    /// Conta a quantidade de hunks (edições contíguas) contidos neste [`ChangeSet`].
    pub fn hunk_count(&self) -> usize {
        let mut hunks = 0usize;
        let mut idx = 0usize;
        while idx < self.ops.len() {
            match &self.ops[idx] {
                Operation::Retain(_) => idx += 1,
                Operation::Delete(_) => {
                    hunks += 1;
                    idx += 1;
                    if matches!(
                        self.ops.get(idx),
                        Some(Operation::Insert(_) | Operation::InsertSlice(_))
                    ) {
                        idx += 1;
                    }
                }
                Operation::Insert(_) | Operation::InsertSlice(_) => {
                    hunks += 1;
                    idx += 1;
                }
            }
        }
        hunks
    }

    /// Estima os bytes de memória heap efetivamente retidos por este [`ChangeSet`].
    pub fn estimated_retained_bytes(&self) -> usize {
        let mut total = self.ops.capacity() * core::mem::size_of::<Operation>();
        for op in &self.ops {
            match op {
                Operation::Retain(_) | Operation::Delete(_) => {}
                Operation::Insert(s) => {
                    if s.is_heap_allocated() {
                        total = total.saturating_add(s.capacity());
                    }
                }
                Operation::InsertSlice(slice) => {
                    total = total.saturating_add(slice.estimated_retained_bytes());
                }
            }
        }
        total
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
                (_, Some(OpSlice::InsertSlice(snap, start, end))) => {
                    builder.insert_slice(Arc::clone(snap), start..end);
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
                (Some(OpSlice::InsertSlice(snap, start, end)), Some(OpSlice::Retain(nb))) => {
                    let rem_len = end - start;
                    let take = rem_len.min(nb);
                    let split_at = start + take;
                    if take < rem_len
                        && !snap.buffer().try_is_char_boundary(ByteOffset(split_at))?
                    {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(split_at),
                        });
                    }
                    builder.insert_slice(Arc::clone(snap), start..split_at);
                    cur_a = advance_insert_slice(snap, start, end, take, &mut iter_a);
                    cur_b = advance_retain(nb, take, &mut iter_b);
                }
                (Some(OpSlice::InsertSlice(snap, start, end)), Some(OpSlice::Delete(nb))) => {
                    let rem_len = end - start;
                    let take = rem_len.min(nb);
                    let split_at = start + take;
                    if take < rem_len
                        && !snap.buffer().try_is_char_boundary(ByteOffset(split_at))?
                    {
                        return Err(EditError::InvalidUtf8Boundary {
                            offset: ByteOffset(split_at),
                        });
                    }
                    // Fatia inserida por `self` cancelada pela deleção de `other`.
                    cur_a = advance_insert_slice(snap, start, end, take, &mut iter_a);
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
    /// `before` (estado anterior à aplicação):
    ///
    /// - **Fast-path $O(\text{ops.len()})$:** quando não há `Operation::Delete(_)`,
    ///   inverte diretamente sem tocar na B+ Tree.
    /// - **Seek $O(\log N)$:** quando há `Operation::Delete(n)`, salta diretamente
    ///   para cada intervalo deletado sem caminhar folha a folha em `Retain`.
    /// - **Proteção contra deleções gigantes:** se uma deleção (ou a soma de deleções)
    ///   ultrapassar [`MAX_UNDO_INLINE_DELETE_BYTES`], captura uma fatia CoW imutável
    ///   [`Operation::InsertSlice`] em $O(1)$ sem materializar `String` contígua.
    #[inline]
    pub fn invert(&self, before: &TextBuffer) -> Result<Self, EditError> {
        self.invert_with_inline_limit(before, MAX_UNDO_INLINE_DELETE_BYTES)
    }

    /// Variante de [`Self::invert`] com limiar configurável `max_inline_delete_bytes`
    /// acima do qual trechos deletados são representados por [`Operation::InsertSlice`].
    pub fn invert_with_inline_limit(
        &self,
        before: &TextBuffer,
        max_inline_delete_bytes: usize,
    ) -> Result<Self, EditError> {
        if self.len_before != before.len() {
            return Err(EditError::LengthMismatch {
                expected: self.len_before,
                actual: before.len(),
            });
        }
        if self.is_identity() {
            return Ok(Self::identity(self.len_before));
        }

        // Fast-path O(ops.len()): inserções puras (99% das teclas digitadas) não
        // precisam criar cursor nem tocar em nenhum nó da B+ Tree.
        if !self.ops.iter().any(|op| matches!(op, Operation::Delete(_))) {
            let mut builder = ChangeSetBuilder::with_capacity(self.ops.len());
            for op in &self.ops {
                match op {
                    Operation::Retain(n) => {
                        builder.retain(*n);
                    }
                    Operation::Insert(text) => {
                        builder.delete(text.len());
                    }
                    Operation::InsertSlice(slice) => {
                        builder.delete(slice.len());
                    }
                    Operation::Delete(_) => unreachable!("verificado acima"),
                }
            }
            return Ok(builder.finish());
        }

        let mut builder = ChangeSetBuilder::with_capacity(self.ops.len());
        let mut pos = 0usize;
        let mut total_inline_bytes = 0usize;
        let mut shared_snapshot: Option<Arc<BufferSnapshot>> = None;

        for op in &self.ops {
            match op {
                Operation::Retain(n) => {
                    builder.retain(*n);
                    pos += *n;
                }
                Operation::Delete(n) => {
                    let del_start = pos;
                    let del_end = pos + *n;
                    let use_snapshot_slice = *n > max_inline_delete_bytes
                        || total_inline_bytes.saturating_add(*n) > max_inline_delete_bytes;

                    if use_snapshot_slice {
                        // Valida apenas as 2 fronteiras UTF-8 em O(log N) sem ler o miolo.
                        if !before.try_is_char_boundary(ByteOffset(del_start))? {
                            return Err(EditError::InvalidUtf8Boundary {
                                offset: ByteOffset(del_start),
                            });
                        }
                        if !before.try_is_char_boundary(ByteOffset(del_end))? {
                            return Err(EditError::InvalidUtf8Boundary {
                                offset: ByteOffset(del_end),
                            });
                        }
                        let snap = shared_snapshot
                            .get_or_insert_with(|| Arc::new(BufferSnapshot::from_buffer(before, 0)));
                        builder.insert_slice(Arc::clone(snap), del_start..del_end);
                    } else {
                        // Seek direto O(log N) exclusivamente no intervalo deletado.
                        let mut cursor = before.leaf_cursor_at(del_start);
                        let mut rem = *n;
                        let mut cur_pos = del_start;
                        let mut deleted = CompactString::with_capacity(rem);
                        while rem > 0 {
                            let (chunk, c_start) = cursor.current_chunk()?;
                            let c_str = chunk.as_str();
                            let c_end = c_start + c_str.len();
                            let local_start = cur_pos - c_start;
                            let take = rem.min(c_end - cur_pos);
                            let local_end = local_start + take;

                            if !c_str.is_char_boundary(local_start) {
                                return Err(EditError::InvalidUtf8Boundary {
                                    offset: ByteOffset(cur_pos),
                                });
                            }
                            if !c_str.is_char_boundary(local_end) {
                                return Err(EditError::InvalidUtf8Boundary {
                                    offset: ByteOffset(cur_pos + take),
                                });
                            }
                            deleted.push_str(&c_str[local_start..local_end]);
                            cur_pos += take;
                            rem -= take;
                            if cur_pos == c_end && !cursor.step_forward() && rem > 0 {
                                return Err(EditError::LengthMismatch {
                                    expected: self.len_before,
                                    actual: cur_pos,
                                });
                            }
                        }
                        total_inline_bytes = total_inline_bytes.saturating_add(*n);
                        builder.insert_compact(deleted);
                    }
                    pos = del_end;
                }
                Operation::Insert(text) => {
                    builder.delete(text.len());
                }
                Operation::InsertSlice(slice) => {
                    builder.delete(slice.len());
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
                Operation::InsertSlice(slice) => {
                    if target == old_pos && assoc == Assoc::Before {
                        return ByteOffset(new_pos);
                    }
                    new_pos += slice.len();
                }
            }
        }

        ByteOffset(new_pos)
    }

    /// Aplica este [`ChangeSet`] sobre `buffer` em passagem única ordenada,
    /// retornando os [`TextEditEvent`] emitidos determinísticamente.
    ///
    /// Quando o número de hunks `H > 16`, delega automaticamente para
    /// `apply_bulk_single_pass` em passagem única linear, evitando $O(H \log N)$
    /// splits/concats na B+ Tree.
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

        let hunk_count = self.hunk_count();
        if hunk_count > BULK_APPLY_HUNK_THRESHOLD {
            let rollback = buffer.clone();
            buffer.try_apply_changeset_bulk(self, false, MAX_UNDO_INLINE_DELETE_BYTES)?;
            return match build_bulk_apply_events(&rollback, buffer, self, hunk_count) {
                Ok(events) => Ok(events),
                Err(err) => {
                    *buffer = rollback;
                    Err(err)
                }
            };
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
                Operation::Insert(_) | Operation::InsertSlice(_) => {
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
                Operation::Delete(del_len) => match self.ops.get(idx + 1) {
                    Some(Operation::Insert(text)) => {
                        idx += 2;
                        let event = apply_hunk(buffer, cur_offset, *del_len, text.clone())?;
                        cur_offset = event.new_end_byte.0;
                        events.push(event);
                    }
                    Some(Operation::InsertSlice(slice)) => {
                        idx += 2;
                        let event = apply_hunk_slice(buffer, cur_offset, *del_len, slice)?;
                        cur_offset = event.new_end_byte.0;
                        events.push(event);
                    }
                    _ => {
                        idx += 1;
                        let event =
                            apply_hunk(buffer, cur_offset, *del_len, CompactString::default())?;
                        cur_offset = event.new_end_byte.0;
                        events.push(event);
                    }
                },
                Operation::Insert(text) => {
                    let event = apply_hunk(buffer, cur_offset, 0, text.clone())?;
                    cur_offset = event.new_end_byte.0;
                    events.push(event);
                    idx += 1;
                }
                Operation::InsertSlice(slice) => {
                    let event = apply_hunk_slice(buffer, cur_offset, 0, slice)?;
                    cur_offset = event.new_end_byte.0;
                    events.push(event);
                    idx += 1;
                }
            }
        }

        Ok(events)
    }
}

/// Envelope consolidado de uma aplicação em lote (`apply_bulk_changeset`),
/// compatível com `tree_sitter::InputEdit` sem materializar texto inalterado
/// entre dezenas de milhares de substituições.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BulkEditSpan {
    /// Deslocamento inicial em bytes da primeira alteração do lote.
    pub start_byte: ByteOffset,
    /// Deslocamento final antigo em bytes da última alteração do lote.
    pub old_end_byte: ByteOffset,
    /// Deslocamento final novo em bytes após a última alteração do lote.
    pub new_end_byte: ByteOffset,
    /// Coordenada `(row, col_byte)` inicial antes da edição.
    pub start_point: Point,
    /// Coordenada `(row, col_byte)` final antiga antes da edição.
    pub old_end_point: Point,
    /// Coordenada `(row, col_byte)` final nova após a edição.
    pub new_end_point: Point,
    /// Coordenada `(row, col_utf16)` inicial antes da edição.
    pub start_utf16: PointUtf16,
    /// Coordenada `(row, col_utf16)` final antiga antes da edição.
    pub old_end_utf16: PointUtf16,
}

/// Resultado da aplicação otimizada em passagem única ([`apply_bulk_changeset`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BulkApplyResult {
    /// Envelope consolidado da edição (`None` se o [`ChangeSet`] era identidade).
    pub edit_span: Option<BulkEditSpan>,
    /// Quantidade de hunks de substituição/inserção/deleção aplicados.
    pub hunks_applied: usize,
    /// Revisão única registrada no [`History`] (se fornecido).
    pub revision: Option<RevisionId>,
}

/// Aplica um [`ChangeSet`] massivo (`Replace All` com dezenas/centenas de
/// milhares de ocorrências) em **passagem única atômica** sobre `buffer`:
///
/// - Reconstrói a B+ Tree *bottom-up* em tempo linear preservando folhas e
///   peças Tier 2 intocadas por `Arc::clone` (zero I/O);
/// - Registra exatamente **1 nó no [`History`]** (com `EditKind::Other` e
///   barreira de coalescência para `Undo` atômico em 1 passo);
/// - Atualiza a [`MarkTree`] opcional em um único lote via
///   [`MarkTree::apply_changeset`];
/// - Projeta `SelectionSet` opcional via `Assoc::After`.
pub fn apply_bulk_changeset(
    buffer: &mut TextBuffer,
    changeset: &ChangeSet,
    selection: Option<&mut SelectionSet>,
    history: Option<&mut History>,
    marks: Option<&mut MarkTree>,
) -> Result<BulkApplyResult, EditError> {
    apply_bulk_changeset_at(
        buffer,
        changeset,
        selection,
        history,
        marks,
        Instant::now(),
    )
}

/// Variante de [`apply_bulk_changeset`] com `timestamp` monotônico explícito
/// para testes determinísticos de histórico.
pub fn apply_bulk_changeset_at(
    buffer: &mut TextBuffer,
    changeset: &ChangeSet,
    selection: Option<&mut SelectionSet>,
    history: Option<&mut History>,
    marks: Option<&mut MarkTree>,
    timestamp: Instant,
) -> Result<BulkApplyResult, EditError> {
    if changeset.len_before() != buffer.len() {
        return Err(EditError::LengthMismatch {
            expected: changeset.len_before(),
            actual: buffer.len(),
        });
    }

    if changeset.is_identity() {
        return Ok(BulkApplyResult {
            edit_span: None,
            hunks_applied: 0,
            revision: None,
        });
    }

    let (first_start, last_old_end, last_new_end, hunks_applied) =
        compute_changeset_envelope(changeset);

    let start_byte = ByteOffset(first_start);
    let old_end_byte = ByteOffset(last_old_end);
    let new_end_byte = ByteOffset(last_new_end);

    let start_point = buffer.try_byte_to_point(start_byte)?;
    let old_end_point = if last_old_end == first_start {
        start_point
    } else {
        buffer.try_byte_to_point(old_end_byte)?
    };
    let start_utf16 = buffer.try_byte_to_point_utf16(start_byte)?;
    let old_end_utf16 = if last_old_end == first_start {
        start_utf16
    } else {
        buffer.try_byte_to_point_utf16(old_end_byte)?
    };

    let selection_before = selection.as_ref().map(|s| (**s).clone());
    let next_selection = selection
        .as_ref()
        .map(|s| s.transform(changeset, Assoc::After));

    let rollback = buffer.clone();
    let inline_limit = history
        .as_ref()
        .map_or(MAX_UNDO_INLINE_DELETE_BYTES, |h| h.max_inline_delete_bytes());
    let inverse = buffer.try_apply_changeset_bulk(changeset, history.is_some(), inline_limit)?;

    if let Some(ref next_sel) = next_selection
        && let Err(err) = next_sel.validate_for_buffer(buffer)
    {
        *buffer = rollback;
        return Err(err);
    }

    let new_end_point = match buffer.try_byte_to_point(new_end_byte) {
        Ok(pt) => pt,
        Err(err) => {
            *buffer = rollback;
            return Err(EditError::Io(err));
        }
    };

    let mark_undo = if let Some(mark_tree) = marks {
        mark_tree.apply_changeset_with_undo(changeset)
    } else {
        MarkUndoDelta::new()
    };

    let revision = if let (Some(hist), Some(inv)) = (history, inverse) {
        hist.break_coalesce();
        hist.update_doc_inline_bytes(buffer.summary().inline_bytes);
        let sel_before = selection_before.unwrap_or_default();
        let sel_after = next_selection.clone().unwrap_or_else(|| sel_before.clone());
        match hist.commit_with_marks_at(
            changeset.clone(),
            inv,
            sel_before,
            sel_after,
            EditKind::Other,
            mark_undo,
            timestamp,
        ) {
            Ok(rev) => {
                hist.break_coalesce();
                Some(rev)
            }
            Err(err) => {
                *buffer = rollback;
                return Err(err);
            }
        }
    } else {
        None
    };

    if let (Some(sel_mut), Some(next_sel)) = (selection, next_selection) {
        *sel_mut = next_sel;
    }

    Ok(BulkApplyResult {
        edit_span: Some(BulkEditSpan {
            start_byte,
            old_end_byte,
            new_end_byte,
            start_point,
            old_end_point,
            new_end_point,
            start_utf16,
            old_end_utf16,
        }),
        hunks_applied,
        revision,
    })
}

fn compute_changeset_envelope(changeset: &ChangeSet) -> (usize, usize, usize, usize) {
    let ops = changeset.ops();
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    let mut first_start = None;
    let mut last_old_end = 0usize;
    let mut last_new_end = 0usize;
    let mut hunks = 0usize;
    let mut idx = 0usize;

    while idx < ops.len() {
        match &ops[idx] {
            Operation::Retain(n) => {
                old_pos += *n;
                new_pos += *n;
                idx += 1;
            }
            Operation::Delete(del_len) => {
                let mut ins_len = 0usize;
                idx += 1;
                while let Some(len) = ops.get(idx).and_then(Operation::inserted_len) {
                    ins_len += len;
                    idx += 1;
                }
                if first_start.is_none() {
                    first_start = Some(old_pos);
                }
                old_pos += *del_len;
                new_pos += ins_len;
                last_old_end = old_pos;
                last_new_end = new_pos;
                hunks += 1;
            }
            Operation::Insert(s) => {
                if first_start.is_none() {
                    first_start = Some(old_pos);
                }
                new_pos += s.len();
                last_old_end = old_pos;
                last_new_end = new_pos;
                hunks += 1;
                idx += 1;
            }
            Operation::InsertSlice(slice) => {
                if first_start.is_none() {
                    first_start = Some(old_pos);
                }
                new_pos += slice.len();
                last_old_end = old_pos;
                last_new_end = new_pos;
                hunks += 1;
                idx += 1;
            }
        }
    }

    (first_start.unwrap_or(0), last_old_end, last_new_end, hunks)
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

fn apply_hunk_slice(
    buffer: &mut TextBuffer,
    cur_offset: usize,
    del_len: usize,
    slice: &SnapshotSlice,
) -> Result<TextEditEvent, EditError> {
    let start_byte = ByteOffset(cur_offset);
    let old_end_byte = ByteOffset(cur_offset + del_len);
    let new_end_byte = ByteOffset(cur_offset + slice.len());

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
    if !slice.is_empty() {
        buffer.try_insert_snapshot_slice(
            start_byte,
            slice.snapshot.buffer(),
            slice.range.clone(),
        )?;
    }

    let new_end_point = if slice.is_empty() {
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
        inserted_text: CompactString::default(),
    })
}

fn build_bulk_apply_events(
    old_buf: &TextBuffer,
    new_buf: &TextBuffer,
    changeset: &ChangeSet,
    hunk_count: usize,
) -> Result<Vec<TextEditEvent>, EditError> {
    let mut events = Vec::with_capacity(hunk_count);
    let ops = changeset.ops();
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    let mut idx = 0usize;

    while idx < ops.len() {
        match &ops[idx] {
            Operation::Retain(n) => {
                old_pos += *n;
                new_pos += *n;
                idx += 1;
            }
            Operation::Delete(del_len) => {
                let (ins_len, inserted_text) = match ops.get(idx + 1) {
                    Some(Operation::Insert(text)) => {
                        idx += 2;
                        (text.len(), text.clone())
                    }
                    Some(Operation::InsertSlice(slice)) => {
                        idx += 2;
                        (slice.len(), CompactString::default())
                    }
                    _ => {
                        idx += 1;
                        (0, CompactString::default())
                    }
                };
                events.push(make_bulk_hunk_event(
                    old_buf,
                    new_buf,
                    old_pos,
                    new_pos,
                    *del_len,
                    ins_len,
                    inserted_text,
                )?);
                old_pos += *del_len;
                new_pos += ins_len;
            }
            Operation::Insert(text) => {
                let ins_len = text.len();
                events.push(make_bulk_hunk_event(
                    old_buf,
                    new_buf,
                    old_pos,
                    new_pos,
                    0,
                    ins_len,
                    text.clone(),
                )?);
                new_pos += ins_len;
                idx += 1;
            }
            Operation::InsertSlice(slice) => {
                let ins_len = slice.len();
                events.push(make_bulk_hunk_event(
                    old_buf,
                    new_buf,
                    old_pos,
                    new_pos,
                    0,
                    ins_len,
                    CompactString::default(),
                )?);
                new_pos += ins_len;
                idx += 1;
            }
        }
    }

    Ok(events)
}

fn make_bulk_hunk_event(
    old_buf: &TextBuffer,
    new_buf: &TextBuffer,
    old_pos: usize,
    new_pos: usize,
    del_len: usize,
    ins_len: usize,
    inserted_text: CompactString,
) -> Result<TextEditEvent, EditError> {
    let start_byte = ByteOffset(new_pos);
    let old_end_byte = ByteOffset(new_pos + del_len);
    let new_end_byte = ByteOffset(new_pos + ins_len);

    let start_point = new_buf.try_byte_to_point(start_byte)?;
    let start_utf16 = new_buf.try_byte_to_point_utf16(start_byte)?;

    let (old_end_point, old_end_utf16) = if del_len == 0 {
        (start_point, start_utf16)
    } else if del_len <= 4096 {
        let mut del_sum = crate::tree::TextSummary::ZERO;
        for chunk in old_buf.try_chunks_in_range(ByteOffset(old_pos)..ByteOffset(old_pos + del_len))? {
            let chunk = chunk?;
            del_sum += crate::tree::TextSummary::from_str_slice(chunk.as_str());
        }
        let pt = if del_sum.lines == 0 {
            Point::new(start_point.row, start_point.col_byte + del_sum.last_line_bytes)
        } else {
            Point::new(start_point.row + del_sum.lines, del_sum.last_line_bytes)
        };
        let u16 = if del_sum.lines == 0 {
            PointUtf16::new(
                start_utf16.row,
                start_utf16.col_utf16 + del_sum.last_line_utf16,
            )
        } else {
            PointUtf16::new(start_utf16.row + del_sum.lines, del_sum.last_line_utf16)
        };
        (pt, u16)
    } else {
        let old_s = old_buf.try_byte_to_point(ByteOffset(old_pos))?;
        let old_e = old_buf.try_byte_to_point(ByteOffset(old_pos + del_len))?;
        let old_s16 = old_buf.try_byte_to_point_utf16(ByteOffset(old_pos))?;
        let old_e16 = old_buf.try_byte_to_point_utf16(ByteOffset(old_pos + del_len))?;
        let d_lines = old_e.row.saturating_sub(old_s.row);
        let pt = if d_lines == 0 {
            Point::new(
                start_point.row,
                start_point.col_byte + old_e.col_byte.saturating_sub(old_s.col_byte),
            )
        } else {
            Point::new(start_point.row + d_lines, old_e.col_byte)
        };
        let u16 = if d_lines == 0 {
            PointUtf16::new(
                start_utf16.row,
                start_utf16.col_utf16 + old_e16.col_utf16.saturating_sub(old_s16.col_utf16),
            )
        } else {
            PointUtf16::new(start_utf16.row + d_lines, old_e16.col_utf16)
        };
        (pt, u16)
    };

    let new_end_point = if ins_len == 0 {
        start_point
    } else {
        new_buf.try_byte_to_point(new_end_byte)?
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
    InsertSlice(&'a Arc<BufferSnapshot>, usize, usize),
}

impl<'a> OpSlice<'a> {
    #[inline]
    fn from_op(op: &'a Operation) -> Self {
        match op {
            Operation::Retain(n) => Self::Retain(*n),
            Operation::Delete(n) => Self::Delete(*n),
            Operation::Insert(s) => Self::Insert(s.as_str()),
            Operation::InsertSlice(slice) => {
                Self::InsertSlice(&slice.snapshot, slice.range.start, slice.range.end)
            }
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

#[inline]
fn advance_insert_slice<'a>(
    snap: &'a Arc<BufferSnapshot>,
    start: usize,
    end: usize,
    take: usize,
    iter: &mut core::slice::Iter<'a, Operation>,
) -> Option<OpSlice<'a>> {
    let next_start = start + take;
    if next_start < end {
        Some(OpSlice::InsertSlice(snap, next_start, end))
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
        assert!(!ev.is_inserted_text_omitted());
    }

    #[test]
    fn invert_pure_insert_fast_path_and_seek_on_multi_leaf_buffer() {
        let mut raw = String::new();
        for i in 0..400usize {
            raw.push_str(&format!("linha_{i:04}: olá 🦀 mundo!\r\n"));
        }
        let buf = TextBuffer::from_str(&raw);

        // 1. Inserção pura: fast-path O(ops.len()) sem cursor na B+ Tree.
        let mid = raw.len() / 2;
        let mid_boundary = buf.try_floor_char_boundary(ByteOffset(mid)).expect("bound");
        let cs_ins = ChangeSet::from_edits(buf.len(), [(mid_boundary..mid_boundary, "INSERTED")])
            .expect("cs_ins");
        let inv_ins = cs_ins.invert(&buf).expect("inv_ins");
        assert!(!inv_ins.has_snapshot_slices());
        let mut applied = buf.clone();
        cs_ins.apply(&mut applied).expect("apply ins");
        inv_ins.apply(&mut applied).expect("apply inv_ins");
        assert_eq!(applied.to_string(), raw);

        // 2. Múltiplas deleções espaçadas com grandes `Retain` intermediários (seek O(log N)).
        let p1 = buf.try_floor_char_boundary(ByteOffset(100)).expect("p1");
        let p2 = buf.try_floor_char_boundary(ByteOffset(140)).expect("p2");
        let p3 = buf
            .try_floor_char_boundary(ByteOffset(raw.len() - 200))
            .expect("p3");
        let p4 = buf
            .try_floor_char_boundary(ByteOffset(raw.len() - 120))
            .expect("p4");
        let cs_del = ChangeSet::from_edits(buf.len(), [(p1..p2, "A"), (p3..p4, "B")]).expect("del");
        let inv_del = cs_del.invert(&buf).expect("inv_del");
        assert!(!inv_del.has_snapshot_slices());
        let mut applied_del = buf.clone();
        cs_del.apply(&mut applied_del).expect("apply del");
        inv_del.apply(&mut applied_del).expect("apply inv_del");
        assert_eq!(applied_del.to_string(), raw);
    }

    #[test]
    fn invert_large_delete_uses_snapshot_slice_and_roundtrips_tier2() {
        use std::sync::Arc;

        use crate::storage::{MemoryReader, OpenConfig};

        let mut raw = String::with_capacity(220 * 1024);
        for i in 0..6_000usize {
            raw.push_str(&format!("line_{i:05}: café 🦀 payload_data_block!\r\n"));
        }
        let reader = Arc::new(MemoryReader::new(raw.as_bytes().to_vec()));
        let cfg = OpenConfig {
            tier2_threshold_bytes: 64 * 1024,
            ..OpenConfig::default()
        };
        let mut buf = TextBuffer::open_reader(reader, cfg).expect("open tier2");
        buf.wait_for_indexing().expect("index");
        assert!(buf.is_tier2());

        // 1. Ctrl+A + digitar 'x' com limiar de 1 KiB -> deve usar SnapshotSlice.
        let cs_all =
            ChangeSet::from_edits(buf.len(), [(ByteOffset::ZERO..ByteOffset(buf.len()), "x")])
                .expect("cs_all");
        let inv_all = cs_all
            .invert_with_inline_limit(&buf, 1024)
            .expect("inv_all");
        assert!(inv_all.has_snapshot_slices());
        assert!(inv_all.estimated_retained_bytes() < 32 * 1024);

        cs_all.apply(&mut buf).expect("apply all");
        assert_eq!(buf.to_string(), "x");

        let events = inv_all.apply(&mut buf).expect("undo all");
        assert_eq!(events.len(), 1);
        assert!(events[0].is_inserted_text_omitted());
        assert_eq!(events[0].new_end_byte, ByteOffset(raw.len()));
        assert_eq!(buf.to_string(), raw);

        // 2. Deleção parcial cruzando múltiplas FilePieces.
        let s = buf.try_floor_char_boundary(ByteOffset(40_000)).expect("s");
        let e = buf.try_floor_char_boundary(ByteOffset(160_000)).expect("e");
        let cs_mid = ChangeSet::from_edits(buf.len(), [(s..e, "MIDDLE")]).expect("cs_mid");
        let inv_mid = cs_mid
            .invert_with_inline_limit(&buf, 1024)
            .expect("inv_mid");
        assert!(inv_mid.has_snapshot_slices());

        cs_mid.apply(&mut buf).expect("apply mid");
        assert_eq!(buf.len(), raw.len() - (e.0 - s.0) + "MIDDLE".len());

        inv_mid.apply(&mut buf).expect("undo mid");
        assert_eq!(buf.to_string(), raw);
    }

    #[test]
    fn compose_with_snapshot_slices_preserves_algebraic_equivalence() {
        let raw = "alpha_0123456789_🦀_beta_0123456789_gamma\r\ndelta_0123456789_epsilon";
        let doc0 = TextBuffer::from_str(raw);
        let cs_del = ChangeSet::from_edits(doc0.len(), [(ByteOffset(0)..ByteOffset(doc0.len()), "")])
            .expect("cs_del");
        // Inverso com SnapshotSlice cobrindo todo o documento.
        let inv_slice = cs_del
            .invert_with_inline_limit(&doc0, 4)
            .expect("inv_slice");
        assert!(inv_slice.has_snapshot_slices());

        // Segunda edição sobre o documento restaurado: deleta um trecho no meio da fatia e insere "ZZZ".
        let cut_s = doc0.try_floor_char_boundary(ByteOffset(10)).expect("s");
        let cut_e = doc0.try_floor_char_boundary(ByteOffset(35)).expect("e");
        let cs_edit =
            ChangeSet::from_edits(doc0.len(), [(cut_s..cut_e, "ZZZ")]).expect("cs_edit");

        let composed = inv_slice.compose(&cs_edit).expect("compose");

        let mut seq = TextBuffer::new();
        inv_slice.apply(&mut seq).expect("apply inv");
        cs_edit.apply(&mut seq).expect("apply edit");

        let mut direct = TextBuffer::new();
        composed.apply(&mut direct).expect("apply composed");

        assert_eq!(direct.to_string(), seq.to_string());
    }

    #[test]
    fn invert_shares_single_arc_buffer_snapshot_across_hunks_and_counts_inline_bytes() {
        use std::sync::Arc;

        use crate::storage::{MemoryReader, OpenConfig};

        // 1. Múltiplos hunks acima de MAX_UNDO_INLINE_DELETE_BYTES compartilham 1 Arc<BufferSnapshot>.
        let part_a = "A".repeat(70 * 1024);
        let part_b = "B".repeat(70 * 1024);
        let raw = format!("{part_a}KEEP{part_b}");
        let buf = TextBuffer::from_str(&raw);

        let cs = ChangeSet::from_edits(
            buf.len(),
            [
                (ByteOffset(0)..ByteOffset(part_a.len()), "X"),
                (
                    ByteOffset(part_a.len() + 4)..ByteOffset(raw.len()),
                    "Y",
                ),
            ],
        )
        .expect("cs");
        let inv = cs.invert(&buf).expect("invert");

        let slices: Vec<&SnapshotSlice> = inv
            .ops()
            .iter()
            .filter_map(|op| match op {
                Operation::InsertSlice(s) => Some(s.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(slices.len(), 2);
        assert!(
            Arc::ptr_eq(&slices[0].snapshot, &slices[1].snapshot),
            "hunks da mesma revisão devem compartilhar um único Arc<BufferSnapshot>"
        );
        assert_eq!(slices[0].estimated_retained_bytes(), part_a.len());
        assert_eq!(slices[1].estimated_retained_bytes(), part_b.len());

        // 2. Fatias puras de FilePiece contabilizam exatamente 0 B de inline_bytes.
        let tier2_raw = "row_tier2_payload_line_012345678\r\n".repeat(4_000);
        let reader = Arc::new(MemoryReader::new(tier2_raw.as_bytes().to_vec()));
        let mut tier2 = TextBuffer::open_reader(
            reader,
            OpenConfig::default().with_tier2_threshold(64 * 1024),
        )
        .expect("open tier2");
        tier2.wait_for_indexing().expect("index");
        let cs_all = ChangeSet::from_edits(
            tier2.len(),
            [(ByteOffset::ZERO..ByteOffset(tier2.len()), "z")],
        )
        .expect("cs_all");
        let inv_t2 = cs_all.invert(&tier2).expect("inv_t2");
        let t2_slice = inv_t2
            .ops()
            .iter()
            .find_map(|op| match op {
                Operation::InsertSlice(s) => Some(s.as_ref()),
                _ => None,
            })
            .expect("InsertSlice Tier 2");
        assert_eq!(t2_slice.estimated_retained_bytes(), 0);
    }

    #[test]
    fn apply_routes_over_16_hunks_to_bulk_single_pass_matching_oracle() {
        let mut raw = String::new();
        for i in 0..1200usize {
            raw.push_str(&format!("line_{i:04}: alpha\r\n"));
        }
        let cs = ChangeSet::from_edits(
            raw.len(),
            (0..1000usize).map(|i| {
                let needle_off = i * "line_0000: alpha\r\n".len() + "line_0000: ".len();
                (
                    ByteOffset(needle_off)..ByteOffset(needle_off + "alpha".len()),
                    "BETA_🦀",
                )
            }),
        )
        .expect("cs");
        assert_eq!(cs.hunk_count(), 1000);

        let mut bulk_buf = TextBuffer::from_str(&raw);
        let bulk_events = cs.apply(&mut bulk_buf).expect("bulk apply");

        let mut oracle_buf = TextBuffer::from_str(&raw);
        let oracle_events = cs.apply_validated_inner(&mut oracle_buf).expect("oracle apply");

        assert_eq!(bulk_buf, oracle_buf);
        assert_eq!(bulk_events, oracle_events);
    }
}
