# Auditoria Técnica Geral e Arquitetural — `koda-edit`

**Escopo:** Revisão estática e arquitetural completa do workspace (`11` crates em `crates/`), abrangendo topologia Cargo, aderência a SRP/DRY, modelos de execução extrema em memória (Histórico, Clipboard, Ciclo de Vida de Buffers e Tier 2), pontos cegos algorítmicos/operacionais e plano de reestruturação modular.  
**Restrição:** Diagnóstico puramente factual, sem modificações de código.

---

## Sumário Executivo

O `koda-edit` apresenta uma fundação de dados sólida em `koda-text` e uma separação rigorosa nas folhas inferiores do grafo de dependências (`koda-text` e `koda-core` respeitam a ausência de dependências de UI, GPU, LSP, Git, Wasm e runtimes async definida em `AGENTS.md`). Contudo, à medida que as fases 2 a 6 evoluíram, o crescimento de funcionalidades concentrou complexidade operacional em **god-objects** (`EditorCore` com **12.797 linhas** em 4 arquivos) e **hubs monolíticos** (`koda-runtime`), gerando duplicação pesada entre as cascas executáveis (`koda-app` e `koda-tui`) e gargalos críticos de memória/latência quando submetido a edições massivas, seleções grandes ou arquivos Tier 2.

Os **5 achados de maior impacto imediato** são:
1. **Perda silenciosa de Undo e explosão de RAM em Tier 1 / buffers grandes:** deleções acima de `DEFAULT_HISTORY_BUDGET_BYTES` (**32 MiB**) em arquivos Tier 1 (`<= 64 MiB`) ou buffers não salvos acionam `enforce_memory_budget()` que avança `self.root = self.current`, zerando o histórico de Undo de forma silenciosa e irreversível. Em Tier 2, `estimated_retained_bytes()` divide `self.len() / 512`, ignorando folhas `LeafNode::Inline` materializadas em RAM e eliminando Undo em arquivos `>= 16 GiB`.
2. **Bug de mutação parcial em `TextBuffer::try_remove`:** em caso de erro de I/O na segunda divisão da árvore (`rope.rs:1047-1060`), `self.root` permanece substituído por `empty_leaf()`, corrompendo o buffer em memória sem restaurar `old_root`.
3. **Clipboard com corte silencioso de 16 MiB, múltiplas cópias contíguas e bloqueio na UI thread:** seleções acima de `MAX_CLIPBOARD_BYTES` (**16 MiB**) falham silenciosamente em `Copy` e `Cut` (`return None` sem aviso); seleções até 16 MiB alocam `String` contígua e bloqueiam o loop `winit` com IPC/conversão UTF-16 síncrona via `arboard`, enquanto `Osc52Clipboard` retém os 16 MiB completos em `last_copied` mesmo enviando no máximo `74.984` bytes via OSC 52.
4. **Buffers novos/anônimos 100% em RAM volátil sem spill Tier 2 nem WAL:** `[untitled]` e colagens massivas permanecem inteiramente em `LeafNode::Inline` sem promoção para armazenamento em disco, sem journal de crash recovery (agravado por `panic = "abort"`), e sem rebind de `Tier2Storage` após `SaveCompleted` em arquivos Tier 2 salvos in-place.
5. **Desacoplamento ilusório com duplicação entre `koda-app` e `koda-tui`:** espelhamento manual entre `CoreEffect`/`WorkerJob` e `WorkerEvent`/`InputEvent` resulta em ~1.900 linhas de *dispatch/drain* duplicado nas duas cascas (incluindo uma cópia obsoleta de `apply_workspace_trust_and_catalog` em `koda-app`), além de *feature unification* do workspace vazar `trash 5.4.0` + `windows 0.62.2` para `koda-tui` em builds `--workspace`.

---

## 1. Tabela de Hotspots Críticos

Foram mapeados **104 arquivos** em `src/**/*.rs` (excluindo arquivos dedicados de testes/benchmarks) acima de **300 linhas**. Os principais hotspots críticos de tamanho, acoplamento e risco operacional são:

| Arquivo | Linhas | Violação Principal | Risco Operacional / Arquitetural | Solução Sugerida |
| :--- | :---: | :--- | :--- | :--- |
| `crates/koda-core/src/editor.rs` (+ `editor_lsp.rs`, `editor_terminal.rs`, `editor_sidebar.rs`) | **7.892** *(12.797 somados)* | **SRP / God Object:** `EditorCore` concentra ~45 campos mutados por `pub(crate)` em 4 arquivos (`dispatch` 746 L, `execute_action` 585 L, `build_pane_frame` 542 L, `handle_pointer_down` 478 L). | Regressões cruzadas entre subsistemas, loops `O(V_rows * S)` no render, impossibilidade de testar domínios isoladamente. | Fatiar `EditorCore` em serviços coesos (`FindSession`, `OverlayRouter`, `LspCoordinator`, `TerminalDockState`, `PaneProjection`) com métodos de comando restritos. |
| `crates/koda-text/src/tree/rope.rs` | **6.048** | **SRP:** mistura API pública `TextBuffer`, cursores (`LeafCursor`/`Chunks`), lógica Tier 2 (`FileIndexState`), queries UTF-8/UTF-16, rebalanceamento B+, reparo CRLF, bulk builder e `proptest`. | Alto risco em caminhos de erro (`try_remove` deixa `root` vazio em erro de I/O); dificuldade de auditar invariantes de segurança. | Extrair `tree/ops.rs`, `tree/tier2_index.rs`, `tree/cursors.rs`, `tree/bulk.rs` e `tree/point.rs`, movendo testes para `tests/`. |
| `crates/koda-runtime/src/workers/mod.rs` | **3.651** | **SRP / DRY:** define `WorkerJob`/`WorkerEvent`, pool `LazyWorkerSlot`, `io_worker`, polling `sleep(50ms)` Tier 2 e `run_watcher_thread` (337 L). | Hub monolítico acopla todos os 7 domínios OS; polling de 50 ms por arquivo Tier 2; *boilerplate* massivo de encaminhamento. | Dividir `workers/` por domínio (`io.rs`, `watcher.rs`, `search.rs`, `tier2_progress.rs`), substituir polling por canal de notificação de progresso e extrair traits de runtime. |
| `crates/koda-text/src/marks/mod.rs` | **2.892** | **SRP:** árvore B+ de intervalos, alocador de camadas de plugins, utilitários de sobreposição e testes em único arquivo. | Eleva carga cognitiva para validar `size_of::<SpanEntry>() == 16` e isolamento de camadas. | Separar `marks/tree.rs`, `marks/layers.rs` e `marks/query.rs`. |
| `crates/koda-lsp/src/proto.rs` | **2.768** | **SRP:** aglutina tipos de protocolo LSP 3.17/3.18, conversores `koda_lsp::Uri`, serialização manual e testes. | Manutenção frágil ao expandir capabilities LSP (*codeAction*, *semanticTokens*, *callHierarchy*). | Modularizar em `proto/{envelope,uri,positions,diagnostics,completion,actions}.rs`. |
| `crates/koda-plugin/src/manifest.rs` | **2.663** | **SRP:** parsing manual via `toml-spanner`, validação de esquema, resolução de pacotes declarativos e permissões juntos. | Validação de confiança/manifesto acoplada à modelagem de dados de plugins. | Extrair `manifest/model.rs`, `manifest/parser.rs` e `manifest/validate.rs`. |
| `crates/koda-text/src/layout/viewport.rs` | **2.471** | **SRP / Blind Spot:** projeta `Viewport2D`, calcula quebra de linha e contém `classify_char` ingênuo para seleção/navegação de palavras. | `classify_char` opera em `char`, quebrando grafemas decompostos (`e\u{0301}`); arquivo mistura layout 2D com tokenização lexical. | Mover navegação/seleção de palavras baseada em grafemas para `unicode/word.rs` e separar projeção de linha em `layout/row_builder.rs`. |
| `crates/koda-app/src/app/mod.rs` | **2.333** | **DRY / UI Blocking:** `execute_effects` (~500 L) e `drain_worker_events` (~525 L) duplicam `koda-tui`; contém cópia obsoleta de `apply_workspace_trust_and_catalog` (162 L); chama `arboard` síncrono na thread `winit`. | Divergência comportamental silenciosa entre Desktop e TUI; travamento da UI thread em cópia/cola grande. | Mover despacho de `CoreEffect` -> `WorkerJob` e `WorkerEvent` -> `InputEvent` para `koda-runtime`, deixando nas UIs apenas `UiBackend` (clipboard, janela, redraw). |
| `crates/koda-lsp/src/supervisor.rs` | **2.163** | **SRP:** mistura ciclo de vida de processo filho (Unix PGID / Windows Job Object), máquina de estado causal (`didChange`/flush) e roteamento de requests. | Acoplamento entre primitivas OS de processo e lógica de protocolo causal LSP. | Extrair `process_group.rs` (reutilizável por `koda-plugin/stdio.rs`) e `causal_queue.rs`. |
| `crates/koda-render/src/scene.rs` | **2.141** | **DRY:** percorre e calcula geometria de abas, sidebar, pane, status bar, bottom dock e 7 overlays em lógica paralela à de `projector.rs`. | Divergência visual/layout entre GPU (`koda-render`) e TUI (`koda-tui`) e funções longas difíceis de perfilar. | Introduzir um iterador/descritor de geometria agnóstico em `koda-core` ou subcrate compartilhada de layout UI. |
| `crates/koda-plugin/src/stdio.rs` | **2.140** | **DRY / SRP:** reimplementa supervisão/framing JSON-RPC stdio separada de `koda-lsp/supervisor.rs` + `transport.rs` (1.116 L). | Duplicação de regras de drenagem de `stderr`, shutdown gracioso e isolamento de processos filhos. | Extrair camada comum de transporte/supervisão `stdio` parametrizada ou reutilizável entre `koda-lsp` e `koda-plugin`. |
| `crates/koda-runtime/src/workers/lsp_worker.rs` | **2.007** | **SRP:** orquestra pool de clientes, cache de símbolos, conversão de edições e tradução de eventos em um só módulo. | Difícil rastrear ordenação causal e cancelamentos (`$/cancelRequest`) em múltiplos documentos abertos. | Quebrar em `lsp_router.rs`, `lsp_edits.rs` e `lsp_results.rs`. |
| `crates/koda-tui/src/render/projector.rs` | **1.865** | **DRY:** espelha manualmente a lógica de construção de chrome e overlays de `koda-render/src/scene.rs`. | Custo dobrado para cada novo overlay, painel ou widget de barra de status. | Unificar modelo de `RenderFrame`/chrome com descritores declarativos consumidos por ambos renderizadores. |
| `crates/koda-tui/src/app.rs` | **1.706** | **DRY / Memória:** `execute_effects` (~470 L) e `drain_worker_events` (~425 L) replicam `koda-app`; `Osc52Clipboard` retém 16 MiB na heap; `owned_temp_files` só limpa ao encerrar processo. | Vazamento de RAM no clipboard TUI e acúmulo de arquivos temporários em sessão longa. | Delegar bridging efeito/evento para `koda-runtime`; limitar `last_copied` no TUI e gerenciar temp files via RAII por documento/operação. |
| `crates/koda-text/src/edit/changeset.rs` | **1.591** | **Algoritmo:** `ChangeSet::apply` aplica hunks em loop sequencial `O(H * log N)` com 5 queries de ponto por hunk; `invert_with_inline_limit` clona `TextBuffer` por hunk após 8 MiB. | Degradação quadrática/log-linear em edições multi-cursor massivas e pressão na heap em deleções grandes. | Unificar `apply_hunk` com o caminho `apply_bulk_single_pass` quando `H > limiar` e usar um único `Arc` de snapshot por revisão. |

