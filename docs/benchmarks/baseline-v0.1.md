# Baseline de Performance e Memória — `koda-text` v0.1

- **Data da coleta:** 2026-11-26
- **Crate / Escopo:** `koda-text v0.1.0` (Etapa 5 — Fundação Headless)
- **Perfil de compilação:** `[profile.bench]` (`inherits = "release"`, `lto = "thin"`, `codegen-units = 1`, `debug = "line-tables-only"`)
- **Reprodutibilidade:** todas as fixtures e traces utilizam seed determinística fixa (`DEFAULT_SEED = 0x4B4F_4441_5445_5854` via `SplitMix64` em `crates/koda-text/benches/fixtures.rs`).

---

## 1. Ambiente de Hardware e Toolchain

| Parâmetro | Valor |
| :--- | :--- |
| **CPU** | AMD Ryzen 7 5700G with Radeon Graphics (8 cores / 16 threads, base 3.80 GHz) |
| **Memória RAM** | 13,79 GiB visíveis (`14.460.784 KiB`) |
| **Sistema Operacional** | Microsoft Windows 11 Home Single Language (`10.0.26200`, 64-bit) |
| **Compilador Rust** | `rustc 1.97.1 (8bab26f4f 2026-07-14)` / `cargo 1.97.1` |
| **Instrumentação** | `divan 0.1.21` (`AllocProfiler::system()`), `hdrhistogram 7.6.0` (precisão de 3 dígitos significativos, amostras individuais em ns), `dhat 0.3.3` |

---

## 2. Comandos de Reprodução

```bash
cargo test -p koda-text --test dhat_zero_alloc
cargo bench -p koda-text --bench engine_benchmarks
cargo bench -p koda-text --bench latency_and_rss
```

---

## 3. Validação Empírica de Zero Alocações na Heap (`dhat`)

Executado via `cargo test -p koda-text --test dhat_zero_alloc` (`crates/koda-text/tests/dhat_zero_alloc.rs`), com `#[global_allocator] static ALLOC: dhat::Alloc = dhat::Alloc;` e asserção estrita `delta_blocks == 0 && delta_bytes == 0`:

| Cenário (Cache Quente) | Iterações | Blocos Alocados | Bytes Alocados | Status |
| :--- | :---: | :---: | :---: | :---: |
| Tier 1 — `byte_to_point` (multilinha Unicode) | 1.000 | **0** | **0 B** | PASS |
| Tier 1 — `byte_to_point_utf16` (multilinha Unicode) | 1.000 | **0** | **0 B** | PASS |
| Tier 1 — `DisplayMap::viewport_into` (`WrapMode::None`, 40 linhas com `\t`, CJK, ZWJ) | 200 | **0** | **0 B** | PASS |
| Tier 1 — `DisplayMap::viewport_into` (`WrapMode::Width(48.0)`, regime Exact) | 200 | **0** | **0 B** | PASS |
| Linha Gigante (4 MiB sem `\n`) — `viewport_into` scroll horizontal col 2.000.000 | 200 | **0** | **0 B** | PASS |
| Linha Gigante (4 MiB sem `\n`) — `viewport_into` soft-wrap (`FastVirtualized`) | 200 | **0** | **0 B** | PASS |
| Tier 2 — `try_byte_to_point` (LRU Page Cache quente) | 1.500 | **0** | **0 B** | PASS |
| Tier 2 — `try_byte_to_point_utf16` (LRU Page Cache quente) | 1.500 | **0** | **0 B** | PASS |
| Tier 2 — `DisplayMap::viewport_into` (LRU Page Cache quente, 40 linhas CRLF/UTF-8) | 200 | **0** | **0 B** | PASS |

---

## 4. RSS Real do Processo — Arquivo de 520 MiB em Disco (Tier 2)

Medição via `K32GetProcessMemoryInfo` (`WorkingSetSize` / `PeakWorkingSetSize`) no harness `latency_and_rss` sobre arquivo real de **520,00 MiB** (`8.519.685` linhas CRLF contendo ASCII + acentos latinos + emojis `🦀`, 64 bytes/linha, gerado em streaming com `O(1)` de RAM):

- **Abertura (`open_file`) + 1º `Viewport2D` (40×120):** `24,14 ms`
- **Indexação em background completa (520 MiB via SWAR):** `248,93 ms` (~`2,09 GiB/s` efetivos)
- **3 edições localizadas (início, meio e fim) + 3 viewports nas regiões editadas:** `4,91 ms`
- **Composição da B+ Tree:**
  - Na abertura: `0` folhas `Inline`, `8.320` `FilePieces`
  - Após edições no início, meio e fim: **`8` folhas `Inline`**, `8.320` `FilePieces` preservadas
