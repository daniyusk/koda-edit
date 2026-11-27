//! Tipagem enxuta e idiomática do Language Server Protocol (**LSP 3.17/3.18**).
//!
//! Construída estritamente sobre `serde`, `serde_json::value::RawValue` e
//! `url::Url` (Invariante 2 da Fase 4 — proibido `lsp-types` legado com
//! `fluent-uri` e proibido `sonic-rs`), cobrindo o subconjunto essencial do
//! ciclo de vida, sincronização de documentos, diagnósticos e inteligência de
//! código (`completion`, `hover`, `signatureHelp`, `definition`, `references`,
//! `codeAction`, `rename`, `inlayHint`, `workDoneProgress`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use koda_text::{
    ByteOffset, DEFAULT_FOLD_PLACEHOLDER, FoldCandidate, FoldKind, FoldOrigin, Point, PointUtf16,
    TextBuffer,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use url::Url;

use crate::LspError;
use crate::transport::RequestId;

/// Constantes canônicas de métodos do protocolo LSP 3.17/3.18.
pub mod methods {
    /// Requisição inicial de negociação de capacidades.
    pub const INITIALIZE: &str = "initialize";
    /// Notificação confirmando conclusão do handshake inicial.
    pub const INITIALIZED: &str = "initialized";
    /// Requisição de encerramento ordenado do servidor.
    pub const SHUTDOWN: &str = "shutdown";
    /// Notificação final solicitando término do processo servidor.
    pub const EXIT: &str = "exit";
    /// Notificação cooperativa de cancelamento de requisição *in-flight*.
    pub const CANCEL_REQUEST: &str = "$/cancelRequest";
    /// Notificação de progresso emitida pelo servidor.
    pub const PROGRESS: &str = "$/progress";
    /// Requisição servidor → cliente criando token de progresso.
    pub const WORK_DONE_PROGRESS_CREATE: &str = "window/workDoneProgress/create";
    /// Notificação de abertura de documento.
    pub const DID_OPEN: &str = "textDocument/didOpen";
    /// Notificação incremental/completa de alteração de documento.
    pub const DID_CHANGE: &str = "textDocument/didChange";
    /// Notificação de salvamento de documento.
    pub const DID_SAVE: &str = "textDocument/didSave";
    /// Notificação de fechamento de documento.
    pub const DID_CLOSE: &str = "textDocument/didClose";
    /// Notificação de publicação de diagnósticos.
    pub const PUBLISH_DIAGNOSTICS: &str = "textDocument/publishDiagnostics";
    /// Requisição de autocompletar.
    pub const COMPLETION: &str = "textDocument/completion";
    /// Requisição de resolução preguiçosa de item de completion.
    pub const COMPLETION_RESOLVE: &str = "completionItem/resolve";
    /// Requisição de documentação sob o cursor (*hover*).
    pub const HOVER: &str = "textDocument/hover";
    /// Requisição de ajuda de assinatura de função.
    pub const SIGNATURE_HELP: &str = "textDocument/signatureHelp";
    /// Requisição de ir para definição.
    pub const DEFINITION: &str = "textDocument/definition";
    /// Requisição de busca de referências.
    pub const REFERENCES: &str = "textDocument/references";
    /// Requisição de ações de código / *quick fixes*.
    pub const CODE_ACTION: &str = "textDocument/codeAction";
    /// Requisição de resolução preguiçosa de `CodeAction`.
    pub const CODE_ACTION_RESOLVE: &str = "codeAction/resolve";
    /// Requisição de pré-validação de renomeação simbólica.
    pub const PREPARE_RENAME: &str = "textDocument/prepareRename";
    /// Requisição de renomeação simbólica.
    pub const RENAME: &str = "textDocument/rename";
    /// Requisição de *inlay hints* em uma faixa de linhas.
    pub const INLAY_HINT: &str = "textDocument/inlayHint";
    /// Requisição de resolução preguiçosa de `InlayHint`.
    pub const INLAY_HINT_RESOLVE: &str = "inlayHint/resolve";
    /// Requisição servidor → cliente solicitando atualização dos *inlay hints*.
    pub const INLAY_HINT_REFRESH: &str = "workspace/inlayHint/refresh";
    /// Requisição de formatação de documento inteiro.
    pub const FORMATTING: &str = "textDocument/formatting";
    /// Requisição de formatação de faixa selecionada.
    pub const RANGE_FORMATTING: &str = "textDocument/rangeFormatting";
    /// Requisição de faixas dobráveis (*code folding*).
    pub const FOLDING_RANGE: &str = "textDocument/foldingRange";
}

/// Converte um caminho de arquivo local para [`Url`] `file://` de forma determinística
/// entre Unix e Windows (removendo prefixo verbatim `\\?\` quando aplicável).
pub fn file_path_to_url(path: &Path) -> Result<Url, LspError> {
    let normalized = strip_windows_verbatim(path);
    Url::from_file_path(&normalized).map_err(|()| LspError::InvalidPathUri(path.to_path_buf()))
}

/// Converte uma [`Url`] `file://` de volta para [`PathBuf`] local.
pub fn url_to_file_path(url: &Url) -> Result<PathBuf, LspError> {
    url.to_file_path()
        .map_err(|()| LspError::InvalidFileUrl(url.as_str().to_owned()))
}

#[cfg(windows)]
fn strip_windows_verbatim(path: &Path) -> PathBuf {
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

#[cfg(not(windows))]
fn strip_windows_verbatim(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Codificação de coluna negociada no handshake LSP 3.17/3.18 (`positionEncodings`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PositionEncodingKind {
    /// Deslocamentos em bytes UTF-8 (preferencial para `koda-text`).
    Utf8,
    /// Deslocamentos em unidades de código UTF-16 (padrão obrigatório LSP).
    Utf16,
    /// Deslocamentos em pontos de código Unicode (UTF-32).
    Utf32,
    /// Codificação customizada futura.
    Other(String),
}

impl PositionEncodingKind {
    /// Lista padrão anunciada pelo `koda-lsp` (`["utf-8", "utf-16"]`).
    #[must_use]
    pub fn default_client_encodings() -> Vec<Self> {
        vec![Self::Utf8, Self::Utf16]
    }

    /// Representação textual oficial no fio LSP.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16 => "utf-16",
            Self::Utf32 => "utf-32",
            Self::Other(s) => s.as_str(),
        }
    }
}

impl Serialize for PositionEncodingKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PositionEncodingKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "utf-8" => Self::Utf8,
            "utf-16" => Self::Utf16,
            "utf-32" => Self::Utf32,
            _ => Self::Other(raw),
        })
    }
}

/// Posição 0-based em um documento de texto (`line`, `character`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct Position {
    /// Linha lógica 0-based.
    pub line: u32,
    /// Coluna 0-based na codificação negociada (`utf-8` ou `utf-16`).
    pub character: u32,
}

impl Position {
    /// Constrói uma posição a partir de `(line, character)`.
    #[must_use]
    pub const fn new(line: u32, character: u32) -> Self {
        Self { line, character }
    }

    /// Constrói uma posição UTF-8 diretamente de [`koda_text::Point`].
    #[must_use]
    pub const fn from_point(point: Point) -> Self {
        Self {
            line: point.row,
            character: point.col_byte,
        }
    }

    /// Constrói uma posição UTF-16 diretamente de [`koda_text::PointUtf16`].
    #[must_use]
    pub const fn from_point_utf16(point: PointUtf16) -> Self {
        Self {
            line: point.row,
            character: point.col_utf16,
        }
    }
}

/// Intervalo semiaberto `[start, end)` em coordenadas LSP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Range {
    /// Posição inicial (inclusiva).
    pub start: Position,
    /// Posição final (exclusiva).
    pub end: Position,
}

impl Range {
    /// Constrói um intervalo a partir de `start` e `end`.
    #[must_use]
    pub const fn new(start: Position, end: Position) -> Self {
        Self { start, end }
    }
}

/// Localização de um símbolo em um documento (`uri` + `range`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Location {
    /// URI do documento de destino.
    pub uri: Url,
    /// Faixa do símbolo dentro do documento.
    pub range: Range,
}

/// Ligação rica de navegação (LSP 3.14+), usada por `textDocument/definition`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocationLink {
    /// Faixa de origem sob o cursor, quando informada.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_selection_range: Option<Range>,
    /// URI do documento alvo.
    pub target_uri: Url,
    /// Faixa completa da definição alvo.
    pub target_range: Range,
    /// Faixa exata do identificador alvo a destacar.
    pub target_selection_range: Range,
}

/// Identificador de documento por URI.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TextDocumentIdentifier {
    /// URI canônica do documento.
    pub uri: Url,
}

/// Identificador de documento versionado (obrigatório em `didChange`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VersionedTextDocumentIdentifier {
    /// URI canônica do documento.
    pub uri: Url,
    /// Versão monotônica gerenciada pelo cliente.
    pub version: i32,
}

/// Identificador de documento com versão opcional (usado em `WorkspaceEdit`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OptionalVersionedTextDocumentIdentifier {
    /// URI canônica do documento.
    pub uri: Url,
    /// Versão esperada ou `None` quando não versionado.
    #[serde(default)]
    pub version: Option<i32>,
}

/// Descritor completo de documento aberto (`textDocument/didOpen`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentItem {
    /// URI canônica do documento.
    pub uri: Url,
    /// Identificador de linguagem LSP (ex.: `"rust"`, `"cpp"`, `"python"`).
    pub language_id: String,
    /// Versão inicial do documento.
    pub version: i32,
    /// Conteúdo textual completo na abertura.
    pub text: String,
}

/// Parâmetros comuns de requisição posicionada em um documento.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentPositionParams {
    /// Documento alvo.
    pub text_document: TextDocumentIdentifier,
    /// Posição do cursor no documento.
    pub position: Position,
}

/// Pasta raiz de workspace anunciada ao servidor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFolder {
    /// URI da raiz do workspace.
    pub uri: Url,
    /// Nome legível da pasta.
    pub name: String,
}

