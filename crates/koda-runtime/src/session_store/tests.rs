//! Testes unitários do codec `KODASESS v1`, sidecar `.lock`, `recent_workspaces.toml` e `--no-session`.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;

use super::codec::TLV_TABS;
use super::*;

struct TempStateDir {
    root: PathBuf,
}

impl TempStateDir {
    fn new(tag: &str) -> Self {
        let mut root = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        root.push(format!("koda_session_test_{tag}_{pid}_{nanos}"));
        fs::create_dir_all(&root).expect("create temp dir");
        Self { root }
    }

    fn path(&self) -> &std::path::Path {
        &self.root
    }
}

impl Drop for TempStateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sample_session() -> SessionRecord {
    SessionRecord {
        flags: 0x0001,
        layout: Some(SessionLayout {
            sidebar_present: true,
            sidebar_visible: true,
            sidebar_width_px: 264.5,
            bottom_dock_present: true,
            bottom_dock_visible: false,
            bottom_dock_height_px: 190.0,
            focused_pane_id: 2,
            bsp: SessionBspNode::Split {
                axis: SessionSplitAxis::Horizontal,
                ratio: 0.625,
                first: Box::new(SessionBspNode::Leaf {
                    pane_id: 1,
                    tab_scroll_x: 12.0,
                }),
                second: Box::new(SessionBspNode::Split {
                    axis: SessionSplitAxis::Vertical,
                    ratio: 0.4,
                    first: Box::new(SessionBspNode::Leaf {
                        pane_id: 2,
                        tab_scroll_x: 0.0,
                    }),
                    second: Box::new(SessionBspNode::Leaf {
                        pane_id: 3,
                        tab_scroll_x: 44.0,
                    }),
                }),
            },
        }),
        tabs: vec![
            SessionTab {
                pane_id: 1,
                flags: TAB_FLAG_ACTIVE | TAB_FLAG_PINNED,
                path_utf8: Some("src/main.rs".to_owned()),
                wal_uuid: None,
                anchor_row: 120,
                subpixel_offset_px: 4.5,
                scroll_x: 16.0,
                primary_selection_idx: 1,
                selections: vec![
                    SessionSelectionRange {
                        anchor: 10,
                        head: 10,
                    },
                    SessionSelectionRange {
                        anchor: 42,
                        head: 58,
                    },
                ],
                folds: vec![SessionFold {
                    start: 100,
                    end: 250,
                    placeholder: " … ".to_owned(),
                }],
            },
            SessionTab {
                pane_id: 2,
                flags: TAB_FLAG_ACTIVE,
                path_utf8: None,
                wal_uuid: Some([7u8; 16]),
                anchor_row: 0,
                subpixel_offset_px: 0.0,
                scroll_x: 0.0,
                primary_selection_idx: 0,
                selections: vec![SessionSelectionRange { anchor: 0, head: 0 }],
                folds: Vec::new(),
            },
        ],
        find_history: Some(SessionFindHistory {
            search_terms: vec!["SessionStore".to_owned(), "fn decode".to_owned()],
            replace_terms: vec!["Store".to_owned(), String::new()],
        }),
    }
}

#[test]
fn kodasess_v1_roundtrip_and_48_byte_header() {
    let record = sample_session();
    let encoded = encode_session(
        &record,
        SessionWriteOptions {
            persist_search_history: true,
        },
    )
    .expect("encode session");

    assert_eq!(&encoded[0..8], &KODASESS_MAGIC);
    assert_eq!(u16::from_le_bytes([encoded[8], encoded[9]]), 1);
    assert_eq!(u16::from_le_bytes([encoded[10], encoded[11]]), 0x0001);
    let payload_len =
        u32::from_le_bytes([encoded[12], encoded[13], encoded[14], encoded[15]]) as usize;
    assert_eq!(encoded.len(), KODASESS_HEADER_BYTES + payload_len);

    let decoded = decode_session(&encoded).expect("decode session");
    assert_eq!(decoded, record);
}

