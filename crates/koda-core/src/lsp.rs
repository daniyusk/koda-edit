//! Contratos headless de sincronização LSP, arena de diagnósticos e projeção de revisões.
//!
//! Mantém `koda-core` estritamente livre de `koda-lsp`, `serde_json`, `url` e
//! runtimes async (Invariante 1 da Fase 4 — `AGENTS.md` / `ADR-004`).
//!
//! Responsabilidades encapsuladas neste módulo:
//! - Coordenadas puras (`LspPosition`, `LspRange`, `LspPositionEncoding`) e
//!   conversão determinística de [`TextEditEvent`]/[`ChangeSet`] em
//!   [`LspContentChange`] ordenados em **ordem decrescente de offset** sobre
//!   coordenadas pré-edição.
//! - Arena externa [`DiagnosticStore`] indexada por [`MarkId`] acoplada às 4
//!   camadas reservadas na [`MarkTree`] (`Error`, `Warning`, `Information`, `Hint`)
//!   com `start_bias: Bias::Right` e `end_bias: Bias::Left`.
//! - Histórico curto limitado ([`LspRevisionRing`]) para projetar diagnósticos
//!   que cheguem referenciando uma `lsp_version` ligeiramente anterior durante
//!   digitação rápida antes da inserção na [`MarkTree`].

use core::ops::Range;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use compact_str::CompactString;
use koda_text::{
    Assoc, Bias, BufferSnapshot, ByteOffset, ChangeSet, FoldCandidate, MARK_LAYER_DIAG_ERROR,
    MARK_LAYER_DIAG_HINT, MARK_LAYER_DIAG_INFO, MARK_LAYER_DIAG_WARNING, MARK_LAYER_LSP_INLAYS,
    MarkId, MarkTree, Operation, Point, PointUtf16, SharedInlayLabels, TextBuffer, TextEditEvent,
};

/// Quantidade máxima de revisões LSP recentes retidas para projeção de diagnósticos
/// atrasados durante digitação rápida (apenas para documentos elegíveis ao LSP).
pub const MAX_RECENT_LSP_REVISIONS: usize = 32;

/// Acima deste número de hunks em uma única transação (ex.: `Replace All` massivo
/// em um arquivo ainda abaixo de `max_lsp_bytes`), envia sincronização integral
/// (`range: None`) em vez de milhares de objetos JSON individuais.
pub const MAX_INCREMENTAL_LSP_HUNKS: usize = 1024;

/// Atraso padrão (ms) de coalescência para envio de `didChange` pendentes.
///
/// Qualquer requisição interativa (`Hover`, `Completion`, `Definition`, `CodeAction`),
/// `Save` ou `Close` contorna este atraso imediatamente via barreira causal.
pub const LSP_FLUSH_DEBOUNCE_MS: u32 = 50;

/// Codificação de coluna negociada no handshake LSP 3.17/3.18 (`positionEncodings`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspPositionEncoding {
    /// Deslocamentos em bytes UTF-8 ([`Point`]).
    Utf8,
    /// Deslocamentos em unidades de código UTF-16 ([`PointUtf16`], padrão LSP 3.17).
    #[default]
    Utf16,
}

/// Posição 0-based `(line, character)` na codificação negociada com o servidor LSP.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LspPosition {
    /// Linha lógica 0-based.
    pub line: u32,
    /// Coluna 0-based em bytes UTF-8 (`Utf8`) ou unidades de código UTF-16 (`Utf16`).
    pub character: u32,
}

impl LspPosition {
    /// Constrói uma [`LspPosition`] a partir de `(line, character)`.
    #[inline]
    pub const fn new(line: u32, character: u32) -> Self {
        Self { line, character }
    }

    /// Converte [`Point`] (UTF-8) para [`LspPosition`].
    #[inline]
    pub const fn from_point(pt: Point) -> Self {
        Self {
            line: pt.row,
            character: pt.col_byte,
        }
    }

    /// Converte [`PointUtf16`] (UTF-16) para [`LspPosition`].
    #[inline]
    pub const fn from_point_utf16(pt: PointUtf16) -> Self {
        Self {
            line: pt.row,
            character: pt.col_utf16,
        }
    }
}

/// Intervalo semiaberto `[start, end)` em coordenadas LSP.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LspRange {
    /// Posição inicial (inclusiva).
    pub start: LspPosition,
    /// Posição final (exclusiva).
    pub end: LspPosition,
}

impl LspRange {
    /// Constrói um [`LspRange`] a partir de `start` e `end`.
    #[inline]
    pub const fn new(start: LspPosition, end: LspPosition) -> Self {
        Self { start, end }
    }
}

/// Alteração individual enviada em `textDocument/didChange` (espelho puro de
/// `TextDocumentContentChangeEvent` sem acoplamento a `serde`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspContentChange {
    /// Intervalo substituído (`None` indica substituição integral do documento).
    pub range: Option<LspRange>,
    /// Texto substituto UTF-8.
    pub text: String,
}

/// Categorias de requisições LSP interativas sujeitas à barreira causal (*flush-before-request*)
/// e ao cancelamento cooperativo (`CoreEffect::LspCancel`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspRequestKind {
    /// `textDocument/hover`.
    Hover,
    /// `textDocument/completion`.
    Completion,
    /// `completionItem/resolve`.
    CompletionResolve,
    /// `textDocument/signatureHelp`.
    SignatureHelp,
    /// `textDocument/definition`.
    Definition,
    /// `textDocument/references`.
    References,
    /// `textDocument/codeAction`.
    CodeAction,
    /// `codeAction/resolve`.
    CodeActionResolve,
    /// `textDocument/prepareRename`.
    PrepareRename,
    /// `textDocument/rename`.
    Rename,
    /// `textDocument/inlayHint`.
    InlayHint,
    /// `textDocument/foldingRange`.
    FoldingRange,
    /// `textDocument/formatting`.
    Formatting,
    /// `textDocument/rangeFormatting`.
    RangeFormatting,
}

/// Resumo headless das capacidades anunciadas pelo servidor no handshake `initialize`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LspServerCapabilitiesSummary {
    /// Caracteres que disparam completion automaticamente (ex.: `"."`, `":"`).
    pub completion_trigger_characters: Vec<CompactString>,
    /// Indica suporte a `completionItem/resolve`.
    pub completion_resolve_provider: bool,
    /// Caracteres que disparam `signatureHelp` (ex.: `"("`, `","`).
    pub signature_trigger_characters: Vec<CompactString>,
    /// Caracteres que reatualizam `signatureHelp`.
    pub signature_retrigger_characters: Vec<CompactString>,
    /// Servidor suporta `textDocument/hover`.
    pub supports_hover: bool,
    /// Servidor suporta `textDocument/definition`.
    pub supports_definition: bool,
    /// Servidor suporta `textDocument/references`.
    pub supports_references: bool,
    /// Servidor suporta `textDocument/codeAction`.
    pub supports_code_action: bool,
    /// Servidor suporta `textDocument/rename`.
    pub supports_rename: bool,
    /// Servidor suporta `textDocument/prepareRename`.
    pub supports_prepare_rename: bool,
    /// Servidor suporta `textDocument/inlayHint`.
    pub supports_inlay_hints: bool,
    /// Servidor suporta `textDocument/foldingRange`.
    pub supports_folding_range: bool,
    /// Servidor suporta `textDocument/formatting`.
    pub supports_formatting: bool,
    /// Servidor suporta `textDocument/rangeFormatting`.
    pub supports_range_formatting: bool,
}

