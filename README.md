# koda-edit

Um editor de texto e código open-source, extremamente leve, modular e *privacy-first*, construído em Rust sobre uma *Text Engine* headless de alta performance (**`koda-text`**).

---

## Filosofia

- **Headless Engine First:** o núcleo de manipulação de texto (`koda-text`) é projetado como uma biblioteca/framework independente, com zero dependências de UI, GPU ou sistema de janelas.
- **Leveza e previsibilidade:** foco em localidade de cache, complexidade assintótica rigorosa ($O(\log N)$ para edição e $O(\log N + W_{\text{viewport}})$ para layout 2D) e controle explícito de alocações.
- **Segurança de memória sem atalhos:** Rust idiomático, zero `mmap` exposto como `&[u8]` no core e invariantes críticos verificados em tempo de compilação.
- **Privacy-First:** 100% local, zero telemetria, zero conexões de rede ocultas.

---

## Arquitetura do Workspace

```text
koda-edit/
├── Cargo.toml                 # Workspace root (resolver = "2", perfis release e bench)
├── AGENTS.md                  # Governança arquitetural, invariantes e anti-patterns
├── README.md                  # Visão geral e roadmap
├── LICENSE                    # MIT
├── crates/
│   └── koda-text/             # Text Engine headless (núcleo reutilizável)
│       ├── Cargo.toml
│       ├── src/
│       │   ├── lib.rs
│       │   ├── tree/          # B+ Tree Dual-Tier, TextSummary (40 B), nós separados
│       │   ├── storage/       # Tier 1 RAM, Tier 2 I/O posicional + LRU Page Cache
│       │   ├── unicode/       # Kernels SWAR/SIMD e cursor de grapheme clusters
│       │   ├── edit/          # SelectionSet, Transaction, ChangeSet, History, TextEditEvent
│       │   └── layout/        # DisplayMap, TabMap, WrapMap, Viewport2D, TextMeasurer
│       └── benches/           # Suíte de benchmarks (divan, hdrhistogram, dhat)
└── docs/
    └── architecture/
        └── ADR-001-text-engine-core.md
```

Crates futuros (`koda-render`, `koda-lsp`, `koda-app`) serão adicionados ao workspace consumindo `koda-text` sem acoplamento reverso.

---

## Garantias Técnicas do `koda-text`

- **Coordenada canônica:** `ByteOffset(usize)` em UTF-8 válido.
- **B+ Tree Dual-Tier:** `Arc<InternalNode>` e `Arc<LeafNode>` separados (sem *enum bloat*), com integridade garantida de sequências UTF-8 multibyte e pares CRLF (`\r\n`) nas fronteiras de folhas.
- **Tier 2 seguro:** leitura sob demanda de arquivos grandes via I/O posicional (`read_at`/`seek_read`) + LRU Page Cache.
- **Orçamento de cache validado em compilação:** `TextSummary` = **40 B** e `FilePiece` = **56 B**.
- **Virtualização 2D:** projeção visual (`DisplayMap` / `Viewport2D`) sem materialização horizontal ilimitada.
- **Concorrência e histórico:** snapshots CoW (`Arc`) efêmeros em $O(1)$ e Undo/Redo via `ChangeSet` invertível em árvore de revisões.

Consulte [ADR-001-text-engine-core.md](docs/architecture/ADR-001-text-engine-core.md) e [AGENTS.md](AGENTS.md) para os detalhes arquiteturais completos.

---

## Roadmap

1. **Fase 0 — Fundação (atual):** inicialização do repositório, workspace Cargo, governança (`AGENTS.md`), ADRs e curadoria de skills.
2. **Fase 1 — `koda-text` Storage, Unicode & Tree:** `TextSummary`, kernels SWAR/SIMD, B+ Tree Dual-Tier (Tier 1 + Tier 2 com LRU Page Cache) e testes baseados em propriedades.
3. **Fase 2 — Edição, Histórico e Virtualização 2D:** `SelectionSet`, `Transaction`, `ChangeSet`, `History`, `TextEditEvent`, `DisplayMap` e `TextMeasurer`.
4. **Fase 3 — Benchmarks e Profiling:** suíte com `divan`, `hdrhistogram` (latências p99/p99.9) e `dhat` (alocações).
5. **Fase 4 — Ecossistema do Editor:** `koda-lsp`, `koda-render` e `koda-app` sobre a API estável do `koda-text`.

---

## Desenvolvimento

Requisitos: Rust `1.85+` (edition `2024`).

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

---

## Licença

Distribuído sob a licença **MIT**. Veja [LICENSE](LICENSE) para mais informações.
