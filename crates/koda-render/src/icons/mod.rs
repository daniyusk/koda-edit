//! Ícones vetoriais do chrome ([`IconId`]) e marca `K` do Koda.
//!
//! Os ícones são definidos como paths SVG estáticos ([`paths`]) e rasterizados via
//! `zeno` **somente na primeira solicitação de cada `(ícone, tamanho)`**, sendo então
//! cacheados no [`crate::text::GlyphAtlas`] (plano `Mono` tingível ou plano `Color`
//! para a marca policromática). No caminho por frame, cada ícone é apenas mais um
//! [`crate::primitives::GlyphInstance`] de 32 bytes no Pass 2 — sem textura extra,
//! sem draw call adicional e sem alocações em regime estacionário.

mod paths;

use koda_core::{FileIconKind, Rgba8};
use zeno::{Cap, Command, Join, Mask, PathData, Point, Stroke};

use crate::primitives::GlyphAtlasKind;
use crate::text::RasterizedGlyph;

use paths::{BRAND_VIEWBOX, ICON_GRID_UNITS, Layer, Paint, STROKE_UNITS};

/// Maior tamanho rasterizável de um ícone (proteção contra escalas absurdas).
const MAX_ICON_PX: u16 = 256;

/// Identificador estável de cada ícone do chrome.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconId {
    /// Seta de pasta recolhida.
    ChevronRight,
    /// Seta de pasta expandida.
    ChevronDown,
    /// Pasta fechada.
    Folder,
    /// Pasta aberta.
    FolderOpen,
    /// Documento genérico.
    File,
    /// Texto / log.
    Text,
    /// Rust.
    Rust,
    /// TOML.
    Toml,
    /// Markdown.
    Markdown,
    /// JSON.
    Json,
    /// TypeScript.
    TypeScript,
    /// JavaScript.
    JavaScript,
    /// Python.
    Python,
    /// C / C++.
    CFamily,
    /// HTML.
    Html,
    /// CSS.
    Css,
    /// YAML / INI / configuração.
    Config,
    /// Script de shell / terminal.
    Shell,
    /// Arquivo de lock.
    Lock,
    /// Branch Git (barra de status e metadados Git).
    Branch,
    /// Licença.
    License,
    /// Imagem.
    Image,
    /// Aba `Files` do cabeçalho.
    Files,
    /// Aba `Search` do cabeçalho.
    Search,
    /// Aviso (Workspace Trust restrito).
    Warning,
    /// Botão fechar `×`.
    Close,
    /// Mover o painel para o dock inferior.
    PanelBottom,
    /// Mover o painel para a barra lateral.
    PanelLeft,
    /// Indicador de alterações pendentes.
    DirtyDot,
    /// Marca `K` policromática do Koda.
    Brand,
    /// Dividir editor à direita.
    SplitRight,
    /// Terminal integrado.
    Terminal,
    /// Novo arquivo.
    NewFile,
    /// Nova pasta.
    NewFolder,
    /// Atualizar.
    Refresh,
    /// Recolher pastas.
    CollapseAll,
    /// Adicionar.
    Plus,
    /// Remover.
    Minus,
    /// Confirmar.
    Check,
    /// Histórico / recentes.
    History,
    /// Salvar (disquete).
    Save,
    /// Salvar todos.
    SaveAll,
    /// Desfazer.
    Undo,
    /// Refazer.
    Redo,
    /// Recortar (tesoura).
    Cut,
    /// Copiar.
    Copy,
    /// Colar (prancheta).
    Paste,
    /// Substituir.
    Replace,
    /// Selecionar tudo.
    SelectAll,
    /// Formatar documento.
    Format,
    /// Paleta de comandos.
    CommandPalette,
    /// Dividir editor abaixo.
    SplitDown,
    /// Quebra de linha.
    WordWrap,
    /// Sair do aplicativo.
    Exit,
    /// Fechar editor.
    CloseEditor,
    /// Próxima alteração.
    ArrowDown,
    /// Alteração anterior.
    ArrowUp,
    /// Reverter alteração.
    Revert,
    /// Blame em linha (autor).
    Blame,
    /// Fechar pasta.
    FolderClose,
    /// Seta para a esquerda (`←`).
    ArrowLeft,
    /// Seta para a direita (`→`).
    ArrowRight,
    /// Alternar tema claro/escuro.
    Theme,
    /// Engrenagem de configurações (`⚙`).
    Settings,
    /// Escudo de Workspace Trust.
    Shield,
    /// Aba `PROBLEMS`.
    Problems,
    /// Aba `OUTPUT`.
    Output,
    /// Extensões.
    Extensions,
    /// Mais ações (`⋯`).
    More,
    /// Maximizar painel inferior.
    Maximize,
    /// Restaurar painel inferior.
    Restore,
    /// Limpar saída.
    ClearAll,
    /// Símbolo do Koda Agents, um K aberto com estrela em negativo.
    Agents,
    /// Conversa de uma sessão.
    Chat,
    /// Camadas do gerenciador de modelos.
    Layers,
    /// Runtime de inferência.
    Chip,
    /// Modo de edição.
    Pencil,
    /// Etapas de um plano.
    Steps,
    /// Marca durante a entrada, ainda sem o sinal de código.
    BrandCursor,
}

