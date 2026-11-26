# Baseline Empírico da Fase 2 — `koda-app` / `koda-render` / `koda-core` v0.2

- **Data da coleta:** 2026-11-26
- **Escopo:** Fase 2 completa (`koda-core`, `koda-render` e binário executável `koda-app` / `koda.exe`)
- **Perfil de compilação:** `--release` (`lto = "thin"`, `codegen-units = 1`, `wgpu 30` sem `gles`/`webgpu`)
- **Tamanho do binário final (`target/release/koda.exe`):** `9,05 MiB` (`9.485.824 bytes`)

---

## 1. Ambiente de Hardware, GPU e Toolchain

| Parâmetro | Valor |
| :--- | :--- |
| **CPU** | AMD Ryzen 7 5700G with Radeon Graphics (8 cores / 16 threads, base 3.80 GHz) |
| **Memória RAM** | 13,79 GiB visíveis (`14.460.784 KiB`) |
| **GPU / Driver** | AMD Radeon(TM) Graphics (APU integrada, 2 GiB VRAM dedicada reportada, Driver `31.0.21925.1001`) |
| **Backend `wgpu 30` ativo** | `Dx12` (`Bgra8UnormSrgb`, `PresentMode::Fifo`, `desired_maximum_frame_latency = 1`, `MemoryHints::Manual` 4–8 MiB) |
| **Sistema Operacional** | Microsoft Windows 11 Home Single Language (`10.0.26200`, 64-bit) |
| **Compilador Rust** | `rustc 1.97.1 (8bab26f4f 2026-07-14)` / `cargo 1.97.1` |

---

## 2. Comandos de Reprodução

```bash
# Portas obrigatórias de validação do workspace
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Build otimizado do editor desktop
cargo build --release -p koda-app

# Execução interativa (com arquivo opcional via CLI e flag local --metrics)
cargo run --release -p koda-app -- crates/koda-core/src/editor.rs
./target/release/koda.exe --metrics caminho/do/arquivo
```

---

## 3. Cold-Start, RAM (Working Set / Private), Memória GPU e CPU em Repouso

Todas as medições abaixo foram obtidas diretamente sobre o binário real `target/release/koda.exe --metrics` com janela nativa `1280×800` renderizada na GPU DX12:

- **Cold-start até 1º frame visível:** medido via `Instant::now()` na primeira instrução de `main()` até o retorno do 1º `WgpuBackend::render_frame()` (GPU submit + present).
- **Memória do processo:** `WorkingSet64` e `PrivateMemorySize64` via `System.Diagnostics.Process` do Windows.
- **Memória GPU:** contadores nativos do Windows `\GPU Process Memory(pid_*)\Dedicated Usage` e `\GPU Process Memory(pid_*)\Shared Usage`.
- **CPU em repouso:** delta de `TotalProcessorTime` medido em uma janela contínua de **8 segundos** após o vencimento do timeout de inatividade do cursor (`10 s`), confirmando transição automática de `ControlFlow::WaitUntil` para `ControlFlow::Wait`.

### 3.1. Resultados por Cenário (`--release`, GPU DX12 real)

| Cenário | Tamanho do Arquivo | 1º Frame GPU (`first_frame_ms`) | 1º Frame c/ Arquivo (`file_frame_ms`) | Indexação Tier 2 Completa | Working Set (Idle) | Private Bytes (Idle) | GPU Dedicated | GPU Shared | CPU em Repouso (janela 8 s) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Documento vazio** (`[untitled]`) | `0 B` | `291,8 – 297,5 ms` *(440,6 ms cold 1ª execução)* | — | N/A | `138,44 MiB` | `164,53 MiB` | `67,28 MiB` | `23,40 MiB` | **`0,00%` (`0 ms`)** |
| **Arquivo comum** (`editor.rs`, 1.358 linhas) | `49,0 KiB` | **`306,6 ms`** *(mediana: 303,4 / 306,6 / 315,4 ms)* | **`306,6 ms`** *(sobreposto ao init GPU)* | N/A (50 folhas `Inline`) | **`133,82 MiB`** | `171,07 MiB` | `67,30 MiB` | `27,40 MiB` | **`0,00%` (`0 ms`)** |
| **Arquivo gigante Tier 2** (8.018.945 linhas UTF-8/CRLF) | **`520,03 MiB`** | **`345,2 ms`** | **`345,2 ms`** *(8.321 `FilePiece`s, 0 `Inline`)* | **`498,8 ms`** *(~1,04 GiB/s ponta a ponta)* | **`136,51 MiB`** | `175,81 MiB` | `67,30 MiB` | `27,59 MiB` | **`0,00%` (`0 ms`)** |
| **Linha única gigante** (sem `\n`, 1 linha) | **`50,00 MiB`** | **`326,1 ms`** | **`326,1 ms`** *(51.200 folhas `Inline`, virtualização 2D)* | N/A (Tier 1 ≤ 64 MiB) | **`190,64 MiB`** | `233,38 MiB` | `67,30 MiB` | `27,40 MiB` | **`0,00%` (`0 ms`)** |

