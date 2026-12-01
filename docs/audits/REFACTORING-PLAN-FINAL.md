# Plano Final de Refatoração e Escala Extrema — `koda-edit`

- **Data:** 2026-11-30
- **Fase:** Fase A concluída (Auditoria de Impacto + Governança Atualizada; **zero arquivos `.rs` alterados**)
- **ADRs vinculados:** [ADR-010](../architecture/ADR-010-cow-history-aead-spill-and-wal.md), [ADR-011](../architecture/ADR-011-two-tier-clipboard-and-delayed-rendering.md), [ADR-012](../architecture/ADR-012-modular-decomposition-and-session-driver.md)
- **Governança atualizada:** [AGENTS.md](../../AGENTS.md), [README.md](../../README.md)

---

## 1. Linha de Base Inegociável a Preservar em Todos os Marcos

| Métrica / Contrato | Linha de Base Validada | Guarda Automatizado |
| :--- | :--- | :--- |
| Peak Working Set (30M linhas / `915,53 MiB`) | **11,86 MiB** (teto `<= 16 MiB`) | `koda-tui/tests/memory_30m_terminal_guard.rs`, `koda-text/tests/dhat_undo_30m.rs` |
| Abertura Tier 2 (`915 MiB`) | **1,91 ms** | `koda-text/tests/dhat_etapa3_targets.rs`, `koda-core/tests/audit_001_30m_e2e.rs` |
| Alocações por frame (`build_render_frame_into`) | **0 blocos / 0 bytes** | `koda-core/tests/dhat_render_frame_zero_alloc.rs`, `dhat_terminal_160x50_zero_alloc.rs`, `koda-tui/tests/tui_30m_e2e.rs` |
| Arquitetura do núcleo (`koda-core`) | **100% síncrono e headless** (sem `tokio`, `serde`, `Box<dyn Trait>` no hot-path) | `AGENTS.md`, `cargo tree -p koda-core` |
| Pipeline GPU (`koda-render`) | **2 draw calls instanciados** (`QuadInstance` 32 B + `GlyphInstance` 32 B, zero MSAA) | `koda-render/tests/render_pipeline.rs` |
| Higiene de dependências TUI | **0 `trash`, 0 `wasmi`, 0 `wgpu`** | `cargo tree -p koda-tui` |
| Threads no startup do runtime | **3 threads** (`2× io` + `1× watcher`) | `koda-runtime/src/workers/mod.rs:3578` (`etapa4_lazy_workers_...`) |

---

## 2. Mapeamento Forense de Impacto no Repositório Real

### 2.1. Inventário de Arquivos, Structs, Traits e `Cargo.toml` Impactados por Pilar

#### Pilar 1 — Histórico Ilimitado, Spill AEAD, `[untitled]`, WAL, `MarkTree` Undo e Rebind Imutável
| Crate / Arquivo | LOC Atual | Símbolos / Assinaturas Impactadas | Natureza da Alteração |
| :--- | :---: | :--- | :--- |
| `crates/koda-text/src/tree/summary.rs` | 443 | `TextSummary` (40 B → 48 B), novo `PieceSummary` (40 B), `TextSummary::from_inline_str`, `same_text_metrics`, `combine` | Adicionar `pub inline_bytes: u64`; extrair `PieceSummary` (40 B); atualizar assert `== 48` e `PieceSummary == 40` |
| `crates/koda-text/src/tree/node.rs` | 738 | `FilePiece` (56 B preservado via `PieceSummary`), `InternalNode` (`856 B -> 984 B <= 1024 B`), `LeafNode` (`<= 1088 B`) | Usar `PieceSummary` dentro de `FilePiece`; `LeafNode::Inline` popula `inline_bytes = len as u64`; manter `size_of::<FilePiece>() == 56` |
| `crates/koda-text/src/tree/rope.rs` | 6.048 | `TextBuffer::eq` (`:160-165`), `try_insert` (`:806-816`), `try_remove` (`:1045-1064`), `save_to_file` (`:1864-1889`), `apply_bulk_single_pass` (`:4952-5208`), `TempFileGuard` | Corrigir rollback `backup` em `try_remove` e `try_insert`; corrigir `eq` para ignorar `inline_bytes`; construir geração `G+1` 100% indexada no save; acoplar `TempFileGuard` RAII ao `Arc<Tier2Storage>` |
| `crates/koda-text/src/storage/mod.rs` & `loader.rs` & `cache.rs` | 1.737 | `Tier2Storage`, `FileIndexState.summaries` (`OnceLock<PieceSummary>`), `LruPageCache`, `BackgroundIndexer`, `IndexingObserver` | Geração imutável `Arc<Tier2Storage>` + `TempFileGuard` RAII; decodificador de frames `BackingStore` no `LruPageCache`; notificação direta de progresso sem `50 ms` polling |
| `crates/koda-text/src/storage/spill.rs` *(novo)* | — | `BackingStore`, `SpillFrameHeader` (36 B), `SpillSliceRef`, `open_secure_temp_file` (`O_TMPFILE` + `statfs` anti-`tmpfs` / `CreateFileW` `DELETE_ON_CLOSE`) | Novo módulo de spill AEAD (`lz4_flex >= 0.14.2` + `XChaCha20-Poly1305`) |
| `crates/koda-text/src/edit/changeset.rs` | 1.591 | `MAX_UNDO_INLINE_DELETE_BYTES` (`8 MiB -> 64 KiB`), `DeletedPayload` (alias `DeletedSpan`), `SnapshotSlice::estimated_retained_bytes`, `invert_with_inline_limit`, `ChangeSet::apply` | 1 único `Arc<BufferSnapshot>` por revisão; delegar `ChangeSet::apply` → `apply_bulk_single_pass` quando `H > 16`; contabilidade exata via `inline_bytes` |
| `crates/koda-text/src/edit/history.rs` | 1.005 | `DEFAULT_HISTORY_RAM_BUDGET = 64 MiB` (alias `DEFAULT_HISTORY_BUDGET_BYTES`), `History::enforce_memory_budget`, `Revision` (+ `saved_marks`, estado `Spilled`) | Nunca descartar `current.parent`; orçamento dinâmico `max(64 MiB, 1.5 * doc_inline_bytes)`; marcar revisões frias para spill assíncrono; teto de 1 geração pré-save `Arc<Tier2Storage>(G)` |
| `crates/koda-text/src/marks/mod.rs` | 2.892 | `MarkId { index: u32, gen: u32 }`, `SlotTable` (`Arc<SlotTable>` CoW), `SpanEntry` (**16 B preservado**), `SavedMarkSpan`, `MarkUndoDelta`, `MarkTree::splice_with_undo` | `MarkId` geracional sem inflar `SpanEntry` (16 B) nem `MergedFold` (48 B); registro inline-4 nas camadas `6`, `7` e `8..=31` opt-in |
| `crates/koda-text/src/layout/fold_map.rs` | 1.053 | `MergedFold` (**48 B preservado**, `outermost_fold_id: u32` = `MarkId::index()`) | Manter `size_of::<MergedFold>() == 48` |
| `crates/koda-core/src/document.rs` & `folding.rs` & `config.rs` | 3.265 | `Document::undo`/`redo`/`apply_transaction`, `Document::rebind_tier2_generation`, `folding.rs:637` (`MarkTree::resolve_index`), `RecoveryConfig` (`recovery.mode`) | Eliminar clones redundantes de `ChangeSet`; aplicar `MarkUndoDelta`; rebind `G -> G+1` em `SaveCompleted`; adicionar `recovery.mode` (`off`/`keychain`/`local_0600`) |
| `crates/koda-runtime/src/workers/wal.rs` & `spill_worker.rs` *(novos)* | — | `WalWriter` (flush coalescido 1–2 s, `BLAKE3` 64 KiB head/tail + `(file_len, mtime_ns, inode/file_id)`), promoção `[untitled] > 64 MiB`, spill worker | Workers assíncronos dedicados sem `fsync` por tecla |
| `crates/koda-text/Cargo.toml` & `crates/koda-runtime/Cargo.toml` | 96 | Novas deps no Marco 3: `lz4_flex = ">=0.14.2"`, `chacha20poly1305`, `blake3` (e keychain opt-in no runtime para `recovery.mode = "keychain"`) | Isoladas ao subsistema Spill/WAL |

