//! Efeitos colaterais declarativos ([`CoreEffect`]) emitidos por [`crate::EditorCore`].
//!
//! Mantém o núcleo `koda-core` 100% determinístico e testável sem disco real,
//! sistema de janelas ou área de transferência: o host (`koda-app` ou suíte de
//! testes) executa os efeitos retornados por [`crate::EditorCore::dispatch`].

use std::path::PathBuf;

use compact_str::CompactString;
use koda_text::BufferSnapshot;

use crate::arena::DocumentId;
use crate::render_frame::Rect;

/// Intenção de efeito colateral produzida pelo núcleo headless para o host.
#[derive(Debug, Clone)]
pub enum CoreEffect {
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
    /// Solicita ao host um caminho de destino quando `Action::Save` é disparado
    /// em um documento sem caminho associado (`path == None`).
    RequestSavePath {
        /// Documento que aguarda caminho para salvamento.
        doc_id: DocumentId,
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
    /// Atualiza o conteúdo textual da área de transferência do sistema.
    SetClipboard(String),
    /// Solicita ao host o conteúdo atual da área de transferência (entregue via
    /// [`crate::InputEvent::ClipboardPaste`]).
    RequestClipboardPaste,
    /// Atualiza o retângulo âncora do IME no sistema operacional para posicionar
    /// a janela de candidatos junto ao cursor primário.
    UpdateImeArea(Rect),
}