> **Outros arquivos acima de 800 linhas que merecem fatiamento gradual:** `grid.rs` (1.837), `search/mod.rs` (1.832), `file_tree.rs` (1.803), `syntax/provider.rs` (1.648), `core/lsp.rs` (1.543), `inlay_map.rs` (1.433), `config.rs` (1.384), `editor_terminal.rs` (1.315), `keymap.rs` (1.311), `workspace.rs` (1.252), `wasm.rs` (1.200), `editor_sidebar.rs` (1.173), `capability.rs` (1.139), `transport.rs` (1.116), `cli_backend.rs` (1.095), `luau.rs` (1.065), `wgpu_backend.rs` (1.054), `fold_map.rs` (1.053), `document.rs` (1.043), `cli_tools.rs` (1.035), `rasterizer.rs` (1.033), `history.rs` (1.005), `registry.rs` (1.003), `hit_test.rs` (1.001), `theme.rs` (975), `view.rs` (973), `loader.rs` (884), `overlay.rs` (878), `session.rs` (850), `terminal.rs` (849), `folding.rs` (838), `render_frame.rs` (837), `diff.rs` (835), `format.rs` (833), `font_manager.rs` (822).

---

## 2. Higiene de Código, Modularidade, DRY/SRP e Topologia do Workspace

### 2.1. Diagnóstico de Violações de SRP e Acoplamento Interno

1. **`EditorCore` como God Object de 12.797 linhas:**
   - Embora os métodos tenham sido espalhados fisicamente entre `editor.rs` (7.892 L), `editor_lsp.rs` (2.417 L), `editor_terminal.rs` (1.315 L) e `editor_sidebar.rs` (1.173 L), todos pertencem ao mesmo `struct EditorCore` e acessam livremente seus ~45 campos `pub(crate)`. Dividir um `impl` entre arquivos sem encapsular estado em sub-structs não reduz acoplamento — apenas oculta dependências mútuas.
   - `EditorCore` mistura simultaneamente: gerenciamento de `Workspace`/abas, *hit-testing* de mouse, máquina de estado de *Find/Replace*, *Quick-Open/Picker*, 5 sessões/overlays de LSP (*completion*, *hover*, *signature help*, *code actions*, *inlay/diagnostics*), aprovação de *Workspace Trust*, carregamento de temas/snippets/keymaps, pipeline de formatação, blame/status Git, árvore de arquivos da barra lateral, terminais PTY no *bottom dock* e `FrameScratch` de renderização.
   - Funções monolíticas como `dispatch` (**746 linhas**), `execute_action` (**585 linhas**), `build_pane_frame` (**542 linhas**) e `handle_pointer_down` (**478 linhas**) acoplam roteamento de entrada, regras de negócio de documento, atualização de overlays e efeitos colaterais (`Vec<CoreEffect>`).

2. **`rope.rs` (6.048 linhas) e `workers/mod.rs` (3.651 linhas):**
   - `rope.rs` mistura invariantes estruturais de B+ Tree (`InternalNode`/`LeafNode`), cursores de iteração, aplicação de índice Tier 2, reparo de fronteira `\r\n`, consultas de `Point`/`PointUtf16` e construtor *bulk single-pass*.
   - `workers/mod.rs` mistura definição de protocolo (`WorkerJob`/`WorkerEvent`), ciclo de vida preguiçoso (`LazyWorkerSlot`), workers de disco (`io_worker`), loop `Select` de 337 linhas para `notify` (`run_watcher_thread`) e um monitor de progresso Tier 2 baseado em `std::thread::sleep(50ms)`.