#[test]
fn blake3_detects_bitflip_and_truncation_before_decoding() {
    let record = sample_session();
    let encoded = encode_session(
        &record,
        SessionWriteOptions {
            persist_search_history: true,
        },
    )
    .expect("encode");

    // 1. Flip de bit no payload.
    let mut corrupt_payload = encoded.clone();
    let last = corrupt_payload.len() - 1;
    corrupt_payload[last] ^= 0x01;
    assert_eq!(
        decode_session(&corrupt_payload),
        Err(SessionCodecError::ChecksumMismatch)
    );

    // 2. Flip de bit nos flags do cabeçalho.
    let mut corrupt_flags = encoded.clone();
    corrupt_flags[10] ^= 0x80;
    assert_eq!(
        decode_session(&corrupt_flags),
        Err(SessionCodecError::ChecksumMismatch)
    );

    // 3. Flip de bit no próprio hash BLAKE3.
    let mut corrupt_hash = encoded.clone();
    corrupt_hash[20] ^= 0x40;
    assert_eq!(
        decode_session(&corrupt_hash),
        Err(SessionCodecError::ChecksumMismatch)
    );

    // 4. Truncamento do arquivo detectado antes de decodificar TLVs.
    let truncated = &encoded[..encoded.len() - 3];
    assert!(matches!(
        decode_session(truncated),
        Err(SessionCodecError::LengthMismatch { .. })
    ));
    assert_eq!(
        decode_session(&encoded[..12]),
        Err(SessionCodecError::TooShort)
    );
}

#[test]
fn unknown_future_tlv_tags_are_skipped_without_failing() {
    let mut record = sample_session();
    record.find_history = None;
    let base = encode_session(&record, SessionWriteOptions::default()).expect("encode base");
    let base_payload = &base[KODASESS_HEADER_BYTES..];

    // Injeta TLV desconhecida 0x7F01 no início e 0x7F02 no meio/fim, recalculando o cabeçalho BLAKE3.
    let mut payload = Vec::new();
    payload.extend_from_slice(&0x7F01u16.to_le_bytes());
    payload.extend_from_slice(&5u32.to_le_bytes());
    payload.extend_from_slice(b"hello");
    payload.extend_from_slice(base_payload);
    payload.extend_from_slice(&0x7F02u16.to_le_bytes());
    payload.extend_from_slice(&3u32.to_le_bytes());
    payload.extend_from_slice(&[1, 2, 3]);

    let mut packet = Vec::with_capacity(KODASESS_HEADER_BYTES + payload.len());
    packet.extend_from_slice(&KODASESS_MAGIC);
    packet.extend_from_slice(&KODASESS_VERSION.to_le_bytes());
    packet.extend_from_slice(&record.flags.to_le_bytes());
    packet.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    let mut hasher = blake3::Hasher::new();
    hasher.update(&packet[..16]);
    hasher.update(&payload);
    packet.extend_from_slice(hasher.finalize().as_bytes());
    packet.extend_from_slice(&payload);

    let decoded = decode_session(&packet).expect("unknown TLV tags skipped");
    assert_eq!(decoded, record);
}

#[test]
fn find_history_respects_privacy_flag_line_and_count_limits() {
    let mut record = sample_session();
    let too_many_searches: Vec<String> = (0..45).map(|i| format!("term_{i}")).collect();
    let mut searches = vec![
        "multi\nline".to_owned(),
        "x".repeat(257),
        "cr\rterm".to_owned(),
    ];
    searches.extend(too_many_searches);
    let replaces: Vec<String> = (0..25).map(|i| format!("rep_{i}")).collect();

    record.find_history = Some(SessionFindHistory {
        search_terms: searches,
        replace_terms: replaces,
    });

    // Quando persist_search_history == false, TLV 0x0003 é totalmente omitido.
    let private_bytes = encode_session(
        &record,
        SessionWriteOptions {
            persist_search_history: false,
        },
    )
    .expect("encode private");
    let decoded_private = decode_session(&private_bytes).expect("decode private");
    assert_eq!(decoded_private.find_history, None);

    // Quando true, impõe caps 32/16, linha única e <= 256 B.
    let with_hist_bytes = encode_session(
        &record,
        SessionWriteOptions {
            persist_search_history: true,
        },
    )
    .expect("encode with hist");
    let decoded = decode_session(&with_hist_bytes).expect("decode with hist");
    let hist = decoded.find_history.expect("find history present");
    assert_eq!(hist.search_terms.len(), MAX_FIND_HISTORY_TERMS);
    assert_eq!(hist.replace_terms.len(), MAX_REPLACE_HISTORY_TERMS);
    assert!(
        hist.search_terms
            .iter()
            .all(|t| t.len() <= MAX_HISTORY_TERM_BYTES && !t.contains(['\n', '\r']))
    );
    assert_eq!(hist.search_terms[0], "term_0");
}

