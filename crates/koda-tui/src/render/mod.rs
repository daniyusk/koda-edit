//! Motor de renderização em grade de células (24 B `Copy`), fusão de bordas e diff coalescido.

pub mod bottom_panel;
pub mod boxes;
pub mod cell_grid;
pub mod color;
pub mod diff;
mod extensions_panel;
pub(crate) mod menu;
pub mod projector;
pub mod scm_panel;
pub mod search_panel;
pub mod settings_page;

pub use boxes::{BoxMaskGrid, dir, mask_to_box_char};
pub use cell_grid::{CellFlags, CellGrid, CellStyle, PackedColor, ScreenCell};
pub use color::{blend_over, rgb_to_ansi16, rgb_to_xterm256};
pub use diff::CellDiffRenderer;
pub use projector::{FrameProjector, ProjectionOutput};

#[cfg(test)]
mod tests {
    use koda_core::{
        EditorCore, MiniInputVisual, OverlayFrame, PickerItemVisual, PickerKind,
        PickerOverlayFrame, Rect, RenderFrame, Rgba8, Style, StyleAttrs,
    };
    use koda_text::MonospaceMeasurer;

    use super::*;
    use crate::probe::{ResolvedColorMode, TerminalCapabilities};

    fn test_caps(undercurl: bool, color_mode: ResolvedColorMode) -> TerminalCapabilities {
        TerminalCapabilities {
            kitty_flags: 5,
            synchronized_output: true,
            grapheme_clustering: true,
            osc5522_supported: false,
            undercurl,
            color_mode,
            osc52_tmux_dcs: false,
            xtversion: Some("test-term".to_owned()),
            da1_received: true,
            is_ssh: false,
        }
    }

    #[test]
    fn cell_size_is_exact_24_bytes_and_copy() {
        assert_eq!(std::mem::size_of::<ScreenCell>(), 24);
        let c1 = ScreenCell::blank(PackedColor::DEFAULT, PackedColor::DEFAULT);
        let c2 = c1; // Copy
        assert_eq!(c1, c2);
    }

    #[test]
    fn wide_char_orphan_cleanup_right_clip_and_overflow_arena_reuse() {
        let mut grid = CellGrid::new(10, 2);
        let style = CellStyle {
            fg: PackedColor::rgb(255, 255, 255),
            bg: PackedColor::rgb(0, 0, 0),
            ul: PackedColor::DEFAULT,
            flags: CellFlags::empty(),
        };

        // Wide char CJK em (2, 0) ocupa colunas 2 e 3 (CONTINUATION).
        let adv = grid.set_grapheme(2, 0, "漢", 2, 10, style);
        assert_eq!(adv, 2);
        assert!(grid.cell(2, 0).unwrap().flags.contains(CellFlags::WIDE));
        assert!(
            grid.cell(2, 0)
                .unwrap()
                .flags
                .contains(CellFlags::COMPLEX_GRAPHEME)
        );
        assert!(
            grid.cell(3, 0)
                .unwrap()
                .flags
                .contains(CellFlags::CONTINUATION)
        );
        assert_eq!(grid.cell_str(grid.cell(2, 0).unwrap()), "漢");

        // Sobrescrever apenas a coluna CONTINUATION (3, 0) limpa a metade esquerda (2, 0).
        grid.set_grapheme(3, 0, "x", 1, 10, style);
        assert_eq!(grid.cell_str(grid.cell(2, 0).unwrap()), " ");
        assert!(!grid.cell(2, 0).unwrap().flags.contains(CellFlags::WIDE));
        assert_eq!(grid.cell_str(grid.cell(3, 0).unwrap()), "x");

        // Recoloca wide char em (2, 0) e sobrescreve (2, 0): deve limpar CONTINUATION em (3, 0).
        grid.set_grapheme(2, 0, "漢", 2, 10, style);
        grid.set_grapheme(2, 0, "y", 1, 10, style);
        assert_eq!(grid.cell_str(grid.cell(2, 0).unwrap()), "y");
        assert!(
            !grid
                .cell(3, 0)
                .unwrap()
                .flags
                .contains(CellFlags::CONTINUATION)
        );
        assert_eq!(grid.cell_str(grid.cell(3, 0).unwrap()), " ");

        // Wide char na borda direita do clip rect [0, 5) em col=4 não cabe (precisa 4 e 5).
        let clip_adv = grid.set_grapheme(4, 0, "漢", 2, 5, style);
        assert_eq!(clip_adv, 1);
        assert_eq!(grid.cell_str(grid.cell(4, 0).unwrap()), " ");
        assert!(!grid.cell(4, 0).unwrap().flags.contains(CellFlags::WIDE));

        // Grafema > 8 bytes (ZWJ emoji composto) vai para overflow_arena reutilizada.
        let family = "👨\u{200D}👩\u{200D}👧\u{200D}👦";
        assert!(family.len() > 8);
        grid.set_grapheme(0, 1, family, 2, 10, style);
        assert!(grid.cell(0, 1).unwrap().is_overflow());
        assert_eq!(grid.cell_str(grid.cell(0, 1).unwrap()), family);
        let used = grid.overflow_bytes();
        assert_eq!(used, family.len());

        // Limpar o grid reinicia overflow_arena sem encolher capacidade.
        grid.clear(PackedColor::rgb(0, 0, 0));
        assert_eq!(grid.overflow_bytes(), 0);
    }