/// Motivo de disparo de `textDocument/completion`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspCompletionTriggerKind {
    /// Disparado manualmente (`Ctrl+Space`) ou por digitação.
    #[default]
    Invoked,
    /// Disparado por caractere gatilho anunciado pelo servidor.
    TriggerCharacter,
    /// Re-disparo em paralelo para lista marcada `isIncomplete == true`.
    TriggerForIncompleteCompletions,
}

/// Formato do texto inserido por um item de completion (`PlainText` ou `Snippet`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspInsertTextFormat {
    /// Texto literal (`1`).
    #[default]
    PlainText,
    /// Snippet LSP com tab-stops (`2`).
    Snippet,
}

/// Edição textual elementar em coordenadas LSP (espelho puro de `TextEdit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTextEdit {
    /// Faixa a substituir na codificação negociada com o servidor.
    pub range: LspRange,
    /// Novo texto substituto UTF-8.
    pub new_text: String,
}

/// Edição primária de um item de completion (`TextEdit` simples ou `InsertReplaceEdit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspCompletionTextEdit {
    /// Faixa única de substituição.
    Edit(LspTextEdit),
    /// Faixas separadas para modo inserção vs. substituição.
    InsertReplace {
        /// Novo texto substituto.
        new_text: String,
        /// Faixa aplicada em modo inserção.
        insert: LspRange,
        /// Faixa aplicada em modo substituição.
        replace: LspRange,
    },
}

/// Faixa padrão compartilhada em `CompletionList.itemDefaults.editRange`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspCompletionDefaultEditRange {
    /// Faixa única compartilhada.
    Range(LspRange),
    /// Faixas distintas de inserção e substituição.
    InsertReplace {
        /// Faixa em modo inserção.
        insert: LspRange,
        /// Faixa em modo substituição.
        replace: LspRange,
    },
}

/// Valores padrão compartilhados pelos itens de um `CompletionList` (LSP 3.17 `itemDefaults`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LspCompletionItemDefaults {
    /// Caracteres de commit padrão.
    pub commit_characters: Vec<CompactString>,
    /// Faixa de edição padrão.
    pub edit_range: Option<LspCompletionDefaultEditRange>,
    /// Formato de inserção padrão (`PlainText` ou `Snippet`).
    pub insert_text_format: Option<LspInsertTextFormat>,
    /// JSON bruto opaco padrão de `data` (passado de volta ao bridge no resolve).
    pub raw_data: Option<String>,
}

/// Item individual de completion traduzido para `koda-core` (zero `serde_json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspCompletionItem {
    /// Rótulo principal exibido no popup.
    pub label: CompactString,
    /// Detalhe de assinatura ao lado do rótulo (`labelDetails.detail`).
    pub label_detail: Option<CompactString>,
    /// Descrição secundária (`labelDetails.description`, ex.: caminho do import).
    pub label_description: Option<CompactString>,
    /// Categoria LSP (`1..=25`).
    pub kind: Option<u8>,
    /// Detalhe de tipo/assinatura.
    pub detail: Option<String>,
    /// Documentação textual já normalizada.
    pub documentation: Option<String>,
    /// Indica símbolo depreciado.
    pub deprecated: bool,
    /// Indica pré-seleção recomendada pelo servidor.
    pub preselect: bool,
    /// Chave alternativa de ordenação.
    pub sort_text: Option<CompactString>,
    /// Chave alternativa usada pelo filtro fuzzy `frizbee`.
    pub filter_text: Option<CompactString>,
    /// Texto inserido quando `text_edit` não está presente.
    pub insert_text: Option<String>,
    /// Formato do texto (`PlainText` ou `Snippet`).
    pub insert_text_format: Option<LspInsertTextFormat>,
    /// Edição primária explícita (`TextEdit` ou `InsertReplaceEdit`).
    pub text_edit: Option<LspCompletionTextEdit>,
    /// Texto associado a `itemDefaults.editRange`.
    pub text_edit_text: Option<String>,
    /// Edições auxiliares aplicadas atomicamente no mesmo `ChangeSet` (ex.: auto-imports).
    pub additional_text_edits: Vec<LspTextEdit>,
    /// Caracteres de commit deste item.
    pub commit_characters: Vec<CompactString>,
    /// Representação JSON bruta preservada de forma opaca para `completionItem/resolve`.
    pub raw_item_json: Option<String>,
    /// Indica se este item já foi resolvido via `completionItem/resolve`.
    pub resolved: bool,
}

/// Lista de completion normalizada recebida de `textDocument/completion`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LspCompletionListResult {
    /// Indica que digitação adicional deve disparar nova consulta em paralelo.
    pub is_incomplete: bool,
    /// Padrões compartilhados `itemDefaults`.
    pub item_defaults: LspCompletionItemDefaults,
    /// Itens sugeridos pelo servidor.
    pub items: Vec<LspCompletionItem>,
    /// Codificação de coluna usada nas faixas dos itens.
    pub encoding: LspPositionEncoding,
}

/// Conteúdo normalizado retornado por `textDocument/hover`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspHoverResult {
    /// Corpo markdown ou texto plano retornado pelo servidor.
    pub markdown: String,
    /// Faixa opcional do símbolo destacado sob o cursor.
    pub range: Option<LspRange>,
}

/// Metadado de parâmetro em [`LspSignatureInfo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspParameterInfo {
    /// Faixa de bytes `(start, end)` dentro de [`LspSignatureInfo::label`], já resolvida.
    pub label_byte_range: Option<(usize, usize)>,
    /// Documentação opcional do parâmetro.
    pub documentation: Option<String>,
}

/// Assinatura individual retornada em `textDocument/signatureHelp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSignatureInfo {
    /// Texto completo da assinatura (ex.: `fn foo(a: i32, b: &str)`).
    pub label: String,
    /// Documentação resumida da assinatura.
    pub documentation: Option<String>,
    /// Lista ordenada de parâmetros.
    pub parameters: Vec<LspParameterInfo>,
    /// Índice do parâmetro ativo específico desta sobrecarga.
    pub active_parameter: Option<u32>,
}

/// Resultado normalizado de `textDocument/signatureHelp`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LspSignatureHelpResult {
    /// Assinaturas candidatas.
    pub signatures: Vec<LspSignatureInfo>,
    /// Índice da assinatura ativa.
    pub active_signature: usize,
    /// Índice global do parâmetro ativo.
    pub active_parameter: Option<u32>,
}

/// Localização resolvida em disco (`path` + `range`), usada por `definition` e `references`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspLocation {
    /// Caminho local do arquivo destino.
    pub path: PathBuf,
    /// Intervalo do símbolo alvo.
    pub range: LspRange,
    /// Codificação de coluna das posições em `range`.
    pub encoding: LspPositionEncoding,
}