#[test]
fn unknown_tlv_after_tabs_keeps_tabs_intact() {
    // Verifica que tag 0x0002 não depende de ser o último bloco no stream TLV.
    let mut record = sample_session();
    record.layout = None;
    let bytes = encode_session(
        &record,
        SessionWriteOptions {
            persist_search_history: true,
        },
    )
    .expect("encode");
    let tag_first = u16::from_le_bytes([bytes[48], bytes[49]]);
    assert_eq!(tag_first, TLV_TABS);
    let decoded = decode_session(&bytes).expect("decode");
    assert_eq!(decoded.tabs.len(), 2);
}

#[test]
fn two_instance_sidecar_lock_contention_prevents_secondary_overwrite() {
    let dir = TempStateDir::new("lock_contention");
    let state_root = dir.path().join("state");
    let ws_dir = dir.path().join("project_alpha");
    fs::create_dir_all(&ws_dir).expect("create workspace");

    let store1 = SessionStore::with_state_root(&state_root, true);
    let open1 = store1
        .open_workspace_session(&ws_dir)
        .expect("primary opens");
    assert!(open1.session_writer, "first instance must own write lock");
    assert!(open1.lock_guard.is_some());

    // Grava sessão enquanto o sidecar `.lock` está retido por `open1`.
    // Deve suceder inclusive no Windows pois nunca travamos `.ksess`, apenas `.lock`.
    let primary_rec = sample_session();
    assert!(
        store1
            .save_workspace_session(
                &ws_dir,
                &primary_rec,
                SessionWriteOptions {
                    persist_search_history: false,
                },
                open1.session_writer,
            )
            .expect("save primary")
    );

    // Segunda instância abrindo o mesmo workspace recebe `session_writer = false` sem bloquear,
    // mas lê normalmente o `.ksess` salvo pela instância primária.
    let store2 = SessionStore::with_state_root(&state_root, true);
    let open2 = store2
        .open_workspace_session(&ws_dir)
        .expect("secondary opens");
    assert!(!open2.session_writer);
    assert!(open2.lock_guard.is_none());
    let loaded_by_2 = open2.record.expect("secondary reads primary session");
    assert_eq!(loaded_by_2.tabs.len(), 2);

    // Tentativa da janela secundária sobrescrever é ignorada.
    let mut secondary_rec = sample_session();
    secondary_rec.tabs.clear();
    assert!(
        !store2
            .save_workspace_session(
                &ws_dir,
                &secondary_rec,
                SessionWriteOptions::default(),
                open2.session_writer,
            )
            .expect("secondary save returns false")
    );

    // Libera lock primário e garante que a sessão gravada pela primária continua intacta.
    drop(open1);
    let open3 = store2
        .open_workspace_session(&ws_dir)
        .expect("third instance re-acquires after drop");
    assert!(open3.session_writer);
    assert_eq!(open3.record.expect("session intact").tabs.len(), 2);
}

#[test]
fn recent_workspaces_atomic_update_cap_and_background_prune() {
    let dir = TempStateDir::new("recent");
    let state_root = dir.path().join("state");
    let store = SessionStore::with_state_root(&state_root, true);

    let mut created_dirs = Vec::new();
    for i in 0..24 {
        let p = dir.path().join(format!("ws_{i:02}"));
        fs::create_dir_all(&p).expect("mkdir");
        created_dirs.push(p);
    }

    // Registra 24 diretórios com teto padrão 20 -> deve manter no máximo 20.
    for p in &created_dirs {
        store
            .record_recent_workspace(p, DEFAULT_MAX_RECENT_WORKSPACES)
            .expect("record recent");
    }
    let loaded = store
        .load_recent_workspaces(DEFAULT_MAX_RECENT_WORKSPACES)
        .expect("load recent");
    assert_eq!(loaded.len(), 20);
    assert_eq!(
        normalize_workspace_key(&loaded[0].path),
        normalize_workspace_key(&created_dirs[23])
    );

    // Remove fisicamente alguns diretórios e valida poda em background.
    fs::remove_dir_all(&created_dirs[23]).expect("remove dir 23");
    fs::remove_dir_all(&created_dirs[15]).expect("remove dir 15");
    let pruned = store
        .prune_recent_workspaces(DEFAULT_MAX_RECENT_WORKSPACES)
        .expect("prune recent");
    assert_eq!(pruned.len(), 18);
    assert_ne!(
        normalize_workspace_key(&pruned[0].path),
        normalize_workspace_key(&created_dirs[23])
    );
}

