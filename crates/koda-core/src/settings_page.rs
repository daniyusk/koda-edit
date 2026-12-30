//! Estado e modelo visual zero-alocação da página nativa de Configurações
//! (`PaneItem::Settings`), aberta como aba ao lado dos arquivos abertos.

use crate::arena::PaneId;
use crate::config::ThemePreset;
use crate::i18n::Lang;
use crate::overlay::MiniInput;
use crate::render_frame::{MiniInputVisual, Rect, ScrollbarVisual};
use crate::tab_style::{TabClose, TabHighlight, TabWidth};
use crate::theme::Rgba8;

/// Controle interativo dentro da página de Configurações.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsControlId {
    /// Campo de busca de configurações no topo da página.
    FilterInput,
    /// Alterna aparência para seguir o sistema operacional (`System`).
    ThemeModeSystem,
    /// Alterna aparência para `Light`.
    ThemeModeLight,
    /// Alterna aparência para `Dark`.
    ThemeModeDark,
    /// Seleciona diretamente um preset de cor (22 opções).
    ThemePreset(ThemePreset),
    /// Idioma da interface (`None` segue o sistema).
    Language(Option<Lang>),
    /// Regra de largura das abas.
    TabWidth(TabWidth),
    /// Quando o botão de fechar aparece.
    TabClose(TabClose),
    /// Linha da aba ativa.
    TabHighlight(TabHighlight),
    /// Mostra o ícone do tipo de arquivo nas abas.
    ToggleTabIcons,
    /// Barra de abas mais baixa.
    ToggleTabCompact,
    /// Diminui o tamanho da fonte (`-1 px`).
    FontSizeDown,
    /// Aumenta o tamanho da fonte (`+1 px`).
    FontSizeUp,
    /// Restaura o tamanho padrão da fonte (`14 px`).
    FontSizeReset,
    /// Seleciona tamanho de tabulação (`2`, `4` ou `8`).
    TabSize(u8),
    /// Alterna quebra visual de linha (`word_wrap`).
    ToggleWordWrap,
    /// Alterna formatação ao salvar (`format_on_save`).
    ToggleFormatOnSave,
    /// Alterna piscar automático do cursor (`cursor_blink`).
    ToggleCursorBlink,
    /// Alterna rolagem suave (`smooth_scroll`).
    ToggleSmoothScroll,
    /// Exibe ou oculta a barra de status inferior.
    ToggleStatusBar,
    /// Alterna `git_inline_blame`.
    ToggleInlineBlame,
    /// Alterna compactação de pastas com filho único no Explorador.
    ToggleAutoFoldDirs,
    /// Abre `config.toml` em uma aba do editor.
    OpenConfigToml,
    /// Abre o gerenciador de confiança do workspace.
    ManageTrust,
}

/// Alvo de clique/hover dentro da página de Configurações.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingsHit {
    /// Fundo neutro da página.
    Area,
    /// Campo `Search settings…`.
    FilterInput {
        /// Retângulo interno do texto.
        text_rect: Rect,
    },
    /// Botão, chip ou alternador específico.
    Control(SettingsControlId),
    /// Trilho da barra de rolagem vertical da página.
    ScrollbarTrack {
        /// Retângulo completo do trilho.
        track_rect: Rect,
    },
}

/// Botão/chip clicável ou cartão de tema com amostra de cores (`Copy`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingsChipVisual {
    /// Identificador semântico disparado ao clicar.
    pub id: SettingsControlId,
    /// Retângulo clicável.
    pub rect: Rect,
    /// Rótulo curto exibido no chip/cartão.
    pub label: &'static str,
    /// Destaque ativo.
    pub active: bool,
    /// Destaque sob o ponteiro.
    pub hovered: bool,
    /// Controle focado via navegação por teclado (`↑`/`↓`/`Tab`).
    pub focused: bool,
    /// Paleta resumida `[editor_bg, accent, keyword]` quando representa um preset de tema.
    pub swatch: Option<[Rgba8; 3]>,
}

/// Linha visual dentro da página de Configurações.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingsRowVisual {
    /// Cabeçalho de seção (`Appearance`, `Color Theme`, `Editor`, `Workbench & Git`).
    SectionHeader {
        /// Retângulo do cabeçalho.
        rect: Rect,
        /// Título da seção.
        title: &'static str,
    },
    /// Item de configuração com título, descrição, valor atual e até 4 controles.
    SettingItem {
        /// Retângulo da linha.
        rect: Rect,
        /// Título da configuração.
        title: &'static str,
        /// Descrição breve abaixo do título.
        description: &'static str,
        /// Fatia `(offset, len)` em [`SettingsPageFrame::text_arena`] do valor atual opcional.
        value: (u32, u32),
        /// Botões/segmentos/toggles à direita (preenchidos a partir do índice 0).
        buttons: [Option<SettingsChipVisual>; 4],
    },
    /// Fileira de até 3 cartões de tema lado a lado com amostras de cor ao vivo.
    ThemeCardRow {
        /// Quantidade de cartões preenchidos nesta fileira (`1..=3`).
        count: u8,
        /// Cartões de tema desta fileira.
        cards: [SettingsChipVisual; 3],
    },
}

