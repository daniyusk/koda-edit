//! Contratos compartilhados de busca e substituição global no workspace (`Pilar 3 / ADR-013`).
//!
//! Define [`FileFingerprint`] (`112 B` `#[repr(C)]`) e as mensagens de fronteira
//! entre `koda-core` e os workers assíncronos de `koda-runtime`, sem acoplamento
//! com crates de I/O, threads ou motores de regex.

use std::path::PathBuf;

use bitflags::bitflags;
use compact_str::CompactString;
use koda_text::{BufferSnapshot, ChangeSet};

use crate::arena::DocumentId;

/// Impressão digital estável e compacta (`112 B`) de um arquivo em disco (`ADR-013`).
///
/// Combina hash BLAKE3 dos primeiros e últimos `<= 64 KiB`, identificador de
/// arquivo no sistema de arquivos, comprimento e carimbo temporal com precisão
/// sub-segundo para detectar modificações externas antes de sobrescrever em disco.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFingerprint {
    /// BLAKE3 dos primeiros `<= 64 KiB` do arquivo.
    pub head_hash: [u8; 32],
    /// BLAKE3 dos últimos `<= 64 KiB` do arquivo.
    pub tail_hash: [u8; 32],
    /// `st_ino` em *little-endian* (POSIX) ou `FileId.Identifier` via `FileIdInfo` (Windows).
    pub ino_or_file_id: [u8; 16],
    /// Comprimento total em bytes.
    pub len: u64,
    /// Identificador de dispositivo (`st_dev` no POSIX, `VolumeSerialNumber` no Windows).
    pub dev: u64,
    /// Segundos de `mtime` desde `UNIX_EPOCH`.
    pub mtime_secs: i64,
    /// Nanosegundos fracionários de `mtime`.
    pub mtime_nanos: u32,
    /// Bits auxiliares de validade (`FP_FLAG_*`).
    pub flags: u32,
}

const _: () = assert!(core::mem::size_of::<FileFingerprint>() == 112);
const _: () = assert!(core::mem::align_of::<FileFingerprint>() == 8);

/// Bit que indica presença de hashes `head_hash`/`tail_hash` válidos em [`FileFingerprint`].
pub const FP_FLAG_HAS_HASHES: u32 = 1 << 0;
/// Bit que indica que o caminho original observado é um symlink.
pub const FP_FLAG_IS_SYMLINK: u32 = 1 << 1;

impl Default for FileFingerprint {
    #[inline]
    fn default() -> Self {
        Self {
            head_hash: [0; 32],
            tail_hash: [0; 32],
            ino_or_file_id: [0; 16],
            len: 0,
            dev: 0,
            mtime_secs: 0,
            mtime_nanos: 0,
            flags: 0,
        }
    }
}

bitflags! {
    /// Flags compactas por grupo de arquivo nos resultados de busca global.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct SearchFileFlags: u16 {
        /// Grupo expandido exibindo suas ocorrências individuais.
        const EXPANDED = 1 << 0;
        /// Resultado originado de buffer vivo aberto no editor.
        const OPEN_BUFFER = 1 << 1;
        /// Documento aberto possui alterações não salvas.
        const DIRTY_BUFFER = 1 << 2;
        /// Buffer `[untitled]` sem caminho em disco.
        const UNTITLED = 1 << 3;
        /// Terminação de linha predominante observada em disco é `\r\n`.
        const LINE_ENDING_CRLF = 1 << 4;
        /// Resultados truncados pelo limite máximo por arquivo ou global.
        const TRUNCATED = 1 << 5;
        /// Arquivo modificado externamente (conflito `stale` no Replace).
        const STALE = 1 << 6;
        /// Caminho no disco é um link simbólico.
        const SYMLINK = 1 << 7;
    }
}

bitflags! {
    /// Flags compactas por ocorrência individual nos resultados de busca global.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct SearchMatchFlags: u16 {
        /// Ocorrência marcada (`[x]`) para inclusão no `Replace All in Workspace`.
        const SELECTED = 1 << 0;
        /// Ocorrência já substituída com sucesso na última transação.
        const REPLACED = 1 << 1;
        /// Não pôde ser aplicada por alteração concorrente (revisão ou fingerprint `stale`).
        const STALE = 1 << 2;
    }
}

