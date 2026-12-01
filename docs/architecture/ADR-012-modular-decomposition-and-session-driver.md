# ADR-012: Decomposição Modular (SRP/DRY), `SessionDriver<H: UiHost>`, `koda-process`, `chrome_layout` e Blindagem Cargo

- **Status:** Aceito
- **Data:** 2026-11-30
- **Escopo:** `Cargo.toml` raiz e todas as crates do workspace (`koda-process`, `koda-text`, `koda-core`, `koda-lsp`, `koda-plugin`, `koda-git`, `koda-runtime`, `koda-render`, `koda-app`, `koda-tui`)
- **Pré-requisitos:** [ADR-007](ADR-007-lean-uri-and-dependency-hygiene.md) (higiene de dependências), [ADR-008](ADR-008-tui-and-shared-runtime.md) (`koda-runtime` e `koda-tui`), [ADR-009](ADR-009-integrated-terminal-packaging-ci.md) (`koda-term` e empacotamento)

---

## 1. Contexto e Dívida Estrutural Diagnosticada

A auditoria forense identificou cinco fontes centrais de dívida arquitetural e acoplamento que ameaçam a manutenibilidade, a compilação modular e a escalabilidade do render:

1. **God Object `EditorCore` (`12.797 L` em 4 arquivos):** 60 campos mutados via `pub(crate)` por 4 arquivos (`editor.rs`, `editor_lsp.rs`, `editor_terminal.rs`, `editor_sidebar.rs`), com `dispatch` (`746 L`), `execute_action` (`585 L`), `build_pane_frame` (`542 L`) e varreduras quadráticas $O(V_{\text{rows}} \cdot S)$ e $O(S \cdot V_{\text{rows}})$ em multi-cursor.
2. **Duplicação de `~1.938 L` entre `koda-app` e `koda-tui`:** espelhamento manual entre `CoreEffect`/`WorkerJob` e `WorkerEvent`/`InputEvent`, além de cópias obsoletas em `koda-app` de `apply_workspace_trust_and_catalog` (`162 L`), `SyntaxUiCache` (`66 L`) e `resolve_config_path` (`40 L`).
3. **Duplicação de layout de chrome (`scene.rs` `2.141 L` vs. `projector.rs` `1.865 L`):** cálculo paralelo de sidebar, tab bar, status bar, gutter e overlays com divergência real já instalada (ex.: chevron da sidebar deslocado 2 px no GPU e 1 coluna no TUI; barra de status do TUI omitindo `indexing_state`).
4. **Duplicação de supervisão de processos e transporte `stdio`:** `koda-lsp/src/process.rs` (`418 L`) e `koda-git/src/process.rs` (`365 L`) são cópias quase idênticas de isolamento Unix PGID / Windows Job Object; além disso, `koda-plugin` depende de `koda-lsp` **exclusivamente** para reutilizar `IsolatedChild` e `transport.rs`.
5. **Vazamento por *Cargo Feature Unification* e polling `50 ms`:** `Cargo.toml` usa `resolver = "2"`, `koda-app/Cargo.toml:38` força incondicionalmente `features = ["wasm-plugins", "desktop-trash"]` em `koda-runtime` (contaminando `koda-tui` em builds `--workspace`), `koda-runtime` puxa `trash` e todas as 7 crates de domínio sem feature gates `dep:`, `rope.rs` acumula `6.048 L` e `workers/mod.rs` (`3.651 L`) dispara threads `koda-index-monitor` com `thread::sleep(50 ms)`.

---

## 2. Topologia Atualizada do Workspace (12 Crates)

