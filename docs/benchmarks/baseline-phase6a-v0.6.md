# Baseline Empírico da Fase 6A — `koda-git`, `FoldMap` e Explorador de Arquivos Virtualizado (`notify 9.0.0`, `IncrementalIgnore`, `trash 5.2`) v0.6

- **Data da coleta:** 2026-11-27
- **Escopo:** Fase 6A completa:
  - `crates/koda-git`: integração Git *fail-closed* em modo restrito (leitura passiva de `.git/HEAD` em Rust puro), execução endurecida de `git` em modo `Trusted` (10 flags obrigatórias + proibição de `--filters`), `GitHunkIndex` dedicado via `imara-diff 0.2.0` (`GitHunk == 16 B`) fora da `MarkTree`, guarda $O(1)$ Tier 2 (`<= 4 MiB` / `<= 32 KiB` por linha) e cache LRU efêmero de `git blame`.
  - `crates/koda-text`: `FoldMap` dual-layer posicionado entre `InlayMap` e `TabMap` no `DisplayMap`, com dobras autoritativas na camada 6 da `MarkTree` (`Bias::Right`/`Bias::Left`), `MergedFold == 48 B` e *fast-path* pass-through $O(1)$ quando `F == 0` ou em arquivos Tier 2.
  - `crates/koda-core`: layout ortogonal `LayoutRoot { left_sidebar: Option<SidebarDock>, bsp: PaneNode }` com `FocusTarget::Sidebar`, redimensionamento no divisor de `1 px` (`160.0..=520.0 px`), arena preguiçosa `FileTreeState` com `TreeNode == 48 B` + `visible_rows: Vec<NodeId>` (`4 B`/linha), compactação opcional `auto_fold_dirs`, proteção anti-ciclo de symlinks por `(dev, ino)` ancestrais, filtro rápido inline (`/`) com `frizbee 0.13`, badges Git via `GitStatusIndex` e ações de arquivo (criar arquivo/pasta, renomear, lixeira e exclusão permanente sob dupla confirmação bloqueando `.git/**`).
  - `crates/koda-render`: projeção de `SidebarFrame` e `OverlayFrame::FileOpPrompt` nos mesmos **2 draw calls instanciados** (`QuadInstance == 32 B` + `GlyphInstance == 32 B`) com `clip_rect` estrito e oclusão CPU de overlays.
  - `crates/koda-app`: worker dedicado `koda-filetree-worker` com `ignore 0.4.35` (`IncrementalIgnore` via `WalkBuilder::build_matchers()`), `trash 5.4.0` (`trash = "5.2"`), e watcher adaptativo por SO sobre `notify 9.0.0` (`NonRecursive` + `unwatch()` imediato no Linux vs. `Recursive` único na raiz com filtragem $O(1)$ em Windows/macOS, tratamento de `Flag::Rescan` e reconstrução automática ao editar `.gitignore`).
- **Perfil de compilação:** `--release` (`lto = "thin"`, `codegen-units = 1`, `wgpu 30` sem `gles`/`webgpu`, `wasmi 2.0.3` sem `wasmi_wasi`/`wasmtime`, zero `libgit2`/`git2`/`gix`/`tokio`/`smol`/`rayon`/`ropey`/`cosmic-text`/`swash`)
- **Tempo de build `--release` (`cargo build --release -p koda-app`):** **`11m 13s`** (`673,19 s`, incluindo compilação inicial de `notify 9.0.0`, `ignore 0.4.35`, `trash 5.4.0` e `windows 0.62.2`)
- **Tamanho do binário final (`target/release/koda.exe`):**
  - **Antes da Fase 6A (Baseline Fase 5 v0.5):** **`28,49 MiB`** (`29.874.688 bytes`)
  - **Depois da Fase 6A (build padrão v0.6):** **`29,29 MiB`** (`30.711.296 bytes`)
  - **Impacto líquido de toda a Fase 6A (`koda-git` + `FoldMap` + Explorador + `notify 9.0` + `trash 5.2`):** **`+0,80 MiB`** (`+836.608 bytes`, **`+2,80%`**)

