//! Configuração declarativa do editor ([`EditorConfig`]) e parsing recuperável
//! via `toml-spanner` (zero `serde`, linha/coluna exatas em diagnósticos).
//!
//! # Invariante 6 da Fase 3
//!
//! Erros de sintaxe ou validação jamais abortam a sessão nem descartam a
//! configuração válida anterior: [`parse_editor_config_toml`] coleta todos os
//! diagnósticos com `(line, col)` 1-based e só produz uma nova
//! `Arc<EditorConfig>` quando não há erros críticos.

use crate::i18n::Lang;
use crate::tab_style::{TabClose, TabHighlight, TabStyle, TabWidth};
use std::sync::Arc;

use compact_str::CompactString;
use toml_spanner::{Arena, Item, Span, Table, Value};

use crate::action::KeyStroke;
use crate::keymap::parse_single_key_stroke;

/// Corpo padrão da fonte de código, em pixels lógicos.
pub const DEFAULT_FONT_SIZE_PX: f32 = 14.5;

/// Predefinição de tema visual do editor (inclui suporte ao tema do sistema e 21 paletas).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemePreset {
    /// Segue automaticamente a aparência clara/escura do sistema operacional.
    System,
    /// Tema escuro padrão moderno do `koda-edit`.
    #[default]
    Dark,
    /// Tema claro de alto contraste.
    Light,
    /// Tema escuro clássico legado (alto contraste em grafite profundo).
    LegacyDark,
    /// Catppuccin Mocha (escuro).
    CatppuccinMocha,
    /// Catppuccin Macchiato (escuro médio).
    CatppuccinMacchiato,
    /// Catppuccin Latte (claro).
    CatppuccinLatte,
    /// Dracula (escuro vibrante).
    Dracula,
    /// Everforest Dark (floresta quente).
    EverforestDark,
    /// Everforest Light (pergaminho suave).
    EverforestLight,
    /// Tokyo Night (azul noturno).
    TokyoNight,
    /// Tokyo Night Storm.
    TokyoNightStorm,
    /// Vesper (minimalista preto-âmbar).
    Vesper,
    /// Solarized Dark.
    SolarizedDark,
    /// Solarized Light.
    SolarizedLight,
    /// Monokai Pro.
    Monokai,
    /// One Dark Pro.
    OneDark,
    /// Gruvbox Dark.
    GruvboxDark,
    /// Nord (ártico).
    Nord,
    /// Rosé Pine.
    RosePine,
    /// GitHub Dark.
    GitHubDark,
    /// GitHub Light.
    GitHubLight,
}

impl ThemePreset {
    /// Lista ordenada exibida no seletor de temas e paleta de comandos.
    pub const ALL: &'static [Self] = &[
        Self::System,
        Self::Dark,
        Self::Light,
        Self::LegacyDark,
        Self::CatppuccinMocha,
        Self::CatppuccinMacchiato,
        Self::CatppuccinLatte,
        Self::Dracula,
        Self::EverforestDark,
        Self::EverforestLight,
        Self::TokyoNight,
        Self::TokyoNightStorm,
        Self::Vesper,
        Self::SolarizedDark,
        Self::SolarizedLight,
        Self::Monokai,
        Self::OneDark,
        Self::GruvboxDark,
        Self::Nord,
        Self::RosePine,
        Self::GitHubDark,
        Self::GitHubLight,
    ];

    /// Nome canônico usado no `config.toml`.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Dark => "dark",
            Self::Light => "light",
            Self::LegacyDark => "legacy-dark",
            Self::CatppuccinMocha => "catppuccin-mocha",
            Self::CatppuccinMacchiato => "catppuccin-macchiato",
            Self::CatppuccinLatte => "catppuccin-latte",
            Self::Dracula => "dracula",
            Self::EverforestDark => "everforest-dark",
            Self::EverforestLight => "everforest-light",
            Self::TokyoNight => "tokyo-night",
            Self::TokyoNightStorm => "tokyo-night-storm",
            Self::Vesper => "vesper",
            Self::SolarizedDark => "solarized-dark",
            Self::SolarizedLight => "solarized-light",
            Self::Monokai => "monokai",
            Self::OneDark => "one-dark",
            Self::GruvboxDark => "gruvbox-dark",
            Self::Nord => "nord",
            Self::RosePine => "rose-pine",
            Self::GitHubDark => "github-dark",
            Self::GitHubLight => "github-light",
        }
    }

    /// Nome amigável exibido na interface e no seletor de temas.
    #[inline]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::System => "System (Follow OS Theme)",
            Self::Dark => "Default Dark",
            Self::Light => "Default Light",
            Self::LegacyDark => "Legacy Dark",
            Self::CatppuccinMocha => "Catppuccin Mocha",
            Self::CatppuccinMacchiato => "Catppuccin Macchiato",
            Self::CatppuccinLatte => "Catppuccin Latte",
            Self::Dracula => "Dracula",
            Self::EverforestDark => "Everforest Dark",
            Self::EverforestLight => "Everforest Light",
            Self::TokyoNight => "Tokyo Night",
            Self::TokyoNightStorm => "Tokyo Night Storm",
            Self::Vesper => "Vesper",
            Self::SolarizedDark => "Solarized Dark",
            Self::SolarizedLight => "Solarized Light",
            Self::Monokai => "Monokai Pro",
            Self::OneDark => "One Dark Pro",
            Self::GruvboxDark => "Gruvbox Dark",
            Self::Nord => "Nord",
            Self::RosePine => "Rosé Pine",
            Self::GitHubDark => "GitHub Dark",
            Self::GitHubLight => "GitHub Light",
        }
    }

    /// Categoria curta (`"System"`, `"Light"`, `"Dark"`) exibida no seletor de temas.
    #[inline]
    pub const fn category_label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light
            | Self::CatppuccinLatte
            | Self::EverforestLight
            | Self::SolarizedLight
            | Self::GitHubLight => "Light",
            _ => "Dark",
        }
    }

    /// `true` quando a paleta efetiva é clara.
    #[inline]
    pub const fn is_light_with_system(self, system_dark: bool) -> bool {
        match self {
            Self::System => !system_dark,
            Self::Light
            | Self::CatppuccinLatte
            | Self::EverforestLight
            | Self::SolarizedLight
            | Self::GitHubLight => true,
            _ => false,
        }
    }

    /// Analisa nomes e aliases comuns de `config.toml` e comandos.
    #[must_use]
    pub fn from_config_str(raw: &str) -> Option<Self> {
        let mut norm = String::with_capacity(raw.len());
        for ch in raw.trim().chars() {
            match ch {
                '_' | ' ' => norm.push('-'),
                _ => norm.push(ch.to_ascii_lowercase()),
            }
        }
        Some(match norm.as_str() {
            "system" | "auto" => Self::System,
            "dark" | "default-dark" => Self::Dark,
            "light" | "default-light" => Self::Light,
            "legacy-dark" | "legacy" => Self::LegacyDark,
            "catppuccin" | "catppuccin-mocha" | "mocha" => Self::CatppuccinMocha,
            "catppuccin-macchiato" | "macchiato" => Self::CatppuccinMacchiato,
            "catppuccin-latte" | "latte" => Self::CatppuccinLatte,
            "dracula" => Self::Dracula,
            "everforest" | "everforest-dark" | "even-forest" => Self::EverforestDark,
            "everforest-light" => Self::EverforestLight,
            "tokyo-night" | "tokyonight" => Self::TokyoNight,
            "tokyo-night-storm" | "tokyonight-storm" => Self::TokyoNightStorm,
            "vesper" => Self::Vesper,
            "solarized" | "solarized-dark" => Self::SolarizedDark,
            "solarized-light" => Self::SolarizedLight,
            "monokai" | "monokai-pro" => Self::Monokai,
            "one-dark" | "one-dark-pro" | "onedark" => Self::OneDark,
            "gruvbox" | "gruvbox-dark" => Self::GruvboxDark,
            "nord" => Self::Nord,
            "rose-pine" | "rosepine" => Self::RosePine,
            "github-dark" => Self::GitHubDark,
            "github-light" => Self::GitHubLight,
            _ => return None,
        })
    }
}

