# AUDIT-001 — Relatório Empírico de Verificação (Antes vs. Depois — Etapas 1 a 5)

- **Data:** 2026-11-28
- **Plataforma:** Windows x86_64 (`x86_64-pc-windows-msvc`), perfil `--release` (`lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`)
- **Referência Baseline:** [AUDIT-001 (`7dabc27`)](../audits/AUDIT-001-memory-scroll-architecture.md)
- **Decisões Arquiteturais:** [ADR-007 — Conversor RFC 8089 `file://` Dedicado e Higiene de Dependências Pré-TUI](../architecture/ADR-007-lean-uri-and-dependency-hygiene.md)

---

## 1. Tamanho do Executável `koda.exe` e Grafo de Dependências (`CR-8`)

### 1.1. Binário Release (`target/release/koda.exe`)

| Métrica | Antes (`7dabc27`) | Depois — Desktop Padrão (`default`) | Depois — Minimal (`--no-default-features`) | Delta (Padrão) |
|---|---:|---:|---:|---:|
| **Tamanho total `koda.exe`** | **29,29 MiB** (`30.711.296 B`) | **23,69 MiB** (`24.839.680 B`) | **21,52 MiB** (`22.561.792 B`) | **-5,60 MiB (-19,1%)** |
| Seção `.text` (`objdump -h`) | 24,21 MiB (`25.383.201 B`) | 20,64 MiB (`21.638.049 B`) | 19,68 MiB (`20.638.913 B`) | -3,57 MiB (-14,8%) |
| Seção `.rdata` (`objdump -h`) | 4,61 MiB (`4.834.546 B`) | 2,87 MiB (`3.008.788 B`) | 1,67 MiB (`1.752.334 B`) | **-1,74 MiB (-37,7%)** |
| Seção `.pdata` (unwind x64) | 0,42 MiB (`435.372 B`) | 0,13 MiB (`139.368 B`) | 0,12 MiB (`122.844 B`) | **-0,29 MiB (-68,0%)** |

> **Análise transparente sobre a meta `< 14 MiB` no Windows MSVC:**
> - No alvo `x86_64-pc-windows-msvc`, os símbolos de debug já ficam fora do `.exe` (em `koda.pdb`), de modo que `strip = "symbols"` traz ganho primário em ELF/Mach-O (Linux/macOS), enquanto no Windows o encolhimento real de **-5,60 MiB** (e **-7,77 MiB** sem features opcionais) decorreu diretamente de `panic = "abort"` (`.pdata` -68%), da deduplicação tripla de `read-fonts` e remoção de `url`/ICU4X (`.rdata` -37,7%) e da remoção de `ash`/Vulkan (`.text` -3,57 MiB).
> - Com `[profile.release]` em `opt-level = 3` (mantendo velocidade máxima dos kernels SIMD/SWAR), `koda-core` + `koda-text` sozinhos respondem por `~9,0 MiB` (medido em `dhat_render_frame_zero_alloc.exe = 9,02 MiB` / `headless_editor.exe = 9,28 MiB`, dominados pelo inlining `opt-level = 3` em `editor.rs` + kernels multi-ISA do `frizbee`), a pilha GPU/tipografia/LSP/Git (`wgpu` DX12 + `naga` + `fontique`/`harfrust`/`skrifa`/`read-fonts` + `winit` + `tree-sitter`) por `~12,5 MiB`, e as features opcionais (`wasmi` + 3 gramáticas `dogfood-langs` + `trash`) por `~2,17 MiB`.
> - Para atingir `< 14 MiB` no futuro binário desktop sem perder performance na text engine, o caminho direto é configurar `opt-level = "s"`/`"z"` por pacote (`[profile.release.package."*"]`) mantendo `opt-level = 3` em `koda-text` + `lto = "fat"`.

### 1.2. Árvore de Dependências (`cargo tree --workspace --edges normal` e `cargo tree -d`)