---

## 1. Ambiente de Hardware, GPU e Toolchain

| Parâmetro | Valor |
| :--- | :--- |
| **CPU** | AMD Ryzen 7 5700G with Radeon Graphics (8 cores / 16 threads, base 3.80 GHz) |
| **Memória RAM** | 13,79 GiB visíveis (`14.460.784 KiB`) |
| **GPU / Driver** | AMD Radeon(TM) Graphics (APU integrada, Driver `31.0.21925.1001`) |
| **Backend `wgpu 30` ativo** | `Dx12` (`Bgra8UnormSrgb`, `PresentMode::Fifo`, `desired_maximum_frame_latency = 1`, `MemoryHints::Manual` 4–8 MiB) |
| **Sistema Operacional** | Microsoft Windows 11 Home Single Language (`10.0.26200`, 64-bit) |
| **Compilador Rust** | `rustc 1.97.1 (8bab26f4f 2026-07-14)` / `cargo 1.97.1` (workspace MSRV `1.90`) |
| **Watcher / Ignore / Lixeira** | `notify 9.0.0`, `ignore 0.4.35` (`IncrementalIgnore`), `trash 5.4.0` (`^5.2`) |
| **Git & Diff** | Subprocesso `git` endurecido + `imara-diff 0.2.0` (zero `libgit2`/`git2`/`gix`) |
| **Fuzzy Match Inline (`/`)** | `frizbee 0.13` (`default-features = false, features = ["std"]`) |

---

## 2. Comandos de Reprodução

```bash
# Portas obrigatórias de validação do workspace (AGENTS.md)
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Auditoria de higiene de dependências (zero vazamento no núcleo e zero libgit2/git2/gix/async)
cargo tree -p koda-text -e normal
cargo tree -p koda-core -e normal
cargo tree -p koda-git -e normal

# Build otimizado --release e medição do executável
cargo build --release -p koda-app

# Execução nativa DX12 em --release com telemetria de startup e verificação de repouso (0% CPU)
target/release/koda.exe --metrics crates/koda-core/src/editor.rs

# Suíte empírica --release da Fase 6A (RSS antes/depois de 58 pastas expandidas,
# filtro frizbee, gutter diffs + inline blame, dobras aninhadas e shutdown limpo)
cargo test --release -p koda-app phase6a_empirical_release_baseline -- --ignored --nocapture --test-threads=1
```

---

## 3. Auditoria do Tamanho do Binário `--release` (`koda.exe`)

| Marco | Features / Conteúdo | Tamanho (`bytes`) | Tamanho (`MiB`) | Delta vs. Fase 5 |
| :--- | :--- | :---: | :---: | :---: |
| **Fase 4 (v0.4)** | `dogfood-langs` + `koda-syntax` + `koda-lsp` + `wgpu 30` | `27.375.104` | `26,11 MiB` | — |
| **Fase 5 (v0.5)** | + `koda-plugin` (`wasmi 2.0.3`, `StdioBackend`, `imara-diff 0.2.0`) | `29.874.688` | `28,49 MiB` | — |
| **Fase 6A (v0.6)** | + `koda-git`, `FoldMap`, `LayoutRoot`/`SidebarDock`, `FileTreeState`, `notify 9.0.0`, `ignore 0.4.35`, `trash 5.4.0` | `30.711.296` | **`29,29 MiB`** | **`+0,80 MiB` (`+2,80%`)** |

> **Análise:** toda a Fase 6A — incluindo integração Git segura, dobramento de código `FoldMap`, explorador virtualizado com `notify 9.0.0`, `IncrementalIgnore` e lixeira nativa do SO — custou apenas **`+0,80 MiB`** no executável final.

---

