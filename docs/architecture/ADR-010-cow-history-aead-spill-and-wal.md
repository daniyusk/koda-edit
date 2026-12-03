# ADR-010: Histórico CoW Ilimitado, Spill-to-Disk AEAD, Promoção `[untitled]`, WAL Opt-in e Rebind Imutável de Tier 2

- **Status:** Aceito
- **Data:** 2026-11-30
- **Escopo:** `crates/koda-text`, `crates/koda-core`, `crates/koda-runtime`
- **Pré-requisitos:** [ADR-001](ADR-001-text-engine-core.md) (`koda-text` e orçamento de cache), [ADR-003](ADR-003-marks-search-syntax.md) (`MarkTree` e busca Dual-Tier), [ADR-005](ADR-005-plugin-ecosystem-and-formatting.md) (`SpanEntry` 16 B), [ADR-006](ADR-006-git-folding-filetree.md) (`MergedFold` 48 B)
- **Emenda:** Atualiza o contrato de tamanho de `TextSummary` em [ADR-001](ADR-001-text-engine-core.md) de `40 B` para **`48 B`**, preservando `FilePiece == 56 B` e `LeafNode <= 1088 B`.

---

## 1. Contexto e Problemas Diagnosticados

A auditoria forense (`docs/audits/AUDIT_GERAL_ARQUITETURA.md`) demonstrou cinco falhas estruturais no ciclo de vida de dados sob cargas extremas (30+ milhões de linhas / `915+ MiB` ou edições destrutivas massivas):

1. **Perda silenciosa de Undo e contabilidade incorreta de RAM:** `SnapshotSlice::estimated_retained_bytes()` cobrava `self.len()` inteiro em Tier 1 (apagando `current.parent` silenciosamente em deleções `> 32 MiB`) e `self.len() / 512` em Tier 2 (subcontando `LeafNode::Inline` materializadas em arquivos Tier 2 e apagando Undo em deleções `>= 16 GiB`).
2. **Clonagens redundantes e complexidade $O(H \log N)$:** `invert_with_inline_limit` clonava `TextBuffer` por hunk acima do limite inline; `ChangeSet::apply` ignorava `apply_bulk_single_pass` mesmo com milhares de hunks; `Document::undo`/`redo` e `EditorCore::apply_undo_redo` clonavam o mesmo `ChangeSet` até duas vezes.
3. **Mutação parcial em erro de I/O (`try_remove` e `try_insert`):** ambos substituíam `self.root` por `empty_leaf()` antes de splits/concats falíveis sem guardar backup `Arc`, podendo zerar o buffer em memória em truncamento externo Tier 2.
4. **Buffers `[untitled]` 100% em RAM volátil, ausência de WAL e handle obsoleto pós-save:** buffers anônimos não promoviam para Tier 2 em disco, `panic = "abort"` implicava perda de edições não salvas sem crash recovery opt-in, `SaveCompleted` não rebindava `Tier2Storage` para a nova geração gravada em disco, e `ReplaceAllStreamed` acumulava temporários em `owned_temp_files` até o encerramento do processo.
5. **Ausência de Undo na `MarkTree` e lacunas Unicode:** edições destrutivas que colapsavam dobras (`Fold`), bookmarks ou spans opt-in de plugins não eram restauráveis via `Ctrl+Z`; `try_prev_grapheme_boundary` não possuía teto de retrocesso cross-chunk; e a quebra de palavras (`classify_char`) partia *grapheme clusters* e pares CRLF.

---

## 2. Decisões Arquiteturais

### 2.1. Contabilidade CoW Exata (`TextSummary` 48 B + `PieceSummary` 40 B)

Adicionamos `pub inline_bytes: u64` (`+8 B`) diretamente ao monóide `TextSummary`, contabilizando com exatidão os bytes residentes em nós `LeafNode::Inline` na subárvore:

- **Em `LeafNode::Inline`:** `summary.inline_bytes = len as u64`.
- **Em `LeafNode::FilePieces`:** `summary.inline_bytes = 0` (todas as peças são respaldadas em disco).
- **Na composição monoidal (`TextSummary::combine`):** `inline_bytes: self.inline_bytes.saturating_add(rhs.inline_bytes)`.

**Preservação de `FilePiece == 56 B` e `LeafNode <= 1088 B`:**
Como toda `FilePiece` possui invariavelmente `inline_bytes == 0`, extrai-se `PieceSummary` (**40 B**, contendo exatamente os 8 campos de métricas de texto sem `inline_bytes`) para uso interno em `FilePiece` e `FileIndexState.summaries`. `FilePiece::summary(&self) -> TextSummary` projeta `inline_bytes: 0` em custo zero. Isso impede que `FilePiece` cresça para 64 B e que `LeafNode::FilePieces` (`ArrayVec<FilePiece, 16>`) estoure o teto de 1088 B, além de economizar ~120 KiB no índice de 915 MiB.

