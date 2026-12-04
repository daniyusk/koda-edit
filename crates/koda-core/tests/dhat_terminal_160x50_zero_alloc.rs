//! Validação determinística em runtime com `dhat` de que
//! [`EditorCore::build_render_frame_with_syntax_into`] com um terminal integrado
//! **160×50** aberto e ativo executa com **0 alocações na heap por frame** em
//! regime estacionário (Etapa 6C.2).

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use koda_core::{
    Action, CellFlags, CoreEffect, EditorCore, InputEvent, PackedColor, RenderFrame, RuntimeEffect,
    ScreenCell, TermViewportSnapshot, TerminalCursorShape, TerminalPromptMark,
    TerminalPromptMarkKind,
};
use koda_text::MonospaceMeasurer;

#[test]
fn steady_state_terminal_160x50_render_frame_performs_zero_heap_allocations() {
    let _profiler = dhat::Profiler::builder().testing().build();

    let measurer = MonospaceMeasurer::new(8.0, 4);
    let mut core = EditorCore::new();
    core.config_mut().line_height_px = 18.0;

    let effs = core.dispatch(InputEvent::Action(Action::ToggleTerminal), &measurer);
    let term_id = effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::TermSpawn { term_id, .. }) => Some(*term_id),
            _ => None,
        })
        .expect("spawn terminal");

    // Monta grade 160x50 com células coloridas e alguns caracteres wide.
    let cols = 160u16;
    let rows = 50u16;
    let mut cells = vec![ScreenCell::default(); usize::from(cols) * usize::from(rows)];
    for r in 0..usize::from(rows) {
        for c in 0..usize::from(cols) {
            let mut inline_utf8 = [0u8; 8];
            inline_utf8[0] = b'a' + ((c % 26) as u8);
            cells[r * usize::from(cols) + c] = ScreenCell {
                fg: PackedColor::rgb(((c * 3) % 255) as u8, 220, 180),
                bg: if (c / 16 + r) % 2 == 0 {
                    PackedColor::rgb(30, 34, 42)
                } else {
                    PackedColor::DEFAULT
                },
                inline_utf8,
                inline_len: 1,
                display_width: 1,
                flags: if c % 17 == 0 {
                    CellFlags::UNDERLINE
                } else {
                    CellFlags::empty()
                },
                ..Default::default()
            };
        }
    }

    let snap = TermViewportSnapshot {
        term_id,
        cols,
        rows,
        scrollback_len: 100,
        scrollback_offset: 0,
        top_abs_line: 100,
        cells,
        overflow_arena: Vec::new(),
        cursor_col: 12,
        cursor_row: 4,
        cursor_visible: true,
        cursor_shape: TerminalCursorShape::Block,
        alt_screen: false,
        mouse_mode: koda_core::TerminalMouseMode::None,
        mouse_sgr: false,
        bracketed_paste: false,
        application_cursor: false,
        kitty_flags: 0,
        cwd: Some("/workspace".to_owned()),
        title: "cargo watch".to_owned(),
        prompt_marks: vec![TerminalPromptMark {
            abs_line: 100,
            col: 0,
            kind: TerminalPromptMarkKind::PromptStart,
            is_secondary: false,
        }],
        visible_links: Vec::new(),
        exited: None,
    };
    core.dispatch(
        InputEvent::TermSnapshotUpdated { snapshot: snap },
        &measurer,
    );

    let mut frame = RenderFrame::default();
    // 2 frames de aquecimento estabilizam pools e capacities.
    core.build_render_frame_into((1440.0, 1200.0), &measurer, &mut frame);
    core.build_render_frame_into((1440.0, 1200.0), &measurer, &mut frame);

    let dock = frame.bottom_dock.as_ref().expect("bottom dock presente");
    let term = dock.terminal.as_ref().expect("terminal presente");
    assert_eq!(term.cols, 160);
    assert_eq!(term.rows, 50);
    assert_eq!(term.cells.len(), 8000);

    let before = dhat::HeapStats::get();
    for _ in 0..50 {
        core.build_render_frame_into((1440.0, 1200.0), &measurer, &mut frame);
    }
    let after = dhat::HeapStats::get();
    let delta_blocks = after.total_blocks - before.total_blocks;
    let delta_bytes = after.total_bytes - before.total_bytes;

    assert_eq!(
        delta_blocks, 0,
        "frame 160x50 deve executar com 0 alocações em regime estacionário, obteve {delta_blocks} blocos ({delta_bytes} bytes)"
    );
    assert_eq!(delta_bytes, 0);
}
