# Baseline Empírico da Fase 4 — `koda-lsp` + Inteligência de Código Interativa v0.4

- **Data da coleta:** 2026-11-26
- **Escopo:** Fase 4 completa (`crates/koda-lsp` com transporte síncrono próprio `Content-Length` sobre `std::thread` + `crossbeam-channel` + drenagem concorrente de `stderr` + isolamento de grupo de processos/Job Object + *Workspace Trust* + protocolo LSP 3.17/3.18 em `url::Url` e `Box<RawValue>`; `InlayMap` e camada dedicada `MARK_LAYER_LSP_INLAYS` + `MARK_LAYER_SNIPPET_TABSTOPS` em `crates/koda-text`; diagnósticos em 4 camadas da `MarkTree`, barreira causal `didChange`, `CompletionSession` com `frizbee` + `completionItem/resolve` + snippets, `Hover`, `SignatureHelp`, `Go-to-Definition`/`References`/`Code Actions` e `Rename` com `WorkspaceEdit` transacional em 2 estágios em `crates/koda-core`; undercurls senoidais SDF + pílulas de inlay e cartões flutuantes nos mesmos 2 draw calls em `crates/koda-render`; ponte `LspBridge` + `WorkspaceEditWorker` em `crates/koda-app`)
- **Perfil de compilação:** `--release` (`lto = "thin"`, `codegen-units = 1`, `wgpu 30` sem `gles`/`webgpu`, zero `tokio`/`smol`/`wasmtime`/`sonic-rs`/`lsp-types`/`fluent-uri`/`rayon`/`ropey`/`cosmic-text`/`swash`)
- **Tempo de build `--release` (`cargo build --release -p koda-app`):**
  - Recompilação dos 6 crates do workspace (`lto = "thin"`, `codegen-units = 1`): **`10m 56s`** (`656,75 s`)
  - Recompilação incremental de 4 crates (`koda-core`, `koda-lsp`, `koda-render`, `koda-app`): **`11m 17s`** (`677,15 s`)
- **Tamanho do binário final (`target/release/koda.exe`):** **`26,11 MiB`** (`27.375.104 bytes`, build padrão com `default = ["dogfood-langs"]` + `koda-lsp`)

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
| **Servidor LSP validado** | `rust-analyzer 1.97.1 (8bab26f4 2026-07-14)` |
| **Fuzzy Matcher Local** | `frizbee 0.13.0` (`default-features = false, features = ["std"]`) |

---

## 2. Comandos de Reprodução

```bash
# Portas obrigatórias de validação do workspace (AGENTS.md)
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Auditoria de higiene de dependências (zero vazamento de serde/url/koda-lsp/async no núcleo)
cargo tree -p koda-text -e normal
cargo tree -p koda-core -e normal

# Build otimizado --release
cargo build --release -p koda-app

# Validação E2E em --release contra rust-analyzer real (inteligência de código completa +
# rename multi-arquivo transacional + undercurls SDF + portão offline 520 MiB Tier 2)
cargo test --release -p koda-app live_rust_analyzer_ -- --ignored --nocapture --test-threads=1

# Execução nativa com telemetria local (--metrics)
./target/release/koda.exe --metrics
./target/release/koda.exe --metrics crates/koda-core/src/editor.rs
```

---

## 3. Validação End-to-End em `--release` contra `rust-analyzer 1.97.1`

Medições reais coletadas na execução de `cargo test --release -p koda-app live_rust_analyzer_ -- --ignored --nocapture --test-threads=1` (**2/2 testes E2E aprovados em `13,14 s` totais**), exercitando o pipeline completo `koda-app -> koda-lsp -> rust-analyzer -> koda-core -> koda-text (InlayMap/MarkTree) -> koda-render (2 draw calls)`:

| Operação Interativa LSP | Escopo / Validação | Latência (`--release`) | Resultado / Evidência |
| :--- | :--- | :---: | :--- |
| **Handshake `initialize` → `initialized`** | Negociação `positionEncodings: ["utf-8", "utf-16"]` | **`93,9 ms`** | `LspPositionEncoding::Utf8` negociado + capacidades sumarizadas |
| **Primeiro `publishDiagnostics` (cold crate)** | Diagnósticos iniciais armazenados nas 4 camadas da `MarkTree` | **`2.583,5 ms`** | Projeta diagnósticos por anel de revisões durante digitação rápida |
| **`textDocument/inlayHint` + `workspace/inlayHint/refresh`** | Inlay inline `": i32"` em `let answer = helper::compute_total(10, 32)` + clique do mouse no `InlayMap` | **`4.753,0 ms`** *(inclui indexação inicial Cargo/sysroot)* | Clique no centro da pílula mapeado exatamente para `ByteOffset(39)` (âncora real) |
| **`textDocument/hover` (`Ctrl+K Ctrl+I`)** | Documentação e assinatura de `helper::compute_total` | **`30,80 ms`** | Cartão flutuante `OverlayFrame::Hover` com assinatura e doc-comment |
| **`textDocument/definition` (`F12`)** | Salto direto (1 destino) abrindo `src/helper.rs` que estava fechado | **`30,88 ms`** | Emite `CoreEffect::OpenFile`, foca aba e posiciona cursor na definição |
| **`textDocument/completion` (`Ctrl+Space`)** | Lista completa sobre prefixo `HashM` (`126` itens brutos) | **`102,44 ms`** | `CompletionSession` aberta com `itemDefaults` e `raw_item_json` preservados |
| **Filtragem e ranqueamento local (`frizbee`)** | Refiltragem por tecla sobre `126` candidatos em `koda-core` | **`26 µs`** (`0,026 ms`) | **~615× abaixo do orçamento de 16 ms/frame**, zero I/O ou bloqueio |
| **`completionItem/resolve` + confirmação atômica** | Resolução preguiçosa de `HashMap` + `additionalTextEdits` (`use std::collections::HashMap;`) | **`10,48 ms`** | `auto_import = true`; **1 único `Ctrl+Z`** reverte símbolo e import juntos |
| **`textDocument/codeAction` (`Ctrl+.`)** | Ações disponíveis no cursor com diagnósticos sobrepostos | **`50,88 ms`** | Execução direta (1 ação) ou `PickerState` filtrável via `frizbee` |
| **Rename multi-arquivo transacional (`F2`)** | `compute_total` → `calculate_sum` em `src/main.rs` (aberto) + `src/helper.rs` (fechado em disco) | **`82,72 ms`** | Estágio 1 (temp irmão) → validação de versão → Estágio 2 (`ChangeSet` + `rename` atômico) |
| **Portão Offline Tier 2 (`520 MiB`, `.rs`)** | Abertura de fixture `.rs` de `520 MiB` com `rust-analyzer` ativo no workspace | **`O(1)` (`< 1 ms`)** | `LspSyncStatus::OfflineLargeFile`; zero `didOpen`/`didChange` enviados |
| **Renderização GPU (`SceneBuilder` + `NullBackend`)** | Undercurls SDF (Pass 1) + pílulas de inlay + cartões flutuantes `Hover`/`SignatureHelp`/`Completion`/`Rename` | **Exatamente 2 draw calls** | `QuadInstance` (`32 B`) + `GlyphInstance` (`32 B`), zero MSAA, zero texturas extras |

---

## 4. Memória (RSS), Startup e Repouso no Binário `--release` (`koda.exe --metrics`, DX12)

Medições coletadas sobre o executável nativo `target/release/koda.exe --metrics` em janela DX12 `1280×800`:

| Cenário | Tamanho / Linhas | 1º Frame GPU (`first_frame_ms`) | `syntax_ready_ms` / `parse_us` | Working Set `koda.exe` (RSS) | Delta WS vs. Vazio | Private Bytes `koda.exe` | `rust-analyzer` RSS (processo filho) | CPU `koda.exe` (janela 4 s) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Documento vazio** (`[untitled]`) | `0 B` / `1` | **`356,8 ms`** | — | **`130,21 MiB`** | `0,00 MiB` | `165,89 MiB` | **`0,00 MiB`** *(lazy-start: não iniciado)* | **`0,0 ms` (`0,00%`)** |
| **Rust real com LSP ativo** (`editor.rs`) | `188,6 KiB` / `4.884` (`185` folhas) | **`398,3 ms`** | `433,1 ms` / `47,18 ms` | **`143,88 MiB`** | **`+13,67 MiB`** | `179,71 MiB` | `2.162,25 MiB` *(indexando workspace completo)* | `62,5 ms` *(drenagem ativa de `$/progress` + diagnósticos)* |

> **Destaques empíricos:**
> 1. **Pegada de memória mínima do subsistema LSP no editor:** o Working Set do `koda.exe` com `koda-lsp` ativo sobre `editor.rs` (`143,88 MiB`) aumentou apenas **`+2,89 MiB`** em relação ao baseline da Fase 3 (`140,99 MiB`), mantendo toda a indexação pesada isolada no processo filho (`rust-analyzer`), encerrado limpamente via `shutdown -> exit -> waitpid` ao fechar a janela.
> 2. **Lazy-start e 0% de CPU em repouso preservados:** abrir um documento sem linguagem LSP ativa não inicia nenhum processo servidor (`0,00 MiB` de filhos) e mantém rigorosamente **`0,0 ms` (`0,00%`) de CPU** na janela ociosa sob `ControlFlow::Wait`.
> 3. **Zero degradação de latência na digitação:** a filtragem local de autocomplete via `frizbee` executa em **`26 µs`** em `--release`, e o pipeline `DisplayMap` (`BufferSnapshot -> InlayMap -> TabMap -> WrapMap -> Viewport2D`) permanece em `O(log N + W_viewport)` com *pass-through* zero-alloc acima dos limiares Tier 2 / linha gigante.

