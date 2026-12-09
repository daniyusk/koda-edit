//! Projeção do painel Git (`SidebarMode::Git`) em [`ScmPanelFrame`]: fatia `O(1)` das
//! linhas visíveis, textos escritos na arena reciclada (0 alocações/frame em regime).

use std::fmt::Write as _;

use koda_text::TextMeasurer;

use crate::chrome_layout::{
    ChromeMetrics, compute_scm_panel_chrome, compute_scm_row_geometry, scm_graph_lane_width,
};
use crate::git::GitHeadInfo;
use crate::hit_test::HitTarget;
use crate::keymap::FocusTarget;
use crate::layout::SidebarMode;
use crate::render_frame::{Rect, ScrollbarVisual, SidebarFrame};
use crate::scm::{ScmEntryKind, ScmFailure};
use crate::scm_frame::{ScmButtonId, ScmButtonVisual, ScmHit, ScmRowKind, ScmRowVisual};
use crate::scm_panel::{ScmPanelState, ScmRow, ScmSection, ScmView};
use crate::theme::{Rgba8, Theme, ThemeRole};

use super::EditorCore;
use super::render_build::update_mini_input_visual_with;
use super::render_build_chrome::build_sidebar_header_tabs;

/// Acrescenta `s` à arena e devolve a fatia `(início, comprimento)`.
fn put(arena: &mut String, s: &str) -> (u32, u32) {
    let start = arena.len() as u32;
    arena.push_str(s);
    (start, arena.len() as u32 - start)
}

fn put_fmt(arena: &mut String, args: std::fmt::Arguments<'_>) -> (u32, u32) {
    let start = arena.len() as u32;
    let _ = arena.write_fmt(args);
    (start, arena.len() as u32 - start)
}

