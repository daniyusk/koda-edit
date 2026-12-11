//! Sistema de temas semânticos e cores RGBA8 desacoplado de GPU.
//!
//! [`Theme`] mapeia cada [`ThemeRole`] (tanto papéis de UI quanto
//! [`ThemeRole::Syntax`]) para um [`Style`] usando tabelas fixas em stack
//! (`O(1)` infalível, zero alocações na heap e pronto para empacotamento em
//! `QuadInstance`/`GlyphInstance`).

use bitflags::bitflags;

/// Índices canônicos `u16` para [`ThemeRole::Syntax`], alinhados 1:1 com
/// `koda_syntax::SyntaxRole` (sem acoplamento de crate).
pub mod syntax_role {
    /// Texto sem destaque sintático específico.
    pub const PLAIN: u16 = 0;
    /// Comentários comuns (`@comment`).
    pub const COMMENT: u16 = 1;
    /// Comentários de documentação (`@comment.documentation`).
    pub const COMMENT_DOC: u16 = 2;
    /// Palavras-chave (`@keyword`).
    pub const KEYWORD: u16 = 3;
    /// Literais de string/caractere (`@string`).
    pub const STRING: u16 = 4;
    /// Sequências de escape (`@escape`).
    pub const STRING_ESCAPE: u16 = 5;
    /// Literais numéricos (`@number`).
    pub const NUMBER: u16 = 6;
    /// Literais booleanos (`@boolean`).
    pub const BOOLEAN: u16 = 7;
    /// Constantes (`@constant`).
    pub const CONSTANT: u16 = 8;
    /// Constantes embutidas (`@constant.builtin`).
    pub const CONSTANT_BUILTIN: u16 = 9;
    /// Tipos, structs, traits e módulos (`@type`).
    pub const TYPE: u16 = 10;
    /// Tipos primitivos (`@type.builtin`).
    pub const TYPE_BUILTIN: u16 = 11;
    /// Funções (`@function`).
    pub const FUNCTION: u16 = 12;
    /// Métodos (`@function.method`).
    pub const FUNCTION_METHOD: u16 = 13;
    /// Macros (`@function.macro`).
    pub const FUNCTION_MACRO: u16 = 14;
    /// Variáveis (`@variable`).
    pub const VARIABLE: u16 = 15;
    /// Variáveis embutidas (`self`, `@variable.builtin`).
    pub const VARIABLE_BUILTIN: u16 = 16;
    /// Parâmetros (`@variable.parameter`).
    pub const VARIABLE_PARAMETER: u16 = 17;
    /// Campos e chaves (`@property`, `@string.special.key`).
    pub const PROPERTY: u16 = 18;
    /// Construtores de variantes (`@constructor`).
    pub const CONSTRUCTOR: u16 = 19;
    /// Operadores (`@operator`).
    pub const OPERATOR: u16 = 20;
    /// Parênteses, colchetes e chaves (`@punctuation.bracket`).
    pub const PUNCTUATION_BRACKET: u16 = 21;
    /// Separadores `,`, `;`, `:`, `::` (`@punctuation.delimiter`).
    pub const PUNCTUATION_DELIMITER: u16 = 22;
    /// Atributos (`#[...]`, `@attribute`).
    pub const ATTRIBUTE: u16 = 23;
    /// Rótulos e lifetimes (`'a`, `@label`).
    pub const LABEL: u16 = 24;
    /// Tags e literais especiais (`@tag`, `@string.special`).
    pub const TAG: u16 = 25;
    /// Quantidade total de papéis sintáticos na tabela fixa do [`super::Theme`].
    pub const COUNT: usize = 26;
}

/// Cor sRGBA de 8 bits por canal, compatível com empacotamento compacto em GPU.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgba8 {
    /// Canal vermelho (`0..=255`).
    pub r: u8,
    /// Canal verde (`0..=255`).
    pub g: u8,
    /// Canal azul (`0..=255`).
    pub b: u8,
    /// Canal alfa (`0..=255`, onde `255` é totalmente opaco).
    pub a: u8,
}

impl Rgba8 {
    /// Cor totalmente transparente.
    pub const TRANSPARENT: Self = Self::rgba(0, 0, 0, 0);

    /// Cria uma cor opaca (`a = 255`).
    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Cria uma cor com canal alfa explícito.
    #[inline]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Constrói uma cor opaca a partir de um literal hexadecimal `0xRRGGBB`.
    #[inline]
    pub const fn from_hex_rgb(hex: u32) -> Self {
        Self {
            r: ((hex >> 16) & 0xFF) as u8,
            g: ((hex >> 8) & 0xFF) as u8,
            b: (hex & 0xFF) as u8,
            a: 255,
        }
    }

    /// Empacota a cor em `u32` no formato little-endian `0xAABBGGRR` / bytes `[r, g, b, a]`.
    #[inline]
    pub const fn to_packed_u32(self) -> u32 {
        u32::from_le_bytes([self.r, self.g, self.b, self.a])
    }

    /// Analisa uma cor hexadecimal `"#RRGGBB"` ou `"#RRGGBBAA"`.
    #[must_use]
    pub fn from_hex_str(raw: &str) -> Option<Self> {
        let hex = raw.trim().strip_prefix('#')?;
        match hex.len() {
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some(Self::rgb(r, g, b))
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                Some(Self::rgba(r, g, b, a))
            }
            _ => None,
        }
    }
}

bitflags! {
    /// Atributos visuais e tipográficos de um [`Style`].
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct StyleAttrs: u8 {
        /// Peso tipográfico negrito.
        const BOLD          = 1 << 0;
        /// Estilo tipográfico itálico.
        const ITALIC        = 1 << 1;
        /// Linha de sublinhado abaixo do trecho.
        const UNDERLINE     = 1 << 2;
        /// Linha tachada atravessando o trecho.
        const STRIKETHROUGH = 1 << 3;
        /// Aparência atenuada (menor contraste).
        const DIM           = 1 << 4;
    }
}

/// Estilo visual resolvido associado a um papel semântico do editor.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Style {
    /// Cor principal (texto, borda, cursor ou sublinhado).
    pub fg: Rgba8,
    /// Cor de fundo opcional.
    pub bg: Option<Rgba8>,
    /// Atributos visuais adicionais.
    pub attrs: StyleAttrs,
}

impl Style {
    /// Cria um estilo com cor de primeiro plano e sem fundo explícito.
    #[inline]
    pub const fn fg(fg: Rgba8) -> Self {
        Self {
            fg,
            bg: None,
            attrs: StyleAttrs::empty(),
        }
    }

    /// Cria um estilo com cor de primeiro plano e fundo explícitos.
    #[inline]
    pub const fn fg_bg(fg: Rgba8, bg: Rgba8) -> Self {
        Self {
            fg,
            bg: Some(bg),
            attrs: StyleAttrs::empty(),
        }
    }

    /// Retorna uma cópia deste estilo com `attrs` definidos.
    #[inline]
    pub const fn with_attrs(mut self, attrs: StyleAttrs) -> Self {
        self.attrs = attrs;
        self
    }
}

