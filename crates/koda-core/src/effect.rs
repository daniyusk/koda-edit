//! Efeitos colaterais declarativos ([`CoreEffect`]) emitidos por [`crate::EditorCore`].
//!
//! Mantém o núcleo `koda-core` 100% determinístico e testável sem disco real,
//! sistema de janelas ou área de transferência: o host (`koda-app` ou suíte de
//! testes) executa os efeitos retornados por [`crate::EditorCore::dispatch`].

use core::ops::Range;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use compact_str::CompactString;
use koda_text::{BufferSnapshot, ChangeSet, PluginId, PluginMarkSpec, RevisionId, TextEditEvent};

use crate::config::RecoveryMode;
use crate::config_patch::ConfigSettingPatch;
use crate::dialog::FileDialogRequest;
use crate::search_protocol::{FileFingerprint, WorkspaceReplaceRequest, WorkspaceSearchRequest};

/// Alvo para verificação não destrutiva de modificações externas em disco (`notify` / foco).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCheckTarget {
    /// Identificador do documento aberto no núcleo.
    pub doc_id: DocumentId,
    /// Caminho persistido em disco.
    pub path: PathBuf,
    /// Último [`FileFingerprint`] (`112 B`) conhecido pelo núcleo.
    pub expected_fingerprint: Option<FileFingerprint>,
    /// Indica se o buffer atual possui alterações não salvas.
    pub is_dirty: bool,
    /// Snapshot `O(1)` elegível para diff incremental Tier 1 quando `!is_dirty`.
    pub clean_snapshot: Option<BufferSnapshot>,
}

/// Limiar em bytes até o qual cópias para o clipboard são materializadas inline
/// em [`CompactString`] sem reter um [`BufferSnapshot`] (`4 KiB`).
pub const CLIPBOARD_INLINE_THRESHOLD_BYTES: usize = 4 * 1024;

/// Contêiner inline-1 para intervalos de bytes selecionados sem dependência externa.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InlineRanges {
    /// Nenhum intervalo selecionado.
    #[default]
    Empty,
    /// Caso comum (cursor único / `Ctrl+A`): zero alocações na heap.
    Single(Range<usize>),
    /// Múltiplas seleções disjuntas.
    Many(Vec<Range<usize>>),
}

impl InlineRanges {
    /// Cria um contêiner vazio.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self::Empty
    }

    /// Cria um contêiner contendo exatamente um intervalo sem alocar na heap.
    #[inline]
    #[must_use]
    pub const fn from_single(range: Range<usize>) -> Self {
        Self::Single(range)
    }

    /// Adiciona um intervalo ao contêiner.
    pub fn push(&mut self, range: Range<usize>) {
        match self {
            Self::Empty => *self = Self::Single(range),
            Self::Single(first) => {
                let first = first.clone();
                *self = Self::Many(vec![first, range]);
            }
            Self::Many(vec) => vec.push(range),
        }
    }

    /// Quantidade de intervalos armazenados.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Single(_) => 1,
            Self::Many(vec) => vec.len(),
        }
    }

    /// Retorna `true` se não houver intervalos armazenados.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// Itera sobre os intervalos em ordem crescente.
    #[inline]
    pub fn iter(&self) -> InlineRangesIter<'_> {
        match self {
            Self::Empty => InlineRangesIter::Slice(&[]),
            Self::Single(r) => InlineRangesIter::Single(Some(r)),
            Self::Many(vec) => InlineRangesIter::Slice(vec.as_slice()),
        }
    }
}

/// Iterador sobre os intervalos armazenados em [`InlineRanges`].
#[derive(Debug, Clone)]
pub enum InlineRangesIter<'a> {
    /// Iteração inline sem alocação sobre um único intervalo.
    Single(Option<&'a Range<usize>>),
    /// Iteração sobre fatia contígua.
    Slice(&'a [Range<usize>]),
}

impl<'a> Iterator for InlineRangesIter<'a> {
    type Item = &'a Range<usize>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(slot) => slot.take(),
            Self::Slice(slice) => {
                let (first, rest) = slice.split_first()?;
                *slice = rest;
                Some(first)
            }
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = match self {
            Self::Single(Some(_)) => 1,
            Self::Single(None) => 0,
            Self::Slice(slice) => slice.len(),
        };
        (len, Some(len))
    }
}

impl ExactSizeIterator for InlineRangesIter<'_> {}

/// Carga útil em duas camadas para operações de área de transferência ([`CoreEffect::SetClipboard`]).
///
/// - Seleções curtas (`<= 4 KiB`) são materializadas inline em [`CompactString`].
/// - Seleções maiores capturam um [`BufferSnapshot`] CoW (`Arc`) em $O(1)$ sem alocar `String`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPayload {
    /// Texto curto inlineado (`<= CLIPBOARD_INLINE_THRESHOLD_BYTES`).
    Inline(CompactString),
    /// Captura zero-copy em $O(1)$ sobre nós CoW da B+ Tree.
    SnapshotSlice {
        /// Snapshot imutável CoW da B+ Tree no instante da cópia.
        snapshot: BufferSnapshot,
        /// Intervalos UTF-8 selecionados (inline-1 sem dependência externa).
        ranges: InlineRanges,
        /// Comprimento total em bytes UTF-8 (incluindo `\n` entre multi-seleções).
        total_bytes: u64,
        /// Token de sequência do clipboard externo associado (`0` = não rastreado).
        os_seq_token: u64,
        /// Indica conteúdo grande ou sensível para sinalização de histórico/cloud do SO.
        sensitive: bool,
    },
}

