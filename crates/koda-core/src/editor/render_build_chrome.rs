//! Construção do chrome de abas BSP e da dica flutuante (*tooltip*) do [`RenderFrame`].
//!
//! Mantém a mesma disciplina de `render_build.rs`: geometria exclusivamente via
//! [`crate::chrome_layout`], itens reciclados de [`super::scratch::FrameScratch`] e
//! zero alocações por frame em regime estacionário.

use crate::i18n::{tr_chars, tr_static};
use std::borrow::Cow;

use compact_str::CompactString;
use koda_text::TextMeasurer;

use crate::arena::{Arena, PaneId, TermId};
use crate::chrome_layout::{
    ChromeMetrics, compute_sidebar_header_slots, compute_sidebar_row_geometry, compute_tab_slot,
    compute_tooltip_bounds, scroll_to_reveal_tab, tab_width_for,
};
use crate::file_icon::FileIconKind;
use crate::hit_test::{HitTarget, WorkspaceSearchButtonId};
use crate::render_frame::{
    Rect, RenderFrame, TabBarFrame, TabItemVisual, WorkspaceSearchButtonVisual,
};
use crate::tab_style::TabClose;
use crate::terminal::TerminalSessionState;
use crate::theme::{Rgba8, Theme, ThemeRole};
use crate::workspace::{PaneItem, Workspace};

use super::EditorCore;

/// Estado visual resolvido de um item de aba (título, ícone e alterações pendentes).
struct TabLabel<'a> {
    title: Cow<'a, str>,
    icon: FileIconKind,
    is_modified: bool,
}

fn resolve_tab_label<'a>(
    workspace: &'a Workspace,
    terminals: &'a Arena<TermId, TerminalSessionState>,
    item: PaneItem,
) -> TabLabel<'a> {
    match item {
        PaneItem::Editor(view_id) => {
            let doc = workspace
                .view(view_id)
                .and_then(|v| workspace.document(v.doc_id()));
            let title = doc.map_or(
                Cow::Borrowed("[untitled]"),
                crate::Document::display_name_cow,
            );
            let icon = if doc.is_some_and(|d| d.path().is_some()) {
                FileIconKind::for_file_name(&title)
            } else {
                FileIconKind::File
            };
            TabLabel {
                icon,
                title,
                is_modified: doc.is_some_and(crate::Document::is_modified),
            }
        }
        PaneItem::Terminal(term_id) => TabLabel {
            title: Cow::Borrowed(
                terminals
                    .get(term_id)
                    .map(|s| s.snapshot.title.as_str())
                    .filter(|t| !t.is_empty())
                    .unwrap_or("terminal"),
            ),
            icon: FileIconKind::Terminal,
            is_modified: false,
        },
        PaneItem::Settings => TabLabel {
            title: Cow::Borrowed(tr_static("Settings")),
            icon: FileIconKind::Settings,
            is_modified: false,
        },
    }
}

/// Largura reservada ao título da aba: no modo pixel, a largura real medida pela
/// pilha tipográfica (o indicador de alterações ocupa o slot `×`); no modo célula,
/// colunas, incluindo o sufixo ` •` de alterações pendentes.
#[inline]
fn tab_label_width(
    metrics: &ChromeMetrics,
    label: &TabLabel<'_>,
    measurer: &dyn TextMeasurer,
) -> f32 {
    if !metrics.cell_mode {
        return measurer.label_width(&label.title);
    }
    let dirty_suffix = if metrics.tab_dirty_in_close_slot {
        0
    } else {
        usize::from(label.is_modified) * 2
    };
    (label.title.chars().count() + dirty_suffix) as f32 * metrics.tab_cell_w
}

