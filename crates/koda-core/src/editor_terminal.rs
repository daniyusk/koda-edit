//! Orquestração de sessões de terminal integrado, `BottomDock`, `TerminalCopyMode`,
//! links `OSC 8` / `arquivo:linha[:coluna]` e projeção zero-alloc no [`EditorCore`].

use std::path::Path;

use compact_str::CompactString;
use koda_text::TextMeasurer;

use crate::action::{Action, CoreKey, KeyStroke, Modifiers, NamedKey};
use crate::arena::{ArenaKey, PaneId, TermId};
use crate::effect::CoreEffect;
use crate::hit_test::{DragState, HitTarget};
use crate::keymap::{FocusTarget, KeyResolution};
use crate::render_frame::{
    BottomDockFrame, Rect, TabBarFrame, TabItemVisual, TermPaneRenderFrame,
};
use crate::terminal::{
    TerminalCopyState, TerminalCursorShape, TerminalHoverLink, TerminalMouseMode,
    TerminalPromptMarkKind, TerminalSelection, TerminalSessionState, detect_file_line_at_col,
    encode_terminal_input_bytes,
};
use crate::theme::{Rgba8, ThemeRole};
use crate::workspace::SplitAxis;
use crate::{EditorCore, EditorMode};

/// Margem horizontal interna aplicada ao conteúdo de células do terminal em pixels (GUI).
const TERM_PAD_X_GUI: f32 = 6.0;
/// Margem vertical interna aplicada ao conteúdo de células do terminal em pixels (GUI).
const TERM_PAD_Y_GUI: f32 = 4.0;

impl EditorCore {
    /// Retira quaisquer efeitos de redimensionamento de terminal detectados durante
    /// a projeção do layout que ainda não foram despachados ao `TermHub`.
    pub fn drain_pending_terminal_resizes(&mut self, out: &mut Vec<CoreEffect>) {
        for (term_id, cols, rows) in self.pending_term_resizes.drain(..) {
            out.push(CoreEffect::TermResize {
                term_id,
                cols,
                rows,
            });
        }
    }

    /// Agenda o retorno assíncrono de `OpenFile`, ou salta imediatamente se `path` já estiver aberto.
    pub fn prepare_or_jump_open_file_at(
        &mut self,
        path: &Path,
        line: u32,
        col: Option<u32>,
        measurer: &dyn TextMeasurer,
    ) -> bool {
        let found_doc = self
            .workspace
            .documents()
            .iter()
            .find_map(|(id, doc)| (doc.path() == Some(path)).then_some(id));
        let Some(doc_id) = found_doc else {
            self.set_pending_open_at(path.to_path_buf(), line, col);
            return false;
        };
        let found_tab = self.workspace.panes().iter().find_map(|(pane_id, pane)| {
            pane.tabs.iter().enumerate().find_map(|(tab_idx, &item)| {
                let vid = item.view_id()?;
                self.workspace
                    .view(vid)
                    .is_some_and(|v| v.doc_id() == doc_id)
                    .then_some((pane_id, tab_idx, vid))
            })
        });
        let view_id = if let Some((pane_id, tab_idx, vid)) = found_tab {
            self.workspace.select_tab(pane_id, tab_idx);
            self.focus = FocusTarget::Editor;
            vid
        } else {
            self.set_pending_open_at(path.to_path_buf(), line, col);
            return false;
        };

        let row = line.saturating_sub(1);
        let lh = self.config.line_height_px;
        let offset = self.workspace.document(doc_id).map_or(koda_text::ByteOffset::ZERO, |doc| {
            let max_row = doc.buffer().line_count().saturating_sub(1);
            let clamped_row = row.min(max_row);
            let line_start = doc
                .buffer()
                .try_line_byte_range(clamped_row)
                .map_or(koda_text::ByteOffset::ZERO, |r| r.start);
            let col_offset = col.unwrap_or(1).saturating_sub(1) as usize;
            let candidate = koda_text::ByteOffset(line_start.0.saturating_add(col_offset));
            doc.buffer()
                .try_floor_char_boundary(candidate.min(koda_text::ByteOffset(doc.buffer().len())))
                .unwrap_or(line_start)
        });
        self.reveal_offset_in_document(doc_id, offset);
        if let Some(view) = self.workspace.view_mut(view_id) {
            view.selections = koda_text::SelectionSet::point(offset);
            view.preferred_x = None;
            view.ensure_primary_cursor_visible(lh, measurer);
        }
        true
    }

    /// Alterna a visibilidade/foco do painel inferior de terminal (`Ctrl+\``).
    pub(crate) fn toggle_terminal(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.bottom_dock.visible
            && let Some(active_tid) = self.bottom_dock.active_term_id()
            && matches!(
                self.focus,
                FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) if t == active_tid
            )
        {
            self.bottom_dock.visible = false;
            self.exit_terminal_copy_mode(active_tid, effects);
            self.focus = FocusTarget::Editor;
            return;
        }

        if self.bottom_dock.tabs.is_empty() {
            let (cols, rows) = self.estimate_dock_term_size(measurer);
            let term_id = self.spawn_terminal_session(cols, rows, effects);
            self.bottom_dock.tabs.push(term_id);
            self.bottom_dock.active_tab = 0;
        }

