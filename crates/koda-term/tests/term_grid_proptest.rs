//! Testes diferenciais (`proptest`) para [`TermGrid`] e [`VteGridEngine`]:
//! invariantes de wide chars/continuations, teto estrito de scrollback (8 MiB),
//! reflow em resizes aleatórios, segurança de `OSC 7` / `OSC 8` e extração `OSC 133`.

use koda_core::{CellFlags, ScreenCell};
use koda_term::{
    DEFAULT_MAX_SCROLLBACK_BYTES, PromptMarkKind, TermEngine, TermGrid, TermRow, VteGridEngine,
};
use proptest::prelude::*;

fn assert_row_invariants(row: &TermRow) {
    for (col, cell) in row.cells.iter().enumerate() {
        if cell.flags.contains(CellFlags::WIDE) {
            assert!(
                col + 1 < row.cells.len(),
                "WIDE cell at last col {col} (len={})",
                row.cells.len()
            );
            assert!(
                row.cells[col + 1].flags.contains(CellFlags::CONTINUATION),
                "WIDE cell at {col} missing CONTINUATION at {}",
                col + 1
            );
        }
        if cell.flags.contains(CellFlags::CONTINUATION) {
            assert!(col > 0, "orphan CONTINUATION at col 0");
            assert!(
                row.cells[col - 1].flags.contains(CellFlags::WIDE),
                "CONTINUATION at {col} missing WIDE at {}",
                col - 1
            );
        }
        let s = row.cell_str(col);
        assert!(std::str::from_utf8(s.as_bytes()).is_ok());
    }
}

fn assert_grid_invariants(grid: &TermGrid) {
    assert_eq!(std::mem::size_of::<ScreenCell>(), 24);
    assert!(
        grid.scrollback_bytes() <= grid.max_scrollback_bytes(),
        "scrollback_bytes ({}) exceeded cap ({})",
        grid.scrollback_bytes(),
        grid.max_scrollback_bytes()
    );
    let (cols, rows) = grid.dimensions();
    let (cx, cy) = grid.cursor();
    assert!(cx < cols, "cursor_col {cx} >= cols {cols}");
    assert!(cy < rows, "cursor_row {cy} >= rows {rows}");

    for i in 0..grid.scrollback_len() {
        if let Some(row) = grid.scrollback_row(i) {
            assert_row_invariants(row);
        }
    }
    for r in 0..rows {
        if let Some(row) = grid.active_row(r) {
            assert_eq!(row.cells.len(), usize::from(cols));
            assert_row_invariants(row);
        }
    }
}

#[derive(Debug, Clone)]
enum VtOp {
    Text(String),
    Newline,
    CarriageReturn,
    CursorPos(u16, u16),
    EraseLine(u16),
    EraseDisplay(u16),
    InsertChars(u16),
    DeleteChars(u16),
    AltScreen(bool),
    ScrollMargins(u16, u16),
    Resize(u16, u16),
}

fn vt_op_strategy() -> impl Strategy<Value = VtOp> {
    let text_strat = prop::collection::vec(
        prop_oneof![
            Just("a".to_owned()),
            Just("Z".to_owned()),
            Just("漢".to_owned()),
            Just("🦀".to_owned()),
            Just("e\u{0301}".to_owned()),
            Just("👨\u{200D}👩\u{200D}👧\u{200D}👦".to_owned()),
            Just(" ".to_owned()),
        ],
        1..12,
    )
    .prop_map(|parts| parts.concat());

    prop_oneof![
        text_strat.prop_map(VtOp::Text),
        Just(VtOp::Newline),
        Just(VtOp::CarriageReturn),
        (1u16..35, 1u16..90).prop_map(|(r, c)| VtOp::CursorPos(r, c)),
        (0u16..3).prop_map(VtOp::EraseLine),
        (0u16..3).prop_map(VtOp::EraseDisplay),
        (1u16..10).prop_map(VtOp::InsertChars),
        (1u16..10).prop_map(VtOp::DeleteChars),
        any::<bool>().prop_map(VtOp::AltScreen),
        (1u16..15, 2u16..25).prop_map(|(t, b)| VtOp::ScrollMargins(t, b)),
        (1u16..80, 1u16..30).prop_map(|(c, r)| VtOp::Resize(c, r)),
    ]
}

