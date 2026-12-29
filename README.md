# koda-edit

Um editor de texto e código open-source, extremamente leve, modular e *privacy-first*, construído em Rust sobre uma *Text Engine* headless de alta performance (**`koda-text`**), com frontends nativos GPU (**`koda`**) e Terminal (**`koda-tui`**).

---

## Agents no desktop

Abra **AI** na barra lateral ou use **Ctrl+Shift+I**. O [guia de Koda Agents](docs/AGENTS-IA.md) explica como configurar um modelo local ou uma API, anexar contexto e revisar mudanças. A abertura do editor não inicia inferência nem baixa pesos.

## Personalização

Tudo abaixo muda na tela de configurações (engrenagem) e vale na hora, sem reiniciar. As mesmas opções ficam no `config.toml`:

```toml
[editor]
language = "auto"        # "auto" segue o sistema, ou "pt-BR" / "en"

[tabs]
width = "fit"            # "fit" ou "fixed"
close_button = "hover"   # "hover", "always" ou "hidden"
highlight = "top"        # "top", "bottom" ou "none"
icons = true
compact = false
```

- **Barra lateral:** arraste a borda para mudar a largura. Puxar até quase o fim fecha a barra, e o mesmo arraste a reabre. Dois cliques na borda voltam ao tamanho padrão.
- **Extensões (Ctrl+Shift+X):** lista os pacotes instalados e avisa quais programas externos faltam. O botão **+** instala uma pasta local que tenha `plugin.toml`. O Koda não acessa loja online e não executa extensões do VS Code.

## Linha de Base Validada

- **Peak Working Set:** **11,86 MiB** sobre **30 milhões de linhas (`915,53 MiB`)**;
- **Abertura Tier 2:** **1,91 ms** (I/O posicional sob demanda + indexação incremental em background);
- **Renderização GPU e TUI:** **0 alocações por frame** em regime permanente (`dhat_render_frame_zero_alloc` e `dhat_terminal_160x50_zero_alloc`);
- **Pipeline GPU enxuto:** exatamente **2 draw calls instanciados por frame** (`QuadInstance` 32 B + `GlyphInstance` 32 B) sem MSAA intermediário;
- **Núcleo 100% síncrono e headless:** zero `tokio`/`smol`, zero `serde` no core e zero `Box<dyn Trait>` no hot-path.

---

## Filosofia

- **Headless Engine First:** `koda-text` e `koda-core` são completamente desacoplados de UI, GPU, janelas, TUI, LSP, Git, plugins e I/O de disco.
- **Leveza e previsibilidade:** localidade de cache, complexidade assintótica rigorosa ($O(\log N)$ para edição, $O(\log N + W_{\text{viewport}})$ para layout 2D e $O(\log S + V_{\text{rows}})$ no render multi-cursor) e controle explícito de alocações.
- **Segurança de memória sem atalhos:** zero `mmap` exposto como `&[u8]` no core, invariantes críticos validados por `const _: () = assert!(...)`, *Workspace Trust* fail-closed e spill criptografado AEAD com chave efêmera em RAM.
- **Privacy-First:** 100% local, zero telemetria, zero chamadas de rede silenciosas e crash recovery WAL estritamente opt-in (`recovery.mode = "off"` por padrão).

---

## Arquitetura do Workspace (12 Crates)