> **Destaques empíricos:**
> 1. **0,00% de CPU em repouso em todos os cenários:** o delta de `TotalProcessorTime` foi exatamente `0 ms` ao longo da janela de 8 segundos pós-timeout de piscar do cursor, comprovando que `KodaApp` permanece dormindo em `ControlFlow::Wait` sem timers residuais nem `ControlFlow::Poll`.
> 2. **Sobreposição de I/O e inicialização GPU:** disparar `WorkerJob::OpenFile` antes da criação da janela/swapchain faz o 1º frame visível já exibir tanto arquivos comuns (`306,6 ms`) quanto um arquivo de **520 MiB** (`345,2 ms`) ou uma **linha única de 50 MiB** (`326,1 ms`), com indexação total dos 520 MiB concluída em `498,8 ms`.
> 3. **Pegada de memória desacoplada do tamanho do arquivo (Tier 2 e 2D):** abrir um arquivo de **520,03 MiB** resultou em `136,51 MiB` de Working Set (praticamente idêntico ao baseline vazio de `138,44 MiB` — ~0 MiB de sobrecarga adicional), enquanto a linha única de **50 MiB** manteve a memória GPU **exatamente igual** (`67,30 MiB` Dedicated / `27,40 MiB` Shared), comprovando virtualização 2D estrita sem materialização de linha inteira.
> 4. **Encerramento limpo (RAII):** envio de `WM_CLOSE` à janela principal completa drop explícito do `SystemClipboard` (`arboard`), encerramento do watcher `notify` e `join()` das threads do `WorkerPool` em **`34 ms`**.

*(Nota sobre o piso de ~133–138 MiB de Working Set / ~67 MiB GPU Dedicated no Windows 11 DX12: representa o custo fixo do driver DirectX 12 AMD + swapchain `1280×800` + cache de fontes DirectWrite consultado sob demanda; o delta de memória da engine de texto e do pipeline 2-draw-call permanece mínimo em todas as escalas.)*

---

## 4. Validação dos Invariantes da Fase 2 e Cobertura Funcional

| Requisito / Invariante | Verificação | Status |
| :--- | :--- | :---: |
| **Invariante 1 (`koda-core` puro)** | Sem dependências de `winit`, `wgpu`, `skrifa`, `crossterm`, `tokio` ou `async-std`; 12 testes unitários/integrados headless | PASS |
| **Invariante 2 (`wgpu` restrito)** | `MemoryHints::Manual` (4–8 MiB), `desired_maximum_frame_latency = 1`, `default-features = false` (sem `gles`/`webgpu`) | PASS |
| **Invariante 3 (2 draw calls + 32 B)** | `size_of::<QuadInstance>() == 32`, `size_of::<GlyphInstance>() == 32`, zero MSAA, `SurfaceBackend` + `NullBackend` + `WgpuBackend` | PASS |
| **Invariante 4 (Tipografia Fontations)** | `fontique` + `harfrust` + `skrifa` + `zeno` + `etagere` (zero `cosmic-text` / `swash`, carregamento lazy) | PASS |
| **Invariante 5 (Zero-Idle Loop & ABNT2/IME)** | `ControlFlow::Wait` / `WaitUntil`, coalescência `DirtyFlags` em `about_to_wait()`, bloqueio em `Occluded(true)`, 0% CPU empírico, *dead keys* (`á`, `ã`, `ç`, `´ + Espaço`, `' + s`, `AltGr`) e IME (`Preedit`/`Commit`/`set_ime_cursor_area`) | PASS |
| **Invariante 6 (Workers OS + `notify` pai)** | Pool `std::thread` + `crossbeam-channel`, abertura Tier 1/2 + progresso incremental via `WakeHandle`, salvamento atômico em streaming (`BufferSnapshot`), watcher `notify` no **diretório pai** com debounce de 400 ms ignorando `.git`/`target`/`node_modules` | PASS |
| **Multi-cursor & Smooth Scrolling** | `Alt+Click`, `Ctrl+Alt+Up/Down`, `Ctrl+A`, `Escape` collapse, `PointerDrag`, `PixelDelta` subpixel direto e `LineDelta` exponencial com snap `< 0,25 px` | PASS |
| **Disciplina `unsafe` e Qualidade** | `#![forbid(unsafe_code)]` em `koda-core`, `koda-render` e `koda-app`; zero warnings no `cargo clippy --workspace --all-targets -- -D warnings` | PASS |

---

## 5. Orçamentos-Alvo Contra Regressões (Fase 2)

1. **CPU em repouso (janela de 8 s após timeout do blink):** `0,0%` (`< 0,1%` estrito).
2. **Cold-start até 1º frame visível (`--release`, DX12 warm):** `< 450 ms` (baseline: `306,6 ms` arquivo comum, `345,2 ms` em 520 MiB Tier 2).
3. **Delta de Working Set ao abrir 520 MiB (Tier 2) vs. baseline vazio:** `< 48 MiB` (baseline: `~0 MiB`).
4. **Delta de GPU Dedicated/Shared em linha única de 50 MiB vs. arquivo comum:** `< 4 MiB` (baseline: `0,00 MiB`).
5. **Latência de encerramento limpo (`WM_CLOSE` -> exit):** `< 250 ms` (baseline: `34 ms`).