#### Pilar 2 — Área de Transferência (`Clipboard`) em Duas Camadas
| Crate / Arquivo | LOC Atual | Símbolos / Assinaturas Impactadas | Natureza da Alteração |
| :--- | :---: | :--- | :--- |
| `crates/koda-core/src/editor.rs` & `effect.rs` & `input.rs` | 8.841 | Remover `MAX_CLIPBOARD_BYTES` (`:70`); `ClipboardPayload::{Inline, SnapshotSlice}`; `extract_active_selection_text` → `capture_active_selection_payload`; `Action::Copy`/`Cut`/`Paste`; `HostEffect::SetClipboard(ClipboardPayload)` / `RequestClipboardPaste` | Captura `O(1)` sem corte silencioso de `16 MiB`; colagem interna via `apply_bulk_single_pass` quando `os_seq_token` inalterado |
| `crates/koda-runtime/src/lib.rs` | 169 | `ClipboardPort` (`set_payload`, `sequence_token`, `request_paste_async` / resultado com aviso de status bar) | Evoluir contrato síncrono `&str` para contrato reativo baseado em `ClipboardPayload` |
| `crates/koda-app/src/clipboard/` *(substitui `clipboard.rs` 69 L)* | 69 | Provedores nativos: `win32.rs` (`windows-sys 0.61`, `HWND_MESSAGE`, `WM_RENDERFORMAT`/`WM_RENDERALLFORMATS`), `wayland.rs` (`wayland-client`), `x11.rs` (`x11rb` `INCR`), `macos.rs` (`objc2-app-kit` `NSPasteboardItemDataProvider`) | Substituir caminho de texto do `arboard` (removendo `arboard` de `koda-app/Cargo.toml`); isolar FFI `unsafe` com `// SAFETY:` |
| `crates/koda-tui/src/clipboard.rs` & `probe.rs` & `app.rs` | 2.469 | Remover `Osc52Clipboard::last_copied`; usar provedor nativo local quando sem SSH; adicionar `DECRQM CSI ? 5522 $ p` em `PROBE_QUERY_SEQ` (`probe.rs:20`); chunking OSC 5522 (`4–8 MiB`) + fallback OSC 52 (`74_984` B, modo puro sob `tmux` com `set-clipboard on`) + aviso na status bar | Eliminar retenção permanente de `16 MiB` no TUI e atualizar `probe.rs` (e teste `:553`) |
| `crates/koda-app/Cargo.toml` & `crates/koda-tui/Cargo.toml` | 168 | Remover `arboard`; adicionar deps alvo-específicas enxutas (`windows-sys 0.61` com features Clipboard/WinUser, `wayland-client` + `x11rb` no Linux, `objc2-app-kit` no macOS) | Zero vazamento entre plataformas via `[target.'cfg(...)'.dependencies]` |

#### Pilar 3 — Decomposição Modular (SRP/DRY), `SessionDriver`, `chrome_layout`, `koda-process` e Blindagem Cargo
| Crate / Arquivo | LOC Atual | Símbolos / Assinaturas Impactadas | Natureza da Alteração |
| :--- | :---: | :--- | :--- |
| `crates/koda-core/src/editor*.rs` (4 arquivos) | 12.797 | `EditorCore` (60 campos → 6 sub-controladores por valor: `Workspace`, `InputController`, `FindSession`, `OverlayStack`, `LspCoordinator`, `DockState` + `FrameScratch`); `EditorCore::dispatch` (~120 L) | Encapsular campos privados em submódulos `editor/{mod,input,find,overlays,lsp,dock,render,actions}.rs` (`<= 300–400 L`/arquivo); eliminar clone de `picker_state` (`:5673`); corrigir `gc_unreferenced_unmodified_doc` (`workspace.rs:1000`) |
| `crates/koda-core/src/effect.rs` (+ 18 arquivos, 327 referências) | 492 | `CoreEffect::Runtime(RuntimeEffect)` / `CoreEffect::Host(HostEffect)` | Particionar 39 efeitos de runtime e 10 efeitos de host; atualizar os 18 arquivos consumidores atomicamente |
| `crates/koda-core/src/chrome_layout/` *(novo)* | — | `ChromeMetrics` (consolida 17 ramos `is_cell_mode()`), `layout_tab_bar`, `layout_sidebar`, `layout_gutter_slots`, `layout_overlays`, `format_status_bar_segments`, população em passagem única de `HitLayout` | Fonte única zero-alloc para `koda-render/src/scene.rs` (`2.141 L`) e `koda-tui/src/render/projector.rs` (`1.865 L`); corrige desvio de 2 px GPU / 1 col TUI na sidebar e `indexing_state` ausente na status bar do TUI |
| `crates/koda-process/` *(nova crate)* | — | `IsolatedChild` (unifica `koda-lsp/src/process.rs` 418 L + `koda-git/src/process.rs` 365 L), `StderrRingBuffer` + drenadores limitados (unifica 4 cópias), feature opcional `jsonrpc` (`StdioTransport` + framing `Content-Length`) | Eliminar `koda-plugin -> koda-lsp`; adotar `#![forbid(unsafe_code)]` em `koda-lsp` e `koda-git`; manter `koda-term` PTY independente |
| `crates/koda-runtime/src/session.rs` *(novo)* + `workers/` | 3.651 (`workers/mod.rs`) | `SessionDriver<H: UiHost>` (monomorfizado), `TrashAdapter`, `PluginEngineFactory`, `workers/{mod,protocol,pool,io_worker,watcher_worker}.rs` | Remover `~1.938 L` duplicadas entre `koda-app` e `koda-tui` + 268 L de cópias obsoletas em `koda-app` (`apply_workspace_trust_and_catalog`, `SyntaxUiCache`, `resolve_config_path`); remover `koda-index-monitor` (`sleep(50ms)`) |
| `crates/koda-text/src/tree/rope/` *(fatiamento)* | 6.048 | `rope/{mod,edit,coords,coords_walk,cursor,io_save,build_index,split,seam,concat,bulk,tier_stats,invariants}.rs` | Fatiar abaixo de `<= 400 L`/arquivo preservando re-exports `pub(crate)` para `storage/loader.rs`, `search/mod.rs` e `tree/mod.rs` |
| `Cargo.toml` raiz + `koda-runtime`, `koda-app`, `koda-tui` `Cargo.toml` | 308 | `resolver = "3"`; remover `trash` e `wasmi`/`mlua` de `koda-runtime`; corrigir `koda-app/Cargo.toml:38` (leak incondicional); features `dep:` (`lsp`, `git`, `syntax`, `term`) em `koda-runtime`; centralizar `windows-sys`/`compact_str`/`serde_json` em `[workspace.dependencies]` | Blindagem contra Cargo Feature Unification |