3. **Acoplamento implícito no pipeline de renderização:**
   - `koda-render/src/scene.rs` (2.141 L) e `koda-tui/src/render/projector.rs` (1.865 L) calculam separadamente geometria e disposição de abas, sidebar, panes, status bar, bottom dock e os mesmos 7 overlays a partir de `RenderFrame`. Não há uma camada intermediária declarativa de layout de chrome.

### 2.2. Violações de DRY Entre Crates e Cascas Executáveis

1. **Espelhamento triplo de mensagens (`CoreEffect` ↔ `WorkerJob` e `WorkerEvent` ↔ `InputEvent`):**
   - `crates/koda-core/src/effect.rs` (492 L) e `crates/koda-runtime/src/workers/mod.rs` definem variantes praticamente espelhadas (`CoreEffect` vs. `WorkerJob`). O mesmo ocorre entre `WorkerEvent` e `koda_core::input::InputEvent` (457 L).
   - Consequência direta: `koda-app/src/app/mod.rs` implementa ~500 linhas em `execute_effects` + ~525 linhas em `drain_worker_events`, e `koda-tui/src/app.rs` reimplementa ~470 linhas em `execute_effects` + ~425 linhas em `drain_worker_events`. Quase **1.920 linhas de cola idêntica** existem apenas para traduzir enums equivalentes.

2. **Código obsoleto/divergente já materializado em `koda-app`:**
   - A função compartilhada `apply_trust_and_catalog` já foi extraída para `crates/koda-runtime/src/ui_bridge.rs`, porém `crates/koda-app/src/app/mod.rs:1546-1707` ainda mantém uma cópia local de **162 linhas** (`apply_workspace_trust_and_catalog`) que duplica a atualização de confiança/catálogo de plugins em vez de delegar integralmente à ponte compartilhada.

3. **Duplicação de infraestrutura `stdio` / processos filhos entre `koda-lsp` e `koda-plugin`:**
   - `koda-lsp/src/supervisor.rs` + `transport.rs` e `koda-plugin/src/stdio.rs` implementam isoladamente framing JSON-RPC em pipes `stdin`/`stdout`, drenagem de `stderr` em thread dedicada, grupos de processo (Unix PGID / Windows Job Object) e shutdown ordenado.

### 2.3. Avaliação da Topologia do Cargo Workspace

A verificação do grafo via `cargo tree` confirma que **não existem dependências circulares** e que `koda-text` e `koda-core` preservam estritamente seu isolamento de dependências:
- **`koda-text`** depende apenas de `arrayvec`, `compact_str`, `memchr`, `regex-cursor`, `unicode-segmentation` e `unicode-width`.
- **`koda-core`** depende apenas de `bitflags`, `compact_str`, `frizbee`, `koda-text` e `toml-spanner`.

Entretanto, há **4 fragilidades estruturais na topologia do workspace**:

1. **Vazamento por *Feature Unification* do Cargo (`desktop-trash` / `wasm-plugins`):**
   - Embora `cargo tree -p koda-tui` standalone exclua `trash`, ao compilar o workspace (`cargo tree --workspace`), `koda-app` ativa `features = ["wasm-plugins", "desktop-trash"]` em `koda-runtime`. Pela unificação de features do Cargo, `koda-tui` passa a compilar e vincular `trash 5.4.0`, `windows 0.62.2` e `windows-core 0.62.2` em builds de workspace unificado, enfraquecendo a separação planejada no `AGENTS.md`.
2. **`koda-runtime` como Hub Gordo Obrigatório:**
   - `koda-runtime` puxa estaticamente **todas** as 7 crates de domínio/OS (`koda-core`, `koda-git`, `koda-lsp`, `koda-plugin`, `koda-syntax`, `koda-term`, `koda-text`), além de `serde_json`, `notify`, `ignore` e `crossbeam-channel`. Mesmo um build minimalista ou headless do TUI é forçado a compilar e linkar toda a pilha (`serde`, `koda-lsp`, `koda-git`, `koda-plugin`), impossibilitando compor executáveis modulares por feature gate real no `koda-runtime`.
3. **Duplicação de versões no grafo de dependências (`cargo tree -d`):**
   - `foldhash`: `0.1.5` (via `imara-diff` / `hashbrown 0.15.5`) e `0.2.0` (via `wgpu` / `fontique` / `toml-spanner`).
   - `hashbrown`: `0.15.5`, `0.16.1` e `0.17.2` coexistindo no mesmo grafo.
   - `syn`: `2.0.119` (via `windows-implement`) e `3.0.10` (via `serde_derive` e `bytemuck_derive`), duplicando tempo de compilação de macros procedurais.
   - `windows-sys`: `0.52.0` (via `winit 0.30.13`) e `0.61.2` (no restante do workspace).
4. **Abstração ausente de `HostEffects` / `ClipboardPort` reativo:**
   - `ClipboardPort` atual (`get_text() -> Result<String>`, `set_text(&str)`) é síncrono e orientado a strings contíguas. Falta uma abstração assíncrona/lazy ou baseada em `BufferSnapshot` para que UIs possam implementar *delayed rendering* sem materializar buffers no core.

---

## 3. Execução Extrema e Gestão de Memória — Diagnóstico Técnico

