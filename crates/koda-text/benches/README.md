# Benchmarks e Validação de Memória do `koda-text`

Suíte reproduzível de benchmarks, distribuição de latência de cauda, medição de RSS real e validação de zero alocações na heap para o núcleo `koda-text`.

## Estrutura

| Arquivo | Ferramenta | Papel |
| :--- | :--- | :--- |
| `benches/fixtures.rs` | PRNG `SplitMix64` (seed fixa) | Gerador determinístico de fixtures verticais (10k–5M linhas LF/CRLF), linhas gigantes (10/50 MiB), estresse Unicode (ASCII, latim, CJK, emojis ZWJ), arquivo Tier 2 de 520 MiB em disco, trace de 100k edições dispersas e 100 cursores simultâneos |
| `benches/engine_benchmarks.rs` | `divan` + `AllocProfiler` | Throughput, tempos (fastest/median/mean/slowest) e contagem/bytes de alocação por operação nos 5 eixos arquiteturais |
| `benches/latency_and_rss.rs` | `hdrhistogram` + API nativa de RSS | Registro de amostras individuais em nanossegundos (**p50, p95, p99, p99.9, max**, nunca promediando percentis) e RSS real do processo antes/depois de abrir e editar 520 MiB no Tier 2 |
| `tests/dhat_zero_alloc.rs` | `dhat` (`#[global_allocator]`) | Teste de integração garantindo **0 blocos / 0 bytes** alocados na heap em cache quente para `Viewport2D` (`viewport_into`) e conversões `byte_to_point` / `byte_to_point_utf16` |

## Comandos de Execução

```bash
# Suíte completa de benchmarks (divan + HdrHistogram/RSS)
cargo bench --workspace

# Apenas micro/macro benchmarks divan (com AllocProfiler)
cargo bench -p koda-text --bench engine_benchmarks

# Apenas harness de latência de cauda (HdrHistogram) e RSS real em 520 MiB
cargo bench -p koda-text --bench latency_and_rss

# Validação de zero alocações na heap (dhat)
cargo test -p koda-text --test dhat_zero_alloc
```

Os resultados de referência (linha de base v0.1) estão documentados em [`docs/benchmarks/baseline-v0.1.md`](../../../docs/benchmarks/baseline-v0.1.md).