    #[test]
    fn box_mask_grid_fuses_dividers_into_t_junctions_and_crosses() {
        let mut boxes = BoxMaskGrid::default();
        boxes.reset(10, 5);
        // Linha vertical em x=4, y=0..5
        boxes.add_divider_rect(Rect::new(4.0, 0.0, 1.0, 5.0));
        // Linha horizontal cruzando em y=2, x=0..10
        boxes.add_divider_rect(Rect::new(0.0, 2.0, 10.0, 1.0));
        // Linha horizontal terminando à esquerda de x=8, y=4 -> cria junção se vertical existir
        boxes.add_divider_rect(Rect::new(8.0, 0.0, 1.0, 5.0));
        boxes.add_divider_rect(Rect::new(5.0, 4.0, 3.0, 1.0));
        boxes.fuse_adjacent_junctions();

        let idx = |c: usize, r: usize| r * 10 + c;
        let s = boxes.as_slice();
        assert_eq!(mask_to_box_char(s[idx(4, 0)]), Some('│'));
        assert_eq!(mask_to_box_char(s[idx(0, 2)]), Some('─'));
        assert_eq!(mask_to_box_char(s[idx(4, 2)]), Some('┼'));
        assert_eq!(mask_to_box_char(s[idx(8, 2)]), Some('┼'));
        assert_eq!(mask_to_box_char(s[idx(8, 4)]), Some('┤'));
    }

    #[test]
    fn rgb_to_xterm256_quantizer_hits_cube_and_grayscale_cleanly() {
        assert_eq!(rgb_to_xterm256(0, 0, 0), 16);
        assert_eq!(rgb_to_xterm256(255, 255, 255), 231);
        assert_eq!(rgb_to_xterm256(255, 0, 0), 196);
        assert_eq!(rgb_to_xterm256(0, 255, 0), 46);
        assert_eq!(rgb_to_xterm256(0, 0, 255), 21);
        // Tom intermediário de cinza deve cair na rampa 232..=255
        let gray = rgb_to_xterm256(128, 128, 128);
        assert!((232..=255).contains(&gray));
    }

