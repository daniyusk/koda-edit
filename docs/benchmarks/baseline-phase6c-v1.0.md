# Baseline Empírico da Fase 6C e Lançamento `v1.0` — `koda-edit`

- **Data da coleta:** 2026-11-30
- **Escopo:** Fase 6C completa (`Etapa 6C.0`..`Etapa 6C.4`):
  - `crates/koda-term`: emulador VT headless (`vte 0.15.0` `default-features = false, features = ["std"]`, `TermEngine`, scrollback aparado com teto de `8 MiB`, `OSC 7` validado contra host local, `OSC 8` estrito em `http`/`https`/`mailto`, `OSC 133`, `DA1`/`DA2`/`DSR 6n`, teclado Kitty/xterm) e PTY direto ao SO (`rustix` Unix / `windows-sys` ConPTY no Windows com `Job Object`, sem `PSEUDOCONSOLE_INHERIT_CURSOR` e sondagem dinâmica de `ReleasePseudoConsole`).
  - `crates/koda-core`, `crates/koda-runtime`, `crates/koda-render`, `crates/koda-tui`: `ScreenCell` (24 B `Copy`) promovido para `koda-core::cell`, `BottomDock`, `FocusTarget::Terminal` / `TerminalCopyMode`, `TermHub`, RLE quad coalescing em `koda-render` nos mesmos 2 draw calls instanciados e projeção nativa no `koda-tui`.
  - `crates/koda-syntax`, `crates/koda-plugin`, `crates/koda-runtime`: verificação criptográfica SHA-256 pré-`libloading`, busca de extensões em camadas, 7 pacotes declarativos de linguagem offline em `extensions/`, CLI `--print-shell-integration` / `grammar verify` / `grammar import` (air-gapped) e crash reporter local compatível com `panic = "abort"`.
  - **Empacotamento e CI:** `deny.toml` (`cargo-deny 0.20.2`), benchmarks determinísticos `gungraun 0.20` em `koda-text` e `koda-term`, receitas Linux (`.deb`, `.rpm`, AppImage estático `type2-runtime`), Windows (WiX v5 MSI, ZIP portátil, Scoop, Winget), macOS (`Koda.app` universal + DMG notarizado + Homebrew) e workflows `.github/workflows/ci.yml` e `.github/workflows/release.yml` com Actions pinadas por SHA.
- **Toolchain & SO da coleta:** `rustc 1.97.1 (8bab26f4f 2026-07-14)` / `cargo 1.97.1 (c980f4866 2026-06-30)` em Windows 11 (`x86_64-pc-windows-msvc`).

---

## 1. Comandos de Reprodução

```bash
# Portas de validação do workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Build enxuto de distribuição ([profile.dist]: opt-level = "s", lto = "fat", opt-level = 3 em hot paths)
cargo build --profile dist -p koda-app -p koda-tui

# Guarda de zero alocações por frame (editor, terminal 160×50 e TUI)
cargo test -p koda-core --test dhat_render_frame_zero_alloc
cargo test -p koda-core --test dhat_terminal_160x50_zero_alloc
cargo test -p koda-tui --test tui_30m_e2e steady_state_tui_projection_and_diff_perform_zero_heap_allocations

# Guarda de Peak Working Set em 30M linhas (915,53 MiB) + terminal integrado ativo
cargo test --release -p koda-tui --test memory_30m_terminal_guard -- --nocapture

# Contagem estrita de dependências normais únicas
cargo tree -p koda-core --no-default-features --edges normal --prefix none
cargo tree -p koda-tui  --no-default-features --edges normal --prefix none
```

---

## 2. Tamanhos Finais dos Binários (`--profile dist`)

| Artefato (`target/dist/`) | Tamanho Medido | Redução / Observação |
| :--- | :---: | :--- |
| **`koda.exe`** (desktop GPU + `wasmi` + `dogfood-langs`) | **`14,57 MiB`** (`15.278.592` bytes) | **`−50,3%`** vs. Fase 6A (`29,29 MiB` / `30.711.296` B) |
| **`koda-tui.exe`** (TUI nativo, zero GUI/wasm/trash) | **`11,10 MiB`** (`11.634.688` bytes) | **`−32,6%`** vs. Fase 6B (`16,47 MiB` / `17.271.808` B em `--release`) |
| **`koda.pdb`** (símbolos separados) | **`43,94 MiB`** (`46.075.904` bytes) | `debug = "line-tables-only"`, `split-debuginfo = "packed"` |
| **`koda_tui.pdb`** (símbolos separados) | **`32,50 MiB`** (`34.082.816` bytes) | Simbolização offline de relatórios de crash sem inflar o binário |

---

## 3. Memória em 30M Linhas + Terminal Integrado, Alocações Zero e Higiene de Crates

| Métrica | Valor Medido | Meta / Teto CI |
| :--- | :---: | :---: |
| **`PeakWorkingSetSize` em 30M linhas (`915,53 MiB`) + terminal `120×14` ativo** | **`11,69 MiB`** (`12.255.232` bytes) | `<= 16 MiB` (`memory_30m_terminal_guard`) |
| **Alocações/frame do editor em *steady state* (`dhat`)** | **`0` blocos / `0` bytes** | `0` alocações/frame |
| **Alocações/frame com terminal `160×50` ativo (`dhat`)** | **`0` blocos / `0` bytes** | `0` alocações/frame |
| **Alocações/frame projeção + diff ANSI TUI (`dhat`)** | **`0` blocos / `0` bytes** | `0` alocações/frame |
| **Crates normais únicas (`koda-core --no-default-features`)** | **`22` crates** | `<= 55` crates |
| **Crates normais únicas (`koda-tui --no-default-features`)** | **`76` crates** | `<= 85` crates |
| **Crates normais únicas (`koda-app --no-default-features`)** | **`161` crates** | Auditoria `cargo-deny` (`deny.toml`) |

---

## 4. Verificação Completa do Workspace

- **`cargo clippy --workspace --all-targets -- -D warnings`:** **`0` erros, `0` warnings**.
- **`cargo test --workspace`:** **`330` passed, `0` failed, `11` ignored** em **47** suítes (testes E2E/benchmarks marcados com `#[ignore]`), com validação positiva do crash reporter em subprocesso, verificação SHA-256 pré-`libloading` e carregamento completo dos **7 pacotes declarativos offline** (`rust`, `python`, `typescript`, `cpp`, `markdown`, `toml`, `json`).
- **Benchmarks determinísticos `gungraun 0.20`:** configurados em [koda-text/benches/gungraun_benches.rs](../../crates/koda-text/benches/gungraun_benches.rs) (`viewport_into`, `ChangeSet::invert`) e [koda-term/benches/gungraun_benches.rs](../../crates/koda-term/benches/gungraun_benches.rs) (`advance_bytes` 1 MiB VT/SGR, `build_render_frame_into`) para execução no runner Linux x86_64 com Valgrind/Callgrind em CI.