impl IconId {
    /// Ícone correspondente a um [`koda_core::ChromeIcon`] semântico do núcleo.
    #[must_use]
    pub const fn for_chrome(icon: koda_core::ChromeIcon) -> Self {
        use koda_core::ChromeIcon as C;
        match icon {
            C::Brand => Self::Brand,
            C::Search => Self::Search,
            C::Files => Self::Files,
            C::Branch | C::SourceControl => Self::Branch,
            C::History | C::Recent => Self::History,
            C::SplitRight => Self::SplitRight,
            C::Terminal => Self::Terminal,
            C::PanelLeft => Self::PanelLeft,
            C::NewFile => Self::NewFile,
            C::NewFolder => Self::NewFolder,
            C::FolderOpen => Self::FolderOpen,
            C::File => Self::File,
            C::Refresh => Self::Refresh,
            C::CollapseAll => Self::CollapseAll,
            C::Plus => Self::Plus,
            C::Minus => Self::Minus,
            C::Check => Self::Check,
            C::Close => Self::Close,
            C::Save => Self::Save,
            C::SaveAll => Self::SaveAll,
            C::Undo => Self::Undo,
            C::Redo => Self::Redo,
            C::Cut => Self::Cut,
            C::Copy => Self::Copy,
            C::Paste => Self::Paste,
            C::Replace => Self::Replace,
            C::SelectAll => Self::SelectAll,
            C::Format => Self::Format,
            C::CommandPalette => Self::CommandPalette,
            C::SplitDown => Self::SplitDown,
            C::WordWrap => Self::WordWrap,
            C::Exit => Self::Exit,
            C::CloseEditor => Self::CloseEditor,
            C::ArrowDown => Self::ArrowDown,
            C::ArrowUp => Self::ArrowUp,
            C::ArrowLeft => Self::ArrowLeft,
            C::ArrowRight => Self::ArrowRight,
            C::Revert => Self::Revert,
            C::Blame => Self::Blame,
            C::FolderClose => Self::FolderClose,
            C::PanelBottom => Self::PanelBottom,
            C::Theme => Self::Theme,
            C::Settings => Self::Settings,
            C::Shield => Self::Shield,
            C::Problems => Self::Problems,
            C::Output => Self::Output,
            C::Extensions => Self::Extensions,
            C::More => Self::More,
            C::Maximize => Self::Maximize,
            C::Restore => Self::Restore,
            C::ClearAll => Self::ClearAll,
        }
    }

    /// Ícone correspondente a um [`FileIconKind`] classificado pelo núcleo.
    #[must_use]
    pub const fn for_file(kind: FileIconKind) -> Self {
        match kind {
            FileIconKind::File => Self::File,
            FileIconKind::Folder => Self::Folder,
            FileIconKind::FolderOpen => Self::FolderOpen,
            FileIconKind::Rust => Self::Rust,
            FileIconKind::Toml => Self::Toml,
            FileIconKind::Markdown => Self::Markdown,
            FileIconKind::Json => Self::Json,
            FileIconKind::TypeScript => Self::TypeScript,
            FileIconKind::JavaScript => Self::JavaScript,
            FileIconKind::Python => Self::Python,
            FileIconKind::CFamily => Self::CFamily,
            FileIconKind::Html => Self::Html,
            FileIconKind::Css => Self::Css,
            FileIconKind::Config => Self::Config,
            FileIconKind::Shell | FileIconKind::Terminal => Self::Shell,
            FileIconKind::Lock => Self::Lock,
            FileIconKind::Git => Self::Branch,
            FileIconKind::License => Self::License,
            FileIconKind::Image => Self::Image,
            FileIconKind::Text => Self::Text,
            FileIconKind::Settings => Self::Settings,
        }
    }

