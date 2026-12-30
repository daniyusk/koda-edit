use std::sync::atomic::AtomicBool;

use sha2::{Digest, Sha256};

use super::*;

const FIRST: &[u8] = b"GGUF-synthetic-local-test-payload-one";
const SECOND: &[u8] = b"GGUF-synthetic-local-test-payload-two";

fn spec(data: &[u8]) -> Download {
    Download {
        name: "tiny-Q4_K_M.gguf".into(),
        url: "https://huggingface.co/test/example/resolve/main/tiny-Q4_K_M.gguf".into(),
        sha256: format!("{:x}", Sha256::digest(data)),
        bytes: data.len() as u64,
    }
}

fn isolated(name: &str, test: impl FnOnce(&mut Storage, &Path)) {
    let dir = std::env::temp_dir().join(format!("koda-models-{}-{name}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let shared = dir.join("shared");
    let root = dir.join("private");
    fs::create_dir(&shared).unwrap();
    fs::create_dir(&root).unwrap();
    let mut store = Storage {
        root,
        shared_roots: vec![shared.clone()],
        max_disk_bytes: 1024,
    };
    test(&mut store, &shared);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn external_hardlinks_count_once_and_reuse_needs_no_network_or_budget() {
    isolated("share", |store, shared| {
        let path = shared.join("shared.gguf");
        fs::write(&path, FIRST).unwrap();
        fs::hard_link(&path, shared.join("same.gguf")).unwrap();
        let inventory = store.scan().unwrap();
        assert_eq!(inventory.shared.len(), 1);
        assert_eq!(inventory.shared_bytes, FIRST.len() as u64);
        store.max_disk_bytes = 0;
        let cancel = AtomicBool::default();
        let file = store
            .download(&spec(FIRST), &cancel, |_| panic!("copy"))
            .unwrap();
        assert!(same_file::is_same_file(file.path, &path).unwrap());
        assert!(store.download(&spec(SECOND), &cancel, |_| {}).is_err());
        assert_eq!(store.cleanup().unwrap(), 0);
        assert_eq!(fs::read(path).unwrap(), FIRST);
        assert_eq!(store.scan().unwrap().managed_bytes, 0);
    });
}

#[test]
fn lru_respects_receipts_and_only_removes_owned_weights() {
    isolated("lru", |store, shared| {
        let cancel = AtomicBool::default();
        let old = store.install(&spec(FIRST), FIRST, &cancel, |_| {}).unwrap();
        let recent = store
            .install(&spec(SECOND), SECOND, &cancel, |_| {})
            .unwrap();
        let receipt = old.path.with_extension("json");
        File::options()
            .write(true)
            .open(&receipt)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(100))
            .unwrap();
        let other = store.root.join("user.gguf");
        fs::write(&other, FIRST).unwrap();
        fs::write(shared.join("external.gguf"), SECOND).unwrap();
        store.max_disk_bytes = recent.bytes;
        assert_eq!(store.trim().unwrap(), old.bytes);
        assert!(!old.path.exists());
        assert!(receipt.is_file());
        assert_eq!(store.trim().unwrap(), 0);
        assert_eq!(fs::read(&recent.path).unwrap(), SECOND);
        assert_eq!(store.cleanup().unwrap(), recent.bytes);
        assert_eq!(fs::read(other).unwrap(), FIRST);
        assert!(shared.join("external.gguf").is_file());
        assert!(recent.path.with_extension("json").is_file());
    });
}

#[test]
fn bad_hash_short_read_and_cancellation_leave_no_partial_file() {
    isolated("reject", |store, _| {
        let s = spec(FIRST);
        for (data, stop) in [(SECOND, false), (&FIRST[..8], false), (FIRST, true)] {
            assert!(
                store
                    .install(&s, data, &AtomicBool::new(stop), |_| {})
                    .is_err()
            );
            assert_eq!(fs::read_dir(&store.root).unwrap().count(), 0);
        }
        let orphan = store.root.join(format!("{}.gguf", s.sha256));
        fs::write(&orphan, FIRST).unwrap();
        assert!(store.scan().unwrap().partial);
        assert!(
            store
                .download(&s, &AtomicBool::default(), |_| {})
                .unwrap_err()
                .contains("Incomplete")
        );
        assert_eq!(store.cleanup().unwrap(), 0);
        assert!(orphan.exists());
    });
}

#[test]
fn storage_rename_backoff_matches_adr013() {
    assert_eq!(download::WIN_RENAME_RETRY_BACKOFF_MS, [10, 20, 30, 40]);
    assert!(download::is_retryable_win_rename_code(Some(5)));
    assert!(download::is_retryable_win_rename_code(Some(32)));
    assert!(!download::is_retryable_win_rename_code(Some(2)));
    assert!(!download::is_retryable_win_rename_code(None));
}