- **Estado do `LruPageCache` ao final:** `0,88 MiB` residentes (`14` páginas de 64 KiB, `646` hits, `14` misses, `0` evictions)

| Fase (Arquivo Real de 520 MiB no Tier 2) | RSS Atual | Delta vs. Base | RSS Pico |
| :--- | :---: | :---: | :---: |
| Antes de gerar arquivo | 4,37 MiB | -0,17 MiB | 4,37 MiB |
| Antes de abrir (base) | 4,54 MiB | +0,00 MiB | 5,54 MiB |
| Após `open_file` + 1º `Viewport2D` | **10,06 MiB** | **+5,52 MiB** | 10,06 MiB |
| Após `wait_for_indexing` (520 MiB) | **6,99 MiB** | **+2,45 MiB** | 13,87 MiB |
| Após editar início/meio/fim + 3 viewports | **7,17 MiB** | **+2,63 MiB** | **13,87 MiB** |

> **Conclusão empírica (Invariante 3 & 7):** Abrir, indexar integralmente e editar um arquivo real de **520 MiB** no Tier 2 adicionou apenas **+2,63 MiB** ao RSS residente (pico total de **13,87 MiB**, equivalente a **2,67%** do tamanho do arquivo), comprovando ausência de cópia integral para RAM e eficácia do orçamento compacto de `FilePiece` (56 B) + `TextSummary` (40 B) + `LruPageCache`.

---

## 5. Benchmarks `divan` (Throughput + `AllocProfiler`)

Precisão do temporizador reportada pelo `divan`: `100 ns`.

### 5.1. Abertura e Primeiro `Viewport2D` — Tier 1 vs. Tier 2

| Escala (Linhas) | Tier / EOL | Mediana (`divan`) | Média (`divan`) | Pico Alocação (`max alloc`) | Total Alocado (`alloc`) |
| ---: | :--- | ---: | ---: | ---: | ---: |
| 10.000 | Tier 1 (LF) | 482,5 µs | 612,7 µs | 808 blk / 1,474 MB | 815 blk / 1,494 MB |
| 10.000 | Tier 2 (LF) | 663,1 µs | 678,4 µs | 104 blk / 329,9 KB | 112 blk / 542,4 KB |
| 100.000 | Tier 1 (LF) | 7,068 ms | 6,908 ms | 7.325 blk / 14,75 MB | 7.333 blk / 14,79 MB |
| 100.000 | Tier 2 (LF) | 935,8 µs | 1,117 ms | 111 blk / 342,6 KB | 120 blk / 562,7 KB |
| 100.000 | Tier 2 (CRLF) | 977,7 µs | 976,2 µs | 111 blk / 342,7 KB | 120 blk / 562,8 KB |
| 500.000 | Tier 1 (LF) | 37,74 ms | 37,44 ms | 36.282 blk / 73,77 MB | 36.290 blk / 73,91 MB |
| 500.000 | Tier 2 (LF) | 2,100 ms | 2,108 ms | 141 blk / 398,5 KB | 151 blk / 651,5 KB |
| 1.000.000 | Tier 1 (LF) | 75,76 ms | 75,29 ms | 72.484 blk / 147,5 MB | 72.493 blk / 147,8 MB |
| 1.000.000 | Tier 2 (LF) | 3,550 ms | 3,540 ms | 176 blk / 483,1 KB | 186 blk / 760,1 KB |
| 1.000.000 | Tier 2 (CRLF) | 3,134 ms | 3,122 ms | 177 blk / 486,2 KB | 187 blk / 763,2 KB |
| 5.000.000 | Tier 1 (LF) | 416,1 ms | 413,3 ms | 362.066 blk / 737,7 MB | 362.075 blk / 739,0 MB |
| 5.000.000 | Tier 2 (LF) | **14,44 ms** | **14,36 ms** | **459 blk / 1,353 MB** | **470 blk / 1,632 MB** |

> Em 5.000.000 de linhas (~320 MiB), o Tier 2 entrega o primeiro `Viewport2D` **28,8× mais rápido** e alocando **545× menos memória de pico** do que o carregamento integral no Tier 1.

### 5.2. Edição, Fragmentação e Multi-Cursor

