//! Pool enxuto de workers OS (`std::thread` + `crossbeam-channel`, zero runtime async).
//!
//! Responsável por executar efeitos colaterais fora da thread principal:
//! - Abertura e salvamento atômico em streaming a partir de [`BufferSnapshot`].
//! - Busca e `Replace All` streaming canceláveis via `AtomicU64` (`search_worker`).
//! - Indexação de workspace (`ignore::WalkParallel`) e filtro fuzzy em 2 estágios
//!   (`frizbee` + folding PT-BR) para Command Palette e Quick Open (`picker`).
//! - Monitoramento de alterações externas via `notify` vigiando estritamente o
//!   **diretório pai**: documentos com debounce de 400 ms e `config.toml` com
//!   debounce de 200 ms + parsing recuperável via `toml-spanner` fora da thread principal.

mod file_tree_worker;
mod format_worker;
#[cfg(feature = "git")]
mod git_worker;
#[cfg(feature = "lsp")]
mod lsp_worker;
mod picker;
mod plugin_worker;
mod search_worker;
mod spill_worker;
#[cfg(feature = "syntax")]
mod syntax_worker;
mod wal;
mod workspace_edit_worker;

pub use plugin_worker::RegisteredPlugin;
pub use wal::{
    FileIntegrityAnchor, OsWalKeyStore, WalEngine, WalKeyStore, WalRecoveryOutcome,
    default_wal_dir, recover_wal_from_file, wal_file_path_for,
};

use core::ops::Range;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender, unbounded};
use koda_core::{
    ConfigDiagnostic, DirEntryData, DocumentId, EditorConfig, FormatTrigger, GitBlameInfo,
    GitHeadInfo, GitHunkIndex, LspContentChange, LspDiagnosticInput, LspPositionEncoding,
    LspRequestKind, LspRequestPayload, LspResourceOp, LspResponsePayload,
    LspServerCapabilitiesSummary, LspTextDocumentEdit, PickerItem, PickerKind, PluginMarkBatch,
    RecoveryMode, TermId, TermViewportSnapshot, TrustState, parse_editor_config_toml,
};
#[cfg(feature = "syntax")]
use koda_core::SyntaxMode;
#[cfg(feature = "git")]
use koda_git::GitTrust;
use koda_plugin::{
    DeclarativeCatalog, FormatterSpec, ResolvedLspServer, WorkspaceTrustState,
    WorkspaceTrustStore,
};
#[cfg(feature = "syntax")]
use koda_syntax::{LanguageRegistration, ParsedTree};
use koda_text::{
    BufferSnapshot, ChangeSet, MatchSpan, OpenConfig, PluginId, TextBuffer, TextEditEvent,
};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::CoalescedWaker;
use crate::ports::{PluginEngineFactory, RuntimePorts, TrashAdapter};
#[cfg(feature = "term")]
use crate::term_hub::{TermJob, run_term_coordinator};
use file_tree_worker::{FileTreeJob, run_file_tree_worker};
use format_worker::{FormatJob, FormatRunTask, run_format_worker};
#[cfg(feature = "git")]
use git_worker::{GitJob, run_git_worker};
#[cfg(feature = "lsp")]
use lsp_worker::{LspJob, run_lsp_bridge};
use picker::{PickerJob, run_picker_worker};
use plugin_worker::{PluginInvokeTask, PluginJob, run_plugin_worker};
use search_worker::{SearchJob, run_search_worker};
use spill_worker::{SpillJob, run_spill_worker};
#[cfg(feature = "syntax")]
use syntax_worker::{SyntaxJob, run_syntax_worker};
use wal::{WalJob, run_wal_worker};
use workspace_edit_worker::{WorkspaceEditJob, run_workspace_edit_worker};

/// Quantidade de threads dedicadas a I/O de abertura e salvamento.
const IO_WORKER_COUNT: usize = 2;

/// Janela de *debounce* para eventos externos de documentos (300–500 ms).
const WATCHER_DEBOUNCE: Duration = Duration::from_millis(400);

/// Janela de *debounce* para recarregamento ao vivo do `config.toml` (200 ms).
const CONFIG_WATCHER_DEBOUNCE: Duration = Duration::from_millis(200);

/// Janela de *debounce* para recarregamento de diretórios expandidos da sidebar (150 ms).
const TREE_WATCHER_DEBOUNCE: Duration = Duration::from_millis(150);

/// Janela de supressão após salvamento atômico próprio para não disparar falso reload.
const SELF_SAVE_SUPPRESS_WINDOW: Duration = Duration::from_millis(1200);

/// Intervalo de verificação da thread leve de acompanhamento de indexação Tier 2.
const INDEX_PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Diretórios ruidosos ignorados pelo watcher do diretório pai.
const IGNORED_PATH_COMPONENTS: &[&str] = &[".git", "target", "node_modules"];

/// Trabalho submetido pela thread principal ao [`WorkerHub`].
#[derive(Debug)]
pub enum WorkerJob {
    /// Abre um arquivo em disco (Tier 1 ou Tier 2) via `TextBuffer::open_file`.
    OpenFile {
        /// Caminho do arquivo a ser aberto.
        path: PathBuf,
    },
    /// Recarrega um documento já aberto após modificação externa confirmada.
    ReloadFile {
        /// Documento destino.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
    },
    /// Grava atomicamente em streaming um [`BufferSnapshot`] imutável.
    SaveSnapshot {
        /// Documento de origem.
        doc_id: DocumentId,
        /// Caminho de destino.
        path: PathBuf,
        /// Snapshot CoW (`Arc`) capturado em `O(1)` na thread principal.
        snapshot: BufferSnapshot,
        /// Revisão monotônica associada ao snapshot.
        rev: u64,
    },
    /// Registra o diretório pai de um documento no watcher `notify`.
    WatchParentDir {
        /// Documento monitorado.
        doc_id: DocumentId,
        /// Diretório pai vigiado (`RecursiveMode::NonRecursive`).
        parent_dir: PathBuf,
        /// Nome do arquivo filtrado dentro de `parent_dir`.
        file_name: CompactString,
    },
    /// Registra o diretório pai de `config.toml` no watcher `notify` (debounce 200 ms).
    WatchConfig {
        /// Diretório pai vigiado (`RecursiveMode::NonRecursive`).
        parent_dir: PathBuf,
        /// Nome do arquivo de configuração (`"config.toml"`).
        file_name: CompactString,
    },
    /// Lê e valida `config.toml` fora da thread principal (ex.: no startup).
    LoadConfig {
        /// Caminho completo do `config.toml`.
        path: PathBuf,
    },
    /// Dispara busca streaming cancelável sobre `snapshot`.
    StartSearch {
        /// Geração monotônica (gravada imediatamente em `active_search_gen`).
        generation: u64,
        /// Documento pesquisado.
        doc_id: DocumentId,
        /// Snapshot imutável `Arc` CoW.
        snapshot: BufferSnapshot,
        /// Padrão literal ou regex.
        pattern: String,
        /// Sensibilidade a maiúsculas.
        case_sensitive: bool,
        /// Modo regex.
        use_regex: bool,
        /// Teto de matches materializados.
        max_matches: usize,
    },
    /// Cancela busca em andamento avançando `active_search_gen`.
    CancelSearch {
        /// Nova geração mínima válida.
        generation: u64,
    },
    /// Dispara `Replace All` (atômico via `ChangeSet` ou streaming Tier 2 em arquivo temporário).
    StartReplaceAll {
        /// Geração monotônica.
        generation: u64,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada do documento.
        doc_rev: u64,
        /// Snapshot imutável `Arc` CoW.
        snapshot: BufferSnapshot,
        /// Padrão literal ou regex.
        pattern: String,
        /// Substituição literal ou template regex.
        replacement: String,
        /// Sensibilidade a maiúsculas.
        case_sensitive: bool,
        /// Modo regex.
        use_regex: bool,
        /// Orçamento de materialização em RAM antes de streaming em disco.
        ram_budget_bytes: usize,
    },
    /// Define a raiz do workspace para indexação `ignore::WalkParallel`.
    SetWorkspaceRoot {
        /// Diretório raiz do workspace.
        root: PathBuf,
    },
    /// Solicita filtragem fuzzy em 2 estágios (`frizbee`) para Command Palette / Quick Open.
    FilterPicker {
        /// Geração da consulta.
        generation: u64,
        /// Modalidade do picker.
        kind: PickerKind,
        /// Consulta do usuário.
        query: String,
        /// Quantidade máxima de itens com `MatchIndices`.
        max_visible: usize,
    },
    /// Solicita análise sintática incremental (ou inicial) em `koda-syntax-worker`.
    UpdateSyntax {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Caminho do arquivo para resolução da gramática.
        path: PathBuf,
        /// Revisão monotônica associada a `snapshot`.
        rev: u64,
        /// Snapshot imutável `O(1)` (`Arc` CoW).
        snapshot: BufferSnapshot,
        /// Eventos incrementais emitidos desde a revisão anterior.
        edits: Vec<TextEditEvent>,
        /// Força parse completo sem reaproveitar árvore anterior.
        full_reparse: bool,
        /// Limite máximo de bytes da Camada 1.
        max_bytes: usize,
        /// Limite máximo da maior linha da Camada 1.
        max_line_bytes: usize,
    },
    /// Fecha o estado sintático de um documento removido no worker.
    CloseSyntax {
        /// Documento removido.
        doc_id: DocumentId,
    },
    /// **Camada 6:** envia uma [`ParsedTree`] substituída pela UI para `drop` na thread worker.
    #[cfg(feature = "syntax")]
    DropSyntaxTree(ParsedTree),
    /// Abre (iniciando o servidor sob demanda) um documento no supervisor LSP.
    LspOpen {
        /// Documento aberto.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
        /// Identificador canônico de linguagem LSP.
        language_id: CompactString,
        /// Versão inicial `lsp_version`.
        lsp_version: i32,
        /// Snapshot CoW $O(1)$ (`Arc`).
        snapshot: BufferSnapshot,
    },
    /// Envia alterações incrementais/integrais (`didChange`) ao servidor LSP.
    LspDidChange {
        /// Documento editado.
        doc_id: DocumentId,
        /// Nova versão `lsp_version`.
        lsp_version: i32,
        /// Alterações em ordem decrescente de offset.
        changes: Vec<LspContentChange>,
        /// Snapshot CoW $O(1)$ pós-edição.
        snapshot: BufferSnapshot,
    },
    /// Notifica o servidor LSP sobre salvamento em disco (`didSave`).
    LspDidSave {
        /// Documento salvo.
        doc_id: DocumentId,
    },
    /// Fecha o documento no servidor LSP (`didClose`).
    LspClose {
        /// Documento fechado ou bloqueado pelo portão Tier 2.
        doc_id: DocumentId,
    },
    /// Dispara uma requisição interativa LSP após a barreira causal.
    LspRequest {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Versão causal sincronizada.
        lsp_version: i32,
        /// Geração monotônica.
        generation: u64,
        /// Categoria da requisição.
        kind: LspRequestKind,
        /// Carga tipada da requisição.
        payload: LspRequestPayload,
    },
    /// Cancela uma requisição interativa em voo (`$/cancelRequest`).
    LspCancel {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Categoria cancelada.
        kind: LspRequestKind,
        /// Geração a cancelar.
        generation: u64,
    },
    /// Estágio 1 do `WorkspaceEdit` transacional (arquivos fechados + validação estrutural).
    PrepareWorkspaceEdit {
        /// Identificador único da transação.
        tx_id: u64,
        /// Codificação de coluna dos intervalos.
        encoding: LspPositionEncoding,
        /// Edições em arquivos fechados.
        closed_edits: Vec<LspTextDocumentEdit>,
        /// Operações estruturais (`CreateFile`/`RenameFile`/`DeleteFile`).
        resource_ops: Vec<LspResourceOp>,
    },
    /// Estágio 2 do `WorkspaceEdit` transacional (promoção atômica em disco).
    CommitWorkspaceEdit {
        /// Identificador da transação preparada.
        tx_id: u64,
    },
    /// Aborta uma transação preparada limpando arquivos temporários irmãos.
    AbortWorkspaceEdit {
        /// Identificador da transação a abortar.
        tx_id: u64,
    },
    /// Avalia o estado SHA-256 de *Workspace Trust* e carrega o catálogo declarativo Nível 0.
    EvaluateWorkspaceTrust {
        /// Diretório raiz do workspace aberto.
        workspace_root: PathBuf,
    },
    /// Executa `:workspace-trust` gravando `<sha256>.toml` fora do repositório e recarregando extensões.
    TrustWorkspace {
        /// Diretório raiz do workspace a aprovar.
        workspace_root: PathBuf,
    },
    /// Executa `:workspace-untrust` removendo `<sha256>.toml` e bloqueando recursos locais.
    UntrustWorkspace {
        /// Diretório raiz do workspace a revogar.
        workspace_root: PathBuf,
    },
    /// Registra dinamicamente pacotes de linguagem no `koda-syntax-worker`.
    #[cfg(feature = "syntax")]
    RegisterSyntaxLanguages {
        /// Pacotes resolvidos a registrar no `HybridGrammarProvider`.
        languages: Vec<LanguageRegistration>,
    },
    /// Registra servidores LSP declarativos `[lsp.<id>]` no `koda-lsp-bridge`.
    RegisterLspServers {
        /// Servidores declarativos (já filtrados quanto a `highlights_only`).
        servers: Vec<ResolvedLspServer>,
    },
    /// Atualiza o estado do portão de *Workspace Trust* no `koda-lsp-bridge`.
    SetLspWorkspaceTrust {
        /// Diretório raiz do workspace.
        workspace_root: PathBuf,
        /// `true` apenas quando `TrustState::Trusted`.
        trusted: bool,
    },
    /// Sincroniza comandos declarativos de extensões na Command Palette (`koda-picker-worker`).
    SetExtraPaletteCommands {
        /// Itens prontos para filtragem fuzzy.
        commands: Vec<PickerItem>,
    },
    /// Executa um formatter CLI isolado no `koda-format-worker`.
    FormatCli {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada no instante do disparo.
        expected_rev: u64,
        /// Especificação do formatter CLI a executar.
        spec: Box<FormatterSpec>,
        /// Caminho do arquivo original, se existir.
        file_path: Option<PathBuf>,
        /// Diretório raiz do workspace.
        workspace_root: PathBuf,
        /// Estado de confiança criptograficamente verificado do workspace.
        trust_state: WorkspaceTrustState,
        /// Snapshot CoW `O(1)` (`Arc`).
        snapshot: BufferSnapshot,
        /// Faixa opcional em bytes UTF-8 para `FormatRange`.
        range: Option<Range<usize>>,
        /// Motivo do disparo (`Manual` ou `OnSave`).
        trigger: FormatTrigger,
        /// Teto de bytes aceitos na saída formatada (`2 * max_format_bytes`).
        max_output_bytes: usize,
        /// Timeout rígido em milissegundos.
        timeout_ms: u64,
        /// Largura de tabulação (para eventual fallback LSP).
        tab_size: u8,
        /// Preferência por espaços (para eventual fallback LSP).
        insert_spaces: bool,
    },
    /// Cancela imediatamente qualquer formatação CLI em andamento para `doc_id`.
    CancelFormat {
        /// Documento cuja formatação deve ser cancelada.
        doc_id: DocumentId,
    },
    /// Dispara `textDocument/formatting` / `rangeFormatting` em fallback via `koda-lsp-bridge`.
    LspFormatFallback {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada no instante do disparo.
        expected_rev: u64,
        /// Faixa opcional em bytes UTF-8 para `rangeFormatting`.
        range: Option<Range<usize>>,
        /// Motivo do disparo (`Manual` ou `OnSave`).
        trigger: FormatTrigger,
        /// Largura de tabulação (`FormattingOptions.tabSize`).
        tab_size: u8,
        /// Preferência por espaços (`FormattingOptions.insertSpaces`).
        insert_spaces: bool,
    },
    /// Registra os plugins programáveis (`wasm`, `stdio`, `luau`) no `koda-plugin-worker`.
    RegisterPlugins {
        /// Lista de plugins programáveis prontos para execução fora da thread principal.
        plugins: Vec<RegisteredPlugin>,
    },
    /// Executa um comando em plugin Wasm sandboxed fora da thread principal.
    InvokePluginCommand {
        /// Identificador textual da extensão dona do comando.
        plugin_id: CompactString,
        /// Identificador canônico do comando.
        command_id: CompactString,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada do documento no instante da captura do snapshot.
        expected_rev: u64,
        /// Diretório raiz do workspace.
        workspace_root: PathBuf,
        /// Estado de confiança criptograficamente verificado do workspace.
        trust_state: WorkspaceTrustState,
        /// Snapshot CoW `O(1)` (`Arc`).
        snapshot: BufferSnapshot,
        /// Seleções ativas da view focada como pares `(anchor, head)`.
        selections: Vec<(usize, usize)>,
    },
    /// Atualiza a política de confiança do `koda-git-worker` (`false` = Restricted / `true` = Trusted).
    GitSetTrust {
        /// `true` apenas quando `TrustState::Trusted`.
        trusted: bool,
    },
    /// Calcula/atualiza o [`GitHunkIndex`] de `doc_id` fora da thread principal.
    GitRefreshDocument {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
        /// Revisão monotônica associada a `snapshot`.
        rev: u64,
        /// Snapshot CoW `O(1)` (`Arc`).
        snapshot: BufferSnapshot,
        /// Teto de bytes do documento/blob base (`max_git_diff_bytes`).
        max_bytes: usize,
        /// Teto de bytes da maior linha lógica (`max_git_diff_line_bytes`).
        max_line_bytes: usize,
        /// Força releitura do blob base `:0:<path>` via `cat-file`.
        force_reload_base: bool,
    },
    /// Libera caches de blob base e blame LRU ao fechar `doc_id`.
    GitCloseDocument {
        /// Documento fechado.
        doc_id: DocumentId,
    },
    /// Solicita *inline blame* sob demanda no `koda-git-worker`.
    GitRequestBlame {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
        /// Revisão monotônica associada a `snapshot`.
        rev: u64,
        /// Snapshot CoW `O(1)` (`Arc`).
        snapshot: BufferSnapshot,
        /// Linha lógica 0-based consultada.
        line_0based: u32,
    },
    /// Atualiza o status Git do workspace (`git status --porcelain=v2 -z -unormal`).
    GitRefreshStatus,
    /// Inicializa a raiz do Explorador de Arquivos (lendo apenas filhos imediatos via `IncrementalIgnore`).
    FileTreeSetRoot {
        /// Diretório raiz do workspace.
        root: PathBuf,
        /// Indica se a sidebar deve abrir visível automaticamente.
        open_sidebar: bool,
    },
    /// Lê apenas os filhos imediatos de `path` verificando ciclos de symlink `(dev, ino)`.
    FileTreeReadDir {
        /// Nó diretório alvo na arena `FileTreeState`.
        node_id: u32,
        /// Caminho do diretório em disco.
        path: PathBuf,
        /// Cadeia de identidades `(dev, ino)` ancestrais.
        ancestor_file_ids: Vec<(u64, u64)>,
        /// Geração monotônica para descarte de respostas obsoletas.
        generation: u64,
    },
    /// Registra diretório expandido no watcher adaptativo (`NonRecursive` no Linux / filtro `O(1)` nos demais).
    FileTreeWatchDir {
        /// Diretório expandido.
        path: PathBuf,
    },
    /// Remove diretório recolhido do watcher adaptativo (`unwatch()` imediato no Linux).
    FileTreeUnwatchDir {
        /// Diretório recolhido.
        path: PathBuf,
    },
    /// Cria novo arquivo (`OpenOptions::create_new(true)`).
    FileTreeCreateFile {
        /// Caminho do novo arquivo.
        path: PathBuf,
    },
    /// Cria novo diretório.
    FileTreeCreateDir {
        /// Caminho do novo diretório.
        path: PathBuf,
    },
    /// Renomeia arquivo ou diretório.
    FileTreeRename {
        /// Caminho atual.
        from: PathBuf,
        /// Novo caminho.
        to: PathBuf,
    },
    /// Exclui arquivo ou diretório (`trash::delete` por padrão; `permanent == true` sob dupla confirmação).
    FileTreeDelete {
        /// Caminho alvo.
        path: PathBuf,
        /// `false` = Lixeira do SO (`trash 5.2`); `true` = exclusão permanente.
        permanent: bool,
    },
    /// Inicia uma nova sessão PTY gerenciada pelo `TermHub`.
    TermSpawn {
        /// Identificador da sessão.
        term_id: TermId,
        /// Colunas iniciais.
        cols: u16,
        /// Linhas iniciais.
        rows: u16,
        /// Diretório inicial opcional.
        cwd: Option<PathBuf>,
        /// Shell opcional configurado.
        shell: Option<CompactString>,
        /// Teto rígido de scrollback em bytes (`8 MiB` padrão).
        max_scrollback_bytes: usize,
    },
    /// Encaminha bytes de entrada ao PTY de `term_id`.
    TermInput {
        /// Sessão alvo.
        term_id: TermId,
        /// Bytes crus.
        bytes: Vec<u8>,
    },
    /// Redimensiona PTY e emulador de `term_id`.
    TermResize {
        /// Sessão alvo.
        term_id: TermId,
        /// Colunas.
        cols: u16,
        /// Linhas.
        rows: u16,
    },
    /// Atualiza o deslocamento de scrollback do snapshot de `term_id`.
    TermScroll {
        /// Sessão alvo.
        term_id: TermId,
        /// Deslocamento em linhas acima do fundo.
        scrollback_offset: usize,
    },
    /// Encerra a sessão PTY associada a `term_id`.
    TermClose {
        /// Sessão encerrada.
        term_id: TermId,
    },
    /// Transborda uma revisão fria do `History` para o `BackingStore` AEAD em background.
    SpillHistoryRevision {
        /// Documento dono da revisão.
        doc_id: DocumentId,
        /// Identificador da revisão no `History`.
        rev_id: koda_text::RevisionId,
        /// Época monotônica para proteger contra coalescência concorrente.
        spill_epoch: u64,
        /// Transformação direta.
        changes: ChangeSet,
        /// Transformação inversa.
        inverse: ChangeSet,
    },
    /// Promove um buffer `[untitled] > 64 MiB` para armazenamento Tier 2 cifrado.
    PromoteUntitledBuffer {
        /// Documento `[untitled]` alvo.
        doc_id: DocumentId,
        /// Revisão base capturada no instante do snapshot.
        doc_rev: u64,
        /// Snapshot CoW `O(1)`.
        snapshot: BufferSnapshot,
    },
    /// Atualiza a política opt-in e intervalo de batching do Crash-Recovery WAL.
    WalConfigure {
        /// Política configurada (`Off` | `Keychain` | `Local0600`).
        mode: RecoveryMode,
        /// Intervalo de coalescência em lote em milissegundos (`500..=10_000`).
        flush_interval_ms: u64,
    },
    /// Enfileira um `ChangeSet` aplicado a `doc_id` para flush coalescido em lote no WAL.
    WalAppend {
        /// Documento editado.
        doc_id: DocumentId,
        /// Caminho base do arquivo em disco (`None` para `[untitled]`).
        path: Option<PathBuf>,
        /// Transação aplicada.
        changeset: ChangeSet,
    },
    /// Reseta o WAL de `doc_id` após salvamento atômico limpo em disco.
    WalDocumentSaved {
        /// Documento salvo.
        doc_id: DocumentId,
        /// Novo caminho persistido.
        path: PathBuf,
    },
    /// Remove o WAL efêmero após fechamento limpo do documento.
    WalDocumentClosed {
        /// Documento fechado sem crash.
        doc_id: DocumentId,
    },
    /// Verifica e recupera eventual WAL pendente ao abrir `path`.
    WalRecoverDocument {
        /// Documento aberto.
        doc_id: DocumentId,
        /// Caminho do arquivo base em disco.
        path: PathBuf,
    },
    /// Descarrega imediatamente o lote pendente do WAL (uso exclusivo em testes).
    #[cfg(test)]
    WalFlushNow(crossbeam_channel::Sender<()>),
}