#### Pilar 4 — Correções Críticas de Execução e Pontos Cegos
| Crate / Arquivo | Linhas Atuais | Problema Exato | Correção |
| :--- | :---: | :--- | :--- |
| `crates/koda-text/src/tree/rope.rs` | `:806-816`, `:1045-1064` | `try_remove` e `try_insert` substituem `self.root` por `empty_leaf()` sem backup; erro no 2º split ou `concat_roots` zera o buffer | Salvar `let backup = self.root.clone();` e restaurar em todo ramo `Err` |
| `crates/koda-app/src/app/mod.rs` & `crates/koda-tui/src/app.rs` | `:271,:1124,:1815` / `:68,:1207,:333` | `owned_temp_files` global vaza temporários de `ReplaceAllStreamed` até o fim do processo (inclusive em eventos rejeitados por geração/revisão obsoleta) | Substituir por `TempFileGuard` RAII dentro de `Arc<Tier2Storage>` + `create_new(true)` em `search_worker.rs:462` |
| `crates/koda-core/src/editor.rs` | `:4976-4983`, `:5288-5309`, `:5406-5441` | Projeção de todos os `S` cursores fora do viewport (`O(S log N)`), scan `O(V_rows * S)` de seleções e busca linear `O(S * V_rows)` em `row_fold_indices` | `partition_point` em `sel.to() <= vp_byte_range.start` + cursores monotônicos + busca binária em `row_fold_indices` (mantendo `vrow.line_range` já reutilizado em `:5202`) |
| `crates/koda-text/src/unicode/grapheme.rs` | `:90-93`, `:328-347` | `try_prev_grapheme_boundary` e loops `PreContext` sem teto de retrocesso cross-chunk | Aplicar `MAX_CROSS_CHUNK_SCAN_BYTES = 4096` + alinhamento seguro de janela UTF-8 |
| `crates/koda-text/src/layout/viewport.rs` → `unicode/word.rs` | `:2265-2426` | `classify_char` opera em `char`, quebrando grafemas combinantes (`e\u{0301}`) e pares `\r\n` | Migrar para `unicode/word.rs` sobre fronteiras de grafemas UAX #29 mantendo re-exports e `MAX_LOCAL_QUERY_BYTES = 512` |

---

### 2.2. Conflitos, Pontos de Quebra de API Interna e Riscos de Regressão

1. **`TextSummary` (40 B → 48 B) propagando para `FilePiece` e `LeafNode`:**
   - *Risco:* Se `FilePiece` embutisse `TextSummary` (48 B), `FilePiece` subiria para 64 B e `LeafNode::FilePieces` (`ArrayVec<FilePiece, 16>`) bateria em `1088–1096 B` (quebrando `assert!(size_of::<LeafNode>() <= 1088)` em `node.rs:339`).
   - *Mitigação:* Extrair `PieceSummary` (`40 B`) para `FilePiece` e `FileIndexState.summaries` (pois peças em disco sempre têm `inline_bytes == 0`), preservando `FilePiece == 56 B` e `LeafNode <= 1088 B`.
2. **`TextBuffer::eq` (`rope.rs:162`) falhando silenciosamente entre Tier 1 e Tier 2:**
   - *Risco:* `self.summary() != other.summary()` retornaria `false` para dois buffers idênticos onde um é Tier 1 (`inline_bytes == len`) e outro é Tier 2 (`inline_bytes == 0`).
   - *Mitigação:* Introduzir `TextSummary::same_text_metrics(&self, other: &Self) -> bool` (ignorando `inline_bytes`) e utilizá-lo em `TextBuffer::eq` e nos testes mistos (`tier2_integration.rs:336`).
3. **Literais de struct `TextSummary` e `const fn` entre crates:**
   - *Quebra de compilação:* `summary.rs:283` e `tier2_integration.rs:115` constroem `TextSummary` com literal completo; `koda-syntax/src/lib.rs:250,260,585` usa `..TextSummary::ZERO`; `koda-syntax/src/session.rs:136` e `koda-git/src/types.rs:85` são `pub const fn` lendo campos públicos de `TextSummary`.
   - *Mitigação:* Manter todos os campos existentes públicos e planos em `TextSummary` (adicionando `pub inline_bytes: u64` e `ZERO` com `inline_bytes: 0`), atualizando os dois literais completos.
4. **`MergedFold == 48 B` (`fold_map.rs:83`) e `folding.rs:637` com `MarkId` geracional (8 B):**
   - *Risco:* `MergedFold` tem `#[repr(C)]` com 0 bytes de padding (`48 B` exatos) e `koda-core/src/folding.rs:637` chama `MarkId::try_new(fold_id)`.
   - *Mitigação:* `SpanEntry` (16 B) e `MergedFold` (48 B) armazenam apenas o `slot_index` de 24 bits; `MarkTree` mantém `Arc<SlotTable>` CoW e expõe `MarkTree::resolve_index(u32) -> Option<MarkId>` usado por `folding.rs:637`.
5. **Dependência `smallvec` ausente no workspace:**
   - *Conflito:* `smallvec` não está no `Cargo.toml` do workspace nem de `koda-text`/`koda-core` (apenas `arrayvec = "0.7"`).
   - *Mitigação:* Usar contêiner inline zero-dependência sobre `arrayvec::ArrayVec<T, N>` + spillover `Vec<T>` (ex.: `InlineSpans<4>` / `InlineRanges<1>`) — ou adicionar `smallvec = { version = "1", default-features = false }` (zero deps transitivas) caso se deseje compatibilidade de tipo literal `SmallVec<[T; N]>`. Optamos por **zero dependência extra** via wrapper `SmallVec` / `InlineVec<T, N>` fino sobre `ArrayVec` (preservando a regra "Zero dependências desnecessárias" de `AGENTS.md`).