```text
          ┌───────────────────────────────────────┐      ┌───────────────────────────────────────┐
          │           koda-app (`koda`)           │      │         koda-tui (`koda-tui`)         │
          │ winit 0.30, clipboard nativo,         │      │ termina 0.4.0, Cell (24 B),           │
          │ OsTrashAdapter (trash),               │      │ OSC 5522/52 + clipboard local,        │
          │ DesktopPluginEngineFactory (wasmi)    │      │ default: ZERO trash / ZERO wasmi      │
          └──────────┬─────────────────┬──────────┘      └──────────┬─────────────────┬──────────┘
                     │                 │                            │                 │
                     ▼                 ▼                            ▼                 │
          ┌──────────────────┐   ┌────────────────────────────────────────────────┐   │
          │   koda-render    │   │                 koda-runtime                   │   │
          │ wgpu 2 DC + SDF  │   │ SessionDriver<H: UiHost> (monomorfizado),      │   │
          │ chrome_layout    │   │ workers OS, WakeSignal, ClipboardPort reativa, │   │
          └────────┬─────────┘   │ TrashAdapter (trait), PluginEngineFactory,     │   │
                   │             │ dep: opcionais (lsp, git, syntax, term)        │   │
                   │             └──┬──────┬───────┬──────┬──────┬──────┬──────┬──┘   │
                   │                │      │       │      │      │      │      │      │
                   ▼                ▼      ▼       ▼      ▼      ▼      ▼      ▼      ▼
            ┌───────────────────────────┐ ┌──────┐ ┌────┐ ┌─────┐ ┌────┐ ┌────┐ ┌───────┐
            │         koda-core         │ │koda- │ │koda│ │koda-│ │koda│ │koda│ │koda-  │
            │ 6 sub-controladores +     │ │term  │ │-lsp│ │plugn│ │-git│ │synt│ │text   │
            │ FrameScratch,             │ │(vte) │ └──┬─┘ └──┬──┘ └─┬──┘ └─┬──┘ └───▲───┘
            │ chrome_layout, 100% sync  │ └──┬───┘    │      │      │      │        │
            └─────────────┬─────────────┘    │        ▼      ▼      ▼      │        │
                          │                  │   ┌────────────────────┐    │        │
                          │                  │   │   koda-process     │    │        │
                          │                  │   │ PGID/JobObject,    │    │        │
                          │                  │   │ stderr drain,      │    │        │
                          │                  │   │ opt: jsonrpc stdio │    │        │
                          │                  │   └────────────────────┘    │        │
                          └──────────────────┴─────────────────────────────┴────────┘
```

Nota: `koda-plugin` deixa de depender de `koda-lsp`. `koda-lsp`, `koda-plugin` e `koda-git` passam a compilar totalmente em paralelo sobre `koda-process`, e tanto `koda-lsp` quanto `koda-git` podem adotar `#![forbid(unsafe_code)]`.

---

## 3. Decisões Arquiteturais

### 3.1. Decomposição do `EditorCore` em 6 Sub-Controladores por Valor + `FrameScratch`

`EditorCore` deixa de expor 60 campos soltos e passa a compor **6 sub-controladores por valor** (zero `Box<dyn Trait>`, zero indireção de heap) + `FrameScratch` reciclável via *split borrows*:

1. **`Workspace` (+ metadados de sessão/tema/config/git):** documentos, views, panes BSP, estado de confiança, temas/snippets/comandos, fila de formatação e estado Git.
2. **`InputController`:** `KeyResolver`, `EditorMode`, `FocusTarget`, `Modifiers`, `HitLayout`, `ClickTracker`, `DragState`, `viewport_px`, ponteiro e scroll.
3. **`FindSession`:** encapsula integralmente `FindReplaceState` (0 dependências cruzadas com LSP, sidebar ou terminal).
4. **`OverlayStack`:** `ActiveOverlay`, `PickerState`, `CompletionSession`, `SnippetSession`, `HoverCardState`, `SignatureHelpState`, `RenamePromptState`, `FileOpPromptState`.
5. **`LspCoordinator`:** encodings negociados, capabilities, fila causal `lsp_pending_changes`, requisições ativas, progresso, âncoras pendentes, itens de picker LSP e transações `WorkspaceEdit`.
6. **`DockState`:** `SidebarDock`, `FileTreeState`, `BottomDock`, `Arena<TermId, TerminalSessionState>`, links hovered e resizes pendentes.
7. **`FrameScratch`:** pools pré-alocados reciclados em `build_render_frame_into` (preservando estritamente **0 alocações/frame** nos guardas `dhat`).

**Meta estrutural:**
- `EditorCore::dispatch` é reduzido a um roteador fino de **~120 linhas** delegando aos sub-controladores.
- Todos os campos internos ficam privados/encapsulados nos respectivos sub-controladores, preservando os métodos acessores públicos existentes do `EditorCore`.
- Elimina-se o clone por frame de `self.picker_state` (`editor.rs:5673`) graças a *split borrows* entre `&self.overlays` e `&mut self.input.hit_layout`.
- Corrige-se `Workspace::gc_unreferenced_unmodified_doc` para garantir limpeza controlada de recursos (`CloseSyntax`, `LspClose`, `CancelFormat`, `GitCloseDocument`) ao fechar abas modificadas sem vazar documentos órfãos.

