//! Sistema de temas semânticos e cores RGBA8 desacoplado de GPU.
//!
//! [`Theme`] mapeia cada [`ThemeRole`] para um [`Style`] usando uma tabela de
//! tamanho fixo `[Style; ThemeRole::COUNT]` (acesso `O(1)` infalível, zero
//! alocações na heap e pronto para empacotamento em `QuadInstance`/`GlyphInstance`).

use bitflags::bitflags;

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

/// Papéis semânticos da interface do editor resolvidos pelo [`Theme`].
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemeRole {
    /// Fundo principal da área de edição.
    EditorBg = 0,
    /// Cor padrão do texto do documento.
    EditorFg = 1,
    /// Cor de fundo das regiões selecionadas.
    SelectionBg = 2,
    /// Cor do cursor primário ativo.
    CursorPrimary = 3,
    /// Cor dos cursores secundários em edição multi-cursor.
    CursorSecondary = 4,
    /// Fundo da calha de números de linha (gutter).
    GutterBg = 5,
    /// Cor padrão dos números de linha no gutter.
    GutterFg = 6,
    /// Cor destacada do número da linha ativa no gutter.
    GutterActiveFg = 7,
    /// Fundo suave destacado na linha do cursor primário.
    ActiveLineBg = 8,
    /// Cor dos divisores entre painéis BSP.
    PaneDivider = 9,
    /// Fundo da barra de status inferior.
    StatusBarBg = 10,
    /// Texto da barra de status inferior.
    StatusBarFg = 11,
    /// Fundo da região de composição IME (preedit).
    PreeditBg = 12,
    /// Texto da composição IME (preedit).
    PreeditFg = 13,
    /// Cor da linha de sublinhado da composição IME (preedit).
    PreeditUnderline = 14,
    /// Cor sutil para indicadores visuais de tabulação.
    TabIndicatorFg = 15,
    /// Fundo da barra de abas por painel BSP.
    TabBarBg = 16,
    /// Fundo da aba ativa.
    TabActiveBg = 17,
    /// Texto da aba ativa.
    TabActiveFg = 18,
    /// Texto de abas inativas.
    TabInactiveFg = 19,
    /// Filete de destaque superior da aba ativa.
    TabAccent = 20,
    /// Fundo da trilha da scrollbar.
    ScrollbarTrack = 21,
    /// Cor padrão do indicador (thumb) da scrollbar.
    ScrollbarThumb = 22,
    /// Cor do indicador (thumb) da scrollbar durante arraste.
    ScrollbarThumbActive = 23,
    /// Fundo de destaque de ocorrências de busca no viewport.
    SearchMatchBg = 24,
    /// Fundo de destaque da ocorrência de busca atualmente selecionada.
    SearchCurrentMatchBg = 25,
    /// Borda de destaque da ocorrência de busca atual.
    SearchCurrentMatchBorder = 26,
    /// Fundo principal de painéis overlay (Find/Replace, Palette, Quick Open).
    OverlayBg = 27,
    /// Borda dos painéis overlay.
    OverlayBorder = 28,
    /// Fundo de caixas de texto `MiniInput` dentro de overlays.
    OverlayInputBg = 29,
    /// Fundo do item selecionado na lista de um Picker.
    OverlayItemSelectedBg = 30,
    /// Cor de destaque dos caracteres casados (*fuzzy match indices*) no Picker.
    OverlayMatchFg = 31,
    /// Cor semântica de erro (regex inválido, erro no `config.toml`).
    ErrorFg = 32,
}

impl ThemeRole {
    /// Quantidade total de papéis semânticos suportados pelo [`Theme`].
    pub const COUNT: usize = 33;

    #[inline]
    const fn index(self) -> usize {
        self as usize
    }
}

/// Tabela completa e zero-alocação de estilos semânticos do editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    styles: [Style; ThemeRole::COUNT],
}

impl Default for Theme {
    #[inline]
    fn default() -> Self {
        Self::dark()
    }
}