6. **Testes antigos de eviction do `History` (`edit_proptest.rs:452`, `history.rs:928`):**
   - *Conflito:* Testam explicitamente o comportamento defeituoso antigo (`current.parent == None` quando uma única deleção excede 32 MiB).
   - *Mitigação:* Atualizar esses testes no Marco 1/3 para validar o novo invariante (preservação de `current.parent`, marcação de revisões frias pendentes de spill e orçamento dinâmico).
7. **`#![forbid(unsafe_code)]` em `koda-app/src/main.rs` vs. clipboard nativo Win32/macOS:**
   - *Conflito:* Provedores nativos em `windows-sys 0.61` e `objc2-app-kit` exigem blocos `unsafe` mínimos e documentados.
   - *Mitigação:* Alterar `koda-app/src/main.rs` de `#![forbid(unsafe_code)]` para `#![deny(unsafe_code)]` com `#[allow(unsafe_code)]` restrito exclusivamente aos módulos FFI de clipboard (ou isolar em submódulo compartilhado de clipboard local entre `koda-app` e `koda-tui`), mantendo `clippy::undocumented_unsafe_blocks = "deny"`.
8. **`koda-app/Cargo.toml:38` forçando features em `koda-runtime`:**
   - *Bug descoberto:* Linha 38 força `features = ["wasm-plugins", "desktop-trash"]` mesmo com `--no-default-features`.
   - *Mitigação:* Removido integralmente no Marco 4 com a inversão via `TrashAdapter` e `PluginEngineFactory`.
9. **Assinatura de `WorkerHub::start` (9 call sites) e teste de 3 threads (`workers/mod.rs:3578`):**
   - *Risco:* `etapa4_lazy_workers_...` exige `spawned_thread_count() == 3` no startup.
   - *Mitigação:* Manter `WorkerHub::start(wake)` como wrapper com portas padrão + `WorkerHub::start_with_ports(wake, ports)`; substituir `koda-index-monitor` por callback/wake direto do `BackgroundIndexer` sem criar threads extras no startup.
10. **Locks de arquivo no Windows ao desvincular temporários (`ReplaceAllStreamed` e `SaveCompleted`):**
    - *Risco:* `fs::remove_file` falha com `ERROR_SHARING_VIOLATION` enquanto `OsFileReader` mantiver handle aberto; `fs::rename` falha em FAT32/exFAT/SMB se a geração `G` bloquear o arquivo alvo.
    - *Mitigação:* `TempFileGuard` executa `remove_file` somente no `Drop` de `Tier2Storage` **após** fechar o `File` interno; no `SaveCompleted` em FAT32/exFAT/SMB, executar fechamento temporário coordenado do descritor de `G` antes de retentar `fs::rename`.
11. **`partition_point` em seleções que atravessam o viewport (`Ctrl+A`):**
    - *Risco:* Particionar por `sel.from() >= vp_start` pularia seleções que começam antes do viewport e terminam depois.
    - *Mitigação:* Particionar estritamente por `sel.to() <= vp_byte_range.start`.
12. **Queda de `koda-plugin -> koda-lsp` e `tier_counts()`:**
    - *Dependência oculta:* `koda-plugin/src/diff.rs:436` e `koda-git/src/diff_gutter.rs:219` chamam `snap.buffer().tier_counts()`, e `koda-plugin` depende de `koda-lsp` apenas por `IsolatedChild` e `transport.rs`.
    - *Mitigação:* Manter `tier_counts()` compatível durante o fatiamento de `rope.rs`, e incluir feature `jsonrpc` em `koda-process` para eliminar completamente a aresta `koda-plugin -> koda-lsp`.
13. **Desvio de coordenadas no `chrome_layout` e testes de hit-testing:**
    - *Risco:* Alinhar `pad_x` da sidebar (`6.0` vs `8.0` GPU, `1.0` vs `0` TUI) pode deslocar cliques sintéticos em `headless_editor.rs:2274` e `render_pipeline.rs:581`.
    - *Mitigação:* Validar e atualizar as coordenadas de teste junto da extração de `chrome_layout`, confirmando paridade exata entre retângulo desenhado e `HitLayout`.
14. **Teste `probe.rs:553` (`osc52_tmux_dcs`):**
    - *Risco:* Asserta `osc52_tmux_dcs == true` quando `in_tmux == true` sob `Auto`.
    - *Mitigação:* Ao introduzir modo puro sob `tmux` quando `set-clipboard on` for detectado/configurado, atualizar o teste de `probe.rs` cobrindo ambos os cenários (`set-clipboard on` vs. fallback DCS).

---

## 3. Plano de Execução Incremental em 4 Marcos

Cada marco será executado isoladamente na **Fase B**, validado contra todos os portões obrigatórios e fechado com um **commit atômico** antes de iniciar o próximo.

---

### Marco 1 (P0 — Segurança de Dados, Contabilidade Exata e Integridade Unicode)

**Objetivo:** Eliminar todos os riscos imediatos de perda de dados (`try_remove`/`try_insert`, descarte silencioso de `current.parent`, handle stale pós-save, leak de temporários) e estabelecer contabilidade CoW exata + performance bulk no `History`.

