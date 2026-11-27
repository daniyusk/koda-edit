# Baseline Empírico da Fase 5 — `koda-plugin` (Extensões Declarativas, `wasmi 2.0.3`, `StdioBackend`, `script-luau` e `imara-diff 0.2.0`) v0.5

- **Data da coleta:** 2026-11-27
- **Escopo:** Fase 5 completa (`crates/koda-plugin` com registro declarativo `plugin.toml` via `toml-spanner` sem `serde`, máquina de estados *fail-closed* de *Workspace Trust* com pinagem SHA-256, `CapabilityGuard` *deny-by-default*, runtime Wasm interpretado `wasmi 2.0.3` com ABI `koda_env` + `PaginatedBufferReader` + reciclagem de `Store`s, backend *out-of-process* persistente `StdioBackend` reutilizando `IsolatedChild`/`StdioTransport` da Fase 4 em JSON-RPC 2.0 + MessagePack opt-in `stdio-msgpack`, trilha opt-in `script-luau` sobre `mlua 0.12.3` com `Lua::sandbox(true)` + `16 MiB` + watchdog cross-thread em `set_interrupt`, e pipeline de formatação com diff em dois estágios `imara-diff 0.2.0`; isolamento na `MarkTree` via `PluginLayerAllocator` nos bits `8..=31` mantendo `SpanEntry == 16 B` em `crates/koda-text`; orquestração headless via `CoreEffect` em `crates/koda-core`; `koda-plugin-worker` e `koda-format-worker` em `crates/koda-app`)
- **Perfil de compilação:** `--release` (`lto = "thin"`, `codegen-units = 1`, `wgpu 30` sem `gles`/`webgpu`, `wasmi 2.0.3` sem `wasmi_wasi` nem `wasmtime`, features `stdio-msgpack` e `script-luau` desabilitadas por padrão, zero `tokio`/`smol`/`rayon`/`ropey`/`cosmic-text`/`swash`)
- **Tempo de build `--release` (`cargo build --release -p koda-app`):** **`8m 41s`** (`521,33 s`, aproveitando cache release de dependências base)
- **Tamanho do binário final (`target/release/koda.exe`):**
  - **Antes da Fase 5 (Baseline Fase 4 v0.4):** **`26,11 MiB`** (`27.375.104 bytes`)
  - **Depois da Fase 5 (build padrão v0.5):** **`28,49 MiB`** (`29.874.688 bytes`)
  - **Impacto líquido de toda a Fase 5:** **`+2,38 MiB`** (`+2.499.584 bytes`, **`+9,13%`**) — confirmando o perfil extremamente enxuto do `wasmi 2.0.3` sem `wasmi_wasi` nem `wasmtime` JIT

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
| **Runtime Wasm (padrão)** | `wasmi 2.0.3` (`default-features = false, features = ["stable", "std", "validate", "auto-dispatch"]`) |
| **Motor de Diff (padrão)** | `imara-diff 0.2.0` (`Algorithm::Histogram` + refinamento intra-hunk `Algorithm::Myers`) |
| **MessagePack (opt-in `stdio-msgpack`)** | `rmp-serde 1.3.1` / `rmp 0.8.15` (desabilitado por padrão) |
| **Scripting Luau (opt-in `script-luau`)** | `mlua 0.12.3` (`features = ["luau"]`, `luau0-src 0.24.1+luau748`, sem `mlua/async`, desabilitado por padrão) |

---

## 2. Comandos de Reprodução

