//! Conversão pura entre tipos de sessão do núcleo (`koda_core::session_types`) e o
//! armazenamento binário `KODASESS v1` + histórico recente (`crate::session_store`).

use std::path::PathBuf;

use koda_core::{
    RecentWorkspaceItem, SessionBspNodeData, SessionFindHistoryData, SessionFoldData,
    SessionLayoutData, SessionSnapshotData, SessionTabData, SplitAxis, VerticalScroll,
};

use crate::session_store::{
    RecentWorkspaceEntry, SessionBspNode, SessionFindHistory, SessionFold, SessionLayout,
    SessionRecord, SessionSelectionRange, SessionSplitAxis, SessionTab, TAB_FLAG_ACTIVE,
    TAB_FLAG_PINNED,
};

pub(crate) fn snapshot_to_record(snapshot: SessionSnapshotData) -> SessionRecord {
    SessionRecord {
        flags: snapshot.flags,
        layout: snapshot.layout.map(layout_to_store),
        tabs: snapshot.tabs.into_iter().map(tab_to_store).collect(),
        find_history: snapshot.find_history.map(find_hist_to_store),
    }
}

pub(crate) fn record_to_snapshot(record: SessionRecord) -> SessionSnapshotData {
    SessionSnapshotData {
        flags: record.flags,
        layout: record.layout.map(layout_from_store),
        tabs: record.tabs.into_iter().map(tab_from_store).collect(),
        find_history: record.find_history.map(find_hist_from_store),
    }
}

pub(crate) fn recent_entries_to_core(
    entries: Vec<RecentWorkspaceEntry>,
) -> Vec<RecentWorkspaceItem> {
    entries
        .into_iter()
        .map(|e| RecentWorkspaceItem {
            path: e.path,
            last_opened_unix_secs: e.last_opened_unix_secs,
        })
        .collect()
}

fn layout_to_store(l: SessionLayoutData) -> SessionLayout {
    SessionLayout {
        sidebar_present: l.sidebar_present,
        sidebar_visible: l.sidebar_visible,
        sidebar_width_px: l.sidebar_width_px,
        bottom_dock_present: l.bottom_dock_present,
        bottom_dock_visible: l.bottom_dock_visible,
        bottom_dock_height_px: l.bottom_dock_height_px,
        focused_pane_id: l.focused_pane_id,
        bsp: bsp_to_store(l.bsp),
    }
}

fn layout_from_store(l: SessionLayout) -> SessionLayoutData {
    SessionLayoutData {
        sidebar_present: l.sidebar_present,
        sidebar_visible: l.sidebar_visible,
        sidebar_width_px: l.sidebar_width_px,
        bottom_dock_present: l.bottom_dock_present,
        bottom_dock_visible: l.bottom_dock_visible,
        bottom_dock_height_px: l.bottom_dock_height_px,
        focused_pane_id: l.focused_pane_id,
        bsp: bsp_from_store(l.bsp),
    }
}

fn bsp_to_store(node: SessionBspNodeData) -> SessionBspNode {
    match node {
        SessionBspNodeData::Leaf {
            pane_id,
            tab_scroll_x,
        } => SessionBspNode::Leaf {
            pane_id,
            tab_scroll_x,
        },
        SessionBspNodeData::Split {
            axis,
            ratio,
            first,
            second,
        } => SessionBspNode::Split {
            axis: match axis {
                SplitAxis::Horizontal => SessionSplitAxis::Horizontal,
                SplitAxis::Vertical => SessionSplitAxis::Vertical,
            },
            ratio,
            first: Box::new(bsp_to_store(*first)),
            second: Box::new(bsp_to_store(*second)),
        },
    }
}

fn bsp_from_store(node: SessionBspNode) -> SessionBspNodeData {
    match node {
        SessionBspNode::Leaf {
            pane_id,
            tab_scroll_x,
        } => SessionBspNodeData::Leaf {
            pane_id,
            tab_scroll_x,
        },
        SessionBspNode::Split {
            axis,
            ratio,
            first,
            second,
        } => SessionBspNodeData::Split {
            axis: match axis {
                SessionSplitAxis::Horizontal => SplitAxis::Horizontal,
                SessionSplitAxis::Vertical => SplitAxis::Vertical,
            },
            ratio,
            first: Box::new(bsp_from_store(*first)),
            second: Box::new(bsp_from_store(*second)),
        },
    }
}

fn tab_to_store(t: SessionTabData) -> SessionTab {
    let mut flags = 0u8;
    if t.active {
        flags |= TAB_FLAG_ACTIVE;
    }
    if t.pinned {
        flags |= TAB_FLAG_PINNED;
    }
    SessionTab {
        pane_id: t.pane_id,
        flags,
        path_utf8: t.path.map(|p| p.to_string_lossy().into_owned()),
        wal_uuid: t.wal_uuid,
        anchor_row: t.scroll.anchor_row,
        subpixel_offset_px: t.scroll.subpixel_offset_px,
        scroll_x: t.scroll_x,
        primary_selection_idx: t.primary_selection_idx,
        selections: t
            .selections
            .into_iter()
            .map(|(anchor, head)| SessionSelectionRange { anchor, head })
            .collect(),
        folds: t
            .folds
            .into_iter()
            .map(|f| SessionFold {
                start: f.start,
                end: f.end,
                placeholder: f.placeholder,
            })
            .collect(),
    }
}

fn tab_from_store(t: SessionTab) -> SessionTabData {
    SessionTabData {
        pane_id: t.pane_id,
        active: (t.flags & TAB_FLAG_ACTIVE) != 0,
        pinned: (t.flags & TAB_FLAG_PINNED) != 0,
        path: t.path_utf8.map(PathBuf::from),
        wal_uuid: t.wal_uuid,
        scroll: VerticalScroll {
            anchor_row: t.anchor_row,
            subpixel_offset_px: t.subpixel_offset_px,
        },
        scroll_x: t.scroll_x,
        primary_selection_idx: t.primary_selection_idx,
        selections: t
            .selections
            .into_iter()
            .map(|r| (r.anchor, r.head))
            .collect(),
        folds: t
            .folds
            .into_iter()
            .map(|f| SessionFoldData {
                start: f.start,
                end: f.end,
                placeholder: f.placeholder,
            })
            .collect(),
    }
}

fn find_hist_to_store(h: SessionFindHistoryData) -> SessionFindHistory {
    SessionFindHistory {
        search_terms: h.search_terms,
        replace_terms: h.replace_terms,
    }
}

fn find_hist_from_store(h: SessionFindHistory) -> SessionFindHistoryData {
    SessionFindHistoryData {
        search_terms: h.search_terms,
        replace_terms: h.replace_terms,
    }
}