    /// `true` para ícones policromáticos (plano `Color` do atlas, sem tingimento).
    #[must_use]
    pub const fn is_color(self) -> bool {
        matches!(self, Self::Brand | Self::BrandCursor)
    }

    const fn layers(self) -> &'static [Layer] {
        match self {
            Self::ChevronRight => paths::CHEVRON_RIGHT,
            Self::ChevronDown => paths::CHEVRON_DOWN,
            Self::Folder => paths::FOLDER,
            Self::FolderOpen => paths::FOLDER_OPEN,
            Self::File => paths::FILE,
            Self::Text => paths::TEXT,
            Self::Rust => paths::RUST,
            Self::Toml => paths::TOML,
            Self::Markdown => paths::MARKDOWN,
            Self::Json => paths::JSON,
            Self::TypeScript => paths::TYPESCRIPT,
            Self::JavaScript => paths::JAVASCRIPT,
            Self::Python => paths::PYTHON,
            Self::CFamily => paths::C_FAMILY,
            Self::Html => paths::HTML,
            Self::Css => paths::CSS,
            Self::Config => paths::CONFIG,
            Self::Shell => paths::SHELL,
            Self::Lock => paths::LOCK,
            Self::Branch => paths::BRANCH,
            Self::License => paths::LICENSE,
            Self::Image => paths::IMAGE,
            Self::Files => paths::FILES,
            Self::Search => paths::SEARCH,
            Self::Warning => paths::WARNING,
            Self::Close => paths::CLOSE,
            Self::PanelBottom => paths::PANEL_BOTTOM,
            Self::PanelLeft => paths::PANEL_LEFT,
            Self::DirtyDot => paths::DIRTY_DOT,
            Self::Brand => paths::BRAND,
            Self::Agents => paths::AGENTS,
            Self::Chat => paths::CHAT,
            Self::Layers => paths::LAYERS,
            Self::Chip => paths::CHIP,
            Self::Pencil => paths::PENCIL,
            Self::Steps => paths::STEPS,
            Self::BrandCursor => paths::BRAND_CURSOR,
            Self::SplitRight => paths::SPLIT_RIGHT,
            Self::Terminal => paths::TERMINAL,
            Self::NewFile => paths::NEW_FILE,
            Self::NewFolder => paths::NEW_FOLDER,
            Self::Refresh => paths::REFRESH,
            Self::CollapseAll => paths::COLLAPSE_ALL,
            Self::Plus => paths::PLUS,
            Self::Minus => paths::MINUS,
            Self::Check => paths::CHECK,
            Self::History => paths::HISTORY,
            Self::Save => paths::SAVE,
            Self::SaveAll => paths::SAVE_ALL,
            Self::Undo => paths::UNDO,
            Self::Redo => paths::REDO,
            Self::Cut => paths::CUT,
            Self::Copy => paths::COPY,
            Self::Paste => paths::PASTE,
            Self::Replace => paths::REPLACE,
            Self::SelectAll => paths::SELECT_ALL,
            Self::Format => paths::FORMAT,
            Self::CommandPalette => paths::COMMAND_PALETTE,
            Self::SplitDown => paths::SPLIT_DOWN,
            Self::WordWrap => paths::WORD_WRAP,
            Self::Exit => paths::EXIT,
            Self::CloseEditor => paths::CLOSE_EDITOR,
            Self::ArrowDown => paths::ARROW_DOWN,
            Self::ArrowUp => paths::ARROW_UP,
            Self::Revert => paths::REVERT,
            Self::Blame => paths::BLAME,
            Self::FolderClose => paths::FOLDER_CLOSE,
            Self::ArrowLeft => paths::ARROW_LEFT,
            Self::ArrowRight => paths::ARROW_RIGHT,
            Self::Theme => paths::THEME,
            Self::Settings => paths::SETTINGS,
            Self::Shield => paths::SHIELD,
            Self::Problems => paths::PROBLEMS,
            Self::Output => paths::OUTPUT,
            Self::Extensions => paths::EXTENSIONS,
            Self::More => paths::MORE,
            Self::Maximize => paths::MAXIMIZE,
            Self::Restore => paths::RESTORE,
            Self::ClearAll => paths::CLEAR_ALL,
        }
    }
}