impl EditorCore {
    /// Mede cada aba de `pane_id` uma única vez (em `scratch.tab_label_widths`),
    /// mantém a aba ativa visível e limita a rolagem horizontal da barra.
    fn measure_and_reveal_active_tab(
        &mut self,
        metrics: &ChromeMetrics,
        pane_id: PaneId,
        bar_w: f32,
        measurer: &dyn TextMeasurer,
    ) {
        let terminals = self.dock.terminals();
        let widths = self.scratch.tab_label_widths_mut();
        widths.clear();
        let Some(pane) = self.workspace.pane(pane_id) else {
            return;
        };
        let (mut total, mut active_x0, mut active_x1) = (0.0_f32, 0.0_f32, 0.0_f32);
        for (index, &item) in pane.tabs.iter().enumerate() {
            let label = resolve_tab_label(&self.workspace, terminals, item);
            let label_w = tab_label_width(metrics, &label, measurer);
            widths.push(label_w);
            let w = tab_width_for(metrics, label_w);
            if index == pane.active_tab {
                active_x0 = total;
                active_x1 = total + w;
            }
            total += w;
        }
        let current = pane.tab_scroll_x;
        let next = scroll_to_reveal_tab(current, bar_w, total, active_x0, active_x1);
        if (next - current).abs() > f32::EPSILON
            && let Some(pane) = self.workspace.pane_mut(pane_id)
        {
            pane.tab_scroll_x = next;
        }
    }

    /// Projeta a barra de abas de um painel BSP folha na ordem
    /// `ícone → título → indicador/×`, com hover e aba ativa sempre visível.
    pub(super) fn build_tab_bar_frame(
        &mut self,
        metrics: &ChromeMetrics,
        pane_id: PaneId,
        is_focused: bool,
        rect: Rect,
        measurer: &dyn TextMeasurer,
    ) -> Option<TabBarFrame> {
        self.measure_and_reveal_active_tab(metrics, pane_id, rect.width, measurer);

        let workspace = &self.workspace;
        let theme = self.session.theme();
        let terminals = self.dock.terminals();
        let hovered = self.input.hovered_tab().filter(|h| h.pane_id == pane_id);
        let hit_layout = self.input.hit_layout_mut();
        let scratch = &mut self.scratch;

        let pane = workspace.pane(pane_id)?;
        let active_tab = pane.active_tab;

        let bar_bg = theme.bg_or_fg(ThemeRole::TabBarBg);
        let active_bg = theme.bg_or_fg(ThemeRole::TabActiveBg);
        let hover_bg = theme.bg_or_fg(ThemeRole::SidebarHoverBg);
        let active_fg = theme.style(ThemeRole::TabActiveFg).fg;
        let inactive_fg = theme.style(ThemeRole::TabInactiveFg).fg;
        let accent = theme.style(ThemeRole::TabAccent).fg;
        let border = theme.bg_or_fg(ThemeRole::PaneDivider);

        hit_layout.push_tab(rect, HitTarget::TabBar { pane_id });

        let mut tab_bar = scratch.take_tab_bar(pane_id);
        tab_bar.is_focused = is_focused;
        tab_bar.rect = rect;
        tab_bar.background = bar_bg;
        tab_bar.border_color = border;
        tab_bar.accent_color = accent;
        tab_bar.hover_bg = hover_bg;

        let mut x = rect.x - pane.tab_scroll_x;
        for (index, &pane_item) in pane.tabs.iter().enumerate() {
            let label = resolve_tab_label(workspace, terminals, pane_item);
            let label_w = scratch
                .tab_label_width_at(index)
                .unwrap_or_else(|| tab_label_width(metrics, &label, measurer));
            let slot = compute_tab_slot(metrics, rect, x, label_w);
            let is_active = index == active_tab;
            let hover = hovered.filter(|h| h.tab_index == index);

            if let Some(vis_tab) = slot.clipped_tab {
                hit_layout.push_tab(
                    vis_tab,
                    HitTarget::TabItem {
                        pane_id,
                        tab_index: index,
                        rect: slot.tab_rect,
                    },
                );
            }
            let show_close = match metrics.tabs.close {
                _ if metrics.cell_mode => true,
                TabClose::Hover => is_active || hover.is_some(),
                TabClose::Always => true,
                TabClose::Hidden => false,
            };
            if let Some(vis_close) = slot.clipped_close
                && (show_close || metrics.tabs.close != TabClose::Hidden)
            {
                hit_layout.push_tab(
                    vis_close,
                    HitTarget::TabClose {
                        pane_id,
                        tab_index: index,
                    },
                );
            }

            let mut item = scratch.take_tab_item().unwrap_or_else(|| TabItemVisual {
                index,
                item: pane_item,
                rect: slot.tab_rect,
                close_rect: slot.close_rect,
                title: CompactString::default(),
                is_modified: false,
                is_active,
                is_hovered: false,
                is_close_hovered: false,
                show_close: false,
                icon: FileIconKind::File,
                bg: Rgba8::TRANSPARENT,
                fg: Rgba8::TRANSPARENT,
            });
            item.title.clear();
            item.title.push_str(&label.title);
            item.index = index;
            item.item = pane_item;
            item.rect = slot.tab_rect;
            item.close_rect = slot.close_rect;
            item.is_modified = label.is_modified;
            item.is_active = is_active;
            item.is_hovered = hover.is_some();
            item.is_close_hovered = hover.is_some_and(|h| h.on_close);
            item.show_close = show_close;
            item.icon = label.icon;
            item.bg = if is_active {
                active_bg
            } else if hover.is_some() {
                hover_bg
            } else {
                bar_bg
            };
            item.fg = if is_active || hover.is_some() {
                active_fg
            } else {
                inactive_fg
            };
            tab_bar.tabs.push(item);
            x += slot.tab_rect.width;
        }

        Some(tab_bar)
    }

