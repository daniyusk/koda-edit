//! Operações de *source control* (painel Git): status com índice e worktree
//! separados, branches, stage/unstage, commit, diffs e histórico paginado com
//! grafo topológico.
//!
//! Toda operação passa por [`crate::build_hardened_git_args`] e falha fechada com
//! [`crate::GitError::WorkspaceUntrusted`] fora de `GitTrust::Trusted`.

mod graph;
mod ops;
mod parse;

pub use graph::{
    GRAPH_DOWN, GRAPH_LEFT, GRAPH_RIGHT, GRAPH_UP, GraphRow, GraphState, MAX_GRAPH_LANES,
};
pub use ops::{DEFAULT_MAX_DIFF_OUTPUT_BYTES, ScmDiffText};
pub use parse::{parse_branch_refs, parse_commit_files, parse_log_records, parse_scm_status};

/// Estado de um arquivo alterado, com colunas `X` (índice) e `Y` (worktree) separadas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmFileStatus {
    /// Caminho relativo à raiz da worktree (separador `/`).
    pub path: String,
    /// Caminho original em renomeações/cópias.
    pub orig_path: Option<String>,
    /// Código `X` do porcelain v2 (`b'.'` quando inalterado no índice).
    pub index: u8,
    /// Código `Y` do porcelain v2 (`b'.'` quando inalterado na worktree).
    pub worktree: u8,
    /// Classe do registro.
    pub kind: ScmFileKind,
}

impl ScmFileStatus {
    /// Possui alteração registrada no índice (seção *Staged*).
    #[must_use]
    pub fn is_staged(&self) -> bool {
        self.kind == ScmFileKind::Tracked && self.index != b'.'
    }

    /// Possui alteração não registrada na worktree (seção *Changes*).
    #[must_use]
    pub fn is_unstaged(&self) -> bool {
        self.kind == ScmFileKind::Tracked && self.worktree != b'.'
    }
}

/// Classe de registro do `git status --porcelain=v2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScmFileKind {
    /// Arquivo rastreado (registros `1` e `2`).
    Tracked,
    /// Arquivo não rastreado (`?`).
    Untracked,
    /// Conflito de merge não resolvido (`u`).
    Conflict,
}

/// Status completo do repositório para o painel Git.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScmStatus {
    /// Branch ativa ou `HEAD` destacado.
    pub head: Option<crate::GitHeadInfo>,
    /// OID completo de `HEAD` (`None` em repositório sem commits).
    pub head_oid: Option<String>,
    /// Upstream configurado (ex.: `origin/main`).
    pub upstream: Option<String>,
    /// Commits locais à frente do upstream.
    pub ahead: u32,
    /// Commits do upstream ainda não integrados.
    pub behind: u32,
    /// Arquivos alterados, na ordem do `git status`.
    pub files: Vec<ScmFileStatus>,
}

impl ScmStatus {
    /// Projeta o status detalhado do painel SCM no formato compacto de máscaras
    /// (`file_masks` / `dir_masks`) consumido pelo File Explorer e pela barra de status,
    /// permitindo reutilizar uma única execução de `git status --porcelain=v2`.
    #[must_use]
    pub fn to_git_status_result(&self) -> crate::GitStatusResult {
        use std::path::Path;

        use crate::cli_backend::{record_status_with_ancestors, xy_bytes_to_git_mask};
        use crate::{GIT_STATUS_CONFLICT, GIT_STATUS_RENAMED, GIT_STATUS_UNTRACKED};

        let mut result = crate::GitStatusResult {
            head: self.head.clone(),
            head_oid: self.head_oid.clone(),
            ..crate::GitStatusResult::default()
        };
        for f in &self.files {
            match f.kind {
                ScmFileKind::Tracked => {
                    let mut mask = xy_bytes_to_git_mask(f.index, f.worktree);
                    if f.orig_path.is_some() {
                        mask |= GIT_STATUS_RENAMED;
                    }
                    record_status_with_ancestors(&mut result, Path::new(&f.path), mask);
                }
                ScmFileKind::Conflict => {
                    record_status_with_ancestors(
                        &mut result,
                        Path::new(&f.path),
                        GIT_STATUS_CONFLICT,
                    );
                }
                ScmFileKind::Untracked => {
                    let trimmed = f.path.trim_end_matches('/');
                    record_status_with_ancestors(
                        &mut result,
                        Path::new(trimmed),
                        GIT_STATUS_UNTRACKED,
                    );
                }
            }
        }
        result
    }
}

/// Referência de branch local ou remota.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmBranch {
    /// Nome curto (`main`, `origin/main`).
    pub name: String,
    /// Branch remota (`refs/remotes/*`).
    pub is_remote: bool,
    /// Branch atualmente em `HEAD`.
    pub is_head: bool,
    /// Upstream configurado, se houver.
    pub upstream: Option<String>,
    /// Commits à frente do upstream.
    pub ahead: u32,
    /// Commits atrás do upstream.
    pub behind: u32,
    /// Hash abreviado do commit da ponta.
    pub short_oid: String,
    /// Assunto do commit da ponta.
    pub subject: String,
}

/// Commit retornado por uma página de `git log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmCommit {
    /// OID completo.
    pub oid: String,
    /// OIDs completos dos pais (vazio na raiz ou na fronteira de um clone raso).
    pub parents: Vec<String>,
    /// Decorações (`HEAD -> main, origin/main, tag: v1`).
    pub refs: String,
    /// Nome do autor.
    pub author: String,
    /// Timestamp UNIX do autor.
    pub time: i64,
    /// Assunto do commit.
    pub subject: String,
}

impl ScmCommit {
    /// Hash abreviado de 7 caracteres.
    #[must_use]
    pub fn short_oid(&self) -> &str {
        self.oid.get(..7).unwrap_or(&self.oid)
    }
}

/// Arquivo alterado por um commit (`diff-tree --name-status`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmCommitFile {
    /// Letra de status (`A`, `M`, `D`, `R`, `C`, `T`).
    pub status: u8,
    /// Caminho relativo após o commit.
    pub path: String,
    /// Caminho anterior em renomeações/cópias.
    pub orig_path: Option<String>,
}

/// Lado de comparação de um diff de arquivo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScmDiffTarget {
    /// Índice ↔ worktree (`git diff`).
    WorkingTree,
    /// `HEAD` ↔ índice (`git diff --cached`).
    Index,
    /// `HEAD` ↔ worktree (`git diff HEAD`).
    Head,
    /// Arquivo não rastreado contra vazio (`git diff --no-index`).
    Untracked,
    /// Alterações introduzidas por um commit (`git show`, primeiro pai em merges).
    Commit(String),
}

/// Consulta paginada de histórico.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScmLogQuery {
    /// Revisão de partida (branch/ref); `None` = `HEAD`. `Some("--all")` não é aceito:
    /// use [`ScmLogQuery::all_refs`].
    pub rev: Option<String>,
    /// Inclui todas as referências (`--all`).
    pub all_refs: bool,
    /// Restringe a commits que tocam este caminho relativo.
    pub path: Option<String>,
    /// Commits já carregados (paginação).
    pub skip: usize,
    /// Tamanho da página.
    pub limit: usize,
}