/// Modo de renderização de sublinhado ondulado (*undercurl*) na TUI (`[tui].undercurl`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TuiUndercurlMode {
    /// Detecta suporte via probing/capacidades do terminal, com fallback para `CSI 4 m`.
    #[default]
    Auto,
    /// Emite sempre `CSI 4:3 m` + `CSI 58:2::R:G:B m`.
    Force,
    /// Usa sempre sublinhado simples `CSI 4 m`.
    Off,
}

/// Profundidade de cor emitida pelo renderizador TUI (`[tui].color_mode`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TuiColorMode {
    /// Detecta automaticamente `COLORTERM`/`TERM` (`truecolor`, `256` ou `16`).
    #[default]
    Auto,
    /// RGB de 24 bits (`38;2;R;G;B` / `48;2;R;G;B`).
    Truecolor,
    /// Paleta xterm de 256 cores.
    Color256,
    /// Paleta ANSI básica de 16 cores.
    Color16,
}

/// Estratégia de encapsulamento OSC 52 em sessões `tmux` (`[tui].osc52_tmux_passthrough`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Osc52TmuxPassthrough {
    /// Detecta `$TMUX` e aplica encapsulamento DCS quando ativo.
    #[default]
    Auto,
    /// Emite sequência OSC 52 crua sem encapsulamento DCS.
    Raw,
    /// Força encapsulamento DCS `\x1bPtmux;\x1b...\x1b\\`.
    Dcs,
}

/// Modo de operação do Crash-Recovery WAL (`[recovery].mode` em `config.toml`).
///
/// Por construção *privacy-first*, o padrão absoluto é [`Self::Off`] (zero bytes
/// gravados em disco sem opt-in explícito).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecoveryMode {
    /// Desativado (padrão *privacy-first* absoluto: zero gravação de recovery em disco).
    #[default]
    Off,
    /// Criptografia AEAD (`XChaCha20-Poly1305`) com chave de 256 bits armazenada
    /// no cofre nativo do SO (Credential Manager / Keychain / Secret Service).
    Keychain,
    /// Arquivo local restrito exclusivamente ao usuário (`0o600` no Unix / ACL exclusiva no Windows).
    Local0600,
}

impl RecoveryMode {
    /// Nome canônico no `config.toml`.
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Keychain => "keychain",
            Self::Local0600 => "local_0600",
        }
    }

    /// Retorna `true` quando o WAL opt-in está ativo (`Keychain` ou `Local0600`).
    #[inline]
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Intervalo padrão de coalescência em lote do WAL no worker (1500 ms = 1,5 s).
pub const DEFAULT_WAL_FLUSH_INTERVAL_MS: u64 = 1_500;

/// Configurações do Crash-Recovery WAL opt-in (`[recovery]` em `config.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RecoveryConfig {
    /// Política de persistência do WAL (`"off" | "keychain" | "local_0600"`, padrão `"off"`).
    pub mode: RecoveryMode,
    /// Intervalo alvo de flush em lote no worker em ms (`500..=10_000`, padrão `1500`).
    pub flush_interval_ms: u64,
}

impl Default for RecoveryConfig {
    #[inline]
    fn default() -> Self {
        Self {
            mode: RecoveryMode::Off,
            flush_interval_ms: DEFAULT_WAL_FLUSH_INTERVAL_MS,
        }
    }
}

/// Configurações de persistência de sessão e histórico recente (`[session]` em `config.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionSettingsConfig {
    /// Habilita persistência de sessão (`sessions/*.ksess`), histórico recente e WAL (padrão `true`).
    pub enabled: bool,
    /// Opt-in explícito de privacidade para persistir termos de busca/substituição em `0x0003 (FIND_HIST)` (padrão `false`).
    pub persist_search_history: bool,
    /// Quantidade máxima de projetos mantidos em `recent_workspaces.toml` (`1..=100`, padrão `20`).
    pub max_recent_workspaces: usize,
}

impl Default for SessionSettingsConfig {
    #[inline]
    fn default() -> Self {
        Self {
            enabled: true,
            persist_search_history: false,
            max_recent_workspaces: 20,
        }
    }
}

/// Teto padrão em bytes para exportação ao clipboard do SO (`128 MiB`).
pub const DEFAULT_CLIPBOARD_OS_MAX_BYTES: usize = 128 * 1024 * 1024;

/// Teto padrão em bytes brutos para transmissão chunked via OSC 5522 (`4 MiB`).
pub const DEFAULT_OSC5522_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Teto padrão em bytes brutos antes da codificação Base64 no OSC 52 (`74_984`).
pub const DEFAULT_OSC52_MAX_BYTES: usize = 74_984;

/// Configurações específicas do frontend terminal nativo (`[tui]` em `config.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TuiConfig {
    /// Política de undercurl (`"auto" | "force" | "off"`, padrão `"auto"`).
    pub undercurl: TuiUndercurlMode,
    /// Profundidade de cor (`"auto" | "truecolor" | "256" | "16"`, padrão `"auto"`).
    pub color_mode: TuiColorMode,
    /// Timeout de desambiguação de tecla `ESC` solitária em ms (padrão `35`).
    pub escape_timeout_ms: u64,
    /// Habilita relatórios de movimento do mouse sem botão pressionado (padrão `false`).
    pub mouse_hover: bool,
    /// Limite máximo em bytes brutos transmitidos em chunks via OSC 5522 (padrão `4 MiB`).
    pub osc5522_max_bytes: usize,
    /// Limite máximo em bytes brutos antes da codificação Base64 no OSC 52 (padrão `74_984`).
    pub osc52_max_bytes: usize,
    /// Política de passthrough OSC 52 no `tmux` (`"auto" | "raw" | "dcs"`, padrão `"auto"`).
    pub osc52_tmux_passthrough: Osc52TmuxPassthrough,
}

impl Default for TuiConfig {
    #[inline]
    fn default() -> Self {
        Self {
            undercurl: TuiUndercurlMode::Auto,
            color_mode: TuiColorMode::Auto,
            escape_timeout_ms: 35,
            mouse_hover: false,
            osc5522_max_bytes: DEFAULT_OSC5522_MAX_BYTES,
            osc52_max_bytes: DEFAULT_OSC52_MAX_BYTES,
            osc52_tmux_passthrough: Osc52TmuxPassthrough::Auto,
        }
    }
}

/// Lista padrão de atalhos interceptados enquanto o foco está em `FocusTarget::Terminal`.
pub const DEFAULT_TERMINAL_INTERCEPT_KEYS: &[&str] = &[
    "Ctrl+`",
    "Ctrl+Shift+C",
    "Ctrl+Shift+V",
    "Ctrl+Shift+Up",
    "Ctrl+Shift+Down",
    "Ctrl+Shift+Space",
    "Ctrl+PageUp",
    "Ctrl+PageDown",
];

