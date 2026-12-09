//! Tradução de eventos de mouse SGR (`1000` + `1002` + `1006`, e `1003` opcional)
//! para [`koda_core::InputEvent`] em coordenadas lógicas `1.0 × 1.0`.

use koda_core::{InputEvent, Modifiers};
use termina::event::{Modifiers as TermModifiers, MouseButton, MouseEvent, MouseEventKind};

/// Sequência base de ativação do mouse SGR (`1000` cliques + `1002` drag + `1006` SGR).
pub const ENABLE_MOUSE_BASE: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h";

/// Sequência adicional para rastrear movimento sem botão (`1003`, apenas se `tui.mouse_hover = true`).
pub const ENABLE_MOUSE_HOVER: &[u8] = b"\x1b[?1003h";

/// Passos inteiros de linhas roladas por degrau da roda do mouse em modo TUI,
/// mantendo `anchor_row: u64` inteiro sem acumular subpixel.
pub const MOUSE_SCROLL_LINES: f64 = 3.0;

/// Converte um [`MouseEvent`] (já em coordenadas 0-based `Cx - 1, Cy - 1`) para
/// [`koda_core::InputEvent`] em células lógicas `1.0 × 1.0` com `timestamp_ms` monotônico.
#[must_use]
pub fn translate_mouse_event(
    mouse: MouseEvent,
    timestamp_ms: u64,
    mouse_hover_enabled: bool,
) -> Option<InputEvent> {
    let x = f32::from(mouse.column);
    let y = f32::from(mouse.row);
    let mods = translate_term_modifiers(mouse.modifiers);

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => Some(InputEvent::PointerDown {
            x,
            y,
            mods,
            timestamp_ms,
        }),
        MouseEventKind::Drag(MouseButton::Left) => Some(InputEvent::PointerDrag { x, y }),
        MouseEventKind::Up(MouseButton::Left) => Some(InputEvent::PointerUp { x, y }),
        MouseEventKind::Down(MouseButton::Right) => Some(InputEvent::ContextMenu { x, y }),
        MouseEventKind::Moved if mouse_hover_enabled => Some(InputEvent::PointerMove { x, y }),
        MouseEventKind::ScrollUp => Some(InputEvent::Scroll {
            dx: 0.0,
            dy: -MOUSE_SCROLL_LINES,
            in_pixels: false,
        }),
        MouseEventKind::ScrollDown => Some(InputEvent::Scroll {
            dx: 0.0,
            dy: MOUSE_SCROLL_LINES,
            in_pixels: false,
        }),
        MouseEventKind::ScrollLeft => Some(InputEvent::Scroll {
            dx: -4.0,
            dy: 0.0,
            in_pixels: false,
        }),
        MouseEventKind::ScrollRight => Some(InputEvent::Scroll {
            dx: 4.0,
            dy: 0.0,
            in_pixels: false,
        }),
        _ => None,
    }
}

#[inline]
pub(crate) fn translate_term_modifiers(mods: TermModifiers) -> Modifiers {
    let mut out = Modifiers::empty();
    if mods.contains(TermModifiers::SHIFT) {
        out |= Modifiers::SHIFT;
    }
    if mods.contains(TermModifiers::CONTROL) {
        out |= Modifiers::CTRL;
    }
    if mods.contains(TermModifiers::ALT) || mods.contains(TermModifiers::META) {
        out |= Modifiers::ALT;
    }
    if mods.contains(TermModifiers::SUPER) {
        out |= Modifiers::SUPER;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use termina::{Event, Parser};

    #[test]
    fn sgr_mouse_maps_1_based_cells_to_zero_based_logical_coords_and_integer_scroll() {
        let mut parser = Parser::default();
        // SGR press botão esquerdo em (10, 5) 1-based -> (9.0, 4.0) 0-based; drag -> (12.0, 6.0); release; scroll.
        parser.parse(
            b"\x1b[<0;10;5M\x1b[<32;13;7M\x1b[<0;13;7m\x1b[<64;5;5M\x1b[<65;5;5M\x1b[<35;8;9M",
            false,
        );

        let mut out = Vec::new();
        while let Some(ev) = parser.pop() {
            if let Event::Mouse(m) = ev
                && let Some(mapped) = translate_mouse_event(m, 42, true)
            {
                out.push(mapped);
            }
        }

        assert_eq!(out.len(), 6);
        assert_eq!(
            out[0],
            InputEvent::PointerDown {
                x: 9.0,
                y: 4.0,
                mods: Modifiers::empty(),
                timestamp_ms: 42,
            }
        );
        assert_eq!(out[1], InputEvent::PointerDrag { x: 12.0, y: 6.0 });
        assert_eq!(out[2], InputEvent::PointerUp { x: 12.0, y: 6.0 });
        assert_eq!(
            out[3],
            InputEvent::Scroll {
                dx: 0.0,
                dy: -MOUSE_SCROLL_LINES,
                in_pixels: false,
            }
        );
        assert_eq!(
            out[4],
            InputEvent::Scroll {
                dx: 0.0,
                dy: MOUSE_SCROLL_LINES,
                in_pixels: false,
            }
        );
        assert_eq!(out[5], InputEvent::PointerMove { x: 7.0, y: 8.0 });
    }
}
