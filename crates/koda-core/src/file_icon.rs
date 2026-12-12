//! Classificação headless e zero-alocação de ícones de arquivo/pasta ([`FileIconKind`]).
//!
//! O núcleo apenas *classifica* cada item (por nome/extensão) em um tipo semântico
//! `Copy` de 1 byte; a forma vetorial, a cor e a rasterização do ícone ficam
//! exclusivamente nos backends visuais (`koda-render` rasteriza fora do caminho
//! por frame e cacheia no atlas de glifos). O `koda-tui` pode ignorar o campo.

/// Tipo semântico de ícone exibido na árvore de arquivos, nas abas e na barra de status.
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileIconKind {
    /// Arquivo de extensão desconhecida (ícone genérico de documento).
    #[default]
    File,
    /// Pasta recolhida.
    Folder,
    /// Pasta expandida.
    FolderOpen,
    /// Código-fonte Rust (`.rs`).
    Rust,
    /// Configuração TOML (`.toml`).
    Toml,
    /// Documento Markdown (`.md`, `.markdown`, `.mdx`).
    Markdown,
    /// Dados JSON (`.json`, `.jsonc`, `.json5`).
    Json,
    /// TypeScript (`.ts`, `.tsx`, `.mts`, `.cts`).
    TypeScript,
    /// JavaScript (`.js`, `.jsx`, `.mjs`, `.cjs`).
    JavaScript,
    /// Python (`.py`, `.pyi`).
    Python,
    /// C / C++ (`.c`, `.h`, `.cpp`, `.hpp`, ...).
    CFamily,
    /// HTML (`.html`, `.htm`).
    Html,
    /// Folhas de estilo (`.css`, `.scss`, `.sass`, `.less`).
    Css,
    /// YAML e arquivos de configuração genéricos (`.yml`, `.yaml`, `.ini`, `.cfg`, `.conf`).
    Config,
    /// Scripts de shell (`.sh`, `.bash`, `.zsh`, `.fish`, `.ps1`, `Makefile`).
    Shell,
    /// Arquivos de lock (`Cargo.lock`, `*.lock`, `package-lock.json`).
    Lock,
    /// Metadados Git (`.gitignore`, `.gitattributes`, `.gitmodules`).
    Git,
    /// Licenças (`LICENSE*`, `COPYING*`).
    License,
    /// Imagens (`.png`, `.jpg`, `.svg`, `.gif`, `.webp`, `.ico`, `.bmp`).
    Image,
    /// Texto puro e logs (`.txt`, `.log`).
    Text,
    /// Sessão de terminal integrado (abas `PaneItem::Terminal`).
    Terminal,
    /// Página nativa de configurações (`PaneItem::Settings`).
    Settings,
}

impl FileIconKind {
    /// Ícone de pasta conforme o estado de expansão.
    #[inline]
    #[must_use]
    pub const fn for_dir(expanded: bool) -> Self {
        if expanded {
            Self::FolderOpen
        } else {
            Self::Folder
        }
    }

    /// Classifica um item da árvore (pasta ou arquivo) em `O(len(name))` sem alocar.
    #[inline]
    #[must_use]
    pub fn for_entry(name: &str, is_dir: bool, is_expanded: bool) -> Self {
        if is_dir {
            Self::for_dir(is_expanded)
        } else {
            Self::for_file_name(name)
        }
    }

    /// Classifica um nome de arquivo (sem diretórios) pelo nome exato e pela extensão,
    /// comparando ASCII sem diferenciar maiúsculas e sem alocações.
    #[must_use]
    pub fn for_file_name(name: &str) -> Self {
        let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if let Some(kind) = Self::special_name(name) {
            return kind;
        }
        let Some((stem, ext)) = name.rsplit_once('.') else {
            return Self::File;
        };
        if stem.is_empty() {
            // Dotfiles sem extensão real (`.env`, `.editorconfig`).
            return Self::Config;
        }
        Self::for_extension(ext)
    }