/// Edições textuais direcionadas a um documento específico em [`LspWorkspaceEdit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTextDocumentEdit {
    /// Caminho local do arquivo alvo.
    pub path: PathBuf,
    /// Versão esperada de `OptionalVersionedTextDocumentIdentifier`, se fornecida.
    pub expected_version: Option<i32>,
    /// Edições textuais a aplicar neste documento.
    pub edits: Vec<LspTextEdit>,
}

/// Operação estrutural de arquivo pertencente a um [`LspWorkspaceEdit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspResourceOp {
    /// Cria um novo arquivo vazio (ou sobrescreve se `overwrite == true`).
    CreateFile {
        /// Caminho do arquivo a criar.
        path: PathBuf,
        /// Permite sobrescrever arquivo existente.
        overwrite: bool,
        /// Ignora silenciosamente se o arquivo já existir.
        ignore_if_exists: bool,
    },
    /// Renomeia/move um arquivo no disco.
    RenameFile {
        /// Caminho de origem.
        old_path: PathBuf,
        /// Caminho de destino.
        new_path: PathBuf,
        /// Permite sobrescrever o destino se existir.
        overwrite: bool,
        /// Ignora silenciosamente se o destino existir.
        ignore_if_exists: bool,
    },
    /// Remove um arquivo ou diretório.
    DeleteFile {
        /// Caminho a remover.
        path: PathBuf,
        /// Permite remoção recursiva de diretórios.
        recursive: bool,
        /// Ignora silenciosamente se o alvo não existir.
        ignore_if_not_exists: bool,
    },
}

/// Edição multi-arquivo normalizada retornada por `rename` ou `codeAction`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LspWorkspaceEdit {
    /// Codificação de coluna usada em todos os `LspRange`s desta edição.
    pub encoding: LspPositionEncoding,
    /// Edições textuais agrupadas/ordenadas por documento.
    pub document_edits: Vec<LspTextDocumentEdit>,
    /// Operações estruturais (`CreateFile`, `RenameFile`, `DeleteFile`).
    pub resource_ops: Vec<LspResourceOp>,
}

/// Ação de código (*quick fix* / refatoração) retornada por `textDocument/codeAction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspCodeActionItem {
    /// Título legível exibido no picker.
    pub title: CompactString,
    /// Categoria semântica (ex.: `"quickfix"`, `"refactor"`).
    pub kind: Option<CompactString>,
    /// Indica ação preferencial recomendada pelo servidor.
    pub is_preferred: bool,
    /// Edição de workspace pronta para aplicação, se já resolvida.
    pub edit: Option<LspWorkspaceEdit>,
    /// JSON bruto opaco do `CodeAction` para `codeAction/resolve` sob demanda.
    pub raw_action_json: Option<String>,
}

/// Resultado de `textDocument/prepareRename`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspPrepareRenameResult {
    /// Faixa do identificador renomeável (quando informada).
    pub range: Option<LspRange>,
    /// Nome inicial sugerido para o prompt de rename.
    pub placeholder: Option<CompactString>,
}

/// Categoria semântica de um *Inlay Hint* (`Type` -> `Bias::Left`, `Parameter` -> `Bias::Right`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspInlayHintKind {
    /// Anotação de tipo inferido após expressão (`Bias::Left`).
    Type,
    /// Nome de parâmetro antes de argumento (`Bias::Right`).
    Parameter,
    /// Categoria genérica/customizada (`Bias::Left`).
    Other(u8),
}

impl LspInlayHintKind {
    /// Retorna a gravidade canônica na [`MarkTree`] para esta categoria de hint.
    #[inline]
    pub const fn mark_bias(self) -> Bias {
        match self {
            Self::Parameter => Bias::Right,
            Self::Type | Self::Other(_) => Bias::Left,
        }
    }
}

/// Dica virtual inline recebida de `textDocument/inlayHint` antes da resolução para `ByteOffset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspInlayHintInput {
    /// Posição âncora em coordenadas LSP.
    pub position: LspPosition,
    /// Rótulo textual consolidado.
    pub label: CompactString,
    /// Categoria semântica (`Type` ou `Parameter`).
    pub kind: Option<LspInlayHintKind>,
    /// Solicita espaçamento visual à esquerda.
    pub padding_left: bool,
    /// Solicita espaçamento visual à direita.
    pub padding_right: bool,
    /// Tooltip opcional.
    pub tooltip: Option<String>,
}

/// Metadados armazenados na arena externa [`InlayHintStore`] indexada por [`MarkId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlayHintPayload {
    /// Texto efetivamente exibido no `InlayMap` (já com padding aplicado).
    pub label: CompactString,
    /// Categoria semântica (`Type` ou `Parameter`).
    pub kind: Option<LspInlayHintKind>,
    /// Tooltip opcional.
    pub tooltip: Option<String>,
}

/// Arena externa de *Inlay Hints* acoplada à camada [`MARK_LAYER_LSP_INLAYS`] da [`MarkTree`].
///
/// Mantém um `Arc<HashMap<MarkId, CompactString>>` compartilhado em $O(1)$ com o
/// [`koda_text::InlayMap`] de todas as views abertas do documento.
#[derive(Debug, Default, Clone)]
pub struct InlayHintStore {
    payloads: HashMap<MarkId, InlayHintPayload>,
    labels_arc: SharedInlayLabels,
    covered_lines: Option<Range<u32>>,
    covered_lsp_version: i32,
}

impl InlayHintStore {
    /// Cria uma arena vazia de inlays.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Quantidade de inlays ativos armazenados.
    #[inline]
    pub fn len(&self) -> usize {
        self.payloads.len()
    }

    /// Indica se não há nenhum inlay ativo.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.payloads.is_empty()
    }

    /// Consulta os metadados completos de um inlay em $O(1)$ amortizado.
    #[inline]
    pub fn get(&self, id: MarkId) -> Option<&InlayHintPayload> {
        self.payloads.get(&id)
    }

    /// Clona em $O(1)$ o `Arc` de rótulos consumido pelo [`koda_text::InlayMap`].
    #[inline]
    pub fn shared_labels(&self) -> SharedInlayLabels {
        Arc::clone(&self.labels_arc)
    }

    /// Indica se a faixa de linhas `visible_lines` já está coberta na revisão `lsp_version`.
    #[inline]
    pub fn covers(&self, lsp_version: i32, visible_lines: &Range<u32>) -> bool {
        self.covered_lsp_version == lsp_version
            && self
                .covered_lines
                .as_ref()
                .is_some_and(|cov| visible_lines.start >= cov.start && visible_lines.end <= cov.end)
    }

    /// Invalida a marcação de cobertura (ex.: após edição ou mudança de config).
    #[inline]
    pub fn invalidate_coverage(&mut self) {
        self.covered_lines = None;
    }

    /// Remove todos os inlays da camada [`MARK_LAYER_LSP_INLAYS`] e da arena.
    pub fn clear_all(&mut self, marks: &mut MarkTree) {
        if self.payloads.is_empty() && self.covered_lines.is_none() {
            return;
        }
        marks.remove_layer(MARK_LAYER_LSP_INLAYS);
        self.payloads.clear();
        self.labels_arc = Arc::new(HashMap::new());
        self.covered_lines = None;
        self.covered_lsp_version = 0;
    }

    /// Substitui atomicamente os inlays ativos inserindo cada dica como marcador
    /// pontual (`len == 0`) em [`MARK_LAYER_LSP_INLAYS`] com `Bias::Left` (tipo) ou
    /// `Bias::Right` (parâmetro).
    pub fn replace_all(
        &mut self,
        marks: &mut MarkTree,
        covered_lines: Range<u32>,
        lsp_version: i32,
        items: Vec<(usize, InlayHintPayload)>,
    ) {
        marks.remove_layer(MARK_LAYER_LSP_INLAYS);
        self.payloads.clear();

        let mut labels_map = HashMap::with_capacity(items.len());
        for (byte_offset, payload) in items {
            if payload.label.is_empty() {
                continue;
            }
            let bias = payload.kind.map_or(Bias::Left, LspInlayHintKind::mark_bias);
            if let Ok(mark_id) =
                marks.insert(byte_offset..byte_offset, MARK_LAYER_LSP_INLAYS, bias, bias)
            {
                labels_map.insert(mark_id, payload.label.clone());
                self.payloads.insert(mark_id, payload);
            }
        }

        self.labels_arc = Arc::new(labels_map);
        self.covered_lines = Some(covered_lines);
        self.covered_lsp_version = lsp_version;
    }
}