---

### 3.2. Render $O(\log S + V_{\text{rows}})$ em `build_pane_frame`

- Substituir a projeção linear de todas as `S` seleções em cada linha visível (`editor.rs:5288-5309`, $O(V_{\text{rows}} \cdot S)$) por `partition_point` sobre **`sel.to() <= vp_byte_range.start`** (garantindo que seleções que cruzam todo o viewport, como `Ctrl+A`, nunca sejam puladas) seguido de cursor monotônico `sel_cursor`.
- Filtrar `ranges_snapshot` para o `vp_byte_range` antes de chamar `view.buffer_to_display_nonblocking(r.head, measurer)` (`editor.rs:4976-4983`, eliminando $O(S \log N)$ fora da tela) e substituir a busca linear em `row_fold_indices` (`editor.rs:5406-5441`, $O(S \cdot V_{\text{rows}})$) por busca binária / merge monotônico.
- Continuar reaproveitando `vrow.line_range` já projetado pelo `DisplayMap` (0 chamadas a `try_line_byte_range` no render).

---

### 3.3. Unificação `CoreEffect` + `SessionDriver<H: UiHost>` Monomorfizado

- **Partição explícita de `CoreEffect`:**
  - `CoreEffect::Runtime(RuntimeEffect)`: todos os efeitos roteados igualmente para workers OS (`I/O`, `Watcher`, `Search`, `Syntax`, `Lsp`, `Trust`, `Format`, `Plugin`, `Git`, `FileTree`, `Term`, `OpenExternalUrl`, `SyncExplorerCwd`, `OpenFileAt`).
  - `CoreEffect::Host(HostEffect)`: efeitos exclusivamente de frontend (`Clipboard`, `UpdateImeArea`, timers de event loop `ScheduleAutoScroll`/`ScheduleLspFlush`/`ScheduleGitDiffDebounce`, `RequestSavePath`, `OpenConfigFile`, `ConfigApplied`).
- **`koda_runtime::SessionDriver<H: UiHost>`:**
  - Generics estáticos (monomorfização pura, **zero `Box<dyn Trait>`** no loop principal).
  - Centraliza `EditorCore`, `WorkerHub`, `SyntaxUiCache`, `WorkspaceTrustState`, `FormatterRegistry`, despacho de `RuntimeEffect`, drenagem de `WorkerEvent` e aplicação de `apply_trust_and_catalog`.
  - Remove integralmente as ~1.938 linhas duplicadas entre `koda-app/src/app/mod.rs` e `koda-tui/src/app.rs`, bem como as cópias obsoletas em `koda-app` (`apply_workspace_trust_and_catalog`, `SyntaxUiCache`, `resolve_config_path`).
  - `koda-app` e `koda-tui` implementam apenas `UiHost` (~150–250 linhas cada: janela/redraw/IME/DPI ou TTY/CellGrid/OSC 5522/52 + `ClipboardPort`).

---

### 3.4. Unificação de Layout de Chrome (`koda_core::chrome_layout`)

- Extrair `crates/koda-core/src/chrome_layout.rs` (ou submódulo `chrome_layout/`) como camada pura, sem alocações por frame, parametrizada por `ChromeMetrics` (modo pixel vs. modo célula), consolidando todas as 17 ramificações `self.is_cell_mode()`.
- Gerar em **passagem única** as primitivas geométricas de layout (tab bar compartilhada entre panes BSP e `BottomDock`, sidebar com `chevron_rect`/`label_rect`/`badge_rect` exatos, gutter slots, overlays e segmentação formatada da status bar) juntamente com `HitLayout`.
- Tanto `koda-render/src/scene.rs` (2 draw calls GPU) quanto `koda-tui/src/render/projector.rs` (`CellGrid`) consomem exatamente as mesmas primitivas, eliminando desvios de hit-testing (2 px GPU / 1 col TUI) e divergências de barra de status.

---

### 3.5. Extração de `crates/koda-process` (~400 LOC base + feature `jsonrpc`)

