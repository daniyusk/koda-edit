//! Protocolo do painel Git (*source control*) entre o núcleo e o worker `koda-git`.
//!
//! Tipos próprios do núcleo (sem depender de `koda-git`): o runtime converte as
//! estruturas do backend endurecido nestes valores antes de entregá-los via
//! [`crate::InputEvent::Scm`].

use compact_str::CompactString;

use crate::git::GitHeadInfo;

/// Colunas máximas do grafo de histórico (espelha `koda_git::scm::MAX_GRAPH_LANES`).
pub const SCM_GRAPH_LANES: usize = 12;
/// Conexão do grafo com a linha de cima.
pub const SCM_GRAPH_UP: u8 = 1 << 0;
/// Conexão do grafo com a linha de baixo.
pub const SCM_GRAPH_DOWN: u8 = 1 << 1;
/// Conexão do grafo com a coluna à esquerda.
pub const SCM_GRAPH_LEFT: u8 = 1 << 2;
/// Conexão do grafo com a coluna à direita.
pub const SCM_GRAPH_RIGHT: u8 = 1 << 3;

/// Comparação exibida por um diff de arquivo.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScmDiffKind {
    /// Índice ↔ worktree (alterações não staged).
    WorkingTree,
    /// `HEAD` ↔ índice (alterações staged).
    Index,
    /// `HEAD` ↔ worktree.
    Head,
    /// Arquivo não rastreado.
    Untracked,
    /// Alterações de um commit (OID completo).
    Commit(CompactString),
}

impl ScmDiffKind {
    /// Rótulo curto para títulos de aba.
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::WorkingTree => "Working Tree",
            Self::Index => "Staged",
            Self::Head => "HEAD",
            Self::Untracked => "Untracked",
            Self::Commit(oid) => oid.get(..7).unwrap_or(oid),
        }
    }
}

/// Consulta paginada de histórico.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScmLogFilter {
    /// Branch/ref de partida (`None` = todas as referências).
    pub rev: Option<CompactString>,
    /// Caminho do arquivo (absoluto ou relativo à raiz do repositório).
    pub path: Option<CompactString>,
}

/// Pedido ao worker Git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScmRequest {
    /// Recarrega o status do painel.
    Refresh,
    /// `git add -A -- paths`.
    Stage(Vec<CompactString>),
    /// Apply a change to the index, forward or in reverse.
    ApplyHunk {
        /// Single unified patch.
        patch: String,
        /// True for stage, false for unstage.
        stage: bool,
    },
    /// Remove `paths` do índice.
    Unstage(Vec<CompactString>),
    /// Commit das alterações staged.
    Commit {
        /// Mensagem completa (assunto + corpo).
        message: String,
    },
    /// Lista branches locais e remotas.
    Branches,
    /// Troca (ou cria) branch.
    Switch {
        /// Nome da branch (`origin/x` para remotas).
        name: CompactString,
        /// Cria a partir de `HEAD`.
        create: bool,
        /// Branch remota: cria a local de acompanhamento.
        remote: bool,
        /// Guarda alterações (inclusive não rastreadas) antes de trocar.
        stash: bool,
    },
    /// Diff de um arquivo (ou do commit inteiro quando `path == None`).
    Diff {
        /// Comparação.
        kind: ScmDiffKind,
        /// Caminho relativo à raiz do repositório.
        path: Option<CompactString>,
    },
    /// Página de histórico (`skip == 0` reinicia o grafo).
    Log {
        /// Geração da consulta (muda a cada novo filtro/refresh).
        generation: u64,
        /// Filtros por branch/arquivo.
        filter: ScmLogFilter,
        /// Commits já carregados.
        skip: usize,
        /// Tamanho da página.
        limit: usize,
    },
    /// Arquivos alterados por um commit.
    CommitFiles {
        /// OID completo.
        oid: CompactString,
    },
}

/// Classe de uma entrada de status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScmEntryKind {
    /// Arquivo rastreado.
    Tracked,
    /// Não rastreado.
    Untracked,
    /// Conflito de merge.
    Conflict,
}

/// Arquivo alterado com códigos `X` (índice) e `Y` (worktree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmFileEntry {
    /// Caminho relativo à raiz do repositório.
    pub path: CompactString,
    /// Caminho anterior em renomeações.
    pub orig_path: Option<CompactString>,
    /// Código `X` (`b'.'` = inalterado).
    pub index: u8,
    /// Código `Y` (`b'.'` = inalterado).
    pub worktree: u8,
    /// Classe.
    pub kind: ScmEntryKind,
}

impl ScmFileEntry {
    /// Possui alteração staged.
    #[must_use]
    pub fn is_staged(&self) -> bool {
        self.kind == ScmEntryKind::Tracked && self.index != b'.'
    }

    /// Possui alteração não staged.
    #[must_use]
    pub fn is_unstaged(&self) -> bool {
        self.kind == ScmEntryKind::Tracked && self.worktree != b'.'
    }
}