/// Carga útil de requisição enviada via [`crate::CoreEffect::LspRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspRequestPayload {
    /// `textDocument/hover` na posição informada.
    Hover {
        /// Posição do cursor ou do ponteiro em dwell.
        position: LspPosition,
    },
    /// `textDocument/completion` com contexto opcional de gatilho.
    Completion {
        /// Posição do cursor.
        position: LspPosition,
        /// Motivo do disparo (`Invoked`, `TriggerCharacter`, `TriggerForIncompleteCompletions`).
        trigger_kind: LspCompletionTriggerKind,
        /// Caractere gatilho quando `trigger_kind == TriggerCharacter`.
        trigger_character: Option<CompactString>,
    },
    /// `completionItem/resolve` com o JSON opaco do item selecionado.
    CompletionResolve {
        /// Índice estável do item na `CompletionSession`.
        item_index: usize,
        /// JSON bruto do `CompletionItem` a resolver.
        raw_item_json: String,
    },
    /// `textDocument/signatureHelp`.
    SignatureHelp {
        /// Posição do cursor.
        position: LspPosition,
        /// Caractere gatilho opcional (`"("`, `","`).
        trigger_character: Option<CompactString>,
        /// Indica re-disparo com popup já aberto.
        is_retrigger: bool,
    },
    /// `textDocument/definition`.
    Definition {
        /// Posição do símbolo.
        position: LspPosition,
    },
    /// `textDocument/references`.
    References {
        /// Posição do símbolo.
        position: LspPosition,
        /// Inclui a declaração nos resultados.
        include_declaration: bool,
    },
    /// `textDocument/codeAction` com diagnósticos sobrepostos à faixa selecionada.
    CodeAction {
        /// Faixa selecionada ou ponto do cursor.
        range: LspRange,
        /// Diagnósticos locais sobrepostos a `range`.
        diagnostics: Vec<LspDiagnosticInput>,
    },
    /// `codeAction/resolve` com o JSON opaco da ação escolhida.
    CodeActionResolve {
        /// JSON bruto do `CodeAction`.
        raw_action_json: String,
    },
    /// `textDocument/prepareRename`.
    PrepareRename {
        /// Posição do símbolo.
        position: LspPosition,
    },
    /// `textDocument/rename`.
    Rename {
        /// Posição do símbolo.
        position: LspPosition,
        /// Novo nome informado pelo usuário.
        new_name: String,
    },
    /// `textDocument/inlayHint` restrito à faixa visível + overscan.
    InlayHint {
        /// Intervalo de linhas visíveis em coordenadas LSP.
        range: LspRange,
    },
    /// `textDocument/foldingRange` para o documento completo.
    FoldingRange,
    /// `textDocument/formatting`.
    Formatting {
        /// Largura da tabulação em espaços.
        tab_size: u32,
        /// Preferência por espaços (`true`) em vez de tabs (`false`).
        insert_spaces: bool,
    },
    /// `textDocument/rangeFormatting`.
    RangeFormatting {
        /// Faixa selecionada em coordenadas LSP.
        range: LspRange,
        /// Largura da tabulação em espaços.
        tab_size: u32,
        /// Preferência por espaços (`true`) em vez de tabs (`false`).
        insert_spaces: bool,
    },
}

/// Resposta tipada entregue pelo bridge LSP em [`crate::InputEvent::LspResponse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspResponsePayload {
    /// Resultado de `textDocument/hover`.
    Hover(Option<LspHoverResult>),
    /// Resultado de `textDocument/completion`.
    Completion(LspCompletionListResult),
    /// Resultado de `completionItem/resolve`.
    CompletionResolved {
        /// Índice original na `CompletionSession`.
        item_index: usize,
        /// Item resolvido contendo `detail`, `documentation` e `additional_text_edits`.
        item: Box<LspCompletionItem>,
    },
    /// Resultado de `textDocument/signatureHelp`.
    SignatureHelp(Option<LspSignatureHelpResult>),
    /// Localizações retornadas por `definition` ou `references`.
    Locations(Vec<LspLocation>),
    /// Ações retornadas por `textDocument/codeAction`.
    CodeActions(Vec<LspCodeActionItem>),
    /// Ação resolvida por `codeAction/resolve`.
    CodeActionResolved(Box<LspCodeActionItem>),
    /// Pré-validação de `textDocument/prepareRename`.
    PrepareRename(Option<LspPrepareRenameResult>),
    /// Edição multi-arquivo retornada por `textDocument/rename`.
    WorkspaceEdit(Option<LspWorkspaceEdit>),
    /// Inlay hints retornados por `textDocument/inlayHint`.
    InlayHints {
        /// Faixa de linhas solicitada (0-based inclusiva no início, exclusiva no fim).
        covered_lines: Range<u32>,
        /// Codificação usada nas posições de `hints`.
        encoding: LspPositionEncoding,
        /// Hints retornados pelo servidor.
        hints: Vec<LspInlayHintInput>,
    },
    /// Faixas dobráveis convertidas de `textDocument/foldingRange`.
    FoldingRanges(Vec<FoldCandidate>),
    /// Resultado de `textDocument/formatting` / `rangeFormatting` já refinado pelo
    /// diff em dois estágios (`compute_minimal_edits`) em um [`ChangeSet`] atômico.
    FormatChangeSet(Option<ChangeSet>),
    /// Resposta textual genérica (mantém compatibilidade com testes headless simples).
    RawText(Option<String>),
}

/// Estado de elegibilidade e sincronização LSP de um [`crate::Document`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspSyncStatus {
    /// Documento sem caminho ou sem linguagem LSP reconhecida.
    #[default]
    NotApplicable,
    /// Documento sincronizado ativamente com o subsistema LSP.
    Open,
    /// Documento bloqueado pelo portão $O(1)$ (`max_lsp_bytes` / `max_lsp_line_bytes`).
    OfflineLargeFile,
}

