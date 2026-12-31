//! Sistema de temas semânticos e cores RGBA8 desacoplado de GPU.
//!
//! [`Theme`] mapeia cada [`ThemeRole`] (tanto papéis de UI quanto
//! [`ThemeRole::Syntax`]) para um [`Style`] usando tabelas fixas em stack
//! (`O(1)` infalível, zero alocações na heap e pronto para empacotamento em
//! `QuadInstance`/`GlyphInstance`).

use bitflags::bitflags;

mod contrast;
mod presets;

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
    /// Títulos de documentos (`@markup.heading`).
    pub const HEADING: u16 = 26;
    /// Texto forte (`@markup.strong`).
    pub const STRONG: u16 = 27;
    /// Texto enfatizado (`@markup.italic`).
    pub const EMPHASIS: u16 = 28;
    /// Links (`@markup.link`).
    pub const LINK: u16 = 29;
    /// Quantidade total de papéis sintáticos na tabela fixa do [`super::Theme`].
    pub const COUNT: usize = 30;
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
                "heading" => syntax_role::HEADING,
                "strong" => syntax_role::STRONG,
                "emphasis" => syntax_role::EMPHASIS,
                "link" => syntax_role::LINK,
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
    /// Tema escuro padrão, o mesmo do site: preto, branco e verde-lima `#A3E76D`.
    ///
    /// Cinzas levemente esverdeados separam as áreas. Vermelho e âmbar só aparecem em
    /// erros e avisos.
    pub const fn dark() -> Self {
        let editor_bg = Rgba8::from_hex_rgb(0x121412);
        let editor_fg = Rgba8::from_hex_rgb(0xF1F3F0);
        let selection_bg = Rgba8::from_hex_rgb(0x3A5522);
        let cursor_primary = Rgba8::from_hex_rgb(0xA3E76D);
        let cursor_secondary = Rgba8::rgba(0xA3, 0xE7, 0x6D, 0xAA);
        let gutter_bg = editor_bg;
        let gutter_fg = Rgba8::from_hex_rgb(0x69716A);
        let gutter_active_fg = Rgba8::from_hex_rgb(0xFFFFFF);
        let active_line_bg = Rgba8::from_hex_rgb(0x171A17);
        let pane_divider = Rgba8::from_hex_rgb(0x2A2E2A);
        let status_bg = Rgba8::from_hex_rgb(0x0B0D0B);
        let status_fg = Rgba8::from_hex_rgb(0xA5ACA5);
        let preedit_bg = Rgba8::from_hex_rgb(0x262B26);
        let preedit_fg = Rgba8::from_hex_rgb(0xFFFFFF);
        let preedit_underline = Rgba8::from_hex_rgb(0xF59E0B);
        let tab_indicator = Rgba8::from_hex_rgb(0x3A403A);

        let tab_bar_bg = Rgba8::from_hex_rgb(0x0B0D0B);
        let tab_active_bg = editor_bg;
        let tab_active_fg = Rgba8::from_hex_rgb(0xFFFFFF);
        let tab_inactive_fg = Rgba8::from_hex_rgb(0x9AA19A);
        let tab_accent = Rgba8::from_hex_rgb(0xA3E76D);
        let sidebar_bg = Rgba8::from_hex_rgb(0x0D0F0D);
        let sidebar_selected_bg = Rgba8::from_hex_rgb(0x262B26);
        let sidebar_hover_bg = Rgba8::from_hex_rgb(0x1C1F1C);
        let sb_track = editor_bg;
        let sb_thumb = Rgba8::rgba(0xA5, 0xAC, 0xA5, 0x40);
        let sb_thumb_active = Rgba8::rgba(0xA5, 0xAC, 0xA5, 0x90);
        let search_match = Rgba8::rgba(0xA3, 0xE7, 0x6D, 0x2E);
        let search_cur_bg = Rgba8::rgba(0xA3, 0xE7, 0x6D, 0x66);
        let search_cur_border = Rgba8::from_hex_rgb(0xA3E76D);
        let overlay_bg = Rgba8::from_hex_rgb(0x1A1D1A);
        let overlay_border = Rgba8::from_hex_rgb(0x434943);
        let overlay_input_bg = Rgba8::from_hex_rgb(0x0F110F);
        let overlay_item_sel = Rgba8::from_hex_rgb(0x30352F);
        let overlay_match_fg = Rgba8::from_hex_rgb(0xA3E76D);
        let error_fg = Rgba8::from_hex_rgb(0xF87171);
        let diag_error = Rgba8::from_hex_rgb(0xF87171);
        let diag_warning = Rgba8::from_hex_rgb(0xFBBF24);
        let diag_info = Rgba8::from_hex_rgb(0x60A5FA);
        let diag_hint = Rgba8::from_hex_rgb(0x9AA19A);
        let inlay_fg = Rgba8::from_hex_rgb(0x7D857D);
        let inlay_bg = Rgba8::rgba(0x20, 0x24, 0x20, 0xCC);
        let hover_code_bg = Rgba8::from_hex_rgb(0x0F110F);
        let sig_active_fg = Rgba8::from_hex_rgb(0xA3E76D);

        // Código em branco e verde: palavras-chave em lima, tipos em branco forte.
        let syn_comment = Rgba8::from_hex_rgb(0x7D857D);
        let syn_comment_doc = Rgba8::from_hex_rgb(0x8F978F);
        let syn_keyword = Rgba8::from_hex_rgb(0xA3E76D);
        let syn_string = Rgba8::from_hex_rgb(0xD9F6C4);
        let syn_escape = Rgba8::from_hex_rgb(0xA3E76D);
        let syn_number = Rgba8::from_hex_rgb(0xD9F6C4);
        let syn_boolean = Rgba8::from_hex_rgb(0xA3E76D);
        let syn_constant = Rgba8::from_hex_rgb(0xD9F6C4);
        let syn_const_builtin = Rgba8::from_hex_rgb(0xA3E76D);
        let syn_type = Rgba8::from_hex_rgb(0xFFFFFF);
        let syn_type_builtin = Rgba8::from_hex_rgb(0xFFFFFF);
        let syn_function = Rgba8::from_hex_rgb(0xD3ECBD);
        let syn_method = Rgba8::from_hex_rgb(0xD3ECBD);
        let syn_macro = Rgba8::from_hex_rgb(0xD3ECBD);
        let syn_var_builtin = Rgba8::from_hex_rgb(0xA3E76D);
        let syn_var_param = Rgba8::from_hex_rgb(0xF1F3F0);
        let syn_property = Rgba8::from_hex_rgb(0xE3E8E2);
        let syn_constructor = Rgba8::from_hex_rgb(0xFFFFFF);
        let syn_operator = Rgba8::from_hex_rgb(0xB6BDB6);
        let syn_bracket = Rgba8::from_hex_rgb(0xB6BDB6);
        let syn_delimiter = Rgba8::from_hex_rgb(0x9AA19A);
        let syn_attribute = Rgba8::from_hex_rgb(0x9AA19A);
        let syn_label = Rgba8::from_hex_rgb(0xA3E76D);
        let syn_tag = Rgba8::from_hex_rgb(0xA3E76D);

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
                    Rgba8::from_hex_rgb(0xA5ACA5),
                    Rgba8::rgba(0x26, 0x2B, 0x26, 0xDD),
                ), // FoldPlaceholderFg
                Style::fg_bg(
                    Rgba8::from_hex_rgb(0xA5ACA5),
                    Rgba8::rgba(0x26, 0x2B, 0x26, 0xDD),
                ), // FoldPlaceholderBg
                Style::fg(Rgba8::from_hex_rgb(0x8D958D)), // FoldIndicatorFg
                Style::fg(Rgba8::from_hex_rgb(0xA3E76D)), // GitGutterAdded
                Style::fg(Rgba8::from_hex_rgb(0xFFFFFF)), // GitGutterModified
                Style::fg(Rgba8::from_hex_rgb(0xEF4444)), // GitGutterDeleted
                Style::fg(Rgba8::from_hex_rgb(0x7D857D))
                    .with_attrs(StyleAttrs::ITALIC.union(StyleAttrs::DIM)), // GitInlineBlameFg
                Style::fg_bg(Rgba8::from_hex_rgb(0xC0C7C0), sidebar_bg), // SidebarBg
                Style::fg(Rgba8::from_hex_rgb(0xC0C7C0)), // SidebarFg
                Style::fg_bg(Rgba8::from_hex_rgb(0xFFFFFF), sidebar_selected_bg), // SidebarSelectedBg
                Style::fg_bg(Rgba8::from_hex_rgb(0xFFFFFF), sidebar_hover_bg),    // SidebarHoverBg
                Style::fg(Rgba8::from_hex_rgb(0x69716A)).with_attrs(StyleAttrs::DIM), // SidebarIgnoredFg
                Style::fg(Rgba8::from_hex_rgb(0xF1F3F0)).with_attrs(StyleAttrs::BOLD), // SidebarHeaderFg
                Style::fg(Rgba8::from_hex_rgb(0xA3E76D)).with_attrs(StyleAttrs::BOLD), // GitStatusAdded
                Style::fg(Rgba8::from_hex_rgb(0xA3E76D)).with_attrs(StyleAttrs::BOLD), // GitStatusModified
                Style::fg(Rgba8::from_hex_rgb(0xF87171)).with_attrs(StyleAttrs::BOLD), // GitStatusDeleted
                Style::fg(Rgba8::from_hex_rgb(0xA3E76D)).with_attrs(StyleAttrs::BOLD), // GitStatusUntracked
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
                Style::fg(syn_type).with_attrs(StyleAttrs::BOLD),          // 10: Type
                Style::fg(syn_type_builtin).with_attrs(StyleAttrs::BOLD),  // 11: TypeBuiltin
                Style::fg(syn_function),                                   // 12: Function
                Style::fg(syn_method),                                     // 13: FunctionMethod
                Style::fg(syn_macro),                                      // 14: FunctionMacro
                Style::fg(editor_fg),                                      // 15: Variable
                Style::fg(syn_var_builtin).with_attrs(StyleAttrs::ITALIC), // 16: VariableBuiltin
                Style::fg(syn_var_param),                                  // 17: VariableParameter
                Style::fg(syn_property),                                   // 18: Property
                Style::fg(syn_constructor).with_attrs(StyleAttrs::BOLD),   // 19: Constructor
                Style::fg(syn_operator),                                   // 20: Operator
                Style::fg(syn_bracket),                                    // 21: PunctuationBracket
                Style::fg(syn_delimiter), // 22: PunctuationDelimiter
                Style::fg(syn_attribute), // 23: Attribute
                Style::fg(syn_label).with_attrs(StyleAttrs::ITALIC), // 24: Label
                Style::fg(syn_tag),       // 25: Tag
                Style::fg(syn_keyword).with_attrs(StyleAttrs::BOLD), // 26: Heading
                Style::fg(editor_fg).with_attrs(StyleAttrs::BOLD), // 27: Strong
                Style::fg(editor_fg).with_attrs(StyleAttrs::ITALIC), // 28: Emphasis
                Style::fg(syn_function).with_attrs(StyleAttrs::UNDERLINE), // 29: Link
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
        let gutter_bg = Rgba8::from_hex_rgb(0xFAFBFD);
        let gutter_fg = Rgba8::from_hex_rgb(0x7A828E);
        let gutter_active_fg = Rgba8::from_hex_rgb(0x0F172A);
        let active_line_bg = Rgba8::from_hex_rgb(0xF2F4F7);
        let pane_divider = Rgba8::from_hex_rgb(0xDDE0E6);
        let status_bg = Rgba8::from_hex_rgb(0xF0F2F5);
        let status_fg = Rgba8::from_hex_rgb(0x4B535F);
        let preedit_bg = Rgba8::from_hex_rgb(0xE2E8F0);
        let preedit_fg = Rgba8::from_hex_rgb(0x0F172A);
        let preedit_underline = Rgba8::from_hex_rgb(0xD97706);
        let tab_indicator = Rgba8::from_hex_rgb(0x94A3B8);

        let tab_bar_bg = Rgba8::from_hex_rgb(0xF0F2F5);
        let tab_active_bg = Rgba8::from_hex_rgb(0xFAFBFD);
        let tab_active_fg = Rgba8::from_hex_rgb(0x0F172A);
        let tab_inactive_fg = Rgba8::from_hex_rgb(0x5B6370);
        let tab_accent = Rgba8::from_hex_rgb(0x2563EB);
        let sb_track = editor_bg;
        let sb_thumb = Rgba8::rgba(0x64, 0x74, 0x8B, 0x45);
        let sb_thumb_active = Rgba8::rgba(0x47, 0x55, 0x69, 0x88);
        let search_match = Rgba8::rgba(0xF5, 0x9E, 0x0B, 0x40);
        let search_cur_bg = Rgba8::rgba(0xF5, 0x9E, 0x0B, 0x88);
        let search_cur_border = Rgba8::from_hex_rgb(0xD97706);
        let overlay_bg = Rgba8::from_hex_rgb(0xFFFFFF);
        let overlay_border = Rgba8::from_hex_rgb(0xD3D7DE);
        let overlay_input_bg = Rgba8::from_hex_rgb(0xF4F5F8);
        let overlay_item_sel = Rgba8::from_hex_rgb(0xE8EBF0);
        let overlay_match_fg = Rgba8::from_hex_rgb(0x2563EB);
        let error_fg = Rgba8::from_hex_rgb(0xDC2626);
        let diag_error = Rgba8::from_hex_rgb(0xDC2626);
        let diag_warning = Rgba8::from_hex_rgb(0xB45309);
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
                Style::fg_bg(Rgba8::from_hex_rgb(0x2B323C), Rgba8::from_hex_rgb(0xF0F2F5)),
                Style::fg(Rgba8::from_hex_rgb(0x2B323C)),
                Style::fg_bg(Rgba8::from_hex_rgb(0x0F172A), Rgba8::from_hex_rgb(0xDFE3E9)),
                Style::fg_bg(Rgba8::from_hex_rgb(0x0F172A), Rgba8::from_hex_rgb(0xE7EAEF)),
                Style::fg(Rgba8::from_hex_rgb(0x7A828E)).with_attrs(StyleAttrs::DIM),
                Style::fg(Rgba8::from_hex_rgb(0x5B6370)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0x15803D)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0x1D4ED8)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0xDC2626)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0x16A34A)).with_attrs(StyleAttrs::BOLD),
                Style::fg(Rgba8::from_hex_rgb(0xB45309)).with_attrs(StyleAttrs::BOLD),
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
                Style::fg(syn_keyword).with_attrs(StyleAttrs::BOLD),
                Style::fg(editor_fg).with_attrs(StyleAttrs::BOLD),
                Style::fg(editor_fg).with_attrs(StyleAttrs::ITALIC),
                Style::fg(syn_function).with_attrs(StyleAttrs::UNDERLINE),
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_resolves_semantic_and_syntax_roles_with_overrides() {
        let mut theme = Theme::dark();
        assert_eq!(
            theme.bg_or_fg(ThemeRole::EditorBg),
            Rgba8::from_hex_rgb(0x121412)
        );
        assert_eq!(
            theme.style(ThemeRole::PreeditUnderline).fg,
            Rgba8::from_hex_rgb(0xF59E0B)
        );
        assert_eq!(
            theme.style(ThemeRole::Syntax(syntax_role::KEYWORD)).fg,
            Rgba8::from_hex_rgb(0xA3E76D)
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