fn apply_op(engine: &mut VteGridEngine, op: &VtOp) {
    match op {
        VtOp::Text(s) => engine.advance_bytes(s.as_bytes()),
        VtOp::Newline => engine.advance_bytes(b"\n"),
        VtOp::CarriageReturn => engine.advance_bytes(b"\r"),
        VtOp::CursorPos(r, c) => {
            let seq = format!("\x1b[{r};{c}H");
            engine.advance_bytes(seq.as_bytes());
        }
        VtOp::EraseLine(m) => {
            let seq = format!("\x1b[{m}K");
            engine.advance_bytes(seq.as_bytes());
        }
        VtOp::EraseDisplay(m) => {
            let seq = format!("\x1b[{m}J");
            engine.advance_bytes(seq.as_bytes());
        }
        VtOp::InsertChars(n) => {
            let seq = format!("\x1b[{n}@");
            engine.advance_bytes(seq.as_bytes());
        }
        VtOp::DeleteChars(n) => {
            let seq = format!("\x1b[{n}P");
            engine.advance_bytes(seq.as_bytes());
        }
        VtOp::AltScreen(enter) => {
            engine.advance_bytes(if *enter {
                b"\x1b[?1049h"
            } else {
                b"\x1b[?1049l"
            });
        }
        VtOp::ScrollMargins(t, b) => {
            let seq = format!("\x1b[{t};{b}r");
            engine.advance_bytes(seq.as_bytes());
        }
        VtOp::Resize(c, r) => engine.resize(*c, *r),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn proptest_arbitrary_vt_ops_preserve_wide_chars_and_scrollback_cap(
        ops in prop::collection::vec(vt_op_strategy(), 1..80),
        cap in 4096usize..32768usize,
    ) {
        let mut engine = VteGridEngine::with_max_scrollback_bytes(24, 8, cap);
        for op in &ops {
            apply_op(&mut engine, op);
            assert_grid_invariants(engine.grid());
        }
    }

    #[test]
    fn proptest_reflow_preserves_ascii_and_cjk_lines_across_resizes(
        lines in prop::collection::vec("[a-z0-9]{1,45}", 1..15),
        sizes in prop::collection::vec((2u16..90, 2u16..30), 1..10),
    ) {
        let mut engine = VteGridEngine::new(80, 20);
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                engine.advance_bytes(b"\r\n");
            }
            engine.advance_bytes(line.as_bytes());
            engine.advance_bytes("漢".as_bytes());
        }
        assert_grid_invariants(engine.grid());

        for (c, r) in &sizes {
            engine.resize(*c, *r);
            assert_grid_invariants(engine.grid());
        }

        // Ao expandir de volta para 80x40, todas as linhas lógicas devem permanecer íntegras.
        engine.resize(80, 40);
        assert_grid_invariants(engine.grid());

        let mut cells = Vec::new();
        let mut overflow = Vec::new();
        let info = engine.copy_viewport_into(0, &mut cells, &mut overflow);
        assert_eq!(info.cols, 80);
        assert_eq!(info.rows, 40);

        let mut rendered = String::new();
        for r in 0..engine.grid().scrollback_len() {
            let row = engine.grid().scrollback_row(r).unwrap();
            for c in 0..row.cells.len() {
                rendered.push_str(row.cell_str(c));
            }
            rendered.push('\n');
        }
        for r in 0..40u16 {
            let row = engine.grid().active_row(r).unwrap();
            for c in 0..row.cells.len() {
                rendered.push_str(row.cell_str(c));
            }
            rendered.push('\n');
        }

        for line in &lines {
            let expected = format!("{line}漢");
            assert!(rendered.contains(&expected), "missing logical line {expected:?} after reflow");
        }
    }

    #[test]
    fn proptest_osc7_blocks_remote_hosts_and_accepts_local(
        remote_host in "[a-z][a-z0-9\\-]{2,15}\\.example\\.com",
        path_seg in "[a-z0-9_]{1,12}",
    ) {
        let mut engine = VteGridEngine::new(80, 24);
        engine.grid_mut().set_local_hostname("my-workstation");

        // Host remoto (SSH) deve ser bloqueado.
        let remote_seq = format!("\x1b]7;file://{remote_host}/home/{path_seg}\x07");
        engine.advance_bytes(remote_seq.as_bytes());
        assert_eq!(engine.cwd(), None);

        // Host local explícito e localhost e host vazio devem ser aceitos.
        let local_seq = format!("\x1b]7;file://my-workstation/tmp/{path_seg}\x07");
        engine.advance_bytes(local_seq.as_bytes());
        assert_eq!(engine.cwd(), Some(format!("/tmp/{path_seg}").as_str()));

        let localhost_seq = format!("\x1b]7;file://localhost/var/{path_seg}\x1b\\");
        engine.advance_bytes(localhost_seq.as_bytes());
        assert_eq!(engine.cwd(), Some(format!("/var/{path_seg}").as_str()));

        // Outro host remoto depois de um CWD válido não pode sobrescrever o CWD local.
        engine.advance_bytes(remote_seq.as_bytes());
        assert_eq!(engine.cwd(), Some(format!("/var/{path_seg}").as_str()));
    }

    #[test]
    fn proptest_osc133_extracts_prompts_exit_codes_and_nushell_secondary(
        exit_codes in prop::collection::vec(prop::option::of(-128i32..256i32), 1..15),
    ) {
        let mut engine = VteGridEngine::new(80, 24);
        for (i, code_opt) in exit_codes.iter().enumerate() {
            let is_sec = i % 2 == 1;
            if is_sec {
                engine.advance_bytes(b"\x1b]133;A;k=s\x07");
            } else {
                engine.advance_bytes(b"\x1b]133;A\x07");
            }
            engine.advance_bytes(b"$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n");
            match code_opt {
                Some(code) => {
                    let d = format!("\x1b]133;D;{code}\x07");
                    engine.advance_bytes(d.as_bytes());
                }
                None => engine.advance_bytes(b"\x1b]133;D\x07"),
            }
        }

        let marks = engine.prompt_marks();
        assert_eq!(marks.len(), exit_codes.len() * 4);
        for (i, expected_code) in exit_codes.iter().enumerate() {
            let base = i * 4;
            assert_eq!(marks[base].kind, PromptMarkKind::PromptStart);
            assert_eq!(marks[base].is_secondary, i % 2 == 1);
            assert_eq!(marks[base + 1].kind, PromptMarkKind::InputStart);
            assert_eq!(marks[base + 2].kind, PromptMarkKind::ExecutionStart);
            assert_eq!(
                marks[base + 3].kind,
                PromptMarkKind::CommandFinished { exit_code: *expected_code }
            );
        }
    }
}