#### Arquivos Exatos
- **Alterar:**
  - `crates/koda-text/src/tree/summary.rs` — adicionar `PieceSummary` (`40 B`), `TextSummary.inline_bytes: u64` (`48 B`), `from_inline_str`, `same_text_metrics`.
  - `crates/koda-text/src/tree/node.rs` — `FilePiece` usa `PieceSummary` (preserva `56 B`), `LeafNode::Inline` mantém `inline_bytes = len as u64`, `InternalNode` (`984 B <= 1024 B`).
  - `crates/koda-text/src/tree/rope.rs` — backup `Arc` em `try_remove` (`:1045-1064`) e `try_insert` (`:806-816`); `TextBuffer::eq` usando `same_text_metrics`; `save_to_file` construindo geração `G+1` 100% indexada em passagem única + fallback Windows FAT32/exFAT/SMB para `fs::rename`.
  - `crates/koda-text/src/storage/mod.rs` & `loader.rs` — `FileIndexState.summaries: Box<[OnceLock<PieceSummary>]>`, `TempFileGuard` RAII acoplado ao `Arc<Tier2Storage>` (fecha handle antes de `remove_file`), API de construção de geração imutável `G+1`.
  - `crates/koda-text/src/edit/changeset.rs` — `MAX_UNDO_INLINE_DELETE_BYTES = 64 * 1024`, `DeletedPayload` (alias `DeletedSpan`), 1 único `Arc<BufferSnapshot>` compartilhado por revisão em `invert_with_inline_limit`, `SnapshotSlice::estimated_retained_bytes` baseado em `inline_bytes`, delegação automática `ChangeSet::apply` → `apply_bulk_single_pass` quando `H > 16`.
  - `crates/koda-text/src/edit/history.rs` — `DEFAULT_HISTORY_RAM_BUDGET = 64 * 1024 * 1024` (orçamento dinâmico `max(64 MiB, 1.5 * doc_inline_bytes)`), proibição de descartar `current.parent`, fila de revisões frias elegíveis para spill (preparando gancho do Marco 3), teto de no máximo `1` geração pré-save `Arc<Tier2Storage>(G)` viva por documento.
  - `crates/koda-text/src/unicode/grapheme.rs` — `MAX_CROSS_CHUNK_SCAN_BYTES = 4096` + alinhamento UTF-8 seguro em `try_prev_grapheme_boundary` e loops `PreContext`.
  - `crates/koda-text/src/unicode/word.rs` *(novo)*, `unicode/mod.rs`, `layout/viewport.rs`, `layout/mod.rs`, `lib.rs` — migrar `try_word_range_at`, `try_prev_word_boundary`, `try_next_word_boundary` para fronteiras de grafemas UAX #29 (preservando `\r\n`, `MAX_LOCAL_QUERY_BYTES = 512` e re-exports públicos).
  - `crates/koda-core/src/document.rs`, `editor.rs`, `input.rs` — eliminar clones redundantes de `ChangeSet` em `Document::undo`/`redo`/`apply_transaction` e `EditorCore::apply_undo_redo`/`apply_edit_tx`; `SaveCompleted` carregando geração `G+1` para rebind imutável.
  - `crates/koda-runtime/src/workers/mod.rs` & `search_worker.rs` — `io_worker` emitindo geração `G+1` já indexada em `SaveCompleted`; `search_worker` usando `create_new(true)` + `TempFileGuard` dentro do `TextBuffer` retornado em `ReplaceAllStreamed` (eliminando `temp_path` órfão e removendo `owned_temp_files` de `koda-app/src/app/mod.rs` e `koda-tui/src/app.rs`).
  - `crates/koda-text/tests/tier2_integration.rs` & `edit_proptest.rs` — atualizar literal em `:115`, comparação mista em `:336` e invariantes de `History` em `:452`.

#### Asserções Estáticas Obrigatórias (Marco 1)
```rust
const _: () = assert!(core::mem::size_of::<PieceSummary>() == 40);
const _: () = assert!(core::mem::size_of::<TextSummary>() == 48);
const _: () = assert!(core::mem::align_of::<TextSummary>() == 8);
const _: () = assert!(core::mem::size_of::<FilePiece>() == 56);
const _: () = assert!(core::mem::size_of::<InternalNode>() == 984);
const _: () = assert!(core::mem::size_of::<InternalNode>() <= 1024);
const _: () = assert!(core::mem::size_of::<LeafNode>() <= 1088);
const _: () = assert!(core::mem::size_of::<Operation>() == 24);
const _: () = assert!(core::mem::size_of::<ChangeSet>() == 40);
```

#### Testes & Benchmarks Obrigatórios (Marco 1)
- **Unitários:**
  - `try_remove` falhando no 2º split e em `concat_roots` + `try_insert` falhando em `concat_roots` (truncamento Tier 2): verificar preservação bit-a-bit de `self.root`.
  - `TextBuffer::eq` entre Tier 1 e Tier 2 idênticos (`inline_bytes` diferente, conteúdo igual → `true`).
  - Deleção de `45 MiB` em Tier 1 e de `> 16 GiB` virtual em Tier 2: `can_undo() == true`, `current.parent.is_some()`, undo restaura conteúdo integral.
  - `ChangeSet::apply` com `H = 1000` hunks roteado para `apply_bulk_single_pass` com resultado idêntico ao oráculo.
  - Rebind `SaveCompleted` (`G -> G+1` 100% indexado, re-save `G+2` liberando geração `G`, e drop imediato de `TempFileGuard` ao fechar/substituir buffer `ReplaceAllStreamed`).
  - `try_prev_grapheme_boundary` adversarial com 100.000 marcas combinantes cruzando folhas (tempo `< 1 ms`, sem pânico, alinhamento UTF-8 válido).
  - `unicode/word.rs`: acentos decompostos (`cafe\u{0301}`), emojis ZWJ, pares `\r\n` (jamais pousando entre `\r` e `\n`), e teto `<= 512 B`.
- **`proptest`:** estender `edit_proptest.rs` com máquina de estados `History` multi-cursor + deleções > orçamento + mistura Tier 1/Tier 2.
- **`dhat` / 30M linhas:** `dhat_undo_30m -- --ignored` (`< 20 MiB` heap, `< 10 ms` undo/redo, `< 5 µs` pure-insert invert), `dhat_etapa3_targets -- --ignored` (CR-7 `< 72 MiB`), `dhat_zero_alloc`, `dhat_render_frame_zero_alloc`, `memory_30m_terminal_guard` (`<= 16 MiB`).

#### Critérios de Aceite (Marco 1)
- `cargo test --workspace` e `cargo clippy --workspace --all-targets -- -D warnings` com 0 erros e 0 warnings.
- `cargo tree -p koda-tui` confirma ausência de `trash`/`wasmi`/`wgpu`.
- Zero perda silenciosa de Undo e zero vazamento de temporários `ReplaceAllStreamed`.

---

### Marco 2 (P1 — Render $O(\log S + V_{\text{rows}})$ e Clipboard em Duas Camadas)

**Objetivo:** Eliminar varreduras quadráticas multi-cursor no render, erradicar o corte silencioso de `16 MiB` e o bloqueio de `arboard` na UI thread, e implantar Clipboard em Duas Camadas (interno zero-copy + provedores nativos preguiçosos/streaming + `DECRQM 5522` / OSC 5522 / OSC 52).