/// Evento assíncrono produzido pelos workers e drenado na thread principal.
#[derive(Debug)]
pub enum WorkerEvent {
    /// Arquivo aberto com sucesso (pronto para exibição imediata; Tier 2 pode continuar indexando).
    FileLoaded {
        /// Caminho do arquivo aberto.
        path: PathBuf,
        /// Buffer carregado (Tier 1 ou Tier 2).
        buffer: TextBuffer,
    },
    /// Recarregamento externo concluído com sucesso.
    FileReloaded {
        /// Documento atualizado.
        doc_id: DocumentId,
        /// Novo conteúdo carregado do disco.
        buffer: TextBuffer,
    },
    /// Progresso incremental ou conclusão da indexação Tier 2 em background.
    IndexingUpdated,
    /// Salvamento atômico em streaming concluído com sucesso.
    SaveCompleted {
        /// Documento salvo.
        doc_id: DocumentId,
        /// Revisão persistida em disco.
        rev: u64,
        /// Nova geração imutável (`G+1`) já 100% indexada em passagem única,
        /// quando o documento usa armazenamento Tier 2 / excede o limiar.
        rebound_buffer: Option<TextBuffer>,
    },
    /// Alteração externa confirmada após debounce no diretório pai.
    ExternalFileChanged {
        /// Documento potencialmente alterado externamente.
        doc_id: DocumentId,
        /// Caminho completo do arquivo alterado.
        path: PathBuf,
    },
    /// Lote progressivo ou final de ocorrências da busca streaming.
    SearchResults {
        /// Geração da busca.
        generation: u64,
        /// Documento pesquisado.
        doc_id: DocumentId,
        /// Ocorrências encontradas.
        matches: Vec<MatchSpan>,
        /// Substitui (`true`) ou anexa (`false`) à lista de matches.
        replace_existing: bool,
        /// Total de ocorrências encontradas.
        total_matches: usize,
        /// Indica truncamento pelo teto `max_matches`.
        truncated: bool,
        /// Indica conclusão da busca.
        finished: bool,
        /// Mensagem de erro, se houver.
        error: Option<CompactString>,
    },
    /// `Replace All` pronto em caminho rápido atômico (`ChangeSet`).
    ReplaceAllReady {
        /// Geração da operação.
        generation: u64,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada do documento.
        doc_rev: u64,
        /// `ChangeSet` completo em passagem única.
        changeset: ChangeSet,
        /// Quantidade de ocorrências substituídas.
        replacement_count: usize,
    },
    /// `Replace All` concluído em streaming para arquivo temporário reaberto em Tier 2
    /// com [`koda_text::TempFileGuard`] RAII embutida no `Arc<Tier2Storage>`.
    ReplaceAllStreamed {
        /// Geração da operação.
        generation: u64,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada do documento.
        doc_rev: u64,
        /// Novo `TextBuffer` Tier 2 (dono automático da limpeza RAII ao descartar).
        buffer: TextBuffer,
        /// Quantidade de ocorrências substituídas.
        replacement_count: usize,
    },
    /// Resultados filtrados pelo worker `frizbee` para Command Palette / Quick Open.
    PickerResults {
        /// Geração da consulta.
        generation: u64,
        /// Modalidade do picker.
        kind: PickerKind,
        /// Itens ordenados com `match_indices`.
        items: Vec<PickerItem>,
        /// Total de candidatos conhecidos.
        total_candidates: usize,
        /// Indica se o indexador `ignore::WalkParallel` ainda está rodando.
        indexing: bool,
    },
    /// Nova `Arc<EditorConfig>` válida recarregada do `config.toml` fora da thread principal.
    ConfigReloaded {
        /// Configuração validada pronta para troca atômica.
        config: Arc<EditorConfig>,
    },
    /// Erros recuperáveis encontrados ao ler/validar `config.toml` (mantém config ativa intacta).
    ConfigError {
        /// Caminho do arquivo de configuração.
        path: PathBuf,
        /// Diagnósticos com linha/coluna exatas.
        diagnostics: Vec<ConfigDiagnostic>,
    },
    /// Análise sintática incremental pronta no worker `koda-syntax`.
    #[cfg(feature = "syntax")]
    SyntaxReady {
        /// Documento analisado.
        doc_id: DocumentId,
        /// Revisão correspondente à CST produzida.
        rev: u64,
        /// Modo sintático resultante (`Active(lang)`, `Plain` ou `PlainLargeFile`).
        mode: SyntaxMode,
        /// Árvore analisada pronta para consultas efêmeras no viewport (ou `None` em modo `Plain`).
        parsed_tree: Option<ParsedTree>,
        /// Faixas dobráveis extraídas via `folds.scm` (fora da thread principal).
        folds: Vec<koda_text::FoldCandidate>,
        /// Duração do parsing em microssegundos (para métricas locais `--metrics`).
        parse_us: u64,
    },
    /// Servidor LSP concluiu `initialize` → `initialized` e negociou encoding.
    LspServerReady {
        /// Identificador lógico do servidor.
        server_id: CompactString,
        /// Linguagens atendidas.
        language_ids: Vec<CompactString>,
        /// Codificação de coluna negociada (`Utf8` ou `Utf16`).
        encoding: LspPositionEncoding,
        /// Capacidades sumarizadas do servidor.
        capabilities: LspServerCapabilitiesSummary,
    },
    /// Diagnósticos publicados por um servidor LSP (`publishDiagnostics`).
    LspDiagnostics {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Servidor emissor.
        server_id: CompactString,
        /// Versão referenciada pelo servidor, se informada.
        version: Option<i32>,
        /// Codificação de coluna usada nas posições.
        encoding: LspPositionEncoding,
        /// Diagnósticos recebidos.
        diagnostics: Vec<LspDiagnosticInput>,
    },
    /// Atualização agregada de progresso (`$/progress`) para a barra de status.
    LspProgress {
        /// Servidor emissor.
        server_id: CompactString,
        /// Texto compacto de status (`None` quando ocioso).
        status_text: Option<CompactString>,
    },
    /// Encerramento ou falha de um servidor LSP.
    LspServerStopped {
        /// Servidor encerrado.
        server_id: CompactString,
        /// Motivo legível.
        reason: CompactString,
    },
    /// Resposta assíncrona a uma requisição interativa LSP.
    LspResponse {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Versão da requisição.
        lsp_version: i32,
        /// Geração da requisição.
        generation: u64,
        /// Categoria da requisição.
        kind: LspRequestKind,
        /// Resposta tipada já desserializada pelo bridge LSP.
        response: LspResponsePayload,
        /// Erro JSON-RPC opcional.
        error: Option<CompactString>,
    },
    /// Solicitação servidor → cliente `workspace/inlayHint/refresh`.
    LspInlayHintRefresh,
    /// Resposta do Estágio 1 de `WorkspaceEdit` em disco.
    WorkspaceEditPrepared {
        /// Identificador da transação.
        tx_id: u64,
        /// Resultado da preparação dos arquivos temporários irmãos.
        result: Result<(), CompactString>,
    },
    /// Resposta do Estágio 2 de `WorkspaceEdit` em disco.
    WorkspaceEditCommitted {
        /// Identificador da transação.
        tx_id: u64,
        /// Total de arquivos promovidos + operações estruturais, ou erro.
        result: Result<usize, CompactString>,
    },
    /// Estado de *Workspace Trust* avaliado ou alterado (`Restricted`, `Trusted`, `StaleConfig`)
    /// juntamente com o catálogo declarativo Nível 0 recarregado sob este nível de confiança.
    WorkspaceTrustAndCatalog {
        /// Diretório raiz do workspace avaliado.
        workspace_root: PathBuf,
        /// Estado de confiança resultante.
        trust_state: TrustState,
        /// Catálogo declarativo carregado (`UserGlobal` + `WorkspaceLocal` se `Trusted`).
        catalog: Box<DeclarativeCatalog>,
    },
    /// Resultado de formatação CLI ou LSP já refinado pelo diff em dois estágios (`imara-diff`).
    FormatCompleted {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada no instante do disparo.
        expected_rev: u64,
        /// Motivo do disparo (`Manual` ou `OnSave`).
        trigger: FormatTrigger,
        /// [`ChangeSet`] atômico pronto para aplicação (`None` = NoOp).
        changeset: Option<ChangeSet>,
        /// Mensagem informativa opcional para a barra de status.
        status_message: Option<CompactString>,
        /// Mensagem de erro/timeout opcional.
        error: Option<CompactString>,
    },
    /// Formatter CLI não foi encontrado no `PATH`; sinaliza ao host tentar fallback LSP.
    FormatFallbackToLsp {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada no instante do disparo.
        expected_rev: u64,
        /// Faixa opcional para `rangeFormatting`.
        range: Option<Range<usize>>,
        /// Motivo do disparo (`Manual` ou `OnSave`).
        trigger: FormatTrigger,
        /// Largura de tabulação.
        tab_size: u8,
        /// Preferência por espaços.
        insert_spaces: bool,
        /// Nome do executável CLI ausente (para diagnóstico se LSP também indisponível).
        missing_cli: CompactString,
    },
    /// Resultado assíncrono produzido pelo `koda-plugin-worker` (`wasmi 2.0.3`).
    PluginResult {
        /// Identificador numérico estável do plugin para isolamento na `MarkTree`.
        plugin_id: PluginId,
        /// Identificador canônico do comando executado.
        command_id: CompactString,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada do documento no instante do disparo.
        expected_rev: u64,
        /// Edições propostas pelo plugin (validadas em `koda-core` antes do commit).
        edits: Vec<(Range<usize>, CompactString)>,
        /// Lote opcional de marcas a gravar na camada isolada do plugin na `MarkTree`.
        marks: Option<PluginMarkBatch>,
        /// Mensagem de resposta opcional gravada via `koda_env::set_response`.
        response_message: Option<CompactString>,
        /// Erro recuperável reportado pelo runtime ou `CapabilityGuard`.
        error: Option<CompactString>,
    },
    /// Atualização passiva de `.git/HEAD` (funciona mesmo em `Restricted`).
    GitHeadUpdated {
        /// Branch ou SHA curto resolvido em Rust puro.
        head: Option<GitHeadInfo>,
    },
    /// Resultado de `git status --porcelain=v2 -z --branch -unormal` com propagação de diretórios.
    GitStatusUpdated {
        /// Branch/HEAD reportado no cabeçalho de status.
        head: Option<GitHeadInfo>,
        /// Máscaras `GIT_STATUS_*` por arquivo relativo.
        file_masks: HashMap<PathBuf, u8>,
        /// Máscaras agregadas (`OR`) por diretório relativo ancestral.
        dir_masks: HashMap<PathBuf, u8>,
    },
    /// Resultado de gutter diffs (`imara-diff 0.2.0`) para `(doc_id, rev)`.
    GitHunksUpdated {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão monotônica correspondente.
        rev: u64,
        /// Novo [`GitHunkIndex`] (ou `None`).
        index: Option<GitHunkIndex>,
    },
    /// Resultado de *inline blame* sob demanda para `(doc_id, rev, line_0based)`.
    GitBlameReady {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão monotônica correspondente.
        rev: u64,
        /// Linha lógica 0-based consultada.
        line_0based: u32,
        /// Metadados de blame resolvidos (ou `None`).
        blame: Option<GitBlameInfo>,
    },
    /// Raiz do Explorador de Arquivos carregada (apenas filhos imediatos).
    FileTreeRootLoaded {
        /// Caminho canônico da raiz.
        root: PathBuf,
        /// Identidade `(dev, ino)` da raiz, se disponível.
        root_file_id: Option<(u64, u64)>,
        /// Filhos imediatos classificados via `IncrementalIgnore`.
        entries: Vec<DirEntryData>,
        /// Indica se a sidebar deve abrir automaticamente.
        open_sidebar: bool,
    },
    /// Filhos imediatos de um diretório expandido carregados.
    FileTreeDirLoaded {
        /// Nó diretório alvo na arena.
        node_id: u32,
        /// Caminho do diretório lido.
        path: PathBuf,
        /// Geração monotônica.
        generation: u64,
        /// Identidade `(dev, ino)` do diretório lido.
        dir_file_id: Option<(u64, u64)>,
        /// Filhos imediatos lidos.
        entries: Vec<DirEntryData>,
        /// `true` se um ciclo `(dev, ino)` foi detectado e bloqueado.
        symlink_cycle: bool,
        /// Erro de I/O, se houver.
        error: Option<CompactString>,
    },
    /// Notificação debounced do watcher de diretórios expandidos alterados.
    FileTreeDirsChanged {
        /// Diretórios expandidos a recarregar.
        dirs: Vec<PathBuf>,
    },
    /// Notificação de `Flag::Rescan` ou edição de `.gitignore`: recarregar apenas diretórios expandidos.
    FileTreeRescanExpanded,
    /// Conclusão de operação de criação/renomeação/exclusão no Explorador.
    FileTreeOpCompleted {
        /// Tipo da operação (`create_file`, `create_dir`, `rename`, `delete_trash`, `delete_permanent`).
        operation: CompactString,
        /// Diretório afetado a recarregar.
        affected_dir: PathBuf,
        /// Caminho criado ou renomeado, se houver.
        created_or_renamed_path: Option<PathBuf>,
        /// Erro reportado, se houver.
        error: Option<CompactString>,
    },
    /// Novo snapshot coalescido da janela visível do terminal `term_id`.
    TermSnapshotUpdated {
        /// Snapshot pronto para renderização zero-alloc.
        snapshot: TermViewportSnapshot,
    },
    /// Notificação de que o processo filho do terminal `term_id` encerrou.
    TermExited {
        /// Terminal encerrado.
        term_id: TermId,
        /// Código de saída retornado pelo processo filho.
        exit_code: Option<i32>,
    },
    /// Resultado assíncrono de colagem externa do clipboard.
    ClipboardPasteReady(crate::ClipboardPasteResult),
    /// Conclusão do transbordo de revisão fria do `History` para o `BackingStore`.
    HistoryRevisionSpilled {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão transbordada.
        rev_id: koda_text::RevisionId,
        /// Época validada contra coalescência concorrente.
        spill_epoch: u64,
        /// Transformação direta apontando para frames do `BackingStore`.
        changes: ChangeSet,
        /// Transformação inversa apontando para frames do `BackingStore`.
        inverse: ChangeSet,
    },
    /// Conclusão da promoção Tier 2 cifrada de um buffer `[untitled] > 64 MiB`.
    UntitledPromoted {
        /// Documento `[untitled]` promovido.
        doc_id: DocumentId,
        /// Revisão base capturada antes da promoção.
        doc_rev: u64,
        /// Novo buffer Tier 2 respaldado pelo `BackingStore`.
        buffer: TextBuffer,
    },
    /// Falha recuperável no worker de spill (`History` ou promoção `[untitled]`).
    HistorySpillFailed {
        /// Documento afetado.
        doc_id: DocumentId,
        /// Revisão que falhou (`None` para promoção `[untitled]`).
        rev_id: Option<koda_text::RevisionId>,
        /// Mensagem descritiva do erro.
        message: String,
    },
    /// Recuperação automática bem-sucedida a partir do Crash-Recovery WAL.
    WalRecovered {
        /// Documento aberto recuperado.
        doc_id: DocumentId,
        /// Caminho do arquivo recuperado.
        path: PathBuf,
        /// Buffer reconstituído com as transações válidas do WAL.
        buffer: TextBuffer,
        /// Quantidade de transações aplicadas na recuperação.
        recovered_records: usize,
    },
    /// WAL descartado por mutação externa (`FileIntegrityAnchor` / `BLAKE3`) ou erro de I/O.
    WalRecoveryRejected {
        /// Caminho do arquivo cujo WAL foi rejeitado.
        path: PathBuf,
        /// Motivo resumido.
        reason: CompactString,
    },
    /// Erro de I/O ou watcher reportado de forma segura sem `panic`.
    IoError {
        /// Operação que falhou (`"open"`, `"reload"`, `"save"`, `"watch"`).
        operation: &'static str,
        /// Caminho relacionado ao erro.
        path: PathBuf,
        /// Mensagem descritiva do erro.
        message: String,
    },
}

