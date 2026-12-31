//! Installing an extension from a local folder.
#![cfg(feature = "syntax")]

use std::fs;
use std::path::{Path, PathBuf};

use koda_runtime::cli_tools::install_extension_folder;

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn installs_replaces_and_refuses_without_leaving_files_behind() {
    let base = std::env::temp_dir().join(format!("koda-install-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (source, dest) = (base.join("download"), base.join("extensions"));
    let bundled = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extensions/toml");
    copy(&bundled, &source);
    fs::create_dir_all(source.join(".git")).unwrap();
    fs::write(source.join(".git/config"), "x").unwrap();

    let name = install_extension_folder(&source, &dest).expect("first install");
    assert!(!name.is_empty());
    let installed = dest.join("koda.toml");
    assert!(installed.join("plugin.toml").is_file());
    assert!(!installed.join(".git").exists());

    fs::write(installed.join("old.txt"), "x").unwrap();
    install_extension_folder(&source, &dest).expect("replace");
    assert!(!installed.join("old.txt").exists());

    let manifest = fs::read_to_string(source.join("plugin.toml")).unwrap();
    fs::write(
        source.join("plugin.toml"),
        manifest.replace("[plugin]", "[plugin]\nmin_koda_version = \"99.0.0\""),
    )
    .unwrap();
    assert!(
        install_extension_folder(&source, &dest)
            .unwrap_err()
            .contains("Requires Koda")
    );
    fs::write(source.join("plugin.toml"), "[plugin]\nid = 3\n").unwrap();
    assert!(install_extension_folder(&source, &dest).is_err());
    assert!(install_extension_folder(&base, &dest).is_err());
    assert!(installed.join("plugin.toml").is_file(), "old version stays");
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 1, "no staging left");
    let _ = fs::remove_dir_all(&base);
}