impl ClipboardPayload {
    /// Comprimento total em bytes UTF-8 desta carga útil.
    #[inline]
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        match self {
            Self::Inline(s) => s.len() as u64,
            Self::SnapshotSlice { total_bytes, .. } => *total_bytes,
        }
    }

    /// Retorna `true` se o conteúdo do payload for vazio.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_bytes() == 0
    }

    /// Token de sequência do clipboard externo registrado para esta cópia (`0` = não rastreado).
    #[inline]
    #[must_use]
    pub const fn os_seq_token(&self) -> u64 {
        match self {
            Self::Inline(_) => 0,
            Self::SnapshotSlice { os_seq_token, .. } => *os_seq_token,
        }
    }

    /// Atualiza `os_seq_token` após publicação na Camada 2.
    #[inline]
    pub fn set_os_seq_token(&mut self, token: u64) {
        if let Self::SnapshotSlice { os_seq_token, .. } = self {
            *os_seq_token = token;
        }
    }

    /// Indica se o payload foi marcado como sensível.
    #[inline]
    #[must_use]
    pub const fn is_sensitive(&self) -> bool {
        match self {
            Self::Inline(_) => false,
            Self::SnapshotSlice { sensitive, .. } => *sensitive,
        }
    }

    /// Retorna o texto inline se a variante for [`ClipboardPayload::Inline`].
    #[inline]
    #[must_use]
    pub fn as_inline_str(&self) -> Option<&str> {
        match self {
            Self::Inline(s) => Some(s.as_str()),
            Self::SnapshotSlice { .. } => None,
        }
    }

    /// Calcula o número exato de unidades de código UTF-16 produzidas ao serializar
    /// este payload (sem incluir terminador NUL), aproveitando [`koda_text::TextSummary::utf16_units`]
    /// em $O(1)$ / $O(\log N)$ e contornando o `LruPageCache`.
    pub fn utf16_units_bypass_lru(&self) -> io::Result<usize> {
        match self {
            Self::Inline(s) => Ok(s.encode_utf16().count()),
            Self::SnapshotSlice {
                snapshot, ranges, ..
            } => {
                let mut total = ranges.len().saturating_sub(1); // '\n' entre multi-seleções
                for range in ranges.iter() {
                    total = total
                        .checked_add(
                            snapshot.utf16_units_in_range_bypass_lru(range.start, range.end)?,
                        )
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "contagem UTF-16 excede usize",
                            )
                        })?;
                }
                Ok(total)
            }
        }
    }

    /// Transmite o conteúdo UTF-8 em blocos limitados sem poluir o `LruPageCache` no Tier 2.
    ///
    /// `chunk_buf` deve possuir ao menos `4` bytes para acomodar qualquer ponto de código UTF-8.
    pub fn for_each_chunk_bypass_lru<F>(&self, chunk_buf: &mut [u8], mut f: F) -> io::Result<()>
    where
        F: FnMut(&str) -> io::Result<()>,
    {
        match self {
            Self::Inline(s) => {
                if !s.is_empty() {
                    f(s.as_str())?;
                }
                Ok(())
            }
            Self::SnapshotSlice {
                snapshot, ranges, ..
            } => {
                if chunk_buf.len() < 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "chunk_buf precisa de ao menos 4 bytes para fronteira UTF-8",
                    ));
                }
                for (i, range) in ranges.iter().enumerate() {
                    if i > 0 {
                        f("\n")?;
                    }
                    let mut pos = range.start;
                    while pos < range.end {
                        let want = (range.end - pos).min(chunk_buf.len());
                        let s = snapshot.read_range_bypass_lru(pos, &mut chunk_buf[..want])?;
                        if s.is_empty() {
                            break;
                        }
                        pos += s.len();
                        f(s)?;
                    }
                }
                Ok(())
            }
        }
    }

    /// Materializa o texto integral somente se `total_bytes() <= max_bytes`.
    pub fn extract_text_within(&self, max_bytes: usize) -> io::Result<Option<String>> {
        let total = self.total_bytes();
        if total > max_bytes as u64 {
            return Ok(None);
        }
        match self {
            Self::Inline(s) => Ok(Some(s.as_str().to_owned())),
            Self::SnapshotSlice { .. } => {
                let cap = total as usize;
                let mut out = String::with_capacity(cap);
                let mut scratch = vec![0u8; (64 * 1024).min(cap.max(4))];
                self.for_each_chunk_bypass_lru(&mut scratch, |chunk| {
                    out.push_str(chunk);
                    Ok(())
                })?;
                Ok(Some(out))
            }
        }
    }

    /// Materializa um prefixo UTF-8 válido limitado a `max_bytes`, retornando `(texto, truncado)`.
    pub fn extract_prefix_utf8(&self, max_bytes: usize) -> io::Result<(String, bool)> {
        let total = self.total_bytes();
        if max_bytes == 0 || total == 0 {
            return Ok((String::new(), total > 0));
        }
        if let Self::Inline(s) = self {
            if s.len() <= max_bytes {
                return Ok((s.as_str().to_owned(), false));
            }
            let mut end = max_bytes;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            return Ok((s[..end].to_owned(), true));
        }

        let target = total.min(max_bytes as u64) as usize;
        let truncated = total > max_bytes as u64;
        let mut out = String::with_capacity(target);
        let mut scratch = vec![0u8; (64 * 1024).min(target.max(4))];
        self.for_each_chunk_bypass_lru(&mut scratch, |chunk| {
            let rem = target.saturating_sub(out.len());
            if rem == 0 {
                return Ok(());
            }
            if chunk.len() <= rem {
                out.push_str(chunk);
            } else {
                let mut end = rem;
                while end > 0 && !chunk.is_char_boundary(end) {
                    end -= 1;
                }
                out.push_str(&chunk[..end]);
            }
            Ok(())
        })?;
        Ok((out, truncated))
    }
}