/// Formato textual de documentação suportado pelo cliente/servidor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarkupKind {
    /// Texto simples sem formatação.
    PlainText,
    /// Markdown formatado.
    Markdown,
}

/// Bloco de conteúdo formatado retornado em `Hover`, `CompletionItem` ou `SignatureHelp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkupContent {
    /// Formato do texto (`plaintext` ou `markdown`).
    pub kind: MarkupKind,
    /// Corpo textual.
    pub value: String,
}

/// Edição textual elementar substituindo `range` por `new_text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextEdit {
    /// Intervalo a substituir.
    pub range: Range,
    /// Texto substituto.
    pub new_text: String,
}

/// Edição alternativa de *completion* distinguindo modo inserir vs. substituir.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InsertReplaceEdit {
    /// Texto substituto.
    pub new_text: String,
    /// Faixa aplicada em modo inserção.
    pub insert: Range,
    /// Faixa aplicada em modo substituição.
    pub replace: Range,
}

/// Identificador de token de progresso (`$/progress` e `window/workDoneProgress/create`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProgressToken {
    /// Token inteiro.
    Int(i32),
    /// Token textual.
    String(String),
}

/// Parâmetros de `$/cancelRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelParams {
    /// Identificador da requisição a cancelar.
    pub id: RequestId,
}

/// Parâmetros da requisição servidor → cliente `window/workDoneProgress/create`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDoneProgressCreateParams {
    /// Token criado pelo servidor.
    pub token: ProgressToken,
}

/// Parâmetros da notificação `$/progress` com valor bruto preguiçoso.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressParams {
    /// Token associado à tarefa em andamento.
    pub token: ProgressToken,
    /// Carga útil bruta (geralmente [`WorkDoneProgressValue`]).
    pub value: Box<RawValue>,
}

/// Valor estruturado de progresso de trabalho (`kind: "begin" | "report" | "end"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum WorkDoneProgressValue {
    /// Início de uma tarefa longa no servidor.
    Begin {
        /// Título da tarefa (ex.: `"Indexing"`).
        title: String,
        /// Indica se o usuário pode solicitar cancelamento.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancellable: Option<bool>,
        /// Detalhe opcional do estágio atual.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// Percentual opcional `0..=100`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        percentage: Option<u32>,
    },
    /// Atualização incremental de uma tarefa em andamento.
    Report {
        /// Atualiza flag de cancelamento, se presente.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancellable: Option<bool>,
        /// Novo detalhe textual opcional.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// Novo percentual opcional `0..=100`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        percentage: Option<u32>,
    },
    /// Conclusão da tarefa.
    End {
        /// Mensagem final opcional.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Lifecycle: InitializeParams, ClientCapabilities, InitializeResult
// ---------------------------------------------------------------------------

/// Metadados de identificação do cliente (`koda-edit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    /// Nome do cliente.
    pub name: String,
    /// Versão opcional do cliente.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Metadados de identificação reportados pelo servidor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    /// Nome do servidor de linguagem.
    pub name: String,
    /// Versão opcional do servidor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Capacidades gerais do cliente (incluindo `positionEncodings`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneralClientCapabilities {
    /// Codificações de coluna aceitas em ordem de preferência (`["utf-8", "utf-16"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_encodings: Option<Vec<PositionEncodingKind>>,
}

/// Capacidades de janela do cliente (`workDoneProgress`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowClientCapabilities {
    /// Suporte a `window/workDoneProgress/create` e `$/progress`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_done_progress: Option<bool>,
}

/// Capacidades de sincronização de documentos anunciadas pelo cliente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentSyncClientCapabilities {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
    /// Envio de `willSave`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub will_save: Option<bool>,
    /// Envio de `willSaveWaitUntil`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub will_save_wait_until: Option<bool>,
    /// Envio de `didSave`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub did_save: Option<bool>,
}

/// Campos resolvidos preguiçosamente via `completionItem/resolve` ou `inlayHint/resolve`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveSupportCapabilities {
    /// Lista de nomes de propriedades suportadas em `resolve`.
    pub properties: Vec<String>,
}

/// Capacidades detalhadas de `CompletionItem` suportadas pelo cliente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionItemClientCapabilities {
    /// Suporte a snippets (`insertTextFormat = 2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet_support: Option<bool>,
    /// Suporte a `commitCharacters`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_characters_support: Option<bool>,
    /// Formatos de documentação aceitos.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation_format: Option<Vec<MarkupKind>>,
    /// Suporte a marcação `deprecated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated_support: Option<bool>,
    /// Suporte a `preselect`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preselect_support: Option<bool>,
    /// Suporte a [`InsertReplaceEdit`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_replace_support: Option<bool>,
    /// Suporte a resolução de propriedades em `completionItem/resolve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolve_support: Option<ResolveSupportCapabilities>,
    /// Suporte a `labelDetails`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_details_support: Option<bool>,
}

/// Capacidades de `CompletionList` (LSP 3.17 `itemDefaults`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionListClientCapabilities {
    /// Propriedades suportadas em `CompletionList.itemDefaults`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_defaults: Option<Vec<String>>,
}

/// Capacidades de `textDocument/completion` do cliente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionClientCapabilities {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
    /// Capacidades por item de completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_item: Option<CompletionItemClientCapabilities>,
    /// Envio de `CompletionContext`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_support: Option<bool>,
    /// Capacidades de `CompletionList` (incluindo `itemDefaults`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_list: Option<CompletionListClientCapabilities>,
}

/// Capacidades de `textDocument/hover` do cliente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HoverClientCapabilities {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
    /// Formatos de conteúdo aceitos em ordem de preferência.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_format: Option<Vec<MarkupKind>>,
}

/// Capacidades de parâmetros em `SignatureInformation`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParameterInformationClientCapabilities {
    /// Suporte a `label` como par de offsets `[start, end]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_offset_support: Option<bool>,
}

/// Capacidades de `SignatureInformation`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureInformationClientCapabilities {
    /// Formatos de documentação aceitos.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation_format: Option<Vec<MarkupKind>>,
    /// Capacidades de parâmetros individuais.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameter_information: Option<ParameterInformationClientCapabilities>,
    /// Suporte a `activeParameter` por assinatura.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_parameter_support: Option<bool>,
}

/// Capacidades de `textDocument/signatureHelp` do cliente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureHelpClientCapabilities {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
    /// Capacidades de exibição da assinatura.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_information: Option<SignatureInformationClientCapabilities>,
    /// Suporte a `SignatureHelpContext`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_support: Option<bool>,
}

/// Capacidades de `textDocument/definition`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionClientCapabilities {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
    /// Suporte a respostas [`LocationLink`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_support: Option<bool>,
}

/// Capacidades simples de recursos com apenas `dynamicRegistration`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DynamicRegistrationCapability {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
}

/// Conjunto de valores de `CodeActionKind` suportados pelo cliente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeActionKindValueSet {
    /// Lista de kinds conhecidos (`quickfix`, `refactor`, `source`, etc.).
    pub value_set: Vec<String>,
}

/// Capacidade de literais `CodeAction`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeActionLiteralSupport {
    /// Kinds de ação suportados.
    pub code_action_kind: CodeActionKindValueSet,
}

/// Capacidades de `textDocument/codeAction`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeActionClientCapabilities {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
    /// Suporte a objetos `CodeAction` literais.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_action_literal_support: Option<CodeActionLiteralSupport>,
    /// Suporte ao campo `isPreferred`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_preferred_support: Option<bool>,
    /// Suporte ao campo `data` para `codeAction/resolve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_support: Option<bool>,
    /// Propriedades resolvíveis em `codeAction/resolve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolve_support: Option<ResolveSupportCapabilities>,
}

/// Capacidades de `textDocument/rename`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameClientCapabilities {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
    /// Suporte a `textDocument/prepareRename`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare_support: Option<bool>,
}

/// Capacidades de `textDocument/inlayHint`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlayHintClientCapabilities {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
    /// Propriedades resolvíveis em `inlayHint/resolve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolve_support: Option<ResolveSupportCapabilities>,
}

/// Capacidades de tipos de dobra suportados pelo cliente (`foldingRangeKind`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldingRangeKindClientCapabilities {
    /// Valores suportados (`["comment", "imports", "region"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_set: Option<Vec<String>>,
}

/// Capacidades textuais de `FoldingRange` (LSP 3.17 `collapsedText`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldingRangeTextClientCapabilities {
    /// Suporte ao campo `collapsedText` retornado pelo servidor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed_text: Option<bool>,
}

/// Capacidades de `textDocument/foldingRange` anunciadas pelo cliente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldingRangeClientCapabilities {
    /// Suporte a registro dinâmico.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic_registration: Option<bool>,
    /// Limite sugerido de faixas dobráveis por documento.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_limit: Option<u32>,
    /// Se `true`, o cliente suporta apenas dobramento de linhas inteiras (`false` = suporta colunas).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_folding_only: Option<bool>,
    /// Tipos semânticos de dobra suportados.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folding_range_kind: Option<FoldingRangeKindClientCapabilities>,
    /// Capacidades específicas de `FoldingRange` (`collapsedText`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folding_range: Option<FoldingRangeTextClientCapabilities>,
}

/// Lista de tags de diagnóstico suportadas pelo cliente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticTagSupport {
    /// Tags suportadas (`Unnecessary = 1`, `Deprecated = 2`).
    pub value_set: Vec<DiagnosticTag>,
}

/// Capacidades de `textDocument/publishDiagnostics`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishDiagnosticsClientCapabilities {
    /// Suporte a `relatedInformation`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_information: Option<bool>,
    /// Suporte a `tags`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_support: Option<DiagnosticTagSupport>,
    /// Suporte ao campo `version` em `PublishDiagnosticsParams`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_support: Option<bool>,
    /// Suporte a `codeDescription`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_description_support: Option<bool>,
    /// Suporte a `data` preservado para `codeAction`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_support: Option<bool>,
}