## 4. Memória (RSS), Latência e Vazamento Zero em `--release` (Pipeline Completo da Fase 6A)

Medição empírica conduzida pelo teste `workers::tests::phase6a_empirical_release_baseline` compilado em `--release` operando diretamente sobre o repositório `koda-edit` (`267.979 B` / `6.854` linhas em `crates/koda-core/src/editor.rs`, `WorkerPool` real, watcher `notify 9.0.0` real, `IncrementalIgnore` real e subprocessos `git` endurecidos reais em modo `Trusted`):

| Estágio | Operação Executada | Detalhes / Latência (`--release`) | Working Set (RSS) | Delta WS vs. Estágio Anterior | Private Bytes |
| :--- | :--- | :--- | :---: | :---: | :---: |
| **0. Baseline** | Processo inicial antes de abrir raiz/workers | `git_procs = 0` | **`7,66 MiB`** | — | `1,41 MiB` |
| **1. Raiz Preguiçosa** | `FileTreeSetRoot` + leitura imediata da raiz + `GitStatusUpdated` | `root_ms = 30,75 ms`, `13` nós na arena (`12` linhas visíveis) | **`10,55 MiB`** | `+2,89 MiB` | `2,62 MiB` |
| **2. Sidebar Expandida (58 Pastas)** | Expansão de **58 diretórios** + `frizbee` (`/editor`) + `RenderFrame` `1280×800` | `expand_ms = 34,65 ms`, `258` nós = **`12,09 KiB`** (`48 B`/nó), `256` linhas visíveis → **`32` projetadas** (`O(1)`), filtro `frizbee` = **`192 µs`** (`28` hits), frame = **`109 µs`** | **`10,97 MiB`** | **`+0,42 MiB`** | `2,74 MiB` |
| **3. Git Gutter Diffs + Inline Blame** | Abertura de `editor.rs` (`268 KiB`, `6.854` linhas) + `imara-diff` vs. `HEAD` + `git blame` sob demanda | `41` hunks (`gutter_diff_ms = 48,83 ms`), `blame_ms = 76,47 ms` | **`12,36 MiB`** | **`+1,39 MiB`** | `4,07 MiB` |
| **4. Dobras Aninhadas (`FoldMap`)** | `Action::FoldAll` + reconstrução `FoldSnapshot` + projeção `RenderFrame` | `40` blocos mesclados (`MergedFold == 48 B`), `fold_all_us = 9,36 ms`, frame dobrado = **`138 µs`** | **`12,88 MiB`** | **`+0,52 MiB`** | `4,39 MiB` |
| **5. Recolhimento + Shutdown** | Recolhimento de todas as `58` pastas + `FileTreeUnwatchDir` + `WorkerPool::shutdown()` | **`unwatch_emitted = 58/58`**, `git_procs_before = 0`, `git_procs_after = 0` | **`12,32 MiB`** | **`−0,56 MiB`** | **`3,14 MiB`** *(−1,25 MiB)* |

> **Destaques empíricos:**
> 1. **Orçamento de memória (`~7–25 MiB`) cumprido com folga:** o Working Set do núcleo + workers completos (58 pastas expandidas, watcher `notify 9.0.0`, `IncrementalIgnore`, `editor.rs` com `6.854` linhas, 41 hunks Git, blame e 40 dobras aninhadas) permaneceu entre **`7,66 MiB` e `12,88 MiB`** (`1,41–4,39 MiB` Private Bytes).
> 2. **Arena ultra-densa:** todos os `258` nós carregados ocuparam exatamente **`12,09 KiB`** (`258 × 48 B`) na arena contígua, com apenas **`32` linhas** projetadas no `SidebarFrame` para um viewport de `1280×800` em **`109 µs`**.
> 3. **Zero vazamento de watches e processos `git`:** recolher as pastas emitiu exatamente **`58` comandos `FileTreeUnwatchDir` para os `58` watches registrados** (`58/58`), e o encerramento confirmou **`0` processos `git` remanescentes**.