/// Papéis semânticos da interface e do destaque sintático resolvidos pelo [`Theme`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemeRole {
    /// Fundo principal da área de edição.
    EditorBg,
    /// Cor padrão do texto do documento.
    EditorFg,
    /// Cor de fundo das regiões selecionadas.
    SelectionBg,
    /// Cor do cursor primário ativo.
    CursorPrimary,
    /// Cor dos cursores secundários em edição multi-cursor.
    CursorSecondary,
    /// Fundo da calha de números de linha (gutter).
    GutterBg,
    /// Cor padrão dos números de linha no gutter.
    GutterFg,
    /// Cor destacada do número da linha ativa no gutter.
    GutterActiveFg,
    /// Fundo suave destacado na linha do cursor primário.
    ActiveLineBg,
    /// Cor dos divisores entre painéis BSP.
    PaneDivider,
    /// Fundo da barra de status inferior.
    StatusBarBg,
    /// Texto da barra de status inferior.
    StatusBarFg,
    /// Fundo da região de composição IME (preedit).
    PreeditBg,
    /// Texto da composição IME (preedit).
    PreeditFg,
    /// Cor da linha de sublinhado da composição IME (preedit).
    PreeditUnderline,
    /// Cor sutil para indicadores visuais de tabulação.
    TabIndicatorFg,
    /// Fundo da barra de abas por painel BSP.
    TabBarBg,
    /// Fundo da aba ativa.
    TabActiveBg,
    /// Texto da aba ativa.
    TabActiveFg,
    /// Texto de abas inativas.
    TabInactiveFg,
    /// Filete de destaque superior da aba ativa.
    TabAccent,
    /// Fundo da trilha da scrollbar.
    ScrollbarTrack,
    /// Cor padrão do indicador (thumb) da scrollbar.
    ScrollbarThumb,
    /// Cor do indicador (thumb) da scrollbar durante arraste.
    ScrollbarThumbActive,
    /// Fundo de destaque de ocorrências de busca no viewport.
    SearchMatchBg,
    /// Fundo de destaque da ocorrência de busca atualmente selecionada.
    SearchCurrentMatchBg,
    /// Borda de destaque da ocorrência de busca atual.
    SearchCurrentMatchBorder,
    /// Fundo principal de painéis overlay (Find/Replace, Palette, Quick Open).
    OverlayBg,
    /// Borda dos painéis overlay.
    OverlayBorder,
    /// Fundo de caixas de texto `MiniInput` dentro de overlays.
    OverlayInputBg,
    /// Fundo do item selecionado na lista de um Picker.
    OverlayItemSelectedBg,
    /// Cor de destaque dos caracteres casados (*fuzzy match indices*) no Picker.
    OverlayMatchFg,
    /// Cor semântica de erro (regex inválido, erro no `config.toml`).
    ErrorFg,
    /// Cor de *undercurl* e indicador de diagnóstico LSP `Error`.
    DiagnosticError,
    /// Cor de *undercurl* e indicador de diagnóstico LSP `Warning`.
    DiagnosticWarning,
    /// Cor de *undercurl* e indicador de diagnóstico LSP `Information`.
    DiagnosticInfo,
    /// Cor de *undercurl* e indicador de diagnóstico LSP `Hint`.
    DiagnosticHint,
    /// Cor do texto de *Inlay Hints* inline (tipos e nomes de parâmetros).
    InlayHintFg,
    /// Cor de fundo da pílula SDF de *Inlay Hints* inline.
    InlayHintBg,
    /// Cor de fundo de blocos de código dentro de cartões flutuantes `Hover`.
    HoverCodeBg,
    /// Cor de destaque do parâmetro ativo no cartão `SignatureHelp`.
    SignatureActiveParamFg,
    /// Cor do texto do placeholder visual de dobra fechada (`" … "`).
    FoldPlaceholderFg,
    /// Cor de fundo da pílula SDF do placeholder de dobra fechada.
    FoldPlaceholderBg,
    /// Cor dos indicadores `▾`/`▸` de dobramento na calha (gutter).
    FoldIndicatorFg,
    /// Cor da barra vertical na calha para linhas adicionadas no Git.
    GitGutterAdded,
    /// Cor da barra vertical na calha para linhas modificadas no Git.
    GitGutterModified,
    /// Cor do triângulo SDF na calha para linhas removidas no Git.
    GitGutterDeleted,
    /// Cor esmaecida do texto de *inline blame* Git na linha ativa.
    GitInlineBlameFg,
    /// Fundo principal da barra lateral do Explorador de Arquivos (`SidebarDock`).
    SidebarBg,
    /// Cor padrão do texto dos itens da barra lateral.
    SidebarFg,
    /// Cor de fundo da linha selecionada na barra lateral.
    SidebarSelectedBg,
    /// Cor de fundo sutil da linha sob o ponteiro do mouse (*hover*) na barra lateral.
    SidebarHoverBg,
    /// Cor esmaecida para entradas ignoradas pelo `.gitignore` na barra lateral.
    SidebarIgnoredFg,
    /// Cor do cabeçalho da barra lateral (nome da raiz do workspace).
    SidebarHeaderFg,
    /// Cor do badge Git `A` (Added) no explorador.
    GitStatusAdded,
    /// Cor do badge Git `M` (Modified) no explorador.
    GitStatusModified,
    /// Cor do badge Git `D` (Deleted) no explorador.
    GitStatusDeleted,
    /// Cor do badge Git `U` (Untracked) no explorador.
    GitStatusUntracked,
    /// Cor do badge Git `!` (Conflict) no explorador.
    GitStatusConflict,
    /// Papel de destaque sintático indexado por `u16` (alinhado a [`syntax_role`]).
    Syntax(u16),
}

impl ThemeRole {
    /// Quantidade de papéis fixos de interface.
    pub const UI_COUNT: usize = 59;

    /// Quantidade total de papéis (UI + sintaxe) suportados pelo [`Theme`].
    pub const COUNT: usize = Self::UI_COUNT + syntax_role::COUNT;

    #[inline]
    const fn ui_index(self) -> Option<usize> {
        Some(match self {
            Self::EditorBg => 0,
            Self::EditorFg => 1,
            Self::SelectionBg => 2,
            Self::CursorPrimary => 3,
            Self::CursorSecondary => 4,
            Self::GutterBg => 5,
            Self::GutterFg => 6,
            Self::GutterActiveFg => 7,
            Self::ActiveLineBg => 8,
            Self::PaneDivider => 9,
            Self::StatusBarBg => 10,
            Self::StatusBarFg => 11,
            Self::PreeditBg => 12,
            Self::PreeditFg => 13,
            Self::PreeditUnderline => 14,
            Self::TabIndicatorFg => 15,
            Self::TabBarBg => 16,
            Self::TabActiveBg => 17,
            Self::TabActiveFg => 18,
            Self::TabInactiveFg => 19,
            Self::TabAccent => 20,
            Self::ScrollbarTrack => 21,
            Self::ScrollbarThumb => 22,
            Self::ScrollbarThumbActive => 23,
            Self::SearchMatchBg => 24,
            Self::SearchCurrentMatchBg => 25,
            Self::SearchCurrentMatchBorder => 26,
            Self::OverlayBg => 27,
            Self::OverlayBorder => 28,
            Self::OverlayInputBg => 29,
            Self::OverlayItemSelectedBg => 30,
            Self::OverlayMatchFg => 31,
            Self::ErrorFg => 32,
            Self::DiagnosticError => 33,
            Self::DiagnosticWarning => 34,
            Self::DiagnosticInfo => 35,
            Self::DiagnosticHint => 36,
            Self::InlayHintFg => 37,
            Self::InlayHintBg => 38,
            Self::HoverCodeBg => 39,
            Self::SignatureActiveParamFg => 40,
            Self::FoldPlaceholderFg => 41,
            Self::FoldPlaceholderBg => 42,
            Self::FoldIndicatorFg => 43,
            Self::GitGutterAdded => 44,
            Self::GitGutterModified => 45,
            Self::GitGutterDeleted => 46,
            Self::GitInlineBlameFg => 47,
            Self::SidebarBg => 48,
            Self::SidebarFg => 49,
            Self::SidebarSelectedBg => 50,
            Self::SidebarHoverBg => 51,
            Self::SidebarIgnoredFg => 52,
            Self::SidebarHeaderFg => 53,
            Self::GitStatusAdded => 54,
            Self::GitStatusModified => 55,
            Self::GitStatusDeleted => 56,
            Self::GitStatusUntracked => 57,
            Self::GitStatusConflict => 58,
            Self::Syntax(_) => return None,
        })
    }

    /// Resolve o nome declarativo (usado em temas de extensões `plugin.toml`) para um [`ThemeRole`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let norm = name.trim().to_ascii_lowercase();
        if let Some(syn) = norm.strip_prefix("syntax.") {
            let role_id = match syn {
                "plain" => syntax_role::PLAIN,
                "comment" => syntax_role::COMMENT,
                "comment_doc" | "comment.documentation" => syntax_role::COMMENT_DOC,
                "keyword" => syntax_role::KEYWORD,
                "string" => syntax_role::STRING,
                "string_escape" | "escape" => syntax_role::STRING_ESCAPE,
                "number" => syntax_role::NUMBER,
                "boolean" => syntax_role::BOOLEAN,
                "constant" => syntax_role::CONSTANT,
                "constant_builtin" | "constant.builtin" => syntax_role::CONSTANT_BUILTIN,
                "type" => syntax_role::TYPE,
                "type_builtin" | "type.builtin" => syntax_role::TYPE_BUILTIN,
                "function" => syntax_role::FUNCTION,
                "function_method" | "function.method" => syntax_role::FUNCTION_METHOD,
                "function_macro" | "function.macro" => syntax_role::FUNCTION_MACRO,
                "variable" => syntax_role::VARIABLE,
                "variable_builtin" | "variable.builtin" => syntax_role::VARIABLE_BUILTIN,
                "variable_parameter" | "variable.parameter" => syntax_role::VARIABLE_PARAMETER,
                "property" => syntax_role::PROPERTY,
                "constructor" => syntax_role::CONSTRUCTOR,
                "operator" => syntax_role::OPERATOR,
                "punctuation_bracket" | "punctuation.bracket" => syntax_role::PUNCTUATION_BRACKET,
                "punctuation_delimiter" | "punctuation.delimiter" => {
                    syntax_role::PUNCTUATION_DELIMITER
                }
                "attribute" => syntax_role::ATTRIBUTE,
                "label" => syntax_role::LABEL,
                "tag" => syntax_role::TAG,
                _ => return None,
            };
            return Some(Self::Syntax(role_id));
        }