| Métrica de Grafo | Antes (`7dabc27`) | Depois (Etapa 5) | Delta / Status |
|---|---:|---:|---|
| Crates normais (`crate@ver`) no workspace | **190** | **162** | **-28 (-14,7%)** |
| Nomes únicos de crates no workspace | **181** | **157** | **-24 (-13,3%)** |
| `koda-app` (`default`) | 189 | **161** | -28 |
| `koda-app` (`--no-default-features`) | — | **151** | Sem `wasmi`, `dogfood-langs`, `trash` |
| **Pilha headless pré-TUI** (`koda-core` + `koda-git` + `koda-lsp` + `koda-plugin` + `koda-syntax` + `koda-text` com `--no-default-features`) | — | **52** | **Aprovado (meta `< 65` crates)** |
| Versões de `read-fonts` | **3** (`0.29.3`, `0.46.0`, `0.47.0` = `73,6 MiB` `.rlib`) | **1** (`0.46.0` = `28,24 MiB` `.rlib`) | **0 duplicatas (-45,4 MiB `.rlib`)** |
| Versões de `font-types` | **2** (`0.9.0`, `0.12.7`) | **1** (`0.12.7`) | **0 duplicatas** |
| Versões de `libloading` | **2** (`0.8.9`, `0.9.1`) | **1** (`0.8.9`) | **0 duplicatas** |
| `ash` (Vulkan) no build padrão Windows | Presente (`67,5 MiB` `.rlib`) | **Ausente** (atrás de `wgpu-vulkan`) | **-67,5 MiB `.rlib` no build padrão** |
| `url` + pilha ICU4X (`idna`, `icu_*`, `zerovec`, `displaydoc`) | Presente (`36` crates + `5` proc-macros) | **Ausente** (`koda_lsp::Uri` RFC 8089) | **-100% ICU4X** |
| `winit` e `arboard` em `koda-render` | Presentes | **Removidos** (`raw-window-handle 0.6` + `arboard` movido para `koda-app`) | Desacoplado |
| `regex` direto em `koda-syntax` | Presente (`v1.13.2`) | **Removido** (`regex-automata` já no workspace) | Removido |
| `wasmi` em `koda-plugin` | Incondicional | Atrás da feature `wasm-plugins` (`default`) | Opcional pré-TUI |
| `trash` em `koda-app` | Incondicional | Atrás da feature `desktop-trash` (`default`) | Opcional pré-TUI |

---

## 2. Verificação Ponta a Ponta em 30 Milhões de Linhas (`915,53 MiB`)

Medições reais executadas em `--release` após todas as 5 etapas da AUDIT-001:

### 2.1. Cenário Completo `EditorCore` (`crates/koda-core/tests/audit_001_30m_e2e.rs`)

Comando executado:
```bash
cargo test --release -p koda-core --test audit_001_30m_e2e -- --ignored --nocapture --test-threads=1
```

| Operação em 30M linhas (`915,53 MiB` Tier 2) | Antes (`AUDIT-001`) | Depois (Etapas 1–5) | Meta | Status |
|---|---|---|---|---|
| **Scroll vertical 1× (`lh = 20 px`) e 2× HiDPI (`lh = 40 px`)** com `+1 px`, `+8,36 px` (120 Hz), `+15,55 px` (60 Hz) e `+60 px` nas linhas `838.861`, `6.710.887`, `13.421.773`, `16.777.216` e `29.999.990` | **Trava (`dy = 0.0`)** a partir de `838k` (1×) / `419k` (2×) | **100% exato (`< 1e-3 px`)** em todas as 40 combinações até `29.999.990` | Sem perda de precisão até 30M+ | **Aprovado** |
| Abertura Tier 2 (`open_reader`) + indexação completa | `64–105 ms` / `358–472 ms` | **`1,91 ms`** / **`276,07 ms`** | Fluido em background | **Aprovado** |
| Digitar `'x'` na linha `29.999.990` + `build_render_frame_into` | `0,32–1,0 ms`, `live = 2,60 MiB` | **`0,392 ms`**, `live = 2,64 MiB`, `peak = 7,35 MiB` | `< 15 MiB` live | **Aprovado** |
| **`Ctrl+A` + digitar `'y'` + `build_render_frame_into`** | **`549,12 ms`**, **`live = 949,46 MiB`**, **`churn = 2.763,06 MiB`**, **`WS = 955,50 MiB`** | **`0,046 ms`**, **`live = 2,64 MiB`**, **`peak = 7,35 MiB`** | `< 15 MiB` live / `< 30 MiB` PeakWS | **Aprovado (~11.900× mais rápido)** |
| `Ctrl+Z` (Undo restaurando `960.000.001 B`) + render | Retinha `915,53 MiB` no `History` | **`0,047 ms`**, `live = 2,64 MiB`, `total_churn = 10,30 MiB` | Zero materialização Tier 2 | **Aprovado** |
| **OS `PeakWorkingSet64` do processo inteiro** (abertura + indexação + scroll 30M + digitação + `Ctrl+A` + `'y'` + Undo) | **`955,50 MiB`** | **`11,86 MiB`** (`12.431.360 B`) | **`< 30 MiB` PeakWS** | **Aprovado (80,6× menor)** |

