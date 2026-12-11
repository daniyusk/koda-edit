//! Projeção visual zero-alocação do terminal integrado nos mesmos **2 draw calls** GPU
//! (`QuadInstance` 32 B com coalescência horizontal RLE + `GlyphInstance` 32 B).

use koda_core::{
    BottomDockFrame, CellFlags, Rect, Rgba8, ScreenCell, TermPaneRenderFrame, TerminalCursorShape,
    chrome_layout::ChromeMetrics,
};

use crate::primitives::QuadInstance;
use crate::scene::{
    BASE_UNDERCURL_HEIGHT_PX, BASE_UNDERCURL_STROKE_PX, BASE_UNDERCURL_WAVELENGTH_PX,
    CURSOR_CORNER_RADIUS_PX, SELECTION_CORNER_RADIUS_PX, SceneBuilder, clip_rect,
    compute_baseline_y,
};
use crate::text::{FontStyleKey, TextSystem};

impl SceneBuilder {
    /// Emite o [`BottomDockFrame`] (divisor, barra de abas e grade de células do terminal).
    pub(crate) fn emit_bottom_dock(
        &mut self,
        dock: &BottomDockFrame,
        chrome: &ChromeMetrics,
        divider_color: Rgba8,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        if !dock.divider_rect.is_empty() {
            self.quads.push(QuadInstance::solid(
                dock.divider_rect.x,
                dock.divider_rect.y,
                dock.divider_rect.width,
                dock.divider_rect.height,
                divider_color,
            ));
        }
        if let Some(ref search_panel) = dock.search_panel {
            self.emit_workspace_search_panel(search_panel, chrome, text, subpixel_lcd, false);
        } else {
            self.emit_tab_bar(&dock.tab_bar, chrome, text, subpixel_lcd);
            if let Some(ref terminal) = dock.terminal {
                self.emit_term_pane(terminal, text, subpixel_lcd);
            }
        }
    }