enum WatcherCmd {
    WatchDoc {
        doc_id: DocumentId,
        parent_dir: PathBuf,
        file_name: CompactString,
    },
    WatchConfig {
        parent_dir: PathBuf,
        file_name: CompactString,
    },
    WatchWorkspaceTrust {
        workspace_root: PathBuf,
    },
    SetTreeRoot {
        root: PathBuf,
    },
    WatchTreeDir {
        dir: PathBuf,
    },
    UnwatchTreeDir {
        dir: PathBuf,
    },
    Shutdown,
}

/// Mapa compartilhado de salvamentos próprios recentes para supressão de eco no watcher.
type SelfSaveMap = Arc<Mutex<HashMap<PathBuf, Instant>>>;

/// Canal opcional compartilhado com o watcher `notify` para encaminhamento apenas quando
/// o respectivo worker sob demanda já estiver ativo.
type SharedLazyTx<J> = Arc<Mutex<Option<Sender<J>>>>;

/// Slot genérico de worker OS *lazy-spawned* no primeiro uso.
#[derive(Debug)]
struct LazyWorkerSlot<J> {
    tx: Option<Sender<J>>,
    handle: Option<JoinHandle<()>>,
}

impl<J> Default for LazyWorkerSlot<J> {
    fn default() -> Self {
        Self {
            tx: None,
            handle: None,
        }
    }
}

impl<J> LazyWorkerSlot<J> {
    #[cfg(test)]
    #[inline]
    fn is_spawned(&self) -> bool {
        self.handle.is_some()
    }

    fn ensure_spawned(&mut self, spawn_fn: impl FnOnce() -> (Sender<J>, Option<JoinHandle<()>>)) -> Option<&Sender<J>> {
        if self.tx.is_none() {
            let (tx, handle) = spawn_fn();
            self.tx = Some(tx);
            self.handle = handle;
        }
        self.tx.as_ref()
    }
}

#[cfg(feature = "syntax")]
#[derive(Debug, Default)]
struct SyntaxLazyState {
    slot: LazyWorkerSlot<SyntaxJob>,
    pending_languages: Vec<Vec<LanguageRegistration>>,
}

#[derive(Debug, Default)]
struct PickerLazyState {
    slot: LazyWorkerSlot<PickerJob>,
    pending_root: Option<PathBuf>,
    pending_extra_commands: Option<Vec<PickerItem>>,
}

#[cfg(feature = "lsp")]
#[derive(Debug, Default)]
struct LspLazyState {
    slot: LazyWorkerSlot<LspJob>,
    pending_root: Option<PathBuf>,
    pending_servers: Option<Vec<ResolvedLspServer>>,
    pending_trust: Option<(PathBuf, bool)>,
}

#[derive(Debug, Default)]
struct PluginLazyState {
    slot: LazyWorkerSlot<PluginJob>,
    pending_plugins: Option<Vec<RegisteredPlugin>>,
}

#[cfg(feature = "git")]
#[derive(Debug)]
struct GitLazyState {
    slot: LazyWorkerSlot<GitJob>,
    pending_root: Option<PathBuf>,
    pending_trust: GitTrust,
}

#[cfg(feature = "git")]
impl Default for GitLazyState {
    fn default() -> Self {
        Self {
            slot: LazyWorkerSlot::default(),
            pending_root: None,
            pending_trust: GitTrust::Restricted,
        }
    }
}

struct WalLazyState {
    slot: LazyWorkerSlot<WalJob>,
    mode: RecoveryMode,
    flush_interval: Duration,
    wal_dir: PathBuf,
    key_store: Arc<dyn WalKeyStore>,
}

impl std::fmt::Debug for WalLazyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalLazyState")
            .field("slot", &self.slot)
            .field("mode", &self.mode)
            .field("flush_interval", &self.flush_interval)
            .field("wal_dir", &self.wal_dir)
            .finish_non_exhaustive()
    }
}

impl Default for WalLazyState {
    fn default() -> Self {
        Self {
            slot: LazyWorkerSlot::default(),
            mode: RecoveryMode::Off,
            flush_interval: Duration::from_millis(koda_core::DEFAULT_WAL_FLUSH_INTERVAL_MS),
            wal_dir: wal::default_wal_dir(),
            key_store: Arc::new(wal::OsWalKeyStore),
        }
    }
}

/// Pool síncrono de workers OS com encerramento limpo (`RAII`).
///
/// Inicia apenas os workers essenciais (`2× io` + `1× watcher` = 3 threads OS) e
/// realiza *lazy-spawn* no primeiro uso para os workers sob demanda (`search`, `syntax`,
/// `picker`, `lsp`, `ws-edit`, `format`, `plugin`, `git` e `file-tree`).
pub struct WorkerHub {
    io_tx: Option<Sender<WorkerJob>>,
    watch_tx: Option<Sender<WatcherCmd>>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    shutting_down: AtomicBool,
    trash_adapter: Arc<dyn TrashAdapter>,
    plugin_engine_factory: Arc<dyn PluginEngineFactory>,
    search_slot: Mutex<LazyWorkerSlot<SearchJob>>,
    picker_slot: Mutex<PickerLazyState>,
    #[cfg(feature = "syntax")]
    syntax_slot: Mutex<SyntaxLazyState>,
    #[cfg(feature = "lsp")]
    lsp_slot: Mutex<LspLazyState>,
    ws_edit_slot: Mutex<LazyWorkerSlot<WorkspaceEditJob>>,
    format_slot: Mutex<LazyWorkerSlot<FormatJob>>,
    plugin_slot: Mutex<PluginLazyState>,
    #[cfg(feature = "git")]
    git_slot: Mutex<GitLazyState>,
    file_tree_slot: Mutex<LazyWorkerSlot<FileTreeJob>>,
    #[cfg(feature = "term")]
    term_slot: Mutex<LazyWorkerSlot<TermJob>>,
    spill_slot: Mutex<LazyWorkerSlot<SpillJob>>,
    wal_slot: Mutex<WalLazyState>,
    watch_ft_tx: SharedLazyTx<FileTreeJob>,
    #[cfg(feature = "git")]
    watch_git_tx: SharedLazyTx<GitJob>,
    active_search_gen: Arc<AtomicU64>,
    active_picker_gen: Arc<AtomicU64>,
    #[cfg(feature = "syntax")]
    syntax_cancels: Mutex<HashMap<DocumentId, Arc<AtomicBool>>>,
    format_cancels: Mutex<HashMap<DocumentId, Arc<AtomicBool>>>,
    event_rx: Receiver<WorkerEvent>,
    io_threads: Vec<JoinHandle<()>>,
    watcher_thread: Option<JoinHandle<()>>,
    self_saves: SelfSaveMap,
}

impl WorkerHub {
    /// Inicia o pool enxuto de workers OS conectado ao [`CoalescedWaker`] da UI
    /// com portas padrão *fail-closed* ([`RuntimePorts::default`]).
    ///
    /// Spawna apenas `2× koda-io-worker` e `1× koda-fs-watcher` (`<= 4` threads iniciais);
    /// todos os demais workers (`lsp`, `ws-edit`, `format`, `plugin`, `git`, `search`,
    /// `syntax`, `picker`, `file-tree`) são iniciados sob demanda no primeiro uso.
    pub fn start(wake: CoalescedWaker) -> Self {
        Self::start_with_ports(wake, RuntimePorts::default())
    }

    /// Inicia o pool enxuto de workers OS injetando adaptadores de plataforma explícitos
    /// (`TrashAdapter` e `PluginEngineFactory`) fornecidos pelo frontend.
    pub fn start_with_ports(wake: CoalescedWaker, ports: RuntimePorts) -> Self {
        let (io_tx, io_rx) = unbounded::<WorkerJob>();
        let (watch_tx, watch_rx) = unbounded::<WatcherCmd>();
        let (event_tx, event_rx) = unbounded::<WorkerEvent>();
        let self_saves: SelfSaveMap = Arc::new(Mutex::new(HashMap::new()));
        let active_search_gen = Arc::new(AtomicU64::new(0));
        let active_picker_gen = Arc::new(AtomicU64::new(0));
        let watch_ft_tx: SharedLazyTx<FileTreeJob> = Arc::new(Mutex::new(None));
        #[cfg(feature = "git")]
        let watch_git_tx: SharedLazyTx<GitJob> = Arc::new(Mutex::new(None));

        let mut io_threads = Vec::with_capacity(IO_WORKER_COUNT);
        for idx in 0..IO_WORKER_COUNT {
            let rx = io_rx.clone();
            let tx = event_tx.clone();
            let wake_clone = wake.clone();
            let saves_clone = Arc::clone(&self_saves);
            let spawn = thread::Builder::new()
                .name(format!("koda-io-worker-{idx}"))
                .spawn(move || run_io_worker(rx, tx, wake_clone, saves_clone));
            if let Ok(handle) = spawn {
                io_threads.push(handle);
            }
        }

        let watch_event_tx = event_tx.clone();
        let watch_wake = wake.clone();
        let watch_saves = Arc::clone(&self_saves);
        let watcher_ft_tx = Arc::clone(&watch_ft_tx);
        #[cfg(feature = "git")]
        let watcher_git_tx = Arc::clone(&watch_git_tx);
        let watcher_thread = thread::Builder::new()
            .name("koda-fs-watcher".to_owned())
            .spawn(move || {
                run_watcher_thread(
                    watch_rx,
                    watch_event_tx,
                    watch_wake,
                    watch_saves,
                    watcher_ft_tx,
                    #[cfg(feature = "git")]
                    watcher_git_tx,
                )
            })
            .ok();

        Self {
            io_tx: Some(io_tx),
            watch_tx: Some(watch_tx),
            event_tx,
            wake,
            shutting_down: AtomicBool::new(false),
            trash_adapter: ports.trash,
            plugin_engine_factory: ports.plugin_engines,
            search_slot: Mutex::new(LazyWorkerSlot::default()),
            picker_slot: Mutex::new(PickerLazyState::default()),
            #[cfg(feature = "syntax")]
            syntax_slot: Mutex::new(SyntaxLazyState::default()),
            #[cfg(feature = "lsp")]
            lsp_slot: Mutex::new(LspLazyState::default()),
            ws_edit_slot: Mutex::new(LazyWorkerSlot::default()),
            format_slot: Mutex::new(LazyWorkerSlot::default()),
            plugin_slot: Mutex::new(PluginLazyState::default()),
            #[cfg(feature = "git")]
            git_slot: Mutex::new(GitLazyState::default()),
            file_tree_slot: Mutex::new(LazyWorkerSlot::default()),
            #[cfg(feature = "term")]
            term_slot: Mutex::new(LazyWorkerSlot::default()),
            spill_slot: Mutex::new(LazyWorkerSlot::default()),
            wal_slot: Mutex::new(WalLazyState::default()),
            watch_ft_tx,
            #[cfg(feature = "git")]
            watch_git_tx,
            active_search_gen,
            active_picker_gen,
            #[cfg(feature = "syntax")]
            syntax_cancels: Mutex::new(HashMap::new()),
            format_cancels: Mutex::new(HashMap::new()),
            event_rx,
            io_threads,
            watcher_thread,
            self_saves,
        }
    }