        Some(match norm.as_str() {
            "editor_bg" => Self::EditorBg,
            "editor_fg" => Self::EditorFg,
            "selection_bg" => Self::SelectionBg,
            "cursor_primary" => Self::CursorPrimary,
            "cursor_secondary" => Self::CursorSecondary,
            "gutter_bg" => Self::GutterBg,
            "gutter_fg" => Self::GutterFg,
            "gutter_active_fg" => Self::GutterActiveFg,
            "active_line_bg" => Self::ActiveLineBg,
            "pane_divider" => Self::PaneDivider,
            "status_bar_bg" => Self::StatusBarBg,
            "status_bar_fg" => Self::StatusBarFg,
            "preedit_bg" => Self::PreeditBg,
            "preedit_fg" => Self::PreeditFg,
            "preedit_underline" => Self::PreeditUnderline,
            "tab_indicator_fg" => Self::TabIndicatorFg,
            "tab_bar_bg" => Self::TabBarBg,
            "tab_active_bg" => Self::TabActiveBg,
            "tab_active_fg" => Self::TabActiveFg,
            "tab_inactive_fg" => Self::TabInactiveFg,
            "tab_accent" => Self::TabAccent,
            "scrollbar_track" => Self::ScrollbarTrack,
            "scrollbar_thumb" => Self::ScrollbarThumb,
            "scrollbar_thumb_active" => Self::ScrollbarThumbActive,
            "search_match_bg" => Self::SearchMatchBg,
            "search_current_match_bg" => Self::SearchCurrentMatchBg,
            "search_current_match_border" => Self::SearchCurrentMatchBorder,
            "overlay_bg" => Self::OverlayBg,
            "overlay_border" => Self::OverlayBorder,
            "overlay_input_bg" => Self::OverlayInputBg,
            "overlay_item_selected_bg" => Self::OverlayItemSelectedBg,
            "overlay_match_fg" => Self::OverlayMatchFg,
            "error_fg" => Self::ErrorFg,
            "diagnostic_error" => Self::DiagnosticError,
            "diagnostic_warning" => Self::DiagnosticWarning,
            "diagnostic_info" => Self::DiagnosticInfo,
            "diagnostic_hint" => Self::DiagnosticHint,
            "inlay_hint_fg" => Self::InlayHintFg,
            "inlay_hint_bg" => Self::InlayHintBg,
            "hover_code_bg" => Self::HoverCodeBg,
            "signature_active_param_fg" => Self::SignatureActiveParamFg,
            "fold_placeholder_fg" => Self::FoldPlaceholderFg,
            "fold_placeholder_bg" => Self::FoldPlaceholderBg,
            "fold_indicator_fg" => Self::FoldIndicatorFg,
            "git_gutter_added" => Self::GitGutterAdded,
            "git_gutter_modified" => Self::GitGutterModified,
            "git_gutter_deleted" => Self::GitGutterDeleted,
            "git_inline_blame_fg" => Self::GitInlineBlameFg,
            "sidebar_bg" => Self::SidebarBg,
            "sidebar_fg" => Self::SidebarFg,
            "sidebar_selected_bg" => Self::SidebarSelectedBg,
            "sidebar_hover_bg" => Self::SidebarHoverBg,
            "sidebar_ignored_fg" => Self::SidebarIgnoredFg,
            "sidebar_header_fg" => Self::SidebarHeaderFg,
            "git_status_added" => Self::GitStatusAdded,
            "git_status_modified" => Self::GitStatusModified,
            "git_status_deleted" => Self::GitStatusDeleted,
            "git_status_untracked" => Self::GitStatusUntracked,
            "git_status_conflict" => Self::GitStatusConflict,
            _ => return None,
        })
    }
}

/// Tabela completa e zero-alocação de estilos semânticos e sintáticos do editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    styles: [Style; ThemeRole::UI_COUNT],
    syntax_styles: [Style; syntax_role::COUNT],
}

impl Default for Theme {
    #[inline]
    fn default() -> Self {
        Self::dark()
    }
}

