//! `koda-core` — Orquestrador headless, síncrono e 100% testável do `koda-edit`.
//!
//! Construído exclusivamente sobre `koda-text`, coordena documentos, views
//! multi-cursor, árvore espacial BSP de painéis, comandos zero-allocation,
//! resolução de atalhos em [`KeyTrie`] (com *chords*, nós *sticky*, `Unbind` e
//! fallback textual), temas semânticos, efeitos declarativos ([`CoreEffect`]) e
//! projeção de quadros ([`RenderFrame`]) em `O(log N + W_viewport)` — sem
//! qualquer dependência de janela, GPU, tipografia, TUI ou runtime async.
//!
//! Consulte `AGENTS.md` e `docs/architecture/ADR-002-core-and-gpu-render.md`
//! para os invariantes arquiteturais obrigatórios da Fase 2.

#![forbid(unsafe_code)]

pub mod action;
pub mod arena;
pub mod document;
pub mod editor;
pub mod effect;
pub mod input;
pub mod keymap;
pub mod render_frame;
pub mod theme;
pub mod view;
pub mod workspace;

pub use action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey, PhysicalCode};
pub use arena::{Arena, ArenaKey, DocumentId, PaneId, ViewId};
pub use document::{Document, LineEnding, Tier2IndexingState};
pub use editor::{EditorConfig, EditorCore};
pub use effect::CoreEffect;
pub use input::{ImeEvent, InputEvent};
pub use keymap::{
    BindingTarget, ContextFlags, ContextMatcher, EditorMode, FocusTarget, KeyContext,
    KeyResolution, KeyResolver, KeyTrie, KeyTrieEntry,
};
pub use render_frame::{
    CursorVisual, ImePreeditVisual, PaneRenderFrame, Rect, RenderFrame, RenderRow, RenderSpan,
    SelectionRect, StatusBarFrame,
};
pub use theme::{Rgba8, Style, StyleAttrs, Theme, ThemeRole};
pub use view::{ImePreedit, View};
pub use workspace::{PaneLayout, PaneNode, SplitAxis, Workspace};
