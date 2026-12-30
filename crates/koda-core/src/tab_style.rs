//! User preferences for the look of editor tabs (`[tabs]` in `config.toml`).

/// How wide each tab is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum TabWidth {
    /// Follows the file name, within limits.
    #[default]
    Fit,
    /// Every tab has the same width.
    Fixed,
}

/// When the close button of a tab is visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum TabClose {
    /// On the active tab and on the tab under the pointer.
    #[default]
    Hover,
    /// On every tab.
    Always,
    /// Never. Tabs still close with the middle button or the keyboard.
    Hidden,
}

/// Line that marks the active tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum TabHighlight {
    /// Along the top edge.
    #[default]
    Top,
    /// Along the bottom edge.
    Bottom,
    /// No line. The background still marks the active tab.
    None,
}

/// Look of the tab bar. The terminal frontend keeps its own fixed layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TabStyle {
    /// Width rule.
    pub width: TabWidth,
    /// Close button visibility.
    pub close: TabClose,
    /// Marker of the active tab.
    pub highlight: TabHighlight,
    /// Show the file type icon.
    pub icons: bool,
    /// Lower tab bar.
    pub compact: bool,
}

impl Default for TabStyle {
    fn default() -> Self {
        Self::new()
    }
}

impl TabStyle {
    /// Default look.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            width: TabWidth::Fit,
            close: TabClose::Hover,
            highlight: TabHighlight::Top,
            icons: true,
            compact: false,
        }
    }
}

macro_rules! config_names {
    ($ty:ident { $($variant:ident = $name:literal),+ $(,)? }) => {
        impl $ty {
            /// Name used in `config.toml`.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name),+ }
            }
            /// Parse the name used in `config.toml`.
            #[must_use]
            pub fn from_config_str(s: &str) -> Option<Self> {
                match s { $($name => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

config_names!(TabWidth { Fit = "fit", Fixed = "fixed" });
config_names!(TabClose { Hover = "hover", Always = "always", Hidden = "hidden" });
config_names!(TabHighlight { Top = "top", Bottom = "bottom", None = "none" });