        self.apply_terminal_dock_height_default();
        self.bottom_dock.visible = true;
        self.active_overlay = None;
        self.picker_state = None;
        self.file_op_prompt = None;
        self.mode = EditorMode::Normal;
        if let Some(tid) = self.bottom_dock.active_term_id() {
            let in_copy = self
                .terminals
                .get(tid)
                .is_some_and(|s| s.copy_mode.is_some());
            self.focus = if in_copy {
                FocusTarget::TerminalCopyMode(tid)
            } else {
                FocusTarget::Terminal(tid)
            };
        }
    }

    /// Abre um novo terminal integrado dentro de um split BSP vertical ao lado do painel ativo.
    pub(crate) fn open_terminal_in_split(
        &mut self,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let (cols, rows) = self.estimate_dock_term_size(measurer);
        let term_id = self.spawn_terminal_session(cols, rows, effects);
        if self
            .workspace
            .split_active_pane_with_terminal(SplitAxis::Vertical, 0.5, term_id)
            .is_none()
        {
            self.bottom_dock.tabs.push(term_id);
            self.bottom_dock.active_tab = self.bottom_dock.tabs.len() - 1;
            self.apply_terminal_dock_height_default();
            self.bottom_dock.visible = true;
        }
        self.active_overlay = None;
        self.picker_state = None;
        self.mode = EditorMode::Normal;
        self.focus = FocusTarget::Terminal(term_id);
    }

    /// Fecha a aba/sessão do terminal `term_id`, emitindo `CoreEffect::TermClose` e restaurando foco.
    pub(crate) fn close_terminal(&mut self, term_id: TermId, effects: &mut Vec<CoreEffect>) {
        self.terminals.remove(term_id);
        if let Some(pos) = self.bottom_dock.tabs.iter().position(|&t| t == term_id) {
            self.bottom_dock.tabs.remove(pos);
            if self.bottom_dock.tabs.is_empty() {
                self.bottom_dock.active_tab = 0;
                self.bottom_dock.visible = false;
            } else if self.bottom_dock.active_tab >= self.bottom_dock.tabs.len() {
                self.bottom_dock.active_tab = self.bottom_dock.tabs.len() - 1;
            }
        }
        let _ = self.workspace.close_terminal_tab(term_id);
        self.pending_term_resizes.retain(|(id, _, _)| *id != term_id);
        if matches!(
            &self.hovered_term_link,
            Some(
                TerminalHoverLink::Osc8 { term_id: id, .. }
                    | TerminalHoverLink::FileLine { term_id: id, .. }
            ) if *id == term_id
        ) {
            self.hovered_term_link = None;
        }
        if matches!(
            self.drag_state,
            Some(DragState::TerminalSelection { term_id: id, .. }) if id == term_id
        ) {
            self.drag_state = None;
        }
        if matches!(
            self.focus,
            FocusTarget::Terminal(id) | FocusTarget::TerminalCopyMode(id) if id == term_id
        ) {
            self.focus = if self.bottom_dock.visible
                && let Some(next_tid) = self.bottom_dock.active_term_id()
            {
                FocusTarget::Terminal(next_tid)
            } else {
                FocusTarget::Editor
            };
        }
        effects.push(CoreEffect::TermClose { term_id });
    }

    fn apply_terminal_dock_height_default(&mut self) {
        if self.is_cell_mode() {
            let cells = (self.config.terminal.default_height_px / 18.0)
                .round()
                .clamp(4.0, 40.0);
            if self.bottom_dock.min_height_px >= 20.0 {
                self.bottom_dock.set_cell_unit_bounds(cells);
            }
        } else {
            self.bottom_dock.set_height_logical(self.config.terminal.default_height_px);
        }
    }

    fn estimate_dock_term_size(&self, measurer: &dyn TextMeasurer) -> (u16, u16) {
        let cell_mode = self.is_cell_mode();
        let (cell_w, cell_h) = self.terminal_cell_metrics(measurer);
        let pad_x = if cell_mode { 0.0 } else { TERM_PAD_X_GUI * 2.0 };
        let pad_y = if cell_mode { 0.0 } else { TERM_PAD_Y_GUI * 2.0 };
        let tab_h = if self.bottom_dock.tabs.is_empty() {
            self.config.tab_bar_height_px.max(if cell_mode { 1.0 } else { 24.0 })
        } else {
            self.config.tab_bar_height_px.max(0.0)
        };
        let dock_h = if cell_mode {
            (self.config.terminal.default_height_px / 18.0)
                .round()
                .clamp(4.0, 40.0)
        } else {
            self.config.terminal.default_height_px
        };
        let avail_w = (self.viewport_px.0 - pad_x).max(cell_w * 20.0);
        let avail_h = (dock_h - tab_h - pad_y).max(cell_h * 4.0);
        let cols = (avail_w / cell_w).floor().clamp(20.0, 400.0) as u16;
        let rows = (avail_h / cell_h).floor().clamp(4.0, 120.0) as u16;
        (cols, rows)
    }

    fn terminal_cell_metrics(&self, measurer: &dyn TextMeasurer) -> (f32, f32) {
        if self.is_cell_mode() {
            (1.0, 1.0)
        } else {
            (
                measurer.nominal_cell_width().max(4.0),
                self.config.line_height_px.max(10.0),
            )
        }
    }

    fn spawn_terminal_session(
        &mut self,
        cols: u16,
        rows: u16,
        effects: &mut Vec<CoreEffect>,
    ) -> TermId {
        let term_id = self
            .terminals
            .insert_with(|id| TerminalSessionState::new(id, cols, rows));
        let cwd = self.file_tree.root_path().map(Path::to_path_buf);
        effects.push(CoreEffect::TermSpawn {
            term_id,
            cols,
            rows,
            cwd,
            shell: self.config.terminal.shell.clone(),
            max_scrollback_bytes: self.config.terminal.scrollback_bytes,
        });
        term_id
    }

    /// Processa entrada de teclado enquanto `FocusTarget::Terminal(term_id)` está ativo.
    pub(crate) fn handle_key_in_terminal(
        &mut self,
        term_id: TermId,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.config.terminal.intercept_strokes.contains(&stroke) {
            let ctx = self.key_context();
            let resolved = self.key_resolver.resolve(stroke, text, ctx);
            if let KeyResolution::Action(action) = resolved {
                let prompt_empty = self
                    .terminals
                    .get(term_id)
                    .is_none_or(|s| s.snapshot.prompt_marks.is_empty());
                let skip_empty_prompt_jump =
                    matches!(action, Action::PrevPrompt | Action::NextPrompt) && prompt_empty;
                if !skip_empty_prompt_jump {
                    self.execute_action(action, measurer, effects);
                    return;
                }
            } else if let Some(action) = self.fallback_terminal_intercept_action(stroke, term_id) {
                self.execute_action(action, measurer, effects);
                return;
            }
        }

        let Some(sess) = self.terminals.get_mut(term_id) else {
            return;
        };
        if sess.snapshot.exited.is_some() && stroke.key == CoreKey::Named(NamedKey::Enter) {
            self.close_terminal(term_id, effects);
            return;
        }
        sess.mouse_selection = None;
        if sess.snapshot.scrollback_offset > 0 {
            sess.snapshot.scrollback_offset = 0;
            effects.push(CoreEffect::TermScroll {
                term_id,
                scrollback_offset: 0,
            });
        }
        let kitty_flags = sess.snapshot.kitty_flags;
        let app_cursor = sess.snapshot.application_cursor;
        let mut bytes = Vec::new();
        encode_terminal_input_bytes(stroke, text, kitty_flags, app_cursor, &mut bytes);
        if !bytes.is_empty() {
            effects.push(CoreEffect::TermInput { term_id, bytes });
        }
    }

    fn fallback_terminal_intercept_action(
        &self,
        stroke: KeyStroke,
        term_id: TermId,
    ) -> Option<Action> {
        let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;
        if stroke.mods == Modifiers::CTRL && stroke.key == CoreKey::Character('`') {
            return Some(Action::ToggleTerminal);
        }
        if stroke.mods == ctrl_shift {
            return match stroke.key {
                CoreKey::Character('c') | CoreKey::Character('C') => Some(Action::Copy),
                CoreKey::Character('v') | CoreKey::Character('V') => Some(Action::Paste),
                CoreKey::Named(NamedKey::Space) => Some(Action::TerminalCopyMode),
                CoreKey::Named(NamedKey::ArrowUp)
                    if self
                        .terminals
                        .get(term_id)
                        .is_some_and(|s| !s.snapshot.prompt_marks.is_empty()) =>
                {
                    Some(Action::PrevPrompt)
                }
                CoreKey::Named(NamedKey::ArrowDown)
                    if self
                        .terminals
                        .get(term_id)
                        .is_some_and(|s| !s.snapshot.prompt_marks.is_empty()) =>
                {
                    Some(Action::NextPrompt)
                }
                _ => None,
            };
        }
        None
    }

    /// Cola texto no PTY do terminal ativo, envolvendo em *bracketed paste* (`\x1b[200~`) se habilitado.
    pub(crate) fn handle_paste_in_terminal(
        &mut self,
        term_id: TermId,
        text: &str,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(sess) = self.terminals.get_mut(term_id) else {
            return;
        };
        if sess.snapshot.scrollback_offset > 0 {
            sess.snapshot.scrollback_offset = 0;
            effects.push(CoreEffect::TermScroll {
                term_id,
                scrollback_offset: 0,
            });
        }
        let mut bytes = Vec::with_capacity(text.len() + 12);
        if sess.snapshot.bracketed_paste {
            bytes.extend_from_slice(b"\x1b[200~");
        }
        bytes.extend_from_slice(text.as_bytes());
        if sess.snapshot.bracketed_paste {
            bytes.extend_from_slice(b"\x1b[201~");
        }
        effects.push(CoreEffect::TermInput { term_id, bytes });
    }

    /// Copia a seleção ativa (mouse ou Copy Mode) de um terminal, se houver.
    pub(crate) fn extract_terminal_selection_text(&self, term_id: TermId) -> Option<String> {
        let sess = self.terminals.get(term_id)?;
        let sel = sess
            .copy_mode
            .as_ref()
            .and_then(|c| c.active_selection(&sess.snapshot))
            .or(sess.mouse_selection)?;
        let text = sel.extract_visible_text(&sess.snapshot);
        (!text.is_empty()).then_some(text)
    }

    /// Entra no `TerminalCopyMode` congelando o viewport no scrollback para `term_id`.
    pub(crate) fn enter_terminal_copy_mode(&mut self, term_id: TermId) {
        let Some(sess) = self.terminals.get_mut(term_id) else {
            return;
        };
        sess.copy_mode = Some(TerminalCopyState::from_snapshot(&sess.snapshot));
        self.focus = FocusTarget::TerminalCopyMode(term_id);
    }

    pub(crate) fn exit_terminal_copy_mode(&mut self, term_id: TermId, effects: &mut Vec<CoreEffect>) {
        let Some(sess) = self.terminals.get_mut(term_id) else {
            return;
        };
        sess.copy_mode = None;
        if sess.snapshot.scrollback_offset > 0 {
            sess.snapshot.scrollback_offset = 0;
            effects.push(CoreEffect::TermScroll {
                term_id,
                scrollback_offset: 0,
            });
        }
        if matches!(self.focus, FocusTarget::TerminalCopyMode(t) if t == term_id) {
            self.focus = FocusTarget::Terminal(term_id);
        }
    }

    /// Processa teclas no modo `TerminalCopyMode` (`hjkl`/setas, `w`/`b`, `PgUp`/`PgDn`, `g`/`G`, `/`, `v`, `y`/`Enter`, `Esc`/`q`).
    pub(crate) fn handle_key_in_copy_mode(
        &mut self,
        term_id: TermId,
        stroke: KeyStroke,
        text: Option<&str>,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if self.config.terminal.intercept_strokes.contains(&stroke)
            && matches!(stroke.key, CoreKey::Character('`'))
        {
            self.toggle_terminal(measurer, effects);
            return;
        }

        let Some(sess) = self.terminals.get_mut(term_id) else {
            return;
        };
        let Some(mut copy) = sess.copy_mode.take() else {
            self.focus = FocusTarget::Terminal(term_id);
            return;
        };
        let snap = &sess.snapshot;
        let max_col = snap.cols.saturating_sub(1);
        let max_row = snap.rows.saturating_sub(1);
        let page = snap.rows.saturating_sub(1).max(1) as usize;
        let mut next_scroll: Option<usize> = None;
        let mut yank_and_exit = false;
        let mut just_exit = false;

        if copy.search_active {
            match stroke.key {
                CoreKey::Named(NamedKey::Escape) => {
                    copy.search_active = false;
                    copy.search_query.clear();
                    copy.search_matches.clear();
                }
                CoreKey::Named(NamedKey::Enter) => {
                    copy.search_active = false;
                    copy.recompute_matches(snap);
                    if let Some(&(abs, c0, _)) = copy.search_matches.first()
                        && let Some(r) = snap.row_of_abs_line(abs)
                    {
                        copy.cursor_row = r;
                        copy.cursor_col = c0.min(max_col);
                    }
                }
                CoreKey::Named(NamedKey::Backspace) => {
                    copy.search_query.pop();
                    copy.recompute_matches(snap);
                }
                CoreKey::Named(NamedKey::Space) => {
                    copy.search_query.push(' ');
                    copy.recompute_matches(snap);
                }
                CoreKey::Character(ch) => {
                    if let Some(raw) = text
                        && !raw.is_empty()
                        && !raw.chars().all(char::is_control)
                    {
                        copy.search_query.push_str(raw);
                    } else if !ch.is_control() {
                        copy.search_query.push(ch);
                    }
                    copy.recompute_matches(snap);
                }
                _ => {}
            }
            sess.copy_mode = Some(copy);
            return;
        }

        match stroke.key {
            CoreKey::Named(NamedKey::Escape) | CoreKey::Character('q') => {
                just_exit = true;
            }
            CoreKey::Character('`') if stroke.mods.contains(Modifiers::CTRL) => {
                just_exit = true;
            }
            CoreKey::Character('/') => {
                copy.search_active = true;
                copy.search_query.clear();
                copy.search_matches.clear();
            }
            CoreKey::Character('n') if !copy.search_matches.is_empty() => {
                copy.current_match = (copy.current_match + 1) % copy.search_matches.len();
                let (abs, c0, _) = copy.search_matches[copy.current_match];
                if let Some(r) = snap.row_of_abs_line(abs) {
                    copy.cursor_row = r;
                    copy.cursor_col = c0.min(max_col);
                }
            }
            CoreKey::Character('N') if !copy.search_matches.is_empty() => {
                copy.current_match = if copy.current_match == 0 {
                    copy.search_matches.len() - 1
                } else {
                    copy.current_match - 1
                };
                let (abs, c0, _) = copy.search_matches[copy.current_match];
                if let Some(r) = snap.row_of_abs_line(abs) {
                    copy.cursor_row = r;
                    copy.cursor_col = c0.min(max_col);
                }
            }
            CoreKey::Character('h') | CoreKey::Named(NamedKey::ArrowLeft) => {
                copy.cursor_col = copy.cursor_col.saturating_sub(1);
            }
            CoreKey::Character('l') | CoreKey::Named(NamedKey::ArrowRight) => {
                copy.cursor_col = copy.cursor_col.saturating_add(1).min(max_col);
            }
            CoreKey::Character('j') | CoreKey::Named(NamedKey::ArrowDown) => {
                if copy.cursor_row < max_row {
                    copy.cursor_row += 1;
                } else if snap.scrollback_offset > 0 {
                    next_scroll = Some(snap.scrollback_offset - 1);
                }
            }
            CoreKey::Character('k') | CoreKey::Named(NamedKey::ArrowUp) => {
                if copy.cursor_row > 0 {
                    copy.cursor_row -= 1;
                } else if snap.scrollback_offset < snap.scrollback_len {
                    next_scroll = Some(snap.scrollback_offset + 1);
                }
            }
            CoreKey::Character('w') => {
                copy.cursor_col = next_word_col(snap, copy.cursor_row, copy.cursor_col);
            }
            CoreKey::Character('b') => {
                copy.cursor_col = prev_word_col(snap, copy.cursor_row, copy.cursor_col);
            }
            CoreKey::Named(NamedKey::PageUp) => {
                next_scroll = Some(
                    snap.scrollback_offset
                        .saturating_add(page)
                        .min(snap.scrollback_len),
                );
            }
            CoreKey::Named(NamedKey::PageDown) => {
                next_scroll = Some(snap.scrollback_offset.saturating_sub(page));
            }
            CoreKey::Character('g') => {
                next_scroll = Some(snap.scrollback_len);
                copy.cursor_row = 0;
                copy.cursor_col = 0;
            }
            CoreKey::Character('G') => {
                next_scroll = Some(0);
                copy.cursor_row = max_row;
                copy.cursor_col = 0;
            }
            CoreKey::Character('0') | CoreKey::Named(NamedKey::Home) => {
                copy.cursor_col = 0;
            }
            CoreKey::Character('$') | CoreKey::Named(NamedKey::End) => {
                copy.cursor_col = max_col;
            }
            CoreKey::Character('v') => {
                if copy.anchor.is_some() {
                    copy.anchor = None;
                } else {
                    copy.anchor = Some((snap.abs_line_of_row(copy.cursor_row), copy.cursor_col));
                }
            }
            CoreKey::Character('y') | CoreKey::Named(NamedKey::Enter) => {
                yank_and_exit = true;
            }
            _ => {}
        }

        if yank_and_exit {
            let copied = copy
                .active_selection(snap)
                .map(|sel| sel.extract_visible_text(snap))
                .unwrap_or_else(|| {
                    let mut line = String::new();
                    snap.row_text_into(copy.cursor_row, &mut line);
                    line
                });
            if !copied.is_empty() {
                crate::editor::push_clipboard_effect_into(
                    &mut self.internal_clipboard,
                    &mut self.internal_clipboard_seq_token,
                    CoreEffect::SetClipboard(crate::effect::ClipboardPayload::Inline(
                        CompactString::from(copied),
                    )),
                    effects,
                );
            }
            just_exit = true;
        }

        if just_exit {
            sess.copy_mode = None;
            if sess.snapshot.scrollback_offset > 0 {
                sess.snapshot.scrollback_offset = 0;
                effects.push(CoreEffect::TermScroll {
                    term_id,
                    scrollback_offset: 0,
                });
            }
            self.focus = FocusTarget::Terminal(term_id);
            return;
        }

        if let Some(off) = next_scroll {
            let clamped = off.min(sess.snapshot.scrollback_len);
            if clamped != sess.snapshot.scrollback_offset {
                sess.snapshot.scrollback_offset = clamped;
                effects.push(CoreEffect::TermScroll {
                    term_id,
                    scrollback_offset: clamped,
                });
            }
        }
        sess.copy_mode = Some(copy);
    }

    /// Navega para o prompt anterior/próximo registrado via `OSC 133;A`.
    pub(crate) fn jump_prompt_mark(&mut self, prev: bool, effects: &mut Vec<CoreEffect>) {
        let Some(term_id) = self.active_focused_term_id() else {
            return;
        };
        let Some(sess) = self.terminals.get_mut(term_id) else {
            return;
        };
        let snap = &sess.snapshot;
        let marks: Vec<u64> = snap
            .prompt_marks
            .iter()
            .filter(|m| matches!(m.kind, TerminalPromptMarkKind::PromptStart))
            .map(|m| m.abs_line)
            .collect();
        if marks.is_empty() {
            return;
        }
        let cur_top = snap.top_abs_line;
        let target_abs = if prev {
            marks.iter().copied().rfind(|&l| l < cur_top).or_else(|| marks.first().copied())
        } else {
            marks.iter().copied().find(|&l| l > cur_top).or_else(|| marks.last().copied())
        };
        let Some(target) = target_abs else {
            return;
        };
        let live_top = snap.scrollback_len as u64;
        let offset = live_top.saturating_sub(target) as usize;
        let clamped = offset.min(snap.scrollback_len);
        sess.snapshot.scrollback_offset = clamped;
        effects.push(CoreEffect::TermScroll {
            term_id,
            scrollback_offset: clamped,
        });
    }

    /// Copia a saída do último comando executado (`OSC 133` de `C` até `D`) visível no snapshot.
    pub(crate) fn copy_last_command_output(&mut self, effects: &mut Vec<CoreEffect>) {
        let Some(term_id) = self.active_focused_term_id() else {
            return;
        };
        let Some(sess) = self.terminals.get(term_id) else {
            return;
        };
        let snap = &sess.snapshot;
        let end_idx = snap
            .prompt_marks
            .iter()
            .rposition(|m| matches!(m.kind, TerminalPromptMarkKind::CommandFinished { .. }));
        let Some(end_idx) = end_idx else {
            self.status_notice = Some(CompactString::const_new("No OSC 133 command output recorded"));
            return;
        };
        let end_line = snap.prompt_marks[end_idx].abs_line;
        let start_line = snap.prompt_marks[..end_idx]
            .iter()
            .rev()
            .find(|m| matches!(m.kind, TerminalPromptMarkKind::ExecutionStart))
            .map(|m| m.abs_line.saturating_add(1))
            .unwrap_or(end_line);

        let mut out = String::new();
        let mut line_buf = String::new();
        let mut first = true;
        for row in 0..snap.rows {
            let abs = snap.abs_line_of_row(row);
            if abs >= start_line && abs < end_line {
                snap.row_text_into(row, &mut line_buf);
                if !first {
                    out.push('\n');
                }
                first = false;
                out.push_str(&line_buf);
            }
        }
        if out.is_empty() {
            self.status_notice = Some(CompactString::const_new("Last command output is outside current viewport"));
        } else {
            self.push_clipboard_effect(
                CoreEffect::SetClipboard(crate::effect::ClipboardPayload::Inline(
                    CompactString::from(out),
                )),
                effects,
            );
            self.status_notice = Some(CompactString::const_new("Copied last command output"));
        }
    }

    /// Retorna o [`TermId`] focado ou ativo no `BottomDock`/`Workspace`.
    #[must_use]
    pub fn active_focused_term_id(&self) -> Option<TermId> {
        match self.focus {
            FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) => Some(t),
            _ => self
                .workspace
                .active_terminal_id()
                .or_else(|| self.bottom_dock.visible.then(|| self.bottom_dock.active_term_id()).flatten()),
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn handle_terminal_pointer_down(
        &mut self,
        term_id: TermId,
        pane_id: Option<PaneId>,
        content_rect: Rect,
        cell_w: f32,
        cell_h: f32,
        x: f32,
        y: f32,
        mods: Modifiers,
        effects: &mut Vec<CoreEffect>,
    ) {
        self.click_tracker.reset();
        self.active_overlay = None;
        self.picker_state = None;
        self.file_op_prompt = None;
        self.mode = EditorMode::Normal;
        if let Some(pid) = pane_id {
            self.workspace.set_active_pane(pid);
        }
        let in_copy = self
            .terminals
            .get(term_id)
            .is_some_and(|s| s.copy_mode.is_some());
        self.focus = if in_copy {
            FocusTarget::TerminalCopyMode(term_id)
        } else {
            FocusTarget::Terminal(term_id)
        };

        let Some(sess) = self.terminals.get(term_id) else {
            return;
        };
        let (col, row) = pixel_to_term_cell(
            x,
            y,
            content_rect,
            cell_w,
            cell_h,
            sess.snapshot.cols,
            sess.snapshot.rows,
        );

        if mods.contains(Modifiers::CTRL) {
            if let Some(link) = sess.snapshot.osc8_link_at(col, row) {
                effects.push(CoreEffect::OpenExternalUrl {
                    url: link.uri.clone(),
                });
                return;
            }
            if let Some(target) = detect_file_line_at_col(
                &sess.snapshot,
                row,
                col,
                sess.snapshot.cwd.as_deref(),
                self.file_tree.root_path(),
            ) {
                effects.push(CoreEffect::OpenFileAt {
                    path: target.path,
                    line: target.line,
                    col: target.col,
                });
                return;
            }
        }

        let shift = mods.contains(Modifiers::SHIFT);
        if sess.snapshot.mouse_mode != TerminalMouseMode::None && !shift {
            if sess.snapshot.mouse_sgr {
                let seq = format!("\x1b[<0;{};{}M", col + 1, row + 1);
                effects.push(CoreEffect::TermInput {
                    term_id,
                    bytes: seq.into_bytes(),
                });
            }
            return;
        }

        let abs = sess.snapshot.abs_line_of_row(row);
        if let Some(sess_mut) = self.terminals.get_mut(term_id) {
            sess_mut.mouse_selection = Some(TerminalSelection {
                anchor: (abs, col),
                head: (abs, col),
            });
        }
        self.drag_state = Some(DragState::TerminalSelection {
            term_id,
            content_rect,
            cell_w,
            cell_h,
        });
    }

    pub(crate) fn handle_terminal_pointer_drag(
        &mut self,
        term_id: TermId,
        content_rect: Rect,
        cell_w: f32,
        cell_h: f32,
        x: f32,
        y: f32,
    ) {
        let Some(sess) = self.terminals.get_mut(term_id) else {
            return;
        };
        let (col, row) = pixel_to_term_cell(
            x,
            y,
            content_rect,
            cell_w,
            cell_h,
            sess.snapshot.cols,
            sess.snapshot.rows,
        );
        let abs = sess.snapshot.abs_line_of_row(row);
        if let Some(ref mut sel) = sess.mouse_selection {
            sel.head = (abs, col);
        }
    }

    pub(crate) fn handle_terminal_hover_at(&mut self, x: f32, y: f32) {
        if !self.active_mods.contains(Modifiers::CTRL) {
            self.hovered_term_link = None;
            return;
        }
        let Some(HitTarget::TerminalArea {
            term_id,
            content_rect,
            cell_w,
            cell_h,
            ..
        }) = self.hit_layout.hit_test(x, y)
        else {
            self.hovered_term_link = None;
            return;
        };
        let Some(sess) = self.terminals.get(term_id) else {
            self.hovered_term_link = None;
            return;
        };
        let (col, row) = pixel_to_term_cell(
            x,
            y,
            content_rect,
            cell_w,
            cell_h,
            sess.snapshot.cols,
            sess.snapshot.rows,
        );
        if let Some(link) = sess.snapshot.osc8_link_at(col, row) {
            self.hovered_term_link = Some(TerminalHoverLink::Osc8 {
                term_id,
                row,
                span_cols: (link.start_col, link.end_col_excl),
                uri: link.uri.clone(),
            });
            return;
        }
        if let Some(target) = detect_file_line_at_col(
            &sess.snapshot,
            row,
            col,
            sess.snapshot.cwd.as_deref(),
            self.file_tree.root_path(),
        ) {
            self.hovered_term_link = Some(TerminalHoverLink::FileLine {
                term_id,
                row,
                target,
            });
            return;
        }
        self.hovered_term_link = None;
    }

    pub(crate) fn handle_terminal_scroll(
        &mut self,
        term_id: TermId,
        dy: f64,
        in_pixels: bool,
        effects: &mut Vec<CoreEffect>,
    ) {
        let Some(sess) = self.terminals.get_mut(term_id) else {
            return;
        };
        let delta_lines = if in_pixels {
            (dy / 18.0).round() as isize
        } else {
            dy.round() as isize
        };
        if delta_lines == 0 {
            return;
        }
        // Roda do mouse para cima (`dy < 0`) sobe no scrollback (`+scrollback_offset`).
        let current = sess.snapshot.scrollback_offset as isize;
        let next = (current - delta_lines)
            .clamp(0, sess.snapshot.scrollback_len as isize) as usize;
        if next != sess.snapshot.scrollback_offset {
            sess.snapshot.scrollback_offset = next;
            effects.push(CoreEffect::TermScroll {
                term_id,
                scrollback_offset: next,
            });
        }
    }

    /// Atualiza o snapshot de um terminal vindo do `TermHub` (e sincroniza `SidebarDock` se `sync_explorer_cwd`).
    pub(crate) fn apply_term_snapshot_updated(
        &mut self,
        mut snapshot: crate::terminal::TermViewportSnapshot,
        effects: &mut Vec<CoreEffect>,
    ) {
        let term_id = snapshot.term_id;
        let Some(sess) = self.terminals.get_mut(term_id) else {
            return;
        };
        if sess.copy_mode.is_none() && snapshot.scrollback_offset != sess.snapshot.scrollback_offset {
            snapshot.scrollback_offset = sess.snapshot.scrollback_offset.min(snapshot.scrollback_len);
        }
        if let Some(ref mut copy) = sess.copy_mode {
            copy.recompute_matches(&snapshot);
        }
        if self.config.terminal.sync_explorer_cwd
            && let Some(ref cwd) = snapshot.cwd
            && sess.last_synced_cwd.as_deref() != Some(cwd.as_str())
        {
            sess.last_synced_cwd = Some(cwd.clone());
            let new_root = std::path::PathBuf::from(cwd);
            if self.file_tree.root_path() != Some(new_root.as_path()) {
                effects.push(CoreEffect::SyncExplorerCwd {
                    path: new_root,
                    open_sidebar: self.sidebar_dock.visible,
                });
            }
        }
        sess.snapshot = snapshot;
    }

    pub(crate) fn build_term_pane_frame(
        &mut self,
        term_id: TermId,
        pane_id: Option<PaneId>,
        bounds: Rect,
        is_focused: bool,
        measurer: &dyn TextMeasurer,
    ) -> TermPaneRenderFrame {
        let cell_mode = self.is_cell_mode();
        let (cell_w, cell_h) = self.terminal_cell_metrics(measurer);
        let pad_x = if cell_mode { 0.0 } else { TERM_PAD_X_GUI };
        let pad_y = if cell_mode { 0.0 } else { TERM_PAD_Y_GUI };
        let content_rect = Rect::new(
            bounds.x + pad_x,
            bounds.y + pad_y,
            (bounds.width - pad_x * 2.0).max(cell_w),
            (bounds.height - pad_y * 2.0).max(cell_h),
        );
        let cols = (content_rect.width / cell_w).floor().clamp(1.0, 500.0) as u16;
        let rows = (content_rect.height / cell_h).floor().clamp(1.0, 200.0) as u16;

        self.hit_layout
            .push_terminal_area(term_id, pane_id, content_rect, cell_w, cell_h);

        let mut frame = self.frame_scratch.take_term_pane_frame(term_id, pane_id);
        frame.is_focused = is_focused;
        frame.bounds = bounds;
        frame.content_rect = content_rect;
        frame.background = self.theme.bg_or_fg(ThemeRole::EditorBg);
        frame.default_fg = self.theme.style(ThemeRole::EditorFg).fg;
        frame.selection_bg = self.theme.bg_or_fg(ThemeRole::SelectionBg);
        frame.search_match_bg = self.theme.bg_or_fg(ThemeRole::SearchMatchBg);
        frame.search_current_bg = self.theme.bg_or_fg(ThemeRole::SearchCurrentMatchBg);
        frame.cursor_color = self.theme.bg_or_fg(ThemeRole::CursorPrimary);
        frame.link_color = self.theme.style(ThemeRole::DiagnosticInfo).fg;
        frame.cell_width_px = cell_w;
        frame.cell_height_px = cell_h;

        let Some(sess) = self.terminals.get_mut(term_id) else {
            frame.cols = cols;
            frame.rows = rows;
            return frame;
        };

        if sess.last_sent_size != (cols, rows) {
            sess.last_sent_size = (cols, rows);
            if !self
                .pending_term_resizes
                .iter()
                .any(|(id, c, r)| *id == term_id && *c == cols && *r == rows)
            {
                self.pending_term_resizes.push((term_id, cols, rows));
            }
        }

        let snap = &sess.snapshot;
        frame.cols = snap.cols;
        frame.rows = snap.rows;
        frame.cells.extend_from_slice(&snap.cells);
        frame.overflow_arena.extend_from_slice(&snap.overflow_arena);

        if let Some(ref copy) = sess.copy_mode {
            frame.is_copy_mode = true;
            frame.cursor = Some((
                copy.cursor_col.min(snap.cols.saturating_sub(1)),
                copy.cursor_row.min(snap.rows.saturating_sub(1)),
                TerminalCursorShape::Block,
            ));
            if let Some(sel) = copy.active_selection(snap) {
                sel.push_visible_ranges(snap, &mut frame.selection_ranges);
            }
            for (idx, &(abs, c0, c1)) in copy.search_matches.iter().enumerate() {
                if let Some(row) = snap.row_of_abs_line(abs) {
                    frame
                        .search_match_ranges
                        .push((row, c0, c1, idx == copy.current_match));
                }
            }
        } else {
            frame.is_copy_mode = false;
            if snap.cursor_visible {
                frame.cursor = Some((snap.cursor_col, snap.cursor_row, snap.cursor_shape));
            }
            if let Some(sel) = sess.mouse_selection {
                sel.push_visible_ranges(snap, &mut frame.selection_ranges);
            }
        }

        frame.hovered_link_span = match &self.hovered_term_link {
            Some(TerminalHoverLink::Osc8 {
                term_id: id,
                row,
                span_cols,
                ..
            }) if *id == term_id => Some((*row, span_cols.0, span_cols.1)),
            Some(TerminalHoverLink::FileLine {
                term_id: id,
                row,
                target,
            }) if *id == term_id => Some((*row, target.span_cols.0, target.span_cols.1)),
            _ => None,
        };

        frame
    }

    pub(crate) fn build_bottom_dock_frame(
        &mut self,
        dock_rect: Rect,
        divider_rect: Rect,
        area_bounds: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<BottomDockFrame> {
        let active_tid = self.bottom_dock.active_term_id()?;
        self.hit_layout
            .push_bottom_dock_divider(divider_rect, area_bounds);

        let cell_mode = self.is_cell_mode();
        let tab_h = self.config.tab_bar_height_px.max(if cell_mode { 1.0 } else { 22.0 });
        let (tab_rect, term_rect) = if dock_rect.height > tab_h + (if cell_mode { 1.0 } else { 12.0 }) {
            (
                Rect::new(dock_rect.x, dock_rect.y, dock_rect.width, tab_h),
                Rect::new(
                    dock_rect.x,
                    dock_rect.y + tab_h,
                    dock_rect.width,
                    dock_rect.height - tab_h,
                ),
            )
        } else {
            (
                Rect::new(dock_rect.x, dock_rect.y, dock_rect.width, 0.0),
                dock_rect,
            )
        };

        let is_focused = matches!(
            self.focus,
            FocusTarget::Terminal(t) | FocusTarget::TerminalCopyMode(t) if t == active_tid
        );

        let tab_bar = self.build_bottom_dock_tab_bar(tab_rect, is_focused, measurer);
        let terminal = self.build_term_pane_frame(active_tid, None, term_rect, is_focused, measurer);

        Some(BottomDockFrame {
            bounds: dock_rect,
            divider_rect,
            tab_bar,
            terminal,
        })
    }

    fn build_bottom_dock_tab_bar(
        &mut self,
        rect: Rect,
        is_focused: bool,
        measurer: &dyn TextMeasurer,
    ) -> TabBarFrame {
        let cell_mode = self.is_cell_mode();
        let bar_bg = self.theme.bg_or_fg(ThemeRole::TabBarBg);
        let active_bg = self.theme.bg_or_fg(ThemeRole::TabActiveBg);
        let active_fg = self.theme.style(ThemeRole::TabActiveFg).fg;
        let inactive_fg = self.theme.style(ThemeRole::TabInactiveFg).fg;
        let accent = self.theme.style(ThemeRole::TabAccent).fg;
        let border = self.theme.bg_or_fg(ThemeRole::PaneDivider);

        if !rect.is_empty() {
            self.hit_layout.push_tab(rect, HitTarget::BottomDockTabBar);
        }

        let cell_w = if cell_mode {
            1.0
        } else {
            measurer.nominal_cell_width().max(6.0)
        };
        let pad_x = if cell_mode { 1.0 } else { (cell_w * 1.4).round() };
        let close_w = if cell_mode {
            2.0
        } else {
            (cell_w * 2.2).max(18.0).round()
        };
        let min_tab_w = if cell_mode {
            10.0
        } else {
            (cell_w * 12.0).max(96.0).round()
        };
        let max_tab_w = if cell_mode {
            28.0
        } else {
            (cell_w * 28.0).max(220.0).round()
        };

        let mut tab_bar = self
            .frame_scratch
            .take_tab_bar(PaneId::from_parts(0, core::num::NonZeroU32::MIN));
        tab_bar.is_focused = is_focused;
        tab_bar.rect = rect;
        tab_bar.background = bar_bg;
        tab_bar.border_color = border;
        tab_bar.accent_color = accent;

        if rect.is_empty() {
            return tab_bar;
        }

        let mut x = rect.x - self.bottom_dock.tab_scroll_x;
        let active_tab = self.bottom_dock.active_tab;
        for index in 0..self.bottom_dock.tabs.len() {
            let term_id = self.bottom_dock.tabs[index];
            let title_str = self
                .terminals
                .get(term_id)
                .map(|s| s.snapshot.title.as_str())
                .filter(|t| !t.is_empty())
                .unwrap_or("terminal");
            let label_chars = title_str.chars().count();
            let tab_w = ((label_chars as f32) * cell_w + pad_x * 2.0 + close_w)
                .clamp(min_tab_w, max_tab_w)
                .round();
            let tab_rect = Rect::new(x, rect.y, tab_w, rect.height);
            let close_rect = Rect::new(
                tab_rect.right() - close_w - 4.0,
                rect.y + (rect.height - close_w).max(0.0) * 0.5,
                close_w,
                close_w.min(rect.height),
            );
            let is_active = index == active_tab;

            if let Some(vis_tab) = intersect_rect_helper(tab_rect, rect) {
                self.hit_layout.push_tab(
                    vis_tab,
                    HitTarget::BottomDockTabItem {
                        tab_index: index,
                        rect: tab_rect,
                    },
                );
            }
            if let Some(vis_close) = intersect_rect_helper(close_rect, rect) {
                self.hit_layout.push_tab(
                    vis_close,
                    HitTarget::BottomDockTabClose { tab_index: index },
                );
            }

            let mut item = if let Some(mut recycled) = self.frame_scratch.tab_item_pool.pop() {
                recycled.title.clear();
                recycled.title.push_str(title_str);
                recycled
            } else {
                TabItemVisual {
                    index,
                    item: crate::workspace::PaneItem::Terminal(term_id),
                    rect: tab_rect,
                    close_rect,
                    title: CompactString::new(title_str),
                    is_modified: false,
                    is_active,
                    bg: Rgba8::TRANSPARENT,
                    fg: Rgba8::TRANSPARENT,
                }
            };
            item.index = index;
            item.item = crate::workspace::PaneItem::Terminal(term_id);
            item.rect = tab_rect;
            item.close_rect = close_rect;
            item.is_modified = false;
            item.is_active = is_active;
            item.bg = if is_active { active_bg } else { bar_bg };
            item.fg = if is_active { active_fg } else { inactive_fg };
            tab_bar.tabs.push(item);
            x += tab_w;
        }
        tab_bar
    }
}

fn pixel_to_term_cell(
    x: f32,
    y: f32,
    content_rect: Rect,
    cell_w: f32,
    cell_h: f32,
    cols: u16,
    rows: u16,
) -> (u16, u16) {
    let col = ((x - content_rect.x) / cell_w.max(1.0))
        .floor()
        .clamp(0.0, f32::from(cols.saturating_sub(1))) as u16;
    let row = ((y - content_rect.y) / cell_h.max(1.0))
        .floor()
        .clamp(0.0, f32::from(rows.saturating_sub(1))) as u16;
    (col, row)
}

fn is_word_cell(s: &str) -> bool {
    s.chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

fn next_word_col(snap: &crate::terminal::TermViewportSnapshot, row: u16, start: u16) -> u16 {
    let mut col = start;
    while col + 1 < snap.cols && is_word_cell(snap.cell_str(col, row)) {
        col += 1;
    }
    while col + 1 < snap.cols && !is_word_cell(snap.cell_str(col, row)) {
        col += 1;
    }
    col.min(snap.cols.saturating_sub(1))
}

fn prev_word_col(snap: &crate::terminal::TermViewportSnapshot, row: u16, start: u16) -> u16 {
    let mut col = start.saturating_sub(1);
    while col > 0 && !is_word_cell(snap.cell_str(col, row)) {
        col -= 1;
    }
    while col > 0 && is_word_cell(snap.cell_str(col - 1, row)) {
        col -= 1;
    }
    col
}

#[inline]
fn intersect_rect_helper(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    (x1 > x0 && y1 > y0).then_some(Rect::new(x0, y0, x1 - x0, y1 - y0))
}
