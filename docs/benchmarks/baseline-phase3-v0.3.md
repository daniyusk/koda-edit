# Baseline Empírico da Fase 3 — `koda-syntax` + Usabilidade Diária v0.3

- **Data da coleta:** 2026-11-26
- **Escopo:** Fase 3 completa (`MarkTree` + busca/substituição streaming Dual-Tier em `koda-text`, abas BSP / mouse hit-testing / overlays Find-Replace & Picker / `config.toml` hot-reload via `toml-spanner` em `koda-core`, e motor incremental `crates/koda-syntax` com `tree-sitter 0.27.2` + `libloading 0.9` + guarda em 6 camadas integrado a `koda-core`, `koda-render` e `koda-app`)
- **Perfil de compilação:** `--release` (`lto = "thin"`, `codegen-units = 1`, `wgpu 30` sem `gles`/`webgpu`, zero `wasmtime`/`serde`/`tokio`/`rayon`/`ropey`)
- **Tamanho do binário final (`target/release/koda.exe`):**
  - **Build padrão (`default = ["dogfood-langs"]` — Rust, TOML e JSON estáticos + `libloading` dinâmico):** `19,36 MiB` (`20.298.752 bytes`)
  - **Build minimalista (`--no-default-features` — somente `libloading` dinâmico, zero gramáticas estáticas):** `18,27 MiB` (`19.155.456 bytes`, delta de apenas `+1,09 MiB` para as 3 gramáticas C de dogfooding)

---

## 1. Ambiente de Hardware, GPU e Toolchain

| Parâmetro | Valor |
| :--- | :--- |
| **CPU** | AMD Ryzen 7 5700G with Radeon Graphics (8 cores / 16 threads, base 3.80 GHz) |
| **Memória RAM** | 13,79 GiB visíveis (`14.460.784 KiB`) |
| **GPU / Driver** | AMD Radeon(TM) Graphics (APU integrada, 2 GiB VRAM dedicada reportada, Driver `31.0.21925.1001`) |
| **Backend `wgpu 30` ativo** | `Dx12` (`Bgra8UnormSrgb`, `PresentMode::Fifo`, `desired_maximum_frame_latency = 1`, `MemoryHints::Manual` 4–8 MiB) |
| **Sistema Operacional** | Microsoft Windows 11 Home Single Language (`10.0.26200`, 64-bit) |
| **Compilador Rust** | `rustc 1.97.1 (8bab26f4f 2026-07-14)` / `cargo 1.97.1` (workspace MSRV `1.90`) |
| **Runtime Tree-sitter** | `tree-sitter 0.27.2` (zero `wasmtime`), `libloading 0.9.1`, `tree-sitter-rust 0.24.2`, `tree-sitter-toml-ng 0.7.0`, `tree-sitter-json 0.24.8` |

---

## 2. Comandos de Reprodução

```bash
# Portas obrigatórias de validação do workspace (AGENTS.md)
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p koda-syntax --all-features
cargo check -p koda-syntax --no-default-features
cargo check -p koda-app --no-default-features

# Auditoria de higiene de dependências (deve retornar saída vazia)
cargo tree -e normal | rg "wasmtime|serde|tokio|rayon|ropey|cosmic-text|swash"

# Micro-benchmark reproduzível de parse inicial, incremental, query_viewport e portão O(1)
cargo test --release -p koda-syntax --all-features -- --ignored --nocapture

# Build otimizado (padrão e minimalista) e execução com métricas locais
cargo build --release -p koda-app --no-default-features
cargo build --release -p koda-app
./target/release/koda.exe --metrics crates/koda-core/src/editor.rs
./target/release/koda.exe --metrics Cargo.toml
```

---

## 3. Micro-latências do `koda-syntax` (`--release`)

Medições coletadas diretamente sobre o código-fonte real de [`crates/koda-core/src/editor.rs`](../../crates/koda-core/src/editor.rs) (`148.253 bytes`, `3.940 linhas`) via `cargo test --release -p koda-syntax --all-features -- --ignored --nocapture`:

| Operação | Escopo | Mediana (`p50`) | Cauda (`p99`) | Memória / Observação |
| :--- | :--- | :---: | :---: | :--- |
| **Parse inicial completo (`parse_with_options`)** | `editor.rs` (`148,3 KiB`, `3.940` linhas, zero concatenação direto das folhas) | **`20,63 ms`** (`20.626 µs`) | — | Leitura streaming por folhas `TryChunks` |
| **Parse incremental por tecla (`tree.edit` + `parse_with_options`)** | 50 inserções no meio de `editor.rs` | **`309 µs`** (`0,31 ms`) | **`1,57 ms`** (`1.565 µs`) | Sub-milissegundo no worker dedicado |
| **Consulta efêmera no viewport (`query_viewport`)** | 45 linhas visíveis (`1.740 B`, `255` spans disjuntos, 200 iterações) | **`208,6 µs`** (`0,21 ms`) | **`306,4 µs`** (`0,31 ms`) | Buffer `Vec<HighlightSpan>` reutilizado: **`12,0 KiB`** (`12.288 B`, abaixo do teto de ~15 KiB) |
| **Portão `O(1)` Camada 1 (`admit_document`)** | `TextSummary` de 520 MiB (`10.000` chamadas) | **`< 1 ns`** (`0,01 ns/chamada`) | — | 100% bloqueado sem I/O nem alocação de CST |

---

## 4. End-to-End no Binário `--release` (`koda.exe --metrics`, GPU DX12)

Todas as medições abaixo foram coletadas sobre o executável real `target/release/koda.exe --metrics` com janela nativa `1280×800` em DX12. Os fixtures gigantes foram gerados com extensão **`.rs`** propositalmente para acionar o caminho completo de detecção Rust e comprovar o bloqueio `O(1)` da Camada 1.

| Cenário | Tamanho / Linhas | 1º Frame GPU (`first_frame_ms`) | `syntax_ready_ms` / `parse_us` | Modo Sintático (Status Bar) | Working Set (Idle) | Delta WS vs. Vazio | Private Bytes (Idle) | GPU Dedicated / Shared | CPU em Repouso (8 s) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Documento vazio** (`[untitled]`) | `0 B` / `1` | `329,0 ms` | — | `Plain` | `129,40 MiB` | `0,00 MiB` | `164,82 MiB` | `67,28 / 23,40 MiB` | **`0,00%` (`0 ms`)** |
| **Rust real (`editor.rs`)** | `148,3 KiB` / `3.940` | **`310,7 ms`** | `338,5 ms` / **`36,76 ms`** *(inclui 1ª compilação da `Query` Rust)* | **`Rust`** | `140,99 MiB` | **`+11,59 MiB`** | `176,29 MiB` | `67,30 / 27,59 MiB` | **`0,00%` (`0 ms`)** |
| **TOML real (`Cargo.toml`)** | `706 B` / `37` | **`302,0 ms`** | `303,2 ms` / **`306 µs`** *(inclui 1ª compilação da `Query` TOML)* | **`TOML`** | `138,04 MiB` | **`+8,64 MiB`** | `176,32 MiB` | `67,30 / 27,46 MiB` | — |
| **Gigante Tier 2 (`.rs`, 520 MiB)** | **`520,00 MiB`** / `8.388.609` (`8.321 FilePieces`) | **`322,7 ms`** *(indexação completa em `316,3 ms` ≈ `1,64 GiB/s`)* | `317,0 ms` / **`0 µs`** *(bloqueio `O(1)`)* | **`Plain (Large)`** | **`137,48 MiB`** | **`+8,08 MiB`** | `173,88 MiB` | `67,30 / 27,59 MiB` | **`0,00%` (`0 ms`)** |
| **Linha única gigante (`.rs`, 50 MiB)** | **`50,00 MiB`** / `1` (`51.200` folhas `Inline`) | **`308,9 ms`** | `305,4 ms` / **`0 µs`** *(bloqueio `O(1)`)* | **`Plain (Large)`** | **`193,01 MiB`** | `+63,61 MiB` *(Tier 1 ≤ 64 MiB em RAM, 0 B CST)* | `232,28 MiB` | **`67,30 / 27,40 MiB`** | **`0,00%` (`0 ms`)** |