#[test]
fn recent_workspaces_concurrent_writers_remain_valid_toml() {
    let dir = TempStateDir::new("recent_concurrent");
    let state_root = Arc::new(dir.path().join("state"));
    let mut dirs = Vec::new();
    for i in 0..8 {
        let p = dir.path().join(format!("proj_{i}"));
        fs::create_dir_all(&p).expect("mkdir");
        dirs.push(p);
    }

    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for tid in 0..4 {
        let root = Arc::clone(&state_root);
        let b = Arc::clone(&barrier);
        let p_a = dirs[tid * 2].clone();
        let p_b = dirs[tid * 2 + 1].clone();
        handles.push(thread::spawn(move || {
            let store = SessionStore::with_state_root(root.as_path(), true);
            b.wait();
            store.record_recent_workspace(&p_a, 20).expect("write a");
            store.record_recent_workspace(&p_b, 20).expect("write b");
        }));
    }
    for h in handles {
        h.join().expect("join thread");
    }

    let store = SessionStore::with_state_root(state_root.as_path(), true);
    let final_list = store.load_recent_workspaces(20).expect("valid final TOML");
    assert_eq!(final_list.len(), 8);
}

#[test]
fn ephemeral_mode_never_reads_or_creates_any_state_files() {
    let dir = TempStateDir::new("ephemeral");
    let state_root = dir.path().join("state_ephemeral");
    let ws_dir = dir.path().join("repo");
    fs::create_dir_all(&ws_dir).expect("mkdir repo");

    // Pré-popula com store ativo para comprovar que o store efêmero não lê nem modifica.
    let writer_store = SessionStore::with_state_root(&state_root, true);
    let open = writer_store.open_workspace_session(&ws_dir).expect("open");
    assert!(
        writer_store
            .save_workspace_session(
                &ws_dir,
                &sample_session(),
                SessionWriteOptions::default(),
                open.session_writer,
            )
            .expect("save")
    );
    writer_store
        .record_recent_workspace(&ws_dir, 20)
        .expect("record");
    drop(open);

    // Novo diretório completamente limpo para confirmar zero criação de arquivos.
    let clean_state_root = dir.path().join("never_created_state");
    let eph = SessionStore::with_state_root(&clean_state_root, false);
    let res = eph.open_workspace_session(&ws_dir).expect("ephemeral open");
    assert!(!res.session_writer);
    assert!(res.lock_guard.is_none());
    assert!(res.record.is_none());
    assert!(
        !eph.save_workspace_session(
            &ws_dir,
            &sample_session(),
            SessionWriteOptions {
                persist_search_history: true,
            },
            true,
        )
        .expect("ephemeral save returns false")
    );
    assert!(
        eph.record_recent_workspace(&ws_dir, 20)
            .expect("ephemeral recent")
            .is_empty()
    );
    assert!(
        eph.load_recent_workspaces(20)
            .expect("ephemeral load recent")
            .is_empty()
    );
    assert!(
        !clean_state_root.exists(),
        "ephemeral mode must never create state directories"
    );

    // Mesmo apontando para diretório já existente, `--no-session` retorna vazio.
    let eph_existing = SessionStore::with_state_root(&state_root, false);
    assert!(
        eph_existing
            .open_workspace_session(&ws_dir)
            .expect("ephemeral open existing")
            .record
            .is_none()
    );
    assert!(
        eph_existing
            .load_recent_workspaces(20)
            .expect("ephemeral load existing")
            .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn unix_permissions_enforce_0700_dirs_and_0600_files() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempStateDir::new("unix_perms");
    let state_root = dir.path().join("state_perm");
    let ws_dir = dir.path().join("proj");
    fs::create_dir_all(&ws_dir).expect("mkdir");

    let store = SessionStore::with_state_root(&state_root, true);
    let open = store.open_workspace_session(&ws_dir).expect("open");
    store
        .save_workspace_session(
            &ws_dir,
            &sample_session(),
            SessionWriteOptions::default(),
            open.session_writer,
        )
        .expect("save");
    store.record_recent_workspace(&ws_dir, 20).expect("recent");

    let (_, ksess_path, lock_path) = store.session_file_paths(&ws_dir);
    assert_eq!(
        fs::metadata(&state_root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(store.sessions_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&ksess_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(store.recent_workspaces_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(store.recent_lock_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}