/// Snapshot leve (`O(1)` via `Arc`) de um documento vivo incluído no Estágio 1 da busca.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSearchBuffer {
    /// Identificador do documento aberto no [`crate::Workspace`].
    pub doc_id: DocumentId,
    /// Revisão monotônica do documento no instante em que a busca foi disparada.
    pub expected_rev: u64,
    /// Caminho persistido no disco (`None` para rascunhos `[untitled]`).
    pub path: Option<PathBuf>,
    /// Rótulo amigável de exibição quando `path` é `None` (`"[untitled]"`).
    pub display_name: CompactString,
    /// Indica se o documento possui alterações não salvas em memória.
    pub is_dirty: bool,
    /// Snapshot Copy-on-Write (`Arc`) do buffer textual vivo.
    pub snapshot: BufferSnapshot,
}

/// Parâmetros completos de uma execução de busca global no workspace.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceSearchRequest {
    /// Geração monotônica para cancelamento cooperativo instantâneo (`AtomicU64`).
    pub search_gen: u64,
    /// Diretório raiz do workspace (`None` busca apenas nos buffers vivos abertos).
    pub workspace_root: Option<PathBuf>,
    /// Texto ou expressão regular buscada.
    pub query: String,
    /// Diferencia maiúsculas de minúsculas quando `true`.
    pub case_sensitive: bool,
    /// Interpreta `query` como regex (`regex-automata`) quando `true`.
    pub use_regex: bool,
    /// Filtro glob *include* (padrões separados por `,`, vazio = todos).
    pub include_glob: String,
    /// Filtro glob *exclude* adicional ao `.gitignore` (padrões separados por `,`).
    pub exclude_glob: String,
    /// Tamanho máximo de arquivo em disco lido pelo worker (`4 MiB` padrão).
    pub max_file_bytes: usize,
    /// Limite total de ocorrências emitidas (`20_000` padrão, até `50_000`).
    pub max_matches: usize,
    /// Buffers vivos abertos capturados em `O(1)` no Estágio 1.
    pub live_buffers: Vec<LiveSearchBuffer>,
}

/// Ocorrência individual recebida em um lote do worker de busca.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchBatchMatch {
    /// Deslocamento inicial absoluto em bytes no documento/arquivo.
    pub byte_start: u64,
    /// Comprimento em bytes do casamento original.
    pub match_len: u32,
    /// Número 1-based da linha lógica.
    pub line_number: u32,
    /// Trecho de preview recortado para `<= 160 B` e alinhado a fronteiras UTF-8.
    pub preview: String,
    /// Início do casamento relativo ao início de `preview`.
    pub preview_match_start: u16,
    /// Comprimento visível do casamento dentro de `preview`.
    pub preview_match_len: u16,
}

/// Grupo de ocorrências de um único arquivo/buffer em um lote do worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFileBatch {
    /// Caminho UTF-8 completo (ou nome de exibição em buffers sem caminho).
    pub full_path: String,
    /// Comprimento do prefixo a ocultar na renderização relativa ao workspace.
    pub display_prefix_len: u16,
    /// Identificador do documento vivo (`None` para arquivos fechados em disco).
    pub doc_id: Option<DocumentId>,
    /// Revisão capturada no momento da busca (para documentos vivos).
    pub expected_rev: u64,
    /// Fingerprint capturado durante a busca (para revalidação pré-escrita em disco).
    pub fingerprint: Option<FileFingerprint>,
    /// Metadados iniciais do grupo (`EXPANDED`, `OPEN_BUFFER`, `DIRTY_BUFFER`, `SYMLINK`, `LINE_ENDING_CRLF`).
    pub flags: SearchFileFlags,
    /// Ocorrências pertencentes a este arquivo no lote.
    pub matches: Vec<SearchBatchMatch>,
}

/// Intervalo de byte selecionado em um alvo de substituição global.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceReplaceSpan {
    /// Índice na tabela `WorkspaceSearchState::matches` (para feedback granular).
    pub match_idx: u32,
    /// Início absoluto do casamento no arquivo/documento.
    pub byte_start: u64,
    /// Comprimento exato do casamento original em bytes.
    pub match_len: u32,
}