```bash
# Portas obrigatórias de validação do workspace (AGENTS.md)
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Validação das features opt-in (desabilitadas por padrão)
cargo clippy -p koda-plugin --all-targets --features stdio-msgpack -- -D warnings
cargo test -p koda-plugin --features stdio-msgpack
cargo clippy -p koda-plugin --all-targets --features script-luau -- -D warnings
cargo test -p koda-plugin --features script-luau
cargo clippy --workspace --all-targets --features "koda-plugin/stdio-msgpack,koda-plugin/script-luau" -- -D warnings

# Auditoria de higiene de dependências (zero vazamento no núcleo e zero wasmi_wasi/wasmtime)
cargo tree -p koda-text -e normal
cargo tree -p koda-core -e normal
cargo tree -p koda-plugin -e normal

# Build otimizado --release e medição do executável
cargo build --release -p koda-app

# Suíte empírica --release (10 extensões declarativas, wasmi 1/5/10 + reciclagem, FormatDocument grande)
cargo test --release -p koda-plugin --test phase5_baseline -- --ignored --nocapture --test-threads=1

# Benchmarks --release das trilhas opt-in (Luau e Stdio JSON-RPC/MessagePack)
cargo test --release -p koda-plugin --features "stdio-msgpack,script-luau" --test phase5_baseline phase5_baseline_luau_latency -- --ignored --nocapture --test-threads=1
cargo test --release -p koda-plugin --features stdio-msgpack --test stdio_integration -- --bench
```

---

## 3. Auditoria do Tamanho do Binário `--release` (`koda.exe`)

| Marco | Features / Conteúdo | Tamanho (`bytes`) | Tamanho (`MiB`) | Delta vs. Fase 4 |
| :--- | :--- | :---: | :---: | :---: |
| **Fase 4 (v0.4)** | `dogfood-langs` + `koda-syntax` + `koda-lsp` + `wgpu 30` | `27.375.104` | **`26,11 MiB`** | — |
| **Fase 5 (v0.5, padrão)** | + `koda-plugin` (`plugin.toml`, `WorkspaceTrust`, `CapabilityGuard`, `wasmi 2.0.3`, `StdioBackend` JSON-RPC, `imara-diff 0.2.0`) | `29.874.688` | **`28,49 MiB`** | **`+2,38 MiB` (`+9,13%`)** |

> **Análise:** todo o ecossistema da Fase 5 (interpretador WebAssembly completo, pipeline de diff em dois estágios, transporte persistente `stdio` reutilizando `koda-lsp`, pinagem SHA-256 e registro declarativo) adicionou apenas **`2,38 MiB`** ao executável final — uma fração do overhead típico de motores JIT como `wasmtime` + Cranelift (`20–35+ MiB`), preservando zero páginas executáveis RWX em runtime e zero `wasmi_wasi`.

---

## 4. Cold-Start com 10 Extensões Declarativas Instaladas (Zero Execução de Código)

### 4.1. Parsing e Resolução do Catálogo (`DeclarativeCatalog::load`, `--release`)

Medição sobre 10 extensões declarativas completas (`plugin.toml` com `[[languages]]` + `highlights_only = true`, `[lsp.*]`, `[formatters.*]`, `[[themes]]`, `[[keymaps]]`, `[[snippets]]`, `[[commands]]`) em 25 execuções:

| Métrica (`DeclarativeCatalog::load`, 10 extensões) | Valor (`--release`) |
| :--- | :---: |
| **Cold load (1ª leitura do disco)** | **`2,257 ms`** (`2.257,4 µs`) |
| **Mediana (p50)** | **`1,750 ms`** (`1.749,5 µs`) |
| **p95** | **`2,053 ms`** (`2.053,1 µs`) |
| **Média** | **`1,790 ms`** (`1.790,1 µs`) |
| **Erros / diagnósticos** | **`0`** (`10/10` válidas, zero bytecode / subprocessos) |

### 4.2. Cold-Start Nativo DX12 (`target/release/koda.exe --metrics`, `1280×800`)

Comparação direta do binário `--release` apontando `KODA_DATA_DIR` para um diretório vazio (`0` extensões) vs. diretório com `10` extensões declarativas instaladas:

| Cenário (`koda.exe --metrics`, DX12) | 1º Frame GPU (`first_frame_ms`) | Working Set (RSS) | Delta WS vs. 0 ext | Private Bytes | CPU em repouso (janela 4 s) |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **0 extensões declarativas** | **`324,235 ms`** | **`131,85 MiB`** | `0,00 MiB` | `169,89 MiB` | `31,3 ms` |
| **10 extensões declarativas (run 1)** | **`312,496 ms`** | **`132,02 MiB`** | **`+0,17 MiB`** | `167,96 MiB` | **`0,0 ms` (`0,00%`)** |
| **10 extensões declarativas (run 2)** | **`313,714 ms`** | **`132,26 MiB`** | **`+0,41 MiB`** | `166,46 MiB` | `15,6 ms` |