    /// Quantidade atual de threads OS efetivamente spawnadas neste [`WorkerHub`].
    #[cfg(test)]
    #[must_use]
    pub fn spawned_thread_count(&self) -> usize {
        let mut count = self.io_threads.len() + usize::from(self.watcher_thread.is_some());
        if self.search_slot.lock().is_ok_and(|g| g.is_spawned()) {
            count += 1;
        }
        if self.picker_slot.lock().is_ok_and(|g| g.slot.is_spawned()) {
            count += 1;
        }
        #[cfg(feature = "syntax")]
        if self.syntax_slot.lock().is_ok_and(|g| g.slot.is_spawned()) {
            count += 1;
        }
        #[cfg(feature = "lsp")]
        if self.lsp_slot.lock().is_ok_and(|g| g.slot.is_spawned()) {
            count += 1;
        }
        if self.ws_edit_slot.lock().is_ok_and(|g| g.is_spawned()) {
            count += 1;
        }
        if self.format_slot.lock().is_ok_and(|g| g.is_spawned()) {
            count += 1;
        }
        if self.plugin_slot.lock().is_ok_and(|g| g.slot.is_spawned()) {
            count += 1;
        }
        #[cfg(feature = "git")]
        if self.git_slot.lock().is_ok_and(|g| g.slot.is_spawned()) {
            count += 1;
        }
        if self.file_tree_slot.lock().is_ok_and(|g| g.is_spawned()) {
            count += 1;
        }
        #[cfg(feature = "term")]
        if self.term_slot.lock().is_ok_and(|g| g.is_spawned()) {
            count += 1;
        }
        if self.spill_slot.lock().is_ok_and(|g| g.is_spawned()) {
            count += 1;
        }
        if self.wal_slot.lock().is_ok_and(|g| g.slot.is_spawned()) {
            count += 1;
        }
        count
    }

    #[cfg(test)]
    pub(crate) fn set_wal_dir_for_tests(&mut self, dir: PathBuf) {
        if let Ok(mut state) = self.wal_slot.lock() {
            state.wal_dir = dir;
        }
    }

    fn send_spill(&self, job: SpillJob) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = self.spill_slot.lock() else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        if let Some(tx) = slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<SpillJob>();
            let handle = thread::Builder::new()
                .name("koda-spill-worker".to_owned())
                .spawn(move || run_spill_worker(rx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    fn send_wal(&self, job: WalJob, spawn_if_enabled: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.wal_slot.lock() else {
            return;
        };
        if let WalJob::Configure {
            mode,
            flush_interval,
        } = &job
        {
            state.mode = *mode;
            state.flush_interval = *flush_interval;
        }
        #[cfg(test)]
        if let WalJob::FlushNow(ack) = job {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(WalJob::FlushNow(ack));
            } else {
                let _ = ack.send(());
            }
            return;
        }
        if !spawn_if_enabled && state.slot.tx.is_none() {
            return;
        }
        if state.slot.tx.is_none() && !state.mode.is_enabled() {
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let initial_mode = state.mode;
        let initial_flush_interval = state.flush_interval;
        let wal_dir = state.wal_dir.clone();
        let key_store = Arc::clone(&state.key_store);
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<WalJob>();
            let handle = thread::Builder::new()
                .name("koda-wal-worker".to_owned())
                .spawn(move || {
                    run_wal_worker(
                        rx,
                        event_tx,
                        wake,
                        initial_mode,
                        initial_flush_interval,
                        wal_dir,
                        key_store,
                    )
                })
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    #[cfg(feature = "term")]
    fn send_term(&self, job: TermJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = self.term_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        if let Some(tx) = slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<TermJob>();
            let self_tx = tx.clone();
            let handle = thread::Builder::new()
                .name("koda-term-hub".to_owned())
                .spawn(move || run_term_coordinator(rx, self_tx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    fn send_search(&self, job: SearchJob) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = self.search_slot.lock() else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let gen_arc = Arc::clone(&self.active_search_gen);
        if let Some(tx) = slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<SearchJob>();
            let handle = thread::Builder::new()
                .name("koda-search-worker".to_owned())
                .spawn(move || run_search_worker(rx, event_tx, wake, gen_arc))
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    #[cfg(feature = "syntax")]
    fn send_syntax(&self, job: SyntaxJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.syntax_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let was_unspawned = state.slot.tx.is_none();
        let pending_langs = if was_unspawned {
            core::mem::take(&mut state.pending_languages)
        } else {
            Vec::new()
        };
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<SyntaxJob>();
            let handle = thread::Builder::new()
                .name("koda-syntax-worker".to_owned())
                .spawn(move || run_syntax_worker(rx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            for langs in pending_langs {
                let _ = tx.send(SyntaxJob::RegisterLanguages(langs));
            }
            let _ = tx.send(job);
        }
    }

    fn send_picker(&self, job: PickerJob) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.picker_slot.lock() else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let gen_arc = Arc::clone(&self.active_picker_gen);
        let was_unspawned = state.slot.tx.is_none();
        let pending_root = if was_unspawned {
            state.pending_root.take()
        } else {
            None
        };
        let pending_cmds = if was_unspawned {
            state.pending_extra_commands.take()
        } else {
            None
        };
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<PickerJob>();
            let self_tx = tx.clone();
            let handle = thread::Builder::new()
                .name("koda-picker-worker".to_owned())
                .spawn(move || run_picker_worker(rx, self_tx, event_tx, wake, gen_arc))
                .ok();
            (tx, handle)
        }) {
            if let Some(root) = pending_root {
                let _ = tx.send(PickerJob::SetWorkspaceRoot(root));
            }
            if let Some(cmds) = pending_cmds {
                let _ = tx.send(PickerJob::SetExtraCommands(cmds));
            }
            let _ = tx.send(job);
        }
    }

    #[cfg(feature = "lsp")]
    fn send_lsp(&self, job: LspJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.lsp_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let was_unspawned = state.slot.tx.is_none();
        let pending_root = if was_unspawned {
            state.pending_root.take()
        } else {
            None
        };
        let pending_servers = if was_unspawned {
            state.pending_servers.take()
        } else {
            None
        };
        let pending_trust = if was_unspawned {
            state.pending_trust.take()
        } else {
            None
        };
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<LspJob>();
            let handle = thread::Builder::new()
                .name("koda-lsp-bridge".to_owned())
                .spawn(move || run_lsp_bridge(rx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            if let Some(root) = pending_root {
                let _ = tx.send(LspJob::SetWorkspaceRoot(root));
            }
            if let Some(servers) = pending_servers {
                let _ = tx.send(LspJob::RegisterServers(servers));
            }
            if let Some((workspace_root, trusted)) = pending_trust {
                let _ = tx.send(LspJob::SetWorkspaceTrust {
                    workspace_root,
                    trusted,
                });
            }
            let _ = tx.send(job);
        }
    }

    fn send_ws_edit(&self, job: WorkspaceEditJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = self.ws_edit_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let saves = Arc::clone(&self.self_saves);
        if let Some(tx) = slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<WorkspaceEditJob>();
            let handle = thread::Builder::new()
                .name("koda-ws-edit-worker".to_owned())
                .spawn(move || run_workspace_edit_worker(rx, event_tx, wake, saves))
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    fn send_format(&self, job: FormatJob) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = self.format_slot.lock() else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        if let Some(tx) = slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<FormatJob>();
            let handle = thread::Builder::new()
                .name("koda-format-worker".to_owned())
                .spawn(move || run_format_worker(rx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    fn send_plugin(&self, job: PluginJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.plugin_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let was_unspawned = state.slot.tx.is_none();
        let pending_plugins = if was_unspawned {
            state.pending_plugins.take()
        } else {
            None
        };
        let engine_factory = Arc::clone(&self.plugin_engine_factory);
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<PluginJob>();
            let handle = thread::Builder::new()
                .name("koda-plugin-worker".to_owned())
                .spawn(move || run_plugin_worker(rx, event_tx, wake, engine_factory))
                .ok();
            (tx, handle)
        }) {
            if let Some(list) = pending_plugins {
                let _ = tx.send(PluginJob::RegisterPlugins(list));
            }
            let _ = tx.send(job);
        }
    }

    #[cfg(feature = "git")]
    fn send_git(&self, job: GitJob, spawn_if_needed: bool) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut state) = self.git_slot.lock() else {
            return;
        };
        if !spawn_if_needed {
            if let Some(ref tx) = state.slot.tx {
                let _ = tx.send(job);
            }
            return;
        }
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let was_unspawned = state.slot.tx.is_none();
        let pending_root = if was_unspawned {
            state.pending_root.take()
        } else {
            None
        };
        let pending_trust = state.pending_trust;
        if let Some(tx) = state.slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<GitJob>();
            if let Ok(mut wtx) = self.watch_git_tx.lock() {
                *wtx = Some(tx.clone());
            }
            let handle = thread::Builder::new()
                .name("koda-git-worker".to_owned())
                .spawn(move || run_git_worker(rx, event_tx, wake))
                .ok();
            (tx, handle)
        }) {
            if was_unspawned {
                if pending_trust.is_trusted() {
                    let _ = tx.send(GitJob::SetTrust {
                        trust: pending_trust,
                    });
                }
                if let Some(root) = pending_root {
                    let _ = tx.send(GitJob::SetWorkspaceRoot { root });
                }
            }
            let _ = tx.send(job);
        }
    }

    fn send_file_tree(&self, job: FileTreeJob) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut slot) = self.file_tree_slot.lock() else {
            return;
        };
        let event_tx = self.event_tx.clone();
        let wake = self.wake.clone();
        let trash = Arc::clone(&self.trash_adapter);
        if let Some(tx) = slot.ensure_spawned(|| {
            let (tx, rx) = unbounded::<FileTreeJob>();
            if let Ok(mut wtx) = self.watch_ft_tx.lock() {
                *wtx = Some(tx.clone());
            }
            let handle = thread::Builder::new()
                .name("koda-filetree-worker".to_owned())
                .spawn(move || run_file_tree_worker(rx, event_tx, wake, trash))
                .ok();
            (tx, handle)
        }) {
            let _ = tx.send(job);
        }
    }