```text
koda-edit/
├── Cargo.toml                 # Workspace root (resolver = "3", Rust 1.90+, edition 2024)
├── AGENTS.md                  # Governança arquitetural, invariantes e anti-patterns
├── README.md                  # Visão geral e mapa arquitetural
├── LICENSE                    # MPL-2.0
├── crates/
│   ├── koda-process/          # Supervisão de processos (Unix PGID / Win Job Object), stderr drain, opt: jsonrpc stdio
│   ├── koda-text/             # Text Engine headless: B+ Tree Dual-Tier, TextSummary (48 B), FilePiece (56 B),
│   │                          # MarkTree (SpanEntry 16 B), FoldMap (MergedFold 48 B), History CoW + Spill AEAD, DisplayMap
│   ├── koda-syntax/           # Highlight e folds incrementais via Tree-sitter >= 0.27.2 + libloading (guarda 6 camadas)
│   ├── koda-lsp/              # Cliente LSP 3.17/3.18 headless sobre koda-process/jsonrpc e koda_lsp::Uri (sem crate url)
│   ├── koda-plugin/           # Extensões declarativas (toml-spanner), Wasm sandboxed (wasmi 2.0.3), stdio, CapabilityGuard, imara-diff
│   ├── koda-git/              # Integração Git fail-closed sobre koda-process + GitHunkIndex (16 B) + blame LRU efêmero
│   ├── koda-core/             # Orquestrador síncrono headless: 6 sub-controladores + FrameScratch, chrome_layout, ScreenCell (24 B)
│   ├── koda-term/             # Emulador VT (vte 0.15.0) + PTY nativo (rustix / Windows ConPTY) atrás de TermEngine
│   ├── koda-runtime/          # Workers OS + SessionDriver<H: UiHost> monomorfizado + ClipboardPort reativa + TrashAdapter/PluginEngineFactory
│   ├── koda-render/           # Backend GPU wgpu (2 draw calls + SDF) e pilha tipográfica sob demanda (fontique/harfrust/skrifa/zeno/etagere)
│   ├── koda-app/              # Executável Desktop (`koda`): winit, clipboard nativo (Win32/Wayland+X11/macOS), trash e wasmi
│   └── koda-tui/              # Executável Terminal (`koda-tui`): termina 0.4.0, CellGrid 24 B, OSC 5522/52 (sem trash/wasmi/wgpu)
└── docs/
    ├── architecture/          # ADRs (ADR-001 a ADR-013)
    ├── audits/                # Auditorias arquiteturais e planos de refatoração
    └── benchmarks/            # Relatórios de linha de base por fase
```

---

## Garantias Técnicas e Contratos de Compilação

- **Orçamento de memória verificado em tempo de compilação (64-bit):**
  - `PieceSummary` = **40 B**, `TextSummary` = **48 B** (com `inline_bytes: u64`), `FilePiece` = **56 B**, `InternalNode` = **984 B** (`<= 1024 B`), `LeafNode` `<= 1088 B`;
  - `SpanEntry` = **16 B** (`MarkTree` com `MarkId` geracional e `PluginLayerAllocator` nos bits `8..=31`);
  - `MergedFold` = **48 B**, `GitHunk` = **16 B**, `TreeNode` = **48 B**, `ScreenCell` = **24 B** (`Copy`);
  - `QuadInstance` = **32 B** e `GlyphInstance` = **32 B**.
- **Histórico ilimitado e resiliência de dados:** `DeletedPayload::Inline` até `64 KiB` / `SnapshotSlice` compartilhando 1 `Arc<BufferSnapshot>` por revisão, `apply_bulk_single_pass` automático (`H > 16`), spill criptografado (`lz4_flex >= 0.14.2` + `XChaCha20-Poly1305`, frames de `64 KiB`, proteção anti-`tmpfs`), promoção Tier 2 de `[untitled] > 64 MiB`, rebind imutável de `Arc<Tier2Storage>` e Crash-Recovery WAL opt-in (`off | keychain | local_0600`).
- **Clipboard em Duas Camadas:** captura e colagem interna $O(1)$ zero-copy (`ClipboardPayload::SnapshotSlice`) + provedores nativos preguiçosos/streaming por plataforma (`WM_RENDERFORMAT`, Wayland `ext-data-control-v1`/`wlr-data-control`, X11 `INCR`, macOS `NSPasteboardItemDataProvider`) e `DECRQM 5522` / OSC 5522 / OSC 52 no terminal.
- **Ciclo de Uso Diário (Fase 7):**
  - **Diálogos Nativos + Fallback:** `IFileOpenDialog`/`IFileSaveDialog` STA seguro no Windows, `beginSheetModalForWindow:` no macOS, Portal D-Bus em worker (`3 s` timeout) no Linux e degradação automática para `OverlayKind::PathPicker` (também padrão no TUI).
  - **Sessões (`KODASESS v1`) e Reload Não Destrutivo:** persistência binária própria protegida por sidecar `.lock` de inode imutável (multi-janela com `session_writer = false`), `FileFingerprint` (**112 B**) atualizado no `SaveCompleted` e reload Tier 1 (`<= 4 MiB`) via `imara-diff` como `ChangeSet` reversível.
  - **Busca e Substituição Global no Workspace:** travessia via `ignore` + `globset` + `regex-automata` sem `mmap`, leitura sequencial em `64 KiB` com hints de SO e filtro NUL (`8 KiB`), estruturas compactas (`SearchFileGroup` 32 B, `SearchMatchRow` 32 B, `SearchVisibleRow` 8 B) e *Replace All* seguro (resolução de symlinks, permissões POSIX, EOL, `FileFingerprint` pré-gravação, `sync_data()` e retry Windows).
  - **CLI Completa:** parser manual (sem `clap`) com `stdin` piped (reabertura `/dev/tty` / `CONIN$` + promoção `> 64 MiB` para `BackingStore` Tier 2 cifrado), `-g`/`--goto` e `--wait` sem poluir a sessão.