**Asserções de compilação obrigatórias (64-bit):**

```rust
const _: () = assert!(core::mem::size_of::<PieceSummary>() == 40);
const _: () = assert!(core::mem::size_of::<TextSummary>() == 48);
const _: () = assert!(core::mem::size_of::<FilePiece>() == 56);
const _: () = assert!(core::mem::size_of::<InternalNode>() == 984);
const _: () = assert!(core::mem::size_of::<InternalNode>() <= 1024);
const _: () = assert!(core::mem::size_of::<LeafNode>() <= 1088);
```

**Invariante de igualdade semântica (`TextBuffer::eq`):**
Comparações de igualdade entre buffers (`TextBuffer::eq`) e asserções de conteúdo devem comparar exclusivamente métricas de texto (`same_text_metrics`), ignorando `inline_bytes`, para que um documento Tier 1 e um documento Tier 2 com bytes idênticos sejam sempre iguais.

---

### 2.2. Regras do `History`, `DeletedPayload` e `apply_bulk_single_pass`

1. **`DeletedPayload` (alias compatível para `DeletedSpan`) com limite inline de `64 KiB`:**
   - `MAX_UNDO_INLINE_DELETE_BYTES` é reduzido de `8 MiB` para **`64 KiB`**.
   - Deleções `<= 64 KiB` usam `DeletedPayload::Inline(CompactString)`.
   - Deleções `> 64 KiB` usam `DeletedPayload::SnapshotSlice`, compartilhando **um único `Arc<BufferSnapshot>` por revisão** (corrigindo a clonagem por hunk em `invert_with_inline_limit`), contabilizando exclusivamente `inline_bytes` exclusivos não compartilhados com o buffer ativo.
2. **Roteamento automático para `apply_bulk_single_pass`:**
   - `ChangeSet::apply` delega automaticamente para `apply_bulk_single_pass` sempre que o número de hunks `H > 16`, reduzindo edições multi-cursor massivas de $O(H \log N)$ para passagem única $O(N_{\text{touched}} + H)$.
   - Eliminam-se clones redundantes de `ChangeSet` em `Document::undo`, `Document::redo`, `Document::apply_transaction` e `EditorCore::apply_undo_redo`/`apply_edit_tx` por empréstimo direto das revisões do `History`.
3. **Orçamento dinâmico sem perda silenciosa de `current.parent`:**
   - Orçamento de RAM de histórico: `DEFAULT_HISTORY_RAM_BUDGET = 16 MiB` (ajustado de `64 MiB` na emenda de otimização de memória Nível 1; orçamento dinâmico `max(16 MiB, 1.5 * doc_inline_bytes)`).
   - `History::enforce_memory_budget()` **nunca** pode descartar silenciosamente `current.parent` (nem avançar `root` sobre `current`).
   - Quando o orçamento em RAM é excedido, revisões ancestrais frias (ou ramos redo inativos) são marcadas para **transbordo assíncrono em background para o Spill-to-Disk**, trocando seus payloads inline/snapshot por referências de frames do `BackingStore` sem interromper a thread principal nem destruir a cadeia de Undo.

---

### 2.3. Spill-to-Disk Criptografado (`BackingStore` Segmentado)

Para manter RAM previsível mesmo com gigabytes de histórico acumulado sem jamais gravar texto em claro no sistema de arquivos temporário:

- **Segmentação em frames independentes de `64 KiB`:**
  Cada frame possui cabeçalho fixo de **36 bytes** seguido do payload:

  | Campo | Tipo | Tamanho | Papel |
  | :--- | :--- | :---: | :--- |
  | `magic_and_flags` | `[u8; 4]` | 4 B | Assinatura de formato + flags (`COMPRESSED_LZ4` vs `RAW`) |
  | `frame_id` | `u64` | 8 B | Identificador monotônico único do frame (entra no nonce/AAD) |
  | `raw_len` | `u32` | 4 B | Comprimento original em bytes (`<= 65_536`) |
  | `comp_len` | `u32` | 4 B | Comprimento comprimido/gravado antes da tag AEAD |
  | `aead_tag` | `[u8; 16]` | 16 B | Tag de autenticação Poly1305 de 128 bits |
  | **Total do cabeçalho** | | **36 B** | `const _: () = assert!(FRAME_HEADER_BYTES == 36);` |