/// Configurações do terminal integrado nativo (`[terminal]` em `config.toml`).
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalConfig {
    /// Caminho ou nome do shell preferencial (`None` = shell padrão do sistema).
    pub shell: Option<CompactString>,
    /// Teto rígido em bytes do histórico de scrollback aparado (padrão `8 MiB`).
    pub scrollback_bytes: usize,
    /// Sincroniza a raiz do `SidebarDock` ao receber `OSC 7`/`OSC 9;9` (padrão `true`).
    pub sync_explorer_cwd: bool,
    /// Altura padrão em pixels lógicos do painel inferior `BottomDock` (padrão `240.0`).
    pub default_height_px: f32,
    /// Atalhos textuais interceptados pelo editor mesmo com o terminal focado.
    pub intercept_keys: Vec<CompactString>,
    /// Versão pré-analisada de `intercept_keys` para avaliação `O(K)` sem alocação.
    pub intercept_strokes: Vec<KeyStroke>,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        let intercept_keys: Vec<CompactString> = DEFAULT_TERMINAL_INTERCEPT_KEYS
            .iter()
            .map(|&s| CompactString::new(s))
            .collect();
        let intercept_strokes = intercept_keys
            .iter()
            .filter_map(|s| parse_single_key_stroke(s.as_str()))
            .collect();
        Self {
            shell: None,
            scrollback_bytes: 8 * 1024 * 1024,
            sync_explorer_cwd: true,
            default_height_px: 240.0,
            intercept_keys,
            intercept_strokes,
        }
    }
}

/// Diagnóstico preciso de erro/aviso encontrado ao analisar `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDiagnostic {
    /// Linha 1-based no arquivo `config.toml`.
    pub line: u32,
    /// Coluna 1-based (em bytes/caracteres da linha) no arquivo `config.toml`.
    pub col: u32,
    /// Mensagem descritiva para exibição na barra de status ou log local.
    pub message: CompactString,
}

impl ConfigDiagnostic {
    /// Formata o diagnóstico como `"L<line>:C<col> <message>"`.
    pub fn format_short(&self) -> CompactString {
        CompactString::new(format!("L{}:C{} {}", self.line, self.col, self.message))
    }
}

/// Resultado do parsing recuperável de `config.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigParseOutcome {
    /// Nova configuração validada pronta para troca atômica via `Arc`, ou `None`
    /// quando houver erros de sintaxe/validação (preservando a configuração ativa).
    pub config: Option<Arc<EditorConfig>>,
    /// Lista ordenada de diagnósticos com linha e coluna exatas.
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// Configuração completa, imutável e compartilhável (`Arc<EditorConfig>`) do `koda-edit`.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorConfig {
    /// Família tipográfica preferencial (vazio usa a cadeia padrão do sistema).
    pub font_family: CompactString,
    /// Tamanho lógico da fonte em pixels (`[8.0, 72.0]`).
    pub font_size_px: f32,
    /// Altura de cada linha visual em pixels (derivada da fonte escalada).
    pub line_height_px: f32,
    /// Altura natural da fonte em pixels, base dos controles do chrome e das células do
    /// terminal (`0.0` reutiliza [`Self::line_height_px`]).
    pub ui_line_height_px: f32,
    /// Quantidade de espaços por parada de tabulação (`[1, 16]`).
    pub tab_size: u8,
    /// Habilita quebra visual de linha (*soft-wrap*) nas views abertas.
    pub word_wrap: bool,
    /// Path and nearest declaration above the editor.
    pub breadcrumbs: bool,
    /// Clickable code overview.
    pub minimap: bool,
    /// Include source symbols in navigation.
    pub outline: bool,
    /// Close brackets and quotes as they are typed, and wrap selections in them.
    pub auto_close_pairs: bool,
    /// Predefinição de tema visual (`Dark` ou `Light`).
    pub theme: ThemePreset,
    /// Habilita piscar automático do cursor (com timeout de inatividade).
    pub cursor_blink: bool,
    /// Habilita interpolação suave na roda do mouse (`LineDelta`).
    pub smooth_scroll: bool,
    /// Desativa animações decorativas (útil para acessibilidade e PCs low-end, padrão `false`).
    pub reduced_motion: bool,
    /// Limite máximo em bytes exportado para a área de transferência do SO (padrão `128 MiB`).
    pub clipboard_os_max_bytes: usize,

    // --- Métricas geométricas de layout ---
    /// Espaçamento horizontal (em cada lado) dentro da calha de números de linha.
    pub gutter_padding_px: f32,
    /// Exibe a barra de status inferior (`[editor] status_bar`, padrão `true`).
    pub status_bar_visible: bool,
    /// Altura da barra de status inferior em pixels (`0.0` oculta a barra).
    pub status_bar_height_px: f32,
    /// Altura da barra superior com menus e ações frequentes (`0.0` oculta; o frontend
    /// desktop a habilita, o TUI usa `F10` para os menus).
    pub top_bar_height_px: f32,
    /// Altura da barra de abas no topo de cada painel BSP (`0.0` oculta).
    pub tab_bar_height_px: f32,
    /// Aparência das abas do editor (`[tabs]`).
    pub tabs: TabStyle,
    /// Idioma da interface (`[editor] language`); `None` segue o sistema operacional.
    pub language: Option<Lang>,
    /// Largura da barra de rolagem vertical em pixels (`0.0` oculta).
    pub scrollbar_width_px: f32,
    /// Espessura em pixels dos divisores entre painéis BSP.
    pub pane_divider_px: f32,
    /// Largura visual do cursor em pixels.
    pub cursor_width_px: f32,

    // --- Tetos de segurança da Fase 3 (ADR-003) ---
    /// Limite máximo de bytes do documento para habilitar parsing Tree-sitter completo.
    pub max_syntax_bytes: usize,
    /// Limite máximo de bytes na maior linha lógica para habilitar Tree-sitter completo.
    pub max_syntax_line_bytes: usize,
    /// Teto máximo de ocorrências de busca materializadas em `Vec<MatchSpan>`.
    pub max_search_matches: usize,
    /// Orçamento máximo de materialização em RAM antes de `Replace All` fazer streaming em disco.
    pub replace_all_ram_budget_bytes: usize,
    /// Tamanho máximo por arquivo em disco varrido na busca global do workspace (padrão `4 MiB`).
    pub max_workspace_search_file_bytes: usize,
    /// Teto máximo de ocorrências emitidas na busca global (`20_000` padrão, configurável até `50_000`).
    pub max_workspace_search_matches: usize,

    // --- Tetos de segurança da Fase 4 (ADR-004) ---
    /// Limite máximo de bytes do documento para habilitar sincronização LSP (`didOpen`/`didChange`).
    pub max_lsp_bytes: usize,
    /// Limite máximo de bytes na maior linha lógica para habilitar sincronização LSP.
    pub max_lsp_line_bytes: usize,

    // --- Pipeline de formatação da Fase 5 (ADR-005) ---
    /// Quando `true`, executa formatação automática antes de salvar (`Action::Save`).
    pub format_on_save: bool,
    /// Limite máximo de bytes do documento para formatação (`O(1)` via `TextSummary`, padrão 2 MiB).
    pub max_format_bytes: usize,
    /// Limite máximo de bytes na maior linha lógica para formatação (`O(1)`, padrão 64 KiB).
    pub max_format_line_bytes: usize,
    /// Timeout rígido em milissegundos para formatação manual (`:format`, padrão 3000 ms).
    pub format_timeout_ms: u64,
    /// Timeout rígido em milissegundos para *format-on-save* (padrão 1000 ms).
    pub format_on_save_timeout_ms: u64,

    // --- Integração Git da Fase 6A (ADR-006) ---
    /// Limite máximo de bytes do documento/blob para diff e blame Git (`O(1)`, padrão 4 MiB).
    pub max_git_diff_bytes: usize,
    /// Limite máximo de bytes na maior linha lógica para diff e blame Git (`O(1)`, padrão 32 KiB).
    pub max_git_diff_line_bytes: usize,
    /// Habilita exibição inline esmaecida de `git blame` na linha do cursor (padrão `false`).
    pub git_inline_blame: bool,

    // --- Explorador de Arquivos Virtualizado da Fase 6A (ADR-006) ---
    /// Exibe a barra lateral automaticamente ao abrir um workspace no app desktop (padrão `true`).
    pub sidebar_visible: bool,
    /// Largura lógica inicial da barra lateral em pixels (`[160.0, 520.0]`, padrão `212.0`).
    pub sidebar_width_px: f32,
    /// Compacta cadeias de diretórios com filho único (`a/b/c`, padrão `true`).
    pub auto_fold_dirs: bool,
    /// Fator de escala DPI efetivo usado para converter dimensões lógicas (`160..=520 px`) em físicas.
    pub ui_scale_factor: f32,

    // --- Frontend Terminal Nativo da Fase 6B (ADR-008) ---
    /// Configurações do frontend TUI (`[tui]`).
    pub tui: TuiConfig,

    // --- Terminal Integrado da Fase 6C (ADR-009) ---
    /// Configurações do terminal integrado (`[terminal]`).
    pub terminal: TerminalConfig,

    // --- Crash-Recovery WAL Opt-in da Fase 7 (ADR-010) ---
    /// Configurações de recuperação após falha (`[recovery]`).
    pub recovery: RecoveryConfig,

    // --- Persistência de Sessão da Fase 7 (ADR-013) ---
    /// Configurações de sessão e workspaces recentes (`[session]`).
    pub session: SessionSettingsConfig,
}

