# Benchmarks do `koda-text`

Este diretório abrigará a suíte de benchmarks e medição de alocação da engine:

- **Micro/macro benchmarks:** `divan`
- **Distribuição de latência (p50/p99/p99.9):** `hdrhistogram`
- **Contagem e perfil de alocações de heap:** `dhat`

Os perfis de compilação de benchmark já estão configurados na raiz (`[profile.bench]` herdando `release` com `debug = "line-tables-only"`).

Execução futura:

```bash
cargo bench -p koda-text
```