- **Núcleo zero-FFI-externo (`default = []`, ~400 LOC):**
  - `IsolatedChild` unificando `koda-lsp/src/process.rs` (`418 L`) e `koda-git/src/process.rs` (`365 L`): `process_group(0)` / `kill(-pgid, sig)` no Unix, `WindowsJobObject` (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) no Windows, `SpawnOptions` (`clear_env`, `env_remove`, `env_set`, `stdin_piped`), `signal_graceful`, `terminate_force`, `wait_reap`, `wait_with_timeout`, `kill_and_reap`.
  - `StderrRingBuffer` e drenadores de pipes com teto de bytes unificando as 4 cópias espalhadas em `koda-lsp`, `koda-plugin` (`stdio.rs`, `format.rs`, `capability.rs`) e `koda-git`.
- **Feature opcional `jsonrpc = ["dep:crossbeam-channel", "dep:serde", "dep:serde_json"]`:**
  - Abriga `StdioTransport` (framing `Content-Length` + envelope `Box<RawValue>` + 3 threads `reader`/`writer`/`stderr`), permitindo que `koda-plugin` dependa de `koda-process/jsonrpc` e **eliminando completamente a dependência `koda-plugin -> koda-lsp`**.
  - A tabela de prioridades específicas de métodos LSP (`WritePriority::for_method`) permanece em `koda-lsp`.
- `koda-term` mantém seu ConPTY/PTY próprio (`windows-sys` / `rustix`) para que `koda-process` continue sem dependências de crates FFI externos.

---

### 3.6. Fatiamento de `rope.rs` e `workers/`, e Fim do Polling `50 ms`

- **Meta de tamanho de arquivo:** módulos novos ou refatorados devem manter-se abaixo de **300–400 linhas** por arquivo coeso.
- **`crates/koda-text/src/tree/rope.rs` (`6.048 L`):** fatiar em `tree/rope/{mod,edit,coords,coords_walk,cursor,io_save,build_index,split,seam,concat,bulk,tier_stats,invariants}.rs`, movendo suítes de testes longas para `tests/`.
- **`crates/koda-runtime/src/workers/mod.rs` (`3.651 L`):** fatiar por domínio (`protocol.rs`, `pool.rs`, `io_worker.rs`, `watcher_worker.rs`, `mod.rs`), mantendo o invariante de **3 threads no startup** (`2× io` + `1× watcher`, validado por `etapa4_lazy_workers_keep_startup_threads_at_or_below_four_and_base_blob_shares_arc`).
- **Remoção de `koda-index-monitor` (`thread::sleep(50 ms)`):** substituir polling de 20 Hz por notificação direta emitida pelo `BackgroundIndexer` ao publicar lotes de progresso, disparando `CoalescedWaker` sem criar threads extras (e garantindo cobertura também para buffers abertos por `ReplaceAllStreamed`, preservando `0 B` retidos em `dhat_etapa3_targets` CR-6).

---

### 3.7. Blindagem contra Cargo Feature Unification

1. **`resolver = "3"`** no `Cargo.toml` raiz (alinhado com Edition 2024 e `rust-version = "1.90"`).
2. **Inversão de dependências pesadas em `koda-runtime`:**
   - Remover `trash` e `desktop-trash` de `koda-runtime/Cargo.toml`; introduzir `pub trait TrashAdapter: Send + Sync + 'static` (padrão *fail-closed* `UnsupportedTrashAdapter` no runtime; `OsTrashAdapter` usando `trash = "5.2"` exclusivamente em `koda-app`).
   - Remover `wasm-plugins` (`wasmi`) e `script-luau` (`mlua`) de `koda-runtime/Cargo.toml`; introduzir `pub trait PluginEngineFactory: Send + Sync + 'static` (padrão `NoopPluginEngineFactory` no runtime; `DesktopPluginEngineFactory` usando `koda-plugin/wasm-plugins` exclusivamente em `koda-app`).
   - Corrigir o vazamento em `crates/koda-app/Cargo.toml:38` que forçava incondicionalmente `features = ["wasm-plugins", "desktop-trash"]` sobre `koda-runtime`.
3. **Subsistemas opcionais com `dep:` em `koda-runtime`:**
   - Tornar opcionais com `dep:` os subsistemas **`lsp`** (`dep:koda-lsp`), **`git`** (`dep:koda-git`), **`syntax`** (`dep:koda-syntax`) e **`term`** (`dep:koda-term`), habilitados por feature gates explícitos conforme a composição de cada binário.
4. **Validação contínua:** `cargo tree -p koda-tui` (e verificação em builds de workspace) deve provar ausência absoluta de `trash`, `wasmi` e `wgpu` no binário TUI padrão.