/// Capacidades de documento anunciadas pelo cliente em `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentClientCapabilities {
    /// Sincronização (`didOpen`/`didChange`/`didSave`/`didClose`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synchronization: Option<TextDocumentSyncClientCapabilities>,
    /// Autocompletar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<CompletionClientCapabilities>,
    /// Documentação *hover*.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hover: Option<HoverClientCapabilities>,
    /// Ajuda de assinatura.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_help: Option<SignatureHelpClientCapabilities>,
    /// Ir para definição.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<DefinitionClientCapabilities>,
    /// Busca de referências.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<DynamicRegistrationCapability>,
    /// Ações de código (*code actions*).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_action: Option<CodeActionClientCapabilities>,
    /// Renomeação simbólica.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename: Option<RenameClientCapabilities>,
    /// *Inlay hints* inline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inlay_hint: Option<InlayHintClientCapabilities>,
    /// Faixas dobráveis (`textDocument/foldingRange`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folding_range: Option<FoldingRangeClientCapabilities>,
    /// Formatação de documento inteiro (`textDocument/formatting`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formatting: Option<DynamicRegistrationCapability>,
    /// Formatação de faixa selecionada (`textDocument/rangeFormatting`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_formatting: Option<DynamicRegistrationCapability>,
    /// Diagnósticos publicados pelo servidor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_diagnostics: Option<PublishDiagnosticsClientCapabilities>,
}

/// Capacidades de atualização de *inlay hints* no workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlayHintWorkspaceClientCapabilities {
    /// Suporte à requisição servidor → cliente `workspace/inlayHint/refresh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_support: Option<bool>,
}

/// Capacidades de workspace do cliente.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceClientCapabilities {
    /// Suporte a `WorkspaceEdit.documentChanges`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_edit: Option<WorkspaceEditClientCapabilities>,
    /// Suporte a `workspaceFolders`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_folders: Option<bool>,
    /// Suporte a `workspace/inlayHint/refresh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inlay_hint: Option<InlayHintWorkspaceClientCapabilities>,
}

/// Capacidades de aplicação de `WorkspaceEdit`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEditClientCapabilities {
    /// Suporte a `documentChanges`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_changes: Option<bool>,
    /// Operações estruturais suportadas (`["create", "rename", "delete"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_operations: Option<Vec<String>>,
}

/// Raiz das capacidades do cliente anunciadas em [`InitializeParams`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilities {
    /// Capacidades de workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceClientCapabilities>,
    /// Capacidades de documento de texto.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_document: Option<TextDocumentClientCapabilities>,
    /// Capacidades de janela (`workDoneProgress`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowClientCapabilities>,
    /// Capacidades gerais (`positionEncodings`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub general: Option<GeneralClientCapabilities>,
}

impl ClientCapabilities {
    /// Constrói o conjunto padrão completo de capacidades do `koda-lsp` (LSP 3.17/3.18),
    /// anunciando `general.positionEncodings: ["utf-8", "utf-16"]` e todas as
    /// capacidades essenciais da Fase 4.
    #[must_use]
    pub fn koda_default() -> Self {
        Self {
            workspace: Some(WorkspaceClientCapabilities {
                workspace_edit: Some(WorkspaceEditClientCapabilities {
                    document_changes: Some(true),
                    resource_operations: Some(vec![
                        "create".to_owned(),
                        "rename".to_owned(),
                        "delete".to_owned(),
                    ]),
                }),
                workspace_folders: Some(true),
                inlay_hint: Some(InlayHintWorkspaceClientCapabilities {
                    refresh_support: Some(true),
                }),
            }),
            text_document: Some(TextDocumentClientCapabilities {
                synchronization: Some(TextDocumentSyncClientCapabilities {
                    dynamic_registration: Some(false),
                    will_save: Some(false),
                    will_save_wait_until: Some(false),
                    did_save: Some(true),
                }),
                completion: Some(CompletionClientCapabilities {
                    dynamic_registration: Some(false),
                    completion_item: Some(CompletionItemClientCapabilities {
                        snippet_support: Some(true),
                        commit_characters_support: Some(true),
                        documentation_format: Some(vec![
                            MarkupKind::Markdown,
                            MarkupKind::PlainText,
                        ]),
                        deprecated_support: Some(true),
                        preselect_support: Some(true),
                        insert_replace_support: Some(true),
                        resolve_support: Some(ResolveSupportCapabilities {
                            properties: vec![
                                "documentation".to_owned(),
                                "detail".to_owned(),
                                "additionalTextEdits".to_owned(),
                            ],
                        }),
                        label_details_support: Some(true),
                    }),
                    context_support: Some(true),
                    completion_list: Some(CompletionListClientCapabilities {
                        item_defaults: Some(vec![
                            "commitCharacters".to_owned(),
                            "editRange".to_owned(),
                            "insertTextFormat".to_owned(),
                            "insertTextMode".to_owned(),
                            "data".to_owned(),
                        ]),
                    }),
                }),
                hover: Some(HoverClientCapabilities {
                    dynamic_registration: Some(false),
                    content_format: Some(vec![MarkupKind::Markdown, MarkupKind::PlainText]),
                }),
                signature_help: Some(SignatureHelpClientCapabilities {
                    dynamic_registration: Some(false),
                    signature_information: Some(SignatureInformationClientCapabilities {
                        documentation_format: Some(vec![
                            MarkupKind::Markdown,
                            MarkupKind::PlainText,
                        ]),
                        parameter_information: Some(ParameterInformationClientCapabilities {
                            label_offset_support: Some(true),
                        }),
                        active_parameter_support: Some(true),
                    }),
                    context_support: Some(true),
                }),
                definition: Some(DefinitionClientCapabilities {
                    dynamic_registration: Some(false),
                    link_support: Some(true),
                }),
                references: Some(DynamicRegistrationCapability {
                    dynamic_registration: Some(false),
                }),
                code_action: Some(CodeActionClientCapabilities {
                    dynamic_registration: Some(false),
                    code_action_literal_support: Some(CodeActionLiteralSupport {
                        code_action_kind: CodeActionKindValueSet {
                            value_set: vec![
                                String::new(),
                                "quickfix".to_owned(),
                                "refactor".to_owned(),
                                "refactor.extract".to_owned(),
                                "refactor.inline".to_owned(),
                                "refactor.rewrite".to_owned(),
                                "source".to_owned(),
                                "source.organizeImports".to_owned(),
                            ],
                        },
                    }),
                    is_preferred_support: Some(true),
                    data_support: Some(true),
                    resolve_support: Some(ResolveSupportCapabilities {
                        properties: vec!["edit".to_owned()],
                    }),
                }),
                rename: Some(RenameClientCapabilities {
                    dynamic_registration: Some(false),
                    prepare_support: Some(true),
                }),
                inlay_hint: Some(InlayHintClientCapabilities {
                    dynamic_registration: Some(false),
                    resolve_support: Some(ResolveSupportCapabilities {
                        properties: vec![
                            "tooltip".to_owned(),
                            "textEdits".to_owned(),
                            "label.tooltip".to_owned(),
                            "label.location".to_owned(),
                            "label.command".to_owned(),
                        ],
                    }),
                }),
                folding_range: Some(FoldingRangeClientCapabilities {
                    dynamic_registration: Some(false),
                    range_limit: Some(5_000),
                    line_folding_only: Some(false),
                    folding_range_kind: Some(FoldingRangeKindClientCapabilities {
                        value_set: Some(vec![
                            "comment".to_owned(),
                            "imports".to_owned(),
                            "region".to_owned(),
                        ]),
                    }),
                    folding_range: Some(FoldingRangeTextClientCapabilities {
                        collapsed_text: Some(true),
                    }),
                }),
                formatting: Some(DynamicRegistrationCapability {
                    dynamic_registration: Some(false),
                }),
                range_formatting: Some(DynamicRegistrationCapability {
                    dynamic_registration: Some(false),
                }),
                publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
                    related_information: Some(true),
                    tag_support: Some(DiagnosticTagSupport {
                        value_set: vec![DiagnosticTag::Unnecessary, DiagnosticTag::Deprecated],
                    }),
                    version_support: Some(true),
                    code_description_support: Some(true),
                    data_support: Some(true),
                }),
            }),
            window: Some(WindowClientCapabilities {
                work_done_progress: Some(true),
            }),
            general: Some(GeneralClientCapabilities {
                position_encodings: Some(PositionEncodingKind::default_client_encodings()),
            }),
        }
    }
}

/// Parâmetros da requisição `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    /// PID do processo pai (`koda-edit`).
    pub process_id: Option<u32>,
    /// Identificação do cliente.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_info: Option<ClientInfo>,
    /// URI raiz do workspace (compatibilidade LSP 3.x).
    #[serde(default)]
    pub root_uri: Option<Url>,
    /// Lista de pastas raiz do workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_folders: Option<Vec<WorkspaceFolder>>,
    /// Opções de inicialização específicas do servidor em JSON bruto.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initialization_options: Option<Box<RawValue>>,
    /// Capacidades anunciadas pelo cliente.
    pub capabilities: ClientCapabilities,
}

impl InitializeParams {
    /// Constrói [`InitializeParams`] para `workspace_root` anunciando as capacidades
    /// padrão LSP 3.17/3.18 do `koda-edit`.
    pub fn for_workspace(
        workspace_root: &Path,
        initialization_options: Option<Box<RawValue>>,
    ) -> Result<Self, LspError> {
        let root_uri = file_path_to_url(workspace_root)?;
        let folder_name = workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("workspace")
            .to_owned();

        Ok(Self {
            process_id: Some(std::process::id()),
            client_info: Some(ClientInfo {
                name: "koda-edit".to_owned(),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            }),
            root_uri: Some(root_uri.clone()),
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: root_uri,
                name: folder_name,
            }]),
            initialization_options,
            capabilities: ClientCapabilities::koda_default(),
        })
    }
}

/// Parâmetros da notificação `initialized` (objeto JSON vazio `{}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializedParams {}

