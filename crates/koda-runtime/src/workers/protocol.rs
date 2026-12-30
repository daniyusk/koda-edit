//! Protocolo de mensagens (`WorkerJob` / `WorkerEvent`) entre a thread
//! principal e o [`WorkerHub`](super::WorkerHub).

use core::ops::Range;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use compact_str::CompactString;
#[cfg(feature = "syntax")]
use koda_core::SyntaxMode;
use koda_core::{
    ConfigDiagnostic, ConfigSettingPatch, DirEntryData, DocumentId, EditorConfig,
    ExternalCheckTarget, FileFingerprint, FormatTrigger, GitBlameInfo, GitHeadInfo, GitHunkIndex,
    LineEnding, LspContentChange, LspDiagnosticInput, LspPositionEncoding, LspRequestKind,
    LspRequestPayload, LspResourceOp, LspResponsePayload, LspServerCapabilitiesSummary,
    LspTextDocumentEdit, PickerDirEntry, PickerItem, PickerKind, PluginMarkBatch, RecoveryMode,
    SearchFileBatch, TermId, TermViewportSnapshot, TrustState, WorkspaceReplaceReport,
    WorkspaceReplaceRequest, WorkspaceSearchRequest,
};
use koda_plugin::{DeclarativeCatalog, FormatterSpec, ResolvedLspServer, WorkspaceTrustState};
#[cfg(feature = "syntax")]
use koda_syntax::{LanguageRegistration, ParsedTree};
use koda_text::{
    BufferSnapshot, ChangeSet, MatchSpan, PluginId, RevisionId, TextBuffer, TextEditEvent,
};

use super::plugin_worker::RegisteredPlugin;
use crate::session_store::{
    RecentWorkspaceEntry, SessionLockGuard, SessionRecord, SessionStore, SessionWriteOptions,
};