    /// Submete um [`WorkerJob`] para execução fora da thread principal.
    pub fn submit(&self, job: WorkerJob) {
        match job {
            WorkerJob::WatchParentDir {
                doc_id,
                parent_dir,
                file_name,
            } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::WatchDoc {
                        doc_id,
                        parent_dir,
                        file_name,
                    });
                }
            }
            WorkerJob::WatchConfig {
                parent_dir,
                file_name,
            } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::WatchConfig {
                        parent_dir,
                        file_name,
                    });
                }
            }
            WorkerJob::StartSearch {
                generation,
                doc_id,
                snapshot,
                pattern,
                case_sensitive,
                use_regex,
                max_matches,
            } => {
                self.active_search_gen.store(generation, Ordering::Relaxed);
                self.send_search(SearchJob::Search {
                    generation,
                    doc_id,
                    snapshot,
                    pattern,
                    case_sensitive,
                    use_regex,
                    max_matches,
                });
            }
            WorkerJob::CancelSearch { generation } => {
                self.active_search_gen.store(generation, Ordering::Relaxed);
            }
            WorkerJob::StartReplaceAll {
                generation,
                doc_id,
                doc_rev,
                snapshot,
                pattern,
                replacement,
                case_sensitive,
                use_regex,
                ram_budget_bytes,
            } => {
                self.active_search_gen.store(generation, Ordering::Relaxed);
                self.send_search(SearchJob::ReplaceAll {
                    generation,
                    doc_id,
                    doc_rev,
                    snapshot,
                    pattern,
                    replacement,
                    case_sensitive,
                    use_regex,
                    ram_budget_bytes,
                });
            }
            WorkerJob::SetWorkspaceRoot { root } => {
                #[cfg(feature = "lsp")]
                if let Ok(mut lsp) = self.lsp_slot.lock() {
                    if let Some(ref tx) = lsp.slot.tx {
                        let _ = tx.send(LspJob::SetWorkspaceRoot(root.clone()));
                    } else {
                        lsp.pending_root = Some(root.clone());
                    }
                }
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::WatchWorkspaceTrust {
                        workspace_root: root.clone(),
                    });
                }
                #[cfg(feature = "git")]
                let git_already_spawned = if let Ok(mut git) = self.git_slot.lock() {
                    if let Some(ref tx) = git.slot.tx {
                        let _ = tx.send(GitJob::SetWorkspaceRoot { root: root.clone() });
                        true
                    } else {
                        git.pending_root = Some(root.clone());
                        false
                    }
                } else {
                    false
                };
                #[cfg(not(feature = "git"))]
                let git_already_spawned = false;
                if !git_already_spawned {
                    // Em modo Restricted (ou antes do primeiro uso Git), lê `.git/HEAD`
                    // passivamente no pool de I/O já ativo sem spawnar `koda-git-worker`.
                    if let Some(ref tx) = self.io_tx {
                        let _ = tx.send(WorkerJob::SetWorkspaceRoot { root: root.clone() });
                    }
                }
                if let Ok(mut picker) = self.picker_slot.lock() {
                    if let Some(ref tx) = picker.slot.tx {
                        let _ = tx.send(PickerJob::SetWorkspaceRoot(root));
                    } else {
                        picker.pending_root = Some(root);
                    }
                }
            }
            WorkerJob::FilterPicker {
                generation,
                kind,
                query,
                max_visible,
            } => {
                self.active_picker_gen.store(generation, Ordering::Relaxed);
                self.send_picker(PickerJob::Filter {
                    generation,
                    kind,
                    query,
                    max_visible,
                });
            }
            WorkerJob::UpdateSyntax {
                doc_id,
                path,
                rev,
                snapshot,
                edits,
                full_reparse,
                max_bytes,
                max_line_bytes,
            } => {
                #[cfg(feature = "syntax")]
                {
                    let cancel = Arc::new(AtomicBool::new(false));
                    if let Ok(mut guard) = self.syntax_cancels.lock()
                        && let Some(prev) = guard.insert(doc_id, Arc::clone(&cancel))
                    {
                        // Camada 2: cancela imediatamente o parse obsoleto em andamento.
                        prev.store(true, Ordering::Relaxed);
                    }
                    self.send_syntax(
                        SyntaxJob::Parse {
                            doc_id,
                            path,
                            rev,
                            snapshot,
                            edits,
                            full_reparse,
                            max_bytes,
                            max_line_bytes,
                            cancel,
                        },
                        true,
                    );
                }
                #[cfg(not(feature = "syntax"))]
                let _ = (doc_id, path, rev, snapshot, edits, full_reparse, max_bytes, max_line_bytes);
            }
            WorkerJob::CloseSyntax { doc_id } => {
                #[cfg(feature = "syntax")]
                {
                    if let Ok(mut guard) = self.syntax_cancels.lock()
                        && let Some(prev) = guard.remove(&doc_id)
                    {
                        prev.store(true, Ordering::Relaxed);
                    }
                    self.send_syntax(SyntaxJob::CloseDoc { doc_id }, false);
                }
                #[cfg(not(feature = "syntax"))]
                let _ = doc_id;
            }
            #[cfg(feature = "syntax")]
            WorkerJob::DropSyntaxTree(tree) => {
                self.send_syntax(SyntaxJob::DropTree(tree), false);
            }
            WorkerJob::LspOpen {
                doc_id,
                path,
                language_id,
                lsp_version,
                snapshot,
            } => {
                #[cfg(feature = "lsp")]
                self.send_lsp(
                    LspJob::Open {
                        doc_id,
                        path,
                        language_id,
                        lsp_version,
                        snapshot,
                    },
                    true,
                );
                #[cfg(not(feature = "lsp"))]
                let _ = (doc_id, path, language_id, lsp_version, snapshot);
            }
            WorkerJob::LspDidChange {
                doc_id,
                lsp_version,
                changes,
                snapshot,
            } => {
                #[cfg(feature = "lsp")]
                self.send_lsp(
                    LspJob::DidChange {
                        doc_id,
                        lsp_version,
                        changes,
                        snapshot,
                    },
                    false,
                );
                #[cfg(not(feature = "lsp"))]
                let _ = (doc_id, lsp_version, changes, snapshot);
            }
            WorkerJob::LspDidSave { doc_id } => {
                #[cfg(feature = "lsp")]
                self.send_lsp(LspJob::DidSave { doc_id }, false);
                #[cfg(not(feature = "lsp"))]
                let _ = doc_id;
            }
            WorkerJob::LspClose { doc_id } => {
                #[cfg(feature = "lsp")]
                self.send_lsp(LspJob::Close { doc_id }, false);
                #[cfg(not(feature = "lsp"))]
                let _ = doc_id;
            }
            WorkerJob::LspRequest {
                doc_id,
                lsp_version,
                generation,
                kind,
                payload,
            } => {
                #[cfg(feature = "lsp")]
                self.send_lsp(
                    LspJob::Request {
                        doc_id,
                        lsp_version,
                        generation,
                        kind,
                        payload,
                    },
                    true,
                );
                #[cfg(not(feature = "lsp"))]
                let _ = (doc_id, lsp_version, generation, kind, payload);
            }
            WorkerJob::LspCancel {
                doc_id,
                kind,
                generation,
            } => {
                #[cfg(feature = "lsp")]
                self.send_lsp(
                    LspJob::Cancel {
                        doc_id,
                        kind,
                        generation,
                    },
                    false,
                );
                #[cfg(not(feature = "lsp"))]
                let _ = (doc_id, kind, generation);
            }
            WorkerJob::PrepareWorkspaceEdit {
                tx_id,
                encoding,
                closed_edits,
                resource_ops,
            } => {
                self.send_ws_edit(
                    WorkspaceEditJob::Prepare {
                        tx_id,
                        encoding,
                        closed_edits,
                        resource_ops,
                    },
                    true,
                );
            }
            WorkerJob::CommitWorkspaceEdit { tx_id } => {
                self.send_ws_edit(WorkspaceEditJob::Commit { tx_id }, false);
            }
            WorkerJob::AbortWorkspaceEdit { tx_id } => {
                self.send_ws_edit(WorkspaceEditJob::Abort { tx_id }, false);
            }
            #[cfg(feature = "syntax")]
            WorkerJob::RegisterSyntaxLanguages { languages } => {
                if let Ok(mut syn) = self.syntax_slot.lock() {
                    if let Some(ref tx) = syn.slot.tx {
                        let _ = tx.send(SyntaxJob::RegisterLanguages(languages));
                    } else if !languages.is_empty() {
                        syn.pending_languages.push(languages);
                    }
                }
            }
            WorkerJob::RegisterLspServers { servers } => {
                #[cfg(feature = "lsp")]
                if let Ok(mut lsp) = self.lsp_slot.lock() {
                    if let Some(ref tx) = lsp.slot.tx {
                        let _ = tx.send(LspJob::RegisterServers(servers));
                    } else {
                        lsp.pending_servers = Some(servers);
                    }
                }
                #[cfg(not(feature = "lsp"))]
                let _ = servers;
            }
            WorkerJob::SetLspWorkspaceTrust {
                workspace_root,
                trusted,
            } => {
                #[cfg(feature = "lsp")]
                if let Ok(mut lsp) = self.lsp_slot.lock() {
                    if let Some(ref tx) = lsp.slot.tx {
                        let _ = tx.send(LspJob::SetWorkspaceTrust {
                            workspace_root,
                            trusted,
                        });
                    } else {
                        lsp.pending_trust = Some((workspace_root, trusted));
                    }
                }
                #[cfg(not(feature = "lsp"))]
                let _ = (workspace_root, trusted);
            }
            WorkerJob::SetExtraPaletteCommands { commands } => {
                if let Ok(mut picker) = self.picker_slot.lock() {
                    if let Some(ref tx) = picker.slot.tx {
                        let _ = tx.send(PickerJob::SetExtraCommands(commands));
                    } else {
                        picker.pending_extra_commands = Some(commands);
                    }
                }
            }
            WorkerJob::FormatCli {
                doc_id,
                expected_rev,
                spec,
                file_path,
                workspace_root,
                trust_state,
                snapshot,
                range,
                trigger,
                max_output_bytes,
                timeout_ms,
                tab_size,
                insert_spaces,
            } => {
                let cancel = Arc::new(AtomicBool::new(false));
                if let Ok(mut guard) = self.format_cancels.lock()
                    && let Some(prev) = guard.insert(doc_id, Arc::clone(&cancel))
                {
                    // Cancela imediatamente qualquer formatação anterior deste documento.
                    prev.store(true, Ordering::Relaxed);
                }
                self.send_format(FormatJob::Run(Box::new(FormatRunTask {
                    doc_id,
                    expected_rev,
                    spec,
                    file_path,
                    workspace_root,
                    trust_state,
                    snapshot,
                    range,
                    trigger,
                    max_output_bytes,
                    timeout_ms,
                    tab_size,
                    insert_spaces,
                    cancel,
                })));
            }
            WorkerJob::CancelFormat { doc_id } => {
                if let Ok(mut guard) = self.format_cancels.lock()
                    && let Some(prev) = guard.remove(&doc_id)
                {
                    prev.store(true, Ordering::Relaxed);
                }
            }
            WorkerJob::LspFormatFallback {
                doc_id,
                expected_rev,
                range,
                trigger,
                tab_size,
                insert_spaces,
            } => {
                #[cfg(feature = "lsp")]
                self.send_lsp(
                    LspJob::FormatFallback {
                        doc_id,
                        expected_rev,
                        range,
                        trigger,
                        tab_size,
                        insert_spaces,
                    },
                    true,
                );
                #[cfg(not(feature = "lsp"))]
                let _ = (doc_id, expected_rev, range, trigger, tab_size, insert_spaces);
            }
            WorkerJob::RegisterPlugins { plugins } => {
                if let Ok(mut plug) = self.plugin_slot.lock() {
                    if let Some(ref tx) = plug.slot.tx {
                        let _ = tx.send(PluginJob::RegisterPlugins(plugins));
                    } else if !plugins.is_empty() {
                        plug.pending_plugins = Some(plugins);
                    } else {
                        plug.pending_plugins = None;
                    }
                }
            }
            WorkerJob::InvokePluginCommand {
                plugin_id,
                command_id,
                doc_id,
                expected_rev,
                workspace_root,
                trust_state,
                snapshot,
                selections,
            } => {
                self.send_plugin(
                    PluginJob::Invoke(Box::new(PluginInvokeTask {
                        plugin_id,
                        command_id,
                        doc_id,
                        expected_rev,
                        workspace_root,
                        trust_state,
                        snapshot,
                        selections,
                    })),
                    true,
                );
            }
            WorkerJob::GitSetTrust { trusted } => {
                #[cfg(feature = "git")]
                {
                    let trust = if trusted {
                        GitTrust::Trusted
                    } else {
                        GitTrust::Restricted
                    };
                    let should_spawn = if let Ok(mut git) = self.git_slot.lock() {
                        git.pending_trust = trust;
                        git.slot.tx.is_some() || trust.is_trusted()
                    } else {
                        false
                    };
                    if should_spawn {
                        self.send_git(GitJob::SetTrust { trust }, true);
                    }
                }
                #[cfg(not(feature = "git"))]
                let _ = trusted;
            }
            WorkerJob::GitRefreshDocument {
                doc_id,
                path,
                rev,
                snapshot,
                max_bytes,
                max_line_bytes,
                force_reload_base,
            } => {
                #[cfg(feature = "git")]
                self.send_git(
                    GitJob::RefreshDocument {
                        doc_id,
                        path,
                        rev,
                        snapshot,
                        max_bytes,
                        max_line_bytes,
                        force_reload_base,
                    },
                    true,
                );
                #[cfg(not(feature = "git"))]
                let _ = (doc_id, path, rev, snapshot, max_bytes, max_line_bytes, force_reload_base);
            }
            WorkerJob::GitCloseDocument { doc_id } => {
                #[cfg(feature = "git")]
                self.send_git(GitJob::CloseDocument { doc_id }, false);
                #[cfg(not(feature = "git"))]
                let _ = doc_id;
            }
            WorkerJob::GitRequestBlame {
                doc_id,
                path,
                rev,
                snapshot,
                line_0based,
            } => {
                #[cfg(feature = "git")]
                self.send_git(
                    GitJob::RequestBlame {
                        doc_id,
                        path,
                        rev,
                        snapshot,
                        line_0based,
                    },
                    true,
                );
                #[cfg(not(feature = "git"))]
                let _ = (doc_id, path, rev, snapshot, line_0based);
            }
            WorkerJob::GitRefreshStatus => {
                #[cfg(feature = "git")]
                self.send_git(GitJob::RefreshStatus, true);
            }
            WorkerJob::FileTreeSetRoot { root, open_sidebar } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::SetTreeRoot { root: root.clone() });
                }
                self.send_file_tree(FileTreeJob::SetRoot { root, open_sidebar });
            }
            WorkerJob::FileTreeReadDir {
                node_id,
                path,
                ancestor_file_ids,
                generation,
            } => {
                self.send_file_tree(FileTreeJob::ReadDir {
                    node_id,
                    path,
                    ancestor_file_ids,
                    generation,
                });
            }
            WorkerJob::FileTreeWatchDir { path } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::WatchTreeDir { dir: path });
                }
            }
            WorkerJob::FileTreeUnwatchDir { path } => {
                if let Some(ref tx) = self.watch_tx {
                    let _ = tx.send(WatcherCmd::UnwatchTreeDir { dir: path });
                }
            }
            WorkerJob::FileTreeCreateFile { path } => {
                self.send_file_tree(FileTreeJob::CreateFile { path });
            }
            WorkerJob::FileTreeCreateDir { path } => {
                self.send_file_tree(FileTreeJob::CreateDir { path });
            }
            WorkerJob::FileTreeRename { from, to } => {
                self.send_file_tree(FileTreeJob::Rename { from, to });
            }
            WorkerJob::FileTreeDelete { path, permanent } => {
                self.send_file_tree(FileTreeJob::Delete { path, permanent });
            }
            WorkerJob::TermSpawn {
                term_id,
                cols,
                rows,
                cwd,
                shell,
                max_scrollback_bytes,
            } => {
                #[cfg(feature = "term")]
                self.send_term(
                    TermJob::Spawn {
                        term_id,
                        cols,
                        rows,
                        cwd,
                        shell,
                        max_scrollback_bytes,
                    },
                    true,
                );
                #[cfg(not(feature = "term"))]
                {
                    let _ = (cols, rows, cwd, shell, max_scrollback_bytes);
                    let _ = self.event_tx.send(WorkerEvent::TermExited {
                        term_id,
                        exit_code: None,
                    });
                    self.wake.wake();
                }
            }
            WorkerJob::TermInput { term_id, bytes } => {
                #[cfg(feature = "term")]
                self.send_term(TermJob::Input { term_id, bytes }, false);
                #[cfg(not(feature = "term"))]
                let _ = (term_id, bytes);
            }
            WorkerJob::TermResize {
                term_id,
                cols,
                rows,
            } => {
                #[cfg(feature = "term")]
                self.send_term(
                    TermJob::Resize {
                        term_id,
                        cols,
                        rows,
                    },
                    false,
                );
                #[cfg(not(feature = "term"))]
                let _ = (term_id, cols, rows);
            }
            WorkerJob::TermScroll {
                term_id,
                scrollback_offset,
            } => {
                #[cfg(feature = "term")]
                self.send_term(
                    TermJob::Scroll {
                        term_id,
                        scrollback_offset,
                    },
                    false,
                );
                #[cfg(not(feature = "term"))]
                let _ = (term_id, scrollback_offset);
            }
            WorkerJob::TermClose { term_id } => {
                #[cfg(feature = "term")]
                self.send_term(TermJob::Close { term_id }, false);
                #[cfg(not(feature = "term"))]
                let _ = term_id;
            }
            WorkerJob::SpillHistoryRevision {
                doc_id,
                rev_id,
                spill_epoch,
                changes,
                inverse,
            } => {
                self.send_spill(SpillJob::SpillHistoryRevision {
                    doc_id,
                    rev_id,
                    spill_epoch,
                    changes,
                    inverse,
                });
            }
            WorkerJob::PromoteUntitledBuffer {
                doc_id,
                doc_rev,
                snapshot,
            } => {
                self.send_spill(SpillJob::PromoteUntitled {
                    doc_id,
                    doc_rev,
                    snapshot,
                });
            }
            WorkerJob::WalConfigure {
                mode,
                flush_interval_ms,
            } => {
                self.send_wal(
                    WalJob::Configure {
                        mode,
                        flush_interval: Duration::from_millis(flush_interval_ms),
                    },
                    false,
                );
            }
            WorkerJob::WalAppend {
                doc_id,
                path,
                changeset,
            } => {
                self.send_wal(
                    WalJob::Append {
                        doc_id,
                        path,
                        changeset,
                    },
                    true,
                );
            }
            WorkerJob::WalDocumentSaved { doc_id, path } => {
                self.send_wal(WalJob::DocumentSaved { doc_id, path }, true);
            }
            WorkerJob::WalDocumentClosed { doc_id } => {
                self.send_wal(WalJob::DocumentClosed { doc_id }, false);
            }
            WorkerJob::WalRecoverDocument { doc_id, path } => {
                self.send_wal(WalJob::RecoverDocument { doc_id, path }, true);
            }
            #[cfg(test)]
            WorkerJob::WalFlushNow(ack) => {
                self.send_wal(WalJob::FlushNow(ack), false);
            }
            other => {
                if let Some(ref tx) = self.io_tx {
                    let _ = tx.send(other);
                }
            }
        }
    }

    /// Drena todos os [`WorkerEvent`]s disponíveis sem bloquear a thread principal.
    #[inline]
    pub fn try_recv(&self) -> Option<WorkerEvent> {
        self.event_rx.try_recv().ok()
    }

    /// Cria um [`crate::ClipboardPasteSender`] conectado ao canal de eventos e waker deste hub.
    #[inline]
    #[must_use]
    pub fn clipboard_paste_sender(&self) -> crate::ClipboardPasteSender {
        crate::ClipboardPasteSender::new(self.event_tx.clone(), self.wake.clone())
    }

    /// Encerra canais, cancela buscas/pickers/parsers em curso, derruba o watcher `notify` e aguarda threads OS.
    pub fn shutdown(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        self.active_search_gen.fetch_add(1, Ordering::Relaxed);
        self.active_picker_gen.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "syntax")]
        if let Ok(mut guard) = self.syntax_cancels.lock() {
            for flag in guard.values() {
                flag.store(true, Ordering::Relaxed);
            }
            guard.clear();
        }
        if let Ok(mut guard) = self.format_cancels.lock() {
            for flag in guard.values() {
                flag.store(true, Ordering::Relaxed);
            }
            guard.clear();
        }
        if let Ok(mut wtx) = self.watch_ft_tx.lock() {
            *wtx = None;
        }
        #[cfg(feature = "git")]
        if let Ok(mut wtx) = self.watch_git_tx.lock() {
            *wtx = None;
        }
        self.io_tx.take();
        if let Some(tx) = self.watch_tx.take() {
            let _ = tx.send(WatcherCmd::Shutdown);
        }

        let search_handle = self.search_slot.lock().ok().and_then(|mut s| {
            s.tx.take();
            s.handle.take()
        });
        #[cfg(feature = "syntax")]
        let syntax_handle = self.syntax_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.slot.tx.take() {
                let _ = tx.send(SyntaxJob::Shutdown);
            }
            s.slot.handle.take()
        });
        #[cfg(not(feature = "syntax"))]
        let syntax_handle: Option<JoinHandle<()>> = None;
        let picker_handle = self.picker_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.slot.tx.take() {
                let _ = tx.send(PickerJob::Shutdown);
            }
            s.slot.handle.take()
        });
        #[cfg(feature = "lsp")]
        let lsp_handle = self.lsp_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.slot.tx.take() {
                let _ = tx.send(LspJob::Shutdown);
            }
            s.slot.handle.take()
        });
        #[cfg(not(feature = "lsp"))]
        let lsp_handle: Option<JoinHandle<()>> = None;
        let ws_edit_handle = self.ws_edit_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.tx.take() {
                let _ = tx.send(WorkspaceEditJob::Shutdown);
            }
            s.handle.take()
        });
        let format_handle = self.format_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.tx.take() {
                let _ = tx.send(FormatJob::Shutdown);
            }
            s.handle.take()
        });
        let plugin_handle = self.plugin_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.slot.tx.take() {
                let _ = tx.send(PluginJob::Shutdown);
            }
            s.slot.handle.take()
        });
        #[cfg(feature = "git")]
        let git_handle = self.git_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.slot.tx.take() {
                let _ = tx.send(GitJob::Shutdown);
            }
            s.slot.handle.take()
        });
        #[cfg(not(feature = "git"))]
        let git_handle: Option<JoinHandle<()>> = None;
        let file_tree_handle = self.file_tree_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.tx.take() {
                let _ = tx.send(FileTreeJob::Shutdown);
            }
            s.handle.take()
        });
        #[cfg(feature = "term")]
        let term_handle = self.term_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.tx.take() {
                let _ = tx.send(TermJob::Shutdown);
            }
            s.handle.take()
        });
        #[cfg(not(feature = "term"))]
        let term_handle: Option<JoinHandle<()>> = None;
        let spill_handle = self.spill_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.tx.take() {
                let _ = tx.send(SpillJob::Shutdown);
            }
            s.handle.take()
        });
        let wal_handle = self.wal_slot.lock().ok().and_then(|mut s| {
            if let Some(tx) = s.slot.tx.take() {
                let _ = tx.send(WalJob::Shutdown);
            }
            s.slot.handle.take()
        });

        for handle in self.io_threads.drain(..) {
            let _ = handle.join();
        }
        if let Some(handle) = self.watcher_thread.take() {
            let _ = handle.join();
        }
        for handle in [
            search_handle,
            syntax_handle,
            picker_handle,
            lsp_handle,
            ws_edit_handle,
            format_handle,
            plugin_handle,
            git_handle,
            file_tree_handle,
            term_handle,
            spill_handle,
            wal_handle,
        ]
        .into_iter()
        .flatten()
        {
            let _ = handle.join();
        }
        if let Ok(mut map) = self.self_saves.lock() {
            map.clear();
        }
    }
}