impl Default for EditorConfig {
    #[inline]
    fn default() -> Self {
        Self {
            font_family: CompactString::const_new(""),
            font_size_px: DEFAULT_FONT_SIZE_PX,
            line_height_px: 20.0,
            ui_line_height_px: 0.0,
            tab_size: 4,
            word_wrap: false,
            breadcrumbs: true,
            minimap: true,
            outline: true,
            auto_close_pairs: true,
            theme: ThemePreset::Dark,
            cursor_blink: true,
            smooth_scroll: true,
            reduced_motion: false,
            clipboard_os_max_bytes: DEFAULT_CLIPBOARD_OS_MAX_BYTES,
            gutter_padding_px: 10.0,
            status_bar_visible: true,
            status_bar_height_px: 24.0,
            top_bar_height_px: 0.0,
            tab_bar_height_px: 30.0,
            tabs: TabStyle::new(),
            language: None,
            scrollbar_width_px: 10.0,
            pane_divider_px: 2.0,
            cursor_width_px: 2.0,
            max_syntax_bytes: 2 * 1024 * 1024,
            max_syntax_line_bytes: 20 * 1024,
            max_search_matches: 10_000,
            replace_all_ram_budget_bytes: 32 * 1024 * 1024,
            max_workspace_search_file_bytes: 4 * 1024 * 1024,
            max_workspace_search_matches: 20_000,
            max_lsp_bytes: 2 * 1024 * 1024,
            max_lsp_line_bytes: 20 * 1024,
            format_on_save: false,
            max_format_bytes: 2 * 1024 * 1024,
            max_format_line_bytes: 64 * 1024,
            format_timeout_ms: 3_000,
            format_on_save_timeout_ms: 1_000,
            max_git_diff_bytes: 4 * 1024 * 1024,
            max_git_diff_line_bytes: 32 * 1024,
            git_inline_blame: false,
            sidebar_visible: true,
            sidebar_width_px: 212.0,
            auto_fold_dirs: true,
            ui_scale_factor: 1.0,
            tui: TuiConfig::default(),
            terminal: TerminalConfig::default(),
            recovery: RecoveryConfig::default(),
            session: SessionSettingsConfig::default(),
        }
    }
}

impl EditorConfig {
    /// Indica se animações decorativas podem executar nesta sessão.
    ///
    /// Sempre retorna `false` quando o usuário ativa `editor.reduced_motion`, quando o SO
    /// solicita redução de movimento ou quando o backend ativo é renderização em software.
    #[inline]
    #[must_use]
    pub const fn animations_allowed(&self, is_software: bool, system_allows: bool) -> bool {
        !self.reduced_motion && !is_software && system_allows
    }
}

/// Conteúdo padrão gravado ao criar `config.toml` pela primeira vez (`Open Config`).
pub const fn default_config_toml_template() -> &'static str {
    concat!(
        "# koda-edit configuration (hot-reloaded automatically on save)\n\n",
        "[editor]\n",
        "theme = \"dark\"          # \"dark\" | \"light\"\n",
        "tab_size = 4            # 1..=16\n",
        "word_wrap = false\nbreadcrumbs = true\nminimap = true\noutline = true\n",
        "auto_close_pairs = true\n",
        "cursor_blink = true\n",
        "smooth_scroll = true\n",
        "status_bar = true\n",
        "language = \"auto\"       # \"auto\" | \"en\" | \"pt-BR\"\n",
        "clipboard_os_max_bytes = 134217728 # 128 MiB\n\n",
        "[tabs]\n",
        "width = \"fit\"           # \"fit\" | \"fixed\"\n",
        "close_button = \"hover\"  # \"hover\" | \"always\" | \"hidden\"\n",
        "highlight = \"top\"       # \"top\" | \"bottom\" | \"none\"\n",
        "icons = true\n",
        "compact = false\n\n",
        "[font]\n",
        "family = \"\"             # e.g. \"JetBrains Mono\", \"Cascadia Mono\"\n",
        "size = 14.5             # 8.0..=72.0\n\n",
        "[search]\n",
        "max_matches = 10000\n",
        "replace_all_ram_budget_mb = 32\n",
        "max_file_bytes = 4194304       # 4 MiB\n",
        "max_workspace_matches = 20000  # 100..=50000\n\n",
        "[syntax]\n",
        "max_bytes = 2097152     # 2 MiB\n",
        "max_line_bytes = 20480  # 20 KiB\n\n",
        "[lsp]\n",
        "max_bytes = 2097152     # 2 MiB\n",
        "max_line_bytes = 20480  # 20 KiB\n\n",
        "[format]\n",
        "on_save = false\n",
        "max_bytes = 2097152     # 2 MiB\n",
        "max_line_bytes = 65536  # 64 KiB\n",
        "timeout_ms = 3000\n",
        "on_save_timeout_ms = 1000\n\n",
        "[git]\n",
        "max_diff_bytes = 4194304      # 4 MiB\n",
        "max_diff_line_bytes = 32768   # 32 KiB\n",
        "inline_blame = false\n\n",
        "[explorer]\n",
        "sidebar_visible = true\n",
        "sidebar_width_px = 212.0      # 160.0..=520.0\n",
        "auto_fold_dirs = true\n\n",
        "[tui]\n",
        "undercurl = \"auto\"            # \"auto\" | \"force\" | \"off\"\n",
        "color_mode = \"auto\"           # \"auto\" | \"truecolor\" | \"256\" | \"16\"\n",
        "escape_timeout_ms = 35        # 5..=5000\n",
        "mouse_hover = false\n",
        "osc5522_max_bytes = 4194304   # 0..=67108864 (4 MiB)\n",
        "osc52_max_bytes = 74984       # 0..=1048576\n",
        "osc52_tmux_passthrough = \"auto\" # \"auto\" | \"raw\" | \"dcs\"\n\n",
        "[terminal]\n",
        "shell = \"\"                    # empty uses system default shell\n",
        "scrollback_bytes = 8388608    # 8 MiB hard cap\n",
        "sync_explorer_cwd = true\n",
        "default_height_px = 240.0\n",
        "intercept_keys = [\"Ctrl+`\", \"Ctrl+Shift+C\", \"Ctrl+Shift+V\", \"Ctrl+Shift+Up\", \"Ctrl+Shift+Down\", \"Ctrl+Shift+Space\", \"Ctrl+PageUp\", \"Ctrl+PageDown\"]\n\n",
        "[recovery]\n",
        "mode = \"off\"                  # \"off\" | \"keychain\" | \"local_0600\"\n",
        "flush_interval_ms = 1500      # 500..=10000\n\n",
        "[session]\n",
        "enabled = true                # false disables .ksess, recent_workspaces.toml and WAL\n",
        "persist_search_history = false\n",
        "max_recent_workspaces = 20    # 1..=100\n",
    )
}