/// Severidade canônica de diagnóstico LSP, mapeada 1:1 às 4 camadas reservadas da [`MarkTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticSeverity {
    /// Erro crítico (`1` no protocolo LSP; camada `MARK_LAYER_DIAG_ERROR = 0`).
    Error,
    /// Aviso (`2` no protocolo LSP; camada `MARK_LAYER_DIAG_WARNING = 1`).
    Warning,
    /// Informação (`3` no protocolo LSP; camada `MARK_LAYER_DIAG_INFO = 2`).
    Information,
    /// Sugestão leve (`4` no protocolo LSP; camada `MARK_LAYER_DIAG_HINT = 3`).
    Hint,
}

impl DiagnosticSeverity {
    /// Retorna o `layer_id` reservado na [`MarkTree`] correspondente a esta severidade.
    #[inline]
    pub const fn layer_id(self) -> u8 {
        match self {
            Self::Error => MARK_LAYER_DIAG_ERROR,
            Self::Warning => MARK_LAYER_DIAG_WARNING,
            Self::Information => MARK_LAYER_DIAG_INFO,
            Self::Hint => MARK_LAYER_DIAG_HINT,
        }
    }

    /// Decodifica um `layer_id` da [`MarkTree`] de volta para [`DiagnosticSeverity`].
    #[inline]
    pub const fn from_layer_id(layer_id: u8) -> Option<Self> {
        match layer_id {
            MARK_LAYER_DIAG_ERROR => Some(Self::Error),
            MARK_LAYER_DIAG_WARNING => Some(Self::Warning),
            MARK_LAYER_DIAG_INFO => Some(Self::Information),
            MARK_LAYER_DIAG_HINT => Some(Self::Hint),
            _ => None,
        }
    }

    /// Prioridade crescente de pintura (maior valor desenha por cima em sobreposições).
    #[inline]
    pub const fn draw_order(self) -> u8 {
        match self {
            Self::Hint => 0,
            Self::Information => 1,
            Self::Warning => 2,
            Self::Error => 3,
        }
    }
}

/// Código identificador opcional de um diagnóstico (inteiro ou textual, ex.: `"E0308"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DiagnosticCode {
    /// Código numérico inteiro.
    Int(i32),
    /// Código textual.
    String(CompactString),
}

/// Localização relacionada adicional associada a um diagnóstico LSP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticRelatedInfo {
    /// URI de destino em formato textual (preservada sem acoplamento a `url::Url`).
    pub uri: CompactString,
    /// Intervalo no documento relacionado.
    pub range: LspRange,
    /// Explicação contextual da referência.
    pub message: String,
}

/// Metadados completos de um diagnóstico armazenados na arena externa indexada por [`MarkId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticPayload {
    /// Identificador do servidor emissor (ex.: `"rust-analyzer"`).
    pub server_id: CompactString,
    /// Severidade canônica do diagnóstico.
    pub severity: DiagnosticSeverity,
    /// Código opcional (ex.: `"E0308"` ou inteiro).
    pub code: Option<DiagnosticCode>,
    /// Fonte opcional (ex.: `"rustc"`, `"clippy"`, `"rust-analyzer"`).
    pub source: Option<CompactString>,
    /// Mensagem descritiva principal.
    pub message: String,
    /// Informações relacionadas em outros locais do workspace.
    pub related_information: Vec<DiagnosticRelatedInfo>,
    /// JSON bruto opaco (`Diagnostic.data`) preservado para `textDocument/codeAction`.
    pub raw_data: Option<String>,
}

/// Diagnóstico recebido via `InputEvent::LspDiagnostics` antes da resolução para `ByteOffset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnosticInput {
    /// Intervalo em coordenadas LSP na `version` publicada.
    pub range: LspRange,
    /// Severidade normalizada (`Error` quando omitida pelo servidor).
    pub severity: DiagnosticSeverity,
    /// Código opcional.
    pub code: Option<DiagnosticCode>,
    /// Fonte opcional.
    pub source: Option<CompactString>,
    /// Mensagem principal.
    pub message: String,
    /// Informações relacionadas.
    pub related_information: Vec<DiagnosticRelatedInfo>,
    /// JSON bruto opaco (`Diagnostic.data`).
    pub raw_data: Option<String>,
}

/// Contadores agregados de diagnósticos ativos em um documento (mantidos em $O(1)$).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiagnosticCounts {
    /// Total de diagnósticos `Error`.
    pub errors: u32,
    /// Total de diagnósticos `Warning`.
    pub warnings: u32,
    /// Total de diagnósticos `Information`.
    pub information: u32,
    /// Total de diagnósticos `Hint`.
    pub hints: u32,
}

impl DiagnosticCounts {
    /// Soma total de diagnósticos em todas as severidades.
    #[inline]
    pub const fn total(self) -> u32 {
        self.errors
            .saturating_add(self.warnings)
            .saturating_add(self.information)
            .saturating_add(self.hints)
    }

    /// Indica se não há nenhum diagnóstico ativo.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.errors == 0 && self.warnings == 0 && self.information == 0 && self.hints == 0
    }

    #[inline]
    fn inc(&mut self, severity: DiagnosticSeverity) {
        match severity {
            DiagnosticSeverity::Error => self.errors = self.errors.saturating_add(1),
            DiagnosticSeverity::Warning => self.warnings = self.warnings.saturating_add(1),
            DiagnosticSeverity::Information => {
                self.information = self.information.saturating_add(1)
            }
            DiagnosticSeverity::Hint => self.hints = self.hints.saturating_add(1),
        }
    }

    #[inline]
    fn dec(&mut self, severity: DiagnosticSeverity) {
        match severity {
            DiagnosticSeverity::Error => self.errors = self.errors.saturating_sub(1),
            DiagnosticSeverity::Warning => self.warnings = self.warnings.saturating_sub(1),
            DiagnosticSeverity::Information => {
                self.information = self.information.saturating_sub(1)
            }
            DiagnosticSeverity::Hint => self.hints = self.hints.saturating_sub(1),
        }
    }
}

/// Arena externa de [`DiagnosticPayload`] indexada por [`MarkId`], mantendo
/// sincronia estrita com as 4 camadas de diagnóstico na [`MarkTree`].
#[derive(Debug, Default, Clone)]
pub struct DiagnosticStore {
    payloads: HashMap<MarkId, DiagnosticPayload>,
    by_server: HashMap<CompactString, Vec<(MarkId, u8)>>,
    counts: DiagnosticCounts,
}

impl DiagnosticStore {
    /// Cria uma arena vazia.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Contadores agregados por severidade em $O(1)$.
    #[inline]
    pub const fn counts(&self) -> DiagnosticCounts {
        self.counts
    }

    /// Quantidade total de diagnósticos armazenados.
    #[inline]
    pub fn len(&self) -> usize {
        self.payloads.len()
    }