/// Status do repositório para o painel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScmStatusSnapshot {
    /// Raiz do repositório (para resolver caminhos relativos).
    pub repo_root: std::path::PathBuf,
    /// Branch ativa ou `HEAD` destacado.
    pub head: Option<GitHeadInfo>,
    /// Repositório possui ao menos um commit.
    pub has_commits: bool,
    /// Upstream (ex.: `origin/main`).
    pub upstream: Option<CompactString>,
    /// Commits à frente do upstream.
    pub ahead: u32,
    /// Commits atrás do upstream.
    pub behind: u32,
    /// Arquivos alterados.
    pub files: Vec<ScmFileEntry>,
}

/// Branch listada no seletor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmBranchEntry {
    /// Nome curto.
    pub name: CompactString,
    /// Branch remota.
    pub is_remote: bool,
    /// Branch atual.
    pub is_head: bool,
    /// Upstream configurado.
    pub upstream: Option<CompactString>,
    /// À frente do upstream.
    pub ahead: u32,
    /// Atrás do upstream.
    pub behind: u32,
    /// Hash abreviado da ponta.
    pub short_oid: CompactString,
    /// Assunto do commit da ponta.
    pub subject: CompactString,
}

/// Linha do grafo de um commit (`Copy`, 15 B).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScmGraphCells {
    /// Coluna do nó.
    pub node: u8,
    /// Colunas ocupadas.
    pub width: u8,
    /// Máscaras `SCM_GRAPH_*` por coluna.
    pub cells: [u8; SCM_GRAPH_LANES],
    /// Commit de merge.
    pub is_merge: bool,
}

/// Commit do histórico com sua linha de grafo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmCommitRow {
    /// OID completo.
    pub oid: CompactString,
    /// Decorações (`HEAD -> main, origin/main`).
    pub refs: CompactString,
    /// Autor.
    pub author: CompactString,
    /// Timestamp UNIX do autor.
    pub time: i64,
    /// Data do autor já formatada (`YYYY-MM-DD`, UTC).
    pub date: CompactString,
    /// Assunto.
    pub subject: CompactString,
    /// Linha do grafo.
    pub graph: ScmGraphCells,
}

impl ScmCommitRow {
    /// Hash abreviado.
    #[must_use]
    pub fn short_oid(&self) -> &str {
        self.oid.get(..7).unwrap_or(&self.oid)
    }
}

/// Arquivo alterado por um commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScmCommitFileEntry {
    /// Letra de status (`A`, `M`, `D`, `R`…).
    pub status: u8,
    /// Caminho relativo.
    pub path: CompactString,
    /// Caminho anterior em renomeações.
    pub orig_path: Option<CompactString>,
}

/// Falha recuperável de uma operação Git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScmFailure {
    /// Workspace em modo restrito (Workspace Trust).
    Restricted,
    /// A pasta aberta não é um repositório Git.
    NoRepository,
    /// Executável `git` não encontrado.
    GitMissing,
    /// Operação falhou (mensagem do git, já resumida).
    Failed(CompactString),
}

impl ScmFailure {
    /// Mensagem curta para a barra de status / painel.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Restricted => "Restricted mode: trust this workspace to use Git",
            Self::NoRepository => "This folder is not a Git repository",
            Self::GitMissing => "Git is not installed or not on PATH",
            Self::Failed(msg) => msg,
        }
    }
}

/// Operação de escrita concluída.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScmWriteOp {
    /// Stage.
    Stage,
    /// Unstage.
    Unstage,
    /// Commit.
    Commit,
    /// Troca/criação de branch.
    Switch,
}

/// Resposta do worker Git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScmResponse {
    /// Status do painel.
    Status(Result<ScmStatusSnapshot, ScmFailure>),
    /// Branches.
    Branches(Result<Vec<ScmBranchEntry>, ScmFailure>),
    /// Resultado de uma escrita (mensagem de sucesso ou falha).
    Write {
        /// Operação.
        op: ScmWriteOp,
        /// Mensagem de sucesso.
        result: Result<CompactString, ScmFailure>,
    },
    /// Diff pronto para abrir em aba somente leitura.
    Diff {
        /// Comparação pedida.
        kind: ScmDiffKind,
        /// Caminho pedido.
        path: Option<CompactString>,
        /// Texto unificado e se foi truncado.
        result: Result<(String, bool), ScmFailure>,
    },
    /// Página de histórico.
    Log {
        /// Geração da consulta respondida.
        generation: u64,
        /// Posição inicial da página.
        skip: usize,
        /// Commits da página (com grafo contínuo entre páginas).
        result: Result<Vec<ScmCommitRow>, ScmFailure>,
        /// Não há mais páginas.
        exhausted: bool,
    },
    /// Arquivos de um commit.
    CommitFiles {
        /// OID pedido.
        oid: CompactString,
        /// Arquivos.
        result: Result<Vec<ScmCommitFileEntry>, ScmFailure>,
    },
}