impl Theme {
    /// Tema escuro padrão do `koda-edit` (identidade Koda: grafite `#17181C`, barra
    /// lateral `#111317`, acento verde-lima `#A5E86F` e seleção azul-escuro `#1B283D`),
    /// com paleta sintática equilibrada para Rust, TOML e JSON.
    pub const fn dark() -> Self {
        let editor_bg = Rgba8::from_hex_rgb(0x17181C);
        let editor_fg = Rgba8::from_hex_rgb(0xE6EAF0);
        let selection_bg = Rgba8::rgba(0x3B, 0x82, 0xF6, 0x55);
        let cursor_primary = Rgba8::from_hex_rgb(0x60A5FA);
        let cursor_secondary = Rgba8::rgba(0x60, 0xA5, 0xFA, 0xAA);
        let gutter_bg = editor_bg;
        let gutter_fg = Rgba8::from_hex_rgb(0x647082);
        let gutter_active_fg = Rgba8::from_hex_rgb(0xCBD5E1);
        let active_line_bg = Rgba8::from_hex_rgb(0x1D1F25);
        let pane_divider = Rgba8::from_hex_rgb(0x24272E);
        let status_bg = Rgba8::from_hex_rgb(0x111317);
        let status_fg = Rgba8::from_hex_rgb(0xA9B2C0);
        let preedit_bg = Rgba8::from_hex_rgb(0x252B37);
        let preedit_fg = Rgba8::from_hex_rgb(0xF8FAFC);
        let preedit_underline = Rgba8::from_hex_rgb(0xF59E0B);
        let tab_indicator = Rgba8::from_hex_rgb(0x3B4454);

        let tab_bar_bg = Rgba8::from_hex_rgb(0x111317);
        let tab_active_bg = editor_bg;
        let tab_active_fg = Rgba8::from_hex_rgb(0xF1F5F9);
        let tab_inactive_fg = Rgba8::from_hex_rgb(0x7D8696);
        let tab_accent = Rgba8::from_hex_rgb(0xA5E86F);
        let sidebar_bg = Rgba8::from_hex_rgb(0x111317);
        let sidebar_selected_bg = Rgba8::from_hex_rgb(0x1B283D);
        let sidebar_hover_bg = Rgba8::from_hex_rgb(0x181D26);
        let sb_track = editor_bg;
        let sb_thumb = Rgba8::rgba(0x94, 0xA3, 0xB8, 0x55);
        let sb_thumb_active = Rgba8::rgba(0x94, 0xA3, 0xB8, 0xAA);
        let search_match = Rgba8::rgba(0xF5, 0x9E, 0x0B, 0x45);
        let search_cur_bg = Rgba8::rgba(0xF5, 0x9E, 0x0B, 0x88);
        let search_cur_border = Rgba8::from_hex_rgb(0xFBBF24);
        let overlay_bg = Rgba8::from_hex_rgb(0x1C2029);
        let overlay_border = Rgba8::from_hex_rgb(0x374151);
        let overlay_input_bg = Rgba8::from_hex_rgb(0x12151B);
        let overlay_item_sel = Rgba8::from_hex_rgb(0x283347);
        let overlay_match_fg = Rgba8::from_hex_rgb(0x60A5FA);
        let error_fg = Rgba8::from_hex_rgb(0xF87171);
        let diag_error = Rgba8::from_hex_rgb(0xF87171);
        let diag_warning = Rgba8::from_hex_rgb(0xFBBF24);
        let diag_info = Rgba8::from_hex_rgb(0x60A5FA);
        let diag_hint = Rgba8::from_hex_rgb(0x94A3B8);
        let inlay_fg = Rgba8::from_hex_rgb(0x8B98AB);
        let inlay_bg = Rgba8::rgba(0x2A, 0x31, 0x40, 0xCC);
        let hover_code_bg = Rgba8::from_hex_rgb(0x13161D);
        let sig_active_fg = Rgba8::from_hex_rgb(0x93C5FD);

        // Paleta sintática escura (inspirada em One Dark / Tokyo Night, alto contraste em #17181C).
        let syn_comment = Rgba8::from_hex_rgb(0x6E7B8F);
        let syn_comment_doc = Rgba8::from_hex_rgb(0x8294AD);
        let syn_keyword = Rgba8::from_hex_rgb(0xC084FC);
        let syn_string = Rgba8::from_hex_rgb(0x86EFAC);
        let syn_escape = Rgba8::from_hex_rgb(0x38BDF8);
        let syn_number = Rgba8::from_hex_rgb(0xFDBA74);
        let syn_boolean = Rgba8::from_hex_rgb(0xFB923C);
        let syn_constant = Rgba8::from_hex_rgb(0xFDBA74);
        let syn_const_builtin = Rgba8::from_hex_rgb(0xFB923C);
        let syn_type = Rgba8::from_hex_rgb(0xFCD34D);
        let syn_type_builtin = Rgba8::from_hex_rgb(0xFBBF24);
        let syn_function = Rgba8::from_hex_rgb(0x60A5FA);
        let syn_method = Rgba8::from_hex_rgb(0x7DD3FC);
        let syn_macro = Rgba8::from_hex_rgb(0x2DD4BF);
        let syn_var_builtin = Rgba8::from_hex_rgb(0xF472B6);
        let syn_var_param = Rgba8::from_hex_rgb(0xD8E2F0);
        let syn_property = Rgba8::from_hex_rgb(0x93C5FD);
        let syn_constructor = Rgba8::from_hex_rgb(0xFDE047);
        let syn_operator = Rgba8::from_hex_rgb(0x94A3B8);
        let syn_bracket = Rgba8::from_hex_rgb(0xA3B1C6);
        let syn_delimiter = Rgba8::from_hex_rgb(0x7C899E);
        let syn_attribute = Rgba8::from_hex_rgb(0xE879F9);
        let syn_label = Rgba8::from_hex_rgb(0xFB7185);
        let syn_tag = Rgba8::from_hex_rgb(0x5EEAD4);

        Self {
            styles: [
                Style::fg_bg(editor_fg, editor_bg),    // EditorBg
                Style::fg_bg(editor_fg, editor_bg),    // EditorFg
                Style::fg_bg(editor_fg, selection_bg), // SelectionBg
                Style::fg(cursor_primary),             // CursorPrimary
                Style::fg(cursor_secondary),           // CursorSecondary
                Style::fg_bg(gutter_fg, gutter_bg),    // GutterBg
                Style::fg_bg(gutter_fg, gutter_bg),    // GutterFg
                Style::fg_bg(gutter_active_fg, gutter_bg).with_attrs(StyleAttrs::BOLD), // GutterActiveFg
                Style::fg_bg(editor_fg, active_line_bg), // ActiveLineBg
                Style::fg_bg(pane_divider, pane_divider), // PaneDivider
                Style::fg_bg(status_fg, status_bg),      // StatusBarBg
                Style::fg_bg(status_fg, status_bg),      // StatusBarFg
                Style::fg_bg(preedit_fg, preedit_bg),    // PreeditBg
                Style::fg_bg(preedit_fg, preedit_bg).with_attrs(StyleAttrs::UNDERLINE), // PreeditFg
                Style::fg(preedit_underline),            // PreeditUnderline
                Style::fg(tab_indicator).with_attrs(StyleAttrs::DIM), // TabIndicatorFg
                Style::fg_bg(tab_inactive_fg, tab_bar_bg), // TabBarBg
                Style::fg_bg(tab_active_fg, tab_active_bg), // TabActiveBg
                Style::fg_bg(tab_active_fg, tab_active_bg), // TabActiveFg
                Style::fg_bg(tab_inactive_fg, tab_bar_bg), // TabInactiveFg
                Style::fg(tab_accent),                   // TabAccent
                Style::fg_bg(sb_track, sb_track),        // ScrollbarTrack
                Style::fg_bg(sb_thumb, sb_thumb),        // ScrollbarThumb
                Style::fg_bg(sb_thumb_active, sb_thumb_active), // ScrollbarThumbActive
                Style::fg_bg(editor_fg, search_match),   // SearchMatchBg
                Style::fg_bg(editor_fg, search_cur_bg),  // SearchCurrentMatchBg
                Style::fg(search_cur_border),            // SearchCurrentMatchBorder
                Style::fg_bg(editor_fg, overlay_bg),     // OverlayBg
                Style::fg(overlay_border),               // OverlayBorder
                Style::fg_bg(editor_fg, overlay_input_bg), // OverlayInputBg
                Style::fg_bg(tab_active_fg, overlay_item_sel), // OverlayItemSelectedBg
                Style::fg(overlay_match_fg).with_attrs(StyleAttrs::BOLD), // OverlayMatchFg
                Style::fg(error_fg),                     // ErrorFg
                Style::fg(diag_error),                   // DiagnosticError
                Style::fg(diag_warning),                 // DiagnosticWarning
                Style::fg(diag_info),                    // DiagnosticInfo
                Style::fg(diag_hint),                    // DiagnosticHint
                Style::fg_bg(inlay_fg, inlay_bg).with_attrs(StyleAttrs::ITALIC), // InlayHintFg
                Style::fg_bg(inlay_fg, inlay_bg),        // InlayHintBg
                Style::fg_bg(editor_fg, hover_code_bg),  // HoverCodeBg
                Style::fg(sig_active_fg).with_attrs(StyleAttrs::BOLD), // SignatureActiveParamFg
                Style::fg_bg(
                    Rgba8::from_hex_rgb(0x94A3B8),
                    Rgba8::rgba(0x28, 0x33, 0x47, 0xDD),
                ), // FoldPlaceholderFg
                Style::fg_bg(
                    Rgba8::from_hex_rgb(0x94A3B8),
                    Rgba8::rgba(0x28, 0x33, 0x47, 0xDD),
                ), // FoldPlaceholderBg
                Style::fg(Rgba8::from_hex_rgb(0x7C899E)), // FoldIndicatorFg
                Style::fg(Rgba8::from_hex_rgb(0x22C55E)), // GitGutterAdded
                Style::fg(Rgba8::from_hex_rgb(0x3B82F6)), // GitGutterModified
                Style::fg(Rgba8::from_hex_rgb(0xEF4444)), // GitGutterDeleted
                Style::fg(Rgba8::from_hex_rgb(0x64748B))
                    .with_attrs(StyleAttrs::ITALIC.union(StyleAttrs::DIM)), // GitInlineBlameFg
                Style::fg_bg(Rgba8::from_hex_rgb(0xC5CDD9), sidebar_bg), // SidebarBg
                Style::fg(Rgba8::from_hex_rgb(0xC5CDD9)), // SidebarFg
                Style::fg_bg(Rgba8::from_hex_rgb(0xF8FAFC), sidebar_selected_bg), // SidebarSelectedBg
                Style::fg_bg(Rgba8::from_hex_rgb(0xE2E8F0), sidebar_hover_bg),    // SidebarHoverBg
                Style::fg(Rgba8::from_hex_rgb(0x5E6A7D)).with_attrs(StyleAttrs::DIM), // SidebarIgnoredFg
                Style::fg(Rgba8::from_hex_rgb(0x8A94A6)).with_attrs(StyleAttrs::BOLD), // SidebarHeaderFg
                Style::fg(Rgba8::from_hex_rgb(0x4ADE80)).with_attrs(StyleAttrs::BOLD), // GitStatusAdded
                Style::fg(Rgba8::from_hex_rgb(0x60A5FA)).with_attrs(StyleAttrs::BOLD), // GitStatusModified
                Style::fg(Rgba8::from_hex_rgb(0xF87171)).with_attrs(StyleAttrs::BOLD), // GitStatusDeleted
                Style::fg(Rgba8::from_hex_rgb(0x86EFAC)).with_attrs(StyleAttrs::BOLD), // GitStatusUntracked
                Style::fg(Rgba8::from_hex_rgb(0xFBBF24)).with_attrs(StyleAttrs::BOLD), // GitStatusConflict
            ],
            syntax_styles: [
                Style::fg(editor_fg),                                      // 0: Plain
                Style::fg(syn_comment).with_attrs(StyleAttrs::ITALIC),     // 1: Comment
                Style::fg(syn_comment_doc).with_attrs(StyleAttrs::ITALIC), // 2: CommentDoc
                Style::fg(syn_keyword),                                    // 3: Keyword
                Style::fg(syn_string),                                     // 4: String
                Style::fg(syn_escape).with_attrs(StyleAttrs::BOLD),        // 5: StringEscape
                Style::fg(syn_number),                                     // 6: Number
                Style::fg(syn_boolean),                                    // 7: Boolean
                Style::fg(syn_constant),                                   // 8: Constant
                Style::fg(syn_const_builtin),                              // 9: ConstantBuiltin
                Style::fg(syn_type),                                       // 10: Type
                Style::fg(syn_type_builtin),                               // 11: TypeBuiltin
                Style::fg(syn_function),                                   // 12: Function
                Style::fg(syn_method),                                     // 13: FunctionMethod
                Style::fg(syn_macro),                                      // 14: FunctionMacro
                Style::fg(editor_fg),                                      // 15: Variable
                Style::fg(syn_var_builtin).with_attrs(StyleAttrs::ITALIC), // 16: VariableBuiltin
                Style::fg(syn_var_param),                                  // 17: VariableParameter
                Style::fg(syn_property),                                   // 18: Property
                Style::fg(syn_constructor),                                // 19: Constructor
                Style::fg(syn_operator),                                   // 20: Operator
                Style::fg(syn_bracket),                                    // 21: PunctuationBracket
                Style::fg(syn_delimiter), // 22: PunctuationDelimiter
                Style::fg(syn_attribute), // 23: Attribute
                Style::fg(syn_label).with_attrs(StyleAttrs::ITALIC), // 24: Label
                Style::fg(syn_tag),       // 25: Tag
            ],
        }
    }