/// Modo de sincronização de texto suportado pelo servidor (`0 = None`, `1 = Full`, `2 = Incremental`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextDocumentSyncKind {
    /// Servidor não consome alterações de documento.
    None,
    /// Servidor exige conteúdo integral em cada `didChange`.
    Full,
    /// Servidor aceita edições incrementais por intervalo.
    Incremental,
    /// Valor futuro desconhecido.
    Other(u8),
}

impl Serialize for TextDocumentSyncKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let code = match self {
            Self::None => 0,
            Self::Full => 1,
            Self::Incremental => 2,
            Self::Other(v) => *v,
        };
        serializer.serialize_u8(code)
    }
}

impl<'de> Deserialize<'de> for TextDocumentSyncKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match u8::deserialize(deserializer)? {
            0 => Self::None,
            1 => Self::Full,
            2 => Self::Incremental,
            v => Self::Other(v),
        })
    }
}

/// Opções detalhadas de `textDocumentSync` reportadas pelo servidor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentSyncOptions {
    /// Servidor deseja receber `didOpen`/`didClose`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_close: Option<bool>,
    /// Modo de sincronização (`Full` ou `Incremental`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<TextDocumentSyncKind>,
    /// Opções de `didSave` (booleano ou objeto bruto).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save: Option<CapabilityToggle>,
}

/// Capacidade `textDocumentSync` do servidor (inteiro legado ou objeto de opções).
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum TextDocumentSyncCapability {
    /// Modo numérico direto (`0`, `1`, `2`).
    Kind(TextDocumentSyncKind),
    /// Objeto detalhado [`TextDocumentSyncOptions`].
    Options(TextDocumentSyncOptions),
}

impl<'de> Deserialize<'de> for TextDocumentSyncCapability {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        let trimmed = raw.get().trim_start();
        if trimmed.starts_with('{') {
            serde_json::from_str::<TextDocumentSyncOptions>(trimmed)
                .map(Self::Options)
                .map_err(serde::de::Error::custom)
        } else {
            serde_json::from_str::<TextDocumentSyncKind>(trimmed)
                .map(Self::Kind)
                .map_err(serde::de::Error::custom)
        }
    }
}

impl TextDocumentSyncCapability {
    /// Retorna o modo efetivo de sincronização negociado.
    #[must_use]
    pub fn sync_kind(&self) -> TextDocumentSyncKind {
        match self {
            Self::Kind(k) => *k,
            Self::Options(opts) => opts.change.unwrap_or(TextDocumentSyncKind::None),
        }
    }
}

/// Capacidade booleana ou objeto de opções genérico mantido em `Box<RawValue>`.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum CapabilityToggle {
    /// Habilitação booleana simples (`true`/`false`).
    Bool(bool),
    /// Objeto de opções específico mantido bruto.
    Options(Box<RawValue>),
}

impl<'de> Deserialize<'de> for CapabilityToggle {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        match raw.get().trim() {
            "true" => Ok(Self::Bool(true)),
            "false" => Ok(Self::Bool(false)),
            _ => Ok(Self::Options(raw)),
        }
    }
}

impl CapabilityToggle {
    /// Indica se o recurso está habilitado pelo servidor.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        match self {
            Self::Bool(b) => *b,
            Self::Options(_) => true,
        }
    }
}

/// Opções de autocompletar anunciadas pelo servidor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionOptions {
    /// Caracteres que disparam completion automaticamente (ex.: `"."`, `":"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_characters: Option<Vec<String>>,
    /// Caracteres globais de commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all_commit_characters: Option<Vec<String>>,
    /// Suporte a `completionItem/resolve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolve_provider: Option<bool>,
}

/// Opções de ajuda de assinatura anunciadas pelo servidor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureHelpOptions {
    /// Caracteres que disparam `signatureHelp` (ex.: `"("`, `","`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_characters: Option<Vec<String>>,
    /// Caracteres que reatualizam `signatureHelp`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrigger_characters: Option<Vec<String>>,
}

/// Capacidades reportadas pelo servidor em [`InitializeResult`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    /// Codificação de posição escolhida pelo servidor (ausente ⇒ `utf-16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_encoding: Option<PositionEncodingKind>,
    /// Modo/opções de sincronização de documentos.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_document_sync: Option<TextDocumentSyncCapability>,
    /// Provedor de autocompletar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_provider: Option<CompletionOptions>,
    /// Provedor de *hover*.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hover_provider: Option<CapabilityToggle>,
    /// Provedor de *signature help*.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_help_provider: Option<SignatureHelpOptions>,
    /// Provedor de *go to definition*.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition_provider: Option<CapabilityToggle>,
    /// Provedor de *find references*.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references_provider: Option<CapabilityToggle>,
    /// Provedor de *code actions*.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_action_provider: Option<CapabilityToggle>,
    /// Provedor de *rename*.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename_provider: Option<CapabilityToggle>,
    /// Provedor de *inlay hints*.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inlay_hint_provider: Option<CapabilityToggle>,
    /// Provedor de faixas dobráveis (`textDocument/foldingRange`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folding_range_provider: Option<CapabilityToggle>,
    /// Provedor de formatação de documento inteiro (`textDocument/formatting`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_formatting_provider: Option<CapabilityToggle>,
    /// Provedor de formatação de faixa (`textDocument/rangeFormatting`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_range_formatting_provider: Option<CapabilityToggle>,
}

/// Resultado da requisição `initialize`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    /// Capacidades oferecidas pelo servidor.
    pub capabilities: ServerCapabilities,
    /// Identificação opcional do servidor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_info: Option<ServerInfo>,
}

impl InitializeResult {
    /// Retorna a codificação de posição efetiva negociada (padrão `utf-16` conforme LSP 3.17).
    #[must_use]
    pub fn negotiated_encoding(&self) -> PositionEncodingKind {
        self.capabilities
            .position_encoding
            .clone()
            .unwrap_or(PositionEncodingKind::Utf16)
    }
}

// ---------------------------------------------------------------------------
// Document Synchronization
// ---------------------------------------------------------------------------

/// Parâmetros de `textDocument/didOpen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidOpenTextDocumentParams {
    /// Documento aberto.
    pub text_document: TextDocumentItem,
}

/// Evento individual de alteração textual em `textDocument/didChange`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentContentChangeEvent {
    /// Faixa substituída (`None` indica substituição integral do documento).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<Range>,
    /// Comprimento legado da faixa (opcional/depreciado no LSP 3.17).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_length: Option<u32>,
    /// Novo texto inserido na faixa (ou documento inteiro se `range` for `None`).
    pub text: String,
}

/// Parâmetros de `textDocument/didChange`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidChangeTextDocumentParams {
    /// Documento e nova versão monotônica.
    pub text_document: VersionedTextDocumentIdentifier,
    /// Alterações sequenciais (devem ser emitidas em ordem decrescente de offset).
    pub content_changes: Vec<TextDocumentContentChangeEvent>,
}

/// Parâmetros de `textDocument/didSave`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidSaveTextDocumentParams {
    /// Documento salvo.
    pub text_document: TextDocumentIdentifier,
    /// Conteúdo opcional quando requisitado pelo servidor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Parâmetros de `textDocument/didClose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidCloseTextDocumentParams {
    /// Documento fechado.
    pub text_document: TextDocumentIdentifier,
}

// ---------------------------------------------------------------------------
// Folding Ranges (`textDocument/foldingRange`)
// ---------------------------------------------------------------------------

/// Parâmetros da requisição `textDocument/foldingRange`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldingRangeParams {
    /// Documento alvo.
    pub text_document: TextDocumentIdentifier,
}

/// Classificação semântica de uma faixa dobrável LSP (`FoldingRangeKind`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FoldingRangeKind {
    /// Bloco de comentários (`"comment"`).
    Comment,
    /// Bloco de imports (`"imports"`).
    Imports,
    /// Região explícita (`"region"`).
    Region,
    /// Tipo customizado futuro.
    Other(String),
}

impl FoldingRangeKind {
    /// Representação textual oficial no fio LSP.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Comment => "comment",
            Self::Imports => "imports",
            Self::Region => "region",
            Self::Other(s) => s.as_str(),
        }
    }

    /// Converte para [`koda_text::FoldKind`].
    #[must_use]
    pub const fn to_fold_kind(&self) -> FoldKind {
        match self {
            Self::Comment => FoldKind::Comment,
            Self::Imports => FoldKind::Imports,
            Self::Region => FoldKind::Region,
            Self::Other(_) => FoldKind::Generic,
        }
    }
}

impl Serialize for FoldingRangeKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for FoldingRangeKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "comment" => Self::Comment,
            "imports" => Self::Imports,
            "region" => Self::Region,
            _ => Self::Other(raw),
        })
    }
}

/// Faixa dobrável retornada por `textDocument/foldingRange` (LSP 3.17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldingRange {
    /// Linha inicial 0-based da dobra.
    pub start_line: u32,
    /// Coluna inicial opcional (se omitida, começa no fim de `start_line`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_character: Option<u32>,
    /// Linha final 0-based da dobra (inclusiva).
    pub end_line: u32,
    /// Coluna final opcional (se omitida, termina no fim de `end_line`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_character: Option<u32>,
    /// Classificação semântica opcional (`comment`, `imports`, `region`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<FoldingRangeKind>,
    /// Texto sugerido pelo servidor quando a faixa está dobrada (LSP 3.17).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed_text: Option<String>,
}

