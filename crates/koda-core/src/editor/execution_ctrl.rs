//! Debugger commands and console navigation.
use super::EditorCore;
use crate::effect::{CoreEffect, RuntimeEffect};
use crate::execution::{Launch, RunCommand, RunEvent};
use crate::lsp::{LspLocation, LspPosition, LspPositionEncoding, LspRange};
use koda_text::TextMeasurer;
use std::path::PathBuf;

impl EditorCore {
    pub(super) fn handle_run(
        &mut self,
        command: RunCommand,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        use RunCommand::*;
        if command == Breakpoint {
            let Some(view) = self
                .workspace
                .active_view_id()
                .and_then(|v| self.workspace.view(v))
            else {
                return;
            };
            let Some(doc) = self.workspace.document(view.doc_id()) else {
                return;
            };
            let Some(path) = doc.path() else { return };
            let Ok(point) = doc
                .buffer()
                .try_byte_to_point(view.selections.primary().head)
            else {
                return;
            };
            let key = (path.to_owned(), point.row + 1);
            if self.execution.breaks.remove(&key) {
                self.session.set_status_notice("Breakpoint removed");
            } else {
                self.execution.breaks.insert(key);
                self.session.set_status_notice("Breakpoint set");
            }
            return;
        }
        if !self.session.trust_state().is_trusted() && command != Stop {
            self.session
                .set_status_notice("Trust this workspace before running code");
            return;
        }
        let path = if let Some(path) = &self.execution.active {
            if command != Stop && (!self.execution.paused || matches!(command, Run | Test)) {
                self.session
                    .set_status_notice("A process is already running");
                return;
            }
            self.execution.paused = false;
            path.clone()
        } else {
            if !matches!(command, Run | Test | Debug) {
                return;
            }
            let Some(doc) = self
                .workspace
                .active_document_id()
                .and_then(|id| self.workspace.document(id))
            else {
                return;
            };
            let Some(path) = doc.path().filter(|_| !doc.is_modified()) else {
                self.session
                    .set_status_notice("Save the file before launching");
                return;
            };
            let path = path.to_path_buf();
            self.execution.active = Some(path.clone());
            self.show_bottom_panel_mode(crate::layout::BottomDockMode::Output, measurer, effects);
            self.dock.bottom_panel_mut().filter.clear();
            self.input.set_focus(crate::keymap::FocusTarget::Editor);
            path
        };
        let breaks = self
            .execution
            .breaks
            .iter()
            .filter_map(|(p, row)| (p == &path).then_some(*row))
            .collect();
        effects.push(
            RuntimeEffect::Launch(Launch {
                command,
                path,
                breaks,
            })
            .into(),
        );
    }

    pub(super) fn on_run_event(
        &mut self,
        event: RunEvent,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        if event.finished {
            self.execution.active = None;
            self.execution.paused = false;
        }
        let log = self.session.output_log_mut();
        log.push(&event.text);
        if let Some(last) = log.targets.back_mut() {
            *last = event.at.clone();
        }
        let total = log.entries().len();
        let panel = self.dock.bottom_panel_mut();
        if panel.filter.text().is_empty() {
            panel.selected_row = total.saturating_sub(1);
            panel.scroll_row = total.saturating_sub(panel.last_visible_rows.max(1));
        }
        if event.paused {
            self.execution.paused = true;
            if let Some((path, line)) = event.at {
                self.reveal_run_line(path, line, measurer, effects);
            }
            self.session
                .set_status_notice("Paused · F5 Continue · F11 Step into · Shift+F5 Stop");
        } else if event.finished {
            self.session.set_status_notice(event.text);
        }
    }

    pub(super) fn reveal_run_line(
        &mut self,
        path: PathBuf,
        line: u32,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        let pos = LspPosition {
            line: line.saturating_sub(1),
            character: 0,
        };
        self.navigate_to_location(
            &LspLocation {
                path,
                range: LspRange {
                    start: pos,
                    end: pos,
                },
                encoding: LspPositionEncoding::Utf8,
            },
            measurer,
            effects,
        );
        self.input.set_focus(crate::keymap::FocusTarget::Editor);
    }
}
