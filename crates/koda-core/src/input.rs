//! Eventos de entrada normalizados ([`InputEvent`] e [`ImeEvent`]) consumidos
//! por [`crate::EditorCore::dispatch`].
//!
//! Abstrai completamente `winit` e qualquer outro frontend (TUI/CLI/testes),
//! mantendo o núcleo 100% determinístico e independente de janela.

use core::ops::Range;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use compact_str::CompactString;
use koda_text::{ChangeSet, FoldCandidate, MatchSpan, PluginId, TextBuffer};

use crate::action::{Action, KeyStroke, Modifiers};
use crate::arena::{DocumentId, TermId};
use crate::config::{ConfigDiagnostic, EditorConfig};
use crate::dialog::{FileDialogOutcome, HostCapabilities, PickerDirEntry};
use crate::effect::{FormatTrigger, PluginMarkBatch};
use crate::file_tree::DirEntryData;
use crate::git::{GitBlameInfo, GitHeadInfo, GitHunkIndex};
use crate::lsp::{
    LspDiagnosticInput, LspPositionEncoding, LspRequestKind, LspResponsePayload,
    LspServerCapabilitiesSummary,
};
use crate::overlay::{PickerItem, PickerKind};
use crate::search_protocol::{SearchFileBatch, WorkspaceReplaceReport};
use crate::syntax::SyntaxMode;
use crate::terminal::TermViewportSnapshot;
use crate::trust::{CommandOrigin, TrustState};

/// Eventos do ciclo de composição IME do sistema operacional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImeEvent {
    /// Sessão IME ativada.
    Enabled,
    /// Texto provisório de composição com sub-seleção opcional em bytes.
    Preedit {
        /// Conteúdo provisório (vazio indica limpeza do preedit).
        text: CompactString,
        /// Intervalo opcional `(start, end)` em bytes dentro de `text`.
        cursor: Option<(usize, usize)>,
    },
    /// Texto confirmado pelo IME para inserção definitiva no documento.
    Commit(CompactString),
    /// Sessão IME encerrada (limpa qualquer preedit ativo).
    Disabled,
}

