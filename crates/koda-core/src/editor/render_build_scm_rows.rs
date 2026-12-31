//! Helpers de projeção de linhas visíveis, avisos e texto do painel Git (`SidebarMode::Git`).

use crate::i18n::tr;
use std::fmt::Write as _;

use crate::chrome_layout::{ChromeMetrics, compute_scm_row_geometry};
use crate::hit_test::HitTarget;
use crate::render_frame::{Rect, ScrollbarVisual};
use crate::scm::{ScmEntryKind, ScmFailure};
use crate::scm_frame::{ScmHit, ScmPanelFrame, ScmRowKind, ScmRowVisual};
use crate::scm_panel::{ScmPanelState, ScmRow, ScmSection, ScmView};
use crate::theme::{Rgba8, Theme, ThemeRole};

use super::EditorCore;

/// Acrescenta `s` à arena e devolve a fatia `(início, comprimento)`.
pub(super) fn put(arena: &mut String, s: &str) -> (u32, u32) {
    let start = arena.len() as u32;
    arena.push_str(s);
    (start, arena.len() as u32 - start)
}

pub(super) fn put_fmt(arena: &mut String, args: std::fmt::Arguments<'_>) -> (u32, u32) {
    let start = arena.len() as u32;
    let _ = arena.write_fmt(args);
    (start, arena.len() as u32 - start)
}

/// Texto do aviso do painel e se é erro.
pub(super) fn notice_text(scm: &ScmPanelState) -> Option<(&'static str, Option<&str>, bool)> {
    let failure = match &scm.status {
        None => return Some(("Loading Git status…", None, false)),
        Some(Err(f)) => Some(f),
        Some(Ok(_)) => None,
    };
    if let Some(f) = failure {
        return Some(match f {
            ScmFailure::Restricted => (
                "Restricted mode: Git is disabled until you trust this workspace.",
                None,
                false,
            ),
            ScmFailure::NoRepository => ("This folder is not a Git repository.", None, false),
            ScmFailure::GitMissing => (
                "Git was not found. Install Git and make sure it is on PATH.",
                None,
                true,
            ),
            ScmFailure::Failed(msg) => ("Git error: ", Some(msg.as_str()), true),
        });
    }
    match scm.view {
        ScmView::History => {
            if let Some(e) = &scm.history_error {
                return Some(("History unavailable: ", Some(e.message()), true));
            }
            if scm.history.is_empty() {
                return Some(if scm.history_loading {
                    ("Loading history…", None, false)
                } else {
                    ("No commits match this filter.", None, false)
                });
            }
            None
        }
        ScmView::Changes => {
            let snap = scm.snapshot()?;
            if !snap.files.is_empty() {
                return None;
            }
            Some(if snap.has_commits {
                ("No changes: the working tree is clean.", None, false)
            } else {
                (
                    "No commits yet. Stage files and commit to start history.",
                    None,
                    false,
                )
            })
        }
    }
}

fn badge_color(theme: &Theme, letter: u8) -> Rgba8 {
    let role = match letter {
        b'A' => ThemeRole::GitStatusAdded,
        b'D' => ThemeRole::GitStatusDeleted,
        b'U' => ThemeRole::GitStatusUntracked,
        b'!' => ThemeRole::GitStatusConflict,
        _ => ThemeRole::GitStatusModified,
    };
    theme.style(role).fg
}

fn split_path(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[i + 1..], &path[..i]),
        None => (path, ""),
    }
}

impl EditorCore {
    /// Projeta a fatia visível de linhas e a barra de rolagem vertical em `p`.
    pub(super) fn populate_scm_rows_and_scrollbar(
        &mut self,
        metrics: &ChromeMetrics,
        list: Rect,
        scrollbar_track: Option<Rect>,
        p: &mut ScmPanelFrame,
    ) {
        let theme = self.session.theme();
        let fg = theme.style(ThemeRole::SidebarFg).fg;
        let accent = theme.style(ThemeRole::TabAccent).fg;
        let sel_bg = theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        let hover_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);

        let row_h = metrics.sidebar_row_h.max(1.0);
        let visible = (list.height / row_h).floor().max(1.0) as usize;
        let scm = self.dock.scm_mut();
        scm.last_visible_rows = visible;
        let max_scroll = scm.rows.len().saturating_sub(visible);
        scm.scroll_row = scm.scroll_row.min(max_scroll);
        let scm = self.dock.scm();
        let first = scm.scroll_row;
        let end = (first + visible + 1).min(scm.rows.len());
        let hl = self.input.hit_layout_mut();

