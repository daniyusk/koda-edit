//! Worker OS dedicado (`koda-ws-edit-worker`) para o protocolo transacional em 2 estágios
//! de [`koda_core::LspWorkspaceEdit`] sobre arquivos fechados em disco e operações estruturais
//! (`CreateFile`, `RenameFile`, `DeleteFile`).
//!
//! # Protocolo Transacional em 2 Estágios
//! - **Estágio 1 (`Prepare`):** lê cada arquivo fechado alvo, resolve intervalos LSP
//!   (`Utf8` ou `Utf16`), valida ausência de sobreposições, aplica substituições ordenadas
//!   **do fim para o início** em um arquivo temporário irmão no mesmo diretório (com `flush`
//!   e `sync_all`) e valida pré-condições das operações estruturais. Em qualquer erro, limpa
//!   imediatamente todos os temporários sem tocar nenhum arquivo original.
//! - **Estágio 2 (`Commit`):** executado somente após `koda-core` revalidar e comitar os
//!   `ChangeSet`s nos buffers abertos. Promove atomicamente cada temporário irmão via `rename`
//!   (registrando em `self_saves` para suprimir eco no watcher) e aplica `CreateFile`,
//!   `RenameFile` e `DeleteFile`.
//! - **`Abort` / `Drop`:** remove de forma segura quaisquer temporários preparados pendentes.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender};
use koda_core::{
    LspPositionEncoding, LspResourceOp, LspTextDocumentEdit, WorkspaceReplaceRequest,
    lsp_range_to_byte_range,
};
use koda_text::TextBuffer;

use crate::CoalescedWaker;
use crate::workers::{SelfSaveMap, WorkerEvent, record_self_save};

use super::workspace_replace::execute_workspace_replace;

/// Comandos submetidos à thread `koda-ws-edit-worker`.
#[derive(Debug)]
pub(super) enum WorkspaceEditJob {
    /// Estágio 1: prepara temporários irmãos para arquivos fechados e valida ops estruturais.
    Prepare {
        tx_id: u64,
        encoding: LspPositionEncoding,
        closed_edits: Vec<LspTextDocumentEdit>,
        resource_ops: Vec<LspResourceOp>,
    },
    /// Estágio 2: promove atomicamente temporários irmãos e executa ops estruturais.
    Commit { tx_id: u64 },
    /// Descarta temporários preparados de `tx_id` sem tocar arquivos originais.
    Abort { tx_id: u64 },
    /// Executa transação completa de `Replace All in Workspace` (buffers vivos + disco).
    ApplyWorkspaceReplace(Box<WorkspaceReplaceRequest>),
    /// Encerra a thread limpando quaisquer transações pendentes.
    Shutdown,
}

#[derive(Debug)]
struct StagedTransaction {
    /// Pares `(temp_path, target_path)` prontos para `rename` atômico.
    staged_files: Vec<(PathBuf, PathBuf)>,
    /// Operações estruturais validadas.
    resource_ops: Vec<LspResourceOp>,
}

impl StagedTransaction {
    fn cleanup_temps(&mut self) {
        for (tmp, _) in self.staged_files.drain(..) {
            let _ = fs::remove_file(tmp);
        }
    }
}

impl Drop for StagedTransaction {
    fn drop(&mut self) {
        self.cleanup_temps();
    }
}