impl Drop for WorkerHub {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl core::fmt::Debug for WorkerHub {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WorkerHub")
            .field("shutting_down", &self.shutting_down.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

fn run_io_worker(
    rx: Receiver<WorkerJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    self_saves: SelfSaveMap,
) {
    while let Ok(job) = rx.recv() {
        match job {
            WorkerJob::OpenFile { path } => {
                handle_open_file(path, None, &event_tx, &wake);
            }
            WorkerJob::ReloadFile { doc_id, path } => {
                handle_open_file(path, Some(doc_id), &event_tx, &wake);
            }
            WorkerJob::SaveSnapshot {
                doc_id,
                path,
                snapshot,
                rev,
            } => {
                record_self_save(&self_saves, &path);
                match snapshot
                    .buffer()
                    .save_to_file_reindexed(&path, OpenConfig::default())
                {
                    Ok(rebound_buffer) => {
                        record_self_save(&self_saves, &path);
                        let _ = event_tx.send(WorkerEvent::SaveCompleted {
                            doc_id,
                            rev,
                            rebound_buffer,
                        });
                    }
                    Err(err) => {
                        let _ = event_tx.send(WorkerEvent::IoError {
                            operation: "save",
                            path,
                            message: err.to_string(),
                        });
                    }
                }
                wake.wake();
            }
            WorkerJob::LoadConfig { path } => {
                load_and_emit_config(&path, &event_tx, &wake);
            }
            WorkerJob::EvaluateWorkspaceTrust { workspace_root } => {
                evaluate_trust_and_emit(&workspace_root, &event_tx, &wake);
            }
            WorkerJob::TrustWorkspace { workspace_root } => {
                let store = WorkspaceTrustStore::new();
                if let Err(err) = store.trust_workspace(&workspace_root) {
                    let _ = event_tx.send(WorkerEvent::IoError {
                        operation: "workspace-trust",
                        path: workspace_root.clone(),
                        message: err.to_string(),
                    });
                }
                evaluate_trust_and_emit(&workspace_root, &event_tx, &wake);
            }
            WorkerJob::UntrustWorkspace { workspace_root } => {
                let store = WorkspaceTrustStore::new();
                if let Err(err) = store.untrust_workspace(&workspace_root) {
                    let _ = event_tx.send(WorkerEvent::IoError {
                        operation: "workspace-untrust",
                        path: workspace_root.clone(),
                        message: err.to_string(),
                    });
                }
                evaluate_trust_and_emit(&workspace_root, &event_tx, &wake);
            }
            WorkerJob::SetWorkspaceRoot { root } => {
                let head = read_passive_git_head(&root);
                let _ = event_tx.send(WorkerEvent::GitHeadUpdated { head });
                wake.wake();
            }
            _ => {}
        }
    }
}

#[cfg(feature = "git")]
fn read_passive_git_head(root: &Path) -> Option<GitHeadInfo> {
    let repo = koda_git::discover_git_root(root).ok().flatten()?;
    let head = koda_git::read_head_passive(&repo).ok()?;
    Some(match head {
        koda_git::GitHeadInfo::Branch(name) => GitHeadInfo::Branch(CompactString::new(name)),
        koda_git::GitHeadInfo::Detached { short_oid, .. } => {
            GitHeadInfo::Detached(CompactString::new(short_oid))
        }
    })
}

#[cfg(not(feature = "git"))]
fn read_passive_git_head(_root: &Path) -> Option<GitHeadInfo> {
    None
}

fn map_trust_state(state: WorkspaceTrustState) -> TrustState {
    match state {
        WorkspaceTrustState::Restricted => TrustState::Restricted,
        WorkspaceTrustState::Trusted => TrustState::Trusted,
        WorkspaceTrustState::StaleConfig => TrustState::StaleConfig,
    }
}

fn evaluate_trust_and_emit(
    workspace_root: &Path,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let store = WorkspaceTrustStore::new();
    let eval = store.evaluate(workspace_root);
    let catalog = DeclarativeCatalog::load_layered(
        Some(&eval.canonical_root),
        eval.state,
    );
    let _ = event_tx.send(WorkerEvent::WorkspaceTrustAndCatalog {
        workspace_root: eval.canonical_root,
        trust_state: map_trust_state(eval.state),
        catalog: Box::new(catalog),
    });
    wake.wake();
}

fn load_and_emit_config(path: &Path, event_tx: &Sender<WorkerEvent>, wake: &CoalescedWaker) {
    let raw = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound {
                return;
            }
            let _ = event_tx.send(WorkerEvent::ConfigError {
                path: path.to_path_buf(),
                diagnostics: vec![ConfigDiagnostic {
                    line: 1,
                    col: 1,
                    message: CompactString::new(format!("I/O error: {err}")),
                }],
            });
            wake.wake();
            return;
        }
    };

    let outcome = parse_editor_config_toml(&raw);
    match outcome.config {
        Some(config) => {
            let _ = event_tx.send(WorkerEvent::ConfigReloaded { config });
        }
        None => {
            let _ = event_tx.send(WorkerEvent::ConfigError {
                path: path.to_path_buf(),
                diagnostics: outcome.diagnostics,
            });
        }
    }
    wake.wake();
}

fn handle_open_file(
    path: PathBuf,
    reload_doc: Option<DocumentId>,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    match TextBuffer::open_file(&path) {
        Ok(buffer) => {
            let observer = buffer
                .indexing_progress()
                .is_some_and(|p| !p.is_complete)
                .then(|| buffer.indexing_observer())
                .flatten();

            let event = match reload_doc {
                Some(doc_id) => WorkerEvent::FileReloaded { doc_id, buffer },
                None => WorkerEvent::FileLoaded {
                    path: path.clone(),
                    buffer,
                },
            };
            let _ = event_tx.send(event);
            wake.wake();

            if let Some(obs) = observer {
                spawn_tier2_progress_monitor(obs, event_tx.clone(), wake.clone());
            }
        }
        Err(err) => {
            let _ = event_tx.send(WorkerEvent::IoError {
                operation: if reload_doc.is_some() { "reload" } else { "open" },
                path,
                message: err.to_string(),
            });
            wake.wake();
        }
    }
}

fn spawn_tier2_progress_monitor(
    observer: koda_text::IndexingObserver,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
) {
    let _ = thread::Builder::new()
        .name("koda-index-monitor".to_owned())
        .spawn(move || {
            let mut last_indexed = observer.progress().map_or(0, |p| p.indexed_pieces);
            while let Some(progress) = observer.progress() {
                if progress.is_complete {
                    let _ = event_tx.send(WorkerEvent::IndexingUpdated);
                    wake.wake();
                    break;
                }
                if progress.indexed_pieces != last_indexed {
                    last_indexed = progress.indexed_pieces;
                    if event_tx.send(WorkerEvent::IndexingUpdated).is_err() {
                        break;
                    }
                    wake.wake();
                }
                thread::sleep(INDEX_PROGRESS_POLL_INTERVAL);
            }
        });
}

/// Gerencia o `notify 9.0.0` (`RecommendedWatcher`) com estratégia adaptativa por SO:
/// - **Documentos & `config.toml`:** vigia exclusivamente diretórios pai (`NonRecursive`) com debounce explícito.
/// - **Explorador de Arquivos no Linux (`#[cfg(target_os = "linux")]`):** `RecursiveMode::NonRecursive`
///   apenas na raiz, `.git/` e diretórios expandidos, com `watcher.unwatch(dir)` imediato ao recolher
///   uma pasta ou trocar/fechar o workspace (proteção contra esgotamento de `inotify`).
/// - **Explorador no Windows/macOS (`#[cfg(not(target_os = "linux"))]`):** um único watch
///   `RecursiveMode::Recursive` na raiz filtrando eventos em `O(1)` contra `expanded_tree_dirs`.
/// - **`Flag::Rescan`:** recarrega exclusivamente os diretórios atualmente expandidos.
fn run_watcher_thread(
    cmd_rx: Receiver<WatcherCmd>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    self_saves: SelfSaveMap,
    file_tree_tx: SharedLazyTx<FileTreeJob>,
    #[cfg(feature = "git")] git_tx: SharedLazyTx<GitJob>,
) {
    let (raw_tx, raw_rx) = unbounded::<notify::Result<Event>>();
    let mut watcher: Option<RecommendedWatcher> =
        notify::recommended_watcher(move |res: notify::Result<Event>| {
            let _ = raw_tx.send(res);
        })
        .ok();

    let mut watched_dirs: HashSet<PathBuf> = HashSet::new();
    let mut non_tree_watched_dirs: HashSet<PathBuf> = HashSet::new();
    let mut doc_targets: HashMap<(PathBuf, String), Vec<(DocumentId, PathBuf)>> = HashMap::new();
    let mut pending_docs: HashMap<DocumentId, (PathBuf, Instant)> = HashMap::new();

    // Alvo opcional de `config.toml` vigiado pelo diretório pai com debounce de 200 ms.
    let mut config_target: Option<((PathBuf, String), PathBuf)> = None;
    let mut pending_config: Option<(PathBuf, Instant)> = None;

    // Alvo opcional de `.koda/` no workspace para detecção automática de `StaleConfig`.
    let mut trust_ws_root: Option<PathBuf> = None;
    let mut pending_trust_recheck: Option<Instant> = None;

    // Estado adaptativo do watcher do Explorador de Arquivos (`FileTreeState`).
    let mut tree_root: Option<PathBuf> = None;
    let mut expanded_tree_dirs: HashSet<PathBuf> = HashSet::new();
    let mut tree_only_watched: HashSet<PathBuf> = HashSet::new();
    let mut pending_tree_dirs: HashMap<PathBuf, Instant> = HashMap::new();
    let mut pending_tree_rescan: Option<Instant> = None;
    let mut pending_gitignore_rebuild = false;
    let mut pending_git_status_refresh: Option<Instant> = None;

    loop {
        let next_doc_due = pending_docs.values().map(|(_, due)| *due).min();
        let next_cfg_due = pending_config.as_ref().map(|(_, due)| *due);
        let next_tree_dir_due = pending_tree_dirs.values().copied().min();
        let next_due = [
            next_doc_due,
            next_cfg_due,
            pending_trust_recheck,
            next_tree_dir_due,
            pending_tree_rescan,
            pending_git_status_refresh,
        ]
        .into_iter()
        .flatten()
        .min();

        let timeout = next_due.map(|due| due.saturating_duration_since(Instant::now()));

        let mut sel = crossbeam_channel::Select::new();
        let cmd_idx = sel.recv(&cmd_rx);
        let raw_idx = sel.recv(&raw_rx);

        let ready = match timeout {
            Some(dur) => sel.select_timeout(dur),
            None => Ok(sel.select()),
        };

        match ready {
            Ok(oper) if oper.index() == cmd_idx => match oper.recv(&cmd_rx) {
                Ok(WatcherCmd::WatchDoc {
                    doc_id,
                    parent_dir,
                    file_name,
                }) => {
                    let norm_dir = normalize_dir(&parent_dir);
                    let full_path = norm_dir.join(file_name.as_str());
                    non_tree_watched_dirs.insert(norm_dir.clone());
                    register_watch_dir(&mut watcher, &mut watched_dirs, &norm_dir, &event_tx, &wake);

                    let key = (norm_dir, normalize_filename(file_name.as_str()));
                    let entry = doc_targets.entry(key).or_default();
                    if !entry.iter().any(|(id, _)| *id == doc_id) {
                        entry.push((doc_id, full_path));
                    }
                }
                Ok(WatcherCmd::WatchConfig {
                    parent_dir,
                    file_name,
                }) => {
                    let norm_dir = normalize_dir(&parent_dir);
                    let full_path = norm_dir.join(file_name.as_str());
                    non_tree_watched_dirs.insert(norm_dir.clone());
                    register_watch_dir(&mut watcher, &mut watched_dirs, &norm_dir, &event_tx, &wake);
                    let key = (norm_dir, normalize_filename(file_name.as_str()));
                    config_target = Some((key, full_path));
                }
                Ok(WatcherCmd::WatchWorkspaceTrust { workspace_root }) => {
                    let norm_ws = normalize_dir(&workspace_root);
                    non_tree_watched_dirs.insert(norm_ws.clone());
                    register_watch_dir(&mut watcher, &mut watched_dirs, &norm_ws, &event_tx, &wake);
                    let koda_dir = norm_ws.join(".koda");
                    if koda_dir.is_dir()
                        && let Some(w) = watcher.as_mut()
                    {
                        let _ = w.watch(&koda_dir, RecursiveMode::Recursive);
                    }
                    trust_ws_root = Some(norm_ws);
                }
                Ok(WatcherCmd::SetTreeRoot { root }) => {
                    let norm_root = normalize_dir(&root);
                    // Limpa quaisquer watches anteriores da árvore antes de registrar a nova raiz.
                    clear_tree_watches(
                        &mut watcher,
                        &mut tree_only_watched,
                        &mut watched_dirs,
                        &non_tree_watched_dirs,
                    );
                    expanded_tree_dirs.clear();
                    pending_tree_dirs.clear();
                    pending_tree_rescan = None;

                    expanded_tree_dirs.insert(norm_root.clone());
                    #[cfg(target_os = "linux")]
                    {
                        if !watched_dirs.contains(&norm_root) {
                            register_watch_dir(
                                &mut watcher,
                                &mut watched_dirs,
                                &norm_root,
                                &event_tx,
                                &wake,
                            );
                            tree_only_watched.insert(norm_root.clone());
                        }
                        let git_dir = norm_root.join(".git");
                        if git_dir.is_dir() && !watched_dirs.contains(&git_dir) {
                            register_watch_dir(
                                &mut watcher,
                                &mut watched_dirs,
                                &git_dir,
                                &event_tx,
                                &wake,
                            );
                            tree_only_watched.insert(git_dir);
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        if let Some(w) = watcher.as_mut()
                            && w.watch(&norm_root, RecursiveMode::Recursive).is_ok()
                        {
                            watched_dirs.insert(norm_root.clone());
                            tree_only_watched.insert(norm_root.clone());
                        }
                    }
                    tree_root = Some(norm_root);
                }
                Ok(WatcherCmd::WatchTreeDir { dir }) => {
                    let norm_dir = normalize_dir(&dir);
                    expanded_tree_dirs.insert(norm_dir.clone());
                    #[cfg(target_os = "linux")]
                    {
                        if !watched_dirs.contains(&norm_dir) {
                            register_watch_dir(
                                &mut watcher,
                                &mut watched_dirs,
                                &norm_dir,
                                &event_tx,
                                &wake,
                            );
                            tree_only_watched.insert(norm_dir);
                        }
                    }
                }
                Ok(WatcherCmd::UnwatchTreeDir { dir }) => {
                    let norm_dir = normalize_dir(&dir);
                    if tree_root.as_ref() != Some(&norm_dir) {
                        expanded_tree_dirs.remove(&norm_dir);
                        pending_tree_dirs.remove(&norm_dir);
                        #[cfg(target_os = "linux")]
                        {
                            if tree_only_watched.remove(&norm_dir)
                                && !non_tree_watched_dirs.contains(&norm_dir)
                            {
                                watched_dirs.remove(&norm_dir);
                                if let Some(w) = watcher.as_mut() {
                                    let _ = w.unwatch(&norm_dir);
                                }
                            }
                        }
                    }
                }
                Ok(WatcherCmd::Shutdown) | Err(_) => break,
            },
            Ok(oper) if oper.index() == raw_idx => match oper.recv(&raw_rx) {
                Ok(Ok(fs_event)) => {
                    let now = Instant::now();
                    if fs_event.need_rescan() {
                        pending_tree_rescan = Some(now + TREE_WATCHER_DEBOUNCE);
                    }
                    if let Some(ref ws_root) = trust_ws_root
                        && event_touches_koda_dir(&fs_event, ws_root)
                    {
                        let koda_dir = ws_root.join(".koda");
                        if koda_dir.is_dir()
                            && let Some(w) = watcher.as_mut()
                        {
                            let _ = w.watch(&koda_dir, RecursiveMode::Recursive);
                        }
                        pending_trust_recheck = Some(now + CONFIG_WATCHER_DEBOUNCE);
                    }
                    process_tree_notify_event(
                        &fs_event,
                        &expanded_tree_dirs,
                        &mut pending_tree_dirs,
                        &mut pending_tree_rescan,
                        &mut pending_gitignore_rebuild,
                        &mut pending_git_status_refresh,
                        now,
                    );
                    process_notify_event(
                        &fs_event,
                        &doc_targets,
                        config_target.as_ref(),
                        &self_saves,
                        &mut pending_docs,
                        &mut pending_config,
                        now,
                    );
                }
                Ok(Err(_)) => {}
                Err(_) => break,
            },
            Err(crossbeam_channel::SelectTimeoutError) => {}
            Ok(_) => {}
        }

        let now = Instant::now();

        // 1. Emite eventos de documentos cujo debounce de 400 ms venceu.
        let mut ready_docs = Vec::new();
        for (&doc_id, (path, due)) in &pending_docs {
            if now >= *due {
                ready_docs.push((doc_id, path.clone()));
            }
        }
        if !ready_docs.is_empty() {
            for (doc_id, path) in ready_docs {
                pending_docs.remove(&doc_id);
                if !is_recently_self_saved(&self_saves, &path, now) {
                    let _ = event_tx.send(WorkerEvent::ExternalFileChanged { doc_id, path });
                }
            }
            wake.wake();
        }

        // 2. Recarrega e valida `config.toml` fora da thread principal após debounce de 200 ms.
        if let Some((path, due)) = pending_config.clone()
            && now >= due
        {
            pending_config = None;
            load_and_emit_config(&path, &event_tx, &wake);
        }

        // 3. Reavalia SHA-256 de `.koda/` após debounce de 200 ms (transição automática para StaleConfig).
        if let Some(due) = pending_trust_recheck
            && now >= due
        {
            pending_trust_recheck = None;
            if let Some(ref ws_root) = trust_ws_root {
                evaluate_trust_and_emit(ws_root, &event_tx, &wake);
            }
        }

        // 4. Trata `Flag::Rescan` ou edição de `.gitignore`: reconstrói matcher e recarrega pastas expandidas.
        if let Some(due) = pending_tree_rescan
            && now >= due
        {
            pending_tree_rescan = None;
            pending_tree_dirs.clear();
            if pending_gitignore_rebuild {
                pending_gitignore_rebuild = false;
                if let Ok(guard) = file_tree_tx.lock()
                    && let Some(ref tx) = *guard
                {
                    let _ = tx.send(FileTreeJob::RebuildIgnoreMatcher);
                }
            }
            let _ = event_tx.send(WorkerEvent::FileTreeRescanExpanded);
            wake.wake();
        }

        // 5. Emite diretórios expandidos alterados após debounce de 150 ms.
        let mut ready_dirs = Vec::new();
        for (dir, due) in &pending_tree_dirs {
            if now >= *due {
                ready_dirs.push(dir.clone());
            }
        }
        if !ready_dirs.is_empty() {
            for dir in &ready_dirs {
                pending_tree_dirs.remove(dir);
            }
            let _ = event_tx.send(WorkerEvent::FileTreeDirsChanged { dirs: ready_dirs });
            wake.wake();
        }

        // 6. Dispara atualização de status Git ao detectar alteração em `.git/HEAD` ou `.git/index`.
        if let Some(due) = pending_git_status_refresh
            && now >= due
        {
            pending_git_status_refresh = None;
            #[cfg(feature = "git")]
            let sent_to_worker = if let Ok(guard) = git_tx.lock()
                && let Some(ref tx) = *guard
            {
                let _ = tx.send(GitJob::RefreshStatus);
                true
            } else {
                false
            };
            #[cfg(not(feature = "git"))]
            let sent_to_worker = false;
            if !sent_to_worker
                && let Some(ref root) = tree_root
            {
                let head = read_passive_git_head(root);
                let _ = event_tx.send(WorkerEvent::GitHeadUpdated { head });
                wake.wake();
            }
        }
    }

    // Desregistra todos os watches ativos antes de encerrar a thread.
    clear_tree_watches(
        &mut watcher,
        &mut tree_only_watched,
        &mut watched_dirs,
        &non_tree_watched_dirs,
    );
    drop(watcher);
}

fn clear_tree_watches(
    watcher: &mut Option<RecommendedWatcher>,
    tree_only_watched: &mut HashSet<PathBuf>,
    watched_dirs: &mut HashSet<PathBuf>,
    non_tree_watched_dirs: &HashSet<PathBuf>,
) {
    for dir in tree_only_watched.drain() {
        if !non_tree_watched_dirs.contains(&dir) {
            watched_dirs.remove(&dir);
            if let Some(w) = watcher.as_mut() {
                let _ = w.unwatch(&dir);
            }
        }
    }
}

fn process_tree_notify_event(
    event: &Event,
    expanded_tree_dirs: &HashSet<PathBuf>,
    pending_tree_dirs: &mut HashMap<PathBuf, Instant>,
    pending_tree_rescan: &mut Option<Instant>,
    pending_gitignore_rebuild: &mut bool,
    pending_git_status_refresh: &mut Option<Instant>,
    now: Instant,
) {
    if matches!(event.kind, EventKind::Access(_)) || expanded_tree_dirs.is_empty() {
        return;
    }

    for path in &event.paths {
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if file_name.eq_ignore_ascii_case(".gitignore")
            || file_name.eq_ignore_ascii_case(".ignore")
            || (file_name.eq_ignore_ascii_case("exclude")
                && path.components().any(|c| {
                    matches!(c, Component::Normal(s) if s.to_str().is_some_and(|x| x.eq_ignore_ascii_case(".git")))
                }))
        {
            *pending_gitignore_rebuild = true;
            *pending_tree_rescan = Some(now + TREE_WATCHER_DEBOUNCE);
        }

        if path.components().any(|c| {
            matches!(c, Component::Normal(s) if s.to_str().is_some_and(|x| x.eq_ignore_ascii_case(".git")))
        }) {
            if file_name.eq_ignore_ascii_case("HEAD") || file_name.eq_ignore_ascii_case("index") {
                *pending_git_status_refresh = Some(now + TREE_WATCHER_DEBOUNCE);
            }
            continue;
        }

        let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            continue;
        };
        let norm_parent = normalize_dir(parent);
        if expanded_tree_dirs.contains(&norm_parent) {
            pending_tree_dirs.insert(norm_parent, now + TREE_WATCHER_DEBOUNCE);
        }
    }
}

fn event_touches_koda_dir(event: &Event, workspace_root: &Path) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    let koda_dir = workspace_root.join(".koda");
    event.paths.iter().any(|p| {
        if p == &koda_dir || p.starts_with(&koda_dir) {
            return true;
        }
        p.components().any(|c| {
            matches!(c, Component::Normal(seg) if seg.to_str().is_some_and(|s| s.eq_ignore_ascii_case(".koda")))
        })
    })
}