/// Analisa `source` (TOML) em modo recuperável via `toml-spanner` (sem `serde`),
/// reportando linha e coluna 1-based exatas de todos os erros de sintaxe e validação.
///
/// Quando qualquer erro é encontrado, `ConfigParseOutcome::config` retorna `None`
/// para garantir que a sessão mantenha intacta a `Arc<EditorConfig>` válida anterior.
pub fn parse_editor_config_toml(source: &str) -> ConfigParseOutcome {
    let arena = Arena::new();
    let doc = toml_spanner::parse_recoverable(source, &arena);
    let mut diagnostics: Vec<ConfigDiagnostic> = Vec::new();

    for err in doc.errors() {
        let (line, col) = span_to_line_col(source, err.span());
        diagnostics.push(ConfigDiagnostic {
            line,
            col,
            message: CompactString::new(err.message(source)),
        });
    }

    let mut cfg = EditorConfig::default();
    let root = doc.table();

    for (key, item) in root {
        match key.name {
            "editor" => match item.as_table() {
                Some(table) => parse_editor_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [editor]",
                    &mut diagnostics,
                ),
            },
            "tabs" => match item.as_table() {
                Some(table) => parse_tabs_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [tabs]",
                    &mut diagnostics,
                ),
            },
            "font" => match item.as_table() {
                Some(table) => parse_font_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [font]",
                    &mut diagnostics,
                ),
            },
            "search" => match item.as_table() {
                Some(table) => parse_search_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [search]",
                    &mut diagnostics,
                ),
            },
            "syntax" => match item.as_table() {
                Some(table) => parse_syntax_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [syntax]",
                    &mut diagnostics,
                ),
            },
            "lsp" => match item.as_table() {
                Some(table) => parse_lsp_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [lsp]",
                    &mut diagnostics,
                ),
            },
            "format" => match item.as_table() {
                Some(table) => parse_format_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [format]",
                    &mut diagnostics,
                ),
            },
            "git" => match item.as_table() {
                Some(table) => parse_git_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [git]",
                    &mut diagnostics,
                ),
            },
            "explorer" => match item.as_table() {
                Some(table) => parse_explorer_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [explorer]",
                    &mut diagnostics,
                ),
            },
            "tui" => match item.as_table() {
                Some(table) => parse_tui_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [tui]",
                    &mut diagnostics,
                ),
            },
            "terminal" => match item.as_table() {
                Some(table) => parse_terminal_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [terminal]",
                    &mut diagnostics,
                ),
            },
            "recovery" => match item.as_table() {
                Some(table) => parse_recovery_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [recovery]",
                    &mut diagnostics,
                ),
            },
            "session" => match item.as_table() {
                Some(table) => parse_session_section(source, table, &mut cfg, &mut diagnostics),
                None => push_diag(
                    source,
                    item.span(),
                    "expected table for [session]",
                    &mut diagnostics,
                ),
            },
            other => {
                push_diag(
                    source,
                    key.span,
                    &format!("unknown top-level key '{other}'"),
                    &mut diagnostics,
                );
            }
        }
    }

    diagnostics.sort_by_key(|d| (d.line, d.col));

    if diagnostics.is_empty() {
        ConfigParseOutcome {
            config: Some(Arc::new(cfg)),
            diagnostics,
        }
    } else {
        ConfigParseOutcome {
            config: None,
            diagnostics,
        }
    }
}

fn parse_tabs_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    let tabs = &mut cfg.tabs;
    for (key, item) in table {
        let text = item.as_str();
        let error = match key.name {
            "width" => match text.and_then(TabWidth::from_config_str) {
                Some(v) => {
                    tabs.width = v;
                    continue;
                }
                None => "tabs.width must be \"fit\" or \"fixed\"",
            },
            "close_button" => match text.and_then(TabClose::from_config_str) {
                Some(v) => {
                    tabs.close = v;
                    continue;
                }
                None => "tabs.close_button must be \"hover\", \"always\" or \"hidden\"",
            },
            "highlight" => match text.and_then(TabHighlight::from_config_str) {
                Some(v) => {
                    tabs.highlight = v;
                    continue;
                }
                None => "tabs.highlight must be \"top\", \"bottom\" or \"none\"",
            },
            "icons" => match item.as_bool() {
                Some(v) => {
                    tabs.icons = v;
                    continue;
                }
                None => "tabs.icons must be a boolean",
            },
            "compact" => match item.as_bool() {
                Some(v) => {
                    tabs.compact = v;
                    continue;
                }
                None => "tabs.compact must be a boolean",
            },
            _ => continue,
        };
        push_diag(source, item.span(), error, diagnostics);
    }
}