---

## 5. Execução Nativa DX12 em `--release` (`koda.exe --metrics`) — Repouso 0% CPU

Medição do executável completo `--release` abrindo `crates/koda-core/src/editor.rs` (`267.979 B`, `6.854` linhas) com sidebar visível, `wgpu 30` DX12, destaque sintático Tree-sitter Rust e verificação de repouso real (após o timeout de 10 s do *cursor blink* retornar ao `ControlFlow::Wait`, amostrado por janela contínua de 5 s):

| Métrica (`target/release/koda.exe --metrics`, DX12) | Valor Medido |
| :--- | :---: |
| **1º Frame GPU (`first_frame_ms`)** | **`366,152 ms`** |
| **1º Frame com arquivo (`file_frame_ms`, `6.854` linhas)** | **`366,152 ms`** |
| **Syntax Highlighting Rust pronto (`syntax_ready_ms`)** | **`409,342 ms`** (`parse_us = 76,77 ms`) |
| **Working Set em repouso (incl. driver DX12 + `wgpu` + atlas GPU)** | **`147,47 MiB`** *(estável: `147,47 → 147,47 MiB`, delta `0,00 MiB`)* |
| **Private Bytes em repouso** | **`181,87 MiB`** *(estável, delta `0,00 MiB`)* |
| **Consumo de CPU em repouso (janela de 5 s)** | **`0,0 ms` (`0,00%` CPU)** |
| **Processos `git` (antes / durante / após fechamento)** | **`0 / 0 / 0`** (`clean_close = true`) |

---

## 6. Contratos de Layout de Memória e Higiene de Dependências

### 6.1. Asserções de Tamanho em Tempo de Compilação (64-bit)

| Estrutura | Crate | Tamanho Travado (`size_of`) | Status |
| :--- | :--- | :---: | :---: |
| `TextSummary` | `koda-text` | **`40 bytes`** | PASS |
| `FilePiece` | `koda-text` | **`56 bytes`** | PASS |
| `SpanEntry` | `koda-text` | **`16 bytes`** | PASS |
| `MergedFold` | `koda-text` | **`48 bytes`** | PASS |
| `QuadInstance` | `koda-render` | **`32 bytes`** | PASS |
| `GlyphInstance` | `koda-render` | **`32 bytes`** | PASS |
| `GitHunk` | `koda-git` / `koda-core` | **`16 bytes`** | PASS |
| `TreeNode` | `koda-core` | **`48 bytes`** | PASS |

### 6.2. Auditoria de Dependências (`cargo tree -e normal`)

- **`koda-text`:** `arrayvec`, `compact_str`, `memchr`, `regex-cursor`, `unicode-segmentation`, `unicode-width` *(zero UI, GPU, LSP, Git, Wasm ou async)*.
- **`koda-core`:** `bitflags`, `compact_str`, `frizbee`, `koda-text`, `toml-spanner` *(zero `koda-git`, `koda-lsp`, `koda-plugin`, `notify`, `ignore`, `trash`, `imara-diff`, `serde`, `wgpu`, `winit` ou async)*.
- **`koda-git`:** `imara-diff`, `koda-text` *(zero `libgit2`, `git2`, `gix`, `koda-core`, UI ou async)*.

---

## 7. Suíte de Testes do Workspace (`270` padrão + `1` baseline `--release` = `271` verificados)