/// Alvo de substituição em documento vivo aberto no editor.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenDocReplaceTarget {
    /// Índice do grupo na tabela `WorkspaceSearchState::files`.
    pub file_idx: u32,
    /// Documento vivo alvo.
    pub doc_id: DocumentId,
    /// Revisão esperada no instante da busca (rejeita se editado desde então).
    pub expected_rev: u64,
    /// Snapshot CoW atual do documento no instante do disparo de replace.
    pub snapshot: BufferSnapshot,
    /// Ocorrências selecionadas dentro deste documento.
    pub spans: Vec<WorkspaceReplaceSpan>,
}

/// Alvo de substituição em arquivo fechado em disco.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskFileReplaceTarget {
    /// Índice do grupo na tabela `WorkspaceSearchState::files`.
    pub file_idx: u32,
    /// Caminho completo observado durante a busca.
    pub path: PathBuf,
    /// Fingerprint capturado durante a busca (aborta como `stale` se divergir).
    pub expected_fingerprint: FileFingerprint,
    /// Convenção CRLF observada durante a busca.
    pub prefer_crlf: bool,
    /// Ocorrências selecionadas neste arquivo.
    pub spans: Vec<WorkspaceReplaceSpan>,
}

/// Transação solicitada de `Replace All in Workspace`.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceReplaceRequest {
    /// Geração da operação de substituição.
    pub replace_gen: u64,
    /// Geração da busca que originou os alvos.
    pub search_gen: u64,
    /// Termo buscado original.
    pub query: String,
    /// Template/texto de substituição.
    pub replacement: String,
    /// Modo sensível a maiúsculas.
    pub case_sensitive: bool,
    /// Modo regex.
    pub use_regex: bool,
    /// Alvos abertos no editor (`ChangeSet` reversível em 1 passo por arquivo).
    pub open_docs: Vec<OpenDocReplaceTarget>,
    /// Alvos em disco revalidados via `FileFingerprint`.
    pub disk_files: Vec<DiskFileReplaceTarget>,
}

/// Alteração computada pelo worker para aplicação atômica via `apply_bulk_changeset` em documento vivo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenDocReplacePatch {
    /// Índice na tabela `WorkspaceSearchState::files`.
    pub file_idx: u32,
    /// Documento alvo.
    pub doc_id: DocumentId,
    /// Revisão esperada no núcleo antes da aplicação do `ChangeSet`.
    pub expected_rev: u64,
    /// `ChangeSet` único em ordem canônica reversível com 1 `Ctrl+Z`.
    pub changeset: ChangeSet,
    /// Quantidade de ocorrências efetivamente substituídas.
    pub replaced_count: usize,
}

/// Falha ou conflito reportado por arquivo durante `Replace All in Workspace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceReplaceIssue {
    /// Índice na tabela `WorkspaceSearchState::files`.
    pub file_idx: u32,
    /// `true` quando o arquivo foi pulado por modificação externa (`stale`).
    pub is_stale: bool,
    /// Mensagem resumida do motivo.
    pub reason: CompactString,
}

/// Relatório final entregue pelo worker após `ApplyWorkspaceReplace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceReplaceReport {
    /// Geração correspondente à requisição.
    pub replace_gen: u64,
    /// Geração da busca vinculada.
    pub search_gen: u64,
    /// Patches prontos para aplicação em documentos vivos abertos.
    pub open_patches: Vec<OpenDocReplacePatch>,
    /// Caminhos em disco gravados com sucesso (para invalidar/reconciliar).
    pub replaced_disk_paths: Vec<PathBuf>,
    /// Índices em `WorkspaceSearchState::files` dos arquivos gravados em disco.
    pub replaced_disk_file_indices: Vec<u32>,
    /// Quantidade de ocorrências gravadas em disco.
    pub disk_replaced_matches: usize,
    /// Arquivos pulados por conflito `stale` ou erro de E/S.
    pub issues: Vec<WorkspaceReplaceIssue>,
}