> **Conclusão:** como o carregamento declarativo executa no worker fora da thread principal em **`< 2,3 ms`** sem iniciar bytecode nem subprocessos, instalar **10 extensões declarativas** apresenta **impacto estatisticamente nulo no `first_frame_ms`** e acréscimo de memória inferior a **`0,5 MiB`**.

---

## 5. Latência e RSS de Plugins `wasmi 2.0.3` (1, 5 e 10 Ativos) + Reciclagem de `Store`s

Medições em `--release` executando módulos `.wasm` reais (`wasm32-unknown-unknown`, `#![no_std]`, com seções customizadas distintas para digests SHA-256 únicos) invocando `cmd_paginated_edit_and_mark` (`doc_summary` + `read_selections` + varredura paginada UTF-8 em fatias de 16 B sobre `2,9 KiB` + 80 `push_mark` + `push_edit` + `set_response`):

| Estágio | `Module`s em Cache | `Store`s Quentes | Cold Mean | Warm p50 | Warm p95 | Warm Mean | Working Set (RSS) | Delta WS vs. 0 | Private Bytes |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **0 plugins (baseline processo)** | `0` | `0` | — | — | — | — | **`13,29 MiB`** | `0,00 MiB` | `9,64 MiB` |
| **1 plugin `wasmi` ativo** | `1` | `1` | `1.203,9 µs` | **`318,4 µs`** | `398,0 µs` | `330,1 µs` | **`15,01 MiB`** | **`+1,73 MiB`** | `11,83 MiB` |
| **5 plugins `wasmi` ativos** | `5` | `5` | `538,7 µs` | **`317,4 µs`** | `326,3 µs` | `318,6 µs` | **`17,46 MiB`** | **`+4,18 MiB`** | `18,84 MiB` |
| **10 plugins `wasmi` ativos** | `10` | `10` | `448,3 µs` | **`318,8 µs`** | `323,1 µs` | `319,2 µs` | **`20,45 MiB`** | **`+7,17 MiB`** | `27,43 MiB` |
| **Pós-pico `10 × 5 MiB` (`50 MiB` alocados)** | `10` | **`0`** *(10 reciclados)* | — | — | — | — | **`20,35 MiB`** | **`+7,07 MiB`** | **`16,12 MiB`** *(−11,31 MiB)* |

> **Destaques empíricos:**
> 1. **Escalabilidade constante de latência:** o p50 quente permanece rigorosamente estável em **`~318 µs`** (`0,318 ms`) de 1 até 10 plugins ativos simultaneamente, com custo médio de **`~0,72 MiB` de RSS** por plugin quente.
> 2. **Eficácia comprovada da reciclagem de `wasmi::Store`:** após disparar `memory.grow` de `5 MiB` em todos os 10 plugins (`50 MiB` acumulados de memória linear Wasm), todos os `10/10` `Store`s ultrapassaram o limiar de `4 MiB` e foram reciclados imediatamente na thread worker (`warm_stores = 0`, `recycled_total = 10`). Em vez de reter `+50 MiB` pelo resto da sessão, o Working Set ficou **abaixo** do estado pré-pico (`20,35 MiB` vs. `20,45 MiB`) e os **Private Bytes caíram de `27,43 MiB` para `16,12 MiB` (`−11,31 MiB` devolvidos ao SO)**.

---

## 6. Latência do `StdioBackend` Persistente e da Trilha Opt-In `script-luau` (`--release`)