/// Loop principal da thread `koda-ws-edit-worker`.
pub(super) fn run_workspace_edit_worker(
    rx: Receiver<WorkspaceEditJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    self_saves: SelfSaveMap,
) {
    let mut staged: HashMap<u64, StagedTransaction> = HashMap::new();

    while let Ok(job) = rx.recv() {
        match job {
            WorkspaceEditJob::Prepare {
                tx_id,
                encoding,
                closed_edits,
                resource_ops,
            } => {
                let res = prepare_transaction(tx_id, encoding, &closed_edits, &resource_ops);
                match res {
                    Ok(tx) => {
                        staged.insert(tx_id, tx);
                        let _ = event_tx.send(WorkerEvent::WorkspaceEditPrepared {
                            tx_id,
                            result: Ok(()),
                        });
                    }
                    Err(msg) => {
                        let _ = event_tx.send(WorkerEvent::WorkspaceEditPrepared {
                            tx_id,
                            result: Err(CompactString::new(msg)),
                        });
                    }
                }
                wake.wake();
            }
            WorkspaceEditJob::Commit { tx_id } => {
                let result = match staged.remove(&tx_id) {
                    Some(mut tx) => commit_transaction(&mut tx, &self_saves),
                    None => Err(format!("unknown prepared transaction {tx_id}")),
                };
                let _ = event_tx.send(WorkerEvent::WorkspaceEditCommitted {
                    tx_id,
                    result: result.map_err(CompactString::new),
                });
                wake.wake();
            }
            WorkspaceEditJob::Abort { tx_id } => {
                if let Some(mut tx) = staged.remove(&tx_id) {
                    tx.cleanup_temps();
                }
            }
            WorkspaceEditJob::ApplyWorkspaceReplace(req) => {
                let report = execute_workspace_replace(*req, &self_saves);
                let _ = event_tx.send(WorkerEvent::WorkspaceReplaceFinished(report));
                wake.wake();
            }
            WorkspaceEditJob::Shutdown => {
                for (_, mut tx) in staged.drain() {
                    tx.cleanup_temps();
                }
                break;
            }
        }
    }
}