/// Converte uma lista de [`FoldingRange`] LSP (em UTF-16 ou UTF-8 conforme
/// `encoding` negociado) em [`FoldCandidate`] canônicos sobre `buffer`.
///
/// Conforme a especificação LSP 3.17:
/// - Quando `start_character` é `None`, a dobra inicia ao final de `start_line`.
/// - Quando `end_character` é `None`, a dobra termina ao final de `end_line`.
#[must_use]
pub fn folding_ranges_to_candidates(
    ranges: &[FoldingRange],
    buffer: &TextBuffer,
    encoding: &PositionEncodingKind,
) -> Vec<FoldCandidate> {
    let total_lines = buffer.line_count();
    if total_lines == 0 || ranges.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(ranges.len());
    for fr in ranges {
        if fr.start_line >= total_lines || fr.end_line < fr.start_line {
            continue;
        }
        let end_line = fr.end_line.min(total_lines - 1);

        let Ok(start_offset) = resolve_folding_boundary(buffer, fr.start_line, fr.start_character, encoding) else {
            continue;
        };
        let Ok(end_offset) = resolve_folding_boundary(buffer, end_line, fr.end_character, encoding) else {
            continue;
        };
        if start_offset >= end_offset {
            continue;
        }

        let Ok(start_pt) = buffer.try_byte_to_point(start_offset) else {
            continue;
        };
        let Ok(end_pt) = buffer.try_byte_to_point(end_offset) else {
            continue;
        };
        let placeholder = fr
            .collapsed_text
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_FOLD_PLACEHOLDER);
        let kind = fr
            .kind
            .as_ref()
            .map_or(FoldKind::Generic, FoldingRangeKind::to_fold_kind);

        out.push(FoldCandidate::new(
            start_offset..end_offset,
            start_pt.row,
            start_pt.col_byte,
            end_pt.row,
            end_pt.col_byte,
            placeholder,
            FoldOrigin::Lsp,
            kind,
        ));
    }

    out.sort_unstable_by(|a, b| {
        a.start_row
            .cmp(&b.start_row)
            .then_with(|| b.end_row.cmp(&a.end_row))
            .then_with(|| a.range.start.cmp(&b.range.start))
    });
    out
}

fn resolve_folding_boundary(
    buffer: &TextBuffer,
    line: u32,
    character: Option<u32>,
    encoding: &PositionEncodingKind,
) -> std::io::Result<ByteOffset> {
    let line_range = buffer.try_line_byte_range(line)?;
    let Some(col) = character else {
        return Ok(line_range.end);
    };
    let raw = match encoding {
        PositionEncodingKind::Utf8 => buffer.try_point_to_byte(Point::new(line, col))?,
        PositionEncodingKind::Utf16 | PositionEncodingKind::Utf32 | PositionEncodingKind::Other(_) => {
            buffer.try_point_utf16_to_byte(PointUtf16::new(line, col))?
        }
    };
    Ok(ByteOffset(raw.0.clamp(line_range.start.0, line_range.end.0)))
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

/// Severidade padronizada de diagnóstico LSP (`1 = Error`, `2 = Warning`, `3 = Information`, `4 = Hint`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticSeverity {
    /// Erro crítico (`1`).
    Error,
    /// Aviso (`2`).
    Warning,
    /// Informação (`3`).
    Information,
    /// Sugestão leve (`4`).
    Hint,
}

impl Serialize for DiagnosticSeverity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let code: u8 = match self {
            Self::Error => 1,
            Self::Warning => 2,
            Self::Information => 3,
            Self::Hint => 4,
        };
        serializer.serialize_u8(code)
    }
}

impl<'de> Deserialize<'de> for DiagnosticSeverity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match u8::deserialize(deserializer)? {
            1 => Ok(Self::Error),
            2 => Ok(Self::Warning),
            3 => Ok(Self::Information),
            4 => Ok(Self::Hint),
            other => Err(serde::de::Error::custom(format!(
                "unknown DiagnosticSeverity {other}"
            ))),
        }
    }
}

/// Tag semântica de diagnóstico (`1 = Unnecessary`, `2 = Deprecated`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiagnosticTag {
    /// Código não utilizado ou redundante (`1`).
    Unnecessary,
    /// Símbolo depreciado (`2`).
    Deprecated,
    /// Tag futura desconhecida.
    Other(u8),
}

impl Serialize for DiagnosticTag {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let code = match self {
            Self::Unnecessary => 1,
            Self::Deprecated => 2,
            Self::Other(v) => *v,
        };
        serializer.serialize_u8(code)
    }
}

impl<'de> Deserialize<'de> for DiagnosticTag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match u8::deserialize(deserializer)? {
            1 => Self::Unnecessary,
            2 => Self::Deprecated,
            v => Self::Other(v),
        })
    }
}

/// Código de diagnóstico inteiro ou textual.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NumberOrString {
    /// Código inteiro.
    Int(i32),
    /// Código textual (ex.: `"E0308"`).
    String(String),
}

/// Link de documentação para o código do diagnóstico.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeDescription {
    /// URL externa de referência.
    pub href: Url,
}

/// Localização relacionada adicional de um diagnóstico.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticRelatedInformation {
    /// Localização associada.
    pub location: Location,
    /// Explicação contextual.
    pub message: String,
}

/// Diagnóstico individual publicado pelo servidor de linguagem.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostic {
    /// Faixa do documento onde o diagnóstico se aplica.
    pub range: Range,
    /// Severidade opcional (quando omitida, clientes assumem `Error`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<DiagnosticSeverity>,
    /// Código identificador opcional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<NumberOrString>,
    /// Link opcional de documentação do código.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_description: Option<CodeDescription>,
    /// Origem do diagnóstico (ex.: `"rustc"`, `"clippy"`, `"clang"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Mensagem principal do diagnóstico.
    pub message: String,
    /// Tags semânticas adicionais.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<DiagnosticTag>>,
    /// Informações relacionadas em outros pontos do código.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_information: Option<Vec<DiagnosticRelatedInformation>>,
    /// Dados opacos preservados para `textDocument/codeAction`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<RawValue>>,
}

/// Parâmetros da notificação `textDocument/publishDiagnostics`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishDiagnosticsParams {
    /// URI do documento ao qual os diagnósticos pertencem.
    pub uri: Url,
    /// Versão do documento diagnosticada, quando informada pelo servidor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i32>,
    /// Conjunto completo de diagnósticos ativos para `uri`.
    pub diagnostics: Vec<Diagnostic>,
}

// ---------------------------------------------------------------------------
// Completion
// ---------------------------------------------------------------------------

/// Motivo de disparo da requisição de autocompletar (`1 = Invoked`, `2 = TriggerCharacter`, `3 = TriggerForIncompleteCompletions`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompletionTriggerKind {
    /// Disparado manualmente ou por digitação contínua (`1`).
    Invoked,
    /// Disparado por caractere gatilho anunciado pelo servidor (`2`).
    TriggerCharacter,
    /// Requisitado novamente para lista incompleta (`3`).
    TriggerForIncompleteCompletions,
}

impl Serialize for CompletionTriggerKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let code: u8 = match self {
            Self::Invoked => 1,
            Self::TriggerCharacter => 2,
            Self::TriggerForIncompleteCompletions => 3,
        };
        serializer.serialize_u8(code)
    }
}

impl<'de> Deserialize<'de> for CompletionTriggerKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match u8::deserialize(deserializer)? {
            1 => Ok(Self::Invoked),
            2 => Ok(Self::TriggerCharacter),
            3 => Ok(Self::TriggerForIncompleteCompletions),
            other => Err(serde::de::Error::custom(format!(
                "unknown CompletionTriggerKind {other}"
            ))),
        }
    }
}

/// Contexto opcional enviado em [`CompletionParams`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionContext {
    /// Motivo do disparo.
    pub trigger_kind: CompletionTriggerKind,
    /// Caractere gatilho quando `trigger_kind == TriggerCharacter`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_character: Option<String>,
}

/// Parâmetros da requisição `textDocument/completion`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionParams {
    /// Documento alvo.
    pub text_document: TextDocumentIdentifier,
    /// Posição do cursor.
    pub position: Position,
    /// Contexto de disparo opcional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<CompletionContext>,
    /// Token opcional de progresso.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_done_token: Option<ProgressToken>,
}

/// Formato do texto inserido por um [`CompletionItem`] (`1 = PlainText`, `2 = Snippet`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InsertTextFormat {
    /// Texto literal (`1`).
    PlainText,
    /// Snippet com tabstops `$1`, `${1:default}` (`2`).
    Snippet,
    /// Formato futuro desconhecido.
    Other(u8),
}

impl Serialize for InsertTextFormat {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let code = match self {
            Self::PlainText => 1,
            Self::Snippet => 2,
            Self::Other(v) => *v,
        };
        serializer.serialize_u8(code)
    }
}

impl<'de> Deserialize<'de> for InsertTextFormat {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match u8::deserialize(deserializer)? {
            1 => Self::PlainText,
            2 => Self::Snippet,
            v => Self::Other(v),
        })
    }
}

/// Modo de ajuste de indentação ao inserir texto (`1 = AsIs`, `2 = AdjustIndentation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InsertTextMode {
    /// Mantém texto exatamente como fornecido (`1`).
    AsIs,
    /// Ajusta indentação de linhas subsequentes (`2`).
    AdjustIndentation,
    /// Modo futuro desconhecido.
    Other(u8),
}

impl Serialize for InsertTextMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let code = match self {
            Self::AsIs => 1,
            Self::AdjustIndentation => 2,
            Self::Other(v) => *v,
        };
        serializer.serialize_u8(code)
    }
}

impl<'de> Deserialize<'de> for InsertTextMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match u8::deserialize(deserializer)? {
            1 => Self::AsIs,
            2 => Self::AdjustIndentation,
            v => Self::Other(v),
        })
    }
}

/// Faixa padrão em `CompletionItemDefaults.editRange` (faixa simples ou par `insert`/`replace`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionItemDefaultsEditRange {
    /// Faixa única compartilhada.
    Range(Range),
    /// Faixas distintas de inserção e substituição.
    InsertReplace {
        /// Faixa em modo inserção.
        insert: Range,
        /// Faixa em modo substituição.
        replace: Range,
    },
}