        for (i, row) in scm.rows[first..end].iter().enumerate() {
            let idx = first + i;
            let rect = Rect::new(list.x, list.y + i as f32 * row_h, list.width, row_h);
            if rect.y >= list.bottom() {
                break;
            }
            let is_selected = idx == scm.selected;
            let is_hovered = scm.hovered_row == Some(idx);
            let mut v = ScmRowVisual {
                rect,
                row: idx as u32,
                kind: ScmRowKind::Section,
                label: (0, 0),
                detail: (0, 0),
                refs: (0, 0),
                badge: 0,
                badge_fg: fg,
                fg,
                bg: if is_selected {
                    Some(sel_bg)
                } else if is_hovered {
                    Some(hover_bg)
                } else {
                    None
                },
                is_selected,
                indent: 0,
                action: None,
                action_rect: Rect::ZERO,
                graph_rect: Rect::ZERO,
                graph: crate::scm::ScmGraphCells::default(),
            };
            let mut lanes = 0u8;
            match *row {
                ScmRow::Section { section, count } => {
                    v.label = put(&mut p.text_arena, tr(section.title()));
                    v.detail = put_fmt(&mut p.text_arena, format_args!("{count}"));
                    v.fg = theme.style(ThemeRole::SidebarHeaderFg).fg;
                    v.action = match section {
                        ScmSection::Staged => Some(false),
                        ScmSection::Changes | ScmSection::Untracked => Some(true),
                        ScmSection::Conflicts => None,
                    };
                }
                ScmRow::File { section, entry } => {
                    let Some(f) = scm.snapshot().and_then(|s| s.files.get(entry as usize)) else {
                        continue;
                    };
                    v.kind = ScmRowKind::File;
                    v.indent = 1;
                    let (name, dir) = split_path(&f.path);
                    v.label = put(&mut p.text_arena, name);
                    v.detail = put(&mut p.text_arena, dir);
                    v.badge = match (section, f.kind) {
                        (_, ScmEntryKind::Conflict) => b'!',
                        (_, ScmEntryKind::Untracked) => b'U',
                        (ScmSection::Staged, _) => f.index,
                        _ => f.worktree,
                    };
                    v.badge_fg = badge_color(theme, v.badge);
                    v.action = Some(section != ScmSection::Staged);
                }
                ScmRow::Commit(ci) => {
                    let Some(c) = scm.history.get(ci as usize) else {
                        continue;
                    };
                    v.kind = ScmRowKind::Commit;
                    v.label = put(&mut p.text_arena, &c.subject);
                    v.detail = put_fmt(
                        &mut p.text_arena,
                        format_args!("{} · {} · {}", c.short_oid(), c.author, c.date),
                    );
                    v.refs = put(&mut p.text_arena, &c.refs);
                    v.graph = c.graph;
                    lanes = c.graph.width.max(c.graph.node + 1);
                }
                ScmRow::CommitFile(fi) => {
                    let Some((_, files)) = &scm.expanded_commit else {
                        continue;
                    };
                    let Some(f) = files.get(fi as usize) else {
                        continue;
                    };
                    v.kind = ScmRowKind::CommitFile;
                    v.indent = 2;
                    let (name, dir) = split_path(&f.path);
                    v.label = put(&mut p.text_arena, name);
                    v.detail = put(&mut p.text_arena, dir);
                    v.badge = f.status;
                    v.badge_fg = badge_color(theme, f.status);
                }
                ScmRow::LoadMore => {
                    v.kind = ScmRowKind::LoadMore;
                    v.label = put(
                        &mut p.text_arena,
                        if scm.history_loading {
                            tr("Loading…")
                        } else {
                            tr("Load more commits…")
                        },
                    );
                    v.fg = accent;
                }
            }
            let show_action = v.action.is_some() && (is_hovered || is_selected);
            let g =
                compute_scm_row_geometry(metrics, rect, v.indent, lanes, v.badge != 0, show_action);
            v.graph_rect = g.graph_rect;
            v.action_rect = g.action_rect;
            hl.push_sidebar(rect, HitTarget::Scm(ScmHit::Row(idx as u32)));
            if !scm.busy && !g.action_rect.is_empty() {
                hl.push_sidebar(g.action_rect, HitTarget::Scm(ScmHit::RowAction(idx as u32)));
            }
            p.rows.push(v);
        }

        p.scrollbar_v = scrollbar_track.map(|track| {
            let total = scm.rows.len().max(1) as f32;
            let thumb_h = (track.height * visible as f32 / total)
                .clamp(metrics.sidebar_min_thumb.min(track.height), track.height);
            let frac = if max_scroll == 0 {
                0.0
            } else {
                first as f32 / max_scroll as f32
            };
            let thumb = Rect::new(
                track.x + 1.0,
                track.y + frac * (track.height - thumb_h).max(0.0),
                (track.width - 2.0).max(1.0),
                thumb_h,
            );
            hl.push_sidebar(
                track,
                HitTarget::Scm(ScmHit::ScrollbarTrack { track_rect: track }),
            );
            ScrollbarVisual {
                track_rect: track,
                thumb_rect: thumb,
                track_color: theme.bg_or_fg(ThemeRole::ScrollbarTrack),
                thumb_color: theme.bg_or_fg(ThemeRole::ScrollbarThumb),
                byte_proportional: false,
            }
        });
    }
}