    /// Indica se a arena está vazia.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.payloads.is_empty()
    }

    /// Consulta o [`DiagnosticPayload`] associado a `id` em $O(1)$ amortizado.
    #[inline]
    pub fn get(&self, id: MarkId) -> Option<&DiagnosticPayload> {
        self.payloads.get(&id)
    }

    /// Remove todos os diagnósticos publicados por `server_id` tanto da arena
    /// quanto da [`MarkTree`].
    pub fn clear_for_server(&mut self, marks: &mut MarkTree, server_id: &str) {
        let Some(entries) = self.by_server.remove(server_id) else {
            return;
        };

        // Fast-path quando era o único servidor com diagnósticos neste documento.
        if self.by_server.is_empty() {
            marks.remove_layer(MARK_LAYER_DIAG_ERROR);
            marks.remove_layer(MARK_LAYER_DIAG_WARNING);
            marks.remove_layer(MARK_LAYER_DIAG_INFO);
            marks.remove_layer(MARK_LAYER_DIAG_HINT);
            self.payloads.clear();
            self.counts = DiagnosticCounts::default();
            return;
        }

        for (id, layer_id) in entries {
            marks.remove_in_layer(id, layer_id);
            if let Some(payload) = self.payloads.remove(&id) {
                self.counts.dec(payload.severity);
            }
        }
    }

    /// Remove todos os diagnósticos de todos os servidores na [`MarkTree`] e na arena.
    pub fn clear_all(&mut self, marks: &mut MarkTree) {
        if self.payloads.is_empty() && self.by_server.is_empty() {
            return;
        }
        marks.remove_layer(MARK_LAYER_DIAG_ERROR);
        marks.remove_layer(MARK_LAYER_DIAG_WARNING);
        marks.remove_layer(MARK_LAYER_DIAG_INFO);
        marks.remove_layer(MARK_LAYER_DIAG_HINT);
        self.payloads.clear();
        self.by_server.clear();
        self.counts = DiagnosticCounts::default();
    }

    /// Substitui atomicamente os diagnósticos de `server_id` inserindo cada
    /// intervalo resolvido na camada correspondente da [`MarkTree`] com
    /// `start_bias: Bias::Right` e `end_bias: Bias::Left`.
    pub fn replace_for_server(
        &mut self,
        marks: &mut MarkTree,
        server_id: &str,
        items: Vec<(Range<usize>, DiagnosticPayload)>,
    ) {
        self.clear_for_server(marks, server_id);
        if items.is_empty() {
            return;
        }

        let mut server_ids = Vec::with_capacity(items.len());
        for (byte_range, payload) in items {
            let layer_id = payload.severity.layer_id();
            // Invariante 5 da Fase 4: `start_bias: Bias::Right`, `end_bias: Bias::Left`.
            if let Ok(mark_id) = marks.insert(byte_range, layer_id, Bias::Right, Bias::Left) {
                self.counts.inc(payload.severity);
                server_ids.push((mark_id, layer_id));
                self.payloads.insert(mark_id, payload);
            }
        }

        if !server_ids.is_empty() {
            self.by_server
                .insert(CompactString::new(server_id), server_ids);
        }
    }
}

/// Transição de revisão LSP registrada para projetar diagnósticos de versões anteriores.
#[derive(Debug, Clone)]
pub struct LspRevisionEntry {
    /// `lsp_version` do documento imediatamente antes desta edição.
    pub from_version: i32,
    /// `lsp_version` do documento imediatamente após desta edição.
    pub to_version: i32,
    /// Snapshot CoW $O(1)$ (`Arc`) no estado `from_version` para resolver `LspRange`.
    pub before_snapshot: BufferSnapshot,
    /// [`ChangeSet`] canônico que transforma `from_version` em `to_version`.
    pub changeset: ChangeSet,
}

/// Histórico curto limitado das últimas revisões LSP de um documento elegível.
///
/// Permite projetar diagnósticos recebidos com `version < current_lsp_version`
/// durante digitação rápida sem reter snapshots no `History` de Undo/Redo.
#[derive(Debug, Default, Clone)]
pub struct LspRevisionRing {
    entries: VecDeque<LspRevisionEntry>,
}

impl LspRevisionRing {
    /// Cria um anel vazio.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Quantidade de transições retidas atualmente.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Indica se o anel está vazio.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Registra a transição `from_version -> to_version`, descartando a entrada
    /// mais antiga caso ultrapasse [`MAX_RECENT_LSP_REVISIONS`].
    pub fn push(&mut self, entry: LspRevisionEntry) {
        if self.entries.len() >= MAX_RECENT_LSP_REVISIONS {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    /// Descarta entradas estritamente anteriores a `ack_version` após o servidor
    /// alcançar essa revisão.
    pub fn prune_before(&mut self, ack_version: i32) {
        while let Some(front) = self.entries.front() {
            if front.from_version < ack_version {
                self.entries.pop_front();
            } else {
                break;
            }
        }
    }

    /// Limpa todo o histórico curto (ex.: ao recarregar arquivo ou exceder o portão Tier 2).
    #[inline]
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Retorna a transição mais recente registrada no anel, se existir.
    #[inline]
    pub fn latest(&self) -> Option<&LspRevisionEntry> {
        self.entries.back()
    }

    /// Resolve `range` (publicado para `target_version`) em `Range<usize>` no buffer atual.
    ///
    /// - Se `target_version` é `None` ou igual a `current_version`, resolve diretamente
    ///   em `current_buf`.
    /// - Se `target_version == Some(v)` com `v < current_version`, resolve `range` sobre
    ///   o snapshot da revisão `v` e projeta `start` (`Assoc::After` / `Bias::Right`) e
    ///   `end` (`Assoc::Before` / `Bias::Left`) através de cada [`ChangeSet`] até
    ///   `current_version`.
    /// - Se `v` for obsoleto demais (fora da janela) ou futuro (`> current_version`),
    ///   retorna `None`.
    pub fn project_byte_range(
        &self,
        target_version: Option<i32>,
        current_version: i32,
        current_buf: &TextBuffer,
        range: LspRange,
        encoding: LspPositionEncoding,
    ) -> Option<Range<usize>> {
        let Some(ver) = target_version else {
            return Some(lsp_range_to_byte_range(current_buf, range, encoding));
        };
        if ver == current_version {
            return Some(lsp_range_to_byte_range(current_buf, range, encoding));
        }
        if ver > current_version {
            return None;
        }

        let start_idx = self.entries.iter().position(|e| e.from_version == ver)?;
        let base_buf = self.entries[start_idx].before_snapshot.buffer();
        let initial = lsp_range_to_byte_range(base_buf, range, encoding);

        let mut start = ByteOffset(initial.start);
        let mut end = ByteOffset(initial.end);
        let mut expected_ver = ver;

        for entry in self.entries.iter().skip(start_idx) {
            if entry.from_version != expected_ver {
                return None;
            }
            start = entry.changeset.map_offset(start, Assoc::After);
            end = entry.changeset.map_offset(end, Assoc::Before);
            if end < start {
                end = start;
            }
            expected_ver = entry.to_version;
        }

        if expected_ver != current_version {
            return None;
        }

        let len = current_buf.len();
        let final_start = start.0.min(len);
        let final_end = end.0.min(len).max(final_start);
        Some(final_start..final_end)
    }
}

/// Detecta o `languageId` canônico LSP a partir da extensão do arquivo.
pub fn detect_lsp_language_id(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "rs" => "rust",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "py" | "pyi" => "python",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "go" => "go",
        "zig" => "zig",
        "toml" => "toml",
        "json" | "jsonc" => "json",
        _ => return None,
    })
}