/// Valores padrão compartilhados pelos itens de um [`CompletionList`] (LSP 3.17).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionItemDefaults {
    /// Caracteres de commit padrão.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_characters: Option<Vec<String>>,
    /// Faixa de edição padrão.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_range: Option<CompletionItemDefaultsEditRange>,
    /// Formato de inserção padrão.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_text_format: Option<InsertTextFormat>,
    /// Modo de indentação padrão.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_text_mode: Option<InsertTextMode>,
    /// Dados opacos padrão para `completionItem/resolve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<RawValue>>,
}

/// Detalhes suplementares do rótulo de um [`CompletionItem`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionItemLabelDetails {
    /// Assinatura curta exibida após o rótulo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Descrição secundária (ex.: caminho do módulo/import).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Documentação em texto simples ou [`MarkupContent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Documentation {
    /// Texto simples.
    String(String),
    /// Conteúdo formatado (Markdown ou PlainText).
    Markup(MarkupContent),
}

/// Edição primária de um [`CompletionItem`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionTextEdit {
    /// Edição convencional com faixa única.
    Edit(TextEdit),
    /// Edição com faixas separadas `insert`/`replace`.
    InsertReplace(InsertReplaceEdit),
}

/// Comando executável associado a um [`CompletionItem`], [`CodeAction`] ou [`InlayHint`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    /// Título legível do comando.
    pub title: String,
    /// Identificador do comando no servidor.
    pub command: String,
    /// Argumentos JSON brutos opcionais.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Vec<Box<RawValue>>>,
}

/// Item individual de sugestão de autocompletar (LSP 3.17/3.18).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionItem {
    /// Rótulo principal exibido no menu.
    pub label: String,
    /// Detalhes adicionais do rótulo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_details: Option<CompletionItemLabelDetails>,
    /// Categoria numérica do item (`1..=25` conforme tabela LSP `CompletionItemKind`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<u8>,
    /// Tags do item (ex.: `[1]` = Deprecated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<u8>>,
    /// Detalhe de tipo ou assinatura.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Documentação opcional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<Documentation>,
    /// Flag legada de depreciação.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated: Option<bool>,
    /// Sugere pré-selecionar este item na lista.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preselect: Option<bool>,
    /// Chave de ordenação alternativa.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_text: Option<String>,
    /// Texto usado no filtro fuzzy em vez de `label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_text: Option<String>,
    /// Texto inserido quando `text_edit` não é fornecido.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_text: Option<String>,
    /// Formato do texto inserido (`PlainText` ou `Snippet`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_text_format: Option<InsertTextFormat>,
    /// Modo de indentação na inserção.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_text_mode: Option<InsertTextMode>,
    /// Edição principal aplicada ao aceitar o item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_edit: Option<CompletionTextEdit>,
    /// Texto usado em conjunto com `CompletionItemDefaults.editRange`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_edit_text: Option<String>,
    /// Edições auxiliares (ex.: auto-imports).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_text_edits: Option<Vec<TextEdit>>,
    /// Caracteres que confirmam este item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_characters: Option<Vec<String>>,
    /// Comando opcional executado após a inserção.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Command>,
    /// Dados opacos preservados para `completionItem/resolve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<RawValue>>,
}

/// Lista estruturada retornada por `textDocument/completion` (com `itemDefaults`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionList {
    /// Indica que digitação adicional deve consultar o servidor novamente.
    pub is_incomplete: bool,
    /// Padrões compartilhados por todos os itens da lista (LSP 3.17).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_defaults: Option<CompletionItemDefaults>,
    /// Itens sugeridos.
    pub items: Vec<CompletionItem>,
}

/// Resposta de `textDocument/completion` (array direto ou [`CompletionList`]).
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum CompletionResponse {
    /// Lista simples de itens (sempre considerada completa).
    Array(Vec<CompletionItem>),
    /// Lista estruturada com `is_incomplete` e `item_defaults`.
    List(CompletionList),
}

impl<'de> Deserialize<'de> for CompletionResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        let trimmed = raw.get().trim_start();
        if trimmed.starts_with('[') {
            serde_json::from_str::<Vec<CompletionItem>>(trimmed)
                .map(Self::Array)
                .map_err(serde::de::Error::custom)
        } else {
            serde_json::from_str::<CompletionList>(trimmed)
                .map(Self::List)
                .map_err(serde::de::Error::custom)
        }
    }
}

// ---------------------------------------------------------------------------
// Hover, SignatureHelp, Definition, References, CodeAction, Rename, InlayHint, WorkspaceEdit
// ---------------------------------------------------------------------------

/// String marcada legada usada por alguns servidores em `HoverContents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MarkedString {
    /// Markdown puro.
    String(String),
    /// Bloco de código com linguagem explícita.
    LanguageString {
        /// Identificador da linguagem.
        language: String,
        /// Código-fonte do trecho.
        value: String,
    },
}

/// Conteúdo retornado em [`Hover`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HoverContents {
    /// Conteúdo estruturado moderno (`MarkupContent`).
    Markup(MarkupContent),
    /// String marcada única (compatibilidade).
    Scalar(MarkedString),
    /// Lista de strings marcadas (compatibilidade).
    Array(Vec<MarkedString>),
}

/// Resultado da requisição `textDocument/hover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hover {
    /// Conteúdo textual/markdown exibido no popup.
    pub contents: HoverContents,
    /// Faixa opcional do símbolo destacado sob o cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<Range>,
}

/// Rótulo de um parâmetro em [`ParameterInformation`] (substring ou offsets `[start, end]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParameterLabel {
    /// Substring literal contida na assinatura.
    Simple(String),
    /// Offsets `[start, end]` na string `SignatureInformation.label`.
    LabelOffsets([u32; 2]),
}

/// Metadados de um parâmetro individual em [`SignatureInformation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterInformation {
    /// Rótulo ou faixa de offsets do parâmetro.
    pub label: ParameterLabel,
    /// Documentação opcional do parâmetro.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<Documentation>,
}

/// Assinatura de função/método em [`SignatureHelp`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureInformation {
    /// Texto completo da assinatura.
    pub label: String,
    /// Documentação opcional da função.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<Documentation>,
    /// Lista ordenada de parâmetros.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Vec<ParameterInformation>>,
    /// Índice do parâmetro ativo específico desta sobrecarga.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_parameter: Option<u32>,
}

/// Motivo de disparo da requisição `textDocument/signatureHelp` (`1 = Invoked`, `2 = TriggerCharacter`, `3 = ContentChange`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignatureHelpTriggerKind {
    /// Disparado manualmente (`1`).
    Invoked,
    /// Disparado por caractere gatilho (`2`).
    TriggerCharacter,
    /// Disparado por edição do conteúdo enquanto ativo (`3`).
    ContentChange,
}

impl Serialize for SignatureHelpTriggerKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let code: u8 = match self {
            Self::Invoked => 1,
            Self::TriggerCharacter => 2,
            Self::ContentChange => 3,
        };
        serializer.serialize_u8(code)
    }
}

impl<'de> Deserialize<'de> for SignatureHelpTriggerKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match u8::deserialize(deserializer)? {
            1 => Ok(Self::Invoked),
            2 => Ok(Self::TriggerCharacter),
            3 => Ok(Self::ContentChange),
            other => Err(serde::de::Error::custom(format!(
                "unknown SignatureHelpTriggerKind {other}"
            ))),
        }
    }
}

/// Contexto opcional enviado em `textDocument/signatureHelp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureHelpContext {
    /// Motivo do disparo.
    pub trigger_kind: SignatureHelpTriggerKind,
    /// Caractere gatilho quando aplicável.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_character: Option<String>,
    /// Indica se o popup de assinatura já estava ativo (re-disparo).
    pub is_retrigger: bool,
}

/// Parâmetros da requisição `textDocument/signatureHelp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureHelpParams {
    /// Documento alvo.
    pub text_document: TextDocumentIdentifier,
    /// Posição do cursor.
    pub position: Position,
    /// Contexto opcional de disparo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<SignatureHelpContext>,
}

/// Resultado da requisição `textDocument/signatureHelp`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureHelp {
    /// Assinaturas candidatas.
    pub signatures: Vec<SignatureInformation>,
    /// Índice da assinatura ativa.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_signature: Option<u32>,
    /// Índice do parâmetro ativo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_parameter: Option<u32>,
}

/// Resposta de `textDocument/definition` (única localização, array ou links).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DefinitionResponse {
    /// Localização única.
    Scalar(Location),
    /// Lista de localizações.
    Array(Vec<Location>),
    /// Lista de links ricos (`LocationLink`).
    Links(Vec<LocationLink>),
}

/// Contexto da requisição `textDocument/references`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceContext {
    /// Inclui a própria declaração nos resultados.
    pub include_declaration: bool,
}

/// Parâmetros da requisição `textDocument/references`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceParams {
    /// Documento alvo.
    pub text_document: TextDocumentIdentifier,
    /// Posição do símbolo.
    pub position: Position,
    /// Opções de busca.
    pub context: ReferenceContext,
}

/// Edições aplicadas a um documento específico dentro de [`WorkspaceEdit::document_changes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentEdit {
    /// Documento alvo (com versão opcional).
    pub text_document: OptionalVersionedTextDocumentIdentifier,
    /// Edições a aplicar ao documento.
    pub edits: Vec<TextEdit>,
}

/// Opções da operação estrutural `CreateFile` em `WorkspaceEdit`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateFileOptions {
    /// Sobrescreve arquivo existente se `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overwrite: Option<bool>,
    /// Ignora silenciosamente se o arquivo já existir (tem precedência menor que `overwrite`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore_if_exists: Option<bool>,
}

/// Operação estrutural de criação de arquivo em [`WorkspaceEdit::document_changes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateFile {
    /// URI do arquivo a criar.
    pub uri: Url,
    /// Opções de criação.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<CreateFileOptions>,
}

/// Opções da operação estrutural `RenameFile` em `WorkspaceEdit`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameFileOptions {
    /// Sobrescreve o destino se já existir.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overwrite: Option<bool>,
    /// Ignora silenciosamente se o destino já existir.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore_if_exists: Option<bool>,
}

