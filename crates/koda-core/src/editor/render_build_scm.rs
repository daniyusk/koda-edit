//! Projeção do painel Git (`SidebarMode::Git`) em [`ScmPanelFrame`]: cabeçalho,
//! botões, campo de mensagem e filtro (0 alocações/frame em regime estacionário).

use crate::i18n::tr;
use koda_text::TextMeasurer;

use crate::chrome_layout::{ChromeMetrics, compute_scm_panel_chrome, scm_graph_lane_width};
use crate::git::GitHeadInfo;
use crate::hit_test::HitTarget;
use crate::keymap::FocusTarget;
use crate::layout::SidebarMode;
use crate::render_frame::{Rect, SidebarFrame};
use crate::scm::ScmFailure;
use crate::scm_frame::{ScmButtonId, ScmButtonVisual, ScmHit};
use crate::scm_panel::ScmView;
use crate::theme::ThemeRole;

use super::EditorCore;
use super::render_build::update_mini_input_visual_with;
use super::render_build_chrome::build_sidebar_header_tabs;
use super::render_build_scm_rows::{notice_text, put, put_fmt};

impl EditorCore {
    /// Monta a sidebar no modo Git.
    pub(crate) fn build_scm_sidebar(
        &mut self,
        metrics: &ChromeMetrics,
        sidebar_rect: Rect,
        divider_rect: Rect,
        workspace_bounds: Rect,
        has_desktop_rail: bool,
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
            None => put(&mut p.text_arena, tr("no branch")),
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
            has_desktop_rail,
        );
        for tab in header_tabs.tabs.iter().flatten() {
            hl.push_sidebar(tab.rect, HitTarget::WorkspaceSearchButton(tab.id));
        }

        // Botões.
        let restricted = matches!(scm.status, Some(Err(ScmFailure::Restricted)));
        let has_repo = matches!(scm.status, Some(Ok(_)));
        let staged = scm.staged_count();
        let hovered_btn = self.dock.scm().hovered_button;
        let mut buttons: [(ScmButtonId, Rect, &str, bool, bool); 10] = [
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
            (ScmButtonId::MoreActions, geom.more_btn, "⋯", false, true),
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
            buttons[5] = (
                ScmButtonId::TrustWorkspace,
                geom.commit_btn,
                "Trust Workspace",
                true,
                true,
            );
            if history {
                buttons[7] = (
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
            let enabled = enabled
                && !(scm.busy
                    && matches!(
                        id,
                        ScmButtonId::Commit | ScmButtonId::StageAll | ScmButtonId::Branch
                    ));
            let label = if id == ScmButtonId::Branch {
                branch
            } else {
                put(&mut p.text_arena, tr(label))
            };
            if enabled {
                hl.push_sidebar(rect, HitTarget::Scm(ScmHit::Button(id)));
            }
            p.buttons.push(ScmButtonVisual {
                id,
                rect,
                label,
                is_active: active,
                enabled,
                is_hovered: enabled && hovered_btn == Some(id),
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
                    put_fmt(&mut p.text_arena, format_args!("{}: {name}", tr("File")))
                }
                (Some(rev), None) => {
                    put_fmt(&mut p.text_arena, format_args!("{}: {rev}", tr("Branch")))
                }
                (None, None) => put(&mut p.text_arena, tr("All branches")),
            };
        }

        if let Some((text, extra, is_error)) = notice {
            let start = p.text_arena.len() as u32;
            p.text_arena.push_str(tr(text));
            if let Some(e) = extra {
                p.text_arena.push_str(e);
            }
            p.notice = (start, p.text_arena.len() as u32 - start);
            p.notice_rect = geom.notice_rect;
            p.notice_is_error = is_error;
        } else {
            p.notice_rect = Rect::ZERO;
        }

        // Linhas visíveis e scrollbar vertical.
        self.populate_scm_rows_and_scrollbar(metrics, geom.list_rect, geom.scrollbar_track, &mut p);

        let theme = self.session.theme();
        let mut sb = self.scratch.take_sidebar_frame();
        sb.mode = SidebarMode::Git;
        sb.mode_tabs = header_tabs.tabs;
        sb.brand_rect = header_tabs.brand_rect;
        sb.title_rect = header_tabs.title_rect;
        sb.bounds = sidebar_rect;
        sb.header_rect = geom.header_rect;
        sb.header_title.clear();
        sb.header_title.push_str(tr("SOURCE CONTROL"));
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