fn prepare_transaction(
    tx_id: u64,
    encoding: LspPositionEncoding,
    closed_edits: &[LspTextDocumentEdit],
    resource_ops: &[LspResourceOp],
) -> Result<StagedTransaction, String> {
    let mut tx = StagedTransaction {
        staged_files: Vec::with_capacity(closed_edits.len()),
        resource_ops: resource_ops.to_vec(),
    };

    // 1. Valida pré-condições de operações estruturais antes de gravar temporários.
    for op in resource_ops {
        match op {
            LspResourceOp::CreateFile {
                path,
                overwrite,
                ignore_if_exists,
            } => {
                if path.exists() && !overwrite && !ignore_if_exists {
                    return Err(format!(
                        "CreateFile target already exists: {}",
                        path.display()
                    ));
                }
            }
            LspResourceOp::RenameFile {
                old_path,
                new_path,
                overwrite,
                ignore_if_exists,
            } => {
                if !old_path.exists() {
                    return Err(format!(
                        "RenameFile source not found: {}",
                        old_path.display()
                    ));
                }
                if new_path.exists() && !overwrite && !ignore_if_exists {
                    return Err(format!(
                        "RenameFile destination already exists: {}",
                        new_path.display()
                    ));
                }
            }
            LspResourceOp::DeleteFile {
                path,
                ignore_if_not_exists,
                ..
            } => {
                if !path.exists() && !ignore_if_not_exists {
                    return Err(format!("DeleteFile target not found: {}", path.display()));
                }
            }
        }
    }

    // 2. Para cada arquivo fechado, aplica edições do fim para o início em arquivo temporário irmão.
    let pid = std::process::id();
    for (idx, doc_edit) in closed_edits.iter().enumerate() {
        let original = fs::read_to_string(&doc_edit.path).map_err(|err| {
            tx.cleanup_temps();
            format!("failed to read {}: {err}", doc_edit.path.display())
        })?;
        let patched =
            apply_edits_end_to_start(&original, &doc_edit.edits, encoding).map_err(|e| {
                tx.cleanup_temps();
                format!("{}: {e}", doc_edit.path.display())
            })?;

        let tmp_path = sibling_temp_path(&doc_edit.path, pid, tx_id, idx);
        let write_res = (|| -> std::io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(patched.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            tx.cleanup_temps();
            return Err(format!(
                "failed to stage temp file {}: {err}",
                tmp_path.display()
            ));
        }

        tx.staged_files.push((tmp_path, doc_edit.path.clone()));
    }

    Ok(tx)
}

fn commit_transaction(
    tx: &mut StagedTransaction,
    self_saves: &SelfSaveMap,
) -> Result<usize, String> {
    let mut applied = 0usize;

    let files = core::mem::take(&mut tx.staged_files);
    for (tmp_path, target_path) in files {
        record_self_save(self_saves, &target_path);
        fs::rename(&tmp_path, &target_path).map_err(|err| {
            let _ = fs::remove_file(&tmp_path);
            format!(
                "atomic rename {} -> {} failed: {err}",
                tmp_path.display(),
                target_path.display()
            )
        })?;
        record_self_save(self_saves, &target_path);
        applied += 1;
    }

    for op in &tx.resource_ops {
        match op {
            LspResourceOp::CreateFile {
                path,
                overwrite,
                ignore_if_exists,
            } => {
                if path.exists() {
                    if *ignore_if_exists && !*overwrite {
                        continue;
                    }
                    if !*overwrite {
                        return Err(format!("CreateFile target exists: {}", path.display()));
                    }
                }
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("create_dir_all {}: {err}", parent.display()))?;
                }
                record_self_save(self_saves, path);
                File::create(path)
                    .map_err(|err| format!("CreateFile {}: {err}", path.display()))?;
                record_self_save(self_saves, path);
                applied += 1;
            }
            LspResourceOp::RenameFile {
                old_path,
                new_path,
                overwrite,
                ignore_if_exists,
            } => {
                if new_path.exists() {
                    if *ignore_if_exists && !*overwrite {
                        continue;
                    }
                    if !*overwrite {
                        return Err(format!("RenameFile target exists: {}", new_path.display()));
                    }
                }
                if let Some(parent) = new_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("create_dir_all {}: {err}", parent.display()))?;
                }
                record_self_save(self_saves, old_path);
                record_self_save(self_saves, new_path);
                fs::rename(old_path, new_path).map_err(|err| {
                    format!(
                        "RenameFile {} -> {}: {err}",
                        old_path.display(),
                        new_path.display()
                    )
                })?;
                record_self_save(self_saves, new_path);
                applied += 1;
            }
            LspResourceOp::DeleteFile {
                path,
                recursive,
                ignore_if_not_exists,
            } => {
                if !path.exists() {
                    if *ignore_if_not_exists {
                        continue;
                    }
                    return Err(format!("DeleteFile target missing: {}", path.display()));
                }
                record_self_save(self_saves, path);
                if path.is_dir() {
                    if *recursive {
                        fs::remove_dir_all(path)
                            .map_err(|err| format!("DeleteFile dir {}: {err}", path.display()))?;
                    } else {
                        fs::remove_dir(path)
                            .map_err(|err| format!("DeleteFile dir {}: {err}", path.display()))?;
                    }
                } else {
                    fs::remove_file(path)
                        .map_err(|err| format!("DeleteFile {}: {err}", path.display()))?;
                }
                applied += 1;
            }
        }
    }

    Ok(applied)
}

/// Resolve todos os `LspRange` contra o conteúdo original usando `TextBuffer` (UTF-8 / UTF-16
/// idêntico ao `koda-core`), valida não-sobreposição e aplica as substituições ordenadas
/// **do fim para o início** (`start` decrescente).
fn apply_edits_end_to_start(
    original: &str,
    edits: &[koda_core::LspTextEdit],
    encoding: LspPositionEncoding,
) -> Result<String, String> {
    if edits.is_empty() {
        return Ok(original.to_owned());
    }
    let buf = TextBuffer::from_str(original);
    let mut resolved: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());
    for edit in edits {
        let range = lsp_range_to_byte_range(&buf, edit.range, encoding);
        if !original.is_char_boundary(range.start) || !original.is_char_boundary(range.end) {
            return Err("edit landed off UTF-8 boundary".to_owned());
        }
        resolved.push((range.start, range.end, edit.new_text.as_str()));
    }

    // Valida não-sobreposição em ordem crescente.
    resolved.sort_by_key(|&(start, end, _)| (start, end));
    for pair in resolved.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err("overlapping edits in closed file".to_owned());
        }
    }

    // Aplica estritamente do fim para o início preservando todos os offsets anteriores.
    let mut out = original.to_owned();
    for (start, end, new_text) in resolved.into_iter().rev() {
        out.replace_range(start..end, new_text);
    }
    Ok(out)
}