/// Operação estrutural de renomeação/movimentação de arquivo em [`WorkspaceEdit::document_changes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameFile {
    /// URI de origem.
    pub old_uri: Url,
    /// URI de destino.
    pub new_uri: Url,
    /// Opções de renomeação.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<RenameFileOptions>,
}

/// Opções da operação estrutural `DeleteFile` em `WorkspaceEdit`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteFileOptions {
    /// Remove diretórios recursivamente quando `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recursive: Option<bool>,
    /// Ignora silenciosamente se o caminho não existir.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore_if_not_exists: Option<bool>,
}

/// Operação estrutural de remoção de arquivo/diretório em [`WorkspaceEdit::document_changes`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteFile {
    /// URI do arquivo ou diretório a remover.
    pub uri: Url,
    /// Opções de remoção.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<DeleteFileOptions>,
}

/// Operação estrutural tipada (`kind: "create" | "rename" | "delete"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ResourceOperation {
    /// Criação de arquivo (`"create"`).
    Create(CreateFile),
    /// Renomeação/movimentação de arquivo (`"rename"`).
    Rename(RenameFile),
    /// Remoção de arquivo ou diretório (`"delete"`).
    Delete(DeleteFile),
}

/// Operação individual em [`WorkspaceEdit::document_changes`].
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum DocumentChangeOperation {
    /// Conjunto de edições textuais em um documento.
    Edit(TextDocumentEdit),
    /// Operação estrutural tipada (`create` / `rename` / `delete`).
    Op(ResourceOperation),
    /// Operação futura desconhecida preservada em JSON bruto.
    ResourceOp(Box<RawValue>),
}

impl<'de> Deserialize<'de> for DocumentChangeOperation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        if let Ok(op) = serde_json::from_str::<ResourceOperation>(raw.get()) {
            return Ok(Self::Op(op));
        }
        if let Ok(edit) = serde_json::from_str::<TextDocumentEdit>(raw.get()) {
            return Ok(Self::Edit(edit));
        }
        Ok(Self::ResourceOp(raw))
    }
}

/// Conjunto de edições em múltiplos arquivos retornado por `rename` ou `codeAction`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEdit {
    /// Mapa simples `URI -> Vec<TextEdit>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<HashMap<Url, Vec<TextEdit>>>,
    /// Lista ordenada de edições versionadas e operações de arquivo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_changes: Option<Vec<DocumentChangeOperation>>,
}

/// Contexto enviado em `textDocument/codeAction`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodeActionContext {
    /// Diagnósticos conhecidos na faixa selecionada.
    pub diagnostics: Vec<Diagnostic>,
    /// Filtro opcional de kinds desejados.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
}

/// Parâmetros da requisição `textDocument/codeAction`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeActionParams {
    /// Documento alvo.
    pub text_document: TextDocumentIdentifier,
    /// Faixa selecionada ou cursor.
    pub range: Range,
    /// Contexto com diagnósticos locais.
    pub context: CodeActionContext,
}

/// Ação de código (*quick fix* / refatoração) retornada pelo servidor.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeAction {
    /// Título exibido no menu de ações.
    pub title: String,
    /// Categoria da ação (ex.: `"quickfix"`, `"refactor"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Diagnósticos resolvidos por esta ação.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<Diagnostic>>,
    /// Indica ação preferencial recomendada pelo servidor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_preferred: Option<bool>,
    /// Edição de workspace associada.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<WorkspaceEdit>,
    /// Comando opcional executado após aplicar `edit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Command>,
    /// Dados opacos preservados para `codeAction/resolve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<RawValue>>,
}

/// Elemento da resposta de `textDocument/codeAction`.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum CodeActionOrCommand {
    /// Ação de código completa.
    CodeAction(CodeAction),
    /// Comando direto legado.
    Command(Command),
}

impl<'de> Deserialize<'de> for CodeActionOrCommand {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        if let Ok(action) = serde_json::from_str::<CodeAction>(raw.get()) {
            return Ok(Self::CodeAction(action));
        }
        serde_json::from_str::<Command>(raw.get())
            .map(Self::Command)
            .map_err(serde::de::Error::custom)
    }
}

/// Resposta da requisição `textDocument/prepareRename`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PrepareRenameResponse {
    /// Intervalo + texto inicial sugerido (`{ range, placeholder }`).
    RangeWithPlaceholder {
        /// Faixa do identificador renomeável.
        range: Range,
        /// Nome atual sugerido no prompt.
        placeholder: String,
    },
    /// Comportamento padrão do cliente (`{ defaultBehavior: true }`).
    DefaultBehavior {
        /// Indica que o cliente deve inferir o identificador sob o cursor.
        #[serde(rename = "defaultBehavior")]
        default_behavior: bool,
    },
    /// Apenas a faixa do identificador renomeável (`Range`).
    Range(Range),
}

/// Parâmetros da requisição `textDocument/rename`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameParams {
    /// Documento alvo.
    pub text_document: TextDocumentIdentifier,
    /// Posição do símbolo a renomear.
    pub position: Position,
    /// Novo nome do símbolo.
    pub new_name: String,
}

/// Parâmetros da requisição `textDocument/inlayHint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlayHintParams {
    /// Documento alvo.
    pub text_document: TextDocumentIdentifier,
    /// Faixa visível (`Viewport2D`) consultada.
    pub range: Range,
    /// Token opcional de progresso.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_done_token: Option<ProgressToken>,
}

/// Categoria semântica de um [`InlayHint`] (`1 = Type`, `2 = Parameter`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InlayHintKind {
    /// Anotação de tipo inferido (`1`).
    Type,
    /// Nome de parâmetro em chamada (`2`).
    Parameter,
    /// Categoria futura desconhecida.
    Other(u8),
}

impl Serialize for InlayHintKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let code = match self {
            Self::Type => 1,
            Self::Parameter => 2,
            Self::Other(v) => *v,
        };
        serializer.serialize_u8(code)
    }
}

impl<'de> Deserialize<'de> for InlayHintKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match u8::deserialize(deserializer)? {
            1 => Self::Type,
            2 => Self::Parameter,
            v => Self::Other(v),
        })
    }
}

/// Parte estruturada do rótulo de um [`InlayHint`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InlayHintLabelPart {
    /// Texto exibido desta parte.
    pub value: String,
    /// Tooltip opcional da parte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<Documentation>,
    /// Localização clicável associada (ex.: definição do tipo).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    /// Comando opcional associado.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Command>,
}

/// Rótulo de um [`InlayHint`] (string simples ou lista de partes ricas).
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum InlayHintLabel {
    /// Rótulo textual simples.
    String(String),
    /// Rótulo composto por múltiplas partes clicáveis.
    Parts(Vec<InlayHintLabelPart>),
}

impl<'de> Deserialize<'de> for InlayHintLabel {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        let trimmed = raw.get().trim_start();
        if trimmed.starts_with('"') {
            serde_json::from_str::<String>(trimmed)
                .map(Self::String)
                .map_err(serde::de::Error::custom)
        } else if trimmed.starts_with('[') {
            serde_json::from_str::<Vec<InlayHintLabelPart>>(trimmed)
                .map(Self::Parts)
                .map_err(serde::de::Error::custom)
        } else {
            Err(serde::de::Error::custom(
                "expected string or array for InlayHintLabel",
            ))
        }
    }
}

impl InlayHintLabel {
    /// Concatena o texto visível do rótulo para projeção no `InlayMap`.
    #[must_use]
    pub fn to_plain_text(&self) -> String {
        match self {
            Self::String(s) => s.clone(),
            Self::Parts(parts) => {
                let mut out = String::new();
                for part in parts {
                    out.push_str(&part.value);
                }
                out
            }
        }
    }
}

/// Dica virtual inline retornada por `textDocument/inlayHint`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlayHint {
    /// Posição âncora no documento.
    pub position: Position,
    /// Rótulo textual ou estruturado exibido inline.
    pub label: InlayHintLabel,
    /// Categoria semântica (`Type` ou `Parameter`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<InlayHintKind>,
    /// Edições opcionais aplicadas ao materializar a dica no código.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_edits: Option<Vec<TextEdit>>,
    /// Tooltip opcional ao passar o mouse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<Documentation>,
    /// Solicita espaçamento visual à esquerda.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding_left: Option<bool>,
    /// Solicita espaçamento visual à direita.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding_right: Option<bool>,
    /// Dados opacos preservados para `inlayHint/resolve`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<RawValue>>,
}

// ---------------------------------------------------------------------------
// Document Formatting & Range Formatting (LSP 3.17)
// ---------------------------------------------------------------------------

/// Opções de formatação enviadas em `textDocument/formatting` e `textDocument/rangeFormatting`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormattingOptions {
    /// Largura da tabulação em espaços.
    pub tab_size: u32,
    /// Preferência por espaços (`true`) em vez de caracteres `\t` (`false`).
    pub insert_spaces: bool,
    /// Remove espaços em branco ao final das linhas, se especificado.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_trailing_whitespace: Option<bool>,
    /// Garante quebra de linha ao final do arquivo, se especificado.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_final_newline: Option<bool>,
    /// Remove múltiplas quebras de linha excedentes no final do arquivo, se especificado.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim_final_newlines: Option<bool>,
}

/// Parâmetros da requisição `textDocument/formatting`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentFormattingParams {
    /// Documento a formatar.
    pub text_document: TextDocumentIdentifier,
    /// Opções de formatação (indentação e espaços).
    pub options: FormattingOptions,
}