    /// Projeta a dica flutuante do elemento sob o ponteiro: caminho relativo da aba
    /// (distingue arquivos homônimos) ou nome completo de um item truncado na árvore.
    pub(super) fn build_chrome_tooltip(
        &mut self,
        metrics: &ChromeMetrics,
        frame: &mut RenderFrame,
        measurer: &dyn TextMeasurer,
    ) {
        if metrics.cell_mode || self.input.drag_state().is_some() || !frame.overlays.is_empty() {
            return;
        }
        let viewport = Rect::new(0.0, 0.0, frame.viewport_px.0, frame.viewport_px.1);
        let mut tip = self.scratch.take_tooltip();
        let anchor = self
            .tab_tooltip_text(frame, &mut tip.text)
            .or_else(|| self.chrome_tooltip_text(frame, &mut tip.text))
            .or_else(|| sidebar_tooltip_text(frame, measurer, &mut tip.text));
        let Some(anchor) = anchor.filter(|_| !tip.text.is_empty()) else {
            tip.text.clear();
            frame.tooltip = None;
            self.scratch.return_tooltip(tip);
            return;
        };
        let text_w = measurer.label_width(&tip.text);
        let theme = self.session.theme();
        tip.bounds = compute_tooltip_bounds(metrics, anchor, text_w, viewport);
        tip.bg = theme.bg_or_fg(ThemeRole::OverlayBg);
        tip.border_color = theme.style(ThemeRole::OverlayBorder).fg;
        tip.fg = theme.style(ThemeRole::EditorFg).fg;
        frame.tooltip = Some(tip);
    }