/// Cor de identificação por tipo de arquivo (reservada a informação útil: tipo).
#[must_use]
pub const fn file_icon_tint(kind: FileIconKind) -> Rgba8 {
    let rgb = match kind {
        FileIconKind::Folder | FileIconKind::FolderOpen => 0x8C98AA,
        FileIconKind::File | FileIconKind::Lock => 0x8B95A5,
        FileIconKind::Text | FileIconKind::Config => 0x9AA4B4,
        FileIconKind::Rust => 0xE38C5B,
        FileIconKind::Toml => 0xB39DF0,
        FileIconKind::Markdown => 0x6CA8F0,
        FileIconKind::Json => 0xE8C25A,
        FileIconKind::TypeScript => 0x4C8FE8,
        FileIconKind::JavaScript => 0xE6D35A,
        FileIconKind::Python => 0x5FB0C9,
        FileIconKind::CFamily => 0x7A9CE8,
        FileIconKind::Html => 0xE8704A,
        FileIconKind::Css => 0x5DA8E0,
        FileIconKind::Shell | FileIconKind::Terminal => 0x9CC47E,
        FileIconKind::Git => 0xE8735A,
        FileIconKind::License => 0xD8B45A,
        FileIconKind::Image => 0xC383E0,
        FileIconKind::Settings => 0x94A3B8,
    };
    Rgba8::from_hex_rgb(rgb)
}

/// Converte os comandos de `d` para pixels: `p * scale + offset`.
fn scaled_commands(d: &str, scale: f32, offset: (f32, f32), out: &mut Vec<Command>) {
    out.clear();
    let map = |p: Point| Point::new(p.x * scale + offset.0, p.y * scale + offset.1);
    out.extend(d.commands().map(|cmd| match cmd {
        Command::MoveTo(p) => Command::MoveTo(map(p)),
        Command::LineTo(p) => Command::LineTo(map(p)),
        Command::CurveTo(a, b, p) => Command::CurveTo(map(a), map(b), map(p)),
        Command::QuadTo(a, p) => Command::QuadTo(map(a), map(p)),
        Command::Close => Command::Close,
    }));
}

/// Rasteriza uma camada em `cov` (máscara alfa `size × size`, sobrescrita).
fn render_layer(
    layer: &Layer,
    scale: f32,
    offset: (f32, f32),
    size: u32,
    cmds: &mut Vec<Command>,
    cov: &mut [u8],
) {
    scaled_commands(layer.d, scale, offset, cmds);
    cov.fill(0);
    let mut mask = Mask::new(cmds.as_slice());
    mask.size(size, size);
    if layer.paint == Paint::Stroke {
        let mut stroke = Stroke::new((STROKE_UNITS * scale).max(1.0));
        stroke.cap(Cap::Round).join(Join::Round);
        mask.style(stroke);
    }
    mask.render_into(cov, None);
}

/// Escala e deslocamento que centralizam a grade do ícone em `size × size` px.
fn icon_transform(id: IconId, size: u32) -> (f32, (f32, f32)) {
    let px = size as f32;
    if id.is_color() {
        let (vx, vy, vw, vh) = BRAND_VIEWBOX;
        let scale = px / vw.max(vh);
        let ox = (px - vw * scale) * 0.5 - vx * scale;
        let oy = (px - vh * scale) * 0.5 - vy * scale;
        (scale, (ox, oy))
    } else {
        (px / ICON_GRID_UNITS, (0.0, 0.0))
    }
}