    #[test]
    fn diff_renderer_emits_decset_2026_undercurl_and_complex_grapheme_cup() {
        let mut front = CellGrid::new(12, 2);
        let mut back = CellGrid::new(12, 2);
        back.clear(PackedColor::rgb(20, 20, 30));

        // Célula com undercurl vermelho e grafema complexo (emoji wide) seguido de 'Z'
        let uc_style = CellStyle {
            fg: PackedColor::rgb(220, 220, 220),
            bg: PackedColor::rgb(20, 20, 30),
            ul: PackedColor::rgb(255, 40, 40),
            flags: CellFlags::UNDERCURL | CellFlags::BOLD,
        };
        back.set_grapheme(1, 0, "🦀", 2, 12, uc_style);
        back.set_grapheme(
            3,
            0,
            "Z",
            1,
            12,
            CellStyle {
                fg: PackedColor::rgb(220, 220, 220),
                bg: PackedColor::rgb(20, 20, 30),
                ul: PackedColor::DEFAULT,
                flags: CellFlags::empty(),
            },
        );

        let mut renderer = CellDiffRenderer::new();
        let caps = test_caps(true, ResolvedColorMode::Truecolor);
        let out = std::str::from_utf8(renderer.build_diff_bytes(
            &mut front,
            &back,
            &caps,
            Some((3, 0)),
            true,
            true,
        ))
        .unwrap();

        assert!(out.starts_with("\x1b[?2026h"));
        assert!(out.ends_with("\x1b[?2026l"));
        assert!(out.contains("\x1b[4:3m"));
        assert!(out.contains("\x1b[58:2::255:40:40m"));
        assert!(out.contains("\x1b[1;4H")); // CUP forçado na col 3 (1-based: 4) após COMPLEX_GRAPHEME!
        assert!(out.contains("\x1b[59")); // Reset da cor de undercurl

        // Fallback sem undercurl nativo emite CSI 4 m sem 4:3 / 58:2
        let mut front_fb = CellGrid::new(12, 2);
        let caps_fb = test_caps(false, ResolvedColorMode::Color256);
        let out_fb = std::str::from_utf8(renderer.build_diff_bytes(
            &mut front_fb,
            &back,
            &caps_fb,
            None,
            false,
            false,
        ))
        .unwrap();
        assert!(!out_fb.contains("4:3"));
        assert!(!out_fb.contains("58:2::"));
        assert!(out_fb.contains("38;5;"));
        assert!(out_fb.contains(";4;"));
    }

    #[test]
    fn projector_renders_editor_core_frame_without_errors() {
        let mut editor = EditorCore::new();
        editor.configure_tui_cell_metrics();
        let measurer = MonospaceMeasurer::terminal(4);
        let frame = editor.build_render_frame((80.0, 24.0), &measurer);

        let mut grid = CellGrid::new(80, 24);
        let mut projector = FrameProjector::new();
        let out = projector.project(&frame, &mut grid, 4);
        assert!(out.primary_cursor.is_some());

        // Frame sintético com overlay Picker verifica zero pânico em Z-order.
        let custom = RenderFrame {
            viewport_px: (40.0, 12.0),
            clear_color: Rgba8::rgb(16, 16, 20),
            overlays: vec![OverlayFrame::Picker(PickerOverlayFrame {
                kind: PickerKind::CommandPalette,
                bounds: Rect::new(2.0, 1.0, 36.0, 8.0),
                bg: Rgba8::rgb(30, 30, 40),
                border_color: Rgba8::rgb(100, 120, 200),
                input: MiniInputVisual {
                    box_rect: Rect::new(3.0, 2.0, 34.0, 1.0),
                    text_rect: Rect::new(3.0, 2.0, 34.0, 1.0),
                    text: "open".into(),
                    placeholder: "".into(),
                    cursor_rect: Some(Rect::new(7.0, 2.0, 1.0, 1.0)),
                    selection_rect: None,
                    is_focused: true,
                    bg: Rgba8::rgb(20, 20, 28),
                    border_color: Rgba8::rgb(100, 120, 200),
                    fg: Rgba8::rgb(240, 240, 240),
                    placeholder_fg: Rgba8::rgb(120, 120, 130),
                    cursor_color: Rgba8::rgb(255, 255, 255),
                    selection_color: Rgba8::rgb(60, 80, 120),
                },
                status_text: "1 / 1".into(),
                status_rect: Rect::new(3.0, 3.0, 34.0, 1.0),
                status_fg: Rgba8::rgb(150, 150, 160),
                items: vec![PickerItemVisual {
                    index: 0,
                    rect: Rect::new(3.0, 4.0, 34.0, 1.0),
                    label: "Open File".into(),
                    detail: Some("Ctrl+O".into()),
                    match_indices: vec![0, 1],
                    is_selected: true,
                    bg: Some(Rgba8::rgb(50, 60, 90)),
                    fg: Rgba8::rgb(230, 230, 240),
                    match_fg: Rgba8::rgb(120, 200, 255),
                    detail_fg: Rgba8::rgb(160, 160, 170),
                }],
            })],
            ..Default::default()
        };
        let out2 = projector.project(&custom, &mut grid, 4);
        assert_eq!(out2.primary_cursor, Some((7, 2)));
        let _ = Style::default();
        let _ = StyleAttrs::empty();
    }
}