| Backend / Protocolo | Escopo da Invocação (`--release`) | Cold (1ª chamada) | Warm p50 | Warm p95 | Observação |
| :--- | :--- | :---: | :---: | :---: | :--- |
| **`StdioBackend` (JSON-RPC 2.0, padrão)** | Spawn + `koda/initialize` + `koda/invoke` com ~260 hostcalls reversas (`read_range` 16 B, 80 `push_mark`, `push_edit`) | **`21,178 ms`** | **`8,987 ms`** | **`9,171 ms`** | Mesmo PID reutilizado; ~34 µs por round-trip de pipe JSON-RPC |
| **`StdioBackend` (MessagePack, `stdio-msgpack`)** | Spawn + `koda/initialize` + `koda/invoke` com hostcalls reversas `read_range` + `push_edit` | **`12,143 ms`** | **`331,1 µs`** | **`400,7 µs`** | **36,7× mais rápido** no processo persistente aquecido vs. cold spawn |
| **`LuauPluginRuntime` (`script-luau`, `mlua 0.12.3`)** | `Lua::sandbox(true)` + `16 MiB` + watchdog cross-thread varrendo `2,9 KiB` via `koda.read_range` | **`929,9 µs`** | **`16,4 µs`** | **`31,5 µs`** | Pegada de **`509,8 KiB`** na VM Luau quente |

---

## 7. `FormatDocument` via Diff em Dois Estágios (`imara-diff 0.2.0`) em Arquivos Grandes

Validação em `--release` executando `compute_minimal_edits` (Estágio 1: Histogram por linhas + `postprocess_lines` direto sobre `BufferSnapshot`; Estágio 2: refinamento intra-hunk Myers) + `edits_to_changeset` + `apply_bulk_changeset` com cursores (`SelectionSet`), `History` (Undo em 1 passo) e `MarkTree` populada com diagnósticos LSP (`MARK_LAYER_DIAG_ERROR`) e marcas isoladas de plugins (`PluginId(1)`), alterando indentação e espaçamento em 10% das linhas:

| Tamanho do Arquivo | Linhas | Micro-Edições Geradas | Marcas Verificadas (LSP + Plugin) | `NoOp` (já formatado) | Diff 2 Estágios (`imara-diff`) | `ChangeSet` + `apply_bulk_changeset` | Total (`diff + apply`) | Cursor, `MarkTree` e 1-Undo |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **`~190 KiB`** (`197.501 B`) | `5.000` | `2.000` | `185` | **`0,037 ms`** | **`3,819 ms`** | **`0,377 ms`** | **`4,196 ms`** | **100% preservados** |
| **`~1 MiB`** (`1.005.001 B`) | `25.000` | `10.000` | `695` | **`0,041 ms`** | **`72,339 ms`** | **`1,578 ms`** | **`73,916 ms`** | **100% preservados** |
| **`~2 MiB`** (`2.020.001 B`) | `50.000` | `20.000` | `1.000` | **`0,093 ms`** | **`278,251 ms`** | **`3,405 ms`** | **`281,656 ms`** | **100% preservados** |

> **Destaques:**
> - O caminho rápido `NoOp` (comparação streaming sobre `BufferSnapshot` sem alocar cópia) completa em **`< 0,10 ms`** até mesmo em arquivos de **`2 MiB`**.
> - Em arquivos de **`~190 KiB` (`5.000` linhas)**, o diff completo em 2 estágios + aplicação atômica completa em **`4,20 ms`**, preservando 100% dos cursores e de todas as marcas na `MarkTree` (diagnósticos LSP + plugins) e permitindo reverter todas as `2.000`–`20.000` micro-edições com **1 único `Ctrl+Z`**.

---

## 8. Suíte de Testes do Workspace (`236` padrão / `244` com features opt-in)