fn register_watch_dir(
    watcher: &mut Option<RecommendedWatcher>,
    watched_dirs: &mut HashSet<PathBuf>,
    norm_dir: &Path,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    if watched_dirs.insert(norm_dir.to_path_buf())
        && let Some(w) = watcher.as_mut()
        && let Err(err) = w.watch(norm_dir, RecursiveMode::NonRecursive)
    {
        let _ = event_tx.send(WorkerEvent::IoError {
            operation: "watch",
            path: norm_dir.to_path_buf(),
            message: err.to_string(),
        });
        wake.wake();
    }
}

fn process_notify_event(
    event: &Event,
    doc_targets: &HashMap<(PathBuf, String), Vec<(DocumentId, PathBuf)>>,
    config_target: Option<&((PathBuf, String), PathBuf)>,
    self_saves: &SelfSaveMap,
    pending_docs: &mut HashMap<DocumentId, (PathBuf, Instant)>,
    pending_config: &mut Option<(PathBuf, Instant)>,
    now: Instant,
) {
    if matches!(event.kind, EventKind::Access(_)) {
        return;
    }

    for path in &event.paths {
        if should_ignore_watch_path(path) {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let key = (normalize_dir(parent), normalize_filename(file_name));

        if let Some((cfg_key, cfg_path)) = config_target
            && *cfg_key == key
        {
            *pending_config = Some((cfg_path.clone(), now + CONFIG_WATCHER_DEBOUNCE));
        }

        if let Some(docs) = doc_targets.get(&key) {
            for &(doc_id, ref registered_path) in docs {
                if is_recently_self_saved(self_saves, registered_path, now) {
                    continue;
                }
                pending_docs.insert(doc_id, (registered_path.clone(), now + WATCHER_DEBOUNCE));
            }
        }
    }
}

/// Verifica se `path` atravessa qualquer diretório ruidoso (`.git`, `target`, `node_modules`).
pub fn should_ignore_watch_path(path: &Path) -> bool {
    path.components().any(|comp| {
        if let Component::Normal(seg) = comp
            && let Some(name) = seg.to_str()
        {
            return IGNORED_PATH_COMPONENTS
                .iter()
                .any(|&ignored| name.eq_ignore_ascii_case(ignored));
        }
        false
    })
}

fn normalize_dir(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

fn normalize_filename(name: &str) -> String {
    #[cfg(windows)]
    {
        name.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        name.to_owned()
    }
}

fn normalize_file_key(path: &Path) -> PathBuf {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let norm_dir = normalize_dir(parent);
    match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => norm_dir.join(normalize_filename(name)),
        None => norm_dir,
    }
}

fn record_self_save(self_saves: &SelfSaveMap, path: &Path) {
    let key = normalize_file_key(path);
    if let Ok(mut map) = self_saves.lock() {
        map.insert(key, Instant::now());
    }
}

fn is_recently_self_saved(self_saves: &SelfSaveMap, path: &Path, now: Instant) -> bool {
    let key = normalize_file_key(path);
    let Ok(mut map) = self_saves.lock() else {
        return false;
    };
    map.retain(|_, ts| now.saturating_duration_since(*ts) < SELF_SAVE_SUPPRESS_WINDOW);
    map.get(&key)
        .is_some_and(|ts| now.saturating_duration_since(*ts) < SELF_SAVE_SUPPRESS_WINDOW)
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::{Arena, Document, ThemePreset};
    use std::sync::atomic::AtomicUsize;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "koda_workers_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn ignores_noisy_directories_in_watch_filter() {
        assert!(should_ignore_watch_path(Path::new("/repo/.git/index.lock")));
        assert!(should_ignore_watch_path(Path::new("/repo/target/debug/koda")));
        assert!(should_ignore_watch_path(Path::new("/repo/node_modules/pkg/a.js")));
        assert!(!should_ignore_watch_path(Path::new("/repo/src/main.rs")));
    }

    #[test]
    fn worker_pool_opens_saves_atomically_and_watches_parent_dir_through_atomic_rename() {
        let dir = temp_test_dir("roundtrip");
        let file_path = dir.join("sample.txt");
        std::fs::write(&file_path, "olá mundo\r\nlinha 2").expect("seed file");

        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake = CoalescedWaker::for_test(Arc::clone(&wake_count));
        let mut pool = WorkerHub::start(wake.clone());

        pool.submit(WorkerJob::OpenFile {
            path: file_path.clone(),
        });
        let loaded_buf = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::FileLoaded { path, buffer } if path == file_path => Some(buffer),
            _ => None,
        })
        .expect("FileLoaded event");
        assert_eq!(loaded_buf.to_string(), "olá mundo\r\nlinha 2");
        assert!(wake_count.load(Ordering::SeqCst) >= 1);

        let mut arena: Arena<DocumentId, Document> = Arena::new();
        let doc_id = arena.insert_with(|id| {
            Document::from_text(id, "conteúdo salvo atomicamente 🎉", Some(file_path.clone()))
        });
        let snapshot = arena.get(doc_id).expect("doc").snapshot();
        wake.acknowledge();

        pool.submit(WorkerJob::SaveSnapshot {
            doc_id,
            path: file_path.clone(),
            snapshot,
            rev: 0,
        });
        let saved_rev = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::SaveCompleted {
                doc_id: id,
                rev,
                ..
            } if id == doc_id => Some(rev),
            _ => None,
        })
        .expect("SaveCompleted event");
        assert_eq!(saved_rev, 0);
        assert_eq!(
            std::fs::read_to_string(&file_path).expect("read saved"),
            "conteúdo salvo atomicamente 🎉"
        );

        pool.submit(WorkerJob::WatchParentDir {
            doc_id,
            parent_dir: dir.clone(),
            file_name: CompactString::const_new("sample.txt"),
        });
        thread::sleep(Duration::from_millis(1300));

        let ext_tmp = dir.join(".ext_tmp_sample");
        std::fs::write(&ext_tmp, "alterado externamente").expect("write ext tmp");
        std::fs::rename(&ext_tmp, &file_path).expect("atomic rename");

        let changed = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::ExternalFileChanged { doc_id: id, .. } if id == doc_id => Some(()),
            _ => None,
        });
        assert!(
            changed.is_some(),
            "parent-dir watcher must detect external atomic save via rename"
        );

        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_parent_dir_watcher_hot_reloads_valid_toml_and_reports_syntax_errors() {
        let dir = temp_test_dir("config_hot_reload");
        let cfg_path = dir.join("config.toml");
        std::fs::write(&cfg_path, "[editor]\ntheme = \"dark\"\n").expect("seed config");

        let wake = CoalescedWaker::for_test(Arc::new(AtomicUsize::new(0)));
        let mut pool = WorkerHub::start(wake);
        pool.submit(WorkerJob::WatchConfig {
            parent_dir: dir.clone(),
            file_name: CompactString::const_new("config.toml"),
        });
        thread::sleep(Duration::from_millis(150));

        // 1. Atomic rename com TOML válido -> ConfigReloaded após debounce de 200 ms.
        let tmp = dir.join(".config.toml.tmp");
        std::fs::write(&tmp, "[editor]\ntheme = \"light\"\ntab_size = 2\n").expect("write tmp");
        std::fs::rename(&tmp, &cfg_path).expect("rename valid config");

        let reloaded = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::ConfigReloaded { config } => Some(config),
            _ => None,
        })
        .expect("ConfigReloaded event");
        assert_eq!(reloaded.theme, ThemePreset::Light);
        assert_eq!(reloaded.tab_size, 2);

        // 2. TOML inválido -> ConfigError com linha exata sem derrubar worker.
        std::fs::write(&cfg_path, "[editor]\ntab_size = \"bad\"\n").expect("write invalid");
        let diags = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::ConfigError { diagnostics, .. } => Some(diagnostics),
            _ => None,
        })
        .expect("ConfigError event");
        assert!(diags.iter().any(|d| d.line == 2));

        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_tree_worker_and_adaptive_watcher_detect_expanded_dir_changes_and_ignore_collapsed() {
        let dir = temp_test_dir("tree_adaptive_watch");
        let sub_a = dir.join("sub_a");
        let sub_b = dir.join("sub_b");
        std::fs::create_dir_all(&sub_a).expect("sub_a");
        std::fs::create_dir_all(&sub_b).expect("sub_b");
        std::fs::write(sub_a.join("one.rs"), "fn one() {}").expect("one");

        let wake = CoalescedWaker::for_test(Arc::new(AtomicUsize::new(0)));
        let mut pool = WorkerHub::start(wake);

        pool.submit(WorkerJob::FileTreeSetRoot {
            root: dir.clone(),
            open_sidebar: true,
        });
        let root_entries = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::FileTreeRootLoaded { entries, .. } => Some(entries),
            _ => None,
        })
        .expect("FileTreeRootLoaded");
        assert_eq!(root_entries.len(), 2);

        // Expande `sub_a` -> registra watch adaptativo.
        pool.submit(WorkerJob::FileTreeWatchDir {
            path: sub_a.clone(),
        });
        thread::sleep(Duration::from_millis(120));

        // Cria arquivo dentro de `sub_a` (expandido) -> deve notificar `FileTreeDirsChanged`.
        std::fs::write(sub_a.join("added.rs"), "fn added() {}").expect("added");
        let changed = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::FileTreeDirsChanged { dirs } => Some(dirs),
            _ => None,
        });
        assert!(
            changed.is_some(),
            "adaptive watcher must emit FileTreeDirsChanged for expanded directory"
        );

        // Recolhe `sub_a` -> chama `unwatch()` no Linux / remove do filtro O(1) no Windows/macOS.
        pool.submit(WorkerJob::FileTreeUnwatchDir {
            path: sub_a.clone(),
        });
        thread::sleep(Duration::from_millis(120));

        // Cria arquivo dentro de `sub_b` (nunca expandido) -> filtrado em O(1) sem recarregar.
        std::fs::write(sub_b.join("ignored_ev.rs"), "fn x() {}").expect("sub_b file");
        let unexpected = wait_for_event(&pool, Duration::from_millis(350), |ev| match ev {
            WorkerEvent::FileTreeDirsChanged { dirs }
                if dirs.iter().any(|d| d.ends_with("sub_b")) =>
            {
                Some(dirs)
            }
            _ => None,
        });
        assert!(
            unexpected.is_none(),
            "collapsed directory must not trigger FileTreeDirsChanged"
        );

        pool.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Suíte empírica `--release` da Fase 6A: mede RSS antes e depois de expandir múltiplas
    /// pastas da sidebar em um repositório grande, ativar gutter diffs + inline blame e dobrar
    /// blocos aninhados (`FoldMap`), validando ausência de vazamento de watches e processos `git`.
    #[cfg(feature = "git")]
    #[test]
    #[ignore = "benchmark empírico --release executado sob demanda para docs/benchmarks/baseline-phase6a-v0.6.md"]
    fn phase6a_empirical_release_baseline() {
        use koda_core::{Action, CoreEffect, EditorCore, InputEvent, TrustState};
        use koda_text::MonospaceMeasurer;

        fn sample_rss_kib() -> (u64, u64) {
            #[cfg(windows)]
            {
                let pid = std::process::id();
                let out = std::process::Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-Command",
                        &format!(
                            "$p = Get-Process -Id {pid}; Write-Output \"$($p.WorkingSet64) $($p.PrivateMemorySize64)\""
                        ),
                    ])
                    .output()
                    .ok();
                if let Some(o) = out {
                    let s = String::from_utf8_lossy(&o.stdout);
                    let mut it = s.split_whitespace();
                    let ws = it.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                    let pv = it.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                    return (ws / 1024, pv / 1024);
                }
                (0, 0)
            }
            #[cfg(not(windows))]
            {
                (0, 0)
            }
        }

        fn count_git_processes() -> usize {
            #[cfg(windows)]
            {
                let out = std::process::Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-Command",
                        "@(Get-Process -Name git -ErrorAction SilentlyContinue).Count",
                    ])
                    .output()
                    .ok();
                out.and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
                    .unwrap_or(0)
            }
            #[cfg(not(windows))]
            {
                0
            }
        }

        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root")
            .to_path_buf();
        let large_file = repo_root
            .join("crates")
            .join("koda-core")
            .join("src")
            .join("editor.rs");

        let (ws0, pv0) = sample_rss_kib();
        let git_before = count_git_processes();
        println!(
            "PHASE6A_STAGE stage=0_baseline ws_mib={:.2} priv_mib={:.2} git_procs={git_before}",
            ws0 as f64 / 1024.0,
            pv0 as f64 / 1024.0
        );

        let measurer = MonospaceMeasurer::default();
        let mut editor = EditorCore::new();
        editor.set_trust_state(TrustState::Trusted);
        let wake = CoalescedWaker::for_test(Arc::new(AtomicUsize::new(0)));
        let mut pool = WorkerHub::start(wake);

        // 1. Inicializa raiz do repositório real (`koda-edit`) + Git trusted.
        let t_root = Instant::now();
        pool.submit(WorkerJob::SetWorkspaceRoot {
            root: repo_root.clone(),
        });
        pool.submit(WorkerJob::GitSetTrust { trusted: true });
        pool.submit(WorkerJob::FileTreeSetRoot {
            root: repo_root.clone(),
            open_sidebar: true,
        });

        let root_ev = wait_for_event(&pool, Duration::from_secs(5), |ev| match ev {
            WorkerEvent::FileTreeRootLoaded {
                root,
                root_file_id,
                entries,
                open_sidebar,
            } => Some((root, root_file_id, entries, open_sidebar)),
            _ => None,
        })
        .expect("root loaded");
        let root_ms = t_root.elapsed().as_secs_f64() * 1000.0;
        let init_effs = editor.dispatch(
            InputEvent::FileTreeSetRoot {
                root: root_ev.0,
                root_file_id: root_ev.1,
                entries: root_ev.2,
                open_sidebar: root_ev.3,
            },
            &measurer,
        );
        for eff in init_effs {
            if let CoreEffect::FileTreeReadDir {
                node_id,
                path,
                ancestor_file_ids,
                generation,
            } = eff
            {
                pool.submit(WorkerJob::FileTreeReadDir {
                    node_id,
                    path,
                    ancestor_file_ids,
                    generation,
                });
            }
        }

        // Aguarda status Git inicial para propagar badges na sidebar.
        if let Some((head, file_masks, dir_masks)) =
            wait_for_event(&pool, Duration::from_secs(5), |ev| match ev {
                WorkerEvent::GitStatusUpdated {
                    head,
                    file_masks,
                    dir_masks,
                } => Some((head, file_masks, dir_masks)),
                _ => None,
            })
        {
            editor.dispatch(
                InputEvent::GitStatusUpdated {
                    head,
                    file_masks,
                    dir_masks,
                },
                &measurer,
            );
        }

        let (ws1, pv1) = sample_rss_kib();
        println!(
            "PHASE6A_STAGE stage=1_root_open root_ms={root_ms:.2} arena_nodes={} visible_rows={} ws_mib={:.2} priv_mib={:.2}",
            editor.file_tree().live_node_count(),
            editor.file_tree().visible_rows().len(),
            ws1 as f64 / 1024.0,
            pv1 as f64 / 1024.0
        );

        // 2. Expande múltiplas pastas da sidebar (`crates/`, cada crate, `src/`, `docs/`, etc.).
        let t_expand = Instant::now();
        let mut expanded_count = 0usize;
        let mut watch_count = 0usize;
        for _round in 0..4 {
            let dirs_to_expand: Vec<koda_core::NodeId> = editor
                .file_tree()
                .visible_rows()
                .iter()
                .copied()
                .filter(|&nid| {
                    editor.file_tree().node(nid).is_some_and(|n| {
                        n.is_dir() && !n.is_expanded() && !n.is_ignored() && !n.is_symlink()
                    })
                })
                .collect();
            if dirs_to_expand.is_empty() {
                break;
            }
            let mut pending = 0usize;
            for nid in dirs_to_expand {
                let (req, watches) = editor.file_tree_mut().expand_dir(nid);
                for w in watches {
                    watch_count += 1;
                    pool.submit(WorkerJob::FileTreeWatchDir { path: w });
                }
                if let Some(r) = req {
                    expanded_count += 1;
                    pending += 1;
                    pool.submit(WorkerJob::FileTreeReadDir {
                        node_id: r.node_id.0,
                        path: r.path,
                        ancestor_file_ids: r.ancestor_file_ids,
                        generation: r.generation,
                    });
                }
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while pending > 0 && Instant::now() < deadline {
                if let Some(WorkerEvent::FileTreeDirLoaded {
                    node_id,
                    path,
                    generation,
                    dir_file_id,
                    entries,
                    symlink_cycle,
                    error,
                }) = pool.try_recv()
                {
                    pending -= 1;
                    let effs = editor.dispatch(
                        InputEvent::FileTreeDirLoaded {
                            node_id,
                            path,
                            generation,
                            dir_file_id,
                            entries,
                            symlink_cycle,
                            error,
                        },
                        &measurer,
                    );
                    for eff in effs {
                        match eff {
                            CoreEffect::FileTreeWatchDir { path } => {
                                watch_count += 1;
                                pool.submit(WorkerJob::FileTreeWatchDir { path });
                            }
                            CoreEffect::FileTreeReadDir {
                                node_id,
                                path,
                                ancestor_file_ids,
                                generation,
                            } => {
                                expanded_count += 1;
                                pending += 1;
                                pool.submit(WorkerJob::FileTreeReadDir {
                                    node_id,
                                    path,
                                    ancestor_file_ids,
                                    generation,
                                });
                            }
                            _ => {}
                        }
                    }
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
        let expand_ms = t_expand.elapsed().as_secs_f64() * 1000.0;

        // Mede filtro rápido inline `frizbee` + projeção de RenderFrame virtualizado.
        let t_filter = Instant::now();
        editor.file_tree_mut().start_filter();
        editor.file_tree_mut().filter_input_mut().insert_str("editor");
        editor.file_tree_mut().rebuild_filtered_rows();
        let filter_us = t_filter.elapsed().as_micros();
        let filter_hits = editor.file_tree().display_row_count();
        editor.file_tree_mut().clear_filter();

        let t_frame = Instant::now();
        let frame = editor.build_render_frame((1280.0, 800.0), &measurer);
        let sidebar_frame_us = t_frame.elapsed().as_micros();
        let projected_sidebar_rows = frame.sidebar.as_ref().map_or(0, |s| s.rows.len());

        let (ws2, pv2) = sample_rss_kib();
        println!(
            "PHASE6A_STAGE stage=2_sidebar_expanded dirs_expanded={expanded_count} watches_reg={watch_count} expand_ms={expand_ms:.2} arena_nodes={} arena_kib={:.2} visible_rows={} projected_rows={projected_sidebar_rows} filter_us={filter_us} filter_hits={filter_hits} frame_us={sidebar_frame_us} ws_mib={:.2} priv_mib={:.2}",
            editor.file_tree().live_node_count(),
            (editor.file_tree().arena_len() * std::mem::size_of::<koda_core::TreeNode>()) as f64
                / 1024.0,
            editor.file_tree().visible_rows().len(),
            ws2 as f64 / 1024.0,
            pv2 as f64 / 1024.0
        );

        // 3. Abre `editor.rs` (~6.600 linhas) + ativa gutter diffs (`imara-diff`) + inline blame.
        let t_git = Instant::now();
        let buf = TextBuffer::open_file(&large_file).expect("open editor.rs");
        let file_bytes = buf.len();
        let file_lines = buf.line_count();
        let open_effs = editor.dispatch(
            InputEvent::FileLoaded {
                path: large_file.clone(),
                buffer: buf,
            },
            &measurer,
        );
        for eff in open_effs {
            if let CoreEffect::GitRefreshDocument {
                doc_id,
                path,
                rev,
                snapshot,
                max_bytes,
                max_line_bytes,
                force_reload_base,
            } = eff
            {
                pool.submit(WorkerJob::GitRefreshDocument {
                    doc_id,
                    path,
                    rev,
                    snapshot,
                    max_bytes,
                    max_line_bytes,
                    force_reload_base,
                });
            }
        }
        let hunks_ev = wait_for_event(&pool, Duration::from_secs(10), |ev| match ev {
            WorkerEvent::GitHunksUpdated { doc_id, rev, index } => Some((doc_id, rev, index)),
            _ => None,
        })
        .expect("GitHunksUpdated");
        let gutter_diff_ms = t_git.elapsed().as_secs_f64() * 1000.0;
        let hunk_count = hunks_ev.2.as_ref().map_or(0, |idx| idx.hunks().len());
        editor.dispatch(
            InputEvent::GitHunksUpdated {
                doc_id: hunks_ev.0,
                rev: hunks_ev.1,
                index: hunks_ev.2,
            },
            &measurer,
        );

        let t_blame = Instant::now();
        let blame_effs = editor.dispatch(InputEvent::Action(Action::ToggleInlineBlame), &measurer);
        for eff in blame_effs {
            if let CoreEffect::GitRequestBlame {
                doc_id,
                path,
                rev,
                snapshot,
                line_0based,
            } = eff
            {
                pool.submit(WorkerJob::GitRequestBlame {
                    doc_id,
                    path,
                    rev,
                    snapshot,
                    line_0based,
                });
            }
        }
        let blame_ev = wait_for_event(&pool, Duration::from_secs(10), |ev| match ev {
            WorkerEvent::GitBlameReady {
                doc_id,
                rev,
                line_0based,
                blame,
            } => Some((doc_id, rev, line_0based, blame)),
            _ => None,
        })
        .expect("GitBlameReady");
        let blame_ms = t_blame.elapsed().as_secs_f64() * 1000.0;
        editor.dispatch(
            InputEvent::GitBlameReady {
                doc_id: blame_ev.0,
                rev: blame_ev.1,
                line_0based: blame_ev.2,
                blame: blame_ev.3,
            },
            &measurer,
        );

        let (ws3, pv3) = sample_rss_kib();
        println!(
            "PHASE6A_STAGE stage=3_git_diff_and_blame file_bytes={file_bytes} file_lines={file_lines} hunks={hunk_count} gutter_diff_ms={gutter_diff_ms:.2} blame_ms={blame_ms:.2} ws_mib={:.2} priv_mib={:.2}",
            ws3 as f64 / 1024.0,
            pv3 as f64 / 1024.0
        );

        // 4. Dobra blocos aninhados (`FoldAll` + `FoldLevel(2)` + `build_render_frame`).
        let t_fold = Instant::now();
        editor.dispatch(InputEvent::Action(Action::FoldAll), &measurer);
        let fold_all_us = t_fold.elapsed().as_micros();
        let active_folds = editor
            .workspace()
            .active_document_id()
            .and_then(|id| editor.workspace().document(id))
            .map_or(0, |d| d.fold_snapshot().merged_folds().len());
        let t_fold_frame = Instant::now();
        let folded_frame = editor.build_render_frame((1280.0, 800.0), &measurer);
        let folded_frame_us = t_fold_frame.elapsed().as_micros();
        assert!(!folded_frame.panes.is_empty());

        let (ws4, pv4) = sample_rss_kib();
        println!(
            "PHASE6A_STAGE stage=4_nested_folds merged_folds={active_folds} fold_all_us={fold_all_us} folded_frame_us={folded_frame_us} ws_mib={:.2} priv_mib={:.2}",
            ws4 as f64 / 1024.0,
            pv4 as f64 / 1024.0
        );

        // 5. Recolhe todas as pastas expandidas (validando emissão de unwatch) e encerra o pool.
        let top_dirs: Vec<koda_core::NodeId> = editor
            .file_tree()
            .children_of(koda_core::NodeId::ROOT)
            .to_vec();
        let mut unwatch_count = 0usize;
        for nid in top_dirs {
            for path in editor.file_tree_mut().collapse_dir(nid) {
                unwatch_count += 1;
                pool.submit(WorkerJob::FileTreeUnwatchDir { path });
            }
        }
        assert!(editor.file_tree().expanded_subdir_paths().is_empty());
        pool.shutdown();
        thread::sleep(Duration::from_millis(100));

        let git_after = count_git_processes();
        let (ws5, pv5) = sample_rss_kib();
        println!(
            "PHASE6A_STAGE stage=5_collapsed_shutdown unwatch_emitted={unwatch_count} git_procs_before={git_before} git_procs_after={git_after} ws_mib={:.2} priv_mib={:.2}",
            ws5 as f64 / 1024.0,
            pv5 as f64 / 1024.0
        );
        assert_eq!(
            git_after, git_before,
            "zero lingering git processes after shutdown"
        );
    }

    #[test]
    fn etapa4_lazy_workers_keep_startup_threads_at_or_below_four_and_base_blob_shares_arc() {
        let wake = CoalescedWaker::for_test(Arc::new(AtomicUsize::new(0)));
        let mut pool = WorkerHub::start(wake);

        // No arranque: apenas `2× io` + `1× watcher` = 3 threads OS (<= 4).
        assert!(
            pool.spawned_thread_count() <= 4,
            "esperado <= 4 threads iniciais, obtido {}",
            pool.spawned_thread_count()
        );
        assert_eq!(pool.spawned_thread_count(), 3);

        // Submeter configurações passivas de inicialização não deve spawnar workers sob demanda.
        let tmp_dir = std::env::temp_dir();
        pool.submit(WorkerJob::SetWorkspaceRoot {
            root: tmp_dir.clone(),
        });
        pool.submit(WorkerJob::RegisterPlugins {
            plugins: Vec::new(),
        });
        pool.submit(WorkerJob::RegisterLspServers {
            servers: Vec::new(),
        });
        pool.submit(WorkerJob::SetLspWorkspaceTrust {
            workspace_root: tmp_dir,
            trusted: false,
        });
        assert_eq!(
            pool.spawned_thread_count(),
            3,
            "configurações passivas não devem spawnar lsp/git/plugin/picker/search/format/ws-edit"
        );

        // Primeiro uso real de busca spawna `koda-search-worker` sob demanda.
        let buf = TextBuffer::from_str("hello world\n");
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let docs = koda_core::EditorCore::new();
        let doc_id = docs.workspace().active_document_id().expect("doc");
        pool.submit(WorkerJob::StartSearch {
            generation: 1,
            doc_id,
            snapshot: snap,
            pattern: "hello".to_owned(),
            case_sensitive: true,
            use_regex: false,
            max_matches: 16,
        });
        assert_eq!(pool.spawned_thread_count(), 4);
        let found = wait_for_event(&pool, Duration::from_secs(3), |ev| match ev {
            WorkerEvent::SearchResults { matches, .. } => Some(matches),
            _ => None,
        })
        .expect("lazy search worker must respond");
        assert_eq!(found.len(), 1);

        // Compartilhamento zero-copy `Arc<str>` entre `koda_git::BaseBlob` e `koda_core::BaseBlob`.
        #[cfg(feature = "git")]
        {
            let git_blob = koda_git::BaseBlob::new("linha 1\nlinha 2\n".to_owned());
            let core_blob = koda_core::BaseBlob::from_shared_parts(
                git_blob.text_arc(),
                git_blob.line_starts_arc(),
            );
            assert!(Arc::ptr_eq(&git_blob.text_arc(), &core_blob.text_arc()));
            assert_eq!(git_blob.as_str(), core_blob.as_str());
        }

        pool.shutdown();
    }

    fn wait_for_event<T>(
        pool: &WorkerHub,
        timeout: Duration,
        mut matcher: impl FnMut(WorkerEvent) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(ev) = pool.try_recv()
                && let Some(found) = matcher(ev)
            {
                return Some(found);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }
}