> **Destaques empíricos:**
> 1. **Guarda Camada 1 comprovadamente `O(1)` em arquivos gigantes e minificados:** tanto o arquivo `.rs` de **520 MiB** quanto a **linha única `.rs` de 50 MiB** foram bloqueados em **`0 µs`** (`mode = "Plain (Large)"`), sem carregar gramática nem alocar qualquer nó Tree-sitter. O delta de Working Set no arquivo de **520 MiB** foi de apenas **`+8,08 MiB`** sobre o baseline vazio DX12 (`129,40 → 137,48 MiB`), bem dentro do orçamento de ~7–25 MiB da engine.
> 2. **Zero degradação em repouso e na GPU:** todos os cenários registraram **`0,00%` de CPU (`0 ms`)** na janela de 8 segundos pós-timeout do blink, e a memória GPU dedicada permaneceu rigorosamente constante em **`67,30 MiB`** (mesmos 2 draw calls instanciados `QuadInstance` 32 B + `GlyphInstance` 32 B, zero MSAA).
> 3. **Digitação sem flicker e resposta instantânea:** enquanto o worker incremental recomputa a CST em ~`0,31 ms` (`p50`) em `editor.rs`, a Camada 5 desloca imediatamente os `HighlightSpan`s em cache (~`12 KiB`) no `koda-core`, e toda `Tree` substituída é devolvida ao worker para `drop` assíncrono (Camada 6).

*(Nota sobre o piso fixo de ~129 MiB de Working Set / ~67 MiB GPU Dedicated no Windows 11 DX12: corresponde ao runtime do driver DirectX 12 + swapchain `1280×800` + DirectWrite consultado sob demanda, idêntico ao baseline da Fase 2; o delta atribuível ao `koda-text`, `koda-core` e `koda-syntax` é de `+8–12 MiB` em arquivos reais e no Tier 2 de 520 MiB.)*

---

## 5. Verificação dos 6 Invariantes da Fase 3 (`AGENTS.md` / `ADR-003`)

| Invariante | Verificação | Status |
| :--- | :--- | :---: |
| **1. Separação Estrita de Spans (`MarkTree` vs. Efêmeros)** | `MarkTree` exclusiva para anotações esparsas; highlights vivem em `ViewportHighlightCache` (`~12 KiB` reutilizados por view); matches de busca em `Vec<MatchSpan>` com teto configurável | PASS |
| **2. Tree-sitter `0.27.2`, `libloading` vitalício e `parser.reset()`** | `tree-sitter = "0.27.2"`, zero `wasmtime`, arena `OnceLock` + `Box::leak` (zero `drop` de `libloading::Library`), validação `abi_version()` em `[MIN_COMPATIBLE_LANGUAGE_VERSION..=LANGUAGE_VERSION]`, `parser.reset()` obrigatório após cancelamento via `progress_callback` | PASS |
| **3. Guarda em 6 Camadas (`koda-syntax`)** | Camada 1 (`2 MiB` / `20 KiB` via `TextSummary`), Camada 2 (`AtomicBool` cancel + chunks sem concatenação), Camada 3 (`TextEditEvent -> InputEdit`), Camada 4 (`set_byte_range`, `set_match_limit(10_000)`, reciclagem de `QueryCursor`), Camada 5 (`shift_highlight_spans` otimista no `koda-core`), Camada 6 (`DropSyntaxTree` offload no worker) | PASS |
| **4. Busca Dual-Tier com Bypass de LRU + `Replace All` Seguro** | Anel privado `4 × 64 KiB` (256 KiB fixos) contornando LRU no Tier 2; `Replace All` atômico via `ChangeSet` ou streaming para arquivo temporário reaberto em Tier 2 | PASS |
| **5. Tetos Locais & Higiene de Crates** | Duplo clique limitado a ±512 B, `hit_test_x` sobre fatia recortada do `Viewport2D`; zero `ropey`, `rayon`, `tokio`, `serde`, `wasmtime`, `cosmic-text` ou `swash` em `cargo tree -e normal` | PASS |
| **6. Hot-Reload Resiliente de `config.toml`** | Watcher `notify` no diretório pai com debounce de 200 ms, parsing recuperável via `toml-spanner`, troca atômica de `Arc<EditorConfig>` preservando config válida em caso de erro e reavaliando limites de sintaxe quando alterados | PASS |