/// Converte [`ByteOffset`] para [`LspPosition`] em $O(\log N)$ conforme o encoding negociado.
pub fn lsp_position_from_offset(
    buf: &TextBuffer,
    offset: ByteOffset,
    encoding: LspPositionEncoding,
) -> LspPosition {
    let clamped = ByteOffset(offset.0.min(buf.len()));
    match encoding {
        LspPositionEncoding::Utf8 => buf
            .try_byte_to_point(clamped)
            .map(LspPosition::from_point)
            .unwrap_or_default(),
        LspPositionEncoding::Utf16 => buf
            .try_byte_to_point_utf16(clamped)
            .map(LspPosition::from_point_utf16)
            .unwrap_or_default(),
    }
}

/// Converte uma [`LspPosition`] para [`ByteOffset`] válido em $O(\log N)$, com clamp seguro
/// quando o servidor reporta linha ou coluna ligeiramente fora dos limites do buffer.
pub fn lsp_position_to_byte(
    buf: &TextBuffer,
    pos: LspPosition,
    encoding: LspPositionEncoding,
) -> ByteOffset {
    let total_lines = buf.line_count();
    if total_lines == 0 || buf.is_empty() {
        return ByteOffset::ZERO;
    }
    if pos.line >= total_lines {
        return ByteOffset(buf.len());
    }
    let resolved = match encoding {
        LspPositionEncoding::Utf8 => buf.try_point_to_byte(Point::new(pos.line, pos.character)),
        LspPositionEncoding::Utf16 => {
            buf.try_point_utf16_to_byte(PointUtf16::new(pos.line, pos.character))
        }
    };
    resolved
        .unwrap_or(ByteOffset(buf.len()))
        .min(ByteOffset(buf.len()))
}

/// Converte um [`LspRange`] em `Range<usize>` de bytes UTF-8 válidos sobre `buf`.
pub fn lsp_range_to_byte_range(
    buf: &TextBuffer,
    range: LspRange,
    encoding: LspPositionEncoding,
) -> Range<usize> {
    let start = lsp_position_to_byte(buf, range.start, encoding).0;
    let end = lsp_position_to_byte(buf, range.end, encoding).0;
    if end < start {
        start..start
    } else {
        start..end
    }
}

/// Converte uma lista de [`TextEditEvent`] (em coordenadas pré-edição) para
/// [`LspContentChange`] usando [`Point`] (`Utf8`) ou [`PointUtf16`] (`Utf16`),
/// ordenando em **ordem estritamente decrescente de `start_byte`** para preservar
/// validade sequencial no servidor LSP (Invariante 4 da Fase 4).
pub fn text_edits_to_lsp_changes(
    edits: &[TextEditEvent],
    encoding: LspPositionEncoding,
) -> Vec<LspContentChange> {
    let mut indices: Vec<usize> = (0..edits.len()).collect();
    indices.sort_by(|&a, &b| edits[b].start_byte.cmp(&edits[a].start_byte));

    let mut out = Vec::with_capacity(edits.len());
    for idx in indices {
        let ev = &edits[idx];
        let range = match encoding {
            LspPositionEncoding::Utf8 => LspRange::new(
                LspPosition::from_point(ev.start_point),
                LspPosition::from_point(ev.old_end_point),
            ),
            LspPositionEncoding::Utf16 => LspRange::new(
                LspPosition::from_point_utf16(ev.start_utf16),
                LspPosition::from_point_utf16(ev.old_end_utf16),
            ),
        };
        out.push(LspContentChange {
            range: Some(range),
            text: ev.inserted_text.to_string(),
        });
    }
    out
}

/// Extrai todos os hunks de `changeset` em **coordenadas pré-edição exatas** sobre
/// `before`, em ordem estritamente decrescente de `start_byte`.
///
/// Retorna `None` quando a quantidade de hunks excede [`MAX_INCREMENTAL_LSP_HUNKS`]
/// (sinalizando ao chamador que deve emitir sincronização integral `range: None`).
pub fn extract_pre_edit_lsp_events(
    before: &TextBuffer,
    changeset: &ChangeSet,
) -> Option<Vec<TextEditEvent>> {
    if changeset.is_identity() {
        return Some(Vec::new());
    }

    let ops = changeset.ops();
    let mut raw_hunks: Vec<(usize, usize, CompactString)> = Vec::new();
    let mut old_pos = 0usize;
    let mut idx = 0usize;

    while idx < ops.len() {
        match &ops[idx] {
            Operation::Retain(n) => {
                old_pos += *n;
                idx += 1;
            }
            Operation::Delete(del_len) => {
                let inserted = match ops.get(idx + 1) {
                    Some(Operation::Insert(text)) => {
                        idx += 2;
                        text.clone()
                    }
                    Some(Operation::InsertSlice(_)) => {
                        // Fatias CoW gigantes ultrapassam o teto de sincronização incremental.
                        return None;
                    }
                    _ => {
                        idx += 1;
                        CompactString::default()
                    }
                };
                raw_hunks.push((old_pos, old_pos + *del_len, inserted));
                old_pos += *del_len;
            }
            Operation::Insert(text) => {
                raw_hunks.push((old_pos, old_pos, text.clone()));
                idx += 1;
            }
            Operation::InsertSlice(_) => {
                return None;
            }
        }
        if raw_hunks.len() > MAX_INCREMENTAL_LSP_HUNKS {
            return None;
        }
    }

    let mut events = Vec::with_capacity(raw_hunks.len());
    // Itera em ordem reversa (`start_byte` estritamente decrescente).
    for (start_off, old_end_off, inserted_text) in raw_hunks.into_iter().rev() {
        let start_byte = ByteOffset(start_off);
        let old_end_byte = ByteOffset(old_end_off);
        let new_end_byte = ByteOffset(start_off + inserted_text.len());

        let start_point = before.try_byte_to_point(start_byte).ok()?;
        let old_end_point = if old_end_off == start_off {
            start_point
        } else {
            before.try_byte_to_point(old_end_byte).ok()?
        };
        let start_utf16 = before.try_byte_to_point_utf16(start_byte).ok()?;
        let old_end_utf16 = if old_end_off == start_off {
            start_utf16
        } else {
            before.try_byte_to_point_utf16(old_end_byte).ok()?
        };

        events.push(TextEditEvent {
            start_byte,
            old_end_byte,
            new_end_byte,
            start_point,
            old_end_point,
            new_end_point: start_point,
            start_utf16,
            old_end_utf16,
            inserted_text,
        });
    }

    Some(events)
}

/// Materializa o texto integral de um [`BufferSnapshot`] elegível ao LSP
/// (uso restrito a documentos já validados pelo portão $O(1)$ `max_lsp_bytes`).
pub fn snapshot_to_full_lsp_change(snapshot: &BufferSnapshot) -> LspContentChange {
    LspContentChange {
        range: None,
        text: snapshot.buffer().to_string(),
    }
}