/// Rasteriza `id` em `size_px × size_px`: máscara `Mono` (alfa tingível) para ícones
/// de traço, ou RGBA pré-multiplicado (`Color`) para a marca policromática.
///
/// Executado apenas em *cache miss* do atlas, nunca no caminho por frame em regime.
#[must_use]
pub fn rasterize_icon(id: IconId, size_px: u16) -> Option<RasterizedGlyph> {
    let size = u32::from(size_px.clamp(4, MAX_ICON_PX));
    let (scale, offset) = icon_transform(id, size);
    let n = (size * size) as usize;
    let mut cmds = Vec::with_capacity(64);
    let mut cov = vec![0u8; n];

    let (kind, pixels) = if id.is_color() {
        let mut rgba = vec![0u8; n * 4];
        for layer in id.layers() {
            render_layer(layer, scale, offset, size, &mut cmds, &mut cov);
            let [_, r, g, b] = layer.rgb.to_be_bytes();
            composite_over_premul(&mut rgba, &cov, [r, g, b]);
        }
        (GlyphAtlasKind::Color, rgba)
    } else {
        let mut alpha = vec![0u8; n];
        for layer in id.layers() {
            render_layer(layer, scale, offset, size, &mut cmds, &mut cov);
            for (dst, &src) in alpha.iter_mut().zip(cov.iter()) {
                *dst = (*dst).max(src);
            }
        }
        (GlyphAtlasKind::Mono, alpha)
    };

    let dim = u16::try_from(size).ok()?;
    Some(RasterizedGlyph {
        left: 0,
        top: 0,
        pixel_width: dim,
        pixel_height: dim,
        texel_width: dim,
        texel_height: dim,
        kind,
        pixels,
    })
}

/// Composição `src over dst` em RGBA pré-multiplicado com cobertura `cov`.
fn composite_over_premul(dst: &mut [u8], cov: &[u8], rgb: [u8; 3]) {
    for (px, &a) in dst.as_chunks_mut::<4>().0.iter_mut().zip(cov.iter()) {
        if a == 0 {
            continue;
        }
        let a32 = u32::from(a);
        let inv = 255 - a32;
        for ch in 0..3 {
            let src = u32::from(rgb[ch]) * a32 / 255;
            px[ch] = (src + u32::from(px[ch]) * inv / 255).min(255) as u8;
        }
        px[3] = (a32 + u32::from(px[3]) * inv / 255).min(255) as u8;
    }
}