#### Arquivos Exatos
- **Alterar:**
  - `crates/koda-core/src/editor.rs`:
    - `build_pane_frame` (`:4976-4983`, `:5288-5309`, `:5406-5441`): filtrar `ranges_snapshot` pelo `vp_byte_range` via `partition_point` sobre `sel.to() <= vp_byte_range.start`, cursores monotônicos para seleção e busca binária/merge monotônico em `row_fold_indices`.
    - Substituir `MAX_CLIPBOARD_BYTES` (`:70`) e `extract_active_selection_text` (`:4681-4719`) por `ClipboardPayload::{Inline(CompactString), SnapshotSlice { snapshot, ranges, total_bytes, os_seq_token }}` + `Action::Copy`/`Cut`/`Paste` com checagem `O(1)` de `os_seq_token` e colagem zero-copy via `apply_bulk_single_pass`.
  - `crates/koda-core/src/effect.rs`, `input.rs`, `config.rs` — adicionar `ClipboardPayload`, limites configuráveis (`clipboard_os_max_bytes` padrão `128 MiB`, `tui.osc5522_max_bytes` padrão `4–8 MiB`, `tui.osc52_max_bytes = 74_984`), aviso não bloqueante na status bar quando exceder teto do SO/terminal.
  - `crates/koda-runtime/src/lib.rs` — atualizar `ClipboardPort` para contrato reativo (`set_payload`, `sequence_token`, `request_paste` / polling de aviso de limite).
  - `crates/koda-app/src/main.rs` — ajustar `#![forbid(unsafe_code)]` para `#![deny(unsafe_code)]` (mantendo `#[allow(unsafe_code)]` estritamente restrito ao módulo FFI de clipboard com `// SAFETY:`).
  - `crates/koda-app/src/clipboard/` *(novo diretório substituindo `clipboard.rs`)*:
    - `mod.rs` — fachada segura + seleção por `#[cfg(target_os = ...)]` (compartilhável para sessão local do `koda-tui`).
    - `win32.rs` — thread dedicada `HWND_MESSAGE` sobre `windows-sys 0.61`, cópia imediata `<= 256 KiB`, `SetClipboardData(CF_UNICODETEXT, NULL)` + `WM_RENDERFORMAT` (`GlobalAlloc` único via `utf16_units`, streaming `64 KiB` bypass LRU, teto `128 MiB`), `ExcludeClipboardContentFromMonitorProcessing` + `CanIncludeInClipboardHistory = 0` + `CanUploadToCloudClipboard = 0`, guarda dupla `GetClipboardOwner()` no `WM_RENDERALLFORMATS` `<= 16 MiB`, `GetClipboardSequenceNumber()`.
    - `linux.rs` — Wayland (`wayland-client`: `ext-data-control-v1` → `wlr-data-control` → `wl_data_device`, streaming `64 KiB` bypass LRU no `fd` da pipe, `x-kde-passwordMangagerHint`, `cancelled`) + X11 (`x11rb`: `SelectionRequest` direto `<= 256 KiB`, `INCR` `256 KiB`/chunk acima disso, `SelectionClear`).
    - `macos.rs` — `objc2-app-kit`: `NSPasteboardItemDataProvider` acima de `256 KiB`, `NSPasteboardContentsCurrentHostOnly` + `org.nspasteboard.TransientType`, `changeCount`, teto `128 MiB`, `clearContents()` explícito antes de `terminate:` / `Drop`.
  - `crates/koda-app/Cargo.toml` — remover `arboard`; adicionar deps alvo-específicas enxutas (`windows-sys 0.61`, `wayland-client`/`x11rb`, `objc2-app-kit`).
  - `crates/koda-tui/src/clipboard.rs`, `probe.rs`, `app.rs`, `Cargo.toml` — remover `Osc52Clipboard::last_copied`; usar clipboard nativo quando local (sem SSH); adicionar `DECRQM CSI ? 5522 $ p` em `PROBE_QUERY_SEQ`; implementar chunking OSC 5522 (`4–8 MiB`) + fallback OSC 52 (`74_984` B, modo puro sob `tmux` quando `set-clipboard on`) + aviso na status bar; atualizar testes em `probe.rs` e `clipboard.rs`.

#### Asserções Estáticas Obrigatórias (Marco 2)
- Manter todas as asserções do Marco 1 + `QuadInstance == 32`, `GlyphInstance == 32`, `ScreenCell == 24`.

#### Testes & Benchmarks Obrigatórios (Marco 2)
- **Unitários:**
  - `build_pane_frame` com `S = 5.000` cursores + seleção `Ctrl+A` atravessando o viewport: confirmar projeção exata de seleções e cursores visíveis (e tempo `< 500 µs`).
  - `ClipboardPayload::SnapshotSlice` em buffer de `> 64 MiB`: `Copy` e `Cut` em `< 50 µs` sem alocar `String`; `Paste` com `os_seq_token` inalterado compartilha nós CoW; `Paste` com `os_seq_token` alterado consulta provedor externo.
  - Testes do protocolo de streaming/chunking: Win32 cálculo de `GlobalAlloc` UTF-16 + flags de privacidade; X11 `INCR` state machine; TUI `DECRQM 5522` parsing + chunking OSC 5522 + fallback OSC 52 + `tmux` pure mode + aviso de status bar; verificação de que `Osc52Clipboard` retém `0 B` de `last_copied`.
- **`dhat` / 30M linhas:**
  - `dhat_render_frame_zero_alloc` (`0` blocos / `0` bytes — incluindo teste adicional com múltiplos cursores).
  - `dhat_terminal_160x50_zero_alloc` (`0` blocos / `0` bytes).
  - `tui_30m_e2e` e `memory_30m_terminal_guard` (`Peak Working Set <= 16 MiB` inclusive após `Ctrl+A` → `Ctrl+C`).

#### Critérios de Aceite (Marco 2)
- `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo tree -p koda-tui` (zero `arboard`, zero `trash`, zero `wasmi`, zero `wgpu`).
- Zero bloqueio da UI thread em `Ctrl+C` grande e zero corte silencioso em `16 MiB`.

---

### Marco 3 (P1/P2 — Spill Criptografado AEAD, Promoção `[untitled]`, `MarkTree` Undo e WAL Opt-in)

**Objetivo:** Tornar o histórico efetivamente ilimitado sem estourar RAM, dar persistência Tier 2 cifrada a `[untitled] > 64 MiB`, habilitar Undo na `MarkTree` com `MarkId` geracional e entregar Crash-Recovery WAL opt-in seguro.

#### Arquivos Exatos
- **Criar:**
  - `crates/koda-text/src/storage/spill.rs` — `BackingStore` de frames de `64 KiB` (cabeçalho fixo de `36 B`), `lz4_flex >= 0.14.2` (*early abort* `> 87,5%` → `RAW`), `XChaCha20-Poly1305` com chave 256-bit + `session_salt` efêmeros em RAM, criação segura pelo kernel (Linux `O_TMPFILE` + `statfs` anti-`tmpfs` / fallback `O_CREAT|O_EXCL`+`unlink`; macOS `O_CREAT|O_EXCL`+`unlink`; Windows `CreateFileW` `FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE`, `dwShareMode = 0` + `DuplicateHandle`), leitor de frames integrado ao `LruPageCache` (16–32 MiB).
  - `crates/koda-runtime/src/workers/spill_worker.rs` — worker assíncrono de transbordo de revisões frias do `History` e promoção em background de `[untitled] > 64 MiB` para Tier 2 cifrado.
  - `crates/koda-runtime/src/workers/wal.rs` — WAL *append-only* separado do spill efêmero, configurável por `recovery.mode = "off" | "keychain" | "local_0600"`, flush coalescido em lote a cada `1–2 s` (zero `fsync` por tecla), validação de arquivos Tier 2 via `(file_len, mtime_ns, inode/file_id)` + `BLAKE3` dos primeiros e últimos `64 KiB`.