    /// Tema claro de alto contraste do `koda-edit`, com paleta sintática limpa
    /// para Rust, TOML e JSON.
    pub const fn light() -> Self {
        let editor_bg = Rgba8::from_hex_rgb(0xFAFBFD);
        let editor_fg = Rgba8::from_hex_rgb(0x1A202C);
        let selection_bg = Rgba8::rgba(0x25, 0x63, 0xEB, 0x38);
        let cursor_primary = Rgba8::from_hex_rgb(0x2563EB);
        let cursor_secondary = Rgba8::rgba(0x25, 0x63, 0xEB, 0x99);
        let gutter_bg = Rgba8::from_hex_rgb(0xF1F5F9);
        let gutter_fg = Rgba8::from_hex_rgb(0x64748B);
        let gutter_active_fg = Rgba8::from_hex_rgb(0x0F172A);
        let active_line_bg = Rgba8::from_hex_rgb(0xEEF2F7);
        let pane_divider = Rgba8::from_hex_rgb(0xCBD5E1);
        let status_bg = Rgba8::from_hex_rgb(0xE2E8F0);
        let status_fg = Rgba8::from_hex_rgb(0x1E293B);
        let preedit_bg = Rgba8::from_hex_rgb(0xE2E8F0);
        let preedit_fg = Rgba8::from_hex_rgb(0x0F172A);
        let preedit_underline = Rgba8::from_hex_rgb(0xD97706);
        let tab_indicator = Rgba8::from_hex_rgb(0x94A3B8);

        let tab_bar_bg = Rgba8::from_hex_rgb(0xE8EEF5);
        let tab_active_bg = Rgba8::from_hex_rgb(0xFAFBFD);
        let tab_active_fg = Rgba8::from_hex_rgb(0x0F172A);
        let tab_inactive_fg = Rgba8::from_hex_rgb(0x64748B);
        let tab_accent = Rgba8::from_hex_rgb(0x2563EB);
        let sb_track = editor_bg;
        let sb_thumb = Rgba8::rgba(0x64, 0x74, 0x8B, 0x45);
        let sb_thumb_active = Rgba8::rgba(0x47, 0x55, 0x69, 0x88);
        let search_match = Rgba8::rgba(0xF5, 0x9E, 0x0B, 0x40);
        let search_cur_bg = Rgba8::rgba(0xF5, 0x9E, 0x0B, 0x88);
        let search_cur_border = Rgba8::from_hex_rgb(0xD97706);
        let overlay_bg = Rgba8::from_hex_rgb(0xFFFFFF);
        let overlay_border = Rgba8::from_hex_rgb(0xCBD5E1);
        let overlay_input_bg = Rgba8::from_hex_rgb(0xF1F5F9);
        let overlay_item_sel = Rgba8::from_hex_rgb(0xDBEAFE);
        let overlay_match_fg = Rgba8::from_hex_rgb(0x1D4ED8);
        let error_fg = Rgba8::from_hex_rgb(0xDC2626);
        let diag_error = Rgba8::from_hex_rgb(0xDC2626);
        let diag_warning = Rgba8::from_hex_rgb(0xD97706);
        let diag_info = Rgba8::from_hex_rgb(0x2563EB);
        let diag_hint = Rgba8::from_hex_rgb(0x64748B);
        let inlay_fg = Rgba8::from_hex_rgb(0x64748B);
        let inlay_bg = Rgba8::rgba(0xE2, 0xE8, 0xF0, 0xCC);
        let hover_code_bg = Rgba8::from_hex_rgb(0xF1F5F9);
        let sig_active_fg = Rgba8::from_hex_rgb(0x1D4ED8);

        // Paleta sintática clara de alto contraste em #FAFBFD.
        let syn_comment = Rgba8::from_hex_rgb(0x64748B);
        let syn_comment_doc = Rgba8::from_hex_rgb(0x475569);
        let syn_keyword = Rgba8::from_hex_rgb(0x7C3AED);
        let syn_string = Rgba8::from_hex_rgb(0x15803D);
        let syn_escape = Rgba8::from_hex_rgb(0x0369A1);
        let syn_number = Rgba8::from_hex_rgb(0xC2410C);
        let syn_boolean = Rgba8::from_hex_rgb(0xB45309);
        let syn_constant = Rgba8::from_hex_rgb(0xC2410C);
        let syn_const_builtin = Rgba8::from_hex_rgb(0xB45309);
        let syn_type = Rgba8::from_hex_rgb(0x0F766E);
        let syn_type_builtin = Rgba8::from_hex_rgb(0x115E59);
        let syn_function = Rgba8::from_hex_rgb(0x1D4ED8);
        let syn_method = Rgba8::from_hex_rgb(0x0369A1);
        let syn_macro = Rgba8::from_hex_rgb(0x0D9488);
        let syn_var_builtin = Rgba8::from_hex_rgb(0xBE185D);
        let syn_var_param = Rgba8::from_hex_rgb(0x334155);
        let syn_property = Rgba8::from_hex_rgb(0x1E40AF);
        let syn_constructor = Rgba8::from_hex_rgb(0x9A3412);
        let syn_operator = Rgba8::from_hex_rgb(0x475569);
        let syn_bracket = Rgba8::from_hex_rgb(0x334155);
        let syn_delimiter = Rgba8::from_hex_rgb(0x64748B);
        let syn_attribute = Rgba8::from_hex_rgb(0xA21CAF);
        let syn_label = Rgba8::from_hex_rgb(0xBE123C);
        let syn_tag = Rgba8::from_hex_rgb(0x0F766E);

        Self {
            styles: [
                Style::fg_bg(editor_fg, editor_bg),
                Style::fg_bg(editor_fg, editor_bg),
                Style::fg_bg(editor_fg, selection_bg),
                Style::fg(cursor_primary),
                Style::fg(cursor_secondary),
                Style::fg_bg(gutter_fg, gutter_bg),
                Style::fg_bg(gutter_fg, gutter_bg),
                Style::fg_bg(gutter_active_fg, gutter_bg).with_attrs(StyleAttrs::BOLD),
                Style::fg_bg(editor_fg, active_line_bg),
                Style::fg_bg(pane_divider, pane_divider),
                Style::fg_bg(status_fg, status_bg),
                Style::fg_bg(status_fg, status_bg),
                Style::fg_bg(preedit_fg, preedit_bg),
                Style::fg_bg(preedit_fg, preedit_bg).with_attrs(StyleAttrs::UNDERLINE),
                Style::fg(preedit_underline),
                Style::fg(tab_indicator).with_attrs(StyleAttrs::DIM),
                Style::fg_bg(tab_inactive_fg, tab_bar_bg),
                Style::fg_bg(tab_active_fg, tab_active_bg),
                Style::fg_bg(tab_active_fg, tab_active_bg),
                Style::fg_bg(tab_inactive_fg, tab_bar_bg),
                Style::fg(tab_accent),
                Style::fg_bg(sb_track, sb_track),
                Style::fg_bg(sb_thumb, sb_thumb),
                Style::fg_bg(sb_thumb_active, sb_thumb_active),
                Style::fg_bg(editor_fg, search_match),
                Style::fg_bg(editor_fg, search_cur_bg),
                Style::fg(search_cur_border),
                Style::fg_bg(editor_fg, overlay_bg),
                Style::fg(overlay_border),
                Style::fg_bg(editor_fg, overlay_input_bg),
                Style::fg_bg(tab_active_fg, overlay_item_sel),
                Style::fg(overlay_match_fg).with_attrs(StyleAttrs::BOLD),
                Style::fg(error_fg),
                Style::fg(diag_error),
                Style::fg(diag_warning),
                Style::fg(diag_info),
                Style::fg(diag_hint),
                Style::fg_bg(inlay_fg, inlay_bg).with_attrs(StyleAttrs::ITALIC),
                Style::fg_bg(inlay_fg, inlay_bg),
                Style::fg_bg(editor_fg, hover_code_bg),
                Style::fg(sig_active_fg).with_attrs(StyleAttrs::BOLD),
                Style::fg_bg(
                    Rgba8::from_hex_rgb(0x475569),
                    Rgba8::rgba(0xE2, 0xE8, 0xF0, 0xEE),
                ),
                Style::fg_bg(
                    Rgba8::from_hex_rgb(0x475569),
                    Rgba8::rgba(0xE2, 0xE8, 0xF0, 0xEE),
                ),
                Style::fg(Rgba8::from_hex_rgb(0x64748B)),
                Style::fg(Rgba8::from_hex_rgb(0x16A34A)),
                Style::fg(Rgba8::from_hex_rgb(0x2563EB)),
                Style::fg(Rgba8::from_hex_rgb(0xDC2626)),
                Style::fg(Rgba8::from_hex_rgb(0x64748B))
                    .with_attrs(StyleAttrs::ITALIC.union(StyleAttrs::DIM)),
                Style::fg_bg(Rgba8::from_hex_rgb(0x1E293B), Rgba8::from_hex_rgb(0xF1F5F9)),
                Style::fg(Rgba8::from_hex_rgb(0x1E293B)),
                Style::fg_bg(Rgba8::from_hex_rgb(0x0F172A), Rgba8::from_hex_rgb(0xDBEAFE)),
                Style::fg_bg(Rgba8::from_hex_rgb(0x0F172A), Rgba8::from_hex_rgb(0xE2E8F0)),
                Style::fg(Rgba8::from_hex_rgb(0x94A3B8)).with_attrs(StyleAttrs::DIM),
                Style::fg(Rgba8::from_hex_rgb(0x475569)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0x15803D)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0x1D4ED8)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0xDC2626)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0x16A34A)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0xD97706)).with_attrs(StyleAttrs::BOLD),
            ],
            syntax_styles: [
                Style::fg(editor_fg),
                Style::fg(syn_comment).with_attrs(StyleAttrs::ITALIC),
                Style::fg(syn_comment_doc).with_attrs(StyleAttrs::ITALIC),
                Style::fg(syn_keyword),
                Style::fg(syn_string),
                Style::fg(syn_escape).with_attrs(StyleAttrs::BOLD),
                Style::fg(syn_number),
                Style::fg(syn_boolean),
                Style::fg(syn_constant),
                Style::fg(syn_const_builtin),
                Style::fg(syn_type),
                Style::fg(syn_type_builtin),
                Style::fg(syn_function),
                Style::fg(syn_method),
                Style::fg(syn_macro),
                Style::fg(editor_fg),
                Style::fg(syn_var_builtin).with_attrs(StyleAttrs::ITALIC),
                Style::fg(syn_var_param),
                Style::fg(syn_property),
                Style::fg(syn_constructor),
                Style::fg(syn_operator),
                Style::fg(syn_bracket),
                Style::fg(syn_delimiter),
                Style::fg(syn_attribute),
                Style::fg(syn_label).with_attrs(StyleAttrs::ITALIC),
                Style::fg(syn_tag),
            ],
        }
    }

    /// Retorna o [`Style`] associado a `role` em `O(1)`.
    #[inline]
    pub const fn style(&self, role: ThemeRole) -> Style {
        match role.ui_index() {
            Some(idx) => self.styles[idx],
            None => match role {
                ThemeRole::Syntax(id) if (id as usize) < syntax_role::COUNT => {
                    self.syntax_styles[id as usize]
                }
                _ => self.styles[1], // EditorFg fallback
            },
        }
    }

    /// Retorna a cor de fundo associada a `role` (ou `fg` caso `bg` seja `None`).
    #[inline]
    pub const fn bg_or_fg(&self, role: ThemeRole) -> Rgba8 {
        let s = self.style(role);
        match s.bg {
            Some(bg) => bg,
            None => s.fg,
        }
    }

    /// Sobrescreve o [`Style`] de um papel semântico ou sintático específico.
    #[inline]
    pub fn set_style(&mut self, role: ThemeRole, style: Style) {
        if let Some(idx) = role.ui_index() {
            self.styles[idx] = style;
        } else if let ThemeRole::Syntax(id) = role
            && (id as usize) < syntax_role::COUNT
        {
            self.syntax_styles[id as usize] = style;
        }
    }

    /// Constrói um [`Theme`] a partir de uma base (`"dark"` ou `"light"`) e uma lista de
    /// overrides declarativos `(role_name, "#RRGGBB" | "#RRGGBBAA")`.
    #[must_use]
    pub fn from_declarative<S1: AsRef<str>, S2: AsRef<str>>(
        base_is_light: bool,
        overrides: &[(S1, S2)],
    ) -> Self {
        let mut theme = if base_is_light {
            Self::light()
        } else {
            Self::dark()
        };
        for (role_name, hex) in overrides {
            if let (Some(role), Some(color)) = (
                ThemeRole::from_name(role_name.as_ref()),
                Rgba8::from_hex_str(hex.as_ref()),
            ) {
                let mut current = theme.style(role);
                if matches!(
                    role,
                    ThemeRole::EditorBg
                        | ThemeRole::SelectionBg
                        | ThemeRole::GutterBg
                        | ThemeRole::ActiveLineBg
                        | ThemeRole::PaneDivider
                        | ThemeRole::StatusBarBg
                        | ThemeRole::PreeditBg
                        | ThemeRole::TabBarBg
                        | ThemeRole::TabActiveBg
                        | ThemeRole::ScrollbarTrack
                        | ThemeRole::ScrollbarThumb
                        | ThemeRole::ScrollbarThumbActive
                        | ThemeRole::SearchMatchBg
                        | ThemeRole::SearchCurrentMatchBg
                        | ThemeRole::OverlayBg
                        | ThemeRole::OverlayInputBg
                        | ThemeRole::OverlayItemSelectedBg
                        | ThemeRole::InlayHintBg
                        | ThemeRole::HoverCodeBg
                        | ThemeRole::SidebarBg
                        | ThemeRole::SidebarSelectedBg
                        | ThemeRole::SidebarHoverBg
                ) {
                    current.bg = Some(color);
                    if matches!(
                        role,
                        ThemeRole::PaneDivider
                            | ThemeRole::ScrollbarTrack
                            | ThemeRole::ScrollbarThumb
                            | ThemeRole::ScrollbarThumbActive
                    ) {
                        current.fg = color;
                    }
                } else {
                    current.fg = color;
                }
                theme.set_style(role, current);
            }
        }
        theme
    }

    /// Resolve a paleta semântica completa de qualquer [`crate::config::ThemePreset`] em `O(1)`.
    #[must_use]
    pub const fn for_preset(preset: crate::config::ThemePreset, system_dark: bool) -> Self {
        use crate::config::ThemePreset;
        match preset {
            ThemePreset::System => {
                if system_dark {
                    Self::dark()
                } else {
                    Self::light()
                }
            }
            ThemePreset::Dark => Self::dark(),
            ThemePreset::Light => Self::light(),
            ThemePreset::LegacyDark => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x0E1015,
                editor_fg: 0xE2E8F0,
                surface_bg: 0x090B0E,
                active_line_bg: 0x161B24,
                border: 0x1E2530,
                accent: 0x60A5FA,
                sel_rgb: 0x3B82F6,
                dim_fg: 0x64748B,
                error: 0xF87171,
                warning: 0xFBBF24,
                info: 0x60A5FA,
                keyword: 0xC084FC,
                string: 0x4ADE80,
                func: 0x60A5FA,
                ty: 0xFACC15,
                number: 0xFB923C,
                comment: 0x64748B,
                tag: 0x2DD4BF,
            }),
            ThemePreset::CatppuccinMocha => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x1E1E2E,
                editor_fg: 0xCDD6F4,
                surface_bg: 0x181825,
                active_line_bg: 0x292C3C,
                border: 0x313244,
                accent: 0xCBA6F7,
                sel_rgb: 0x89B4FA,
                dim_fg: 0x7F849C,
                error: 0xF38BA8,
                warning: 0xF9E2AF,
                info: 0x89B4FA,
                keyword: 0xCBA6F7,
                string: 0xA6E3A1,
                func: 0x89B4FA,
                ty: 0xF9E2AF,
                number: 0xFAB387,
                comment: 0x6C7086,
                tag: 0x94E2D5,
            }),
            ThemePreset::CatppuccinMacchiato => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x24273A,
                editor_fg: 0xCAD3F5,
                surface_bg: 0x1E2030,
                active_line_bg: 0x31344A,
                border: 0x363A4F,
                accent: 0xC6A0F6,
                sel_rgb: 0x8AADF4,
                dim_fg: 0x8087A2,
                error: 0xED8796,
                warning: 0xEED49F,
                info: 0x8AADF4,
                keyword: 0xC6A0F6,
                string: 0xA6DA95,
                func: 0x8AADF4,
                ty: 0xEED49F,
                number: 0xF5A97F,
                comment: 0x6E738D,
                tag: 0x8BD5CA,
            }),
            ThemePreset::CatppuccinLatte => Self::from_palette(ThemePalette {
                is_light: true,
                editor_bg: 0xEFF1F5,
                editor_fg: 0x4C4F69,
                surface_bg: 0xE6E9EF,
                active_line_bg: 0xE4E8F0,
                border: 0xCCD0DA,
                accent: 0x8839EF,
                sel_rgb: 0x1E66F5,
                dim_fg: 0x7C7F93,
                error: 0xD20F39,
                warning: 0xDF8E1D,
                info: 0x1E66F5,
                keyword: 0x8839EF,
                string: 0x40A02B,
                func: 0x1E66F5,
                ty: 0xDF8E1D,
                number: 0xFE640B,
                comment: 0x8C8FA1,
                tag: 0x179299,
            }),
            ThemePreset::Dracula => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x282A36,
                editor_fg: 0xF8F8F2,
                surface_bg: 0x21222C,
                active_line_bg: 0x343746,
                border: 0x44475A,
                accent: 0xBD93F9,
                sel_rgb: 0x44475A,
                dim_fg: 0x6272A4,
                error: 0xFF5555,
                warning: 0xF1FA8C,
                info: 0x8BE9FD,
                keyword: 0xFF79C6,
                string: 0xF1FA8C,
                func: 0x50FA7B,
                ty: 0x8BE9FD,
                number: 0xBD93F9,
                comment: 0x6272A4,
                tag: 0xFF79C6,
            }),
            ThemePreset::EverforestDark => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x2D353B,
                editor_fg: 0xD3C6AA,
                surface_bg: 0x272E33,
                active_line_bg: 0x343F44,
                border: 0x475258,
                accent: 0xA7C080,
                sel_rgb: 0x543A48,
                dim_fg: 0x859289,
                error: 0xE67E80,
                warning: 0xDBBC7F,
                info: 0x7FBBB3,
                keyword: 0xE67E80,
                string: 0xA7C080,
                func: 0xA7C080,
                ty: 0xDBBC7F,
                number: 0xD699B6,
                comment: 0x859289,
                tag: 0x83C092,
            }),
            ThemePreset::EverforestLight => Self::from_palette(ThemePalette {
                is_light: true,
                editor_bg: 0xFDF6E3,
                editor_fg: 0x5C6A72,
                surface_bg: 0xF4F0D9,
                active_line_bg: 0xEFEBD4,
                border: 0xDDD8BE,
                accent: 0x8DA101,
                sel_rgb: 0x3A94C5,
                dim_fg: 0x939F91,
                error: 0xF85552,
                warning: 0xDFA000,
                info: 0x3A94C5,
                keyword: 0xF85552,
                string: 0x8DA101,
                func: 0x8DA101,
                ty: 0xDFA000,
                number: 0xDF69BA,
                comment: 0x939F91,
                tag: 0x35A77C,
            }),
            ThemePreset::TokyoNight => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x1A1B26,
                editor_fg: 0xC0CAF5,
                surface_bg: 0x16161E,
                active_line_bg: 0x24283B,
                border: 0x292E42,
                accent: 0x7AA2F7,
                sel_rgb: 0x33467C,
                dim_fg: 0x565F89,
                error: 0xF7768E,
                warning: 0xE0AF68,
                info: 0x7DCFFF,
                keyword: 0xBB9AF7,
                string: 0x9ECE6A,
                func: 0x7AA2F7,
                ty: 0x2AC3DE,
                number: 0xFF9E64,
                comment: 0x565F89,
                tag: 0x73DACA,
            }),
            ThemePreset::TokyoNightStorm => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x24283B,
                editor_fg: 0xC0CAF5,
                surface_bg: 0x1F2335,
                active_line_bg: 0x292E42,
                border: 0x3B4261,
                accent: 0x7AA2F7,
                sel_rgb: 0x364A82,
                dim_fg: 0x737AA2,
                error: 0xF7768E,
                warning: 0xE0AF68,
                info: 0x7DCFFF,
                keyword: 0x9D7CD8,
                string: 0x9ECE6A,
                func: 0x7AA2F7,
                ty: 0x2AC3DE,
                number: 0xFF9E64,
                comment: 0x565F89,
                tag: 0x73DACA,
            }),
            ThemePreset::Vesper => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x101010,
                editor_fg: 0xFFFFFF,
                surface_bg: 0x141414,
                active_line_bg: 0x1C1C1C,
                border: 0x282828,
                accent: 0xFFC799,
                sel_rgb: 0xFFC799,
                dim_fg: 0x7A7A7A,
                error: 0xFF8080,
                warning: 0xFFC799,
                info: 0x99FFE4,
                keyword: 0xA0A0A0,
                string: 0x99FFE4,
                func: 0xFFC799,
                ty: 0xFFC799,
                number: 0xFFC799,
                comment: 0x666666,
                tag: 0x99FFE4,
            }),
            ThemePreset::SolarizedDark => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x002B36,
                editor_fg: 0x93A1A1,
                surface_bg: 0x073642,
                active_line_bg: 0x073642,
                border: 0x144754,
                accent: 0x268BD2,
                sel_rgb: 0x268BD2,
                dim_fg: 0x657B83,
                error: 0xDC322F,
                warning: 0xB58900,
                info: 0x2AA198,
                keyword: 0x859900,
                string: 0x2AA198,
                func: 0x268BD2,
                ty: 0xB58900,
                number: 0xD33682,
                comment: 0x586E75,
                tag: 0xCB4B16,
            }),
            ThemePreset::SolarizedLight => Self::from_palette(ThemePalette {
                is_light: true,
                editor_bg: 0xFDF6E3,
                editor_fg: 0x586E75,
                surface_bg: 0xEEE8D5,
                active_line_bg: 0xEEE8D5,
                border: 0xDCD5C1,
                accent: 0x268BD2,
                sel_rgb: 0x268BD2,
                dim_fg: 0x839496,
                error: 0xDC322F,
                warning: 0xB58900,
                info: 0x2AA198,
                keyword: 0x859900,
                string: 0x2AA198,
                func: 0x268BD2,
                ty: 0xB58900,
                number: 0xD33682,
                comment: 0x93A1A1,
                tag: 0xCB4B16,
            }),
            ThemePreset::Monokai => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x272822,
                editor_fg: 0xF8F8F2,
                surface_bg: 0x1E1F1C,
                active_line_bg: 0x3E3D32,
                border: 0x49483E,
                accent: 0xA6E22E,
                sel_rgb: 0x49483E,
                dim_fg: 0x75715E,
                error: 0xF92672,
                warning: 0xE6DB74,
                info: 0x66D9EF,
                keyword: 0xF92672,
                string: 0xE6DB74,
                func: 0xA6E22E,
                ty: 0x66D9EF,
                number: 0xAE81FF,
                comment: 0x75715E,
                tag: 0xFD971F,
            }),
            ThemePreset::OneDark => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x282C34,
                editor_fg: 0xABB2BF,
                surface_bg: 0x21252B,
                active_line_bg: 0x2C313C,
                border: 0x3A3F4B,
                accent: 0x61AFEF,
                sel_rgb: 0x3E4451,
                dim_fg: 0x6B7280,
                error: 0xE06C75,
                warning: 0xE5C07B,
                info: 0x61AFEF,
                keyword: 0xC678DD,
                string: 0x98C379,
                func: 0x61AFEF,
                ty: 0xE5C07B,
                number: 0xD19A66,
                comment: 0x5C6370,
                tag: 0x56B6C2,
            }),
            ThemePreset::GruvboxDark => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x282828,
                editor_fg: 0xEBDBB2,
                surface_bg: 0x1D2021,
                active_line_bg: 0x3C3836,
                border: 0x504945,
                accent: 0xFABD2F,
                sel_rgb: 0x504945,
                dim_fg: 0x928374,
                error: 0xFB4934,
                warning: 0xFABD2F,
                info: 0x83A598,
                keyword: 0xFB4934,
                string: 0xB8BB26,
                func: 0xB8BB26,
                ty: 0xFABD2F,
                number: 0xD3869B,
                comment: 0x928374,
                tag: 0x8EC07C,
            }),
            ThemePreset::Nord => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x2E3440,
                editor_fg: 0xECEFF4,
                surface_bg: 0x272C36,
                active_line_bg: 0x3B4252,
                border: 0x434C5E,
                accent: 0x88C0D0,
                sel_rgb: 0x4C566A,
                dim_fg: 0x616E88,
                error: 0xBF616A,
                warning: 0xEBCB8B,
                info: 0x81A1C1,
                keyword: 0x81A1C1,
                string: 0xA3BE8C,
                func: 0x88C0D0,
                ty: 0x8FBCBB,
                number: 0xB48EAD,
                comment: 0x616E88,
                tag: 0x88C0D0,
            }),
            ThemePreset::RosePine => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x191724,
                editor_fg: 0xE0DEF4,
                surface_bg: 0x1F1D2E,
                active_line_bg: 0x26233A,
                border: 0x312E47,
                accent: 0xEBBCBA,
                sel_rgb: 0x403D52,
                dim_fg: 0x6E6A86,
                error: 0xEB6F92,
                warning: 0xF6C177,
                info: 0x9CCFD8,
                keyword: 0x31748F,
                string: 0xF6C177,
                func: 0xEBBCBA,
                ty: 0x9CCFD8,
                number: 0xC4A7E7,
                comment: 0x6E6A86,
                tag: 0x9CCFD8,
            }),
            ThemePreset::GitHubDark => Self::from_palette(ThemePalette {
                is_light: false,
                editor_bg: 0x0D1117,
                editor_fg: 0xE6EDF3,
                surface_bg: 0x010409,
                active_line_bg: 0x161B22,
                border: 0x30363D,
                accent: 0x58A6FF,
                sel_rgb: 0x1F6FEB,
                dim_fg: 0x7D8590,
                error: 0xF85149,
                warning: 0xD29922,
                info: 0x58A6FF,
                keyword: 0xFF7B72,
                string: 0xA5D6FF,
                func: 0xD2A8FF,
                ty: 0xFFA657,
                number: 0x79C0FF,
                comment: 0x8B949E,
                tag: 0x7EE787,
            }),
            ThemePreset::GitHubLight => Self::from_palette(ThemePalette {
                is_light: true,
                editor_bg: 0xFFFFFF,
                editor_fg: 0x1F2328,
                surface_bg: 0xF6F8FA,
                active_line_bg: 0xEEF2F6,
                border: 0xD0D7DE,
                accent: 0x0969DA,
                sel_rgb: 0x0969DA,
                dim_fg: 0x656D76,
                error: 0xCF222E,
                warning: 0x9A6700,
                info: 0x0969DA,
                keyword: 0xCF222E,
                string: 0x0A3069,
                func: 0x8250DF,
                ty: 0x953800,
                number: 0x0550AE,
                comment: 0x6E7781,
                tag: 0x116329,
            }),
        }
    }

    const fn from_palette(p: ThemePalette) -> Self {
        let editor_bg = Rgba8::from_hex_rgb(p.editor_bg);
        let editor_fg = Rgba8::from_hex_rgb(p.editor_fg);
        let surface_bg = Rgba8::from_hex_rgb(p.surface_bg);
        let active_line_bg = Rgba8::from_hex_rgb(p.active_line_bg);
        let border = Rgba8::from_hex_rgb(p.border);
        let accent = Rgba8::from_hex_rgb(p.accent);
        let dim_fg = Rgba8::from_hex_rgb(p.dim_fg);
        let sel = Rgba8::from_hex_rgb(p.sel_rgb);
        let selection_bg = Rgba8::rgba(sel.r, sel.g, sel.b, if p.is_light { 0x35 } else { 0x55 });
        let cursor_primary = accent;
        let cursor_secondary = Rgba8::rgba(accent.r, accent.g, accent.b, 0x99);
        let sb_thumb = if p.is_light {
            Rgba8::rgba(0x64, 0x74, 0x8B, 0x45)
        } else {
            Rgba8::rgba(0x94, 0xA3, 0xB8, 0x48)
        };
        let sb_thumb_active = if p.is_light {
            Rgba8::rgba(0x47, 0x55, 0x69, 0x88)
        } else {
            Rgba8::rgba(0x94, 0xA3, 0xB8, 0x98)
        };
        let error = Rgba8::from_hex_rgb(p.error);
        let warning = Rgba8::from_hex_rgb(p.warning);
        let info = Rgba8::from_hex_rgb(p.info);
        let keyword = Rgba8::from_hex_rgb(p.keyword);
        let string = Rgba8::from_hex_rgb(p.string);
        let func = Rgba8::from_hex_rgb(p.func);
        let ty = Rgba8::from_hex_rgb(p.ty);
        let number = Rgba8::from_hex_rgb(p.number);
        let comment = Rgba8::from_hex_rgb(p.comment);
        let tag = Rgba8::from_hex_rgb(p.tag);

        let overlay_bg = if p.is_light { editor_bg } else { surface_bg };
        let overlay_input_bg = if p.is_light {
            surface_bg
        } else {
            active_line_bg
        };
        let search_match = Rgba8::rgba(warning.r, warning.g, warning.b, 0x40);
        let search_cur_bg = Rgba8::rgba(warning.r, warning.g, warning.b, 0x85);
        let inlay_bg = Rgba8::rgba(active_line_bg.r, active_line_bg.g, active_line_bg.b, 0xCC);
        let hover_bg = active_line_bg;
        let selected_bg = Rgba8::rgba(
            accent.r,
            accent.g,
            accent.b,
            if p.is_light { 0x26 } else { 0x33 },
        );

        Self {
            styles: [
                Style::fg_bg(editor_fg, editor_bg),    // EditorBg
                Style::fg_bg(editor_fg, editor_bg),    // EditorFg
                Style::fg_bg(editor_fg, selection_bg), // SelectionBg
                Style::fg(cursor_primary),             // CursorPrimary
                Style::fg(cursor_secondary),           // CursorSecondary
                Style::fg_bg(dim_fg, editor_bg),       // GutterBg
                Style::fg_bg(dim_fg, editor_bg),       // GutterFg
                Style::fg_bg(editor_fg, editor_bg).with_attrs(StyleAttrs::BOLD), // GutterActiveFg
                Style::fg_bg(editor_fg, active_line_bg), // ActiveLineBg
                Style::fg_bg(border, border),          // PaneDivider
                Style::fg_bg(dim_fg, surface_bg),      // StatusBarBg
                Style::fg_bg(dim_fg, surface_bg),      // StatusBarFg
                Style::fg_bg(editor_fg, active_line_bg), // PreeditBg
                Style::fg_bg(editor_fg, active_line_bg).with_attrs(StyleAttrs::UNDERLINE), // PreeditFg
                Style::fg(warning),                             // PreeditUnderline
                Style::fg(dim_fg).with_attrs(StyleAttrs::DIM),  // TabIndicatorFg
                Style::fg_bg(dim_fg, surface_bg),               // TabBarBg
                Style::fg_bg(editor_fg, editor_bg),             // TabActiveBg
                Style::fg_bg(editor_fg, editor_bg),             // TabActiveFg
                Style::fg_bg(dim_fg, surface_bg),               // TabInactiveFg
                Style::fg(accent),                              // TabAccent
                Style::fg_bg(editor_bg, editor_bg),             // ScrollbarTrack
                Style::fg_bg(sb_thumb, sb_thumb),               // ScrollbarThumb
                Style::fg_bg(sb_thumb_active, sb_thumb_active), // ScrollbarThumbActive
                Style::fg_bg(editor_fg, search_match),          // SearchMatchBg
                Style::fg_bg(editor_fg, search_cur_bg),         // SearchCurrentMatchBg
                Style::fg(warning),                             // SearchCurrentMatchBorder
                Style::fg_bg(editor_fg, overlay_bg),            // OverlayBg
                Style::fg(border),                              // OverlayBorder
                Style::fg_bg(editor_fg, overlay_input_bg),      // OverlayInputBg
                Style::fg_bg(editor_fg, selected_bg),           // OverlayItemSelectedBg
                Style::fg(accent).with_attrs(StyleAttrs::BOLD), // OverlayMatchFg
                Style::fg(error),                               // ErrorFg
                Style::fg(error),                               // DiagnosticError
                Style::fg(warning),                             // DiagnosticWarning
                Style::fg(info),                                // DiagnosticInfo
                Style::fg(dim_fg),                              // DiagnosticHint
                Style::fg_bg(dim_fg, inlay_bg).with_attrs(StyleAttrs::ITALIC), // InlayHintFg
                Style::fg_bg(dim_fg, inlay_bg),                 // InlayHintBg
                Style::fg_bg(editor_fg, surface_bg),            // HoverCodeBg
                Style::fg(accent).with_attrs(StyleAttrs::BOLD), // SignatureActiveParamFg
                Style::fg_bg(dim_fg, inlay_bg),                 // FoldPlaceholderFg
                Style::fg_bg(dim_fg, inlay_bg),                 // FoldPlaceholderBg
                Style::fg(dim_fg),                              // FoldIndicatorFg
                Style::fg(string),                              // GitGutterAdded
                Style::fg(info),                                // GitGutterModified
                Style::fg(error),                               // GitGutterDeleted
                Style::fg(dim_fg).with_attrs(StyleAttrs::ITALIC.union(StyleAttrs::DIM)), // GitInlineBlameFg
                Style::fg_bg(editor_fg, surface_bg),  // SidebarBg
                Style::fg(editor_fg),                 // SidebarFg
                Style::fg_bg(editor_fg, selected_bg), // SidebarSelectedBg
                Style::fg_bg(editor_fg, hover_bg),    // SidebarHoverBg
                Style::fg(dim_fg).with_attrs(StyleAttrs::DIM), // SidebarIgnoredFg
                Style::fg(dim_fg).with_attrs(StyleAttrs::BOLD), // SidebarHeaderFg
                Style::fg(string).with_attrs(StyleAttrs::BOLD), // GitStatusAdded
                Style::fg(info).with_attrs(StyleAttrs::BOLD), // GitStatusModified
                Style::fg(error).with_attrs(StyleAttrs::BOLD), // GitStatusDeleted
                Style::fg(tag).with_attrs(StyleAttrs::BOLD), // GitStatusUntracked
                Style::fg(warning).with_attrs(StyleAttrs::BOLD), // GitStatusConflict
            ],
            syntax_styles: [
                Style::fg(editor_fg),                              // 0: Plain
                Style::fg(comment).with_attrs(StyleAttrs::ITALIC), // 1: Comment
                Style::fg(comment).with_attrs(StyleAttrs::ITALIC), // 2: CommentDoc
                Style::fg(keyword),                                // 3: Keyword
                Style::fg(string),                                 // 4: String
                Style::fg(tag).with_attrs(StyleAttrs::BOLD),       // 5: StringEscape
                Style::fg(number),                                 // 6: Number
                Style::fg(number),                                 // 7: Boolean
                Style::fg(number),                                 // 8: Constant
                Style::fg(number),                                 // 9: ConstantBuiltin
                Style::fg(ty),                                     // 10: Type
                Style::fg(ty),                                     // 11: TypeBuiltin
                Style::fg(func),                                   // 12: Function
                Style::fg(func),                                   // 13: FunctionMethod
                Style::fg(tag),                                    // 14: FunctionMacro
                Style::fg(editor_fg),                              // 15: Variable
                Style::fg(keyword).with_attrs(StyleAttrs::ITALIC), // 16: VariableBuiltin
                Style::fg(editor_fg),                              // 17: VariableParameter
                Style::fg(info),                                   // 18: Property
                Style::fg(ty),                                     // 19: Constructor
                Style::fg(dim_fg),                                 // 20: Operator
                Style::fg(editor_fg),                              // 21: PunctuationBracket
                Style::fg(dim_fg),                                 // 22: PunctuationDelimiter
                Style::fg(tag),                                    // 23: Attribute
                Style::fg(error).with_attrs(StyleAttrs::ITALIC),   // 24: Label
                Style::fg(tag),                                    // 25: Tag
            ],
        }
    }
}