    fn special_name(name: &str) -> Option<Self> {
        const GIT: [&str; 4] = [".gitignore", ".gitattributes", ".gitmodules", ".gitkeep"];
        const LOCKS: [&str; 3] = ["package-lock.json", "pnpm-lock.yaml", "yarn.lock"];
        const SHELL: [&str; 3] = ["makefile", "justfile", "dockerfile"];
        if GIT.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return Some(Self::Git);
        }
        if LOCKS.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return Some(Self::Lock);
        }
        if SHELL.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return Some(Self::Shell);
        }
        let upper_prefix = |p: &str| {
            name.len() >= p.len()
                && name.is_char_boundary(p.len())
                && name[..p.len()].eq_ignore_ascii_case(p)
        };
        if upper_prefix("license") || upper_prefix("licence") || upper_prefix("copying") {
            return Some(Self::License);
        }
        None
    }

    fn for_extension(ext: &str) -> Self {
        const TABLE: &[(&[&str], FileIconKind)] = &[
            (&["rs"], FileIconKind::Rust),
            (&["toml"], FileIconKind::Toml),
            (&["md", "markdown", "mdx"], FileIconKind::Markdown),
            (&["json", "jsonc", "json5"], FileIconKind::Json),
            (&["ts", "tsx", "mts", "cts"], FileIconKind::TypeScript),
            (&["js", "jsx", "mjs", "cjs"], FileIconKind::JavaScript),
            (&["py", "pyi"], FileIconKind::Python),
            (
                &["c", "h", "cc", "cpp", "cxx", "hpp", "hh", "hxx"],
                FileIconKind::CFamily,
            ),
            (&["html", "htm"], FileIconKind::Html),
            (&["css", "scss", "sass", "less"], FileIconKind::Css),
            (
                &["yml", "yaml", "ini", "cfg", "conf", "env"],
                FileIconKind::Config,
            ),
            (
                &["sh", "bash", "zsh", "fish", "ps1", "bat", "cmd"],
                FileIconKind::Shell,
            ),
            (&["lock"], FileIconKind::Lock),
            (
                &["png", "jpg", "jpeg", "gif", "svg", "webp", "ico", "bmp"],
                FileIconKind::Image,
            ),
            (&["txt", "log"], FileIconKind::Text),
        ];
        for (exts, kind) in TABLE {
            if exts.iter().any(|e| e.eq_ignore_ascii_case(ext)) {
                return *kind;
            }
        }
        Self::File
    }

    /// Nome legível da linguagem associada ao tipo, usado como rótulo de
    /// linguagem da barra de status quando nenhuma gramática está ativa.
    /// Retorna `None` para tipos sem linguagem (texto, pastas, imagens, etc.).
    #[must_use]
    pub const fn language_label(self) -> Option<&'static str> {
        match self {
            Self::Rust => Some("Rust"),
            Self::Toml => Some("TOML"),
            Self::Markdown => Some("Markdown"),
            Self::Json => Some("JSON"),
            Self::TypeScript => Some("TypeScript"),
            Self::JavaScript => Some("JavaScript"),
            Self::Python => Some("Python"),
            Self::CFamily => Some("C/C++"),
            Self::Html => Some("HTML"),
            Self::Css => Some("CSS"),
            Self::Shell => Some("Shell"),
            Self::File
            | Self::Folder
            | Self::FolderOpen
            | Self::Config
            | Self::Lock
            | Self::Git
            | Self::License
            | Self::Image
            | Self::Text
            | Self::Terminal
            | Self::Settings => None,
        }
    }
}

const _: () = assert!(core::mem::size_of::<FileIconKind>() == 1);

#[cfg(test)]
mod tests {
    use super::FileIconKind as K;

    #[test]
    fn classifies_common_project_files_case_insensitively() {
        assert_eq!(K::for_file_name("main.rs"), K::Rust);
        assert_eq!(K::for_file_name("Cargo.toml"), K::Toml);
        assert_eq!(K::for_file_name("Cargo.lock"), K::Lock);
        assert_eq!(K::for_file_name("README.MD"), K::Markdown);
        assert_eq!(K::for_file_name("skills-lock.json"), K::Json);
        assert_eq!(K::for_file_name("index.tsx"), K::TypeScript);
        assert_eq!(K::for_file_name(".gitignore"), K::Git);
        assert_eq!(K::for_file_name("LICENSE"), K::License);
        assert_eq!(K::for_file_name("LICENSE-MIT"), K::License);
        assert_eq!(K::for_file_name("deny.toml"), K::Toml);
        assert_eq!(K::for_file_name("crates/koda-core/src/lib.rs"), K::Rust);
        assert_eq!(K::for_file_name("archive.xyz"), K::File);
        assert_eq!(K::for_file_name("Makefile"), K::Shell);
        assert_eq!(K::for_file_name("noext"), K::File);
        assert_eq!(K::for_file_name(".editorconfig"), K::Config);
    }

    #[test]
    fn directories_distinguish_open_and_closed_state() {
        assert_eq!(K::for_entry("src", true, false), K::Folder);
        assert_eq!(K::for_entry("src", true, true), K::FolderOpen);
        assert_eq!(K::for_entry("lib.rs", false, true), K::Rust);
    }

    #[test]
    fn language_label_names_known_types_only() {
        assert_eq!(K::for_file_name("main.rs").language_label(), Some("Rust"));
        assert_eq!(
            K::for_file_name("Cargo.toml").language_label(),
            Some("TOML")
        );
        assert_eq!(
            K::for_file_name("app.ts").language_label(),
            Some("TypeScript")
        );
        assert_eq!(K::for_file_name("server.log").language_label(), None);
        assert_eq!(K::for_file_name("noext").language_label(), None);
    }
}