    /// Projeta [`TermPaneRenderFrame`] nos exatamente 2 draw calls GPU usando
    /// coalescência horizontal RLE para fundos contíguos e zero alocações na heap.
    pub(crate) fn emit_term_pane(
        &mut self,
        term: &TermPaneRenderFrame,
        text: &mut TextSystem,
        subpixel_lcd: bool,
    ) {
        if term.bounds.is_empty() {
            return;
        }

        // 1. Limpa toda a área do painel (incluindo margens) com o fundo padrão.
        self.quads.push(QuadInstance::solid(
            term.bounds.x,
            term.bounds.y,
            term.bounds.width,
            term.bounds.height,
            term.background,
        ));

        let cols = usize::from(term.cols);
        let rows = usize::from(term.rows);
        if cols == 0 || rows == 0 || term.cells.is_empty() || term.content_rect.is_empty() {
            return;
        }

        let cell_w = term.cell_width_px.max(1.0);
        let cell_h = term.cell_height_px.max(1.0);
        let clip = term.content_rect;
        let metrics = text.metrics();
        let sf = self.scale_factor.max(1.0);
        let wavelength_px = BASE_UNDERCURL_WAVELENGTH_PX * sf;
        let stroke_px = (BASE_UNDERCURL_STROKE_PX * sf).max(1.0);
        let curl_h = (BASE_UNDERCURL_HEIGHT_PX * sf).ceil().max(4.0);

        // 2. Fundos de célula coalescidos horizontalmente (RLE por linha).
        for r in 0..rows {
            let row_y = clip.y + (r as f32) * cell_h;
            if row_y >= clip.bottom() {
                break;
            }
            let row_slice = &term.cells[r * cols..((r + 1) * cols).min(term.cells.len())];
            let mut run_start_col: Option<usize> = None;
            let mut run_bg = term.background;

            for (c, cell) in row_slice.iter().enumerate() {
                let (_, bg) = resolve_term_cell_colors(*cell, term.default_fg, term.background);
                if bg == term.background {
                    if let Some(sc) = run_start_col.take() {
                        self.push_clipped_solid_run(clip, sc, c, row_y, cell_w, cell_h, run_bg);
                    }
                } else {
                    match run_start_col {
                        Some(sc) if run_bg != bg => {
                            self.push_clipped_solid_run(clip, sc, c, row_y, cell_w, cell_h, run_bg);
                            run_start_col = Some(c);
                            run_bg = bg;
                        }
                        None => {
                            run_start_col = Some(c);
                            run_bg = bg;
                        }
                        Some(_) => {}
                    }
                }
            }
            if let Some(sc) = run_start_col {
                self.push_clipped_solid_run(
                    clip,
                    sc,
                    row_slice.len(),
                    row_y,
                    cell_w,
                    cell_h,
                    run_bg,
                );
            }
        }

        // 3. Ocorrências da busca em Copy Mode (`/`).
        for &(row, c0, c1, is_current) in &term.search_match_ranges {
            let color = if is_current {
                term.search_current_bg
            } else {
                term.search_match_bg
            };
            let raw = Rect::new(
                clip.x + f32::from(c0) * cell_w,
                clip.y + f32::from(row) * cell_h,
                f32::from(c1.saturating_sub(c0)) * cell_w,
                cell_h,
            );
            if let Some(clipped) = clip_rect(raw, clip) {
                self.quads.push(QuadInstance::rounded(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    color,
                    SELECTION_CORNER_RADIUS_PX,
                ));
            }
        }

        // 4. Seleções (mouse / Copy Mode).
        for &(row, c0, c1) in &term.selection_ranges {
            let raw = Rect::new(
                clip.x + f32::from(c0) * cell_w,
                clip.y + f32::from(row) * cell_h,
                f32::from(c1.saturating_sub(c0)) * cell_w,
                cell_h,
            );
            if let Some(clipped) = clip_rect(raw, clip) {
                self.quads.push(QuadInstance::rounded(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    term.selection_bg,
                    SELECTION_CORNER_RADIUS_PX,
                ));
            }
        }

        // 5. Sublinhado de link (`OSC 8` ou `arquivo:linha`) sob `Ctrl+Hover`.
        if let Some((row, c0, c1)) = term.hovered_link_span
            && c1 > c0
        {
            let row_y = clip.y + f32::from(row) * cell_h;
            let baseline_y = compute_baseline_y(row_y, cell_h, metrics.ascent, metrics.descent);
            let ul_y = (baseline_y + metrics.underline_offset).min(row_y + cell_h - 1.0);
            let raw = Rect::new(
                clip.x + f32::from(c0) * cell_w,
                ul_y,
                f32::from(c1 - c0) * cell_w,
                metrics.stroke_size.max(1.5),
            );
            if let Some(clipped) = clip_rect(raw, clip) {
                self.quads.push(QuadInstance::solid(
                    clipped.x,
                    clipped.y,
                    clipped.width,
                    clipped.height,
                    term.link_color,
                ));
            }
        }

        // 6. Cursor do terminal / Copy Mode (antes dos glifos para preservar legibilidade do caractere sob bloco).
        if let Some((cur_col, cur_row, shape)) = term.cursor
            && (term.is_copy_mode || !term.is_focused || self.cursor_visible)
        {
            let cx = clip.x + f32::from(cur_col) * cell_w;
            let cy = clip.y + f32::from(cur_row) * cell_h;
            let raw_cursor = match shape {
                TerminalCursorShape::Block | TerminalCursorShape::BlinkingBlock => {
                    Rect::new(cx, cy, cell_w, cell_h)
                }
                TerminalCursorShape::Underline | TerminalCursorShape::BlinkingUnderline => {
                    let h = (2.0 * sf).round().max(2.0);
                    Rect::new(cx, (cy + cell_h - h).max(cy), cell_w, h)
                }
                TerminalCursorShape::Bar | TerminalCursorShape::BlinkingBar => {
                    let w = (2.0 * sf).round().max(2.0);
                    Rect::new(cx, cy, w, cell_h)
                }
            };
            if let Some(clipped) = clip_rect(raw_cursor, clip) {
                if !term.is_focused
                    && matches!(
                        shape,
                        TerminalCursorShape::Block | TerminalCursorShape::BlinkingBlock
                    )
                {
                    self.quads.push(QuadInstance::bordered(
                        [clipped.x, clipped.y, clipped.width, clipped.height],
                        Rgba8::TRANSPARENT,
                        term.cursor_color,
                        1.0,
                        CURSOR_CORNER_RADIUS_PX,
                    ));
                } else {
                    let mut fill = term.cursor_color;
                    if matches!(
                        shape,
                        TerminalCursorShape::Block | TerminalCursorShape::BlinkingBlock
                    ) {
                        fill.a = fill.a.min(185);
                    }
                    self.quads.push(QuadInstance::rounded(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        fill,
                        CURSOR_CORNER_RADIUS_PX,
                    ));
                }
            }
        }

        // 7. Decorações (RLE) + glifos do grid no Pass 2 sem alocações na heap.
        for r in 0..rows {
            let row_y = clip.y + (r as f32) * cell_h;
            if row_y >= clip.bottom() {
                break;
            }
            let baseline_y = compute_baseline_y(row_y, cell_h, metrics.ascent, metrics.descent);
            let row_slice = &term.cells[r * cols..((r + 1) * cols).min(term.cells.len())];

            // 7a. Decorações coalescidas (UNDERLINE / UNDERCURL / STRIKE).
            self.emit_row_decorations_rle(
                row_slice,
                row_y,
                baseline_y,
                cell_w,
                cell_h,
                clip,
                term.default_fg,
                term.background,
                metrics.underline_offset,
                metrics.ascent,
                metrics.stroke_size,
                wavelength_px,
                stroke_px,
                curl_h,
            );

            // 7b. Glifos em grade alinhada coluna a coluna.
            for (c, &cell) in row_slice.iter().enumerate() {
                if cell.flags.contains(CellFlags::CONTINUATION) {
                    continue;
                }
                let text_slice = cell_utf8_slice(&cell, &term.overflow_arena);
                if text_slice.is_empty() || text_slice == " " {
                    continue;
                }
                let (mut fg, _) = resolve_term_cell_colors(cell, term.default_fg, term.background);
                if cell.flags.contains(CellFlags::DIM) {
                    fg.a = ((u16::from(fg.a) * 165) / 255) as u8;
                }
                let style_key = FontStyleKey {
                    bold: cell.flags.contains(CellFlags::BOLD),
                    italic: cell.flags.contains(CellFlags::ITALIC),
                };
                text.shape_cell_into(text_slice, style_key, &mut self.shaped_scratch);
                let cell_x = clip.x + (c as f32) * cell_w;
                self.emit_shaped_glyphs(cell_x, baseline_y, fg, clip, text, subpixel_lcd, true);
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn push_clipped_solid_run(
        &mut self,
        clip: Rect,
        start_col: usize,
        end_col_excl: usize,
        row_y: f32,
        cell_w: f32,
        cell_h: f32,
        color: Rgba8,
    ) {
        if end_col_excl <= start_col {
            return;
        }
        let raw = Rect::new(
            clip.x + (start_col as f32) * cell_w,
            row_y,
            ((end_col_excl - start_col) as f32) * cell_w,
            cell_h,
        );
        if let Some(clipped) = clip_rect(raw, clip) {
            self.quads.push(QuadInstance::solid(
                clipped.x,
                clipped.y,
                clipped.width,
                clipped.height,
                color,
            ));
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn emit_row_decorations_rle(
        &mut self,
        row_slice: &[ScreenCell],
        row_y: f32,
        baseline_y: f32,
        cell_w: f32,
        cell_h: f32,
        clip: Rect,
        default_fg: Rgba8,
        default_bg: Rgba8,
        underline_offset: f32,
        ascent: f32,
        stroke_size: f32,
        wavelength_px: f32,
        curl_stroke_px: f32,
        curl_h: f32,
    ) {
        let mut c = 0usize;
        while c < row_slice.len() {
            let cell = row_slice[c];
            let has_ul = cell.flags.contains(CellFlags::UNDERLINE);
            let has_curl = cell.flags.contains(CellFlags::UNDERCURL);
            let has_strike = cell.flags.contains(CellFlags::STRIKE);
            if !has_ul && !has_curl && !has_strike {
                c += 1;
                continue;
            }
            let (fg, _) = resolve_term_cell_colors(cell, default_fg, default_bg);
            let dec_color = cell.ul.to_rgb().map_or(fg, |(r, g, b)| Rgba8::rgb(r, g, b));
            let deco_bits = cell.flags.bits()
                & (CellFlags::UNDERLINE | CellFlags::UNDERCURL | CellFlags::STRIKE).bits();
            let mut end = c + 1;
            while end < row_slice.len() {
                let next = row_slice[end];
                let next_bits = next.flags.bits()
                    & (CellFlags::UNDERLINE | CellFlags::UNDERCURL | CellFlags::STRIKE).bits();
                if next_bits != deco_bits {
                    break;
                }
                let (next_fg, _) = resolve_term_cell_colors(next, default_fg, default_bg);
                let next_col = next
                    .ul
                    .to_rgb()
                    .map_or(next_fg, |(r, g, b)| Rgba8::rgb(r, g, b));
                if next_col != dec_color {
                    break;
                }
                end += 1;
            }

            let rx = clip.x + (c as f32) * cell_w;
            let rw = ((end - c) as f32) * cell_w;
            if has_curl {
                let max_y = (row_y + cell_h - curl_h).max(row_y);
                let curl_y = (baseline_y + underline_offset - 0.5).min(max_y);
                let raw = Rect::new(rx, curl_y, rw, curl_h);
                if let Some(clipped) = clip_rect(raw, clip) {
                    self.quads.push(QuadInstance::undercurl(
                        [clipped.x, clipped.y, clipped.width, clipped.height],
                        dec_color,
                        wavelength_px,
                        curl_stroke_px,
                        (clipped.x - raw.x).max(0.0),
                    ));
                }
            } else if has_ul {
                let ul_y = (baseline_y + underline_offset).min(row_y + cell_h - 1.0);
                if let Some(clipped) =
                    clip_rect(Rect::new(rx, ul_y, rw, stroke_size.max(1.0)), clip)
                {
                    self.quads.push(QuadInstance::solid(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        dec_color,
                    ));
                }
            }
            if has_strike {
                let st_y = baseline_y - ascent * 0.35;
                if let Some(clipped) =
                    clip_rect(Rect::new(rx, st_y, rw, stroke_size.max(1.0)), clip)
                {
                    self.quads.push(QuadInstance::solid(
                        clipped.x,
                        clipped.y,
                        clipped.width,
                        clipped.height,
                        fg,
                    ));
                }
            }
            c = end;
        }
    }
}

#[inline]
fn resolve_term_cell_colors(
    cell: ScreenCell,
    default_fg: Rgba8,
    default_bg: Rgba8,
) -> (Rgba8, Rgba8) {
    let fg = cell
        .fg
        .to_rgb()
        .map_or(default_fg, |(r, g, b)| Rgba8::rgb(r, g, b));
    let bg = cell
        .bg
        .to_rgb()
        .map_or(default_bg, |(r, g, b)| Rgba8::rgb(r, g, b));
    if cell.flags.contains(CellFlags::REVERSE) {
        (bg, fg)
    } else {
        (fg, bg)
    }
}

#[inline]
fn cell_utf8_slice<'a>(cell: &'a ScreenCell, overflow_arena: &'a [u8]) -> &'a str {
    let bytes = if cell.is_overflow() {
        let (off, len) = cell.overflow_range();
        overflow_arena.get(off..off + len).unwrap_or(b"")
    } else {
        let len = usize::from(cell.inline_len).min(8);
        &cell.inline_utf8[..len]
    };
    std::str::from_utf8(bytes).unwrap_or("")
}