fn parse_editor_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "theme" => match item.as_str() {
                Some(s) => match ThemePreset::from_config_str(s) {
                    Some(preset) => cfg.theme = preset,
                    None => push_diag(
                        source,
                        item.span(),
                        &format!(
                            "unknown theme '{s}' (try \"system\", \"dark\", \"light\", \"catppuccin-mocha\", \"dracula\", …)"
                        ),
                        diagnostics,
                    ),
                },
                None => push_diag(
                    source,
                    item.span(),
                    "editor.theme must be a string",
                    diagnostics,
                ),
            },
            "tab_size" => match item.as_i64() {
                Some(v) if (1..=16).contains(&v) => cfg.tab_size = v as u8,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "editor.tab_size must be between 1 and 16",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "editor.tab_size must be an integer",
                    diagnostics,
                ),
            },
            "minimap" | "breadcrumbs" | "outline" | "auto_close_pairs" => match item.as_bool() {
                Some(v) => match key.name {
                    "minimap" => cfg.minimap = v,
                    "outline" => cfg.outline = v,
                    "auto_close_pairs" => cfg.auto_close_pairs = v,
                    _ => cfg.breadcrumbs = v,
                },
                None => push_diag(
                    source,
                    item.span(),
                    "editor setting must be boolean",
                    diagnostics,
                ),
            },
            "word_wrap" => match item.as_bool() {
                Some(b) => cfg.word_wrap = b,
                None => push_diag(
                    source,
                    item.span(),
                    "editor.word_wrap must be a boolean",
                    diagnostics,
                ),
            },
            "cursor_blink" => match item.as_bool() {
                Some(b) => cfg.cursor_blink = b,
                None => push_diag(
                    source,
                    item.span(),
                    "editor.cursor_blink must be a boolean",
                    diagnostics,
                ),
            },
            "reduced_motion" => match item.as_bool() {
                Some(b) => cfg.reduced_motion = b,
                None => push_diag(
                    source,
                    item.span(),
                    "editor.reduced_motion must be a boolean",
                    diagnostics,
                ),
            },
            "smooth_scroll" => match item.as_bool() {
                Some(b) => cfg.smooth_scroll = b,
                None => push_diag(
                    source,
                    item.span(),
                    "editor.smooth_scroll must be a boolean",
                    diagnostics,
                ),
            },
            "language" => match item.as_str() {
                Some("auto") => cfg.language = None,
                Some(tag) if Lang::from_tag(tag).is_some() => cfg.language = Lang::from_tag(tag),
                _ => push_diag(
                    source,
                    item.span(),
                    "editor.language must be \"auto\", \"en\" or \"pt-BR\"",
                    diagnostics,
                ),
            },
            "status_bar" => match item.as_bool() {
                Some(b) => {
                    cfg.status_bar_visible = b;
                    if !b {
                        cfg.status_bar_height_px = 0.0;
                    }
                }
                None => push_diag(
                    source,
                    item.span(),
                    "editor.status_bar must be a boolean",
                    diagnostics,
                ),
            },
            "clipboard_os_max_bytes" => match item.as_i64() {
                Some(v) if (0..=1_073_741_824).contains(&v) => {
                    cfg.clipboard_os_max_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "editor.clipboard_os_max_bytes must be between 0 and 1073741824",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "editor.clipboard_os_max_bytes must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'editor.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_font_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "family" => match item.as_str() {
                Some(s) => cfg.font_family = CompactString::new(s.trim()),
                None => push_diag(
                    source,
                    item.span(),
                    "font.family must be a string",
                    diagnostics,
                ),
            },
            "size" => match item_as_f32(item) {
                Some(v) if (8.0..=72.0).contains(&v) => cfg.font_size_px = v,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "font.size must be between 8.0 and 72.0",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "font.size must be a number",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'font.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_search_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "max_matches" => match item.as_i64() {
                Some(v) if (100..=1_000_000).contains(&v) => cfg.max_search_matches = v as usize,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "search.max_matches must be between 100 and 1000000",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "search.max_matches must be an integer",
                    diagnostics,
                ),
            },
            "replace_all_ram_budget_mb" => match item.as_i64() {
                Some(v) if (1..=512).contains(&v) => {
                    cfg.replace_all_ram_budget_bytes = (v as usize) * 1024 * 1024;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "search.replace_all_ram_budget_mb must be between 1 and 512",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "search.replace_all_ram_budget_mb must be an integer",
                    diagnostics,
                ),
            },
            "max_file_bytes" => match item.as_i64() {
                Some(v) if (64 * 1024..=64 * 1024 * 1024).contains(&v) => {
                    cfg.max_workspace_search_file_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "search.max_file_bytes must be between 65536 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "search.max_file_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_workspace_matches" => match item.as_i64() {
                Some(v) if (100..=50_000).contains(&v) => {
                    cfg.max_workspace_search_matches = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "search.max_workspace_matches must be between 100 and 50000",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "search.max_workspace_matches must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'search.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_syntax_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "max_bytes" => match item.as_i64() {
                Some(v) if (64 * 1024..=64 * 1024 * 1024).contains(&v) => {
                    cfg.max_syntax_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "syntax.max_bytes must be between 65536 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "syntax.max_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_line_bytes" => match item.as_i64() {
                Some(v) if (1024..=1024 * 1024).contains(&v) => {
                    cfg.max_syntax_line_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "syntax.max_line_bytes must be between 1024 and 1048576",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "syntax.max_line_bytes must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'syntax.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_lsp_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "max_bytes" => match item.as_i64() {
                Some(v) if (64 * 1024..=64 * 1024 * 1024).contains(&v) => {
                    cfg.max_lsp_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "lsp.max_bytes must be between 65536 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "lsp.max_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_line_bytes" => match item.as_i64() {
                Some(v) if (1024..=1024 * 1024).contains(&v) => {
                    cfg.max_lsp_line_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "lsp.max_line_bytes must be between 1024 and 1048576",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "lsp.max_line_bytes must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'lsp.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_format_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "on_save" => match item.as_bool() {
                Some(b) => cfg.format_on_save = b,
                None => push_diag(
                    source,
                    item.span(),
                    "format.on_save must be a boolean",
                    diagnostics,
                ),
            },
            "max_bytes" => match item.as_i64() {
                Some(v) if (64 * 1024..=64 * 1024 * 1024).contains(&v) => {
                    cfg.max_format_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "format.max_bytes must be between 65536 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "format.max_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_line_bytes" => match item.as_i64() {
                Some(v) if (1024..=4 * 1024 * 1024).contains(&v) => {
                    cfg.max_format_line_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "format.max_line_bytes must be between 1024 and 4194304",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "format.max_line_bytes must be an integer",
                    diagnostics,
                ),
            },
            "timeout_ms" => match item.as_i64() {
                Some(v) if (100..=60_000).contains(&v) => cfg.format_timeout_ms = v as u64,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "format.timeout_ms must be between 100 and 60000",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "format.timeout_ms must be an integer",
                    diagnostics,
                ),
            },
            "on_save_timeout_ms" => match item.as_i64() {
                Some(v) if (100..=15_000).contains(&v) => cfg.format_on_save_timeout_ms = v as u64,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "format.on_save_timeout_ms must be between 100 and 15000",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "format.on_save_timeout_ms must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'format.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_git_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "max_diff_bytes" => match item.as_i64() {
                Some(v) if (64 * 1024..=64 * 1024 * 1024).contains(&v) => {
                    cfg.max_git_diff_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "git.max_diff_bytes must be between 65536 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "git.max_diff_bytes must be an integer",
                    diagnostics,
                ),
            },
            "max_diff_line_bytes" => match item.as_i64() {
                Some(v) if (1024..=1024 * 1024).contains(&v) => {
                    cfg.max_git_diff_line_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "git.max_diff_line_bytes must be between 1024 and 1048576",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "git.max_diff_line_bytes must be an integer",
                    diagnostics,
                ),
            },
            "inline_blame" => match item.as_bool() {
                Some(b) => cfg.git_inline_blame = b,
                None => push_diag(
                    source,
                    item.span(),
                    "git.inline_blame must be a boolean",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'git.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_explorer_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "sidebar_visible" => match item.as_bool() {
                Some(b) => cfg.sidebar_visible = b,
                None => push_diag(
                    source,
                    item.span(),
                    "explorer.sidebar_visible must be a boolean",
                    diagnostics,
                ),
            },
            "sidebar_width_px" => match item_as_f32(item) {
                Some(v) if (160.0..=520.0).contains(&v) => cfg.sidebar_width_px = v,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "explorer.sidebar_width_px must be between 160.0 and 520.0",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "explorer.sidebar_width_px must be a number",
                    diagnostics,
                ),
            },
            "auto_fold_dirs" => match item.as_bool() {
                Some(b) => cfg.auto_fold_dirs = b,
                None => push_diag(
                    source,
                    item.span(),
                    "explorer.auto_fold_dirs must be a boolean",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'explorer.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_tui_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "undercurl" => match item.as_str() {
                Some(s) if s.eq_ignore_ascii_case("auto") => {
                    cfg.tui.undercurl = TuiUndercurlMode::Auto;
                }
                Some(s) if s.eq_ignore_ascii_case("force") => {
                    cfg.tui.undercurl = TuiUndercurlMode::Force;
                }
                Some(s) if s.eq_ignore_ascii_case("off") => {
                    cfg.tui.undercurl = TuiUndercurlMode::Off;
                }
                Some(other) => push_diag(
                    source,
                    item.span(),
                    &format!(
                        "unknown tui.undercurl '{other}' (expected \"auto\", \"force\", or \"off\")"
                    ),
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "tui.undercurl must be a string",
                    diagnostics,
                ),
            },
            "color_mode" => match item.as_str() {
                Some(s) if s.eq_ignore_ascii_case("auto") => {
                    cfg.tui.color_mode = TuiColorMode::Auto;
                }
                Some(s) if s.eq_ignore_ascii_case("truecolor") => {
                    cfg.tui.color_mode = TuiColorMode::Truecolor;
                }
                Some("256") => {
                    cfg.tui.color_mode = TuiColorMode::Color256;
                }
                Some("16") => {
                    cfg.tui.color_mode = TuiColorMode::Color16;
                }
                Some(other) => push_diag(
                    source,
                    item.span(),
                    &format!(
                        "unknown tui.color_mode '{other}' (expected \"auto\", \"truecolor\", \"256\", or \"16\")"
                    ),
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "tui.color_mode must be a string",
                    diagnostics,
                ),
            },
            "escape_timeout_ms" => match item.as_i64() {
                Some(v) if (5..=5_000).contains(&v) => cfg.tui.escape_timeout_ms = v as u64,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "tui.escape_timeout_ms must be between 5 and 5000",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "tui.escape_timeout_ms must be an integer",
                    diagnostics,
                ),
            },
            "mouse_hover" => match item.as_bool() {
                Some(b) => cfg.tui.mouse_hover = b,
                None => push_diag(
                    source,
                    item.span(),
                    "tui.mouse_hover must be a boolean",
                    diagnostics,
                ),
            },
            "osc5522_max_bytes" => match item.as_i64() {
                Some(v) if (0..=67_108_864).contains(&v) => {
                    cfg.tui.osc5522_max_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "tui.osc5522_max_bytes must be between 0 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "tui.osc5522_max_bytes must be an integer",
                    diagnostics,
                ),
            },
            "osc52_max_bytes" => match item.as_i64() {
                Some(v) if (0..=1_048_576).contains(&v) => cfg.tui.osc52_max_bytes = v as usize,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "tui.osc52_max_bytes must be between 0 and 1048576",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "tui.osc52_max_bytes must be an integer",
                    diagnostics,
                ),
            },
            "osc52_tmux_passthrough" => match item.as_str() {
                Some(s) if s.eq_ignore_ascii_case("auto") => {
                    cfg.tui.osc52_tmux_passthrough = Osc52TmuxPassthrough::Auto;
                }
                Some(s) if s.eq_ignore_ascii_case("raw") => {
                    cfg.tui.osc52_tmux_passthrough = Osc52TmuxPassthrough::Raw;
                }
                Some(s) if s.eq_ignore_ascii_case("dcs") => {
                    cfg.tui.osc52_tmux_passthrough = Osc52TmuxPassthrough::Dcs;
                }
                Some(other) => push_diag(
                    source,
                    item.span(),
                    &format!(
                        "unknown tui.osc52_tmux_passthrough '{other}' (expected \"auto\", \"raw\", or \"dcs\")"
                    ),
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "tui.osc52_tmux_passthrough must be a string",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'tui.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_terminal_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "shell" => match item.as_str() {
                Some(s) => {
                    let trimmed = s.trim();
                    cfg.terminal.shell = if trimmed.is_empty() {
                        None
                    } else {
                        Some(CompactString::new(trimmed))
                    };
                }
                None => push_diag(
                    source,
                    item.span(),
                    "terminal.shell must be a string",
                    diagnostics,
                ),
            },
            "scrollback_bytes" => match item.as_i64() {
                Some(v) if (4_096..=64 * 1024 * 1024).contains(&v) => {
                    cfg.terminal.scrollback_bytes = v as usize;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "terminal.scrollback_bytes must be between 4096 and 67108864",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "terminal.scrollback_bytes must be an integer",
                    diagnostics,
                ),
            },
            "sync_explorer_cwd" => match item.as_bool() {
                Some(b) => cfg.terminal.sync_explorer_cwd = b,
                None => push_diag(
                    source,
                    item.span(),
                    "terminal.sync_explorer_cwd must be a boolean",
                    diagnostics,
                ),
            },
            "default_height_px" => match item_as_f32(item) {
                Some(v) if (80.0..=1200.0).contains(&v) => cfg.terminal.default_height_px = v,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "terminal.default_height_px must be between 80.0 and 1200.0",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "terminal.default_height_px must be a number",
                    diagnostics,
                ),
            },
            "intercept_keys" => match item.as_array() {
                Some(arr) => {
                    let mut keys = Vec::new();
                    let mut strokes = Vec::new();
                    for elem in arr {
                        match elem.as_str() {
                            Some(raw) => match parse_single_key_stroke(raw) {
                                Some(stroke) => {
                                    keys.push(CompactString::new(raw));
                                    strokes.push(stroke);
                                }
                                None => push_diag(
                                    source,
                                    elem.span(),
                                    &format!(
                                        "invalid key stroke '{raw}' in terminal.intercept_keys"
                                    ),
                                    diagnostics,
                                ),
                            },
                            None => push_diag(
                                source,
                                elem.span(),
                                "terminal.intercept_keys elements must be strings",
                                diagnostics,
                            ),
                        }
                    }
                    cfg.terminal.intercept_keys = keys;
                    cfg.terminal.intercept_strokes = strokes;
                }
                None => push_diag(
                    source,
                    item.span(),
                    "terminal.intercept_keys must be an array of strings",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'terminal.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_recovery_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "mode" => match item.as_str() {
                Some(s) if s.eq_ignore_ascii_case("off") => cfg.recovery.mode = RecoveryMode::Off,
                Some(s) if s.eq_ignore_ascii_case("keychain") => {
                    cfg.recovery.mode = RecoveryMode::Keychain;
                }
                Some(s) if s.eq_ignore_ascii_case("local_0600") => {
                    cfg.recovery.mode = RecoveryMode::Local0600;
                }
                Some(other) => push_diag(
                    source,
                    item.span(),
                    &format!(
                        "invalid recovery.mode '{other}': expected 'off', 'keychain' or 'local_0600'"
                    ),
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "recovery.mode must be a string",
                    diagnostics,
                ),
            },
            "flush_interval_ms" => match item.as_i64() {
                Some(v) if (500..=10_000).contains(&v) => {
                    cfg.recovery.flush_interval_ms = v as u64;
                }
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "recovery.flush_interval_ms must be between 500 and 10000",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "recovery.flush_interval_ms must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'recovery.{other}'"),
                diagnostics,
            ),
        }
    }
}

fn parse_session_section(
    source: &str,
    table: &Table<'_>,
    cfg: &mut EditorConfig,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    for (key, item) in table {
        match key.name {
            "enabled" => match item.as_bool() {
                Some(b) => cfg.session.enabled = b,
                None => push_diag(
                    source,
                    item.span(),
                    "session.enabled must be a boolean",
                    diagnostics,
                ),
            },
            "persist_search_history" => match item.as_bool() {
                Some(b) => cfg.session.persist_search_history = b,
                None => push_diag(
                    source,
                    item.span(),
                    "session.persist_search_history must be a boolean",
                    diagnostics,
                ),
            },
            "max_recent_workspaces" => match item.as_i64() {
                Some(v) if (1..=100).contains(&v) => cfg.session.max_recent_workspaces = v as usize,
                Some(_) => push_diag(
                    source,
                    item.span(),
                    "session.max_recent_workspaces must be between 1 and 100",
                    diagnostics,
                ),
                None => push_diag(
                    source,
                    item.span(),
                    "session.max_recent_workspaces must be an integer",
                    diagnostics,
                ),
            },
            other => push_diag(
                source,
                key.span,
                &format!("unknown key 'session.{other}'"),
                diagnostics,
            ),
        }
    }
}

#[inline]
fn item_as_f32(item: &Item<'_>) -> Option<f32> {
    match item.value() {
        Value::Float(f) if f.is_finite() => Some(*f as f32),
        Value::Integer(i) => Some(i.as_i128() as f32),
        _ => None,
    }
}

fn push_diag(source: &str, span: Span, msg: &str, diagnostics: &mut Vec<ConfigDiagnostic>) {
    let (line, col) = span_to_line_col(source, span);
    diagnostics.push(ConfigDiagnostic {
        line,
        col,
        message: CompactString::new(msg),
    });
}

/// Converte um [`Span`] de bytes do `toml-spanner` em `(line, col)` 1-based exatos.
pub fn span_to_line_col(source: &str, span: Span) -> (u32, u32) {
    let target = (span.start as usize).min(source.len());
    let prefix = if source.is_char_boundary(target) {
        &source[..target]
    } else {
        let mut p = target;
        while p > 0 && !source.is_char_boundary(p) {
            p -= 1;
        }
        &source[..p]
    };

    let mut line = 1u32;
    let mut line_start = 0usize;
    for (idx, b) in prefix.bytes().enumerate() {
        if b == b'\n' {
            line = line.saturating_add(1);
            line_start = idx + 1;
        }
    }
    let col = prefix[line_start..].chars().count() as u32 + 1;
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_template_and_valid_overrides() {
        let res = parse_editor_config_toml(default_config_toml_template());
        assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
        let cfg = res.config.expect("valid default template");
        assert_eq!(cfg.theme, ThemePreset::Dark);
        assert_eq!(cfg.tab_size, 4);
        assert_eq!(cfg.font_size_px, DEFAULT_FONT_SIZE_PX);

        let custom = r#"
[editor]
theme = "light"
tab_size = 2
word_wrap = true
cursor_blink = false

[font]
family = "Cascadia Mono"
size = 16

[search]
max_matches = 25000
replace_all_ram_budget_mb = 64

[syntax]
max_bytes = 2097152
max_line_bytes = 16384
"#;
        let parsed = parse_editor_config_toml(custom);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let c = parsed.config.expect("valid custom");
        assert_eq!(c.theme, ThemePreset::Light);
        assert_eq!(c.tab_size, 2);
        assert!(c.word_wrap);
        assert!(!c.cursor_blink);
        assert_eq!(c.font_family, "Cascadia Mono");
        assert_eq!(c.font_size_px, 16.0);
        assert_eq!(c.max_search_matches, 25_000);
        assert_eq!(c.replace_all_ram_budget_bytes, 64 * 1024 * 1024);
        assert_eq!(c.max_syntax_bytes, 2 * 1024 * 1024);
        assert_eq!(c.max_syntax_line_bytes, 16 * 1024);
    }

    #[test]
    fn recoverable_parser_reports_exact_line_and_column_without_aborting() {
        let broken = "\
[editor]
theme = \"neon\"
tab_size = 99
broken_syntax =
[font]
size = \"large\"
";
        let res = parse_editor_config_toml(broken);
        assert!(
            res.config.is_none(),
            "invalid config must not replace active Arc<EditorConfig>"
        );
        assert!(
            res.diagnostics.len() >= 3,
            "recoverable parser should collect multiple errors: {:?}",
            res.diagnostics
        );
        assert!(res.diagnostics.iter().any(|d| d.line == 2));
        assert!(res.diagnostics.iter().any(|d| d.line == 3));
        assert!(res.diagnostics.iter().any(|d| d.line == 4));
        assert!(res.diagnostics.iter().any(|d| d.line == 6));
    }

    #[test]
    fn parses_tui_section_defaults_overrides_and_diagnostics() {
        let defaults = EditorConfig::default();
        assert_eq!(defaults.tui.undercurl, TuiUndercurlMode::Auto);
        assert_eq!(defaults.tui.color_mode, TuiColorMode::Auto);
        assert_eq!(defaults.tui.escape_timeout_ms, 35);
        assert!(!defaults.tui.mouse_hover);
        assert_eq!(defaults.clipboard_os_max_bytes, 128 * 1024 * 1024);
        assert_eq!(defaults.tui.osc5522_max_bytes, 4 * 1024 * 1024);
        assert_eq!(defaults.tui.osc52_max_bytes, 74_984);
        assert_eq!(
            defaults.tui.osc52_tmux_passthrough,
            Osc52TmuxPassthrough::Auto
        );

        let valid = r#"
[editor]
clipboard_os_max_bytes = 67108864

[tui]
undercurl = "force"
color_mode = "256"
escape_timeout_ms = 50
mouse_hover = true
osc5522_max_bytes = 8388608
osc52_max_bytes = 32768
osc52_tmux_passthrough = "dcs"
"#;
        let parsed = parse_editor_config_toml(valid);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let cfg = parsed.config.expect("valid [tui] overrides");
        assert_eq!(cfg.clipboard_os_max_bytes, 64 * 1024 * 1024);
        assert_eq!(cfg.tui.undercurl, TuiUndercurlMode::Force);
        assert_eq!(cfg.tui.color_mode, TuiColorMode::Color256);
        assert_eq!(cfg.tui.escape_timeout_ms, 50);
        assert!(cfg.tui.mouse_hover);
        assert_eq!(cfg.tui.osc5522_max_bytes, 8 * 1024 * 1024);
        assert_eq!(cfg.tui.osc52_max_bytes, 32_768);
        assert_eq!(cfg.tui.osc52_tmux_passthrough, Osc52TmuxPassthrough::Dcs);

        let invalid = r#"
[tui]
undercurl = "wavy"
color_mode = "8bit"
escape_timeout_ms = 1
osc52_tmux_passthrough = "wrap"
"#;
        let bad = parse_editor_config_toml(invalid);
        assert!(bad.config.is_none());
        assert_eq!(bad.diagnostics.len(), 4, "{:?}", bad.diagnostics);
    }

    #[test]
    fn parses_recovery_section_defaults_overrides_and_diagnostics() {
        let defaults = EditorConfig::default();
        assert_eq!(defaults.recovery.mode, RecoveryMode::Off);
        assert!(!defaults.recovery.mode.is_enabled());
        assert_eq!(
            defaults.recovery.flush_interval_ms,
            DEFAULT_WAL_FLUSH_INTERVAL_MS
        );

        let valid_local = r#"
[recovery]
mode = "local_0600"
flush_interval_ms = 2000
"#;
        let parsed = parse_editor_config_toml(valid_local);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let cfg = parsed.config.expect("valid [recovery]");
        assert_eq!(cfg.recovery.mode, RecoveryMode::Local0600);
        assert!(cfg.recovery.mode.is_enabled());
        assert_eq!(cfg.recovery.flush_interval_ms, 2000);

        let valid_kc = r#"
[recovery]
mode = "keychain"
"#;
        let kc_cfg = parse_editor_config_toml(valid_kc).config.expect("keychain");
        assert_eq!(kc_cfg.recovery.mode, RecoveryMode::Keychain);

        let bad =
            parse_editor_config_toml("[recovery]\nmode = \"plain\"\nflush_interval_ms = 10\n");
        assert!(bad.config.is_none());
        assert_eq!(bad.diagnostics.len(), 2, "{:?}", bad.diagnostics);
    }

    #[test]
    fn parses_session_section_defaults_overrides_and_diagnostics() {
        let defaults = EditorConfig::default();
        assert!(defaults.session.enabled);
        assert!(!defaults.session.persist_search_history);
        assert_eq!(defaults.session.max_recent_workspaces, 20);

        let parsed = parse_editor_config_toml(
            "[session]\nenabled = false\npersist_search_history = true\nmax_recent_workspaces = 35\n",
        );
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let cfg = parsed.config.expect("valid [session]");
        assert!(!cfg.session.enabled);
        assert!(cfg.session.persist_search_history);
        assert_eq!(cfg.session.max_recent_workspaces, 35);

        let bad =
            parse_editor_config_toml("[session]\nenabled = \"yes\"\nmax_recent_workspaces = 500\n");
        assert!(bad.config.is_none());
        assert_eq!(bad.diagnostics.len(), 2, "{:?}", bad.diagnostics);
    }

    #[test]
    fn editor_reduced_motion_defaults_false_and_parses_true() {
        let defaults = EditorConfig::default();
        assert!(!defaults.reduced_motion);
        assert!(defaults.animations_allowed(false, true));
        assert!(!defaults.animations_allowed(true, true));
        assert!(!defaults.animations_allowed(false, false));

        let parsed = parse_editor_config_toml("[editor]\nreduced_motion = true\n");
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let cfg = parsed.config.expect("valid [editor] reduced_motion");
        assert!(cfg.reduced_motion);
        assert!(!cfg.animations_allowed(false, true));

        let bad = parse_editor_config_toml("[editor]\nreduced_motion = \"yes\"\n");
        assert!(bad.config.is_none());
        assert_eq!(bad.diagnostics.len(), 1);
    }
}