### 3.1. Histórico (Undo / Redo)

A arquitetura declara usar `ChangeSet` invertível (`History` em `crates/koda-text/src/edit/history.rs`), mas a forma como `SnapshotSlice` (`changeset.rs`) calcula orçamentos e constrói inversos causa falhas silenciosas e retenção excessiva em RAM:

1. **Destruição silenciosa de Undo em deleções grandes (Tier 1 / Buffers Novos):**
   - `MAX_UNDO_INLINE_DELETE_BYTES` é `8 * 1024 * 1024` (**8 MiB**) e `DEFAULT_HISTORY_BUDGET_BYTES` é `32 * 1024 * 1024` (**32 MiB**).
   - Em `SnapshotSlice::estimated_retained_bytes()` (`changeset.rs:63-70`), quando `!self.snapshot.is_tier2()` (todo arquivo `<= 64 MiB` ou todo buffer `[untitled]`), o custo estimado cobrado do orçamento é **`base + self.len()`**.
   - **Falha crítica:** ao deletar > 32 MiB de uma única vez (ex.: `Ctrl+A` → `Backspace` em um arquivo Tier 1 de 45 MiB, ou 5 deleções consecutivas de 7 MiB), `History::enforce_memory_budget()` (`history.rs:608-614`) detecta `total_retained_bytes > self.memory_budget_bytes` e avança `self.root` até `self.current`, substituindo a revisão raiz por `identity(0)`. O usuário pressiona `Ctrl+Z`, `can_undo()` retorna `false` e **os dados apagados são perdidos sem aviso**, mesmo que o `SnapshotSlice` estivesse compartilhando folhas CoW (`Arc<LeafNode>`) que ocupavam memória proporcional ao arquivo já existente e não uma cópia nova!
2. **Materialização contígua na heap abaixo de 8 MiB:**
   - Deleções individuais até `8 MiB` são inlineadas como `CompactString` na revisão inversa em `invert_with_inline_limit()`. Cinco deleções de ~7 MiB forçam alocação contígua de ~35 MiB na heap além do estouro imediato do orçamento de 32 MiB.
3. **Anomalia inversa em arquivos Tier 2:**
   - Para `self.snapshot.is_tier2()`, `estimated_retained_bytes()` cobra apenas `(self.len() / 512).max(4096)`.
   - Isso gera dois defeitos opostos:
     - Em um arquivo Tier 2 altamente editado cujas regiões deletadas residem em `LeafNode::Inline` (e não em `LeafNode::File`), `storage.is_some()` continua `true`! O estimador cobra `1/512` do tamanho enquanto **100% dos bytes deletados estão retidos em `Inline` na heap**, estourando a RAM real muito além de 32 MiB.
     - Por outro lado, ao deletar `>= 16 GiB` em um arquivo gigantesco (ex.: log de 20 GiB), `20 GiB / 512 = 40 MiB > 32 MiB`, o que derruba o orçamento e **apaga o Undo instantaneamente**, apesar de o snapshot Tier 2 manter apenas ponteiros `FilePiece` de 56 bytes com zero leitura de disco!
4. **Complexidade `O(H * log N)` e clonagens redundantes na aplicação de `ChangeSet`:**
   - `ChangeSet::apply()` aplica cada hunk sequencialmente via `apply_hunk` / `apply_hunk_slice`, e cada hunk executa até `3x try_byte_to_point` + `2x try_byte_to_point_utf16` + splits/concats B+ + reparo de costura CRLF, ignorando o caminho `apply_bulk_single_pass` (restrito hoje a `Replace All`/formatação). Em edições com milhares de cursores, o custo escala em `O(H * log N)`.
   - Quando o total de bytes deletados ultrapassa 8 MiB, `invert_with_inline_limit()` cria um `Box<SnapshotSlice>` por hunk contendo um clone de `TextBuffer`.
   - Adicionalmente, `Document::undo`/`redo` e `EditorCore::apply_undo_redo` clonam os `ChangeSet`s duas vezes; `Transaction::apply_at` e `ChangeSet::apply` clonam `buffer.clone()` preventivamente para rollback; e quando há servidor LSP ativo, `LspRevisionRing` em `Document::apply_transaction` retém até **32 `BufferSnapshot`s e `ChangeSet`s extras** na heap fora da contabilidade do `History`.
   - Finalmente, **`MarkTree` não participa do `History`:** edições destrutivas que colapsam/removem bookmarks, dobras ou spans de plugin não são restauradas no `Ctrl+Z`.
5. **Bug de corrupção de estado em erro de `TextBuffer::try_remove` (`rope.rs:1047-1060`):**
   - `try_remove` executa `core::mem::replace(&mut self.root, Root::Leaf(Arc::clone(empty_leaf())))` antes de tentar o segundo `try_split_root_for_edit`. Se o segundo split falhar com erro de I/O (Tier 2), a função retorna `Err(err)` deixando `self.root` como `empty_leaf()` em vez de restaurar `old_root`.

### 3.2. Área de Transferência (Clipboard / `Ctrl+C`)

A captura e envio para o clipboard (`crates/koda-core/src/editor.rs:70`, `2219-2235`, `4681-4719`) viola os princípios de execução extrema de três maneiras:

1. **Corte rígido e silencioso em 16 MiB (`MAX_CLIPBOARD_BYTES`):**
   - `extract_active_selection_text()` soma `total_bytes` das seleções não vazias e retorna `None` imediatamente se `total_bytes > 16 * 1024 * 1024`.
   - Em `Action::Copy`, o comando retorna sem copiar nada e sem emitir feedback/notificação ao usuário. Pior: em `Action::Cut`, como `extract_active_selection_text()` retorna `None`, nem o recorte nem a cópia acontecem — silenciosamente ignorando o comando do usuário.
2. **Alocação contígua múltipla e bloqueio síncrono da UI thread (`winit`):**
   - Para seleções `<= 16 MiB`, `extract_active_selection_text` aloca um único `String::with_capacity(total_bytes + sep)` dentro de `koda-core`, copia todos os bytes dos cursores, move a `String` dentro de `CoreEffect::SetClipboard(String)` e entrega à UI.
   - Em `koda-app/src/app/mod.rs:509-525`, dentro de `execute_effects` (na thread principal de eventos `winit`), o app chama `ensure_clipboard()` (`arboard::Clipboard::new()` se ainda não inicializado) e `clipboard.set_text(&text)` de forma síncrona. No Windows, `arboard` converte a `String` UTF-8 para UTF-16 contíguo (~32 MiB extras) antes de entregar ao clipboard do sistema, causando pico > **48 MiB** e bloqueio do loop de eventos durante a alocação/IPC Win32.
   - Não existe mecanismo de **Delayed Rendering** (`WM_RENDERFORMAT` no Win32 / `SelectionRequest` no X11/Wayland) nem ponte baseada em `BufferSnapshot` + streaming em background, que permitiria copiar seleções de centenas de megabytes com custo `O(1)` no instante do `Ctrl+C`.
3. **Retenção permanente de 16 MiB no `Osc52Clipboard` da TUI:**
   - Em `crates/koda-tui/src/clipboard.rs:130-136`, `Osc52Clipboard::set_text` trunca corretamente a sequência emitida ao terminal para `self.max_bytes` (padrão `74_984` bytes), mas executa `self.last_copied.clear(); self.last_copied.push_str(text);` — retendo indefinidamente até **16 MiB** em memória na casca TUI apenas para eventual `get_text()` interno.

### 3.3. Ciclo de Vida de Arquivos Novos e Buffers Não Salvos

1. **Residência integral em RAM volátil sem *Spill-to-Disk*:**
   - Buffers criados via `Document::new` / `Action::NewTab` (`[untitled]`) armazenam toda e qualquer edição ou colagem exclusivamente em nós `LeafNode::Inline` na heap (`BufferSnapshot` sem `Tier2Storage`).
   - Mesmo se um buffer anônimo crescer além de `TIER2_THRESHOLD_BYTES` (**64 MiB**) após múltiplas colagens, edições ou geração de texto, **não existe promoção automática (*spill-to-disk*)** para um arquivo temporário gerenciado como Tier 2. Somando-se às cópias de `History`, o consumo de RAM escala linearmente sem teto físico.
2. **Ausência de Journal / Swap de Crash Recovery:**
   - O perfil de release do workspace configura `panic = "abort"`. Buffers não salvos não mantêm *write-ahead log* (WAL) de transações nem autosave periódico em disco; qualquer queda de energia, OOM kill ou `panic` resulta em perda integral do trabalho não salvo.
   - Além disso, o efeito `CoreEffect::RequestSavePath` tanto em `koda-app` quanto em `koda-tui` apenas imprime em `eprintln!` (não há implementação funcional de fluxo "Salvar Como" na UI).
3. **Retenção de inode/handle antigo após salvamento Tier 2 e vazamento de temporários:**
   - Em `rope.rs:1864-1889`, `save_to_file` grava em arquivo temporário e substitui o alvo via `fs::rename(&temp_path, target_path)`. Porém, ao processar `SaveCompleted` (`editor.rs:1105-1129`), o `Document` não reabre nem rebinda o `Tier2Storage` / `OsFileReader` para o novo arquivo gravado em disco: o handle antigo (agora apontando para o inode desvinculado pré-rename) e as peças `FilePiece` antigas continuam ativos até que o arquivo seja reaberto manualmente.
   - Em `koda-app/src/app/mod.rs:1124` e `koda-tui/src/app.rs:1207`, arquivos temporários criados por `WorkerEvent::ReplaceAllStreamed` são adicionados a `self.owned_temp_files` e **removidos somente em `cleanup_resources()` ao encerrar o processo**, acumulando arquivos temporários órfãos em disco sempre que o usuário fecha abas ou executa múltiplos *Replace All* na mesma sessão.

---

## 4. Pontos Cegos e Fragilidades Estruturais

Além dos eixos principais solicitados, a auditoria identificou **6 fragilidades ocultas** de alto impacto:

1. **Complexidade `O(V_rows * S)` e `O(S * (log N + V_rows))` no loop de renderização (`build_pane_frame`):**
   - Em `crates/koda-core/src/editor.rs:4977-4983`, `build_pane_frame` itera por todos os ranges em `ranges_snapshot` chamando `view.buffer_to_display_nonblocking(r.head, measurer)` — custo `O(S * log N)` por frame (sem filtrar por janela visível antes da projeção de cada cursor).
   - Em `editor.rs:5289-5309`, para cada linha visível (`viewport.rows`), o código itera linearmente por **todo** `self.frame_scratch.ranges_snapshot` (`O(V_rows * S)`), em vez de usar busca binária (`partition_point`) sobre os ranges que já são ordenados e disjuntos.
   - Em `editor.rs:5407-5414`, para cada cursor em `cursor_display_points`, o código faz busca linear em `row_fold_indices.iter().enumerate().find(...)` (`O(S * V_rows)`). Com `S = 5.000` cursores e `V_rows = 80`, cada frame executa centenas de milhares de comparações e consultas em árvore.

2. **Varredura reversa de grafemas sem limite em `try_prev_grapheme_boundary`:**
   - Em `crates/koda-text/src/unicode/grapheme.rs`, `try_next_grapheme_boundary` protege contra sequências patológicas via `resolve_cross_chunk_next_grapheme` limitado por `MAX_CROSS_CHUNK_SCAN_BYTES = 2048`.
   - Em contrapartida, `try_prev_grapheme_boundary` (`grapheme.rs:328-347`) retrocede usando `GraphemeCursor::prev_boundary` + `leaf_cursor.prev_chunk()` + `try_chunk_ending_at` **sem limite máximo de retrocesso**, criando um vetor potencial de travamento `O(N)` ao mover o cursor para a esquerda em linhas gigantes compostas por milhões de codepoints combinantes ou sem separadores ASCII.

3. **Quebra de palavras por `char` partindo *Grapheme Clusters*:**
   - Em `crates/koda-text/src/layout/viewport.rs:2273-2341`, `classify_char` classifica codepoints individuais (`ch == '_' || ch.is_alphanumeric()`).
   - Como consequência, `try_word_range_at` (duplo clique) e `try_prev_word_boundary` / `try_next_word_boundary` (`Ctrl+Left` / `Ctrl+Right`) podem dividir sequências combinantes Unicode (ex.: `e` + `U+0301` acento agudo combinante, ou emojis com modificadores ZWJ), deixando o cursor entre o caractere base e sua marca combinante — violando na prática a experiência de navegação atômica por grafema.

4. **Risco de bloqueio síncrono de Tier 2 na UI thread via `try_point_to_byte`:**
   - `logical_line_span_no_materialize` (`editor.rs:3629`, `3749`) e o tratamento de `pending_open_at` em `FileLoaded` (`editor.rs:1156`) chamam `try_line_byte_range` / `try_point_to_byte` na thread principal.
   - Em `rope.rs:3119-3183`, `find_point_in_internal` / `find_point_in_leaf` chama `storage.resolve_piece_summary` sincronamente para peças Tier 2 ainda não indexadas em background, podendo causar bloqueios síncronos de I/O na UI thread ao abrir ou clicar em arquivos de múltiplos gigabytes antes da conclusão do `BackgroundIndexer`.

5. **Polling ativo via `thread::sleep(50ms)` no monitor de progresso Tier 2:**
   - Em `crates/koda-runtime/src/workers/mod.rs`, `spawn_tier2_progress_monitor` cria uma `std::thread` por arquivo Tier 2 aberto executando um loop de polling com `thread::sleep(Duration::from_millis(50))`, em vez de emitir eventos sob demanda diretamente a partir dos marcos de avanço do `BackgroundIndexer`.

6. **Lacunas de Testes Diferenciais e Baseados em Propriedades (`proptest`):**
   - Existem suítes `proptest` relevantes para `rope`, `edit`, `marks`, `fold`, `summary`, `grapheme`, `diff` e `term_grid`, o que é um ponto forte do projeto.
   - Contudo, faltam testes diferenciais/aleatórios nos pontos exatos de maior fragilidade arquitetural:
     - Equivalência entre `Viewport2D` + `InlayMap` + `WrapMap` + `FoldMap` e um modelo simples de referência em edições/rolagens aleatórias.
     - Testes de máquina de estados para `History` com **multi-cursor + deleções > orçamento + arquivos Tier 1 e Tier 2 mistos** (que teriam capturado imediatamente a destruição de Undo > 32 MiB e o erro em `try_remove`).
     - Testes adversariais para `try_prev_grapheme_boundary` com milhares de marcas combinantes cruzando fronteiras de folhas.
     - Testes de integração da máquina de estado `EditorCore::dispatch` desacoplados de UI.

---

## 5. Plano de Reestruturação Modular e Roadmap

### 5.1. Decomposição de Módulos e Crates Sugerida

1. **Nova sub-camada de ponte ou refactor de `koda-runtime` (fim da duplicação App/TUI):**
   - Unificar `CoreEffect` / `WorkerJob` e `WorkerEvent` / `InputEvent` ou mover o despacho/drenagem (`execute_effects` + `drain_worker_events` + `apply_trust_and_catalog`) para `koda_runtime::SessionDriver` parametrizado por uma trait `UiPlatformPort` (implementada em ~150 linhas por `koda-app` e `koda-tui` apenas para janela, redraw, terminal e clipboard).
   - Quebrar `koda-runtime` por *Cargo features* opcionais reais (`lsp`, `git`, `syntax`, `plugins`, `term`) para que builds headless/minimalistas de `koda-tui` não herdem a pilha completa, e isolar `desktop-trash` para impedir vazamento via *feature unification* em builds `--workspace`.

