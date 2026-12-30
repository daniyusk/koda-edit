//! Lists the installed extensions for the Extensions view and installs one from a folder.

use std::path::Path;

use compact_str::CompactString;
use koda_core::FileIconKind;
use koda_core::extensions_panel::{ExtensionItem, ExtensionSource};
use koda_core::i18n::{tr, tr_fill};
use koda_plugin::{
    DeclarativeCatalog, ExtensionOrigin, LoadedExtension, WorkspaceTrustState, WorkspaceTrustStore,
    command_on_path, default_extensions_dir,
};

use crate::cli_tools::install_extension_folder;

/// Copies `folder` to the user extensions and returns the message for the status bar.
pub(super) fn install(folder: &Path) -> CompactString {
    match install_extension_folder(folder, &default_extensions_dir()) {
        Ok(name) => tr_fill("Extension installed: {}", &[&name]).into(),
        Err(err) => tr_fill("Could not install the extension: {}", &[tr(&err)]).into(),
    }
}

/// Reads every layer of extensions visible from `workspace_root`.
pub(super) fn list(workspace_root: &Path) -> Vec<ExtensionItem> {
    let catalog = if workspace_root.as_os_str().is_empty() {
        DeclarativeCatalog::load_layered(None, WorkspaceTrustState::Restricted)
    } else {
        let eval = WorkspaceTrustStore::new().evaluate(workspace_root);
        DeclarativeCatalog::load_layered(Some(&eval.canonical_root), eval.state)
    };
    items_from(&catalog, &default_extensions_dir())
}

fn items_from(catalog: &DeclarativeCatalog, user_dir: &Path) -> Vec<ExtensionItem> {
    let source = |dir: &Path| {
        if dir.starts_with(user_dir) {
            ExtensionSource::User
        } else {
            ExtensionSource::BuiltIn
        }
    };
    let mut items: Vec<ExtensionItem> = catalog
        .extensions
        .iter()
        .map(|ext| describe(ext, catalog, source(&ext.root_dir)))
        .collect();
    for failed in &catalog.diagnostics {
        if catalog
            .extensions
            .iter()
            .any(|ext| ext.root_dir == failed.extension_dir)
        {
            continue;
        }
        let name = failed.extension_dir.file_name().unwrap_or_default();
        let name = CompactString::from(name.to_string_lossy());
        items.push(ExtensionItem {
            id: name.clone(),
            name,
            version: CompactString::default(),
            provides: CompactString::default(),
            missing: CompactString::default(),
            error: failed
                .diagnostics
                .first()
                .map(|d| d.message.clone())
                .unwrap_or_default(),
            icon: FileIconKind::File,
            source: source(&failed.extension_dir),
            manifest: failed.file_path.clone(),
        });
    }
    items
}

fn describe(
    ext: &LoadedExtension,
    catalog: &DeclarativeCatalog,
    global: ExtensionSource,
) -> ExtensionItem {
    let manifest = &ext.manifest;
    let mut provides = CompactString::default();
    let mut missing = CompactString::default();
    let append = |list: &mut CompactString, sep: &str, name: &str| {
        // One tool can be both the language server and the formatter.
        if list.split(sep).any(|known| known == name) {
            return;
        }
        if !list.is_empty() {
            list.push_str(sep);
        }
        list.push_str(name);
    };
    let tools = (manifest.lsp.iter().map(|l| (&l.id, &l.command)))
        .chain(manifest.formatters.iter().map(|f| (&f.id, &f.command)));
    for (id, command) in tools {
        append(&mut provides, " · ", id);
        if !command_on_path(command) {
            append(&mut missing, ", ", id);
        }
    }
    for theme in &manifest.themes {
        append(&mut provides, " · ", &theme.name);
    }
    for command in &manifest.commands {
        append(&mut provides, " · ", &command.title);
    }
    let icon = catalog
        .languages
        .iter()
        .filter(|pack| pack.plugin_id == manifest.plugin.id)
        .find_map(|pack| pack.extensions.first())
        .map_or(FileIconKind::File, |e| {
            FileIconKind::for_file_name(&format!("x.{e}"))
        });
    ExtensionItem {
        id: manifest.plugin.id.clone(),
        name: manifest.plugin.name.clone(),
        version: manifest.plugin.version.clone(),
        provides,
        missing,
        error: CompactString::default(),
        icon,
        source: if ext.origin == ExtensionOrigin::WorkspaceLocal {
            ExtensionSource::Workspace
        } else {
            global
        },
        manifest: ext.root_dir.join("plugin.toml"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_the_bundled_packs_and_the_broken_ones() {
        let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extensions");
        let mut catalog = DeclarativeCatalog::default();
        catalog.load_dir(&bundled, ExtensionOrigin::UserGlobal);
        let items = items_from(&catalog, Path::new("/none"));
        let rust = items.iter().find(|i| i.id == "koda.rust").expect("rust");
        assert_eq!(rust.provides, "rust-analyzer · rustfmt");
        assert_eq!(rust.icon, FileIconKind::Rust);
        assert_eq!(rust.source, ExtensionSource::BuiltIn);
        assert!(rust.manifest.is_file());

        let user = std::env::temp_dir().join(format!("koda-ext-{}", std::process::id()));
        let broken = user.join("broken");
        std::fs::create_dir_all(&broken).expect("mkdir");
        std::fs::write(broken.join("plugin.toml"), "[plugin]\nid = 3\n").expect("write");
        let mut catalog = DeclarativeCatalog::default();
        catalog.load_dir(&user, ExtensionOrigin::UserGlobal);
        let items = items_from(&catalog, &user);
        let _ = std::fs::remove_dir_all(&user);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "broken");
        assert_eq!(items[0].source, ExtensionSource::User);
        assert!(!items[0].error.is_empty());
    }
}