- **Alterar:**
  - `crates/koda-text/Cargo.toml` & `crates/koda-runtime/Cargo.toml` — adicionar `lz4_flex = "0.14.2"` (ou `>= 0.14.2`), `chacha20poly1305`, `blake3` (e integração keychain opt-in no runtime).
  - `crates/koda-text/src/storage/cache.rs` & `mod.rs` — suporte a leitura sob demanda de `LeafNode::FilePieces` apontando para frames do `BackingStore` no `LruPageCache` (Undo sub-milissegundo sem descompressão integral).
  - `crates/koda-text/src/edit/history.rs` & `changeset.rs` — integração completa com referências de revisão despejada no `BackingStore` e restauração preguiçosa via `LeafNode::FilePieces` no `Ctrl+Z`.
  - `crates/koda-text/src/marks/mod.rs` — `MarkId { index: u32, gen: u32 }`, `Arc<SlotTable>` CoW, `SavedMarkSpan` em contêiner inline-4 para camadas persistentes (`6` Fold, `7` Bookmark, `8..=31` plugins opt-in), `MarkTree::splice_with_undo` / `restore_saved_marks` (ignorando em `O(1)` marcas cuja geração mudou) e `MarkTree::resolve_index`.
  - `crates/koda-text/src/layout/fold_map.rs` & `crates/koda-core/src/folding.rs` (`:637`) — manter `MergedFold == 48 B` usando `slot_index` e resolver via `MarkTree::resolve_index`.
  - `crates/koda-core/src/document.rs`, `config.rs`, `editor.rs`, `effect.rs`, `input.rs` — conectar promoção `[untitled] > 64 MiB`, eventos/efeitos de spill e WAL, restauração de `MarkUndoDelta` em `Document::undo`/`redo`, configuração `recovery.mode`.

#### Asserções Estáticas Obrigatórias (Marco 3)
```rust
const _: () = assert!(core::mem::size_of::<SpanEntry>() == 16);
const _: () = assert!(core::mem::align_of::<SpanEntry>() == 8);
const _: () = assert!(core::mem::size_of::<MergedFold>() == 48);
const _: () = assert!(SPILL_FRAME_HEADER_BYTES == 36);
```

#### Testes & Benchmarks Obrigatórios (Marco 3)
- **Unitários:**
  - `BackingStore`: roundtrip de frames compressíveis (`LZ4`) e incompressíveis (`RAW` *early abort* `> 87,5%`), detecção de adulteração de cabeçalho/tag/frame_id (AAD falha `AEAD`), rejeição de `tmpfs` (teste com `statfs` simulado/real no Linux), limpeza automática ao fechar handle (`DELETE_ON_CLOSE` / unlinked fd).
  - Undo sub-milissegundo de revisão despejada de `> 128 MiB`: confirma reintrodução como `LeafNode::FilePieces` sem descompressão integral e RAM sob teto.
  - Promoção automática de `[untitled]` acima de `64 MiB` para Tier 2 cifrado mantendo conteúdo e cursores.
  - `MarkTree` undo: edição destrutiva colapsando Fold (`6`), Bookmark (`7`) e plugin opt-in (`8..=31`) restaurada no `Ctrl+Z`; marca removida manualmente antes do `Ctrl+Z` ignorada em `O(1)` via geração; camadas `0..=5` não restauradas.
  - WAL: modo `"off"` grava zero bytes em disco; modo `"local_0600"` recupera edições pós-crash simulado; mutação externa em arquivo Tier 2 (alterando `mtime`/tamanho ou 1 byte nos primeiros/últimos `64 KiB`) bloqueia reaplicação via `BLAKE3` + metadados.
- **`proptest`:** estender `marks_proptest.rs` com `MarkId` geracional + `splice_with_undo` + remoção concorrente; `fold_proptest.rs` com `resolve_index`.
- **`dhat` / 30M linhas:** `dhat_undo_30m -- --ignored`, `dhat_zero_alloc`, `dhat_render_frame_zero_alloc`, `memory_30m_terminal_guard`.

#### Critérios de Aceite (Marco 3)
- `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo tree -p koda-tui` (zero `trash`/`wasmi`/`wgpu`).
- Zero texto em claro no spill, zero `fsync` por tecla no WAL e `SpanEntry == 16 B` / `MergedFold == 48 B` intactos.

---

### Marco 4 (P2/P3 — Decomposição Modular SRP/DRY, `SessionDriver`, `chrome_layout`, `koda-process` e Higiene Cargo)

**Objetivo:** Pagar integralmente a dívida estrutural de modularidade, eliminar `~2.400 L` de duplicação entre `koda-app` e `koda-tui`, unificar geometria GPU/TUI, extrair `koda-process`, acabar com polling `50 ms` e blindar o grafo Cargo contra *Feature Unification*.

#### Arquivos Exatos
- **Criar `crates/koda-process/`:**
  - `crates/koda-process/Cargo.toml` (`default = []`, `jsonrpc = ["dep:crossbeam-channel", "dep:serde", "dep:serde_json"]`).
  - `crates/koda-process/src/{lib.rs, child.rs, unix.rs, windows.rs, stderr.rs, transport.rs}` (~400 LOC núcleo + `transport.rs` atrás de `jsonrpc`).
  - **Atualizar consumidores:** remover `crates/koda-lsp/src/process.rs` (`418 L`) e `crates/koda-git/src/process.rs` (`365 L`), mover núcleo genérico de `koda-lsp/src/transport.rs` para `koda-process` (mantendo `WritePriority::for_method` em `koda-lsp`), remover dependência `koda-lsp` de `crates/koda-plugin/Cargo.toml`, unificar drenadores de `stderr` em `koda-plugin/{stdio,format,capability}.rs` e `koda-git/src/cli_backend.rs`, habilitar `#![forbid(unsafe_code)]` em `koda-lsp` e `koda-git`.
- **Fatiar `crates/koda-text/src/tree/rope.rs` (`6.048 L`):**
  - Substituir por `crates/koda-text/src/tree/rope/{mod,edit,coords,coords_walk,cursor,io_save,build_index,split,seam,concat,bulk,tier_stats,invariants}.rs` (`<= 300–400 L`/arquivo), movendo testes extensos para `crates/koda-text/tests/`.
- **Fatiar `EditorCore` (`12.797 L`) e extrair `koda_core::chrome_layout`:**
  - Substituir `editor.rs`, `editor_lsp.rs`, `editor_sidebar.rs`, `editor_terminal.rs` por `crates/koda-core/src/editor/{mod.rs (~120 L dispatch), input_ctrl.rs, find_session.rs, overlay_stack.rs, lsp_coord.rs, dock_state.rs, render_build.rs, actions.rs, scratch.rs}` compondo os 6 sub-controladores por valor + `FrameScratch` via *split borrows*; eliminar clone por frame de `picker_state` (`:5673`); corrigir `gc_unreferenced_unmodified_doc` em `workspace.rs:1000` para emitir cleanup ao fechar abas modificadas.
  - Criar `crates/koda-core/src/chrome_layout/{mod.rs, metrics.rs, tabs.rs, sidebar.rs, status_bar.rs, overlays.rs}` puro e sem alocações gerando primitivas + `HitLayout` em passagem única; migrar `crates/koda-render/src/scene.rs` e `crates/koda-tui/src/render/projector.rs` para consumi-lo.
  - Particionar `crates/koda-core/src/effect.rs` em `CoreEffect::Runtime(RuntimeEffect)` / `CoreEffect::Host(HostEffect)` e atualizar todas as 327 referências em 18 arquivos.
