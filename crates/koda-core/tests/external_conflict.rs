//! Testes unitários de detecção e resolução não destrutiva de conflitos em `koda-core`.

use std::path::PathBuf;

use compact_str::CompactString;
use koda_core::{
    Action, ConflictBannerAction, ContextFlags, CoreEffect, EditorCore, ExternalConflict,
    FileFingerprint, HitTarget, InputEvent, LineEnding, Modifiers, RuntimeEffect,
};
use koda_text::{ByteOffset, ChangeSetBuilder, MonospaceMeasurer, SelectionSet, TextBuffer};

fn test_fp(tag: u8, len: u64) -> FileFingerprint {
    FileFingerprint {
        head_hash: [tag; 32],
        tail_hash: [tag.wrapping_add(1); 32],
        ino_or_file_id: [tag; 16],
        len,
        dev: 1,
        mtime_secs: 1_700_000_000 + i64::from(tag),
        mtime_nanos: 0,
        flags: 1,
    }
}

#[test]
fn window_focused_emits_checks_and_diff_reload_preserves_cursor_history_and_clean_state() {
    let mut core = EditorCore::new();
    let measurer = MonospaceMeasurer::terminal(4);
    let path = PathBuf::from("src/lib.rs");
    let fp1 = test_fp(1, 24);
    let init = "line one\nline two\nline 3";

    core.dispatch(
        InputEvent::FileLoadedWithFingerprint {
            path,
            buffer: TextBuffer::from_str(init),
            fingerprint: Some(fp1),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");
    let view_id = core.workspace().active_view_id().expect("view");

    // Move cursor para linha 3 (`line 3`).
    core.dispatch(
        InputEvent::Action(Action::MoveDown {
            extend_selection: false,
        }),
        &measurer,
    );
    core.dispatch(
        InputEvent::Action(Action::MoveDown {
            extend_selection: false,
        }),
        &measurer,
    );
    let rev_before = core.workspace().document(doc_id).expect("doc").revision();
    let anchor_before = core
        .workspace()
        .view(view_id)
        .expect("view")
        .selections
        .primary()
        .head;
    assert_eq!(anchor_before.0, "line one\nline two\n".len());

    // Foco da janela solicita verificação em disco levando `expected_fingerprint` e `clean_snapshot`.
    let effects = core.dispatch(InputEvent::WindowFocused(true), &measurer);
    let targets = effects
        .into_iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::CheckExternalModifications(t)) => Some(t),
            _ => None,
        })
        .expect("CheckExternalModifications effect");
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].doc_id, doc_id);
    assert_eq!(targets[0].expected_fingerprint, Some(fp1));
    assert!(!targets[0].is_dirty);
    assert!(targets[0].clean_snapshot.is_some());

    // Aplica diff incremental substituindo "line one" por "line ONE updated" no início.
    let del_len = "line one".len();
    let mut b = ChangeSetBuilder::new();
    b.delete(del_len)
        .insert("line ONE updated")
        .retain(init.len() - del_len);
    let cs = b.finish();
    let fp2 = test_fp(2, 32);

    core.dispatch(
        InputEvent::ExternalFileDiffReload {
            doc_id,
            expected_revision: rev_before,
            changeset: cs,
            fingerprint: fp2,
            line_ending: Some(LineEnding::Lf),
            force_clean_on_dirty: false,
        },
        &measurer,
    );

    let doc = core.workspace().document(doc_id).expect("doc");
    assert_eq!(
        doc.buffer().to_string(),
        "line ONE updated\nline two\nline 3"
    );
    assert!(!doc.is_dirty(), "clean reload must stay clean");
    assert_eq!(doc.disk_fingerprint(), Some(fp2));
    // Cursor deslocou exatamente +8 bytes (`" ONE updated"` - `" one"`), preservando linha/seleção.
    let anchor_after = core
        .workspace()
        .view(view_id)
        .expect("view")
        .selections
        .primary()
        .head;
    assert_eq!(anchor_after.0, anchor_before.0 + 8);
}