/// Parâmetros da requisição `textDocument/rangeFormatting`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentRangeFormattingParams {
    /// Documento a formatar.
    pub text_document: TextDocumentIdentifier,
    /// Faixa selecionada em coordenadas LSP.
    pub range: Range,
    /// Opções de formatação (indentação e espaços).
    pub options: FormattingOptions,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_params_announces_utf8_utf16_and_all_phase4_capabilities() {
        let root = std::env::temp_dir();
        let params = InitializeParams::for_workspace(&root, None).expect("init params");
        let json = serde_json::to_string(&params).expect("serialize");

        assert!(json.contains(r#""positionEncodings":["utf-8","utf-16"]"#));
        assert!(json.contains(r#""workDoneProgress":true"#));
        assert!(json.contains(r#""synchronization""#));
        assert!(json.contains(r#""completion""#));
        assert!(json.contains(r#""itemDefaults""#));
        assert!(json.contains(r#""hover""#));
        assert!(json.contains(r#""signatureHelp""#));
        assert!(json.contains(r#""definition""#));
        assert!(json.contains(r#""references""#));
        assert!(json.contains(r#""codeAction""#));
        assert!(json.contains(r#""rename""#));
        assert!(json.contains(r#""inlayHint""#));

        // Round-trip completo.
        let decoded: InitializeParams = serde_json::from_str(&json).expect("deserialize");
        let encodings = decoded
            .capabilities
            .general
            .expect("general")
            .position_encodings
            .expect("encodings");
        assert_eq!(
            encodings,
            vec![PositionEncodingKind::Utf8, PositionEncodingKind::Utf16]
        );
    }

    #[test]
    fn initialize_result_defaults_to_utf16_when_position_encoding_omitted() {
        let raw = r#"{"capabilities":{"textDocumentSync":2,"hoverProvider":true}}"#;
        let res: InitializeResult = serde_json::from_str(raw).expect("init result");
        assert_eq!(res.negotiated_encoding(), PositionEncodingKind::Utf16);
        assert_eq!(
            res.capabilities.text_document_sync.unwrap().sync_kind(),
            TextDocumentSyncKind::Incremental
        );
        assert!(res.capabilities.hover_provider.unwrap().is_enabled());
    }

    #[test]
    fn completion_list_preserves_item_defaults_and_raw_data() {
        let raw = r#"{
            "isIncomplete": true,
            "itemDefaults": {
                "insertTextFormat": 2,
                "data": {"crate":"koda_text","id":99}
            },
            "items": [
                {
                    "label": "TextBuffer",
                    "kind": 22,
                    "data": {"resolveToken": [1, 2, 3]}
                }
            ]
        }"#;
        let list: CompletionList = serde_json::from_str(raw).expect("completion list");
        assert!(list.is_incomplete);
        let defaults = list.item_defaults.expect("itemDefaults");
        assert_eq!(defaults.insert_text_format, Some(InsertTextFormat::Snippet));
        assert!(defaults.data.unwrap().get().contains("koda_text"));
        assert_eq!(list.items.len(), 1);
        assert_eq!(list.items[0].label, "TextBuffer");
        assert_eq!(
            list.items[0].data.as_ref().unwrap().get(),
            r#"{"resolveToken": [1, 2, 3]}"#
        );
    }

    #[test]
    fn diagnostics_hover_signature_inlay_and_workspace_edit_deserialize() {
        let diag_json = r#"{
            "uri": "file:///workspace/src/main.rs",
            "version": 3,
            "diagnostics": [{
                "range": {"start":{"line":1,"character":4},"end":{"line":1,"character":10}},
                "severity": 1,
                "code": "E0308",
                "source": "rustc",
                "message": "mismatched types",
                "tags": [1]
            }]
        }"#;
        let diags: PublishDiagnosticsParams = serde_json::from_str(diag_json).expect("diags");
        assert_eq!(diags.version, Some(3));
        assert_eq!(
            diags.diagnostics[0].severity,
            Some(DiagnosticSeverity::Error)
        );
        assert_eq!(
            diags.diagnostics[0].tags,
            Some(vec![DiagnosticTag::Unnecessary])
        );

        let hover: Hover = serde_json::from_str(
            r#"{"contents":{"kind":"markdown","value":"```rust\nfn main()\n```"}}"#,
        )
        .expect("hover");
        assert!(matches!(hover.contents, HoverContents::Markup(_)));

        let sig: SignatureHelp = serde_json::from_str(
            r#"{"signatures":[{"label":"fn add(a: i32, b: i32)","parameters":[{"label":[7,13]}]}],"activeSignature":0,"activeParameter":0}"#,
        )
        .expect("sig");
        assert_eq!(sig.signatures.len(), 1);

        let hint: InlayHint = serde_json::from_str(
            r#"{"position":{"line":2,"character":8},"label":[{"value":": "},{"value":"usize"}],"kind":1,"paddingLeft":false}"#,
        )
        .expect("inlay");
        assert_eq!(hint.kind, Some(InlayHintKind::Type));
        assert_eq!(hint.label.to_plain_text(), ": usize");

        let edit: WorkspaceEdit = serde_json::from_str(
            r#"{"changes":{"file:///workspace/src/main.rs":[{"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":3}},"newText":"pub"}]}}"#,
        )
        .expect("workspace edit");
        assert_eq!(edit.changes.unwrap().len(), 1);
    }

    #[test]
    fn initialize_result_handles_real_rust_analyzer_capabilities_with_raw_value() {
        let raw = r#"{
            "capabilities": {
                "positionEncoding": "utf-8",
                "textDocumentSync": {"openClose": true, "change": 2, "save": {}},
                "hoverProvider": true,
                "completionProvider": {"triggerCharacters": [":", ".", "'"], "resolveProvider": true},
                "definitionProvider": true,
                "referencesProvider": true,
                "codeActionProvider": {"codeActionKinds": ["", "quickfix", "refactor"], "resolveProvider": true},
                "renameProvider": {"prepareProvider": true},
                "inlayHintProvider": {"resolveProvider": false}
            },
            "serverInfo": {"name": "rust-analyzer", "version": "1.97.1"}
        }"#;
        let res: InitializeResult = serde_json::from_str(raw).expect("rust-analyzer init result");
        assert_eq!(res.negotiated_encoding(), PositionEncodingKind::Utf8);
        assert_eq!(
            res.capabilities.text_document_sync.unwrap().sync_kind(),
            TextDocumentSyncKind::Incremental
        );
        assert!(res.capabilities.hover_provider.unwrap().is_enabled());
        assert!(res.capabilities.code_action_provider.unwrap().is_enabled());
        assert!(res.capabilities.rename_provider.unwrap().is_enabled());
        assert!(res.capabilities.inlay_hint_provider.unwrap().is_enabled());

        // Untagged enums containing `Box<RawValue>` (directly or nested) must deserialize cleanly.
        let comp: CompletionResponse = serde_json::from_str(
            r#"{"isIncomplete":false,"items":[{"label":"foo","data":{"id":1},"command":{"title":"c","command":"x","arguments":[1]}}]}"#,
        )
        .expect("completion response with raw data");
        assert!(matches!(comp, CompletionResponse::List(_)));

        let actions: Vec<CodeActionOrCommand> = serde_json::from_str(
            r#"[
                {"title":"Fix","kind":"quickfix","data":{"k":1},"edit":{"documentChanges":[{"kind":"create","uri":"file:///a.rs"}]}},
                {"title":"Run","command":"ra.run","arguments":[{"arg":42}]}
            ]"#,
        )
        .expect("code actions with raw value");
        assert!(matches!(actions[0], CodeActionOrCommand::CodeAction(_)));
        assert!(matches!(actions[1], CodeActionOrCommand::Command(_)));

        let hint: InlayHint = serde_json::from_str(
            r#"{"position":{"line":0,"character":1},"label":[{"value":"i32","command":{"title":"go","command":"ra.go","arguments":[1]}}],"data":{"resolve":true}}"#,
        )
        .expect("inlay hint with command raw args");
        assert_eq!(hint.label.to_plain_text(), "i32");
    }

    #[test]
    fn file_path_url_roundtrip_handles_temp_dir() {
        let dir = std::env::temp_dir();
        let url = file_path_to_url(&dir).expect("to url");
        assert_eq!(url.scheme(), "file");
        let back = url_to_file_path(&url).expect("back to path");
        assert_eq!(back, strip_windows_verbatim(&dir));
    }

    #[test]
    fn folding_range_capabilities_and_utf16_conversion_work() {
        let caps = ClientCapabilities::koda_default();
        let fr_caps = caps
            .text_document
            .expect("textDocument")
            .folding_range
            .expect("foldingRange capability");
        assert_eq!(fr_caps.line_folding_only, Some(false));
        assert_eq!(
            fr_caps
                .folding_range
                .expect("foldingRange.foldingRange")
                .collapsed_text,
            Some(true)
        );

        let init_json = r#"{"capabilities":{"foldingRangeProvider":true}}"#;
        let init_res: InitializeResult = serde_json::from_str(init_json).expect("init");
        assert!(
            init_res
                .capabilities
                .folding_range_provider
                .expect("provider")
                .is_enabled()
        );

        // Linha 0 contém emoji 🦀 (4 bytes UTF-8, 2 unidades UTF-16).
        let text = "fn 🦀() {\n    let x = 1;\n}\n// comment 1\n// comment 2\n";
        let buf = TextBuffer::from_str(text);
        let wire: Vec<FoldingRange> = serde_json::from_str(
            r#"[
                {"startLine":0,"startCharacter":9,"endLine":2,"endCharacter":0,"collapsedText":"{...}"},
                {"startLine":3,"endLine":4,"kind":"comment"}
            ]"#,
        )
        .expect("wire folding ranges");

        let candidates = folding_ranges_to_candidates(&wire, &buf, &PositionEncodingKind::Utf16);
        assert_eq!(candidates.len(), 2);
        // Em UTF-16, "fn 🦀() {" tem 3 + 2 + 4 = 9 unidades -> aponta exatamente após `{` (byte 11).
        assert_eq!(candidates[0].range.start, ByteOffset(11));
        assert_eq!(candidates[0].placeholder.as_str(), "{...}");
        assert_eq!(candidates[0].origin, FoldOrigin::Lsp);
        assert_eq!(candidates[1].kind, FoldKind::Comment);
        assert_eq!(candidates[1].start_row, 3);
        assert_eq!(candidates[1].end_row, 4);
    }
}
