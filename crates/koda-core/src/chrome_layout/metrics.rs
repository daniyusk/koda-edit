//! Métricas geométricas unificadas do chrome ([`ChromeMetrics`]).
//!
//! Consolida em uma única tabela de valores pré-resolvidos todas as constantes de
//! modo pixel (GPU) vs. modo célula unitária (TUI), eliminando ramificações
//! `is_cell_mode()` espalhadas pelos construtores de quadros, hit-testing e backends.

use crate::config::EditorConfig;

/// Raio padrão de cantos dos painéis flutuantes (pixels lógicos/físicos GPU).
pub const OVERLAY_CORNER_RADIUS_PX: f32 = 14.0;
/// Raio padrão de cantos de inputs e botões em overlays.
pub const CONTROL_CORNER_RADIUS_PX: f32 = 8.0;
/// Margem horizontal interna padrão da barra de status em modo pixel.
pub const STATUS_BAR_PADDING_X_PX: f32 = 16.0;
/// Margem horizontal interna à direita dos números de linha no gutter GPU.
pub const GUTTER_RIGHT_PADDING_PX: f32 = 8.0;

/// Métricas geométricas do chrome parametrizadas para modo pixel (GPU) ou célula (TUI).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChromeMetrics {
    /// `true` quando operando em coordenadas unitárias de célula (`line_height_px <= 2.0`).
    pub cell_mode: bool,
    /// Fator de escala configurado (`config.ui_scale_factor.max(1.0)`).
    pub scale_factor: f32,
    /// Fator efetivo para redimensionamento ortogonal (`1.0` em célula, `ui_scale_factor` em GPU).
    pub effective_scale: f32,
    /// Altura de linha no editor (`line_height_px.max(1.0)`).
    pub line_height: f32,
    /// Largura nominal da célula tipográfica em pixels (ou `1.0` em célula).
    pub cell_w: f32,
    /// Espessura dos divisores entre painéis BSP.
    pub pane_divider: f32,
    /// Altura da barra de status (`0.0` se oculta).
    pub status_bar_height: f32,
    /// Espaçamento horizontal interno na barra de status.
    pub status_bar_pad_x: f32,
    /// Espaçamento horizontal após o badge de Trust na barra de status.
    pub status_bar_badge_gap: f32,
    /// Espaçamento antes do diagnóstico de erro de `config.toml`.
    pub status_bar_err_gap: f32,
    /// Altura configurada da barra de abas dos painéis BSP.
    pub tab_bar_height: f32,
    /// Folga vertical mínima para exibir barra de abas em um painel.
    pub tab_bar_min_body_h: f32,
    /// Largura configurada da scrollbar vertical.
    pub scrollbar_width: f32,
    /// Largura mínima de área útil antes de ocultar scrollbar vertical no painel.
    pub pane_min_body_w: f32,
    /// Padding lateral configurado na calha de números de linha.
    pub gutter_padding: f32,
    /// Largura máxima da coluna reservada para o indicador de fold (`▾`/`▸`) na calha.
    pub gutter_fold_col_max_w: f32,
    /// Largura mínima do thumb da scrollbar vertical.
    pub min_scrollbar_thumb: f32,
    /// Largura configurada do cursor do editor.
    pub cursor_width: f32,

    // Barra de abas (BSP + BottomDock):
    /// Largura de célula usada para estimar largura das abas.
    pub tab_cell_w: f32,
    /// Padding horizontal interno de cada aba.
    pub tab_pad_x: f32,
    /// Margem horizontal de conteúdo/label da aba em relação às bordas.
    pub tab_label_inset_x: f32,
    /// Espaço entre rótulo e botão fechar `×` dentro da aba.
    pub tab_close_gap: f32,
    /// Largura do botão de fechar `×`.
    pub tab_close_w: f32,
    /// Deslocamento direito interno do botão de fechar `×`.
    pub tab_close_right_margin: f32,
    /// Largura mínima de cada aba.
    pub tab_min_w: f32,
    /// Largura máxima de cada aba.
    pub tab_max_w: f32,
    /// Altura da barra de abas do `BottomDock`.
    pub bottom_dock_tab_h: f32,
    /// Altura residual mínima do terminal abaixo da tab bar do `BottomDock`.
    pub bottom_dock_min_body_h: f32,

    // Terminal integrado:
    /// Largura de célula do terminal integrado.
    pub term_cell_w: f32,
    /// Altura de linha do terminal integrado.
    pub term_cell_h: f32,
    /// Padding horizontal interno do painel de terminal.
    pub term_pad_x: f32,
    /// Padding vertical interno do painel de terminal.
    pub term_pad_y: f32,
    /// Altura default de dock inferior usada para estimar dimensões iniciais do PTY.
    pub term_default_dock_h: f32,

    // Sidebar:
    /// Altura do cabeçalho da sidebar.
    pub sidebar_header_h: f32,
    /// Padding horizontal uniforme da sidebar (cabeçalho, filtro, chevron/ícones e badge).
    pub sidebar_pad_x: f32,
    /// Altura da caixa de filtro rápido inline (`/`) da sidebar.
    pub sidebar_filter_h: f32,
    /// Espaçamento vertical acima/abaixo da caixa de filtro da sidebar.
    pub sidebar_filter_gap_y: f32,
    /// Altura de cada linha de árvore na sidebar.
    pub sidebar_row_h: f32,
    /// Largura da scrollbar vertical da sidebar.
    pub sidebar_sb_w: f32,
    /// Altura mínima do thumb da scrollbar da sidebar.
    pub sidebar_min_thumb: f32,
    /// Passo horizontal por nível de profundidade de indentação na sidebar.
    pub sidebar_indent_step: f32,
    /// Largura do slot do chevron/ícone na sidebar.
    pub sidebar_chevron_w: f32,
    /// Reserva lateral direita quando a linha possui badge Git na sidebar.
    pub sidebar_badge_w: f32,
    /// Largura do slot de ícone de tipo de arquivo/pasta após o chevron (`0.0` em célula).
    pub sidebar_icon_w: f32,
    /// Espaço entre o ícone e o nome do item na sidebar (`0.0` em célula).
    pub sidebar_icon_gap: f32,
    /// Padding horizontal interno das abas `Files` / `Search` do cabeçalho da sidebar.
    pub sidebar_header_tab_pad_x: f32,
    /// Largura do slot da marca `K` no cabeçalho da sidebar (`0.0` em célula).
    pub sidebar_brand_w: f32,

    // Ícones vetoriais do chrome (rasterizados fora do caminho por frame):
    /// Tamanho óptico dos ícones de árvore, abas e cabeçalho (`16 px` × escala; `0.0` em célula).
    pub icon_size: f32,
    /// Tamanho óptico dos ícones compactos da barra de status (`14 px` × escala).
    pub status_icon_size: f32,
    /// Largura do slot de ícone de tipo de arquivo dentro de cada aba (`0.0` em célula).
    pub tab_icon_w: f32,
    /// Espaço entre o ícone e o título da aba (`0.0` em célula).
    pub tab_icon_gap: f32,
    /// Preferências de aparência das abas.
    pub tabs: crate::tab_style::TabStyle,
    /// `true` quando o indicador de alterações pendentes ocupa o slot do botão `×`
    /// (largura da aba estável); `false` mantém o sufixo textual ` •` do modo célula.
    pub tab_dirty_in_close_slot: bool,
    /// Espaço entre grupos da barra de status (`Trust → Branch → Arquivo`, `Ln/Col → EOL → Linguagem`).
    pub status_bar_item_gap: f32,
    /// Espaço mínimo entre grupos da barra de status quando a janela estreita.
    pub status_bar_item_gap_min: f32,
    /// Espaço entre ícone e texto em um item da barra de status.
    pub status_bar_icon_gap: f32,
    /// Padding horizontal interno de dicas flutuantes (*tooltips*).
    pub tooltip_pad_x: f32,
    /// Altura de dicas flutuantes (*tooltips*).
    pub tooltip_h: f32,

    // Barra superior e menus:
    /// Altura da barra superior (`0.0` oculta, sempre `0.0` em célula).
    pub top_bar_h: f32,
    /// Padding horizontal da barra superior.
    pub top_bar_pad_x: f32,
    /// Padding horizontal interno de cada título de menu da barra superior.
    pub top_bar_item_pad_x: f32,
    /// Largura de cada botão de ícone da barra superior.
    pub top_bar_button_w: f32,
    /// Largura máxima da caixa de Quick Open no centro da barra superior.
    pub top_bar_quick_open_max_w: f32,
    /// Altura de uma entrada de menu.
    pub menu_item_h: f32,
    /// Altura de uma linha separadora de menu.
    pub menu_sep_h: f32,
    /// Padding horizontal interno do menu.
    pub menu_pad_x: f32,
    /// Padding vertical interno do menu.
    pub menu_pad_y: f32,
    /// Espaço mínimo entre rótulo e atalho em uma entrada de menu.
    pub menu_shortcut_gap: f32,
    /// Largura mínima do menu.
    pub menu_min_w: f32,

    // MiniInput:
    /// Padding horizontal interno de [`crate::MiniInputVisual`].
    pub mini_pad_x: f32,
    /// Padding vertical interno de [`crate::MiniInputVisual`].
    pub mini_pad_y: f32,
    /// Largura do cursor em [`crate::MiniInputVisual`].
    pub mini_cursor_w: f32,
    /// Redução vertical do cursor/seleção dentro de [`crate::MiniInputVisual`].
    pub mini_cursor_v_shrink: f32,
    /// Altura mínima do cursor dentro de [`crate::MiniInputVisual`].
    pub mini_cursor_min_h: f32,

    // Overlays modais e cartões LSP:
    /// Altura de linha base dos overlays.
    pub overlay_lh: f32,
    /// Largura nominal de célula para dimensionar cards textuais (`Hover` / `SignatureHelp`).
    pub overlay_card_cell_w: f32,
    /// Padding externo dos painéis de overlay.
    pub overlay_pad: f32,
    /// Espaçamento padrão entre elementos em overlays.
    pub overlay_gap: f32,
    /// Altura da caixa de texto dos overlays.
    pub overlay_input_h: f32,
    /// Altura das linhas de lista em Picker / Completion.
    pub overlay_item_h: f32,
    /// Tamanho mínimo `(w, h)` do viewport para exibir `FindReplace`.
    pub find_min_viewport: (f32, f32),
    /// Faixa de largura `(min, max)` do painel `FindReplace`.
    pub find_panel_w_bounds: (f32, f32),
    /// Margem direita de posicionamento do painel `FindReplace`.
    pub find_right_inset: f32,
    /// Margem mínima esquerda do painel `FindReplace`.
    pub find_left_margin: f32,
    /// Margem superior após `tab_bar_height` para `FindReplace`.
    pub find_top_offset: f32,
    /// Largura dos botões compactos (`Aa`, `.*`, `↑`, `↓`, `×`) do `FindReplace`.
    pub find_btn_w: f32,
    /// Largura do contador de ocorrências do `FindReplace`.
    pub find_counter_w: f32,
    /// Largura mínima da caixa de busca do `FindReplace`.
    pub find_min_input_w: f32,
    /// Largura do botão `Replace`.
    pub find_replace_btn_w: f32,
    /// Largura do botão `All`.
    pub find_all_btn_w: f32,

    /// Tamanho mínimo `(w, h)` do viewport para exibir `Picker`.
    pub picker_min_viewport: (f32, f32),
    /// Faixa `(min, max)` e margem lateral do painel `Picker`.
    pub picker_panel_w: (f32, f32, f32),
    /// Reserva vertical no cálculo de altura máxima do `Picker`.
    pub picker_v_reserve: f32,
    /// Deslocamento vertical superior do painel `Picker`.
    pub picker_top_offset: f32,
    /// Largura do rótulo de contagem/indexação do `Picker`.
    pub picker_status_w: f32,
    /// Gap entre input e contagem/itens do `Picker`.
    pub picker_list_gap: f32,
    /// Gap horizontal entre input e status no `Picker`.
    pub picker_header_gap: f32,
    /// Largura mínima do input do `Picker`.
    pub picker_min_input_w: f32,

    /// Largura mínima de workspace para exibir `Completion` ou `Hover`.
    pub lsp_min_workspace_w: f32,
    /// Margem vertical ao ajustar popups de `Completion`/`Hover` no viewport.
    pub lsp_v_reserve: f32,
    /// Espaço mínimo horizontal para popups de `Completion`.
    pub completion_panel_w: (f32, f32, f32),
    /// Margem lateral de ancoragem do popup de `Completion`.
    pub completion_margin_x: f32,
    /// Espaçamento vertical entre cursor e popup de `Completion`.
    pub completion_gap_y: f32,
    /// Espaçamento acima da barra de rodapé do `Completion`.
    pub completion_footer_extra: f32,
    /// Margem superior de fallback ao posicionar `Completion` acima do cursor.
    pub completion_top_margin: f32,
    /// Faixa de largura mínima de popup textual (`Hover` / `SignatureHelp`).
    pub card_min_w: f32,
    /// Margem horizontal e padding extra de popup `Hover`.
    pub hover_w_margin: f32,
    /// Largura máxima do popup `Hover`.
    pub hover_max_w: f32,
    /// Largura máxima do popup `SignatureHelp`.
    pub sig_max_w: f32,
    /// Largura de popup `Rename` e folga entre título e input.
    pub rename_panel_w: (f32, f32, f32),
    /// Folga vertical entre título e caixa de input em `Rename`.
    pub rename_title_gap: f32,
    /// Altura mínima de janela para exibir `FileOpPrompt` `(w, h)`.
    pub file_op_min_viewport: (f32, f32),
    /// Padding externo do modal `FileOpPrompt`.
    pub file_op_pad: f32,
    /// Espaçamento vertical entre blocos de `FileOpPrompt`.
    pub file_op_gap: f32,
    /// Altura dos botões de `FileOpPrompt`.
    pub file_op_btn_h: f32,
    /// Faixa de largura do modal `FileOpPrompt` `(margin, min, max)`.
    pub file_op_panel_w: (f32, f32, f32),
    /// Deslocamento vertical superior do modal `FileOpPrompt`.
    pub file_op_top_offset: f32,
    /// Espaçamento extra abaixo da mensagem de erro em `FileOpPrompt`.
    pub file_op_error_gap: f32,
    /// Largura fixa do botão `Cancel` em `FileOpPrompt`.
    pub file_op_cancel_w: f32,
}