| Benchmark | Fastest | Mediana | Média | Alocações / op (`alloc`) |
| :--- | ---: | ---: | ---: | :--- |
| `insert_remove_start_100k` | 3,071 µs | 3,121 µs | 3,128 µs | 15 blk / 14,0 KB |
| `insert_remove_middle_100k` | 5,992 µs | 6,092 µs | 6,913 µs | 31 blk / 28,62 KB |
| `insert_remove_end_100k` | 1,198 µs | 1,198 µs | 1,436 µs | 5 blk / 4,512 KB |
| `multicursor_100_simultaneous_replace` | 212,3 µs | 215,2 µs | 227,5 µs | 462 blk / 449,2 KB |
| `replay_100k_dispersed_edits` (100.000 edições) | 131,4 ms | **131,7 ms** | 132,8 ms | 119.530 blk / 112,5 MB (~1,2 blk/edição, ~759k ops/s) |

### 5.3. Navegação e Conversão de Coordenadas (`O(log N)`)

| Benchmark | Fastest | Mediana | Média | Alocações / op |
| :--- | ---: | ---: | ---: | :---: |
| `byte_to_point_100k` | 202,9 ns | **252,9 ns** | 269,4 ns | **0** |
| `point_to_byte_100k` | 185,7 ns | **213,8 ns** | 215,4 ns | **0** |
| `byte_to_point_utf16_ascii_100k` | 199,7 ns | **246,6 ns** | 253,5 ns | **0** |
| `byte_to_point_utf16_unicode_stress` | 224,7 ns | **290,4 ns** | 296,0 ns | **0** |
| `grapheme_next_prev_ascii` | 177,9 ns | **190,4 ns** | 198,7 ns | **0** |
| `grapheme_next_prev_unicode_stress` (CJK + ZWJ) | 199,7 ns | **299,7 ns** | 655,7 ns | **0** |

### 5.4. Virtualização 2D em Linha Única Gigante (50 MiB sem `\n`)

| Benchmark | Fastest | Mediana | Média | Alocações / op (`alloc`) |
| :--- | ---: | ---: | ---: | :--- |
| `scroll_to_col_25m_viewport_hot_reuse` (`viewport_into`) | 862,2 ns | **868,5 ns** | 866,9 ns | **0 blk / 0 B** |
| `scroll_to_col_25m_viewport_alloc` (`viewport`) | 1,099 µs | 1,199 µs | 2,062 µs | 3 blk / 632 B |
| `toggle_soft_wrap_and_extract_at_25m` (wrap 80 ↔ nowrap) | 16,89 µs | **17,19 µs** | 17,42 µs | 3 blk / 640 B (mediana) |

### 5.5. Undo/Redo com Histórico Coalescido (`ChangeSet`)

| Benchmark | Fastest | Mediana | Média | Pico Alocação (`max alloc`) |
| :--- | ---: | ---: | ---: | :--- |
| `single_undo_redo_pair_coalesced` | 4,297 µs | **4,872 µs** | 4,849 µs | 1,75 blk / 1,094 KB |
| `cycles_100k_undo_redo_coalesced` (100.000 transições) | 135,8 ms | **135,9 ms** | 136,9 ms | **625 blk / 661,6 KB** (~736k ops/s) |

> **Conclusão empírica (Invariante 6):** Durante 100.000 ciclos reais de Undo/Redo sobre histórico coalescido, o pico de memória retida permaneceu em **661,6 KB** — confirmando a compactação do modelo de `ChangeSet` invertível em vez de retenção de snapshots da árvore.

---

## 6. Latência de Cauda (`HdrHistogram` — Amostras Individuais)

Todas as métricas abaixo provêm de amostras individuais registradas em nanossegundos em `Histogram<u64>` (precisão de 3 dígitos significativos, sem média de percentis).

### 6.1. Abertura e Primeiro `Viewport2D` (Tier 1 vs. Tier 2)

| Operação | Amostras | p50 | p95 | p99 | p99.9 | max |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `open+viewport` Tier 1 (10.000 linhas LF) | 15 | 742,91 µs | 1,41 ms | 1,41 ms | 1,41 ms | 1,41 ms |
| `open+viewport` Tier 2 (10.000 linhas LF) | 15 | 619,01 µs | 708,61 µs | 708,61 µs | 708,61 µs | 708,61 µs |
| `open+viewport` Tier 1 (100.000 linhas LF) | 10 | 6,81 ms | 7,01 ms | 7,01 ms | 7,01 ms | 7,01 ms |
| `open+viewport` Tier 2 (100.000 linhas LF) | 10 | 865,79 µs | 965,63 µs | 965,63 µs | 965,63 µs | 965,63 µs |
| `open+viewport` Tier 1 (500.000 linhas LF) | 5 | 33,31 ms | 33,59 ms | 33,59 ms | 33,59 ms | 33,59 ms |
| `open+viewport` Tier 2 (500.000 linhas LF) | 5 | 1,97 ms | 2,12 ms | 2,12 ms | 2,12 ms | 2,12 ms |
| `open+viewport` Tier 1 (1.000.000 linhas LF) | 3 | 63,80 ms | 65,11 ms | 65,11 ms | 65,11 ms | 65,11 ms |
| `open+viewport` Tier 2 (1.000.000 linhas LF) | 3 | 3,21 ms | 3,30 ms | 3,30 ms | 3,30 ms | 3,30 ms |
| `open+viewport` Tier 1 (5.000.000 linhas LF) | 3 | 330,56 ms | 331,35 ms | 331,35 ms | 331,35 ms | 331,35 ms |
| `open+viewport` Tier 2 (5.000.000 linhas LF) | 3 | **14,16 ms** | **14,21 ms** | **14,21 ms** | **14,21 ms** | **14,21 ms** |