fn sibling_temp_path(target: &Path, pid: u32, tx_id: u64, idx: usize) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    parent.join(format!(".{name}.koda-wsedit-{pid}-{tx_id}-{idx}.tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::{LspPosition, LspRange, LspTextEdit};
    use std::sync::{Arc, Mutex};

    #[test]
    fn closed_file_two_stage_prepare_commit_rollback_and_resource_ops() {
        let dir = std::env::temp_dir().join(format!("koda_wsedit_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let file_a = dir.join("closed.rs");
        fs::write(
            &file_a,
            "let a = \"😀\";\nfn old_fn() {}\nfn call() { old_fn(); }\n",
        )
        .expect("write closed.rs");

        // 1. Prepare + Commit: renomeia `old_fn` -> `new_fn` em 2 locais (ordem fim -> início) + CreateFile.
        let created = dir.join("extra.rs");
        let edits = vec![LspTextDocumentEdit {
            path: file_a.clone(),
            expected_version: None,
            edits: vec![
                LspTextEdit {
                    range: LspRange::new(LspPosition::new(1, 3), LspPosition::new(1, 9)),
                    new_text: "new_fn".to_owned(),
                },
                LspTextEdit {
                    range: LspRange::new(LspPosition::new(2, 12), LspPosition::new(2, 18)),
                    new_text: "new_fn".to_owned(),
                },
            ],
        }];
        let ops = vec![LspResourceOp::CreateFile {
            path: created.clone(),
            overwrite: true,
            ignore_if_exists: false,
        }];

        let mut tx =
            prepare_transaction(1, LspPositionEncoding::Utf16, &edits, &ops).expect("prepare");
        // Antes do commit, o arquivo original NÃO mudou e `extra.rs` NÃO existe!
        assert!(
            fs::read_to_string(&file_a)
                .expect("read")
                .contains("old_fn")
        );
        assert!(!created.exists());

        let self_saves: SelfSaveMap = Arc::new(Mutex::new(HashMap::new()));
        let count = commit_transaction(&mut tx, &self_saves).expect("commit");
        assert_eq!(count, 2);
        assert_eq!(
            fs::read_to_string(&file_a).expect("read after"),
            "let a = \"😀\";\nfn new_fn() {}\nfn call() { new_fn(); }\n"
        );
        assert!(created.exists());

        // 2. RenameFile + DeleteFile
        let renamed = dir.join("renamed.rs");
        let mut tx2 = prepare_transaction(
            2,
            LspPositionEncoding::Utf16,
            &[],
            &[
                LspResourceOp::RenameFile {
                    old_path: created.clone(),
                    new_path: renamed.clone(),
                    overwrite: true,
                    ignore_if_exists: false,
                },
                LspResourceOp::DeleteFile {
                    path: file_a.clone(),
                    recursive: false,
                    ignore_if_not_exists: false,
                },
            ],
        )
        .expect("prepare tx2");
        commit_transaction(&mut tx2, &self_saves).expect("commit tx2");
        assert!(!created.exists());
        assert!(renamed.exists());
        assert!(!file_a.exists());

        // 3. Rollback em erro (arquivo inexistente na 2ª entrada) não deixa `.tmp` órfãos.
        let missing = dir.join("does_not_exist.rs");
        let err = prepare_transaction(
            3,
            LspPositionEncoding::Utf16,
            &[
                LspTextDocumentEdit {
                    path: renamed.clone(),
                    expected_version: None,
                    edits: vec![LspTextEdit {
                        range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 0)),
                        new_text: "// hdr\n".to_owned(),
                    }],
                },
                LspTextDocumentEdit {
                    path: missing,
                    expected_version: None,
                    edits: vec![],
                },
            ],
            &[],
        );
        assert!(err.is_err());
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("readdir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".koda-wsedit-"))
            .collect();
        assert!(leftovers.is_empty(), "rollback must delete all temp files");

        let _ = fs::remove_dir_all(&dir);
    }
}