---

## 5. Suíte de Testes do Workspace (`183/183` aprovados)

| Crate / Alvo | Testes Executados | Status | Destaques da Fase 4 |
| :--- | :---: | :---: | :--- |
| `crates/koda-text` (unit + 6 integrações/proptests + `dhat`) | **85** | PASS | `InlayMap` (projeção nowrap/wrap, hit-test, pass-through Tier 2), `MARK_LAYER_LSP_INLAYS`, `MARK_LAYER_SNIPPET_TABSTOPS`, `dhat_zero_alloc` |
| `crates/koda-lsp` (unit + `lsp_integration`) | **22** | PASS | Framing `Content-Length`, prioridade `$/cancelRequest`, drenagem de `stderr`, *Workspace Trust*, shutdown gracioso sem zumbis, capacidades LSP 3.17/3.18 |
| `crates/koda-syntax` (unit) | **14** | PASS | Guarda em 6 camadas e parse incremental intactos |
| `crates/koda-core` (unit + `headless_editor`) | **34** | PASS | `CompletionSession` (`frizbee` + `::`/`->` + `ChangeSet` atômico), `SnippetSession`, `Hover`, `SignatureHelp`, `Go-to-Definition`/`References`/`Code Actions`, `WorkspaceEdit` 2 estágios, anel de revisões LSP |
| `crates/koda-render` (unit + `render_pipeline`) | **12** | PASS | Undercurls SDF no Pass 1 com `wavelength` escalado por DPI, pílulas de inlay e 4 cartões flutuantes LSP em exatamente 2 draw calls (`QuadInstance` 32 B + `GlyphInstance` 32 B) |
| `crates/koda-app` (unit + **2 E2E `--release` com `rust-analyzer`**) | **14 + 2** | PASS | `WorkspaceEditWorker` transacional (prepare/commit/rollback + `CreateFile`/`RenameFile`/`DeleteFile`) + 2 cenários reais contra `rust-analyzer 1.97.1` |
| **Total** | **183** | **0 falhas, 0 warnings** | `cargo clippy --workspace --all-targets -- -D warnings` 100% limpo |

---

## 6. Verificação dos 5 Invariantes da Fase 4 (`AGENTS.md` / `ADR-004`)

| Invariante | Verificação | Status |
| :--- | :--- | :---: |
| **1. Isolamento Total do LSP** | `cargo tree -p koda-text -e normal` e `cargo tree -p koda-core -e normal` comprovam zero `koda-lsp`, `serde`, `serde_json`, `url`, `tokio`, `smol`, `winit` ou `wgpu`; fronteira estrita via `CoreEffect`/`WorkerEvent` + `WakeHandle` | PASS |
| **2. Transporte Próprio e Serialização Segura (`koda-lsp`)** | Framing `Content-Length` sobre `std::thread` + `crossbeam-channel`, drenagem paralela de `stderr`, `serde_json::value::RawValue` e `url::Url`; zero `sonic-rs`, `lsp-types` ou `fluent-uri` em `cargo tree -e normal` | PASS |
| **3. Gestão Segura de Processos Filhos** | *Lazy-start* por linguagem, portão *Workspace Trust* para comandos do repositório, isolamento em `process_group(0)` (Unix) / Job Object (Windows) e encerramento ordenado `shutdown -> exit -> sinal gracioso -> waitpid` | PASS |
| **4. Sincronização Causal UTF-16 e Guarda Tier 2** | `positionEncodings: ["utf-8", "utf-16"]`, `contentChanges` em ordem estritamente decrescente de offset, barreira causal *flush-before-request*, validação `(doc_id, lsp_version, generation)` e bloqueio `O(1)` Tier 2 (`OfflineLargeFile`) | PASS |
| **5. `MarkTree`, `InlayMap` e 2 Draw Calls** | Diagnósticos (`0..=3`), inlays (`4`) e tab-stops de snippet (`5`) em camadas dedicadas da `MarkTree`; `InlayMap` em `O(log N + W_viewport)` com pass-through zero-alloc; undercurls SDF senoidais + cartões flutuantes nos mesmos 2 draw calls (`32 B` cada) | PASS |