/// Trabalho submetido pela thread principal ao [`WorkerHub`](super::WorkerHub).
#[derive(Debug)]
pub enum WorkerJob {
    /// Manage a user extension without deleting files.
    ManageExtension {
        /// Root for refreshing discovery.
        workspace_root: PathBuf,
        /// Selected manifest.
        manifest: PathBuf,
        /// Remove or toggle.
        remove: bool,
    },
    /// Abre um arquivo em disco (Tier 1 ou Tier 2) via `TextBuffer::open_file_with_notifier`.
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
    /// Aplica atualizações coalescidas cirurgicamente em `config.toml` e grava atomicamente em background.
    PersistConfigPatches {
        /// Caminho completo do `config.toml`.
        path: PathBuf,
        /// Patches coalescidos por chave a aplicar preservando comentários e formatação.
        patches: Vec<ConfigSettingPatch>,
        /// Quando `true`, abre o arquivo na mesma thread imediatamente após a gravação.
        open_after: bool,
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
    /// Limpa o workspace fechado nos workers (watchers, Git/SCM, File Tree, Picker e LSP).
    ClearWorkspaceRoot,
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
    /// Lista as extensões instaladas; com `reload`, reaplica o catálogo.
    ListExtensions {
        /// Raiz do workspace aberto (vazia sem pasta).
        workspace_root: PathBuf,
        /// Reaplica temas, linguagens e formatters.
        reload: bool,
    },
    /// Instala a extensão de uma pasta local e lista de novo.
    InstallExtension {
        /// Raiz do workspace aberto (vazia sem pasta).
        workspace_root: PathBuf,
        /// Pasta com `plugin.toml`.
        folder: PathBuf,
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
    /// Operação do painel Git.
    Scm(koda_core::ScmRequest),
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
        rev_id: RevisionId,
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
        /// UUID persistente quando `[untitled]` e `recovery.mode != "off"`.
        wal_uuid: Option<[u8; 16]>,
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
    /// Recuperação de Crash-Recovery WAL ao abrir `path`.
    WalRecoverDocument {
        /// Documento aberto.
        doc_id: DocumentId,
        /// Caminho do arquivo base em disco.
        path: PathBuf,
    },
    /// Recuperação de rascunho `[untitled]` persistido na sessão pelo UUID do WAL.
    WalRecoverUntitled {
        /// Documento `[untitled]` recém-criado.
        doc_id: DocumentId,
        /// UUID determinístico do arquivo WAL.
        wal_uuid: [u8; 16],
    },
    /// Carrega `sessions/<blake3_16hex>.ksess` adquirindo sidecar `.lock` não bloqueante.
    LoadSession {
        /// Loja configurada de sessão e estado.
        store: SessionStore,
        /// Diretório raiz do workspace.
        workspace_root: PathBuf,
    },
    /// Persiste instantâneo `KODASESS v1` em worker I/O quando detentor do lock.
    SaveSession {
        /// Loja configurada de sessão e estado.
        store: SessionStore,
        /// Diretório raiz do workspace.
        workspace_root: PathBuf,
        /// Payload binário serializável.
        record: SessionRecord,
        /// Opções de privacidade (`persist_search_history`).
        options: SessionWriteOptions,
        /// Indica propriedade exclusiva do sidecar `.lock`.
        session_writer: bool,
    },
    /// Registra/promove workspace em `recent_workspaces.toml` sob `recent.lock`.
    RecordRecentWorkspace {
        /// Loja configurada de sessão e estado.
        store: SessionStore,
        /// Diretório raiz do workspace aberto.
        workspace_root: PathBuf,
        /// Teto configurável de entradas mantidas.
        max_entries: usize,
    },
    /// Carrega a lista ordenada de workspaces recentes para `PickerKind::RecentWorkspaces`.
    LoadRecentWorkspaces {
        /// Loja configurada de sessão e estado.
        store: SessionStore,
        /// Geração monotônica do picker aberto.
        generation: u64,
        /// Sequência monotônica de submissão para impedir sobrescrita fora de ordem entre workers.
        seq: u64,
        /// Teto configurável de entradas.
        max_entries: usize,
    },
    /// Remove caminhos inexistentes de `recent_workspaces.toml` em background.
    PruneRecentWorkspaces {
        /// Loja configurada de sessão e estado.
        store: SessionStore,
        /// Sequência monotônica de submissão.
        seq: u64,
        /// Teto configurável após poda.
        max_entries: usize,
    },
    /// Lista entradas imediatas de um diretório para [`koda_core::PathPickerState`].
    ListDirectoryForPicker {
        /// Identificador monotônico da requisição.
        req_id: u64,
        /// Diretório alvo da listagem.
        dir: PathBuf,
        /// Indica se entradas ocultas devem ser incluídas.
        show_hidden: bool,
    },
    /// Inicia busca paralela híbrida no workspace (`BufferSnapshot` + disco sem `mmap`).
    StartWorkspaceSearch(Box<WorkspaceSearchRequest>),
    /// Cancela instantaneamente a busca global ativa via `AtomicU64`.
    CancelWorkspaceSearch {
        /// Nova geração canceladora.
        search_gen: u64,
    },
    /// Executa transacionalmente `Replace All in Workspace` (documentos vivos + disco seguro).
    ApplyWorkspaceReplace(Box<WorkspaceReplaceRequest>),
    /// Verifica modificações externas em disco comparando [`FileFingerprint`] (`112 B`).
    CheckExternalModifications {
        /// Lista de documentos com caminho em disco para checar.
        targets: Vec<ExternalCheckTarget>,
    },
    /// Recarrega explicitamente um arquivo do disco, usando diff incremental se Tier 1.
    ReloadDocumentWithDiff {
        /// Documento destino.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
        /// Snapshot atual quando elegível para diff reversível Tier 1 (`<= 4 MiB`).
        snapshot: Option<BufferSnapshot>,
        /// `true` quando disparado explicitamente pelo usuário (`Reload from Disk`).
        force_reload: bool,
    },
    /// Calcula unified diff `imara-diff` entre disco e `local_snapshot` para `View Diff`.
    ComputeExternalDiff {
        /// Documento em conflito.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
        /// Snapshot atual do buffer local em memória.
        local_snapshot: BufferSnapshot,
    },
    /// Inicia drenagem em streaming de `stdin` (FD 0) com promoção Tier 2 cifrada `> 64 MiB`.
    StartStdinStream,
    /// Descarrega imediatamente o lote pendente do WAL (uso exclusivo em testes).
    #[cfg(test)]
    WalFlushNow(crossbeam_channel::Sender<()>),
}

/// Evento assíncrono produzido pelos workers e drenado na thread principal.
#[derive(Debug)]
pub enum WorkerEvent {
    /// Child output, break or exit.
    Run(koda_core::execution::RunEvent),
    /// Arquivo aberto com sucesso (pronto para exibição imediata; Tier 2 pode continuar indexando).
    FileLoaded {
        /// Caminho do arquivo aberto.
        path: PathBuf,
        /// Buffer carregado (Tier 1 ou Tier 2).
        buffer: TextBuffer,
        /// [`FileFingerprint`] (`112 B`) calculado no instante da abertura.
        fingerprint: Option<FileFingerprint>,
    },
    /// Recarregamento externo concluído com sucesso.
    FileReloaded {
        /// Documento atualizado.
        doc_id: DocumentId,
        /// Novo conteúdo carregado do disco.
        buffer: TextBuffer,
        /// [`FileFingerprint`] (`112 B`) do novo conteúdo em disco.
        fingerprint: Option<FileFingerprint>,
        /// `true` quando disparado pelo usuário em documento com alterações locais.
        force_reload: bool,
    },
    /// Progresso incremental ou conclusão da indexação Tier 2 em background (notificação *push*).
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
        /// [`FileFingerprint`] (`112 B`) recalculado imediatamente após gravação.
        fingerprint: Option<FileFingerprint>,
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
        /// Bounded navigation metadata.
        overview: Option<std::sync::Arc<koda_core::navigation::Overview>>,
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
    /// Extensões instaladas.
    ExtensionsListed {
        /// Itens encontrados.
        items: Vec<koda_core::extensions_panel::ExtensionItem>,
        /// Resultado de uma instalação.
        notice: Option<CompactString>,
    },
    /// Atualização passiva de `.git/HEAD` (funciona mesmo em `Restricted`).
    GitHeadUpdated {
        /// Branch ou SHA curto resolvido em Rust puro.
        head: Option<GitHeadInfo>,
    },
    /// Resposta do painel Git.
    Scm(koda_core::ScmResponse),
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
        rev_id: RevisionId,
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
        rev_id: Option<RevisionId>,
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
    /// Falha ao salvar um [`BufferSnapshot`] específico (aborta `PendingCloseQueue` imediatamente).
    SaveFailed {
        /// Documento cujo salvamento falhou.
        doc_id: DocumentId,
        /// Revisão associada à tentativa que falhou.
        rev: u64,
        /// Caminho de destino.
        path: PathBuf,
        /// Mensagem descritiva do erro.
        message: String,
    },
    /// Resultado assíncrono de [`WorkerJob::ListDirectoryForPicker`].
    PickerDirListed {
        /// Identificador monotônico da requisição.
        req_id: u64,
        /// Diretório listado.
        dir: PathBuf,
        /// Entradas ordenadas encontradas em `dir`.
        entries: Vec<PickerDirEntry>,
    },
    /// Falha recuperável ao listar diretório em [`WorkerJob::ListDirectoryForPicker`].
    PickerDirListFailed {
        /// Identificador monotônico da requisição.
        req_id: u64,
        /// Mensagem legível do erro de E/S.
        message: CompactString,
    },
    /// Recuperação concluída para rascunho `[untitled]` referenciado por `wal_uuid`.
    WalRecoveredUntitled {
        /// Documento `[untitled]` criado na sessão.
        doc_id: DocumentId,
        /// UUID do arquivo WAL recuperado.
        wal_uuid: [u8; 16],
        /// Buffer reconstituído com todas as transações íntegras.
        buffer: TextBuffer,
        /// Quantidade de registros aplicados.
        recovered_records: usize,
    },
    /// Conclusão da leitura assíncrona de `sessions/<blake3_16hex>.ksess` + sidecar `.lock`.
    SessionLoaded {
        /// Workspace alvo.
        workspace_root: PathBuf,
        /// `true` se o sidecar `.lock` exclusivo foi adquirido.
        session_writer: bool,
        /// Guard do sidecar mantido em vida durante a sessão primária.
        lock_guard: Option<SessionLockGuard>,
        /// Registro deserializado caso íntegro (`None` se ausente/efêmero/corrompido).
        record: Option<SessionRecord>,
        /// Aviso não-fatal caso o `.ksess` anterior tenha falhado na verificação `BLAKE3`.
        error: Option<String>,
    },
    /// Lista ordenada de workspaces recentes carregada ou atualizada após poda em background.
    RecentWorkspacesLoaded {
        /// Geração do picker (`0` em atualização silenciosa vinda de `PruneRecentWorkspaces`).
        generation: u64,
        /// Sequência monotônica do trabalho que originou esta resposta.
        seq: u64,
        /// Entradas ordenadas por último acesso descendente.
        entries: Vec<RecentWorkspaceEntry>,
    },
    /// Lote da busca paralela global no workspace (Estágio 1 imediato ou lotes de disco).
    WorkspaceSearchBatch {
        /// Geração correspondente.
        search_gen: u64,
        /// Grupos de arquivos e matches encontrados neste lote.
        files: Vec<SearchFileBatch>,
        /// `true` quando atingiu `max_matches`.
        truncated: bool,
    },
    /// Conclusão da execução de busca global no workspace.
    WorkspaceSearchFinished {
        /// Geração correspondente.
        search_gen: u64,
        /// `true` quando atingiu `max_matches`.
        truncated: bool,
        /// Erro de sintaxe em regex/glob, se houver.
        regex_error: Option<String>,
    },
    /// Relatório final da substituição global no workspace.
    WorkspaceReplaceFinished(WorkspaceReplaceReport),
    /// Recarga incremental via `imara-diff` preservando cursores, scroll, `MarkTree` e `History`.
    ExternalFileDiffReload {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada no instante de captura do snapshot base.
        expected_revision: u64,
        /// `ChangeSet` mínimo calculado fora da thread principal.
        changeset: ChangeSet,
        /// Novo [`FileFingerprint`] observado em disco.
        fingerprint: FileFingerprint,
        /// Terminação de linha detectada na versão do disco.
        line_ending: Option<LineEnding>,
        /// `true` quando escolhido explicitamente via `Reload from Disk`.
        force_clean_on_dirty: bool,
    },
    /// Atualiza apenas o [`FileFingerprint`] quando mtime mudou sem alteração textual.
    ExternalFileFingerprintSynced {
        /// Documento sincronizado.
        doc_id: DocumentId,
        /// Novo [`FileFingerprint`] em disco.
        fingerprint: FileFingerprint,
    },
    /// Modificação externa detectada em documento sujo (`ExternalConflict::ModifiedOnDisk`).
    ExternalFileConflict {
        /// Documento afetado.
        doc_id: DocumentId,
        /// [`FileFingerprint`] observado no arquivo modificado em disco.
        fingerprint: Option<FileFingerprint>,
    },
    /// Arquivo em disco foi removido ou renomeado externamente (`ExternalConflict::DeletedOnDisk`).
    ExternalFileDeleted {
        /// Documento afetado.
        doc_id: DocumentId,
    },
    /// Unified diff gerado via `imara-diff` pronto para abertura em aba somente-leitura.
    ExternalDiffReady {
        /// Documento origem em conflito.
        doc_id: DocumentId,
        /// Título da aba somente-leitura.
        title: CompactString,
        /// Texto formatado em unified diff.
        diff_text: String,
    },
    /// Conclusão do streaming de `stdin` em background (Tier 1 ou Tier 2 `BackingStore` cifrado).
    StdinLoaded {
        /// Buffer carregado do stream `stdin`.
        buffer: TextBuffer,
    },
    /// Falha ao ler fluxo `stdin`.
    StdinFailed {
        /// Descrição do erro reportado pelo worker.
        message: String,
    },
}