/// Quadro visual completo reciclável de uma página de Configurações (`0 alocações/frame`).
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsPageFrame {
    /// Painel BSP dono da aba Settings.
    pub pane_id: PaneId,
    /// Área útil abaixo da barra de abas.
    pub bounds: Rect,
    /// Retângulo recortado da lista rolável abaixo do cabeçalho de busca.
    pub body_rect: Rect,
    /// Retângulo da faixa de cabeçalho fixa (título + campo de filtro).
    pub header_rect: Rect,
    /// Campo de busca `Search settings…`.
    pub filter: MiniInputVisual,
    /// Botão superior direito `Open config.toml`.
    pub open_config_btn: SettingsChipVisual,
    /// Arena reciclável de textos curtos de valores.
    pub text_arena: String,
    /// Linhas visíveis recortadas a `body_rect`.
    pub rows: Vec<SettingsRowVisual>,
    /// Barra de rolagem vertical opcional.
    pub scrollbar_v: Option<ScrollbarVisual>,
    /// Fundo principal (mesmo de `EditorBg`).
    pub background: Rgba8,
    /// Fundo elevado de cartões/chips.
    pub surface_bg: Rgba8,
    /// Cor da borda de cartões/separadores.
    pub border_color: Rgba8,
    /// Texto principal.
    pub fg: Rgba8,
    /// Texto secundário.
    pub dim_fg: Rgba8,
    /// Cor de destaque (ativo).
    pub accent: Rgba8,
    /// Fundo de realce sob o ponteiro.
    pub hover_bg: Rgba8,
    /// Fundo do chip/cartão selecionado.
    pub selected_bg: Rgba8,
    /// Indica se o painel detém o foco.
    pub is_focused: bool,
}

impl SettingsPageFrame {
    /// Fatia UTF-8 armazenada em [`Self::text_arena`].
    #[inline]
    #[must_use]
    pub fn text(&self, range: (u32, u32)) -> &str {
        let start = range.0 as usize;
        let end = start
            .saturating_add(range.1 as usize)
            .min(self.text_arena.len());
        self.text_arena.get(start..end).unwrap_or("")
    }
}

/// Estado interativo persistente da página de Configurações.
#[derive(Debug, Clone)]
pub struct SettingsPageState {
    /// Campo de pesquisa `Search settings…`.
    pub filter: MiniInput,
    /// `true` quando o teclado digita no campo de filtro.
    pub filter_focused: bool,
    /// Deslocamento vertical de rolagem em pixels lógicos.
    pub scroll_y: f32,
    /// Altura total do conteúdo filtrado no último frame.
    pub content_height: f32,
    /// Altura útil da viewport rolável no último frame.
    pub viewport_height: f32,
    /// Controle atualmente sob o ponteiro.
    pub hovered: Option<SettingsControlId>,
    /// Controle atualmente focado pela navegação por teclado (`↑`/`↓`/`Tab`).
    pub focused_control: Option<SettingsControlId>,
    /// Lista ordenada reciclável `(id, content_y_top, content_y_bottom)` dos controles filtrados.
    pub(crate) nav_controls: Vec<(SettingsControlId, f32, f32)>,
}

impl Default for SettingsPageState {
    fn default() -> Self {
        Self {
            filter: MiniInput::new("Search settings…"),
            filter_focused: true,
            scroll_y: 0.0,
            content_height: 0.0,
            viewport_height: 400.0,
            hovered: None,
            focused_control: None,
            nav_controls: Vec::new(),
        }
    }
}

impl SettingsPageState {
    /// Acesso simultâneo ao texto do filtro e à lista reciclável de controles navegáveis.
    #[inline]
    pub(crate) fn filter_and_nav_mut(&mut self) -> (&str, &mut Vec<(SettingsControlId, f32, f32)>) {
        (self.filter.text(), &mut self.nav_controls)
    }

    /// Ajusta `scroll_y` para manter a faixa vertical `[y_top, y_bottom]` visível.
    pub fn scroll_to_reveal(&mut self, y_top: f32, y_bottom: f32) {
        let vp = self.viewport_height.max(1.0);
        if y_top < self.scroll_y {
            self.scroll_y = y_top;
        } else if y_bottom > self.scroll_y + vp {
            self.scroll_y = y_bottom - vp;
        }
        self.clamp_scroll();
    }
    /// Ajusta a rolagem vertical respeitando os limites do conteúdo atual.
    pub fn scroll_by(&mut self, dy: f32) {
        let max_scroll = (self.content_height - self.viewport_height).max(0.0);
        self.scroll_y = (self.scroll_y + dy).clamp(0.0, max_scroll);
    }

    /// Garante que `scroll_y` fique dentro do limite após mudar filtro ou janela.
    pub fn clamp_scroll(&mut self) {
        let max_scroll = (self.content_height - self.viewport_height).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, max_scroll);
    }
}