2. **Fatiamento do `EditorCore` (`crates/koda-core/src/`):**
   - Extrair structs com estado próprio e invariantes encapsulados:
     - `FindController` (busca/substituição + histórico de query + `ReplaceAll` streaming).
     - `OverlayManager` (paleta, picker, go-to-line, trust modal, LSP popups — evitando campos soltos em `EditorCore`).
     - `LspSessionController` (estado causal LSP por documento, hints e diagnósticos).
     - `ChromeLayoutDescriptor` (funções puras geradoras da estrutura de UI para `koda-render` e `koda-tui`, eliminando duplicação `scene.rs` vs. `projector.rs`).

3. **Fatiamento de `koda-text` e `koda-process`:**
   - Dividir `rope.rs` em submódulos coesos (`tree/{mod,ops,cursors,point,bulk,tier2_index}.rs`).
   - Extrair uma crate mínima interna ou módulo compartilhado de supervisão de processos filhos (`ProcessGroup` Unix/Windows + framing stdio + dreno de `stderr`) consumido igualmente por `koda-lsp` e `koda-plugin`, eliminando a duplicação entre `supervisor.rs` e `stdio.rs`.

4. **Substituição da arquitetura de Clipboard, Undo e Buffers Não Salvos:**
   - **Clipboard (`ClipboardSource`):** no momento do `Ctrl+C`, capturar apenas `(BufferSnapshot, SelectionSet)` em `O(1)` (`Arc::clone`). Para `<= 256 KiB` (materialização rápida), enviar imediatamente; acima disso, usar *delayed rendering* no Desktop (`WM_RENDERFORMAT` / `SelectionRequest`) ou leitura em worker thread via `Tier2SearchRing` com limite configurável + notificação explícita na status bar quando exceder capacidade do SO/OSC 52. Limitar `Osc52Clipboard::last_copied` a `max_bytes`.
   - **Undo (`SnapshotSlice` + *Spill*):** não cobrar `self.len()` inteiro contra o orçamento de RAM quando o `SnapshotSlice` apenas referencia folhas CoW ou quando o histórico puder vazar para um **undo spill file** em disco; corrigir `is_tier2()` contando bytes reais de `LeafNode::Inline` dentro de revisões Tier 2; usar `apply_bulk_single_pass` em `ChangeSet::apply` para múltiplos hunks.
   - **Buffers Não Salvos & Tier 2:** adicionar promoção automática para arquivo temporário Tier 2 quando um buffer `[untitled]` ultrapassar um limiar (ex.: 64 MiB), associar um arquivo WAL incremental para *crash recovery* e rebindar `Tier2Storage` no `SaveCompleted`.

### 5.2. Roadmap Priorizado

| Prioridade | Ação Técnica | Escopo Principal |
| :---: | :--- | :--- |
| **P0 (Correção Imediata / Segurança de Dados)** | Restaurar `old_root` no caminho `Err` de `TextBuffer::try_remove`; impedir perda silenciosa de Undo > 32 MiB em Tier 1 (evitando cobrar tamanho lógico de snapshots CoW ou usando aviso/spill); rebindar `Tier2Storage` em `SaveCompleted`; corrigir `MAX_CROSS_CHUNK_SCAN_BYTES` em `try_prev_grapheme_boundary`. | `koda-text`, `koda-core` |
| **P1 (Performance / Latência UI & Memória)** | Trocar `O(V_rows * S)` e `O(S * V_rows)` por `partition_point` + cache de fold em `build_pane_frame`; mover `arboard` para worker/delayed-rendering com aviso de limite no `Copy`/`Cut`; limitar `Osc52Clipboard::last_copied` e limpar `owned_temp_files` ao fechar aba; substituir polling `sleep(50ms)` Tier 2 por notificação direta. | `koda-core`, `koda-app`, `koda-tui`, `koda-runtime` |
| **P2 (Higiene Arquitetural / DRY & SRP)** | Unificar despacho `CoreEffect`/`WorkerEvent` via `koda_runtime::SessionDriver` e remover `apply_workspace_trust_and_catalog` duplicado em `koda-app`; fatiar `EditorCore` (`12.797` L) e `rope.rs` (`6.048` L); corrigir feature-unification de `trash` no workspace. | `koda-core`, `koda-runtime`, `koda-app`, `koda-tui`, `Cargo.toml` |
| **P3 (Robustez de Longo Prazo)** | Implementar *spill-to-disk* e WAL de *crash recovery* para `[untitled]`; usar `apply_bulk_single_pass` no `ChangeSet::apply`; corrigir seleção de palavras por *grapheme clusters*; consolidar supervisão `stdio` entre `koda-lsp` e `koda-plugin`; adicionar testes diferenciais de `DisplayMap` e `History` Tier 1/2. | Workspace completo |
