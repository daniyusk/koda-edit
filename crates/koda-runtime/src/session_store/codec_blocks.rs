//! Serialização e deserialização dos blocos TLV `0x0001 (LAYOUT)` e `0x0002 (TABS)`.

use super::codec::{
    Reader, SessionCodecError, TAB_FLAG_ACTIVE, TAB_FLAG_HAS_PATH, TAB_FLAG_HAS_WAL_UUID,
    TAB_FLAG_PINNED, sanitize_f32, write_str_u16, write_str_u32,
};
use super::{
    SessionBspNode, SessionFold, SessionLayout, SessionSelectionRange, SessionSplitAxis, SessionTab,
};

const MAX_BSP_DEPTH: usize = 64;
const MAX_TABS_PER_SESSION: usize = 4_096;
const MAX_SELECTIONS_PER_TAB: usize = 65_536;
const MAX_FOLDS_PER_TAB: usize = 65_536;
const MAX_PLACEHOLDER_BYTES: usize = 256;

pub(super) fn encode_layout_block(
    layout: &SessionLayout,
    out: &mut Vec<u8>,
) -> Result<(), SessionCodecError> {
    out.push(u8::from(layout.sidebar_present));
    out.push(u8::from(layout.sidebar_visible));
    out.extend_from_slice(&sanitize_f32(layout.sidebar_width_px, 240.0).to_le_bytes());
    out.push(u8::from(layout.bottom_dock_present));
    out.push(u8::from(layout.bottom_dock_visible));
    out.extend_from_slice(&sanitize_f32(layout.bottom_dock_height_px, 240.0).to_le_bytes());
    out.extend_from_slice(&layout.focused_pane_id.to_le_bytes());
    encode_bsp_node(&layout.bsp, 0, out)
}

fn encode_bsp_node(
    node: &SessionBspNode,
    depth: usize,
    out: &mut Vec<u8>,
) -> Result<(), SessionCodecError> {
    if depth >= MAX_BSP_DEPTH {
        return Err(SessionCodecError::CorruptPayload(
            "BSP depth limit exceeded",
        ));
    }
    match node {
        SessionBspNode::Leaf {
            pane_id,
            tab_scroll_x,
        } => {
            out.push(0);
            out.extend_from_slice(&pane_id.to_le_bytes());
            out.extend_from_slice(&sanitize_f32(*tab_scroll_x, 0.0).to_le_bytes());
            Ok(())
        }
        SessionBspNode::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            out.push(1);
            out.push(match axis {
                SessionSplitAxis::Horizontal => 0,
                SessionSplitAxis::Vertical => 1,
            });
            let clamped = sanitize_f32(*ratio, 0.5).clamp(0.05, 0.95);
            out.extend_from_slice(&clamped.to_le_bytes());
            encode_bsp_node(first, depth + 1, out)?;
            encode_bsp_node(second, depth + 1, out)
        }
    }
}

pub(super) fn decode_layout_block(block: &[u8]) -> Result<SessionLayout, SessionCodecError> {
    let mut r = Reader::new(block);
    let sidebar_present = r.read_bool()?;
    let sidebar_visible = r.read_bool()?;
    let sidebar_width_px = r.read_finite_f32(240.0)?;
    let bottom_dock_present = r.read_bool()?;
    let bottom_dock_visible = r.read_bool()?;
    let bottom_dock_height_px = r.read_finite_f32(240.0)?;
    let focused_pane_id = r.read_u64()?;
    let bsp = decode_bsp_node(&mut r, 0)?;
    r.ensure_consumed()?;
    Ok(SessionLayout {
        sidebar_present,
        sidebar_visible,
        sidebar_width_px,
        bottom_dock_present,
        bottom_dock_visible,
        bottom_dock_height_px,
        focused_pane_id,
        bsp,
    })
}

fn decode_bsp_node(r: &mut Reader<'_>, depth: usize) -> Result<SessionBspNode, SessionCodecError> {
    if depth >= MAX_BSP_DEPTH {
        return Err(SessionCodecError::CorruptPayload(
            "BSP depth limit exceeded",
        ));
    }
    match r.read_u8()? {
        0 => {
            let pane_id = r.read_u64()?;
            let tab_scroll_x = r.read_finite_f32(0.0)?.max(0.0);
            Ok(SessionBspNode::Leaf {
                pane_id,
                tab_scroll_x,
            })
        }
        1 => {
            let axis = match r.read_u8()? {
                0 => SessionSplitAxis::Horizontal,
                1 => SessionSplitAxis::Vertical,
                _ => return Err(SessionCodecError::CorruptPayload("invalid split axis")),
            };
            let ratio = r.read_finite_f32(0.5)?.clamp(0.05, 0.95);
            let first = decode_bsp_node(r, depth + 1)?;
            let second = decode_bsp_node(r, depth + 1)?;
            Ok(SessionBspNode::Split {
                axis,
                ratio,
                first: Box::new(first),
                second: Box::new(second),
            })
        }
        _ => Err(SessionCodecError::CorruptPayload("invalid BSP node tag")),
    }
}

pub(super) fn encode_tabs_block(
    tabs: &[SessionTab],
    out: &mut Vec<u8>,
) -> Result<(), SessionCodecError> {
    if tabs.len() > MAX_TABS_PER_SESSION {
        return Err(SessionCodecError::PayloadTooLarge);
    }
    out.extend_from_slice(&(tabs.len() as u32).to_le_bytes());
    for tab in tabs {
        encode_single_tab(tab, out)?;
    }
    Ok(())
}