- **Unificar `koda-app` e `koda-tui` via `SessionDriver<H: UiHost>` + Fatiar `workers/` + Remover polling `50 ms`:**
  - Criar `crates/koda-runtime/src/session.rs` (`SessionDriver<H: UiHost>` monomorfizado, zero `Box<dyn Trait>`) e `crates/koda-runtime/src/ports.rs` (`TrashAdapter`, `PluginEngineFactory`, `ProgrammablePluginEngine`).
  - Fatiar `crates/koda-runtime/src/workers/mod.rs` (`3.651 L`) em `workers/{mod,protocol,pool,io_worker,watcher_worker}.rs`.
  - Substituir `spawn_tier2_progress_monitor` (`thread::sleep(50 ms)`) por notificação direta do `BackgroundIndexer` (`koda-text/src/storage/loader.rs`) via `CoalescedWaker` (mantendo `0 B` retidos em `dhat_etapa3_targets` CR-6, `spawned_thread_count() == 3` em `workers/mod.rs:3578` e cobrindo também `ReplaceAllStreamed`).
  - Reduzir `crates/koda-app/src/app/mod.rs` (`2.333 L`) e `crates/koda-tui/src/app.rs` (`1.706 L`) a implementações enxutas de `UiHost`, removendo as `~1.938 L` duplicadas e as `268 L` obsoletas em `koda-app` (`apply_workspace_trust_and_catalog`, `SyntaxUiCache`, `resolve_config_path`).
- **Blindagem Cargo (`resolver = "3"` + Inversão de Dependências):**
  - `Cargo.toml` raiz: `resolver = "3"`, adicionar `crates/koda-process` em `members`, centralizar `windows-sys`, `compact_str`, `serde_json`, `toml-spanner` em `[workspace.dependencies]`.
  - `crates/koda-runtime/Cargo.toml`: remover `trash`, `desktop-trash`, `wasm-plugins` (`wasmi`) e `script-luau` (`mlua`); tornar opcionais com `dep:` os subsistemas `lsp = ["dep:koda-lsp"]`, `git = ["dep:koda-git"]`, `syntax = ["dep:koda-syntax"]`, `term = ["dep:koda-term"]`.
  - `crates/koda-app/Cargo.toml`: corrigir linha 38 (parar de forçar features em `koda-runtime`); adicionar `trash` (`optional = true` sob `desktop-trash`), `OsTrashAdapter` e `DesktopPluginEngineFactory` (`koda-plugin/wasm-plugins`); remover dependência direta desnecessária de `koda-git`.
  - `crates/koda-tui/Cargo.toml`: habilitar apenas os subsistemas `koda-runtime` desejados sem `trash`/`wasmi`/`wgpu`.

#### Asserções Estáticas Obrigatórias (Marco 4)
- Manter 100% das asserções dos Marcos 1–3 (`PieceSummary == 40`, `TextSummary == 48`, `FilePiece == 56`, `InternalNode <= 1024`, `LeafNode <= 1088`, `SpanEntry == 16`, `MergedFold == 48`, `GitHunk == 16`, `TreeNode == 48`, `ScreenCell == 24`, `QuadInstance == 32`, `GlyphInstance == 32`, `WindowsJobObject` 64/32-bit em `koda-process`).

#### Testes & Benchmarks Obrigatórios (Marco 4)
- **Unitários / Integração:**
  - `koda-process`: isolamento PGID/Job Object, dreno de `stderr` limitado, framing `Content-Length` (`jsonrpc`), shutdown gracioso + `waitpid`.
  - `chrome_layout`: paridade exata de coordenadas entre GPU (`render_pipeline.rs`), TUI (`projector.rs`) e `HitLayout` (incluindo chevron da sidebar e `indexing_state` na status bar).
  - `SessionDriver<MockUiHost>`: ciclo completo `CoreEffect::Runtime` → `WorkerHub` → `WorkerEvent` → `InputEvent` sem janela/TTY.
  - `BackgroundIndexer` push notification: verificar progresso e conclusão sem `thread::sleep(50 ms)` e `dhat_etapa3_targets` CR-6 (`0 B` retidos ao fechar aba durante indexação) + `etapa4_lazy_workers_...` (`spawned_thread_count() == 3`).
  - `TrashAdapter` fail-closed no TUI e `PluginEngineFactory` no-op no TUI.
  - Builds modulares: `cargo check -p koda-runtime --no-default-features` (sem `lsp`/`git`/`syntax`/`term`/`trash`/`wasmi`) e `cargo check -p koda-app --no-default-features`.
- **`dhat` / 30M linhas:**
  - `dhat_render_frame_zero_alloc` (`0` blocos / `0` bytes — incluindo picker aberto após remoção do clone de `picker_state`).
  - `dhat_terminal_160x50_zero_alloc` (`0` blocos / `0` bytes).
  - `tui_30m_e2e` (`0` blocos / `0` bytes) e `memory_30m_terminal_guard` (`Peak Working Set <= 16 MiB`).

#### Critérios de Aceite (Marco 4)
- `cargo test --workspace` e `cargo clippy --workspace --all-targets -- -D warnings` com 0 erros e 0 warnings.
- `cargo tree -p koda-tui` comprova ausência absoluta de `trash`, `wasmi` e `wgpu`.
- `cargo tree -p koda-plugin` comprova ausência absoluta de `koda-lsp`.
- `cargo tree -p koda-runtime` comprova ausência absoluta de `trash`, `wasmi`, `winit`, `wgpu`, `termina`.
- `EditorCore::dispatch` `<= 150` linhas; módulos refatorados respeitam a meta `<= 300–400` linhas/arquivo.

---

## 4. Portão de Validação Padrão ao Final de Cada Marco (Fase B)

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo tree -p koda-tui
cargo test -p koda-core --test dhat_render_frame_zero_alloc
cargo test -p koda-core --test dhat_terminal_160x50_zero_alloc
cargo test -p koda-tui --test tui_30m_e2e
cargo test -p koda-tui --test memory_30m_terminal_guard
cargo test -p koda-text --test dhat_undo_30m -- --ignored
cargo test -p koda-text --test dhat_etapa3_targets -- --ignored
```

**Estado atual:** Fase A concluída. **Aguardando revisão e aprovação explícita antes de iniciar o Marco 1 na Fase B.**