/// Rasteriza a marca `K` em RGBA **não** pré-multiplicado (`size × size`), formato
/// esperado por ícones de janela nativos (ex.: `winit::window::Icon::from_rgba`).
#[must_use]
pub fn brand_icon_rgba(size: u32) -> Vec<u8> {
    let size_px = u16::try_from(size.clamp(4, u32::from(MAX_ICON_PX))).unwrap_or(MAX_ICON_PX);
    let Some(raster) = rasterize_icon(IconId::Brand, size_px) else {
        return Vec::new();
    };
    let mut out = raster.pixels;
    for px in out.as_chunks_mut::<4>().0 {
        let a = u32::from(px[3]);
        if a > 0 && a < 255 {
            for ch in px.iter_mut().take(3) {
                *ch = ((u32::from(*ch) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_rasterizes_non_empty_at_ui_sizes() {
        let all = [
            IconId::ChevronRight,
            IconId::ChevronDown,
            IconId::Folder,
            IconId::FolderOpen,
            IconId::File,
            IconId::Text,
            IconId::Rust,
            IconId::Toml,
            IconId::Markdown,
            IconId::Json,
            IconId::TypeScript,
            IconId::JavaScript,
            IconId::Python,
            IconId::CFamily,
            IconId::Html,
            IconId::Css,
            IconId::Config,
            IconId::Shell,
            IconId::Lock,
            IconId::Branch,
            IconId::License,
            IconId::Image,
            IconId::Files,
            IconId::Search,
            IconId::Warning,
            IconId::Close,
            IconId::PanelBottom,
            IconId::PanelLeft,
            IconId::DirtyDot,
            IconId::Brand,
            IconId::SplitRight,
            IconId::Terminal,
            IconId::NewFile,
            IconId::NewFolder,
            IconId::Refresh,
            IconId::CollapseAll,
            IconId::Plus,
            IconId::Minus,
            IconId::Check,
            IconId::History,
            IconId::Save,
            IconId::SaveAll,
            IconId::Undo,
            IconId::Redo,
            IconId::Cut,
            IconId::Copy,
            IconId::Paste,
            IconId::Replace,
            IconId::SelectAll,
            IconId::Format,
            IconId::CommandPalette,
            IconId::SplitDown,
            IconId::WordWrap,
            IconId::Exit,
            IconId::CloseEditor,
            IconId::ArrowDown,
            IconId::ArrowUp,
            IconId::Revert,
            IconId::Blame,
            IconId::FolderClose,
            IconId::ArrowLeft,
            IconId::ArrowRight,
            IconId::Theme,
            IconId::Settings,
            IconId::Shield,
            IconId::Problems,
            IconId::Output,
            IconId::Extensions,
            IconId::More,
            IconId::Maximize,
            IconId::Restore,
            IconId::ClearAll,
            IconId::Agents,
            IconId::Chat,
            IconId::Layers,
            IconId::Chip,
            IconId::Pencil,
            IconId::Steps,
            IconId::BrandCursor,
        ];
        // Garante em tempo de compilação que novas variantes em `IconId` entrem no teste.
        let assert_covered = |id: IconId| match id {
            IconId::ChevronRight
            | IconId::ChevronDown
            | IconId::Folder
            | IconId::FolderOpen
            | IconId::File
            | IconId::Text
            | IconId::Rust
            | IconId::Toml
            | IconId::Markdown
            | IconId::Json
            | IconId::TypeScript
            | IconId::JavaScript
            | IconId::Python
            | IconId::CFamily
            | IconId::Html
            | IconId::Css
            | IconId::Config
            | IconId::Shell
            | IconId::Lock
            | IconId::Branch
            | IconId::License
            | IconId::Image
            | IconId::Files
            | IconId::Search
            | IconId::Warning
            | IconId::Close
            | IconId::PanelBottom
            | IconId::PanelLeft
            | IconId::DirtyDot
            | IconId::Brand
            | IconId::SplitRight
            | IconId::Terminal
            | IconId::NewFile
            | IconId::NewFolder
            | IconId::Refresh
            | IconId::CollapseAll
            | IconId::Plus
            | IconId::Minus
            | IconId::Check
            | IconId::History
            | IconId::Save
            | IconId::SaveAll
            | IconId::Undo
            | IconId::Redo
            | IconId::Cut
            | IconId::Copy
            | IconId::Paste
            | IconId::Replace
            | IconId::SelectAll
            | IconId::Format
            | IconId::CommandPalette
            | IconId::SplitDown
            | IconId::WordWrap
            | IconId::Exit
            | IconId::CloseEditor
            | IconId::ArrowDown
            | IconId::ArrowUp
            | IconId::Revert
            | IconId::Blame
            | IconId::FolderClose
            | IconId::ArrowLeft
            | IconId::ArrowRight
            | IconId::Theme
            | IconId::Settings
            | IconId::Shield
            | IconId::Problems
            | IconId::Output
            | IconId::Extensions
            | IconId::More
            | IconId::Maximize
            | IconId::Restore
            | IconId::ClearAll
            | IconId::Agents
            | IconId::Chat
            | IconId::Layers
            | IconId::Chip
            | IconId::Pencil
            | IconId::Steps
            | IconId::BrandCursor => {}
        };
        assert_eq!(all.len(), usize::from(IconId::BrandCursor as u8) + 1);
        for id in all {
            assert_covered(id);
            for size in [14_u16, 16, 32] {
                let r = rasterize_icon(id, size).expect("raster");
                assert_eq!(r.pixel_width, size);
                let bpp = if id.is_color() { 4 } else { 1 };
                assert_eq!(r.pixels.len(), usize::from(size) * usize::from(size) * bpp);
                let ink: u32 = r.pixels.iter().map(|&b| u32::from(b)).sum();
                assert!(ink > 0, "{id:?} @ {size}px vazio");
            }
        }
    }

    #[test]
    fn welcome_cursor_preserves_the_official_mark_outside_the_reveal() {
        let cursor = rasterize_icon(IconId::BrandCursor, 64).expect("cursor");
        let logo = rasterize_icon(IconId::Brand, 64).expect("logo");
        assert_ne!(cursor.pixels, logo.pixels);
        for (i, (a, b)) in cursor
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(logo.pixels.as_chunks::<4>().0)
            .enumerate()
        {
            if !(23..56).contains(&(i % 64)) || !(11..53).contains(&(i / 64)) {
                assert_eq!(a, b);
            }
        }
    }

    #[test]
    fn brand_window_icon_is_straight_rgba_with_transparent_corners() {
        let px = brand_icon_rgba(32);
        assert_eq!(px.len(), 32 * 32 * 4);
        assert_eq!(px[3], 0, "canto superior esquerdo transparente");
        // O bloco verde cobre a borda esquerda, no meio vertical.
        let row = 16 * 32 * 4;
        let opaque = (0..32).any(|x| px[row + x * 4 + 3] == 255 && px[row + x * 4 + 1] > 150);
        assert!(opaque);
    }
}