use crate::arena::{DocumentId, TermId};
use crate::config::EditorConfig;
use crate::lsp::{
    LspContentChange, LspPositionEncoding, LspRequestKind, LspRequestPayload, LspResourceOp,
    LspTextDocumentEdit,
};
use crate::overlay::PickerKind;
use crate::render_frame::Rect;

/// Lote atômico de marcas produzidas por um plugin para atualização da sua camada
/// isolada na `MarkTree` (`bits 8..=31`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMarkBatch {
    /// Identificador numérico estável do plugin (`1..=65535`).
    pub plugin_id: PluginId,
    /// Marcas a gravar atomicamente na camada do plugin (vazio = limpa marcas do plugin).
    pub marks: Vec<PluginMarkSpec>,
}

/// Motivo de disparo de uma operação de formatação ([`CoreEffect::FormatBuffer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FormatTrigger {
    /// Invocado explicitamente pelo usuário (`:format`, `:format-force`, `:format-range` ou atalho).
    Manual,
    /// Invocado automaticamente durante `Action::Save` quando `format.on_save = true`.
    OnSave,
}

/// Efeito colateral emitido pelo núcleo headless para execução nos workers OS
/// compartilhados ([`koda_runtime::SessionDriver`]).
#[derive(Debug, Clone)]
pub enum RuntimeEffect {
    /// Move a user installation, preserving its files.
    ManageExtension {
        /// Selected manifest.
        manifest: std::path::PathBuf,
        /// Uninstall instead of toggling.
        remove: bool,
    },
    /// Control a trusted process.
    Launch(crate::execution::Launch),
    /// Solicita ao host abrir um arquivo do disco (Tier 1 ou Tier 2 via `TextBuffer::open_file`).
    OpenFile {
        /// Caminho do arquivo a ser aberto.
        path: PathBuf,
    },
    /// Solicita ao host gravar atomicamente em segundo plano (`std::thread`) um
    /// [`BufferSnapshot`] imutável capturado em `O(1)` (`Arc` CoW).
    SaveSnapshot {
        /// Documento de origem do snapshot.
        doc_id: DocumentId,
        /// Caminho de destino em disco.
        path: PathBuf,
        /// Snapshot imutável da B+ Tree no instante do comando de salvar.
        snapshot: BufferSnapshot,
        /// Revisão monotônica do documento correspondente a `snapshot`.
        rev: u64,
    },
    /// Solicita ao host vigiar o **diretório pai** do arquivo via `notify` com
    /// *debounce* (Invariante 6 da Fase 2 — resiliente a *atomic saves* via rename).
    WatchParentDir {
        /// Documento monitorado.
        doc_id: DocumentId,
        /// Diretório pai a ser registrado no watcher.
        parent_dir: PathBuf,
        /// Nome do arquivo dentro de `parent_dir` usado para filtrar eventos.
        file_name: CompactString,
    },
    /// Dispara uma busca streaming cancelável em background sobre um [`BufferSnapshot`].
    StartSearch {
        /// Geração monotônica desta busca.
        generation: u64,
        /// Documento pesquisado.
        doc_id: DocumentId,
        /// Snapshot imutável $O(1)$ (`Arc` CoW).
        snapshot: BufferSnapshot,
        /// Padrão literal ou expressão regular.
        pattern: String,
        /// Sensibilidade a maiúsculas/minúsculas.
        case_sensitive: bool,
        /// Modo expressão regular.
        use_regex: bool,
        /// Teto máximo de ocorrências materializadas em `Vec<MatchSpan>`.
        max_matches: usize,
    },
    /// Cancela qualquer busca em andamento em background.
    CancelSearch {
        /// Nova geração mínima válida (qualquer execução anterior é descartada).
        generation: u64,
    },
    /// Dispara `Replace All` em background (caminho atômico `ChangeSet` ou fallback
    /// streaming em arquivo temporário + reabertura Tier 2).
    StartReplaceAll {
        /// Geração da operação.
        generation: u64,
        /// Documento alvo.
        doc_id: DocumentId,
        /// Revisão do documento no momento do disparo.
        doc_rev: u64,
        /// Snapshot imutável $O(1)$ (`Arc` CoW).
        snapshot: BufferSnapshot,
        /// Padrão literal ou regex.
        pattern: String,
        /// Texto/template de substituição.
        replacement: String,
        /// Sensibilidade a maiúsculas/minúsculas.
        case_sensitive: bool,
        /// Modo expressão regular.
        use_regex: bool,
        /// Orçamento máximo de materialização em RAM em bytes antes de recorrer a streaming em disco.
        ram_budget_bytes: usize,
    },
    /// Solicita filtragem fuzzy em 2 estágios (`frizbee`) para `CommandPalette` ou `QuickOpen`.
    FilterPicker {
        /// Geração monotônica da consulta.
        generation: u64,
        /// Modalidade do picker.
        kind: PickerKind,
        /// Consulta digitada pelo usuário.
        query: String,
        /// Quantidade máxima de itens visíveis que precisam de `MatchIndices`.
        max_visible: usize,
    },
    /// Solicita ao worker `koda-syntax` atualizar (ou inicializar) a CST incremental
    /// de `doc_id` para a revisão `rev`, respeitando os limites `max_bytes` / `max_line_bytes`.
    UpdateSyntax {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Caminho do arquivo para descoberta de gramática.
        path: PathBuf,
        /// Revisão monotônica associada a `snapshot`.
        rev: u64,
        /// Snapshot imutável `O(1)` (`Arc` CoW).
        snapshot: BufferSnapshot,
        /// Eventos incrementais produzidos desde a revisão anterior (`tree.edit`).
        edits: Vec<TextEditEvent>,
        /// Quando `true`, descarta qualquer CST anterior e executa parse completo.
        full_reparse: bool,
        /// Limite máximo de bytes do documento para admitir Tree-sitter (Camada 1).
        max_bytes: usize,
        /// Limite máximo da maior linha lógica para admitir Tree-sitter (Camada 1).
        max_line_bytes: usize,
    },
    /// Notifica o host que `doc_id` foi fechado e sua CST pode ser descartada no worker (**Camada 6**).
    CloseSyntax {
        /// Documento removido da sessão.
        doc_id: DocumentId,
    },
    /// Solicita ao subsistema LSP iniciar (sob demanda) e abrir `doc_id` com `textDocument/didOpen`.
    LspOpen {
        /// Documento aberto.
        doc_id: DocumentId,
        /// Caminho absoluto/local do arquivo em disco.
        path: PathBuf,
        /// Identificador canônico de linguagem LSP (ex.: `"rust"`).
        language_id: CompactString,
        /// Versão inicial `lsp_version` do documento.
        lsp_version: i32,
        /// Snapshot CoW $O(1)$ (`Arc`) do conteúdo inicial.
        snapshot: BufferSnapshot,
    },
    /// Envia alterações incrementais (em ordem decrescente de offset) ou integrais via `textDocument/didChange`.
    LspDidChange {
        /// Documento alterado.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
        /// Nova versão monotônica `lsp_version` após a mutação.
        lsp_version: i32,
        /// Alterações ordenadas em ordem decrescente de offset (ou `range: None` em fallback integral).
        changes: Vec<LspContentChange>,
        /// Snapshot CoW $O(1)$ (`Arc`) pós-edição (permite fallback `Full` se o servidor exigir).
        snapshot: BufferSnapshot,
    },
    /// Notifica o servidor LSP que `doc_id` foi salvo em disco (`textDocument/didSave`).
    LspDidSave {
        /// Documento salvo.
        doc_id: DocumentId,
        /// Caminho do arquivo salvo.
        path: PathBuf,
    },
    /// Fecha o documento no servidor LSP (`textDocument/didClose`) — emitido ao fechar aba
    /// ou imediatamente quando uma edição ultrapassa `max_lsp_bytes` / `max_lsp_line_bytes`.
    LspClose {
        /// Documento fechado ou bloqueado pelo portão Tier 2.
        doc_id: DocumentId,
        /// Caminho do arquivo.
        path: PathBuf,
    },
    /// Dispara uma requisição LSP interativa após a barreira causal (*flush-before-request*).
    LspRequest {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Caminho do arquivo.
        path: PathBuf,
        /// Versão `lsp_version` causalmente sincronizada com os `didChange` anteriores.
        lsp_version: i32,
        /// Geração monotônica para validação `(doc_id, lsp_version, generation)` e cancelamento.
        generation: u64,
        /// Categoria da requisição interativa (`Hover`, `Completion`, `Definition`, `CodeAction`, etc.).
        kind: LspRequestKind,
        /// Carga tipada da requisição (sem acoplamento a `serde_json`).
        payload: LspRequestPayload,
    },
    /// Solicita cancelamento cooperativo (`$/cancelRequest`) de uma requisição interativa invalidada.
    LspCancel {
        /// Documento associado.
        doc_id: DocumentId,
        /// Categoria da requisição cancelada.
        kind: LspRequestKind,
        /// Geração da requisição a cancelar.
        generation: u64,
    },
    /// **Estágio 1 do `WorkspaceEdit` transacional:** prepara arquivos fechados em
    /// arquivos temporários irmãos (aplicando substituições do fim para o início) e
    /// valida pré-condições de `CreateFile` / `RenameFile` / `DeleteFile` no worker OS.
    PrepareWorkspaceEdit {
        /// Identificador único da transação de `WorkspaceEdit`.
        tx_id: u64,
        /// Codificação de coluna usada nas faixas de `closed_edits`.
        encoding: LspPositionEncoding,
        /// Edições em arquivos atualmente fechados no workspace.
        closed_edits: Vec<LspTextDocumentEdit>,
        /// Operações estruturais (`CreateFile`, `RenameFile`, `DeleteFile`).
        resource_ops: Vec<LspResourceOp>,
    },
    /// **Estágio 2 do `WorkspaceEdit` transacional:** promove atomicamente todos os
    /// arquivos temporários irmãos via `rename` e executa as operações estruturais
    /// após o `koda-core` ter comitado os `ChangeSet`s nos buffers abertos.
    CommitWorkspaceEdit {
        /// Identificador da transação previamente preparada.
        tx_id: u64,
    },
    /// Aborta uma transação preparada removendo todos os arquivos temporários irmãos.
    AbortWorkspaceEdit {
        /// Identificador da transação a descartar.
        tx_id: u64,
    },
    /// Solicita ao host aprovar explicitamente o workspace atual (`:workspace-trust`),
    /// computando e pinando o digest SHA-256 de `.koda/` fora do repositório.
    TrustWorkspace,
    /// Solicita ao host revogar a confiança do workspace atual (`:workspace-untrust`),
    /// removendo o registro pinado e retornando a `TrustState::Restricted`.
    UntrustWorkspace,
    /// Solicita ao host formatar o documento (ou faixa selecionada) fora da thread
    /// principal via formatter CLI ou servidor LSP (passando pelo diff em dois estágios).
    FormatBuffer {
        /// Documento alvo da formatação.
        doc_id: DocumentId,
        /// Revisão monotônica esperada do documento no instante da captura do snapshot.
        expected_rev: u64,
        /// Caminho em disco associado ao documento, se existir.
        path: Option<PathBuf>,
        /// Identificador canônico de linguagem resolvido para escolha do formatter.
        language_id: Option<CompactString>,
        /// Snapshot imutável `O(1)` (`Arc` CoW) do documento no instante do disparo.
        snapshot: BufferSnapshot,
        /// Faixa opcional em bytes UTF-8 para `FormatRange` (`None` = documento inteiro).
        range: Option<Range<usize>>,
        /// Origem do disparo (`Manual` ou `OnSave`).
        trigger: FormatTrigger,
        /// Quando `true` (`:format-force`), indica que o usuário autorizou contornar o portão `O(1)`.
        force: bool,
        /// Limite de bytes configurado (`max_format_bytes`) para dimensionar o teto de `stdout` (`2x`).
        max_format_bytes: usize,
        /// Timeout rígido em milissegundos (`3000 ms` manual / `1000 ms` on-save).
        timeout_ms: u64,
        /// Largura de tabulação configurada (`FormattingOptions.tabSize`).
        tab_size: u8,
        /// Preferência por espaços (`FormattingOptions.insertSpaces`).
        insert_spaces: bool,
    },
    /// Cancela imediatamente qualquer formatação em andamento para `doc_id` (ex.: edição
    /// concorrente alterou `expected_rev` ou o documento foi fechado), matando o grupo de processos.
    CancelFormat {
        /// Documento cuja formatação em andamento deve ser abortada.
        doc_id: DocumentId,
    },
    /// Solicita ao worker de plugins (`koda-plugin-worker`) executar um comando de
    /// plugin sandboxed fora da thread principal sobre o `BufferSnapshot` CoW `O(1)`.
    InvokePluginCommand {
        /// Identificador textual da extensão dona do comando (ex.: `"my_ext"`).
        plugin_id: CompactString,
        /// Identificador canônico do comando a executar.
        command_id: CompactString,
        /// Documento alvo ativo no instante do disparo.
        doc_id: DocumentId,
        /// Revisão monotônica esperada do documento no instante da captura do snapshot.
        expected_rev: u64,
        /// Caminho em disco associado ao documento, se existir.
        path: Option<PathBuf>,
        /// Snapshot imutável `O(1)` (`Arc` CoW) do buffer.
        snapshot: BufferSnapshot,
        /// Seleções ativas da view focada como pares `(anchor, head)` em bytes UTF-8.
        selections: Vec<(usize, usize)>,
    },
    /// Solicita ao worker `koda-git` calcular (ou atualizar) o [`crate::GitHunkIndex`]
    /// de `doc_id` para a revisão `rev`, respeitando o portão `O(1)` de `TextSummary`.
    GitRefreshDocument {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Caminho absoluto/local do arquivo em disco.
        path: PathBuf,
        /// Revisão monotônica associada a `snapshot`.
        rev: u64,
        /// Snapshot imutável `O(1)` (`Arc` CoW).
        snapshot: BufferSnapshot,
        /// Limite máximo de bytes do documento/blob base (`max_git_diff_bytes`).
        max_bytes: usize,
        /// Limite máximo de bytes na maior linha lógica (`max_git_diff_line_bytes`).
        max_line_bytes: usize,
        /// Quando `true`, recarrega o blob base `:0:<path>` antes de recalcular o diff.
        force_reload_base: bool,
    },
    /// Notifica o worker `koda-git` que `doc_id` foi fechado (libera cache de blob base e blame LRU).
    GitCloseDocument {
        /// Documento fechado.
        doc_id: DocumentId,
    },
    /// Solicita *inline blame* sob demanda para `line_0based` no worker `koda-git`.
    GitRequestBlame {
        /// Documento alvo.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
        /// Revisão monotônica associada a `snapshot`.
        rev: u64,
        /// Snapshot imutável `O(1)` (`Arc` CoW).
        snapshot: BufferSnapshot,
        /// Linha lógica 0-based consultada.
        line_0based: u32,
    },
    /// Solicita atualização *single-flight* do status Git do workspace (`git status --porcelain=v2 -z`).
    GitRefreshWorkspaceStatus,
    /// Operação do painel Git (status, stage, commit, branches, diff, histórico).
    Scm(crate::scm::ScmRequest),
    /// Lista as extensões instaladas.
    ListExtensions {
        /// Também recarrega o que elas fornecem (temas, linguagens, formatters).
        reload: bool,
    },
    /// Copia uma extensão de uma pasta local para as extensões do usuário.
    InstallExtension {
        /// Pasta com `plugin.toml`.
        folder: PathBuf,
    },
    /// Solicita ao worker OS (`koda-filetree-worker`) ler apenas os filhos imediatos de `path`
    /// classificando ignorados via `IncrementalIgnore` e verificando ciclos `(dev, ino)`.
    FileTreeReadDir {
        /// Nó diretório alvo na arena `FileTreeState`.
        node_id: u32,
        /// Caminho absoluto do diretório em disco.
        path: PathBuf,
        /// Cadeia de identidades `(dev, ino)` ancestrais para detecção de loops de symlink.
        ancestor_file_ids: Vec<(u64, u64)>,
        /// Geração monotônica para descartar resultados obsoletos.
        generation: u64,
    },
    /// Registra `path` como diretório expandido no watcher adaptativo (`notify 9.0.0`).
    /// No Linux adiciona `RecursiveMode::NonRecursive`; em Windows/macOS registra no filtro `O(1)`.
    FileTreeWatchDir {
        /// Caminho do diretório expandido.
        path: PathBuf,
    },
    /// Remove `path` do conjunto de diretórios expandidos no watcher adaptativo (`notify 9.0.0`).
    /// No Linux dispara `watcher.unwatch(path)` imediatamente evitando estourar `inotify`.
    FileTreeUnwatchDir {
        /// Caminho do diretório recolhido.
        path: PathBuf,
    },
    /// Cria um novo arquivo no worker OS usando `OpenOptions::create_new(true)` (bloqueia `.git/**`).
    FileTreeCreateFile {
        /// Caminho absoluto do novo arquivo.
        path: PathBuf,
    },
    /// Cria um novo diretório no worker OS (bloqueia `.git/**`).
    FileTreeCreateDir {
        /// Caminho absoluto do novo diretório.
        path: PathBuf,
    },
    /// Renomeia um arquivo ou pasta no worker OS (bloqueia `.git/**` e sobrescrita).
    FileTreeRename {
        /// Caminho atual.
        from: PathBuf,
        /// Novo caminho de destino.
        to: PathBuf,
    },
    /// Exclui um arquivo ou pasta no worker OS (`trash::delete` por padrão; `fs::remove_*`
    /// apenas quando `permanent == true` após dupla confirmação explícita; bloqueia `.git/**`).
    FileTreeDelete {
        /// Caminho alvo.
        path: PathBuf,
        /// `false` = Lixeira do SO (`trash 5.2`); `true` = exclusão permanente.
        permanent: bool,
    },
    /// Solicita ao `TermHub` iniciar uma nova sessão de terminal integrado com PTY nativo.
    TermSpawn {
        /// Identificador da sessão no `EditorCore`.
        term_id: TermId,
        /// Colunas iniciais.
        cols: u16,
        /// Linhas iniciais.
        rows: u16,
        /// Diretório inicial opcional.
        cwd: Option<PathBuf>,
        /// Shell opcional configurado em `[terminal].shell`.
        shell: Option<CompactString>,
        /// Teto rígido de scrollback em bytes (`8 MiB` padrão).
        max_scrollback_bytes: usize,
    },
    /// Encaminha bytes crus (teclas, paste, respostas mouse SGR) ao PTY de `term_id`.
    TermInput {
        /// Terminal alvo.
        term_id: TermId,
        /// Bytes UTF-8/VT para escrita no PTY.
        bytes: Vec<u8>,
    },
    /// Atualiza as dimensões do PTY e do emulador para `(cols, rows)`.
    TermResize {
        /// Terminal alvo.
        term_id: TermId,
        /// Nova largura em colunas.
        cols: u16,
        /// Nova altura em linhas.
        rows: u16,
    },
    /// Atualiza o deslocamento de scrollback do snapshot gerado pelo `TermHub`.
    TermScroll {
        /// Terminal alvo.
        term_id: TermId,
        /// Deslocamento em linhas acima do fundo (`0` = ao vivo).
        scrollback_offset: usize,
    },
    /// Encerra a sessão PTY associada a `term_id` (limpando threads e processos filhos).
    TermClose {
        /// Terminal encerrado.
        term_id: TermId,
    },
    /// Abre um link externo validado na allowlist (`http`, `https`, `mailto`).
    OpenExternalUrl {
        /// URI validada.
        url: String,
    },
    /// Abre um arquivo do disco e posiciona o cursor em `(line_1based, col_1based)`.
    OpenFileAt {
        /// Caminho do arquivo.
        path: PathBuf,
        /// Linha 1-based.
        line: u32,
        /// Coluna 1-based opcional.
        col: Option<u32>,
    },
    /// Sincroniza a raiz do `SidebarDock` com o CWD atualizado via `OSC 7` / `OSC 9;9`.
    SyncExplorerCwd {
        /// Novo diretório de trabalho validado.
        path: PathBuf,
        /// Indica se o `SidebarDock` deve permanecer/ficar visível.
        open_sidebar: bool,
    },
    /// Encerra watchers, estado Git/SCM, índice de arquivos, servidores LSP e confiança
    /// associados ao workspace fechado (`File > Close Folder`).
    CloseWorkspace,
    /// Solicita ao worker de spill transbordar payloads frios de uma revisão do
    /// `History` para o `BackingStore` AEAD em frames de 64 KiB.
    SpillHistoryRevision {
        /// Documento dono da revisão.
        doc_id: DocumentId,
        /// Identificador da revisão no `History`.
        rev_id: RevisionId,
        /// Época monotônica para descartar resultados após coalescência concorrente.
        spill_epoch: u64,
        /// Transformação direta a transbordar.
        changes: ChangeSet,
        /// Transformação inversa a transbordar.
        inverse: ChangeSet,
    },
    /// Solicita ao worker de spill promover um buffer `[untitled] > 64 MiB` para
    /// arquivo temporário Tier 2 cifrado no `BackingStore`.
    PromoteUntitledBuffer {
        /// Documento `[untitled]` a promover.
        doc_id: DocumentId,
        /// Revisão monotônica no instante da captura do snapshot.
        doc_rev: u64,
        /// Snapshot CoW `O(1)` do conteúdo a gravar.
        snapshot: BufferSnapshot,
    },
    /// Atualiza a política opt-in do Crash-Recovery WAL no worker dedicado.
    WalConfigure {
        /// Política configurada (`Off` | `Keychain` | `Local0600`).
        mode: RecoveryMode,
        /// Intervalo de coalescência em lote em milissegundos (`500..=10_000`).
        flush_interval_ms: u64,
    },
    /// Enfileira um `ChangeSet` aplicado ao documento para flush coalescido em lote no WAL.
    WalAppend {
        /// Documento editado.
        doc_id: DocumentId,
        /// Caminho do arquivo base em disco (ou `None` para `[untitled]`).
        path: Option<PathBuf>,
        /// UUID persistente quando `[untitled]` e `recovery.mode != "off"`.
        wal_uuid: Option<[u8; 16]>,
        /// Transação aplicada a gravar no log append-only.
        changeset: ChangeSet,
    },
    /// Reseta/trunca o WAL de `doc_id` após salvamento atômico limpo em disco.
    WalDocumentSaved {
        /// Documento salvo.
        doc_id: DocumentId,
        /// Novo caminho salvo em disco (base para o próximo `FileIntegrityAnchor`).
        path: PathBuf,
    },
    /// Remove o WAL efêmero de `doc_id` após fechamento limpo do documento.
    WalDocumentClosed {
        /// Documento fechado sem crash.
        doc_id: DocumentId,
    },
    /// Solicita listar entradas imediatas de um diretório para o [`crate::PathPickerState`].
    ListDirectoryForPicker {
        /// Identificador monotônico da requisição.
        req_id: u64,
        /// Diretório a listar.
        dir: PathBuf,
        /// Indica se entradas ocultas devem ser incluídas no resultado.
        show_hidden: bool,
    },
    /// Solicita ao host verificar e recuperar eventual WAL pendente ao abrir `path`.
    WalRecoverDocument {
        /// Documento recém-aberto.
        doc_id: DocumentId,
        /// Caminho do arquivo em disco.
        path: PathBuf,
    },
    /// Recupera um rascunho `[untitled]` via UUID persistido em `KODASESS v1`.
    WalRecoverUntitled {
        /// Documento `[untitled]` recém-criado para receber o buffer recuperado.
        doc_id: DocumentId,
        /// Identificador determinístico do WAL em disco.
        wal_uuid: [u8; 16],
    },
    /// Carrega `sessions/<blake3_16hex>.ksess` adquirindo sidecar `.lock` não bloqueante.
    LoadSession {
        /// Diretório raiz do workspace cuja sessão será carregada.
        workspace_root: PathBuf,
    },
    /// Persiste instantâneo `KODASESS v1` de forma atômica caso seja `session_writer`.
    SaveSession {
        /// Diretório raiz do workspace associado.
        workspace_root: PathBuf,
        /// Estado serializável (layout BSP, abas, scroll, seleções, dobras, histórico opcional).
        snapshot: crate::session_types::SessionSnapshotData,
        /// Permite gravar `0x0003 (FIND_HIST)` apenas quando `session.persist_search_history == true`.
        persist_search_history: bool,
    },
    /// Registra/promove `workspace_root` em `recent_workspaces.toml` sob `recent.lock`.
    RecordRecentWorkspace {
        /// Diretório raiz do workspace aberto.
        workspace_root: PathBuf,
        /// Teto configurável de entradas mantidas no histórico recente.
        max_entries: usize,
    },
    /// Carrega a lista ordenada de projetos recentes para `PickerKind::RecentWorkspaces`.
    LoadRecentWorkspaces {
        /// Geração monotônica do picker aberto.
        generation: u64,
        /// Teto configurável de entradas retornadas.
        max_entries: usize,
    },
    /// Remove entradas inexistentes de `recent_workspaces.toml` estritamente em background.
    PruneRecentWorkspaces {
        /// Teto configurável de entradas mantidas após poda.
        max_entries: usize,
    },
    /// Inicia busca paralela híbrida (buffers vivos + disco sequencial sem `mmap`) em background.
    StartWorkspaceSearch(Box<WorkspaceSearchRequest>),
    /// Cancela cooperativamente uma busca global em andamento pela sua geração.
    CancelWorkspaceSearch {
        /// Geração da busca encerrada ou substituída.
        search_gen: u64,
    },
    /// Executa transação atômica de substituição global (`open_docs` + disco validado por fingerprint).
    ApplyWorkspaceReplace(Box<WorkspaceReplaceRequest>),
    /// Verifica modificações externas em disco (ex.: ao focar a janela ou receber `Flag::Rescan`).
    CheckExternalModifications(Vec<ExternalCheckTarget>),
    /// Solicita recarga explícita do disco após escolha `Reload from Disk` no banner de conflito.
    ReloadDocumentFromDisk {
        /// Documento a recarregar.
        doc_id: DocumentId,
        /// Caminho em disco associado.
        path: PathBuf,
        /// Snapshot atual quando elegível para diff reversível Tier 1 (`<= 4 MiB`).
        snapshot: Option<BufferSnapshot>,
    },
    /// Solicita geração de diff unificado `imara-diff` para exibição em aba somente-leitura (`View Diff`).
    ComputeExternalDiff {
        /// Documento em conflito.
        doc_id: DocumentId,
        /// Caminho em disco associado.
        path: PathBuf,
        /// Snapshot `O(1)` local atual para comparação com o arquivo em disco.
        local_snapshot: BufferSnapshot,
    },
    /// Solicita persistência assíncrona (debounced + patch cirúrgico atômico) de uma preferência em `config.toml`.
    PersistConfigUpdate(ConfigSettingPatch),
}