#[test]
fn tier2_reload_clamps_anchor_row_and_selections_instead_of_resetting_to_zero() {
    let mut core = EditorCore::new();
    let measurer = MonospaceMeasurer::terminal(4);
    let mut text = String::new();
    for i in 0..20 {
        text.push_str(&format!("row {i:02}\n"));
    }

    core.dispatch(
        InputEvent::FileLoadedWithFingerprint {
            path: PathBuf::from("big.log"),
            buffer: TextBuffer::from_str(&text),
            fingerprint: Some(test_fp(1, text.len() as u64)),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");
    let view_id = core.workspace().active_view_id().expect("view");

    // Posiciona scroll e cursor na linha 10 (`anchor_row = 10`), que ainda existe após encolher para 15 linhas.
    {
        let view = core.workspace_mut().view_mut(view_id).expect("view");
        view.scroll.anchor_row = 10;
        let end_off = text.len() - 2;
        view.selections = SelectionSet::point(ByteOffset(end_off));
    }

    let mut shrunk = String::new();
    for i in 0..15 {
        shrunk.push_str(&format!("row {i:02}\n"));
    }
    let fp_shrunk = test_fp(2, shrunk.len() as u64);
    core.dispatch(
        InputEvent::ExternalFileReloadedWithFingerprint {
            doc_id,
            buffer: TextBuffer::from_str(&shrunk),
            fingerprint: Some(fp_shrunk),
            force_reload: false,
        },
        &measurer,
    );

    let view = core.workspace().view(view_id).expect("view");
    assert_eq!(
        view.scroll.anchor_row, 10,
        "valid anchor_row must be preserved across reload"
    );
    assert!(view.selections.primary().head.0 <= shrunk.len());

    // Agora encolhe para apenas 3 linhas: `anchor_row` deve sofrer clamp seguro dentro de 0..=max_row.
    let tiny = "a\nb\nc\n";
    core.dispatch(
        InputEvent::ExternalFileReloadedWithFingerprint {
            doc_id,
            buffer: TextBuffer::from_str(tiny),
            fingerprint: Some(test_fp(3, tiny.len() as u64)),
            force_reload: false,
        },
        &measurer,
    );
    let view = core.workspace().view(view_id).expect("view");
    assert!(view.scroll.anchor_row <= 3);
    assert!(view.selections.primary().head.0 <= tiny.len());
}

#[test]
fn dirty_conflict_banner_supports_reload_undo_keep_local_view_diff_and_deleted_on_disk() {
    let mut core = EditorCore::new();
    let measurer = MonospaceMeasurer::terminal(4);
    let fp_init = test_fp(1, 5);
    core.dispatch(
        InputEvent::FileLoadedWithFingerprint {
            path: PathBuf::from("main.rs"),
            buffer: TextBuffer::from_str("hello"),
            fingerprint: Some(fp_init),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");

    // Torna o buffer sujo.
    core.dispatch(InputEvent::Paste(CompactString::new("!")), &measurer);
    assert!(core.workspace().document(doc_id).expect("doc").is_dirty());

    // Modificação externa em buffer sujo abre banner não bloqueante em `PaneRenderFrame`.
    let fp_ext = test_fp(2, 8);
    core.dispatch(
        InputEvent::ExternalFileConflict {
            doc_id,
            fingerprint: Some(fp_ext),
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .external_conflict(),
        Some(ExternalConflict::ModifiedOnDisk {
            disk_fingerprint: Some(fp_ext)
        })
    );

    let frame = core.build_render_frame((900.0, 600.0), &measurer);
    let banner = frame.panes[0]
        .conflict_banner
        .expect("PaneRenderFrame must include conflict banner");
    assert_eq!(banner.button_count, 3);
    assert!(
        frame.panes[0].text_rect.y > banner.bounds.y,
        "banner must shrink text_rect at top of pane"
    );

    // 1) Clique no botão `View Diff` via HitLayout emite ComputeExternalDiff.
    let diff_btn = banner.buttons[2].rect;
    let target = core
        .hit_layout()
        .hit_test(diff_btn.x + 1.0, diff_btn.y + 0.5)
        .expect("View Diff hit target");
    assert!(matches!(
        target,
        HitTarget::PaneConflictButton {
            action: ConflictBannerAction::ViewDiff,
            ..
        }
    ));
    let effects = core.dispatch(
        InputEvent::PointerDown {
            x: diff_btn.x + 1.0,
            y: diff_btn.y + 0.5,
            mods: Modifiers::empty(),
            timestamp_ms: 100,
        },
        &measurer,
    );
    assert!(effects.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::ComputeExternalDiff { doc_id: id, .. }) if *id == doc_id
    )));

    // Abre aba read-only com unified diff e valida ContextFlags::READ_ONLY + bloqueio de edição.
    core.dispatch(
        InputEvent::ExternalDiffReady {
            doc_id,
            title: CompactString::const_new("[Diff: main.rs]"),
            diff_text: "--- a/main.rs\n+++ b/main.rs\n@@ -1 +1 @@\n-ext\n+!hello\n".to_owned(),
        },
        &measurer,
    );
    let diff_doc_id = core.workspace().active_document_id().expect("diff doc");
    assert_ne!(diff_doc_id, doc_id);
    assert!(
        core.workspace()
            .document(diff_doc_id)
            .expect("diff")
            .is_read_only()
    );
    assert!(core.key_context().flags.contains(ContextFlags::READ_ONLY));
    core.dispatch(InputEvent::Paste(CompactString::new("x")), &measurer);
    assert!(
        !core
            .workspace()
            .document(diff_doc_id)
            .expect("diff")
            .buffer()
            .to_string()
            .starts_with('x'),
        "read-only diff tab must ignore edits"
    );

    // Fecha aba read-only (limpa, sem modal DirtyConfirm).
    core.dispatch(InputEvent::Action(Action::CloseTab), &measurer);
    assert_eq!(core.workspace().active_document_id(), Some(doc_id));
    assert!(core.active_overlay_kind().is_none());

    // 2) `Keep Local` dispensa banner mantendo documento sujo e atualiza baseline para `fp_ext`.
    core.dispatch(
        InputEvent::Action(Action::ResolveExternalConflict(
            ConflictBannerAction::KeepLocal,
        )),
        &measurer,
    );
    let doc = core.workspace().document(doc_id).expect("doc");
    assert!(doc.external_conflict().is_none());
    assert!(doc.is_dirty());
    assert_eq!(doc.disk_fingerprint(), Some(fp_ext));

    // 3) Novo conflito -> `Reload from Disk` aplicado no topo do History permite Ctrl+Z reversível.
    let fp_ext2 = test_fp(3, 12);
    core.dispatch(
        InputEvent::ExternalFileConflict {
            doc_id,
            fingerprint: Some(fp_ext2),
        },
        &measurer,
    );
    let effects = core.dispatch(
        InputEvent::Action(Action::ResolveExternalConflict(
            ConflictBannerAction::ReloadFromDisk,
        )),
        &measurer,
    );
    assert!(effects.iter().any(|e| matches!(
        e,
        CoreEffect::Runtime(RuntimeEffect::ReloadDocumentFromDisk {
            doc_id: id,
            snapshot: Some(_),
            ..
        }) if *id == doc_id
    )));

    let cur_text = core
        .workspace()
        .document(doc_id)
        .expect("doc")
        .buffer()
        .to_string();
    let cur_rev = core.workspace().document(doc_id).expect("doc").revision();
    let mut b = ChangeSetBuilder::new();
    b.delete(cur_text.len()).insert("from_disk_v2");
    core.dispatch(
        InputEvent::ExternalFileDiffReload {
            doc_id,
            expected_revision: cur_rev,
            changeset: b.finish(),
            fingerprint: fp_ext2,
            line_ending: Some(LineEnding::Lf),
            force_clean_on_dirty: true,
        },
        &measurer,
    );
    assert_eq!(
        core.workspace()
            .document(doc_id)
            .expect("doc")
            .buffer()
            .to_string(),
        "from_disk_v2"
    );
    assert!(!core.workspace().document(doc_id).expect("doc").is_dirty());

    // Undo restaura conteúdo local anterior ao reload e restaura `is_dirty = true`!
    core.dispatch(InputEvent::Action(Action::Undo), &measurer);
    let doc = core.workspace().document(doc_id).expect("doc");
    assert_eq!(doc.buffer().to_string(), cur_text);
    assert!(doc.is_dirty());

    // 4) Salva e marca removido em disco (`DeletedOnDisk`): força `is_dirty = true`.
    let rev = doc.revision();
    let fp_saved = test_fp(4, cur_text.len() as u64);
    core.dispatch(
        InputEvent::SaveCompletedWithFingerprint {
            doc_id,
            rev,
            rebound_buffer: None,
            fingerprint: Some(fp_saved),
        },
        &measurer,
    );
    assert!(!core.workspace().document(doc_id).expect("doc").is_dirty());

    core.dispatch(InputEvent::ExternalFileDeleted { doc_id }, &measurer);
    let doc = core.workspace().document(doc_id).expect("doc");
    assert_eq!(
        doc.external_conflict(),
        Some(ExternalConflict::DeletedOnDisk)
    );
    assert!(doc.is_dirty(), "DeletedOnDisk must force is_dirty = true");

    // Banner de DeletedOnDisk expõe apenas botão `Keep Local`.
    let del_frame = core.build_render_frame((900.0, 600.0), &measurer);
    let del_banner = del_frame.panes[0].conflict_banner.expect("deleted banner");
    assert_eq!(del_banner.button_count, 1);
    assert_eq!(
        del_banner.buttons[0].action,
        ConflictBannerAction::KeepLocal
    );
}