/// Texto do aviso do painel e se é erro.
fn notice_text(scm: &ScmPanelState) -> Option<(&'static str, Option<&str>, bool)> {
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
    /// Monta a sidebar no modo Git.
    pub(crate) fn build_scm_sidebar(
        &mut self,
        metrics: &ChromeMetrics,
        sidebar_rect: Rect,
        divider_rect: Rect,
        workspace_bounds: Rect,
        measurer: &dyn TextMeasurer,
    ) -> SidebarFrame {
        let is_focused = self.scm_has_focus();
        let theme = self.session.theme();
        let mut p = self.scratch.take_scm_panel();
        let scm = self.dock.scm();
        let history = scm.view == ScmView::History;

        // Rótulo da branch (texto: o estado detached nunca depende só de cor).
        let head = scm
            .snapshot()
            .and_then(|s| s.head.as_ref())
            .or(self.session.git_head());
        let branch = match head {
            Some(GitHeadInfo::Branch(b)) => put(&mut p.text_arena, b),
            Some(GitHeadInfo::Detached(sha)) => {
                put_fmt(&mut p.text_arena, format_args!("detached {sha}"))
            }
            None => put(&mut p.text_arena, "no branch"),
        };
        if let Some(s) = scm.snapshot()
            && (s.ahead > 0 || s.behind > 0)
        {
            put_fmt(
                &mut p.text_arena,
                format_args!(" ↑{} ↓{}", s.ahead, s.behind),
            );
        }
        let branch = (branch.0, p.text_arena.len() as u32 - branch.0);

        let notice = notice_text(scm);
        let geom = compute_scm_panel_chrome(
            metrics,
            sidebar_rect,
            history,
            notice.is_some(),
            branch.1 as usize,
            scm.rows.len(),
        );

        let bg = theme.bg_or_fg(ThemeRole::SidebarBg);
        let fg = theme.style(ThemeRole::SidebarFg).fg;
        let dim_fg = theme.style(ThemeRole::SidebarIgnoredFg).fg;
        let accent = theme.style(ThemeRole::TabAccent).fg;
        let sel_bg = theme.bg_or_fg(ThemeRole::SidebarSelectedBg);
        let hover_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        let input_bg = theme.bg_or_fg(ThemeRole::OverlayInputBg);
        let divider_color = theme.bg_or_fg(ThemeRole::PaneDivider);
        let error_fg = theme.style(ThemeRole::ErrorFg).fg;
        p.bounds = sidebar_rect;
        p.list_rect = geom.list_rect;
        p.background = bg;
        p.fg = fg;
        p.dim_fg = dim_fg;
        p.divider_color = divider_color;
        p.accent = accent;
        p.button_bg = input_bg;
        p.error_fg = error_fg;
        p.is_focused = is_focused;
        p.lane_w = scm_graph_lane_width(metrics);
        p.lane_colors = [
            accent,
            theme.style(ThemeRole::GitStatusAdded).fg,
            theme.style(ThemeRole::GitStatusModified).fg,
            theme.style(ThemeRole::GitStatusUntracked).fg,
            theme.style(ThemeRole::GitStatusConflict).fg,
            theme.style(ThemeRole::GitStatusDeleted).fg,
        ];

        let hl = self.input.hit_layout_mut();
        hl.set_sidebar_bounds(Some(sidebar_rect));
        hl.push_sidebar(sidebar_rect, HitTarget::Scm(ScmHit::Area));
        hl.push_sidebar_divider(divider_rect, workspace_bounds);
        let header_tabs = build_sidebar_header_tabs(
            metrics,
            geom.header_rect,
            geom.header_rect.right(),
            theme,
            SidebarMode::Git,
        );
        for tab in header_tabs.tabs.iter().flatten() {
            hl.push_sidebar(tab.rect, HitTarget::WorkspaceSearchButton(tab.id));
        }

        // Botões.
        let restricted = matches!(scm.status, Some(Err(ScmFailure::Restricted)));
        let has_repo = matches!(scm.status, Some(Ok(_)));
        let staged = scm.staged_count();
        let hovered_btn = self.dock.scm().hovered_button;
        let mut buttons: [(ScmButtonId, Rect, &str, bool, bool); 9] = [
            (
                ScmButtonId::ViewChanges,
                geom.changes_tab,
                "Changes",
                !history,
                true,
            ),
            (
                ScmButtonId::ViewHistory,
                geom.history_tab,
                "History",
                history,
                true,
            ),
            (ScmButtonId::Branch, geom.branch_btn, "", false, has_repo),
            (ScmButtonId::Refresh, geom.refresh_btn, "⟳", false, true),
            (
                ScmButtonId::Commit,
                geom.commit_btn,
                "Commit",
                staged > 0,
                has_repo && staged > 0,
            ),
            (
                ScmButtonId::StageAll,
                geom.stage_all_btn,
                "Stage All",
                false,
                has_repo,
            ),
            (
                ScmButtonId::FilterBranch,
                geom.filter_branch_btn,
                "Branch…",
                false,
                has_repo,
            ),
            (
                ScmButtonId::FilterFile,
                geom.filter_file_btn,
                "File",
                false,
                has_repo,
            ),
            (
                ScmButtonId::FilterClear,
                geom.filter_clear_btn,
                "×",
                false,
                has_repo,
            ),
        ];
        if restricted {
            buttons[4] = (
                ScmButtonId::TrustWorkspace,
                geom.commit_btn,
                "Trust Workspace",
                true,
                true,
            );
            if history {
                buttons[6] = (
                    ScmButtonId::TrustWorkspace,
                    geom.filter_branch_btn,
                    "Trust",
                    true,
                    true,
                );
            }
        }
        for (id, rect, label, active, enabled) in buttons {
            if rect.is_empty() {
                continue;
            }
            let label = if id == ScmButtonId::Branch {
                branch
            } else {
                put(&mut p.text_arena, label)
            };
            hl.push_sidebar(rect, HitTarget::Scm(ScmHit::Button(id)));
            p.buttons.push(ScmButtonVisual {
                id,
                rect,
                label,
                is_active: active,
                enabled,
                is_hovered: hovered_btn == Some(id),
            });
        }

        // Campo da mensagem de commit.
        if !history && !geom.input_rect.is_empty() {
            let input_focused = is_focused && scm.input_focused;
            update_mini_input_visual_with(
                &mut p.input,
                theme,
                metrics,
                &scm.commit_input,
                geom.input_rect,
                input_focused,
                input_bg,
                if input_focused { accent } else { divider_color },
                fg,
                dim_fg,
                measurer,
            );
            p.input_visible = true;
            hl.push_sidebar(
                p.input.box_rect,
                HitTarget::Scm(ScmHit::Input {
                    text_rect: p.input.text_rect,
                }),
            );
        }

        // Filtro do histórico.
        if history {
            p.filter_rect = geom.filter_label;
            let f = &scm.history_filter;
            p.filter_label = match (&f.rev, &f.path) {
                (_, Some(path)) => {
                    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
                    put_fmt(&mut p.text_arena, format_args!("File: {name}"))
                }
                (Some(rev), None) => put_fmt(&mut p.text_arena, format_args!("Branch: {rev}")),
                (None, None) => put(&mut p.text_arena, "All branches"),
            };
        }

        if let Some((text, extra, is_error)) = notice {
            let start = p.text_arena.len() as u32;
            p.text_arena.push_str(text);
            if let Some(e) = extra {
                p.text_arena.push_str(e);
            }
            p.notice = (start, p.text_arena.len() as u32 - start);
            p.notice_rect = geom.notice_rect;
            p.notice_is_error = is_error;
        } else {
            p.notice_rect = Rect::ZERO;
        }

        // Linhas visíveis.
        let row_h = metrics.sidebar_row_h.max(1.0);
        let list = geom.list_rect;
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
                    v.label = put(&mut p.text_arena, section.title());
                    v.detail = put_fmt(&mut p.text_arena, format_args!("{count}"));
                    v.fg = theme.style(ThemeRole::SidebarHeaderFg).fg;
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
                            "Loading…"
                        } else {
                            "Load more commits…"
                        },
                    );
                    v.fg = accent;
                }
            }
            let g = compute_scm_row_geometry(
                metrics,
                rect,
                v.indent,
                lanes,
                v.badge != 0,
                v.action.is_some(),
            );
            v.graph_rect = g.graph_rect;
            v.action_rect = g.action_rect;
            hl.push_sidebar(rect, HitTarget::Scm(ScmHit::Row(idx as u32)));
            if !g.action_rect.is_empty() {
                hl.push_sidebar(g.action_rect, HitTarget::Scm(ScmHit::RowAction(idx as u32)));
            }
            p.rows.push(v);
        }

        p.scrollbar_v = geom.scrollbar_track.map(|track| {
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

        let mut sb = self.scratch.take_sidebar_frame();
        sb.mode = SidebarMode::Git;
        sb.mode_tabs = header_tabs.tabs;
        sb.brand_rect = header_tabs.brand_rect;
        sb.title_rect = Rect::ZERO;
        sb.bounds = sidebar_rect;
        sb.header_rect = geom.header_rect;
        sb.header_title.clear();
        sb.header_title.push_str("SOURCE CONTROL");
        sb.filter_input = None;
        sb.list_rect = geom.list_rect;
        sb.divider_rect = divider_rect;
        sb.background = bg;
        sb.divider_color = divider_color;
        sb.header_fg = theme.style(ThemeRole::SidebarHeaderFg).fg;
        sb.match_fg = theme.style(ThemeRole::OverlayMatchFg).fg;
        sb.is_focused = is_focused || self.input.focus() == FocusTarget::Sidebar;
        sb.accent_color = accent;
        sb.scm_panel = Some(p);
        sb
    }
}