---

## Documentação Arquitetural (ADRs)

- [ADR-001](docs/architecture/ADR-001-text-engine-core.md) — Núcleo da Text Engine (`koda-text`)
- [ADR-002](docs/architecture/ADR-002-core-and-gpu-render.md) — Núcleo Headless (`koda-core`) e Renderização GPU (`koda-render`)
- [ADR-003](docs/architecture/ADR-003-marks-search-syntax.md) — `MarkTree`, Busca Dual-Tier e `koda-syntax`
- [ADR-004](docs/architecture/ADR-004-lsp-client-and-intelligence.md) — Cliente LSP (`koda-lsp`) e Inteligência de Código
- [ADR-005](docs/architecture/ADR-005-plugin-ecosystem-and-formatting.md) — Ecossistema de Plugins (`koda-plugin`) e Formatação
- [ADR-006](docs/architecture/ADR-006-git-folding-filetree.md) — Integração Git (`koda-git`), `FoldMap` e Explorador Virtualizado
- [ADR-007](docs/architecture/ADR-007-lean-uri-and-dependency-hygiene.md) — `koda_lsp::Uri` e Higiene de Dependências
- [ADR-008](docs/architecture/ADR-008-tui-and-shared-runtime.md) — Runtime Compartilhado (`koda-runtime`) e Frontend TUI (`koda-tui`)
- [ADR-009](docs/architecture/ADR-009-integrated-terminal-packaging-ci.md) — Terminal Integrado (`koda-term`), Empacotamento e Crash Reporter
- [ADR-010](docs/architecture/ADR-010-cow-history-aead-spill-and-wal.md) — Histórico CoW Ilimitado, Spill AEAD, Promoção `[untitled]` e WAL Opt-in
- [ADR-011](docs/architecture/ADR-011-two-tier-clipboard-and-delayed-rendering.md) — Clipboard em Duas Camadas, Delayed Rendering e Streaming
- [ADR-012](docs/architecture/ADR-012-modular-decomposition-and-session-driver.md) — Decomposição Modular, `SessionDriver<H: UiHost>`, `koda-process` e Blindagem Cargo
- [ADR-013](docs/architecture/ADR-013-daily-workflow-dialogs-sessions-and-workspace-search.md) — Fechamento do Ciclo de Uso Diário: Diálogos Nativos, Sessões (`KODASESS v1`), Busca Global e CLI

Consulte [AGENTS.md](AGENTS.md) para a governança obrigatória completa.

---

## Desenvolvimento e Validação

Requisitos: Rust `1.90+` (edition `2024`).

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo tree -p koda-tui
```

---

## Licença

Distribuído sob a licença **MPL-2.0** (Mozilla Public License 2.0). Veja [LICENSE](LICENSE) para mais informações.