    /// Escreve em `out` o caminho da aba sob o ponteiro e retorna seu retângulo.
    fn tab_tooltip_text(&self, frame: &RenderFrame, out: &mut CompactString) -> Option<Rect> {
        let hovered = self.input.hovered_tab()?;
        if hovered.on_close {
            return None;
        }
        let bar = frame
            .tab_bars
            .iter()
            .find(|b| b.pane_id == hovered.pane_id)?;
        let tab = bar.tabs.iter().find(|t| t.index == hovered.tab_index)?;
        let PaneItem::Editor(view_id) = tab.item else {
            return None;
        };
        let doc = self
            .workspace
            .view(view_id)
            .and_then(|v| self.workspace.document(v.doc_id()))?;
        let path = doc.path()?;
        let shown = self
            .dock
            .file_tree()
            .root_path()
            .and_then(|root| path.strip_prefix(root).ok())
            .filter(|rel| !rel.as_os_str().is_empty())
            .unwrap_or(path);
        out.clear();
        out.push_str(&shown.to_string_lossy());
        Some(tab.rect)
    }
}

/// Escreve em `out` o nome completo da linha da árvore sob o ponteiro quando
/// ele está truncado por reticências, retornando o retângulo âncora.
fn sidebar_tooltip_text(
    frame: &RenderFrame,
    measurer: &dyn TextMeasurer,
    out: &mut CompactString,
) -> Option<Rect> {
    let sb = frame.sidebar.as_ref()?;
    let row = sb.rows.iter().find(|r| r.is_hovered)?;
    let geom = compute_sidebar_row_geometry(
        &frame.chrome,
        sb.list_rect,
        row.rect,
        row.depth,
        row.git_badge.is_some(),
    );
    let avail = (geom.label_limit_x - geom.label_x).max(0.0);
    let label_w = measurer.label_width(&row.label);
    if label_w <= avail {
        return None;
    }
    out.clear();
    out.push_str(&row.label);
    Some(Rect::new(
        geom.label_x,
        row.rect.y,
        avail.max(1.0),
        row.rect.height,
    ))
}

/// Abas `Files` / `Search`, marca `K` e área de título resolvidas para o cabeçalho
/// da sidebar no modo `Explorer`.
pub(super) struct SidebarHeaderTabs {
    pub(super) tabs:
        [Option<WorkspaceSearchButtonVisual>; crate::chrome_layout::SIDEBAR_MODE_TAB_COUNT],
    pub(super) brand_rect: Rect,
    pub(super) title_rect: Rect,
}