### 6.2. Edição, Navegação, Virtualização 2D (50 MiB) e Undo/Redo

| Operação | Amostras | p50 | p95 | p99 | p99.9 | max |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `edit insert+remove` início (100k linhas) | 5.000 | 2,60 µs | 4,30 µs | 4,60 µs | 21,90 µs | 103,81 µs |
| `edit insert+remove` meio (100k linhas) | 5.000 | 500 ns | 900 ns | 1,10 µs | 1,40 µs | 14,21 µs |
| `edit insert+remove` fim (100k linhas) | 5.000 | 700 ns | 700 ns | 700 ns | 800 ns | 6,20 µs |
| `multicursor` 100 cursores simultâneos | 500 | 200,45 µs | 301,31 µs | 367,87 µs | 469,25 µs | 469,25 µs |
| Edição dispersa unitária (100k total = `139,72 ms`) | 100.000 | **900 ns** | 2,90 µs | **9,10 µs** | 19,50 µs | 114,43 µs |
| `byte_to_point` (100k linhas) | 10.000 | **300 ns** | 600 ns | 800 ns | 1,50 µs | 75,33 µs |
| `point_to_byte` (100k linhas) | 10.000 | **300 ns** | 500 ns | 700 ns | 2,00 µs | 22,41 µs |
| `byte_to_point_utf16` ASCII (100k linhas) | 10.000 | **300 ns** | 500 ns | 600 ns | 800 ns | 87,10 µs |
| `byte_to_point_utf16` Unicode stress | 10.000 | **300 ns** | 500 ns | 700 ns | 1,20 µs | 76,73 µs |
| `grapheme next+prev` (Unicode stress ZWJ/CJK) | 10.000 | **300 ns** | 400 ns | 600 ns | 1,30 µs | 44,70 µs |
| **50 MiB linha única:** scroll col 25.000.000 `viewport_into` | 5.000 | **1,10 µs** | 1,10 µs | **1,10 µs** | 1,20 µs | 50,30 µs |
| **50 MiB linha única:** toggle soft-wrap + viewport | 1.000 | **19,31 µs** | 23,90 µs | **28,11 µs** | 61,50 µs | 82,75 µs |
| `undo` unitário (50k ops, histórico coalescido) | 50.000 | **1,30 µs** | 2,10 µs | 4,30 µs | 6,30 µs | 311,81 µs |
| `redo` unitário (50k ops, histórico coalescido) | 50.000 | **1,20 µs** | 1,40 µs | 1,80 µs | 3,10 µs | 252,03 µs |

---

## 7. Orçamentos-Alvo contra Regressões Futuras

Qualquer PR em `crates/koda-text` deve preservar os seguintes limites de referência (em hardware equivalente):

1. **Zero alocações na heap** (`dhat_zero_alloc`) em `byte_to_point`, `byte_to_point_utf16` e `DisplayMap::viewport_into` em cache quente.
2. **Abertura + 1º viewport Tier 2 em 5M linhas:** `p99 < 25 ms` (baseline: `14,21 ms`).
3. **Scroll horizontal em linha única de 50 MiB (col 25M):** `p99 < 5 µs` (baseline: `1,10 µs`).
4. **Toggle soft-wrap + viewport em linha única de 50 MiB:** `p99 < 100 µs` (baseline: `28,11 µs`).
5. **Edição dispersa unitária (100k ops):** `p99 < 25 µs` (baseline: `9,10 µs`).
6. **Delta de RSS em arquivo de 520 MiB no Tier 2 (após abertura, indexação e edições):** `< 48 MiB` (baseline: `+2,63 MiB`, pico total `13,87 MiB`).
