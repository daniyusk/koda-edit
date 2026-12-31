//! What the panel changes in the editor: reserved width, open files and marked rows.
use super::*;
use koda_core::{ClipboardPayload, FocusTarget, InputEvent, ReviewLines, RuntimeEffect};

impl Panel {
    /// Path as the editor stores it, with the separators of the platform.
    fn full_path(&self, path: &str) -> PathBuf {
        self.root.join(path).components().collect()
    }

    /// Follow the file open in the editor, so it can be offered as context.
    pub(super) fn follow_open_file(&mut self, editor: &EditorCore) {
        let docs = editor.workspace();
        let path = docs
            .active_document_id()
            .and_then(|id| docs.document(id)?.path());
        if self.open_path.as_deref() == path {
            return;
        }
        self.open_path = path.map(Into::into);
        self.view.open_file.clear();
        if let Some(name) = path
            .and_then(|p| koda_core::workspace::path_within(&self.root, p))
            .and_then(Path::to_str)
        {
            self.view
                .open_file
                .extend(name.chars().map(|c| if c == '\\' { '/' } else { c }));
        }
    }
}

impl KodaApp {
    /// Reserve room beside the code while the panel is docked.
    pub(super) fn sync_agent_dock(&mut self) {
        let v = &self.agents.view;
        let scale = self.session.render_frame().chrome.effective_scale.max(1.0);
        // The room stays reserved under the Agents tab, so the code never moves on the way.
        let width = if v.open {
            v.effective_dock_width() * scale
        } else {
            0.0
        };
        let (host, editor) = self.session.host_and_editor_mut();
        if editor.set_right_dock_px(width) {
            host.dirty |= DirtyFlags::LAYOUT | DirtyFlags::CURSOR;
        }
    }

    pub(super) fn run_editor_jobs(&mut self) {
        if self.agents.jobs.is_empty() {
            return;
        }
        for job in std::mem::take(&mut self.agents.jobs) {
            match job {
                EditorJob::Show { path, line } => self.show_line(&path, line),
                EditorJob::Mark { path, rows } => {
                    let path = self.agents.full_path(&path);
                    let editor = self.session.host_and_editor_mut().1;
                    editor.set_review_lines(Some(ReviewLines { path, rows }));
                }
                EditorJob::Unmark => {
                    let editor = self.session.host_and_editor_mut().1;
                    editor.set_review_lines(None);
                }
                EditorJob::Reload(path) => self.reload_open_file(&path),
                EditorJob::Copy(code) => {
                    let limit = code.len();
                    let copy = ClipboardPayload::Inline(code.into());
                    let _ = self.session.host_mut().set_clipboard(&copy, limit);
                }
                EditorJob::Insert(code) => self.insert_code(code),
            }
        }
        self.session.host_mut().dirty |= DirtyFlags::CONTENT | DirtyFlags::LAYOUT;
    }

    /// The keyboard may be in a terminal, where pasted text would run. Only a file accepts it.
    fn insert_code(&mut self, code: String) {
        self.dispatch_core_event(
            InputEvent::Action(koda_core::Action::FocusEditor),
            DirtyFlags::CONTENT,
        );
        if self.session.editor().focus() == FocusTarget::Editor {
            self.agents.view.blur();
            self.dispatch_core_event(InputEvent::ClipboardPaste(code), DirtyFlags::CONTENT);
        } else {
            self.agents.view.notice = "Open a file to insert the code".into();
        }
    }

    fn show_line(&mut self, path: &str, line: u32) {
        let path = self.agents.full_path(path);
        let (host, editor) = self.session.host_and_editor_mut();
        if !editor.prepare_or_jump_open_file_at(&path, line, None, host.measurer()) {
            self.session
                .execute_effects(vec![RuntimeEffect::OpenFile { path }.into()]);
        }
    }

    /// Bring the new text into the open tab as one change that can be undone there.
    fn reload_open_file(&mut self, path: &str) {
        let path = self.agents.full_path(path);
        let docs = self.session.editor().workspace();
        let Some(doc_id) = docs.find_document_by_path(&path) else {
            return;
        };
        let Some(doc) = docs.document(doc_id).filter(|d| !d.is_modified()) else {
            return;
        };
        let snapshot = doc.is_tier1_diff_eligible().then(|| doc.snapshot());
        self.session.execute_effects(vec![
            RuntimeEffect::ReloadDocumentFromDisk {
                doc_id,
                path,
                snapshot,
            }
            .into(),
        ]);
    }
}