/// Evento de entrada despachado para [`crate::EditorCore::dispatch`].
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    /// Console output or stop location.
    Run(crate::execution::RunEvent),
    /// Navigation data from the syntax worker.
    OverviewReady {
        /// File.
        doc_id: DocumentId,
        /// Source revision.
        rev: u64,
        /// Overview if inside the size limits.
        overview: Option<std::sync::Arc<crate::navigation::Overview>>,
    },
    /// Pressionamento de tecla contendo [`KeyStroke`] e texto confirmado opcional
    /// extraído de `KeyEvent::text` (suportando *dead keys* ABNT2 / US-Intl).
    Key {
        /// Combinação de tecla lógica, código físico opcional e modificadores.
        stroke: KeyStroke,
        /// Texto UTF-8 produzido pelo teclado/SO, se houver.
        text: Option<CompactString>,
    },
    /// Evento de composição IME (`Enabled`, `Preedit`, `Commit`, `Disabled`).
    Ime(ImeEvent),
    /// Ação semântica direta (útil para menus, paleta de comandos e testes).
    Action(Action),
    /// Rolagem do viewport em linhas ou pixels.
    Scroll {
        /// Deslocamento horizontal.
        dx: f32,
        /// Deslocamento vertical (positivo avança/desce no documento).
        dy: f64,
        /// Se `true`, `dx`/`dy` estão em pixels; se `false`, em linhas.
        in_pixels: bool,
    },
    /// Clique primário em coordenadas de viewport `(x, y)` em pixels com timestamp
    /// monotônico em milissegundos para detecção determinística de duplo/triplo clique.
    PointerDown {
        /// Coordenada horizontal em pixels.
        x: f32,
        /// Coordenada vertical em pixels.
        y: f32,
        /// Modificadores ativos durante o clique (ex.: `SHIFT` estende seleção, `ALT` adiciona cursor).
        mods: Modifiers,
        /// Timestamp monotônico em milissegundos (baseado no início do app ou teste determinístico).
        timestamp_ms: u64,
    },
    /// Arraste com botão primário pressionado em coordenadas `(x, y)` em pixels.
    PointerDrag {
        /// Coordenada horizontal em pixels.
        x: f32,
        /// Coordenada vertical em pixels.
        y: f32,
    },
    /// Clique secundário (botão direito) em `(x, y)`: abre o menu de contexto do alvo
    /// (Explorador ou área de texto).
    ContextMenu {
        /// Coordenada horizontal em pixels.
        x: f32,
        /// Coordenada vertical em pixels.
        y: f32,
    },
    /// Clique com o botão do meio em `(x, y)`: fecha a aba sob o ponteiro.
    MiddleClick {
        /// Coordenada horizontal em pixels.
        x: f32,
        /// Coordenada vertical em pixels.
        y: f32,
    },
    /// Liberação do botão primário do mouse, encerrando qualquer arraste/auto-scroll ativo.
    PointerUp {
        /// Coordenada horizontal em pixels.
        x: f32,
        /// Coordenada vertical em pixels.
        y: f32,
    },
    /// Pausa do ponteiro do mouse (*dwell* ~450 ms) sobre a área de texto para disparar `Hover`.
    PointerHoverDwell {
        /// Coordenada horizontal em pixels no viewport.
        x: f32,
        /// Coordenada vertical em pixels no viewport.
        y: f32,
    },
    /// Movimento leve do ponteiro (sem botão pressionado) para atualizar hover na barra lateral.
    PointerMove {
        /// Coordenada horizontal em pixels no viewport.
        x: f32,
        /// Coordenada vertical em pixels no viewport.
        y: f32,
    },
    /// Passo periódico disparado pelo host (`ControlFlow::WaitUntil`) enquanto um
    /// arraste de seleção mantém o ponteiro fora dos limites da viewport.
    AutoScrollTick {
        /// Intervalo decorrido em milissegundos.
        dt_ms: u32,
    },
    /// Texto entregue pelo host em resposta a [`crate::CoreEffect::RequestClipboardPaste`].
    ClipboardPaste(String),
    /// Sinaliza que o token de sequência do clipboard externo permaneceu inalterado
    /// desde a última cópia interna, permitindo colagem zero-copy do [`crate::ClipboardPayload`]
    /// interno via `apply_bulk_single_pass` sem alocação de `String`.
    ClipboardPasteInternal,
    /// Buffer Tier 2 promovido em arquivo temporário quando uma colagem externa
    /// ultrapassou o limiar `TIER2_THRESHOLD_BYTES` (8 MiB).
    ClipboardPasteBuffer(TextBuffer),
    /// Colagem atômica de primeira classe (ex.: *Bracketed Paste* do terminal),
    /// inserida como uma única transação `ChangeSet` e um único nó no `History`,
    /// sem disparar atalhos nem auto-indentação intermediária.
    Paste(CompactString),
    /// Confirmação do host de que [`crate::CoreEffect::SaveSnapshot`] concluiu com sucesso.
    SaveCompleted {
        /// Documento salvo.
        doc_id: DocumentId,
        /// Revisão que foi persistida em disco.
        rev: u64,
        /// Nova geração imutável (`G+1`) já 100% indexada em passagem única
        /// quando aplicável (documentos Tier 2 / acima do limiar).
        rebound_buffer: Option<TextBuffer>,
    },
    /// Notificação do host de que [`crate::RuntimeEffect::SaveSnapshot`] falhou.
    SaveFailed {
        /// Documento cujo salvamento falhou.
        doc_id: DocumentId,
        /// Revisão associada à tentativa que falhou.
        rev: u64,
        /// Mensagem descritiva do erro de gravação.
        message: CompactString,
    },
    /// Capacidades reportadas pelo host de UI (`koda-app` vs `koda-tui`).
    HostCapabilitiesUpdated(HostCapabilities),
    /// Resultado assíncrono de [`crate::RuntimeEffect::ListDirectoryForPicker`].
    PickerDirListed {
        /// Identificador monotônico da requisição.
        req_id: u64,
        /// Diretório listado.
        dir: PathBuf,
        /// Entradas ordenadas encontradas no diretório.
        entries: Vec<PickerDirEntry>,
    },
    /// Erro de I/O ao listar diretório solicitado para o [`crate::PathPickerState`].
    PickerDirListFailed {
        /// Identificador monotônico da requisição.
        req_id: u64,
        /// Mensagem de erro legível.
        message: CompactString,
    },
    /// Resposta assíncrona de [`crate::HostEffect::ShowFileDialog`].
    FileDialogCompleted {
        /// Identificador monotônico da requisição.
        req_id: u64,
        /// Desfecho retornado pelo diálogo nativo.
        outcome: FileDialogOutcome,
    },
    /// Abre uma pasta como nova raiz de workspace no explorador/LSP/Git/picker.
    OpenWorkspaceFolder {
        /// Caminho do diretório raiz escolhido.
        path: PathBuf,
    },
    /// Solicitação de fechamento da janela/sessão originada pelo SO (`CloseRequested` / `Ctrl+Q`).
    CloseRequested,
    /// Notificação do host de que um arquivo foi carregado do disco.
    FileLoaded {
        /// Caminho do arquivo aberto.
        path: PathBuf,
        /// Buffer carregado via `TextBuffer::open_file`.
        buffer: TextBuffer,
    },
    /// Notificação do host de que um documento aberto foi recarregado do disco após
    /// alteração externa detectada no diretório pai (aplicado apenas se não modificado).
    ExternalFileReloaded {
        /// Documento alvo do recarregamento.
        doc_id: DocumentId,
        /// Novo buffer recarregado via `TextBuffer::open_file`.
        buffer: TextBuffer,
    },
    /// Lote progressivo ou final de ocorrências produzido pelo worker de busca streaming.
    SearchResults {
        /// Geração da busca para descartar eventos obsoletos.
        generation: u64,
        /// Documento pesquisado.
        doc_id: DocumentId,
        /// Ocorrências acumuladas/adicionais desta atualização.
        matches: Vec<MatchSpan>,
        /// Quando `true`, substitui `all_matches`; quando `false`, anexa o lote incremental.
        replace_existing: bool,
        /// Total de ocorrências encontradas até o momento.
        total_matches: usize,
        /// Indica se o teto `max_search_matches` foi atingido.
        truncated: bool,
        /// Indica se a varredura em background terminou.
        finished: bool,
        /// Mensagem de erro (regex inválida ou I/O), se houver.
        error: Option<CompactString>,
    },
    /// Resultado pronto de `Replace All` em caminho rápido atômico (`ChangeSet`).
    ReplaceAllReady {
        /// Geração da operação.
        generation: u64,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada do documento (descarta se editado concorrentemente).
        doc_rev: u64,
        /// `ChangeSet` completo em passagem única para `apply_bulk_changeset`.
        changeset: ChangeSet,
        /// Quantidade de ocorrências substituídas.
        replacement_count: usize,
    },
    /// Resultado de `Replace All` em fallback streaming para arquivo temporário Tier 2.
    ReplaceAllStreamed {
        /// Geração da operação.
        generation: u64,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada do documento.
        doc_rev: u64,
        /// Novo [`TextBuffer`] reaberto em Tier 2 a partir do arquivo temporário.
        buffer: TextBuffer,
        /// Quantidade de ocorrências substituídas.
        replacement_count: usize,
    },
    /// Conclusão assíncrona do transbordo de uma revisão fria do `History` para o `BackingStore`.
    HistoryRevisionSpilled {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Identificador da revisão transbordada.
        rev_id: koda_text::RevisionId,
        /// Época validada contra coalescência concorrente.
        spill_epoch: u64,
        /// Transformação direta apontando para frames do `BackingStore`.
        changes: ChangeSet,
        /// Transformação inversa apontando para frames do `BackingStore`.
        inverse: ChangeSet,
    },
    /// Conclusão assíncrona da promoção Tier 2 cifrada de um buffer `[untitled] > 64 MiB`.
    UntitledPromoted {
        /// Documento `[untitled]` promovido.
        doc_id: DocumentId,
        /// Revisão base capturada antes da serialização em background.
        doc_rev: u64,
        /// Novo buffer Tier 2 respaldado pelo `BackingStore` cifrado.
        buffer: TextBuffer,
    },
    /// Falha recuperável no transbordo de histórico ou promoção `[untitled]`.
    HistorySpillFailed {
        /// Documento afetado.
        doc_id: DocumentId,
        /// Revisão que falhou (`None` quando a falha foi de promoção `[untitled]`).
        rev_id: Option<koda_text::RevisionId>,
    },
    /// Resultados filtrados (estágio 1 + estágio 2 `frizbee`) para Command Palette / Quick Open.
    PickerResults {
        /// Geração da consulta do picker.
        generation: u64,
        /// Modalidade do picker.
        kind: PickerKind,
        /// Itens visíveis ordenados com `match_indices`.
        items: Vec<PickerItem>,
        /// Total de candidatos indexados.
        total_candidates: usize,
        /// Indica se a varredura `ignore::WalkParallel` ainda está em andamento.
        indexing: bool,
    },
    /// Nova configuração validada pronta para aplicação atômica (`Arc<EditorConfig>`).
    ConfigReloaded {
        /// Configuração validada.
        config: Arc<EditorConfig>,
    },
    /// Diagnósticos de erro ao recarregar `config.toml` (mantém a configuração ativa intacta).
    ConfigError {
        /// Erros coletados pelo parser recuperável `toml-spanner`.
        diagnostics: Vec<ConfigDiagnostic>,
    },
    /// Notificação do worker `koda-syntax` com o estado sintático resolvido para `(doc_id, rev)`.
    SyntaxUpdated {
        /// Documento atualizado.
        doc_id: DocumentId,
        /// Revisão do documento correspondente ao resultado sintático.
        rev: u64,
        /// Modo sintático ativo (`Active(lang)`, `Plain` ou `PlainLargeFile`).
        mode: SyntaxMode,
    },
    /// Notificação do worker `koda-syntax` com faixas dobráveis extraídas via `folds.scm`.
    SyntaxFoldsUpdated {
        /// Documento atualizado.
        doc_id: DocumentId,
        /// Revisão do documento correspondente às faixas extraídas.
        rev: u64,
        /// Candidatos de dobra extraídos pela gramática Tree-sitter.
        folds: Vec<FoldCandidate>,
    },
    /// Disparo do timer curto de coalescência para descarregar `didChange` LSP pendentes.
    LspFlushTick,
    /// Notificação de que um servidor LSP concluiu `initialize` → `initialized` e negociou encoding.
    LspServerReady {
        /// Identificador lógico do servidor (ex.: `"rust-analyzer"`).
        server_id: CompactString,
        /// Linguagens atendidas por este servidor.
        language_ids: Vec<CompactString>,
        /// Codificação de coluna efetivamente negociada (`Utf8` ou `Utf16`).
        encoding: LspPositionEncoding,
        /// Resumo das capacidades anunciadas pelo servidor (gatilhos, inlay hints, rename, etc.).
        capabilities: LspServerCapabilitiesSummary,
    },
    /// Lote de diagnósticos publicados por um servidor LSP (`textDocument/publishDiagnostics`).
    LspDiagnostics {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Identificador do servidor emissor (ex.: `"rust-analyzer"`).
        server_id: CompactString,
        /// Versão `lsp_version` referenciada pelo servidor (ou `None` se omitida).
        version: Option<i32>,
        /// Codificação de coluna usada nas posições deste lote.
        encoding: LspPositionEncoding,
        /// Conjunto completo de diagnósticos ativos deste servidor para `doc_id`.
        diagnostics: Vec<LspDiagnosticInput>,
    },
    /// Atualização agregada de progresso (`$/progress`) para exibição na barra de status.
    LspProgress {
        /// Servidor emissor.
        server_id: CompactString,
        /// Texto compacto de progresso (`None` quando ocioso).
        status_text: Option<CompactString>,
    },
    /// Notificação de encerramento/falha de um servidor LSP (limpa diagnósticos daquele servidor).
    LspServerStopped {
        /// Servidor encerrado.
        server_id: CompactString,
        /// Motivo legível do encerramento.
        reason: CompactString,
    },
    /// Resposta assíncrona a uma requisição interativa, validada pela tripla `(doc_id, lsp_version, generation)`.
    LspResponse {
        /// Documento original da requisição.
        doc_id: DocumentId,
        /// Versão `lsp_version` no instante do envio.
        lsp_version: i32,
        /// Geração monotônica da requisição.
        generation: u64,
        /// Categoria da requisição.
        kind: LspRequestKind,
        /// Carga tipada retornada pelo servidor.
        response: LspResponsePayload,
        /// Erro JSON-RPC reportado, se houver.
        error: Option<CompactString>,
    },
    /// Solicitação servidor → cliente (`workspace/inlayHint/refresh`) para recarregar inlays visíveis.
    LspInlayHintRefresh,
    /// Resposta do worker OS ao Estágio 1 ([`crate::CoreEffect::PrepareWorkspaceEdit`]).
    WorkspaceEditPrepared {
        /// Identificador da transação de `WorkspaceEdit`.
        tx_id: u64,
        /// `Ok(())` se todos os arquivos fechados e pré-condições foram preparados; `Err(msg)` em falha.
        result: Result<(), CompactString>,
    },
    /// Confirmação do worker OS após o Estágio 2 ([`crate::CoreEffect::CommitWorkspaceEdit`]).
    WorkspaceEditCommitted {
        /// Identificador da transação concluída.
        tx_id: u64,
        /// Quantidade de arquivos fechados promovidos + ops estruturais, ou erro de commit.
        result: Result<usize, CompactString>,
    },
    /// Atualização do estado de *Workspace Trust* avaliado pelo host (`koda-plugin`).
    WorkspaceTrustChanged {
        /// Novo estado criptograficamente verificado (`Restricted`, `Trusted` ou `StaleConfig`).
        state: TrustState,
    },
    /// Tentativa de invocação de comando originada por link clicável, resposta LSP ou plugin
    /// (bloqueada automaticamente para comandos privilegiados de Trust/instalação).
    InvokeExternalCommand {
        /// Identificador canônico do comando solicitado.
        command_id: CompactString,
        /// Origem da invocação para verificação de privilégios.
        origin: CommandOrigin,
    },
    /// Resultado de uma operação de formatação em background (`CoreEffect::FormatBuffer`),
    /// já convertido em um [`ChangeSet`] atômico pelo diff em dois estágios.
    FormatCompleted {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada no instante do disparo (descarta se o documento mudou).
        expected_rev: u64,
        /// Origem do disparo (`Manual` ou `OnSave`).
        trigger: FormatTrigger,
        /// [`ChangeSet`] mínimo pronto para `apply_bulk_changeset` (`None` = NoOp / sem alterações).
        changeset: Option<ChangeSet>,
        /// Mensagem informativa opcional para a barra de status.
        status_message: Option<CompactString>,
        /// Mensagem de erro/timeout opcional (no modo `OnSave`, o salvamento prossegue normalmente).
        error: Option<CompactString>,
    },
    /// Resultado assíncrono de [`crate::CoreEffect::InvokePluginCommand`] produzido pelo
    /// worker de plugins (`wasmi 2.0.3`), sujeito à validação de `expected_rev` e limites
    /// UTF-8/`\r\n` antes do commit atômico do `ChangeSet` e do [`PluginMarkBatch`].
    PluginResult {
        /// Identificador numérico estável do plugin para isolamento na `MarkTree`.
        plugin_id: PluginId,
        /// Identificador textual do comando executado.
        command_id: CompactString,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada no instante do disparo (descarta se o documento mudou).
        expected_rev: u64,
        /// Edições propostas pelo plugin (validadas em UTF-8/`\r\n` antes de montar `ChangeSet`).
        edits: Vec<(Range<usize>, CompactString)>,
        /// Lote opcional de marcas a aplicar na camada isolada do plugin na `MarkTree`.
        marks: Option<PluginMarkBatch>,
        /// Mensagem de status/resposta opcional definida via `koda_env::set_response`.
        response_message: Option<CompactString>,
        /// Erro recuperável reportado pelo runtime/guarda (ex.: `OutOfFuel`, `CapabilityDenied`).
        error: Option<CompactString>,
    },
    /// Atualização passiva do `HEAD` Git lido em Rust puro (funciona mesmo em `Restricted`).
    GitHeadUpdated {
        /// Branch ativa ou SHA curto *detached* (`None` fora de repositório Git).
        head: Option<GitHeadInfo>,
    },
    /// Resposta do worker Git a um [`crate::ScmRequest`].
    Scm(crate::scm::ScmResponse),
    /// Extensões instaladas, listadas pelo host.
    ExtensionsListed {
        /// Itens encontrados.
        items: Vec<crate::extensions_panel::ExtensionItem>,
        /// Resultado de uma instalação, para a barra de status.
        notice: Option<CompactString>,
    },
    /// Resultado de `git status --porcelain=v2 -z` com máscaras propagadas para diretórios ancestrais.
    GitStatusUpdated {
        /// Branch/HEAD reportado nos cabeçalhos do status.
        head: Option<GitHeadInfo>,
        /// Máscaras de status (`GIT_STATUS_*`) por arquivo relativo à raiz do repo.
        file_masks: HashMap<PathBuf, u8>,
        /// Máscaras agregadas (`OR`) por diretório relativo ancestral.
        dir_masks: HashMap<PathBuf, u8>,
    },
    /// Resultado do cálculo de *gutter diffs* (`imara-diff 0.2.0`) para `(doc_id, rev)`.
    GitHunksUpdated {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão monotônica correspondente ao cálculo (descarta se obsoleta).
        rev: u64,
        /// Novo [`GitHunkIndex`] (ou `None` quando não rastreado, restrito ou acima do limite).
        index: Option<GitHunkIndex>,
    },
    /// Resultado de *inline blame* sob demanda para `(doc_id, rev, line_0based)`.
    GitBlameReady {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão monotônica do documento no momento da consulta.
        rev: u64,
        /// Linha lógica 0-based consultada.
        line_0based: u32,
        /// Metadados de blame resolvidos (`None` quando arquivo não rastreado ou indisponível).
        blame: Option<GitBlameInfo>,
    },
    /// Disparo do timer de *debounce* (~200 ms) para recálculo de gutter diffs após edições.
    GitDiffDebounceTick,
    /// Inicialização da raiz do Explorador de Arquivos com seus filhos imediatos.
    FileTreeSetRoot {
        /// Diretório raiz do workspace.
        root: PathBuf,
        /// Identidade `(dev, ino)` da raiz, se disponível.
        root_file_id: Option<(u64, u64)>,
        /// Filhos imediatos da raiz classificados via `IncrementalIgnore`.
        entries: Vec<DirEntryData>,
        /// Quando `true`, torna o `SidebarDock` visível automaticamente.
        open_sidebar: bool,
    },
    /// Resultado assíncrono de leitura imediata de um diretório expandido na sidebar.
    FileTreeDirLoaded {
        /// Identificador do nó diretório na arena.
        node_id: u32,
        /// Caminho do diretório lido.
        path: PathBuf,
        /// Geração monotônica para descarte de respostas obsoletas.
        generation: u64,
        /// Identidade `(dev, ino)` do diretório lido, se disponível.
        dir_file_id: Option<(u64, u64)>,
        /// Filhos imediatos lidos.
        entries: Vec<DirEntryData>,
        /// `true` quando um ciclo de symlink `(dev, ino)` foi detectado e bloqueado.
        symlink_cycle: bool,
        /// Erro recuperável de I/O, se houver.
        error: Option<CompactString>,
    },
    /// Notificação debounced do watcher adaptativo de que diretórios expandidos sofreram mudanças.
    FileTreeDirsChanged {
        /// Diretórios expandidos a recarregar.
        dirs: Vec<PathBuf>,
    },
    /// Notificação de `Flag::Rescan` do `notify 9.0.0` (ou edição em `.gitignore`): recarrega apenas
    /// os diretórios atualmente expandidos.
    FileTreeRescanExpanded,
    /// Conclusão de criação, renomeação ou exclusão de arquivo no worker OS.
    FileTreeOpCompleted {
        /// Nome curto da operação (`"create"`, `"rename"`, `"delete"`).
        operation: CompactString,
        /// Diretório pai afetado a recarregar.
        affected_dir: PathBuf,
        /// Caminho criado ou renomeado (para abrir/selecionar opcionalmente).
        created_or_renamed_path: Option<PathBuf>,
        /// Erro reportado pelo worker ou guarda de segurança, se houver.
        error: Option<CompactString>,
    },
    /// Atualização do estado de modificadores do teclado (`Ctrl`/`Shift`/`Alt`) para `Ctrl+Hover`.
    ModifiersChanged(Modifiers),
    /// Atualização coalescida de viewport vinda do [`koda_runtime::TermHub`].
    TermSnapshotUpdated {
        /// Novo snapshot da janela visível do terminal.
        snapshot: TermViewportSnapshot,
    },
    /// Notificação de que o processo filho de `term_id` encerrou.
    TermExited {
        /// Identificador da sessão encerrada.
        term_id: TermId,
        /// Código de saída retornado pelo processo filho.
        exit_code: Option<i32>,
    },
    /// Redimensionamento do viewport da janela em pixels.
    Resize {
        /// Nova largura em pixels.
        width: f32,
        /// Nova altura em pixels.
        height: f32,
    },
    /// Resultado de recuperação automática via Crash-Recovery WAL ao abrir `path`.
    WalRecovered {
        /// Documento aberto alvo da recuperação.
        doc_id: DocumentId,
        /// Caminho do arquivo recuperado.
        path: PathBuf,
        /// Buffer reconstituído com as transações válidas do WAL.
        buffer: TextBuffer,
        /// Quantidade de transações aplicadas na recuperação.
        recovered_records: usize,
    },
    /// Aviso de que o WAL existente para `path` foi rejeitado por mutação externa
    /// (`(file_len, mtime_ns, file_id)` ou pré-hash `BLAKE3`).
    WalRecoveryRejected {
        /// Caminho do arquivo cujo WAL foi rejeitado.
        path: PathBuf,
        /// Motivo resumido para exibição não-bloqueante na barra de status.
        reason: CompactString,
    },
    /// Resultado da recuperação de um rascunho `[untitled]` via `wal_uuid`.
    WalRecoveredUntitled {
        /// Documento `[untitled]` recém-criado para receber o conteúdo recuperado.
        doc_id: DocumentId,
        /// UUID associado ao arquivo WAL em disco.
        wal_uuid: [u8; 16],
        /// Buffer recuperado com todas as transações íntegras.
        buffer: TextBuffer,
        /// Quantidade de transações reaplicadas.
        recovered_records: usize,
    },
    /// Sessão `KODASESS v1` carregada pelo worker I/O (ou vazia se inexistente/inválida).
    SessionLoaded {
        /// Workspace alvo desta sessão carregada.
        workspace_root: PathBuf,
        /// Estado deserializado caso exista `.ksess` íntegro (`None` se ausente/efêmero).
        snapshot: Option<crate::session_types::SessionSnapshotData>,
        /// Indica se esta instância obteve o lock exclusivo no sidecar `.lock`.
        session_writer: bool,
    },
    /// Lista ordenada de projetos recentes carregada (ou atualizada após poda em background).
    RecentWorkspacesLoaded {
        /// Geração do picker (`0` quando emitida pela poda silenciosa em background).
        generation: u64,
        /// Entradas ordenadas por último acesso descendente.
        entries: Vec<crate::session_types::RecentWorkspaceItem>,
    },
    /// Disparo do timer coalescido de *debounce* (`100 ms`) para iniciar busca global.
    WorkspaceSearchDebounceTick,
    /// Lote parcial ou imediato (Estágio 1 buffers vivos ou chunk de 16 ms / 512 matches) da busca global.
    WorkspaceSearchBatch {
        /// Geração associada à busca (lotes obsoletos são descartados em `O(1)`).
        search_gen: u64,
        /// Grupos de arquivos e ocorrências deste lote.
        files: Vec<SearchFileBatch>,
        /// `true` se o teto global de ocorrências foi atingido neste lote.
        truncated: bool,
    },
    /// Conclusão da execução paralela de busca global no workspace.
    WorkspaceSearchFinished {
        /// Geração associada à busca.
        search_gen: u64,
        /// `true` se os resultados atingiram o teto máximo configurável.
        truncated: bool,
        /// Erro de compilação de expressão regular, se houver.
        regex_error: Option<String>,
    },
    /// Conclusão do pipeline transacional de `Replace All in Workspace`.
    WorkspaceReplaceFinished(WorkspaceReplaceReport),
    /// Mudança de foco da janela/terminal pelo SO (com `true` disparamos rechecagem de disco).
    WindowFocused(bool),
    /// Mudança da preferência clara/escura do sistema operacional (`true` = escuro).
    SystemThemeChanged {
        /// `true` quando o tema do SO é escuro.
        is_dark: bool,
    },
    /// Abertura inicial de arquivo acompanhada de seu [`crate::FileFingerprint`] em disco.
    FileLoadedWithFingerprint {
        /// Caminho aberto.
        path: PathBuf,
        /// Buffer carregado via `TextBuffer::open_file`.
        buffer: TextBuffer,
        /// Fingerprint calculado no momento da abertura.
        fingerprint: Option<crate::FileFingerprint>,
    },
    /// Conclusão atômica de save atualizando [`crate::FileFingerprint`] sem falso positivo local.
    SaveCompletedWithFingerprint {
        /// Documento salvo.
        doc_id: DocumentId,
        /// Revisão persistida em disco.
        rev: u64,
        /// Nova geração `G+1` indexada para Tier 2.
        rebound_buffer: Option<TextBuffer>,
        /// Fingerprint calculado imediatamente após gravação e sync.
        fingerprint: Option<crate::FileFingerprint>,
    },
    /// Recarga completa (ex.: Tier 2) acompanhada do novo [`crate::FileFingerprint`].
    ExternalFileReloadedWithFingerprint {
        /// Documento recarregado.
        doc_id: DocumentId,
        /// Novo buffer recarregado do disco.
        buffer: TextBuffer,
        /// Fingerprint do arquivo recarregado.
        fingerprint: Option<crate::FileFingerprint>,
        /// Quando `true`, aplica mesmo em documento sujo (escolha explícita `Reload from Disk`).
        force_reload: bool,
    },
    /// Recarga incremental via `imara-diff` preservando seleções, scroll e `History` invertível.
    ExternalFileDiffReload {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão esperada no instante em que o snapshot de entrada foi capturado.
        expected_revision: u64,
        /// `ChangeSet` canônico computado fora da thread principal.
        changeset: ChangeSet,
        /// Novo fingerprint observado em disco.
        fingerprint: crate::FileFingerprint,
        /// Convenção de fim de linha detectada na versão do disco.
        line_ending: Option<crate::LineEnding>,
        /// `true` quando disparado pelo usuário via botão `Reload from Disk` em buffer sujo.
        force_clean_on_dirty: bool,
    },
    /// Atualiza apenas o [`crate::FileFingerprint`] após evento com conteúdo idêntico byte a byte.
    ExternalFileFingerprintSynced {
        /// Documento sincronizado.
        doc_id: DocumentId,
        /// Novo fingerprint com mesmo conteúdo.
        fingerprint: crate::FileFingerprint,
    },
    /// Modificação externa detectada enquanto o documento possui edições locais não salvas.
    ExternalFileConflict {
        /// Documento afetado.
        doc_id: DocumentId,
        /// Fingerprint observado no arquivo modificado em disco.
        fingerprint: Option<crate::FileFingerprint>,
    },
    /// Arquivo em disco foi removido ou renomeado externamente; força `is_dirty = true`.
    ExternalFileDeleted {
        /// Documento afetado.
        doc_id: DocumentId,
    },
    /// Diff unificado gerado via `imara-diff` pronto para abertura em aba somente-leitura.
    ExternalDiffReady {
        /// Documento de origem em conflito.
        doc_id: DocumentId,
        /// Título da aba somente-leitura (ex.: `"[Diff: main.rs]"`).
        title: CompactString,
        /// Conteúdo formatado em unified diff.
        diff_text: String,
    },
    /// Sinaliza início de drenagem assíncrona de `stdin` em worker enquanto a UI inicia.
    StdinStreamingStarted,
    /// Conclusão do streaming de `stdin` (Tier 1 até `64 MiB` ou Tier 2 `BackingStore` cifrado acima disso).
    StdinLoaded {
        /// Buffer carregado do stream `stdin`.
        buffer: TextBuffer,
    },
    /// Erro durante leitura do stream `stdin`.
    StdinFailed {
        /// Descrição do erro reportado pelo worker.
        message: String,
    },
}