/// Monta o cabeçalho do Explorador: em modo pixel `K → [Files] [Search] → workspace`;
/// em modo célula preserva o contrato do TUI (botão `Search` à direita).
pub(super) fn build_sidebar_header_tabs(
    metrics: &ChromeMetrics,
    header_rect: Rect,
    right_limit_x: f32,
    theme: &Theme,
    active: crate::layout::SidebarMode,
    has_desktop_rail: bool,
) -> SidebarHeaderTabs {
    use crate::layout::SidebarMode;

    if has_desktop_rail {
        let pad = metrics.sidebar_pad_x;
        return SidebarHeaderTabs {
            tabs: [None; 3],
            brand_rect: Rect::ZERO,
            title_rect: Rect::new(
                header_rect.x + pad,
                header_rect.y,
                (right_limit_x - header_rect.x - 2.0 * pad).max(0.0),
                header_rect.height,
            ),
        };
    }
    const FILES: &str = "Files";
    const SEARCH: &str = "Search";
    const GIT: &str = "Git";
    let active_fg = theme.style(ThemeRole::TabActiveFg).fg;
    let idle_fg = theme.style(ThemeRole::SidebarHeaderFg).fg;
    let accent = theme.style(ThemeRole::TabAccent).fg;
    let visual = |id, rect, label, is_active: bool| WorkspaceSearchButtonVisual {
        id,
        rect,
        label: tr_static(label),
        is_active,
        bg: if is_active {
            theme.bg_or_fg(ThemeRole::SidebarBg)
        } else {
            theme.bg_or_fg(ThemeRole::OverlayInputBg)
        },
        border_color: if is_active {
            accent
        } else {
            theme.bg_or_fg(ThemeRole::PaneDivider)
        },
        fg: if is_active { active_fg } else { idle_fg },
    };

    if metrics.cell_mode {
        let btn_w = 8.0;
        let pad = metrics.sidebar_pad_x;
        let fits = |n: f32| header_rect.width >= btn_w * n + pad * 2.0 && header_rect.height > 0.0;
        let cell_btn = |slot: f32, id, label, is_active: bool| WorkspaceSearchButtonVisual {
            fg: if is_active {
                active_fg
            } else {
                theme.style(ThemeRole::SidebarIgnoredFg).fg
            },
            ..visual(
                id,
                Rect::new(
                    header_rect.right() - pad - btn_w * slot,
                    header_rect.y,
                    btn_w,
                    header_rect.height,
                ),
                label,
                is_active,
            )
        };
        let search = fits(1.0)
            .then(|| cell_btn(1.0, WorkspaceSearchButtonId::SwitchToSearch, SEARCH, false));
        let git = fits(2.0).then(|| {
            let hides_files = matches!(active, SidebarMode::Git | SidebarMode::Extensions);
            let id = if hides_files {
                WorkspaceSearchButtonId::SwitchToExplorer
            } else {
                WorkspaceSearchButtonId::SwitchToGit
            };
            let label = if hides_files { FILES } else { GIT };
            cell_btn(2.0, id, label, false)
        });
        return SidebarHeaderTabs {
            tabs: [None, search, git],
            brand_rect: Rect::ZERO,
            title_rect: Rect::ZERO,
        };
    }

    let slots = compute_sidebar_header_slots(
        metrics,
        header_rect,
        right_limit_x,
        [tr_chars(FILES), tr_chars(SEARCH), tr_chars(GIT)],
    );
    let tab = |i: usize, id, label, active| {
        let r = slots.mode_tab_rects[i];
        (!r.is_empty()).then(|| visual(id, r, label, active))
    };
    SidebarHeaderTabs {
        tabs: [
            tab(
                0,
                WorkspaceSearchButtonId::SwitchToExplorer,
                FILES,
                active == SidebarMode::Explorer,
            ),
            tab(
                1,
                WorkspaceSearchButtonId::SwitchToSearch,
                SEARCH,
                active == SidebarMode::Search,
            ),
            tab(
                2,
                WorkspaceSearchButtonId::SwitchToGit,
                GIT,
                active == SidebarMode::Git,
            ),
        ],
        brand_rect: slots.brand_rect,
        title_rect: slots.trailing_rect,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use koda_text::{MonospaceMeasurer, TextBuffer};

    use crate::{Action, EditorCore, InputEvent};

    #[test]
    fn chrome_tooltip_is_suppressed_while_overlay_is_open() {
        let measurer = MonospaceMeasurer::new(8.0, 4);
        let mut core = EditorCore::new();
        core.config_mut().line_height_px = 18.0;
        core.dispatch(
            InputEvent::FileLoaded {
                path: PathBuf::from("/workspace/src/very_long_module_name.rs"),
                buffer: TextBuffer::from_str("fn main() {}\n"),
            },
            &measurer,
        );

        let frame = core.build_render_frame((1280.0, 800.0), &measurer);
        let tab_rect = frame.tab_bars[0].tabs[0].rect;
        core.dispatch(
            InputEvent::PointerMove {
                x: tab_rect.x + tab_rect.width * 0.3,
                y: tab_rect.y + tab_rect.height * 0.5,
            },
            &measurer,
        );
        let hovered = core.build_render_frame((1280.0, 800.0), &measurer);
        assert!(
            hovered.tooltip.is_some(),
            "hover sobre aba deve gerar tooltip"
        );

        core.dispatch(InputEvent::Action(Action::OpenCommandPalette), &measurer);
        let with_overlay = core.build_render_frame((1280.0, 800.0), &measurer);
        assert!(!with_overlay.overlays.is_empty());
        assert!(
            with_overlay.tooltip.is_none(),
            "tooltip do chrome não deve flutuar sobre overlays abertos"
        );
    }
}