fn encode_single_tab(tab: &SessionTab, out: &mut Vec<u8>) -> Result<(), SessionCodecError> {
    if tab.selections.len() > MAX_SELECTIONS_PER_TAB || tab.folds.len() > MAX_FOLDS_PER_TAB {
        return Err(SessionCodecError::PayloadTooLarge);
    }

    let mut flags = tab.flags & (TAB_FLAG_ACTIVE | TAB_FLAG_PINNED);
    if tab.path_utf8.is_some() {
        flags |= TAB_FLAG_HAS_PATH;
    }
    if tab.wal_uuid.is_some() {
        flags |= TAB_FLAG_HAS_WAL_UUID;
    }

    out.extend_from_slice(&tab.pane_id.to_le_bytes());
    out.push(flags);

    if let Some(path) = &tab.path_utf8 {
        write_str_u32(out, path)?;
    }
    if let Some(uuid) = &tab.wal_uuid {
        out.extend_from_slice(uuid);
    }

    out.extend_from_slice(&tab.anchor_row.to_le_bytes());
    out.extend_from_slice(
        &sanitize_f32(tab.subpixel_offset_px, 0.0)
            .max(0.0)
            .to_le_bytes(),
    );
    out.extend_from_slice(&sanitize_f32(tab.scroll_x, 0.0).max(0.0).to_le_bytes());

    let primary_idx = if tab.selections.is_empty() {
        0
    } else {
        (tab.primary_selection_idx as usize).min(tab.selections.len() - 1) as u32
    };
    out.extend_from_slice(&primary_idx.to_le_bytes());
    out.extend_from_slice(&(tab.selections.len() as u32).to_le_bytes());
    for sel in &tab.selections {
        out.extend_from_slice(&sel.anchor.to_le_bytes());
        out.extend_from_slice(&sel.head.to_le_bytes());
    }

    out.extend_from_slice(&(tab.folds.len() as u32).to_le_bytes());
    for fold in &tab.folds {
        out.extend_from_slice(&fold.start.to_le_bytes());
        out.extend_from_slice(&fold.end.to_le_bytes());
        let ph = if fold.placeholder.len() <= MAX_PLACEHOLDER_BYTES {
            fold.placeholder.as_str()
        } else {
            ""
        };
        write_str_u16(out, ph)?;
    }
    Ok(())
}

pub(super) fn decode_tabs_block(block: &[u8]) -> Result<Vec<SessionTab>, SessionCodecError> {
    let mut r = Reader::new(block);
    let count = r.read_u32()? as usize;
    if count > MAX_TABS_PER_SESSION {
        return Err(SessionCodecError::CorruptPayload("excessive tab count"));
    }
    let mut tabs = Vec::with_capacity(count);
    for _ in 0..count {
        tabs.push(decode_single_tab(&mut r)?);
    }
    r.ensure_consumed()?;
    Ok(tabs)
}

fn decode_single_tab(r: &mut Reader<'_>) -> Result<SessionTab, SessionCodecError> {
    let pane_id = r.read_u64()?;
    let flags = r.read_u8()?;
    let path_utf8 = if (flags & TAB_FLAG_HAS_PATH) != 0 {
        Some(r.read_str_u32()?)
    } else {
        None
    };
    let wal_uuid = if (flags & TAB_FLAG_HAS_WAL_UUID) != 0 {
        Some(r.read_bytes_16()?)
    } else {
        None
    };

    let anchor_row = r.read_u64()?;
    let subpixel_offset_px = r.read_finite_f32(0.0)?.max(0.0);
    let scroll_x = r.read_finite_f32(0.0)?.max(0.0);

    let primary_selection_idx = r.read_u32()?;
    let sel_count = r.read_u32()? as usize;
    if sel_count > MAX_SELECTIONS_PER_TAB {
        return Err(SessionCodecError::CorruptPayload(
            "excessive selection count",
        ));
    }
    if sel_count > 0 && primary_selection_idx as usize >= sel_count {
        return Err(SessionCodecError::CorruptPayload(
            "primary selection index out of range",
        ));
    }
    let mut selections = Vec::with_capacity(sel_count);
    for _ in 0..sel_count {
        selections.push(SessionSelectionRange {
            anchor: r.read_u64()?,
            head: r.read_u64()?,
        });
    }

    let fold_count = r.read_u32()? as usize;
    if fold_count > MAX_FOLDS_PER_TAB {
        return Err(SessionCodecError::CorruptPayload("excessive fold count"));
    }
    let mut folds = Vec::with_capacity(fold_count);
    for _ in 0..fold_count {
        let start = r.read_u64()?;
        let end = r.read_u64()?;
        let placeholder = r.read_str_u16(MAX_PLACEHOLDER_BYTES)?;
        folds.push(SessionFold {
            start,
            end,
            placeholder,
        });
    }

    Ok(SessionTab {
        pane_id,
        flags: flags & (TAB_FLAG_ACTIVE | TAB_FLAG_PINNED),
        path_utf8,
        wal_uuid,
        anchor_row,
        subpixel_offset_px,
        scroll_x,
        primary_selection_idx,
        selections,
        folds,
    })
}