- **Compressão + Criptografia AEAD efêmera:**
  - Compressão via **`lz4_flex >= 0.14.2`** com *early abort*: se a saída comprimida ultrapassar `~87,5%` de `raw_len` (`comp_len > raw_len - (raw_len >> 3)`), grava o bloco cru com flag `RAW`, evitando expansão e desperdício de CPU em dados já comprimidos/entrópicos.
  - Criptografia autenticada **`XChaCha20-Poly1305`** (`chacha20poly1305`) usando uma chave de **256 bits** e um **`session_salt`** gerados por CSPRNG do SO no início da sessão e mantidos **exclusivamente na RAM** (zerados ao encerrar). O AAD vincula `(magic_and_flags, frame_id, raw_len, comp_len)`, impedindo reordenação ou adulteração silenciosa de frames.
- **Criação segura de arquivo anônimo pelo kernel e proteção anti-`tmpfs`:**
  - **Linux:** abrir com `O_TMPFILE | O_RDWR` (`0o600`), validando antes via `statfs(2)` que `f_type != TMPFS_MAGIC` (`0x0102_1994`) — caso `$TMPDIR` esteja em `tmpfs` (RAM), selecionar fallback em disco real (`$XDG_CACHE_HOME/koda/spill` ou `$HOME/.cache/koda/spill` validado por `statfs`). Fallback para `O_CREAT | O_EXCL | O_RDWR` (`0o600`) + `unlink()` imediato em sistemas de arquivos sem suporte a `O_TMPFILE`.
  - **macOS:** `O_CREAT | O_EXCL | O_RDWR` (`0o600`) + `unlink()` imediato.
  - **Windows:** `CreateFileW` com `FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE` e `dwShareMode = 0` (isolamento exclusivo do processo; usar `DuplicateHandle` quando um worker precisar de handle adicional).
- **Undo sub-milissegundo sem descompressão integral:**
  Ao executar `Ctrl+Z` sobre uma revisão despejada no `BackingStore`, a B+ Tree reintroduz as fatias diretamente como `LeafNode::FilePieces` apontando para um leitor decodificador de frames do `BackingStore` integrado ao `LruPageCache` (**`8 MiB`** padrão, ajustado de `32 MiB` na emenda de otimização de memória Nível 1). Apenas as páginas efetivamente alcançadas pelo `Viewport2D` são decodificadas sob demanda.

---

### 2.4. Promoção Tier 2 de `[untitled]` e Crash-Recovery WAL Opt-in

1. **Promoção automática de `[untitled]`:**
   - Quando `doc.path().is_none()` e `buffer.summary().inline_bytes > 8 MiB` (`TIER2_THRESHOLD_BYTES`, ajustado de `64 MiB` na emenda Nível 1), o `koda-runtime` agenda em background a serialização do snapshot para um `BackingStore` temporário Tier 2 cifrado (mesmo formato de frames `64 KiB` AEAD) e promove o documento atomicamente via troca de geração de armazenamento sem bloquear a digitação.
2. **Crash-Recovery WAL separado do Spill efêmero:**
   - O Spill efêmero morre com a chave de sessão na RAM (zero rastro após crash).
   - O **Crash-Recovery WAL** é um log *append-only* independente, estritamente configurável por `recovery.mode`:
     - `"off"` (padrão *privacy-first* absoluto: zero gravação de recovery em disco);
     - `"keychain"` (chave de criptografia do WAL armazenada no cofre nativo do SO: Credential Manager / Keychain / Secret Service);
     - `"local_0600"` (arquivo local restrito ao usuário com permissões `0o600` / ACL exclusiva no Windows).
   - **Batching de baixa latência:** alterações são coalescidas em memória e enviadas em lote ao worker de I/O a cada **1–2 segundos** (proibido `fsync` por tecla).
   - **Validação de integridade para arquivos Tier 2 na recuperação:** antes de reaplicar entradas de WAL sobre um arquivo base Tier 2, valida-se `(file_len, mtime_ns, inode/file_id)` **e** o pré-hash **`BLAKE3`** dos primeiros `64 KiB` e dos últimos `64 KiB` do arquivo em disco. Qualquer divergência rejeita a reaplicação automática e apresenta recuperação segura ao usuário.

---

### 2.5. Undo na `MarkTree` sem Inflar `SpanEntry` (16 B) nem `MergedFold` (48 B)

- **Identificador geracional `MarkId { index: u32, gen: u32 }`:**
  - `SpanEntry` permanece travado em **16 B** (`id_and_flags` armazena o `slot_index` de 24 bits em `0..24`).
  - `MergedFold` permanece travado em **48 B** (`outermost_fold_id: u32` armazena o `slot_index` de 24 bits, resolvido via `MarkTree::resolve_index`).
  - `MarkTree` mantém uma tabela lateral CoW `Arc<SlotTable>` (`generations: Vec<u32>`, `free_slots: Vec<u32>`), preservando `MarkTree::clone()` em $O(1)$ e rejeitando `MarkId`s obsoletos em $O(1)$.