/// Aplica sequencialmente uma lista de [`LspContentChange`] sobre um [`TextBuffer`]
/// exatamente como um servidor LSP conforme a especificação 3.17/3.18.
///
/// Utilizado em testes unitários para provar equivalência bit-a-bit entre
/// `koda-text` e o estado reconstruído no servidor remoto.
#[cfg(test)]
pub fn simulate_server_apply_changes(
    initial: &str,
    changes: &[LspContentChange],
    encoding: LspPositionEncoding,
) -> String {
    let mut buf = TextBuffer::from_str(initial);
    for ch in changes {
        match ch.range {
            None => {
                buf = TextBuffer::from_str(&ch.text);
            }
            Some(range) => {
                let bytes = lsp_range_to_byte_range(&buf, range, encoding);
                if bytes.start < bytes.end {
                    buf.try_remove(ByteOffset(bytes.start)..ByteOffset(bytes.end))
                        .expect("valid LSP remove range");
                }
                if !ch.text.is_empty() {
                    buf.try_insert(ByteOffset(bytes.start), &ch.text)
                        .expect("valid LSP insert offset");
                }
            }
        }
    }
    buf.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_text::MARK_DIAG_LAYERS_MASK;

    #[test]
    fn multi_cursor_changeset_with_emojis_serializes_in_descending_order_for_utf8_and_utf16() {
        let initial = "let a = \"😀\";\nlet b = \"🦀\";\nlet c = 1;\n";
        let before = TextBuffer::from_str(initial);
        let crab_start = initial.find('🦀').expect("crab");
        let crab_end = crab_start + '🦀'.len_utf8();
        let smile_start = initial.find('😀').expect("smile");
        let smile_end = smile_start + '😀'.len_utf8();

        // Edição multi-cursor com variação de comprimento e quebra de linha no primeiro hunk.
        let cs = ChangeSet::from_edits(
            before.len(),
            [
                (ByteOffset(smile_start)..ByteOffset(smile_end), "🚀\n// ok"),
                (ByteOffset(crab_start)..ByteOffset(crab_end), "KODA"),
            ],
        )
        .expect("changeset");

        let mut expected_buf = before.clone();
        cs.apply(&mut expected_buf).expect("apply");
        let expected_text = expected_buf.to_string();

        let pre_events = extract_pre_edit_lsp_events(&before, &cs).expect("pre events");
        assert_eq!(pre_events.len(), 2);
        // Ordem estritamente decrescente de offset.
        assert!(pre_events[0].start_byte > pre_events[1].start_byte);

        // UTF-8: aplica sequencialmente no servidor simulado e confere igualdade exata.
        let changes_utf8 = text_edits_to_lsp_changes(&pre_events, LspPositionEncoding::Utf8);
        assert_eq!(changes_utf8.len(), 2);
        assert_eq!(
            changes_utf8[0].range,
            Some(LspRange::new(
                LspPosition::new(1, 9),
                LspPosition::new(1, 13), // 4 bytes UTF-8 para 🦀
            ))
        );
        assert_eq!(
            simulate_server_apply_changes(initial, &changes_utf8, LspPositionEncoding::Utf8),
            expected_text
        );

        // UTF-16: emoji ocupa 2 code units em vez de 4 bytes.
        let changes_utf16 = text_edits_to_lsp_changes(&pre_events, LspPositionEncoding::Utf16);
        assert_eq!(
            changes_utf16[0].range,
            Some(LspRange::new(
                LspPosition::new(1, 9),
                LspPosition::new(1, 11), // 2 unidades UTF-16 para 🦀
            ))
        );
        assert_eq!(
            simulate_server_apply_changes(initial, &changes_utf16, LspPositionEncoding::Utf16),
            expected_text
        );
    }

    #[test]
    fn revision_ring_projects_stale_diagnostics_across_rapid_typing() {
        let mut buf = TextBuffer::from_str("fn main() {\n    let x = bad_var;\n}\n");
        let mut ring = LspRevisionRing::new();
        let mut marks = MarkTree::new();
        let mut store = DiagnosticStore::new();

        // Versão 1 -> 2: usuário insere comentário no topo (desloca todas as linhas).
        let snap1 = BufferSnapshot::from_buffer(&buf, 1);
        let cs1 = ChangeSet::from_edits(buf.len(), [(ByteOffset(0)..ByteOffset(0), "// hi 😀\n")])
            .expect("cs1");
        cs1.apply(&mut buf).expect("apply cs1");
        ring.push(LspRevisionEntry {
            from_version: 1,
            to_version: 2,
            before_snapshot: snap1,
            changeset: cs1,
        });

        // Versão 2 -> 3: usuário insere espaços antes de `bad_var` na linha que agora é 2.
        let snap2 = BufferSnapshot::from_buffer(&buf, 2);
        let text2 = buf.to_string();
        let bad_off2 = text2.find("bad_var").expect("bad_var");
        let cs2 = ChangeSet::from_edits(
            buf.len(),
            [(ByteOffset(bad_off2)..ByteOffset(bad_off2), "  ")],
        )
        .expect("cs2");
        cs2.apply(&mut buf).expect("apply cs2");
        ring.push(LspRevisionEntry {
            from_version: 2,
            to_version: 3,
            before_snapshot: snap2,
            changeset: cs2,
        });

        // Diagnóstico chega atrasado referenciando version = 1 (linha 1, col 12..19 = "bad_var").
        let stale_range = LspRange::new(LspPosition::new(1, 12), LspPosition::new(1, 19));
        let projected = ring
            .project_byte_range(Some(1), 3, &buf, stale_range, LspPositionEncoding::Utf16)
            .expect("projected from v1 -> v3");

        let final_text = buf.to_string();
        assert_eq!(&final_text[projected.clone()], "bad_var");

        // Insere na MarkTree com Bias::Right / Bias::Left e valida arena externa.
        store.replace_for_server(
            &mut marks,
            "rust-analyzer",
            vec![(
                projected.clone(),
                DiagnosticPayload {
                    server_id: CompactString::const_new("rust-analyzer"),
                    severity: DiagnosticSeverity::Error,
                    code: Some(DiagnosticCode::String(CompactString::const_new("E0425"))),
                    source: Some(CompactString::const_new("rustc")),
                    message: "cannot find value `bad_var` in this scope".to_owned(),
                    related_information: Vec::new(),
                    raw_data: Some("{\"fix\":true}".to_owned()),
                },
            )],
        );

        assert_eq!(store.counts().errors, 1);
        let mut out = Vec::new();
        marks.query_overlapping(0..buf.len(), MARK_DIAG_LAYERS_MASK, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].layer_id, MARK_LAYER_DIAG_ERROR);
        assert_eq!(out[0].start_bias, Bias::Right);
        assert_eq!(out[0].end_bias, Bias::Left);
        assert_eq!(out[0].byte_range(), projected);
        let payload = store.get(out[0].id).expect("payload by MarkId");
        assert_eq!(payload.source.as_deref(), Some("rustc"));
        assert_eq!(payload.raw_data.as_deref(), Some("{\"fix\":true}"));

        // Digitar imediatamente antes do erro (start_bias: Right) desloca o span sem expandir;
        // digitar imediatamente após o erro (end_bias: Left) não expande o span.
        let cs3 = ChangeSet::from_edits(
            buf.len(),
            [(
                ByteOffset(projected.start)..ByteOffset(projected.start),
                "/*p*/",
            )],
        )
        .expect("cs3");
        cs3.apply(&mut buf).expect("apply cs3");
        marks.apply_changeset(&cs3);

        out.clear();
        marks.query_overlapping(0..buf.len(), MARK_DIAG_LAYERS_MASK, &mut out);
        let after_text = buf.to_string();
        assert_eq!(&after_text[out[0].byte_range()], "bad_var");
    }
}