impl Theme {
    /// Tema escuro padrão de alto contraste do `koda-edit`.
    pub const fn dark() -> Self {
        let editor_bg = Rgba8::from_hex_rgb(0x16181D);
        let editor_fg = Rgba8::from_hex_rgb(0xE6EAF0);
        let selection_bg = Rgba8::rgba(0x3B, 0x82, 0xF6, 0x55);
        let cursor_primary = Rgba8::from_hex_rgb(0x60A5FA);
        let cursor_secondary = Rgba8::rgba(0x60, 0xA5, 0xFA, 0xAA);
        let gutter_bg = Rgba8::from_hex_rgb(0x13151A);
        let gutter_fg = Rgba8::from_hex_rgb(0x647082);
        let gutter_active_fg = Rgba8::from_hex_rgb(0xCBD5E1);
        let active_line_bg = Rgba8::from_hex_rgb(0x1E222B);
        let pane_divider = Rgba8::from_hex_rgb(0x2A303C);
        let status_bg = Rgba8::from_hex_rgb(0x101216);
        let status_fg = Rgba8::from_hex_rgb(0xB8C2D1);
        let preedit_bg = Rgba8::from_hex_rgb(0x252B37);
        let preedit_fg = Rgba8::from_hex_rgb(0xF8FAFC);
        let preedit_underline = Rgba8::from_hex_rgb(0xF59E0B);
        let tab_indicator = Rgba8::from_hex_rgb(0x3B4454);

        let tab_bar_bg = Rgba8::from_hex_rgb(0x111318);
        let tab_active_bg = Rgba8::from_hex_rgb(0x1B1F27);
        let tab_active_fg = Rgba8::from_hex_rgb(0xF1F5F9);
        let tab_inactive_fg = Rgba8::from_hex_rgb(0x8892A4);
        let tab_accent = Rgba8::from_hex_rgb(0x60A5FA);
        let sb_track = Rgba8::from_hex_rgb(0x13151A);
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

        Self {
            styles: [
                Style::fg_bg(editor_fg, editor_bg),                                       // EditorBg
                Style::fg_bg(editor_fg, editor_bg),                                       // EditorFg
                Style::fg_bg(editor_fg, selection_bg),                                    // SelectionBg
                Style::fg(cursor_primary),                                                // CursorPrimary
                Style::fg(cursor_secondary),                                              // CursorSecondary
                Style::fg_bg(gutter_fg, gutter_bg),                                       // GutterBg
                Style::fg_bg(gutter_fg, gutter_bg),                                       // GutterFg
                Style::fg_bg(gutter_active_fg, gutter_bg).with_attrs(StyleAttrs::BOLD),   // GutterActiveFg
                Style::fg_bg(editor_fg, active_line_bg),                                  // ActiveLineBg
                Style::fg_bg(pane_divider, pane_divider),                                 // PaneDivider
                Style::fg_bg(status_fg, status_bg),                                       // StatusBarBg
                Style::fg_bg(status_fg, status_bg),                                       // StatusBarFg
                Style::fg_bg(preedit_fg, preedit_bg),                                     // PreeditBg
                Style::fg_bg(preedit_fg, preedit_bg).with_attrs(StyleAttrs::UNDERLINE),   // PreeditFg
                Style::fg(preedit_underline),                                             // PreeditUnderline
                Style::fg(tab_indicator).with_attrs(StyleAttrs::DIM),                     // TabIndicatorFg
                Style::fg_bg(tab_inactive_fg, tab_bar_bg),                                // TabBarBg
                Style::fg_bg(tab_active_fg, tab_active_bg),                               // TabActiveBg
                Style::fg_bg(tab_active_fg, tab_active_bg),                               // TabActiveFg
                Style::fg_bg(tab_inactive_fg, tab_bar_bg),                                // TabInactiveFg
                Style::fg(tab_accent),                                                    // TabAccent
                Style::fg_bg(sb_track, sb_track),                                         // ScrollbarTrack
                Style::fg_bg(sb_thumb, sb_thumb),                                         // ScrollbarThumb
                Style::fg_bg(sb_thumb_active, sb_thumb_active),                           // ScrollbarThumbActive
                Style::fg_bg(editor_fg, search_match),                                    // SearchMatchBg
                Style::fg_bg(editor_fg, search_cur_bg),                                   // SearchCurrentMatchBg
                Style::fg(search_cur_border),                                             // SearchCurrentMatchBorder
                Style::fg_bg(editor_fg, overlay_bg),                                      // OverlayBg
                Style::fg(overlay_border),                                                // OverlayBorder
                Style::fg_bg(editor_fg, overlay_input_bg),                                // OverlayInputBg
                Style::fg_bg(tab_active_fg, overlay_item_sel),                            // OverlayItemSelectedBg
                Style::fg(overlay_match_fg).with_attrs(StyleAttrs::BOLD),                 // OverlayMatchFg
                Style::fg(error_fg),                                                      // ErrorFg
            ],
        }
    }

    /// Tema claro de alto contraste do `koda-edit`.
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
        let sb_track = Rgba8::from_hex_rgb(0xF1F5F9);
        let sb_thumb = Rgba8::rgba(0x64, 0x74, 0x8B, 0x55);
        let sb_thumb_active = Rgba8::rgba(0x47, 0x55, 0x69, 0x99);
        let search_match = Rgba8::rgba(0xF5, 0x9E, 0x0B, 0x40);
        let search_cur_bg = Rgba8::rgba(0xF5, 0x9E, 0x0B, 0x88);
        let search_cur_border = Rgba8::from_hex_rgb(0xD97706);
        let overlay_bg = Rgba8::from_hex_rgb(0xFFFFFF);
        let overlay_border = Rgba8::from_hex_rgb(0xCBD5E1);
        let overlay_input_bg = Rgba8::from_hex_rgb(0xF1F5F9);
        let overlay_item_sel = Rgba8::from_hex_rgb(0xDBEAFE);
        let overlay_match_fg = Rgba8::from_hex_rgb(0x1D4ED8);
        let error_fg = Rgba8::from_hex_rgb(0xDC2626);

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
            ],
        }
    }

    /// Retorna o [`Style`] associado a `role` em `O(1)`.
    #[inline]
    pub const fn style(&self, role: ThemeRole) -> Style {
        self.styles[role.index()]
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

    /// Sobrescreve o [`Style`] de um papel semântico específico.
    #[inline]
    pub fn set_style(&mut self, role: ThemeRole, style: Style) {
        self.styles[role.index()] = style;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_resolves_semantic_roles_and_allows_overrides() {
        let mut theme = Theme::dark();
        assert_eq!(theme.bg_or_fg(ThemeRole::EditorBg), Rgba8::from_hex_rgb(0x16181D));
        assert_eq!(theme.style(ThemeRole::PreeditUnderline).fg, Rgba8::from_hex_rgb(0xF59E0B));

        let custom = Style::fg(Rgba8::rgb(10, 20, 30)).with_attrs(StyleAttrs::ITALIC);
        theme.set_style(ThemeRole::CursorPrimary, custom);
        assert_eq!(theme.style(ThemeRole::CursorPrimary), custom);
        assert_eq!(
            Rgba8::rgba(0x11, 0x22, 0x33, 0x44).to_packed_u32(),
            0x4433_2211
        );
    }
}