- **Delta compacto de Undo (`SavedMarkSpans` inline-4):**
  - Durante `mark_tree.splice` / `apply_changeset`, apenas os `SpanEntry` efetivamente alterados/colapsados pertencentes às camadas persistentes (**camada `6` Fold**, **camada `7` Bookmark** e **camadas `8..=31` de plugins com opt-in de undo**) são registrados em um contêiner inline de capacidade 4 (`SmallVec<[SavedMarkSpan; 4]>` ou wrapper inline-4 equivalente sobre `ArrayVec<SavedMarkSpan, 4>` + spillover `Vec`, sem dependências transitivas).
  - No `Ctrl+Z`, cada `SavedMarkSpan` consulta `SlotTable` em $O(1)$ pela geração de seu `MarkId`: marcas removidas manualmente após a edição são ignoradas sem custo nem ressurreição indesejada.

---

### 2.6. Rebind Imutável de `Arc<Tier2Storage>`, Guarda RAII de Temporários e Correções de Integridade

1. **Gerações imutáveis de `Arc<Tier2Storage>` no `SaveCompleted`:**
   - Cada `Tier2Storage` é imutável após criado.
   - Durante o salvamento atômico (`temp + sync_all + fs::rename`), o worker constrói a geração **`G+1`** já **100% indexada em passagem única** sobre os bytes gravados (zero re-leitura do disco após o rename).
   - No `SaveCompleted`, `Document` faz *rebind* do `TextBuffer` para `Arc<Tier2Storage>(G+1)`.
   - `History` e snapshots em voo podem reter `Arc<Tier2Storage>(G)` com **teto rígido de no máximo 1 geração pré-save viva por documento** (ao salvar `G+2`, revisões que ainda referenciam `G` são despejadas para o `BackingStore` antes de liberar `G`).
   - **Fallback Windows (FAT32/exFAT/SMB):** caso `fs::rename` retorne erro de compartilhamento (`ERROR_SHARING_VIOLATION` / `ERROR_ACCESS_DENIED`) porque o handle `G` bloqueia o alvo, executar fechamento temporário coordenado do descritor de `G`, concluir o rename e reabrir atomicamente `G+1`.
2. **Guarda RAII de arquivos temporários:**
   - Eliminar o vetor global `owned_temp_files` de `koda-app` e `koda-tui`.
   - Associar um `TempFileGuard` RAII diretamente dentro de `Arc<Tier2Storage>` (removendo o arquivo temporário no `Drop` da última referência `Arc` após fechar o handle — seguro no Windows e imediato ao fechar aba ou substituir buffer por `SaveCompleted` / novo `ReplaceAllStreamed`).
3. **Atomicidade de `try_remove` e `try_insert` (`rope.rs`):**
   - Salvar `let backup = self.root.clone();` ($O(1)$ `Arc::clone`) antes de qualquer `core::mem::replace(&mut self.root, empty_leaf())` e restaurar `self.root = backup` em **todo** ramo `Err` (splits intermediários e `concat_roots`).
4. **Unicode seguro (`grapheme.rs` e `unicode/word.rs`):**
   - Aplicar `MAX_CROSS_CHUNK_SCAN_BYTES = 4096` + alinhamento seguro de janela UTF-8 em `try_prev_grapheme_boundary` e nos loops `PreContext`.
   - Extrair e migrar `try_word_range_at` / `try_prev_word_boundary` / `try_next_word_boundary` de `layout/viewport.rs` para `unicode/word.rs`, operando sobre fronteiras de *grapheme clusters* UAX #29 (preservando `\r\n` e sequências combinantes, mantendo o teto `MAX_LOCAL_QUERY_BYTES = 512`).

---

## 3. Consequências e Trade-offs

- **Custo de memória de `TextSummary` (`+8 B`):** `InternalNode` passa de `856 B` para `984 B` (ainda `<= 1024 B`). Em 30M linhas (`915 MiB`), `FilePiece` permanece em `56 B` graças a `PieceSummary` (`40 B`), mantendo o *Peak Working Set* na casa de **~12 MiB** (folga ampla sob a meta `<= 16 MiB`).
- **Novas dependências justificadas (Marco 3):** `lz4_flex >= 0.14.2` (Rust puro, sem C/unsafe desnecessário), `chacha20poly1305` (AEAD padrão de indústria) e `blake3` (pré-hash ultra-rápido para validação WAL). Todas são isoladas no subsistema de Spill/WAL sem contaminar o hot-path de digitação nem `koda-core`.
- **Testes existentes a atualizar em conjunto:** `assert_history_budget_invariants` (`edit_proptest.rs:452`) e `oversized_single_tier1_delete_becomes_non_reversible_within_budget` (`history.rs:928`) passam a validar a nova política (preservação de `current.parent` + sinalização/spill de revisões frias).