### 2.2. Microbenchmarks e Alvos `dhat` (`koda-text` e `koda-core`)

Comandos executados:
```bash
cargo test --release -p koda-text --test dhat_undo_30m -- --ignored --nocapture --test-threads=1
cargo test --release -p koda-text --test dhat_etapa3_targets -- --ignored --nocapture --test-threads=1
cargo test --release -p koda-core --test dhat_render_frame_zero_alloc -- --nocapture --test-threads=1
```

| ID | Benchmark (`--release`, `dhat`) | Antes (`AUDIT-001`) | Depois (Medido) | Ganho |
|---|---|---:|---:|---|
| **CR-2** | `Ctrl+A` + `'x'` em 30M linhas (`915,53 MiB`) no `TextBuffer` | `549,12 ms`, `949,46 MiB` live, `2.763 MiB` churn | **`0,097 ms`**, **`2,12 MiB` live**, **`95,31 KiB` churn** (Undo `0,010 ms`) | **> 5.600× mais rápido / 447× menos RAM** |
| **CR-3** | `ChangeSet::invert` em 30M linhas curtas Tier 1 (`58.594` folhas) | `643,7 µs/op` | **`0,533 µs/op`** (insert `O(1)`), **`0,604 µs/op`** (delete `O(log N)`) | **> 1.200× mais rápido** |
| **CR-4** | `Tier2Storage::read_aligned_page` (64 páginas frias = `4,00 MiB`) | `~8,00 MiB` (`128+` blocos) | **`4,02 MiB`** (`73` blocos) | **2× menos alocações** |
| **CR-5** | `Ctrl+End` em `915,53 MiB` não indexado | `363,75 ms`, `728,61 MiB` churn | **`0,423 ms`**, **`241,2 KiB` churn** | **860× mais rápido / 3.093× menos churn** |
| **CR-6** | Fechar aba durante indexação Tier 2 | `10,06 MiB` retidos (`t-end`) | **`0 B` retidos** | **100% eliminado** |
| **CR-7** | Abertura streaming Tier 1 (`57,22 MiB` / 30M linhas `"a\n"`) | `121,48 MiB` peak, `169,71 ms` | **`64,26 MiB` peak**, **`119,40 ms`** | **-47,1% pico de RAM** |
| **CR-9** | `build_render_frame_into` em regime estacionário (`dhat`) | `177–298` blocos/frame | **`0` alocações/frame** | **100% zero-alloc** |

---

## 3. Validação de Qualidade

- `cargo clippy --workspace --all-targets -- -D warnings`: **0 warnings, 0 erros**.
- `cargo check -p koda-plugin --no-default-features` e `cargo check -p koda-app --no-default-features`: **0 erros**.
- `cargo test --workspace`: **100% aprovado** (incluindo suíte RFC 8089 `Uri` cobrindo Windows `C:\...` / `C%3A` / `C|` / `\\?\`, UNC `\\server\share` / `//server/share` / `\\?\UNC\`, POSIX `/...` e entradas malformadas).
- `cargo tree -d --edges normal`: **0 duplicatas** de `read-fonts`, `font-types` e `libloading`.
