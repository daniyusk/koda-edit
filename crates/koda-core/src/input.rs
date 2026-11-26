//! Eventos de entrada normalizados ([`InputEvent`] e [`ImeEvent`]) consumidos
//! por [`crate::EditorCore::dispatch`].
//!
//! Abstrai completamente `winit` e qualquer outro frontend (TUI/CLI/testes),
//! mantendo o núcleo 100% determinístico e independente de janela.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_text::TextBuffer;

use crate::action::{Action, KeyStroke, Modifiers};
use crate::arena::DocumentId;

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
        dy: f32,
        /// Se `true`, `dx`/`dy` estão em pixels; se `false`, em linhas.
        in_pixels: bool,
    },
    /// Clique primário em coordenadas de viewport `(x, y)` em pixels.
    PointerDown {
        /// Coordenada horizontal em pixels.
        x: f32,
        /// Coordenada vertical em pixels.
        y: f32,
        /// Modificadores ativos durante o clique (ex.: `SHIFT` estende seleção, `ALT` adiciona cursor).
        mods: Modifiers,
    },
    /// Arraste com botão primário pressionado em coordenadas `(x, y)` em pixels,
    /// estendendo a seleção primária sem quebrar o ponto âncora inicial.
    PointerDrag {
        /// Coordenada horizontal em pixels.
        x: f32,
        /// Coordenada vertical em pixels.
        y: f32,
    },
    /// Texto entregue pelo host em resposta a [`crate::CoreEffect::RequestClipboardPaste`].
    ClipboardPaste(String),
    /// Confirmação do host de que [`crate::CoreEffect::SaveSnapshot`] concluiu com sucesso.
    SaveCompleted {
        /// Documento salvo.
        doc_id: DocumentId,
        /// Revisão que foi persistida em disco.
        rev: u64,
    },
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
    /// Redimensionamento do viewport da janela em pixels.
    Resize {
        /// Nova largura em pixels.
        width: f32,
        /// Nova altura em pixels.
        height: f32,
    },
}
