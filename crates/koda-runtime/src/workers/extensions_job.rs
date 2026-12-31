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
    let user = default_extensions_dir();
    let mut items = items_from(&catalog, &user);
    let mut disabled = DeclarativeCatalog::default();
    let dir = user.join(".disabled");
    if !dir.is_symlink() {
        disabled.load_dir(&dir, ExtensionOrigin::UserGlobal);
        items.extend(items_from(&disabled, &user).into_iter().map(|mut item| {
            item.source = ExtensionSource::Disabled;
            item
        }));
    }
    items
}

pub(super) fn manage(manifest: &Path, remove: bool) -> CompactString {
    match move_package(&default_extensions_dir(), manifest, remove) {
        Ok(message) => message.into(),
        Err(err) => format!("Extension unchanged: {err}").into(),
    }
}

fn move_package(user: &Path, manifest: &Path, remove: bool) -> std::io::Result<&'static str> {
    use std::{fs, io};
    let invalid = || io::Error::other("Invalid extension location");
    let folder = manifest.parent().ok_or_else(invalid)?;
    let name = folder.file_name().ok_or_else(invalid)?;
    let disabled = user.join(".disabled");
    let inactive = folder.parent() == Some(&disabled);
    if (!inactive && folder.parent() != Some(user))
        || name.to_string_lossy().starts_with('.')
        || !manifest.ends_with("plugin.toml")
        || !manifest.is_file()
        || manifest.is_symlink()
        || folder.is_symlink()
        || disabled.is_symlink()
        || !folder.canonicalize()?.starts_with(user.canonicalize()?)
    {
        return Err(invalid());
    }
    let (target, notice) = if remove {
        (user.join(".removed"), "Extension uninstalled")
    } else if inactive {
        (user.to_path_buf(), "Extension enabled")
    } else {
        (disabled, "Extension disabled")
    };
    if target.is_symlink() {
        return Err(invalid());
    }
    fs::create_dir_all(&target)?;
    if !target.canonicalize()?.starts_with(user.canonicalize()?) {
        return Err(invalid());
    }
    let mut dest = target.join(name);
    if remove {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        dest = target.join(format!("{stamp}-{}", name.to_string_lossy()));
    }
    if dest.try_exists()? || dest.is_symlink() {
        return Err(io::Error::other("Destination already exists"));
    }
    fs::rename(folder, dest)?;
    Ok(notice)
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

    #[cfg(feature = "syntax")]
    #[test]
    fn activation_changes_real_discovery_and_removal_is_recoverable() {
        let user = std::env::temp_dir().join(format!("koda-catalog-{}", std::process::id()));
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extensions/toml");
        install_extension_folder(&source, &user).unwrap();
        let manifest = user.join("koda.toml/plugin.toml");
        let disabled = user.join(".disabled/koda.toml/plugin.toml");
        let loaded = || {
            let mut catalog = DeclarativeCatalog::default();
            catalog.load_dir(&user, ExtensionOrigin::UserGlobal);
            catalog
                .languages
                .iter()
                .any(|lang| lang.language_id == "toml")
        };
        assert!(loaded());
        move_package(&user, &manifest, false).unwrap();
        assert!(!loaded());
        install_extension_folder(&source, &user).unwrap();
        assert!(disabled.is_file() && !loaded());
        move_package(&user, &disabled, false).unwrap();
        assert!(loaded());
        assert!(move_package(&user, &source.join("plugin.toml"), true).is_err());
        move_package(&user, &manifest, true).unwrap();
        assert!(!loaded() && user.join(".removed").is_dir());
        let _ = std::fs::remove_dir_all(user);
    }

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