/// Efeito colateral emitido pelo núcleo headless exclusivamente para o frontend
/// de UI (`UiHost`: clipboard, IME, timers de event loop, diálogos/config).
#[derive(Debug, Clone)]
pub enum HostEffect {
    /// Solicita ao host exibir um diálogo nativo não bloqueante (`OpenFile`, `OpenFolder`, `SaveAs`).
    ShowFileDialog(FileDialogRequest),
    /// Autoriza e solicita o encerramento limpo do processo/loop de eventos com `exit_code`.
    ExitApp {
        /// Código de saída esperado pelo processo (`0` em fechamento limpo).
        exit_code: i32,
    },
    /// Atualiza a área de transferência do sistema com carga útil em duas camadas
    /// (inline `<= 4 KiB` ou [`ClipboardPayload::SnapshotSlice`] zero-copy).
    SetClipboard(ClipboardPayload),
    /// Solicita ao host o conteúdo atual da área de transferência (entregue via
    /// [`crate::InputEvent::ClipboardPaste`]).
    RequestClipboardPaste,
    /// Atualiza o retângulo âncora do IME no sistema operacional para posicionar
    /// a janela de candidatos junto ao cursor primário.
    UpdateImeArea(Rect),
    /// Ativa ou desativa o timer periódico de auto-scroll durante arraste de seleção
    /// fora da viewport (`ControlFlow::WaitUntil` enquanto `active == true`,
    /// retornando imediatamente a `ControlFlow::Wait` quando `active == false`).
    ScheduleAutoScroll {
        /// `true` para agendar ticks de auto-scroll; `false` para cancelar imediatamente.
        active: bool,
        /// Intervalo alvo em milissegundos entre ticks (ex.: `16`).
        interval_ms: u32,
    },
    /// Solicita ao host abrir (criando se não existir) o arquivo `config.toml` em uma aba.
    OpenConfigFile,
    /// Notifica o host que uma nova `Arc<EditorConfig>` foi aplicada no núcleo.
    ConfigApplied(Arc<EditorConfig>),
    /// Ativa ou desativa o timer curto de coalescência para descarga de `didChange` pendentes.
    ScheduleLspFlush {
        /// `true` para agendar `InputEvent::LspFlushTick`; `false` para cancelar.
        active: bool,
        /// Atraso alvo em milissegundos (ex.: `50`).
        delay_ms: u32,
    },
    /// Ativa ou desativa o timer curto de *debounce* (~200 ms) para recálculo de gutter diffs Git.
    ScheduleGitDiffDebounce {
        /// `true` para agendar `InputEvent::GitDiffDebounceTick`; `false` para cancelar.
        active: bool,
        /// Atraso alvo em milissegundos (padrão `200`).
        delay_ms: u32,
    },
    /// Ativa ou desativa o timer curto de *debounce* (`80–120 ms`) para busca global no workspace.
    ScheduleWorkspaceSearchDebounce {
        /// `true` para agendar `InputEvent::WorkspaceSearchDebounceTick`; `false` para cancelar.
        active: bool,
        /// Atraso alvo em milissegundos (padrão `100`).
        delay_ms: u64,
    },
}

/// Intenção de efeito colateral produzida pelo núcleo headless para o host/runtime.
#[derive(Debug, Clone)]
pub enum CoreEffect {
    /// Efeito destinado aos workers OS compartilhados (`koda_runtime::SessionDriver`).
    Runtime(RuntimeEffect),
    /// Efeito destinado exclusivamente ao adaptador de frontend (`UiHost`).
    Host(HostEffect),
}

impl From<RuntimeEffect> for CoreEffect {
    #[inline]
    fn from(effect: RuntimeEffect) -> Self {
        Self::Runtime(effect)
    }
}

impl From<HostEffect> for CoreEffect {
    #[inline]
    fn from(effect: HostEffect) -> Self {
        Self::Host(effect)
    }
}
