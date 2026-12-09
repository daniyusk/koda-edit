//! `koda-git` — Integração Git headless e *fail-closed* do `koda-edit`.
//!
//! Construído exclusivamente sobre [`koda_text`] e [`imara_diff`], isola:
//! - leitura passiva de `.git/HEAD` em Rust puro em `GitTrust::Restricted`,
//!   sem jamais executar o binário `git` nem ler `.git/config`;
//! - execução endurecida de subprocessos `git` em `GitTrust::Trusted` com
//!   `--no-optional-locks`, `--no-pager`, `-c core.fsmonitor=false`,
//!   `-c core.hooksPath=/dev/null`, `-c diff.autoRefreshIndex=false`,
//!   `-c safe.bareRepository=explicit`, `-c protocol.allow=never`,
//!   `-c hook.post-index-change.enabled=false`, `-c diff.external=`,
//!   `--no-ext-diff`/`--no-textconv` e proibição absoluta de `--filters` no `git cat-file`;
//! - [`GitHunkIndex`] dedicado ([`GitHunk`] = 16 B) fora da `MarkTree`,
//!   motor zero-copy `imara-diff 0.2.0` com normalização CRLF e cache LRU efêmero
//!   de blame (128 entradas/buffer), protegidos pelo portão `O(1)` de `TextSummary`
//!   (`<= 4 MiB`, `longest_row_bytes <= 32 KiB`).
//!
//! Nunca introduza dependências de UI, janela, GPU, `koda-core`, `koda-render`,
//! `koda-app`, `libgit2`/`git2`, `gix` ou runtimes async (`tokio`/`smol`) neste crate.

#![forbid(unsafe_code)]

pub mod backend;
pub mod blame_cache;
pub mod cli_backend;
pub mod diff_gutter;
pub mod passive;
pub mod scm;
pub mod types;

pub use backend::VcsBackend;
pub use blame_cache::{BlameLruCache, DEFAULT_BLAME_CACHE_CAPACITY};
pub use cli_backend::{
    HARDENED_GLOBAL_FLAGS, HardenedGitCliBackend, build_hardened_git_args, parse_blame_porcelain,
    parse_porcelain_v2_z,
};
pub use diff_gutter::compute_gutter_diff;
pub use koda_process::IsolatedChild;
pub use passive::{discover_git_root, parse_head_content, read_head_passive};
pub use types::{
    BINARY_PROBE_BYTES, BaseBlob, DEFAULT_MAX_GIT_DIFF_BYTES, DEFAULT_MAX_GIT_DIFF_LINE_BYTES,
    GIT_STATUS_ADDED, GIT_STATUS_CONFLICT, GIT_STATUS_DELETED, GIT_STATUS_MODIFIED,
    GIT_STATUS_RENAMED, GIT_STATUS_UNTRACKED, GitBlameInfo, GitError, GitHeadInfo, GitHunk,
    GitHunkIndex, GitHunkKind, GitLimits, GitStatusResult, GitTrust, RepoLocation,
};