| Crate / Alvo | Testes Executados | Status | Destaques da Fase 6A |
| :--- | :---: | :---: | :--- |
| `crates/koda-text` (unit + 6 integrações/proptests + `dhat`) | **92** | PASS | `FoldMap` + `fold_proptest` (4 proptests de ida/volta com dobras aninhadas e `MergedFold == 48 B`), `MarkTree` camada 6 |
| `crates/koda-syntax` (unit) | **16** | PASS | Guarda em 6 camadas + `libloading` intactos |
| `crates/koda-lsp` (unit + `lsp_integration`) | **24** | PASS | `IsolatedChild` e transporte próprio intactos |
| `crates/koda-plugin` (unit + `declarative` + `format` + `stdio` + `wasm`) | **45** | PASS | `WorkspaceTrust` compartilhado com `koda-git` + pipeline `imara-diff` |
| `crates/koda-git` (`git_integration`) | **11** | PASS | Fail-closed em `Restricted`/`StaleConfig`, flags endurecidas, `GitHunk == 16 B`, guarda Tier 2, cache LRU de blame |
| `crates/koda-core` (unit + `headless_editor`) | **51** | PASS | `LayoutRoot`/`SidebarDock` ortogonal, drag resize `160..520 px`, `TreeNode == 48 B`, `auto_fold_dirs`, anti-ciclo symlink, filtro `frizbee`, dupla confirmação de exclusão |
| `crates/koda-render` (unit + `render_pipeline`) | **14** | PASS | `SidebarFrame` e `FileOpPrompt` clippados dentro de exatamente **2 draw calls** (`QuadInstance` + `GlyphInstance`) |
| `crates/koda-app` (unit + worker pool + `phase6a_empirical_release_baseline`) | **17 + 1** | PASS | `koda-filetree-worker` (`IncrementalIgnore` + `trash 5.4`), watcher adaptativo `notify 9.0.0`, baseline empírico `--release` |
| **Total** | **270 (+1 `--release`)** | **0 falhas, 0 warnings** | `cargo check` e `cargo clippy --workspace --all-targets -- -D warnings` 100% limpos |

---

## 8. Verificação dos 4 Invariantes da Fase 6A (`AGENTS.md` / `ADR-006`)

| Invariante | Verificação | Status |
| :--- | :--- | :---: |
| **1. Git Fail-Closed em Modo Restrito (`koda-git`)** | Zero execução de `git` e zero leitura de `.git/config` em `Restricted`/`StaleConfig` (apenas leitura passiva de `.git/HEAD` em Rust puro); todas as 10 flags endurecidas e proibição de `--filters` verificadas em `git_integration`; isolamento em worker `std::thread` via `CoreEffect`/`WorkerEvent` | PASS |
| **2. `GitHunkIndex` Fora da `MarkTree` e Guarda $O(1)$ Tier 2** | `const _: () = assert!(core::mem::size_of::<GitHunk>() == 16)`; hunks armazenados fora da `MarkTree` (camadas `0..=7` do núcleo e `8..=31` dos plugins preservadas); guarda $O(1)$ `<= 4 MiB` e `<= 32 KiB`/linha ativa | PASS |
| **3. `FoldMap` Dual-Layer Após `InlayMap` (`koda-text`/`koda-core`)** | Camada 6 da `MarkTree` (`Bias::Right`/`Bias::Left`), `const _: () = assert!(core::mem::size_of::<MergedFold>() == 48)`, posicionado estritamente entre `InlayMap` e `TabMap` com *fast-path* $O(1)$ em `F == 0` ou Tier 2 | PASS |
| **4. Explorador Virtualizado, `TreeNode == 48 B` e Watcher Adaptativo (`notify 9.0.0`)** | `LayoutRoot` ortogonal ao BSP; `const _: () = assert!(std::mem::size_of::<TreeNode>() == 48)`; carregamento preguiçoso + `visible_rows: Vec<NodeId>` (`4 B`/linha); proteção anti-ciclo `(dev, ino)` e proibição de auto-expansão de symlinks; watcher adaptativo Linux `NonRecursive` + `unwatch()` vs. não-Linux `Recursive` único + `O(1)` filter + `Flag::Rescan`; `IncrementalIgnore`; `trash::delete` padrão e bloqueio incondicional de `.git/**`; projeção nos mesmos **2 draw calls** | PASS |
