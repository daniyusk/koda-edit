# Baseline Empírico da Fase 6B — `koda-runtime` Compartilhado e Frontend Terminal `koda-tui` v0.6b

- **Data da coleta:** 2026-11-29
- **Escopo:** Fase 6B completa (`Etapa 6B.0`..`Etapa 6B.3`):
  - `crates/koda-runtime`: extração dos 11 workers OS (`io`, `watcher`, `search`, `syntax`, `picker`, `lsp`, `ws-edit`, `format`, `plugin`, `git`, `file-tree`) em `WorkerHub` com `WakeSignal` / `CoalescedWaker` (`AtomicBool` `SeqCst`), `ClipboardPort`, `SyntaxUiCache`, `resolve_config_path` e `apply_trust_and_catalog`, com `default = []` (`wasm-plugins` e `desktop-trash` opt-in).
  - `crates/koda-text`: `MonospaceMeasurer::terminal(tab_size)` impondo teto de 2 células por grafema UAX #29 e largura `1` explícita para `U+FF9E`/`U+FF9F`, além de `grapheme_clusters` / `terminal_grapheme_width`.
  - `crates/koda-core`: `InputEvent::Paste(CompactString)` atômico em 1 nó de `History`, seção `[tui]` em `EditorConfig` via `toml-spanner` (sem `serde`), aliases não-colidentes `F1`/`Ctrl+J` e adaptação de layout `is_cell_mode()` (`1.0 × 1.0`).
  - `crates/koda-tui`: backend TTY (`termina 0.4.0` atrás de `TtyBackend`) sem polling (`Option<Duration>` infinito em repouso), sondagem isolada com `termina::Parser` descartável e deadline rígido (`150 ms` local / `400 ms` SSH), teardown idempotente sob `panic = "abort"` e sinais POSIX/*Windows Console*, decodificador Kitty Keyboard + `modifyOtherKeys` + mouse SGR + Bracketed Paste, `CellGrid` (`Cell == 24 B Copy` com `overflow_arena`), fusão de bordas *Box Drawing*, `FrameProjector`, `CellDiffRenderer` (`DECSET 2026`, `CSI 4:3 m` + `CSI 58:2::R:G:B m`, quantizador RGB→256 inteiro puro, proteção `COMPLEX_GRAPHEME`) e `Osc52Clipboard`.
- **Toolchain & SO:** `rustc 1.97.1 (8bab26f4f 2026-07-14)` / `cargo 1.97.1 (c980f4866 2026-06-30)` em Windows 11 (`x86_64-pc-windows-msvc`).
- **Perfil de compilação:** `--release` (`lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`).

---

## 1. Comandos de Reprodução

```bash
# Portas obrigatórias de validação do workspace (AGENTS.md)
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Auditoria de higiene de dependências (zero wasm/trash/GPU/winit/crossterm/ratatui)
cargo tree -p koda-tui --edges normal --depth 1
cargo tree -p koda-tui --edges normal

# Build otimizado --release de koda-tui
cargo build --release -p koda-tui

# Verificação empírica --release em 30M linhas / 915,53 MiB no pipeline TUI 120×40
cargo test --release -p koda-tui --test tui_30m_e2e -- --ignored --nocapture --test-threads=1
```

---

## 2. Auditoria de Tamanho de Binário (`--release`) e Dependências (`cargo tree`)

| Executável / Métrica | Valor Observado | Comparação / Observação |
| :--- | :---: | :--- |
| **`target/release/koda-tui.exe`** | **`16,47 MiB`** (`17.271.808 bytes`) | **`−12,82 MiB` (`−43,8%`)** vs. `koda.exe` Fase 6A (`29,29 MiB` / `30.711.296 bytes`) |
| **Seções PE (`koda-tui.exe`)** | `.text`: `15,40 MiB` (`16.143.360 B`) · `.rdata`: `0,98 MiB` (`1.030.656 B`) · `.pdata`: `72.192 B` · `.reloc`: `23.552 B` · `.data`: `1.024 B` | Binário estático Windows MSVC com `opt-level = 3` e `lto = "thin"` |
| **Dependências diretas (`koda-tui`)** | **`6` crates** | `bitflags 2.13.2`, `koda-core`, `koda-runtime` (`default-features = false`), `koda-text`, `termina 0.4.0`, `windows-sys 0.61.2` |
| **Crates normais únicas (`cargo tree -p koda-tui --edges normal`)** | **`73` crates** | Zero `wasmi`, `wasmtime`, `trash`, `crossterm`, `ratatui`, `termwiz`, `arboard`, `wgpu`, `winit`, `skrifa`, `tokio`, `smol`, `ropey`, `rayon` |

> **Análise transparente sobre o alvo `< 6–8 MiB`:** embora `koda-tui` mantenha `wasm-plugins` (`wasmi`) e `desktop-trash` (`trash`/`windows 0.62`) desligados por padrão e remova 100% da pilha gráfica (`wgpu`/`winit`/`skrifa`), `koda-runtime` ainda linka estaticamente `tree-sitter 0.27.2`, `regex-automata 0.4.19`, `serde_json`, `unicode-width`/`unicode-segmentation` e a CRT MSVC sob o `[profile.release]` compartilhado (`opt-level = 3`, `lto = "thin"`), produzindo **`16,47 MiB`** (`15,40 MiB` em `.text`). Atingir `< 6–8 MiB` exige perfil de tamanho dedicado (`opt-level = "z"`, `lto = "fat"`) ou tornar `tree-sitter` opcional em builds ultra-compactos.

---

## 3. Memória, Latência em 30M Linhas (`915,53 MiB`) e Alocações Zero por Frame (`--release`)

Medição no pipeline completo `EditorCore (cell_mode 1.0 × 1.0) -> MonospaceMeasurer::terminal -> FrameProjector -> CellDiffRenderer (DECSET 2026)` sobre arquivo Tier 2 procedural de **30.000.000 linhas (`915,53 MiB`)** em grade `120 × 40` (`tests/tui_30m_e2e.rs`):

| Métrica | Valor Medido (`--release`) | Meta / Critério |
| :--- | :---: | :---: |
| **Alocações por frame em *steady state* (`dhat`, 30 frames)** | **`0` blocos / `0` bytes** | **`0` alocações/frame** |
| **Abertura Tier 2 (`915,53 MiB`)** | **`1,885 ms`** *(run anterior: `2,067 ms`)* | Instantâneo (`O(1)`) |
| **Indexação completa (`30.000.000` linhas)** | **`272,375 ms`** *(run anterior: `280,370 ms`)* | Incremental em background |
| **Salto linha `29.999.990` + 100 frames `120×40` (latência)** | **p50 = `668,5 µs`**, **p99 = `1.328,5 µs`** | `< 16,6 ms` (60 Hz) |
| **`Ctrl+A` + edição + `Ctrl+Z` + diff ANSI sobre `915,53 MiB`** | **`0,423 ms`** *(run anterior: `0,492 ms`)* | Atômico `O(log N)` |
| **Heap `dhat` (`tui_30m_915m_empirical_verification`)** | **`curr = 2,66 MiB`**, **`max = 7,35 MiB`** | `< 15 MiB` live |
| **Peak Working Set do SO (`PeakWorkingSet64` no Windows)** | **`11,50 MiB`** (`12.054.528 bytes`) | Estável sob 915 MiB |
| **Repouso em idle (`TuiApp::next_deadline()`)** | **`None`** (timeout infinito em `poll_event`, `0%` CPU) | Zero polling periódico |

---

## 4. Suíte de Testes e Contratos de Memória

- **`const _: () = assert!(std::mem::size_of::<Cell>() == 24);`** verificado em tempo de compilação (`crates/koda-tui/src/render/cell_grid.rs`).
- **`cargo clippy --workspace --all-targets -- -D warnings`:** **`0` erros, `0` warnings**.
- **`cargo test --workspace`:** **`304` passed, `0` failed, `11` ignored** (testes de hardware/LSP/baseline explicitamente marcados com `#[ignore]`):
  - `koda-tui`: **`25`** unit tests (`backend::teardown`, `backend::termina_io`, `probe`, `input::{keyboard, mouse, paste}`, `clipboard`, `render`, `app`) + **`1`** teste `dhat` de zero alocações por frame + **`1`** baseline `--release` 30M linhas verificado.
  - `koda-text`: **`72`** unit + **`33`** integração/proptests/`dhat`.
  - `koda-core`: **`42`** unit + **`1`** `dhat` + **`18`** `headless_editor`.
  - `koda-runtime`: **`14`** unit.
  - `koda-git`: **`11`** `git_integration`.
  - `koda-lsp`: **`19`** unit.
  - `koda-plugin`: **`20`** unit + **`3`** `declarative` + **`6`** `wasm`.
  - `koda-syntax`: **`16`** unit.
  - `koda-render`: **`6`** unit + **`9`** `render_pipeline`.
  - `koda-app`: **`6`** unit.
