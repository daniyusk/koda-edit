//! `koda-git` — Integração Git headless e *fail-closed* do `koda-edit`.
//!
//! Construído exclusivamente sobre [`koda_text`] e [`imara_diff`], isola:
//! - leitura passiva de `.git/HEAD` em Rust puro em `TrustState::Restricted` e
//!   `TrustState::StaleConfig`, sem jamais executar o binário `git` nem ler `.git/config`;
//! - execução endurecida de subprocessos `git` em `TrustState::Trusted` com
//!   `--no-optional-locks`, `--no-pager`, `-c core.fsmonitor=false`,
//!   `-c core.hooksPath=/dev/null`, `-c diff.autoRefreshIndex=false`,
//!   `-c safe.bareRepository=explicit`, `-c protocol.allow=never`,
//!   `-c hook.post-index-change.enabled=false`, `--no-ext-diff`, `--no-textconv`
//!   e proibição absoluta de `--filters` no `git cat-file`;
//! - `GitHunkIndex` dedicado (`GitHunk` = 16 B) fora da `MarkTree` e cache LRU efêmero
//!   de blame, protegidos pelo portão $O(1)$ de `TextSummary` (`<= 4 MiB`,
//!   `longest_row_bytes <= 32 KiB`).
//!
//! Nunca introduza dependências de UI, janela, GPU, `koda-core`, `koda-render`,
//! `koda-app`, `libgit2`/`git2`, `gix` ou runtimes async (`tokio`/`smol`) neste crate.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-006-git-folding-filetree.md`
//! para os invariantes arquiteturais obrigatórios da Fase 6A.