#[test]
fn hard_8_mib_scrollback_cap_holds_under_flood() {
    let mut engine = VteGridEngine::new(80, 24);
    assert_eq!(
        engine.grid().max_scrollback_bytes(),
        DEFAULT_MAX_SCROLLBACK_BYTES
    );

    // Gera ~200k linhas (~10-16 MiB sem teto) e verifica teto estrito <= 8 MiB.
    let line = b"0123456789abcdef0123456789abcdef0123456789abcdef\r\n";
    for _ in 0..12_000 {
        // Envia em blocos maiores para acelerar o teste mantendo cobertura real do parser.
        let mut batch = Vec::with_capacity(line.len() * 16);
        for _ in 0..16 {
            batch.extend_from_slice(line);
        }
        engine.advance_bytes(&batch);
        assert!(engine.grid().scrollback_bytes() <= DEFAULT_MAX_SCROLLBACK_BYTES);
    }
    assert!(engine.scrollback_len() > 1000);
    assert!(engine.grid().scrollback_bytes() <= DEFAULT_MAX_SCROLLBACK_BYTES);
    assert_grid_invariants(engine.grid());
}

#[test]
fn osc8_enforces_http_https_mailto_allowlist_and_queries_reply() {
    let mut engine = VteGridEngine::new(80, 24);

    // Allowlist válida
    engine.advance_bytes(b"\x1b]8;id=l1;https://example.com/docs\x07click\x1b]8;;\x07");
    assert_eq!(
        engine.hyperlink_at(0, 0, 0).map(|h| h.uri.as_str()),
        Some("https://example.com/docs")
    );
    assert_eq!(engine.hyperlink_at(0, 5, 0), None);

    // Esquemas bloqueados
    engine.advance_bytes(b"\x1b]8;;file:///etc/passwd\x07bad\x1b]8;;\x07");
    assert_eq!(engine.hyperlink_at(0, 6, 0), None);
    engine.advance_bytes(b"\x1b]8;;javascript:alert(1)\x07bad2\x1b]8;;\x07");
    assert_eq!(engine.hyperlink_at(0, 9, 0), None);

    // Consultas automáticas DA1, DA2 e DSR 6n ("click" + "bad" + "bad2" = 12 cols -> 1-based col 13)
    engine.advance_bytes(b"\x1b[c\x1b[>c\x1b[6n");
    let mut replies = Vec::new();
    engine.drain_responses(&mut replies);
    let reply_str = std::str::from_utf8(&replies).unwrap();
    assert!(reply_str.contains("\x1b[?62;22c"));
    assert!(reply_str.contains("\x1b[>1;10;0c"));
    assert!(reply_str.contains("\x1b[1;13R"));
}