#[derive(Clone, Copy)]
struct ThemePalette {
    is_light: bool,
    editor_bg: u32,
    editor_fg: u32,
    surface_bg: u32,
    active_line_bg: u32,
    border: u32,
    accent: u32,
    sel_rgb: u32,
    dim_fg: u32,
    error: u32,
    warning: u32,
    info: u32,
    keyword: u32,
    string: u32,
    func: u32,
    ty: u32,
    number: u32,
    comment: u32,
    tag: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_resolves_semantic_and_syntax_roles_with_overrides() {
        let mut theme = Theme::dark();
        assert_eq!(
            theme.bg_or_fg(ThemeRole::EditorBg),
            Rgba8::from_hex_rgb(0x17181C)
        );
        assert_eq!(
            theme.style(ThemeRole::PreeditUnderline).fg,
            Rgba8::from_hex_rgb(0xF59E0B)
        );
        assert_eq!(
            theme.style(ThemeRole::Syntax(syntax_role::KEYWORD)).fg,
            Rgba8::from_hex_rgb(0xC084FC)
        );
        assert!(
            theme
                .style(ThemeRole::Syntax(syntax_role::COMMENT))
                .attrs
                .contains(StyleAttrs::ITALIC)
        );
        // Out-of-bounds syntax role cai graciosamente para EditorFg.
        assert_eq!(
            theme.style(ThemeRole::Syntax(999)).fg,
            theme.style(ThemeRole::EditorFg).fg
        );

        let custom = Style::fg(Rgba8::rgb(10, 20, 30)).with_attrs(StyleAttrs::ITALIC);
        theme.set_style(ThemeRole::CursorPrimary, custom);
        assert_eq!(theme.style(ThemeRole::CursorPrimary), custom);
        theme.set_style(ThemeRole::Syntax(syntax_role::STRING), custom);
        assert_eq!(theme.style(ThemeRole::Syntax(syntax_role::STRING)), custom);
        assert_eq!(
            Rgba8::rgba(0x11, 0x22, 0x33, 0x44).to_packed_u32(),
            0x4433_2211
        );
    }

    #[test]
    fn theme_presets_include_at_least_15_themes_and_system_resolves_light_or_dark() {
        use crate::config::ThemePreset;

        assert!(ThemePreset::ALL.len() >= 15);
        assert_eq!(Theme::for_preset(ThemePreset::System, true), Theme::dark());
        assert_eq!(
            Theme::for_preset(ThemePreset::System, false),
            Theme::light()
        );
        for &preset in ThemePreset::ALL {
            assert_eq!(ThemePreset::from_config_str(preset.as_str()), Some(preset));
            let resolved = Theme::for_preset(preset, true);
            assert_ne!(
                resolved.bg_or_fg(ThemeRole::EditorBg),
                resolved.style(ThemeRole::EditorFg).fg
            );
        }
        assert_eq!(
            ThemePreset::from_config_str("even forest"),
            Some(ThemePreset::EverforestDark)
        );
    }
}
