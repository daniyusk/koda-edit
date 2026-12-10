//! Quadros renderizáveis da barra superior, menus e tela inicial.
//!
//! `TopBarFrame` usa apenas arrays fixos e `&'static str` (zero alocações por frame);
//! `MenuOverlayFrame` aloca somente enquanto um menu está aberto e `WelcomeFrame` é
//! reciclado via `FrameScratch`.

use compact_str::CompactString;

use crate::chrome_ids::{ChromeButtonId, ChromeIcon};
use crate::chrome_layout::{TOP_BAR_BUTTON_COUNT, WELCOME_ACTION_COUNT};
use crate::menu::MenuId;
use crate::render_frame::Rect;
use crate::theme::Rgba8;

/// Controle clicável do chrome com estados visuais de foco/realce.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChromeControlFrame {
    /// Identificador semântico (ação, *tooltip* e nome acessível).
    pub id: ChromeButtonId,
    /// Retângulo clicável.
    pub rect: Rect,
    /// Ícone vetorial, quando o controle é representado por ícone.
    pub icon: Option<ChromeIcon>,
    /// Ponteiro sobre o controle.
    pub hovered: bool,
    /// Estado ativo/ligado (menu aberto, painel visível).
    pub active: bool,
}

impl ChromeControlFrame {
    /// Controle vazio (retângulo nulo) usado como preenchimento de arrays fixos.
    pub const EMPTY: Self = Self {
        id: ChromeButtonId::QuickOpen,
        rect: Rect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        },
        icon: None,
        hovered: false,
        active: false,
    };
}

/// Barra superior com marca, menus, Quick Open e ações frequentes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TopBarFrame {
    /// Retângulo total da barra.
    pub rect: Rect,
    /// Slot da marca `K`.
    pub brand: Rect,
    /// Títulos de menu (`File`, `Edit`, `View`, `Git`).
    pub menus: [ChromeControlFrame; MenuId::BAR.len()],
    /// Caixa de Quick Open (`rect.width == 0` quando oculta).
    pub quick_open: ChromeControlFrame,
    /// Rótulo da caixa de Quick Open.
    pub quick_open_label: &'static str,
    /// Atalho exibido à direita da caixa de Quick Open.
    pub quick_open_hint: &'static str,
    /// Botões de ícone à direita.
    pub buttons: [ChromeControlFrame; TOP_BAR_BUTTON_COUNT],
    /// Fundo da barra.
    pub bg: Rgba8,
    /// Linha divisória inferior.
    pub border_color: Rgba8,
    /// Texto principal.
    pub fg: Rgba8,
    /// Texto secundário (dicas).
    pub dim_fg: Rgba8,
    /// Fundo de controles sob o ponteiro.
    pub hover_bg: Rgba8,
    /// Fundo de controles ativos.
    pub active_bg: Rgba8,
    /// Fundo da caixa de Quick Open.
    pub input_bg: Rgba8,
    /// Cor de destaque (foco).
    pub accent: Rgba8,
}

/// Entrada resolvida de um menu aberto.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuItemFrame {
    /// Retângulo da entrada (ou separador).
    pub rect: Rect,
    /// Rótulo.
    pub label: &'static str,
    /// Atalho formatado conforme a plataforma.
    pub shortcut: CompactString,
    /// `false` quando o comando não se aplica ao contexto.
    pub enabled: bool,
    /// Entrada destacada (teclado ou ponteiro).
    pub selected: bool,
    /// Linha separadora.
    pub is_separator: bool,
    /// Ícone à esquerda do rótulo.
    pub icon: Option<crate::chrome_ids::ChromeIcon>,
}

/// Menu suspenso ou de contexto.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuOverlayFrame {
    /// Painel externo.
    pub bounds: Rect,
    /// Menu exibido.
    pub menu: MenuId,
    /// Entradas na ordem de exibição.
    pub items: Vec<MenuItemFrame>,
    /// `x` inicial dos rótulos.
    pub label_x: f32,
    /// Centro horizontal da coluna de ícones (`label_x` já a contorna).
    pub icon_cx: f32,
    /// Borda direita dos atalhos.
    pub shortcut_right: f32,
    /// Fundo do painel.
    pub bg: Rgba8,
    /// Borda do painel.
    pub border_color: Rgba8,
    /// Texto das entradas.
    pub fg: Rgba8,
    /// Texto de atalhos.
    pub dim_fg: Rgba8,
    /// Texto de entradas desabilitadas.
    pub disabled_fg: Rgba8,
    /// Fundo da entrada destacada.
    pub selected_bg: Rgba8,
    /// Indicador lateral de foco da entrada destacada.
    pub accent: Rgba8,
    /// Cor das linhas separadoras.
    pub separator_color: Rgba8,
}

/// Ação primária da tela inicial.
#[derive(Debug, Clone, PartialEq)]
pub struct WelcomeActionFrame {
    /// Controle clicável.
    pub control: ChromeControlFrame,
    /// Rótulo.
    pub label: &'static str,
    /// Atalho formatado.
    pub shortcut: CompactString,
}

/// Workspace recente listado na tela inicial.
#[derive(Debug, Clone, PartialEq)]
pub struct WelcomeRecentFrame {
    /// Controle clicável.
    pub control: ChromeControlFrame,
    /// Nome da pasta.
    pub name: CompactString,
    /// Caminho completo (secundário).
    pub path: CompactString,
}

/// Tela inicial exibida sobre um documento vazio sem caminho.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WelcomeFrame {
    /// Área do editor coberta.
    pub area: Rect,
    /// Marca `K` (largura `0.0` quando oculta).
    pub logo: Rect,
    /// Linha do título.
    pub title: Rect,
    /// Linha do subtítulo.
    pub subtitle: Rect,
    /// Cabeçalho `Start`.
    pub start_header: Rect,
    /// Ações primárias.
    pub actions: Vec<WelcomeActionFrame>,
    /// Cabeçalho `Recent` (largura `0.0` sem recentes).
    pub recent_header: Rect,
    /// Workspaces recentes.
    pub recents: Vec<WelcomeRecentFrame>,
    /// Texto principal.
    pub fg: Rgba8,
    /// Texto secundário.
    pub dim_fg: Rgba8,
    /// Cor de links/ações.
    pub link_fg: Rgba8,
    /// Fundo de controles sob o ponteiro.
    pub hover_bg: Rgba8,
}

impl WelcomeFrame {
    /// Quantidade de ações primárias.
    pub const ACTIONS: usize = WELCOME_ACTION_COUNT;
}