| Crate / Alvo | Testes Executados | Status | Destaques da Fase 5 |
| :--- | :---: | :---: | :--- |
| `crates/koda-text` (unit + 6 integrações/proptests + `dhat`) | **88** | PASS | `PluginLayerAllocator` (`bits 8..=31`), `SpanEntry == 16 B`, limpeza cirúrgica $O(\log M + K/B)$, bypass LRU Tier 2 |
| `crates/koda-syntax` (unit) | **15** | PASS | Registro dinâmico de pacotes declarativos + guarda em 6 camadas intacta |
| `crates/koda-lsp` (unit + `lsp_integration`) | **23** | PASS | `IsolatedChild::spawn_sanitized_stdio`, `StdioTransport` reutilizado pelo `StdioBackend` |
| `crates/koda-plugin` (padrão: unit + `declarative` + `format` + `stdio` + `wasm`) | **45** | PASS | `plugin.toml` (`toml-spanner`), SHA-256 `WorkspaceTrust`, `CapabilityGuard`, `imara-diff` 2 estágios + proptests, `wasmi 2.0.3` + 5 cenários hostis, `StdioBackend` persistente (JSON-RPC) |
| `crates/koda-plugin` (opt-in `--features stdio-msgpack,script-luau`) | **+8** *(53 total)* | PASS | MessagePack persistente (`rmp-serde`) + 7 cenários `luau_integration` (sandbox, watchdog cross-thread, OOM 16 MiB, Tier 2 520 MiB, `.git/config`, reciclagem) |
| `crates/koda-core` (unit + `headless_editor`) | **39** | PASS | `CoreEffect` para plugins, formatação e `:workspace-trust` com zero `serde`/`wasmi`/`imara-diff` |
| `crates/koda-render` (unit + `render_pipeline`) | **12** | PASS | Estritamente 2 draw calls (`QuadInstance` 32 B + `GlyphInstance` 32 B) preservados |
| `crates/koda-app` (unit + worker pool) | **14** | PASS | `koda-plugin-worker` (`Wasm` + `Stdio` + opt-in `Luau`) e `koda-format-worker` integrados via `WakeHandle` |
| **Total (padrão / com features opt-in)** | **236 / 244** | **0 falhas, 0 warnings** | `cargo clippy --workspace --all-targets -- -D warnings` 100% limpo em todas as combinações |

---

## 9. Verificação dos 6 Invariantes da Fase 5 (`AGENTS.md` / `ADR-005`)

| Invariante | Verificação | Status |
| :--- | :--- | :---: |
| **1. Arquitetura Híbrida Declarativa + Sandboxed** | `plugin.toml` parseado via `toml-spanner` sem `serde`; `wasmi 2.0.3` (sem `wasmi_wasi`/`wasmtime`) + `StdioBackend` persistente + opt-in `script-luau` em workers `std::thread`; `cargo tree` comprova zero `koda-plugin`/`wasmi`/`imara-diff`/`serde`/`mlua`/async em `koda-text` e `koda-core` | PASS |
| **2. Proteção de Memória Wasm/Luau/Stdio e Tier 2** | Leitura exclusiva via `PaginatedBufferReader` (`<= 64 KiB`/chamada, `<= 4 MiB`/invocação, bypass completo do `LruPageCache` verificado em `520 MiB` nos 3 runtimes); `set_fuel` + `StoreLimits` 16 MiB + reciclagem de `Store` comprovada em `10 × 5 MiB`; `lua.set_memory_limit(16 MiB)` + watchdog cross-thread em `set_interrupt` | PASS |
| **3. Isolamento na `MarkTree` sem Inflar `SpanEntry`** | `const _: () = assert!(core::mem::size_of::<SpanEntry>() == 16)` mantida; `PluginLayerAllocator` aloca os 24 bits livres `8..=31` sem misturar com camadas do núcleo (`0..=7`) | PASS |
| **4. *Workspace Trust* Fail-Closed** | Diretórios desconhecidos abrem em `Restricted`; `:workspace-trust` pina SHA-256 canônico em `$DATA_DIR/koda/workspace_trust/<sha256>.toml`; mutação em `.koda/` transita imediatamente para `StaleConfig`, bloqueando `.koda/`, binários locais e plugins `stdio` `privileged` | PASS |
| **5. `CapabilityGuard` Estrito (Deny-by-Default)** | Zero shells (`sh -c`, `cmd /C`, `powershell`), allowlist `exec_commands` com bloqueio de `.bat`/`.cmd` (inclusive pós-canonicalização), anti-symlink/anti-`..`, bloqueio incondicional de `.git/**`, sanitização de ambiente (`env_clear`) e `network = false` | PASS |
| **6. Formatação com Diff em Dois Estágios** | `imara-diff 0.2.0` (Histogram por linhas + refinamento intra-hunk Myers) validado por proptests e em arquivos de até `2 MiB` preservando 100% dos cursores, `MarkTree` e 1 passo de Undo | PASS |