impl Default for ChromeMetrics {
    fn default() -> Self {
        Self::from_config(&EditorConfig::default(), 8.0)
    }
}

impl ChromeMetrics {
    /// Folga entre o número de linha e a coluna de fold na calha desktop.
    #[inline]
    #[must_use]
    pub fn gutter_number_gap(&self) -> f32 {
        (GUTTER_RIGHT_PADDING_PX * 0.5 * self.effective_scale).round()
    }

    /// Mantém o indicador da lista dentro da trilha mesmo em painéis quase recolhidos.
    pub(crate) fn list_thumb_height(&self, height: f32, content_height: f64) -> f32 {
        let h = f64::from(height);
        (h / content_height.max(1.0) * h)
            .round()
            .clamp(f64::from(self.sidebar_min_thumb.min(height)), h) as f32
    }

    /// Constrói [`ChromeMetrics`] a partir da configuração ativa e da largura nominal de célula.
    #[must_use]
    pub fn from_config(config: &EditorConfig, nominal_cell_w: f32) -> Self {
        let cell_mode = config.line_height_px <= 2.0;
        let sf = config.ui_scale_factor.max(1.0);
        let cell_w = if cell_mode {
            1.0
        } else {
            nominal_cell_w.max(1.0)
        };
        let tab_cell_w = if cell_mode {
            1.0
        } else {
            nominal_cell_w.max(6.0)
        };
        // Dimensões lógicas do chrome (não derivadas da fonte) acompanham o DPI.
        let px = |logical: f32| (logical * sf).round();
        let ui_lh = if !cell_mode && config.ui_line_height_px > 0.0 {
            config.ui_line_height_px
        } else {
            config.line_height_px
        };
        let overlay_lh = if cell_mode { 1.0 } else { ui_lh.max(16.0) };
        let term_default_dock_h = if cell_mode {
            (config.terminal.default_height_px / 18.0)
                .round()
                .clamp(4.0, 40.0)
        } else {
            config.terminal.default_height_px
        };

        Self {
            cell_mode,
            scale_factor: sf,
            effective_scale: if cell_mode { 1.0 } else { sf },
            line_height: config.line_height_px.max(1.0),
            cell_w,
            pane_divider: config.pane_divider_px.max(0.0),
            status_bar_height: config.status_bar_height_px.max(0.0),
            status_bar_pad_x: if cell_mode {
                1.0
            } else {
                px(STATUS_BAR_PADDING_X_PX)
            },
            status_bar_badge_gap: if cell_mode { 0.0 } else { px(12.0) },
            status_bar_err_gap: if cell_mode { 2.0 } else { px(16.0) },
            tab_bar_height: config.tab_bar_height_px.max(0.0),
            tab_bar_min_body_h: if cell_mode { 2.0 } else { 10.0 },
            scrollbar_width: config.scrollbar_width_px.max(0.0),
            pane_min_body_w: if cell_mode { 10.0 } else { 40.0 },
            gutter_padding: config.gutter_padding_px.max(0.0),
            gutter_fold_col_max_w: if cell_mode { 2.0 } else { px(20.0) },
            min_scrollbar_thumb: if cell_mode { 1.0 } else { px(24.0) },
            cursor_width: config.cursor_width_px.max(1.0),

            tab_cell_w,
            tab_pad_x: if cell_mode { 1.0 } else { px(15.0) },
            tab_label_inset_x: if cell_mode { 1.0 } else { px(8.0) },
            tab_close_gap: if cell_mode { 1.0 } else { (6.0 * sf).round() },
            tab_close_w: if cell_mode { 2.0 } else { (20.0 * sf).round() },
            tab_close_right_margin: if cell_mode { 0.0 } else { (6.0 * sf).round() },
            tab_min_w: if cell_mode {
                10.0
            } else {
                (tab_cell_w * 9.0).max(88.0 * sf).round()
            },
            tab_max_w: if cell_mode {
                28.0
            } else {
                (tab_cell_w * 28.0).max(220.0 * sf).round()
            },
            bottom_dock_tab_h: config
                .tab_bar_height_px
                .max(if cell_mode { 1.0 } else { 22.0 }),
            bottom_dock_min_body_h: if cell_mode { 1.0 } else { 12.0 },

            term_cell_w: if cell_mode {
                1.0
            } else {
                nominal_cell_w.max(4.0)
            },
            term_cell_h: if cell_mode { 1.0 } else { ui_lh.max(10.0) },
            term_pad_x: if cell_mode { 0.0 } else { px(12.0) },
            term_pad_y: if cell_mode { 0.0 } else { px(6.0) },
            term_default_dock_h,

            sidebar_header_h: if cell_mode {
                1.0
            } else {
                config.tab_bar_height_px.max(26.0 * sf).round()
            },
            // Unificação canônica GPU + TUI: corrige o desvio de 2 px GPU / 1 col TUI.
            sidebar_pad_x: if cell_mode { 1.0 } else { (8.0 * sf).round() },
            sidebar_filter_h: if cell_mode {
                1.0
            } else {
                (ui_lh + 11.0 * sf).round()
            },
            sidebar_filter_gap_y: if cell_mode { 0.0 } else { (3.0 * sf).round() },
            sidebar_row_h: if cell_mode {
                1.0
            } else {
                (ui_lh + 7.0 * sf).max(32.0 * sf).round()
            },
            sidebar_sb_w: if cell_mode {
                config.scrollbar_width_px.max(0.0)
            } else {
                config.scrollbar_width_px.max(6.0)
            },
            sidebar_min_thumb: if cell_mode { 1.0 } else { (24.0 * sf).round() },
            sidebar_indent_step: if cell_mode { 2.0 } else { (14.0 * sf).round() },
            sidebar_chevron_w: if cell_mode { 2.0 } else { (16.0 * sf).round() },
            sidebar_badge_w: if cell_mode { 2.0 } else { (18.0 * sf).round() },
            sidebar_icon_w: if cell_mode { 0.0 } else { (16.0 * sf).round() },
            sidebar_icon_gap: if cell_mode { 0.0 } else { (6.0 * sf).round() },
            sidebar_header_tab_pad_x: if cell_mode { 1.0 } else { (8.0 * sf).round() },
            // Com a barra superior a marca `K` migra para ela.
            sidebar_brand_w: if cell_mode || config.top_bar_height_px > 0.0 {
                0.0
            } else {
                (24.0 * sf).round()
            },

            icon_size: if cell_mode { 0.0 } else { (16.0 * sf).round() },
            status_icon_size: if cell_mode { 0.0 } else { (14.0 * sf).round() },
            tab_icon_w: if cell_mode || !config.tabs.icons {
                0.0
            } else {
                (16.0 * sf).round()
            },
            tab_icon_gap: if cell_mode || !config.tabs.icons {
                0.0
            } else {
                (6.0 * sf).round()
            },
            tabs: config.tabs,
            tab_dirty_in_close_slot: !cell_mode,
            status_bar_item_gap: if cell_mode { 2.0 } else { (16.0 * sf).round() },
            status_bar_item_gap_min: if cell_mode { 1.0 } else { (8.0 * sf).round() },
            status_bar_icon_gap: if cell_mode { 1.0 } else { (5.0 * sf).round() },
            top_bar_h: if cell_mode {
                0.0
            } else {
                config.top_bar_height_px.max(0.0)
            },
            top_bar_pad_x: if cell_mode { 0.0 } else { (8.0 * sf).round() },
            top_bar_item_pad_x: if cell_mode { 1.0 } else { (9.0 * sf).round() },
            top_bar_button_w: if cell_mode { 3.0 } else { (30.0 * sf).round() },
            top_bar_quick_open_max_w: if cell_mode { 0.0 } else { (360.0 * sf).round() },
            menu_item_h: if cell_mode {
                1.0
            } else {
                (ui_lh + 9.0 * sf).round()
            },
            menu_sep_h: if cell_mode { 1.0 } else { (9.0 * sf).round() },
            menu_pad_x: if cell_mode { 2.0 } else { (12.0 * sf).round() },
            menu_pad_y: if cell_mode { 1.0 } else { (5.0 * sf).round() },
            menu_shortcut_gap: if cell_mode { 3.0 } else { (32.0 * sf).round() },
            menu_min_w: if cell_mode {
                24.0
            } else {
                (220.0 * sf).round()
            },
            tooltip_pad_x: if cell_mode { 1.0 } else { (8.0 * sf).round() },
            tooltip_h: if cell_mode {
                1.0
            } else {
                (ui_lh + 9.0 * sf).round()
            },

            mini_pad_x: if cell_mode { 0.0 } else { px(8.0) },
            mini_pad_y: if cell_mode { 0.0 } else { px(2.0) },
            mini_cursor_w: if cell_mode {
                1.0
            } else {
                config.cursor_width_px.max(1.5)
            },
            mini_cursor_v_shrink: if cell_mode { 0.0 } else { px(5.0) },
            mini_cursor_min_h: if cell_mode { 1.0 } else { 4.0 },

            overlay_lh,
            overlay_card_cell_w: if cell_mode {
                1.0
            } else {
                nominal_cell_w.max(7.0)
            },
            overlay_pad: if cell_mode { 1.0 } else { px(8.0) },
            overlay_gap: if cell_mode { 1.0 } else { px(6.0) },
            overlay_input_h: if cell_mode {
                1.0
            } else {
                (overlay_lh + 13.0 * sf).round()
            },
            overlay_item_h: if cell_mode {
                1.0
            } else {
                (overlay_lh + 9.0 * sf).round()
            },
            find_min_viewport: if cell_mode {
                (40.0, 4.0)
            } else {
                (px(180.0), px(60.0))
            },
            find_panel_w_bounds: if cell_mode {
                (36.0, 64.0)
            } else {
                (px(260.0), px(520.0))
            },
            find_right_inset: if cell_mode { 1.0 } else { px(18.0) },
            find_left_margin: if cell_mode { 1.0 } else { px(8.0) },
            find_top_offset: config.tab_bar_height_px.max(0.0)
                + if cell_mode { 0.0 } else { px(8.0) },
            find_btn_w: if cell_mode {
                2.0
            } else {
                (overlay_lh * 1.4).max(28.0 * sf).round()
            },
            find_counter_w: if cell_mode {
                8.0
            } else {
                (overlay_lh * 4.4).max(76.0 * sf).round()
            },
            find_min_input_w: if cell_mode { 8.0 } else { px(90.0) },
            find_replace_btn_w: if cell_mode {
                7.0
            } else {
                (overlay_lh * 3.5).max(72.0 * sf).round()
            },
            find_all_btn_w: if cell_mode {
                3.0
            } else {
                (overlay_lh * 2.2).max(40.0 * sf).round()
            },

            picker_min_viewport: if cell_mode {
                (36.0, 6.0)
            } else {
                (px(200.0), px(100.0))
            },
            picker_panel_w: if cell_mode {
                (8.0, 32.0, 72.0)
            } else {
                (px(40.0), px(280.0), px(640.0))
            },
            picker_v_reserve: if cell_mode { 2.0 } else { px(24.0) },
            picker_top_offset: if cell_mode { 1.0 } else { px(36.0) },
            picker_status_w: if cell_mode {
                12.0
            } else {
                (overlay_lh * 5.0).max(88.0 * sf).round()
            },
            picker_list_gap: if cell_mode { 1.0 } else { px(6.0) },
            picker_header_gap: if cell_mode { 1.0 } else { px(6.0) },
            picker_min_input_w: if cell_mode { 10.0 } else { px(120.0) },

            lsp_min_workspace_w: if cell_mode { 30.0 } else { px(180.0) },
            lsp_v_reserve: if cell_mode { 2.0 } else { px(16.0) },
            completion_panel_w: if cell_mode {
                (2.0, 24.0, 56.0)
            } else {
                (px(24.0), px(260.0), px(460.0))
            },
            completion_margin_x: if cell_mode { 1.0 } else { px(8.0) },
            completion_gap_y: if cell_mode { 0.0 } else { px(2.0) },
            completion_footer_extra: if cell_mode { 0.0 } else { px(2.0) },
            completion_top_margin: if cell_mode { 0.0 } else { px(4.0) },
            card_min_w: if cell_mode { 24.0 } else { px(180.0) },
            hover_w_margin: if cell_mode { 2.0 } else { px(24.0) },
            hover_max_w: if cell_mode { 560.0 } else { px(560.0) },
            sig_max_w: if cell_mode { 580.0 } else { px(580.0) },
            rename_panel_w: if cell_mode {
                (4.0, 20.0, 34.0)
            } else {
                (px(16.0), px(160.0), px(300.0))
            },
            rename_title_gap: if cell_mode { 0.0 } else { px(4.0) },
            file_op_min_viewport: if cell_mode {
                (36.0, 7.0)
            } else {
                (px(220.0), px(120.0))
            },
            file_op_pad: if cell_mode { 1.0 } else { px(16.0) },
            file_op_gap: if cell_mode { 1.0 } else { px(10.0) },
            file_op_btn_h: if cell_mode {
                1.0
            } else {
                (overlay_lh + 11.0 * sf).round()
            },
            file_op_panel_w: if cell_mode {
                (4.0, 32.0, 60.0)
            } else {
                (px(40.0), px(320.0), px(480.0))
            },
            file_op_top_offset: if cell_mode { 2.0 } else { px(48.0) },
            file_op_error_gap: if cell_mode { 0.0 } else { px(4.0) },
            file_op_cancel_w: if cell_mode { 8.0 } else { px(84.0) },
        }
    }
}
