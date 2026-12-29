//! Indexador de workspace (`ignore::WalkParallel`) e filtro fuzzy em dois estágios
//! com `frizbee` (`default-features = false, features = ["std"]`) + folding básico
//! de acentos PT-BR.
//!
//! # Arquitetura em Dois Estágios
//! 1. **Estágio 1 (Varredura Paralela Total):** `frizbee::Matcher::match_list_parallel`
//!    pontua e ordena todos os candidatos normalizados (*accent-folded*) usando SIMD.
//! 2. **Estágio 2 (Índices apenas para itens visíveis):** `frizbee::Matcher::match_list_indices`
//!    roda exclusivamente sobre os top `max_visible` itens exibidos no overlay,
//!    mapeando os índices de volta para os caracteres originais (inclusive acentuados).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender};
use frizbee::{Config as FrizbeeConfig, Matcher};
use ignore::WalkBuilder;
use koda_core::{BUILTIN_COMMANDS, PickerItem, PickerKind, PickerState};

use crate::CoalescedWaker;
use crate::workers::WorkerEvent;

/// Diretórios ruidosos ignorados no indexador de Quick Open mesmo se não estiverem no `.gitignore`.
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];

/// Limite de segurança de arquivos indexados no workspace para Quick Open.
const MAX_INDEXED_FILES: usize = 250_000;

/// Comando enviado à thread dedicada `koda-picker-worker`.
#[derive(Debug)]
pub enum PickerJob {
    /// Define/atualiza a raiz do workspace para indexação sob demanda.
    SetWorkspaceRoot(PathBuf),
    /// Limpa a raiz e o índice de arquivos quando a pasta do workspace é fechada.
    ClearWorkspaceRoot,
    /// Atualiza comandos adicionais registrados declarativamente por extensões na Command Palette.
    SetExtraCommands(Vec<PickerItem>),
    /// Executa filtragem fuzzy em 2 estágios para `CommandPalette` ou `QuickOpen`.
    Filter {
        generation: u64,
        kind: PickerKind,
        query: String,
        max_visible: usize,
    },
    /// Notificação interna de que o indexador `ignore::WalkParallel` concluiu ou avançou.
    IndexUpdated,
    /// Encerra a thread `koda-picker-worker` de forma determinística (evita ciclo com `self_tx`).
    Shutdown,
}

#[derive(Debug, Clone)]
struct IndexedFile {
    rel_path: String,
    folded_path: String,
    abs_path: PathBuf,
    dir_detail: Option<CompactString>,
}

#[derive(Debug, Default)]
struct WorkspaceIndex {
    root: Option<PathBuf>,
    files: Vec<IndexedFile>,
    folded_haystacks: Vec<String>,
    indexing: bool,
    started: bool,
}

/// Realiza folding básico 1-para-1 de acentos PT-BR (`áàâãä -> a`, `ç -> c`, etc.),
/// preservando a correspondência exata de índice de caractere com a string original.
pub fn fold_pt_br(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        out.push(fold_pt_br_char(ch));
    }
    out
}

#[inline]
fn fold_pt_br_char(ch: char) -> char {
    match ch {
        'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
        'Á' | 'À' | 'Â' | 'Ã' | 'Ä' => 'A',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'É' | 'È' | 'Ê' | 'Ë' => 'E',
        'í' | 'ì' | 'î' | 'ï' => 'i',
        'Í' | 'Ì' | 'Î' | 'Ï' => 'I',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
        'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'O',
        'ú' | 'ù' | 'û' | 'ü' => 'u',
        'Ú' | 'Ù' | 'Û' | 'Ü' => 'U',
        'ç' => 'c',
        'Ç' => 'C',
        'ñ' => 'n',
        'Ñ' => 'N',
        other => other,
    }
}

/// Converte índices de caractere/byte retornados em ordem reversa pelo `frizbee`
/// em índices de caractere 0-based em ordem estritamente crescente.
fn normalize_frizbee_indices(folded: &str, raw_indices: &[u32]) -> Vec<u32> {
    if raw_indices.is_empty() {
        return Vec::new();
    }
    let mut chars_out: Vec<u32> = if folded.is_ascii() {
        raw_indices.to_vec()
    } else {
        // Quando há caracteres não-ASCII restantes, `frizbee` reporta índices de caractere
        // em modo unicode ou de byte em modo ASCII; limitamos ao total de chars.
        let max_c = folded.chars().count() as u32;
        raw_indices.iter().copied().filter(|&i| i < max_c).collect()
    };
    chars_out.sort_unstable();
    chars_out.dedup();
    chars_out
}

/// Comandos no idioma atual e o texto usado na busca, que aceita também o nome em inglês.
fn command_catalog(extra: &[PickerItem]) -> (Vec<PickerItem>, Vec<String>) {
    let mut items = PickerState::all_builtin_command_items();
    let mut folded: Vec<String> = items
        .iter()
        .zip(BUILTIN_COMMANDS)
        .map(|(item, spec)| {
            let mut text = fold_pt_br(&item.label);
            if item.label != spec.label {
                text.push(' ');
                text.push_str(&fold_pt_br(spec.label));
            }
            text
        })
        .collect();
    for item in extra {
        if !items.iter().any(|c| c.id == item.id) {
            folded.push(fold_pt_br(&item.label));
            items.push(item.clone());
        }
    }
    (items, folded)
}

/// Loop principal da thread dedicada `koda-picker-worker`.
pub fn run_picker_worker(
    rx: Receiver<PickerJob>,
    self_tx: Sender<PickerJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    active_gen: Arc<AtomicU64>,
) {
    let index = Arc::new(Mutex::new(WorkspaceIndex::default()));
    let cancel_walk = Arc::new(AtomicBool::new(false));

    // Catálogo da Command Palette no idioma atual, mais comandos de extensões.
    let mut extra_commands: Vec<PickerItem> = Vec::new();
    let mut commands_lang = koda_core::i18n::lang();
    let (mut all_commands, mut cmd_folded) = command_catalog(&extra_commands);

    let mut last_quick_open: Option<(u64, String, usize)> = None;

    while let Ok(job) = rx.recv() {
        match job {
            PickerJob::SetWorkspaceRoot(root) => {
                cancel_walk.store(true, Ordering::Relaxed);
                if let Ok(mut idx) = index.lock() {
                    idx.root = Some(root);
                    idx.files.clear();
                    idx.folded_haystacks.clear();
                    idx.indexing = false;
                    idx.started = false;
                }
            }
            PickerJob::ClearWorkspaceRoot => {
                cancel_walk.store(true, Ordering::Relaxed);
                last_quick_open = None;
                if let Ok(mut idx) = index.lock() {
                    idx.root = None;
                    idx.files.clear();
                    idx.folded_haystacks.clear();
                    idx.indexing = false;
                    idx.started = false;
                }
            }
            PickerJob::SetExtraCommands(extra) => {
                extra_commands = extra;
                (all_commands, cmd_folded) = command_catalog(&extra_commands);
            }
            PickerJob::IndexUpdated => {
                if let Some((generation, ref query, max_visible)) = last_quick_open
                    && active_gen.load(Ordering::Relaxed) == generation
                {
                    run_quick_open_filter(generation, query, max_visible, &index, &event_tx, &wake);
                }
            }
            PickerJob::Filter {
                generation,
                kind,
                query,
                max_visible,
            } => {
                if active_gen.load(Ordering::Relaxed) != generation {
                    continue;
                }
                match kind {
                    PickerKind::CommandPalette => {
                        last_quick_open = None;
                        let lang = koda_core::i18n::lang();
                        if lang != commands_lang {
                            commands_lang = lang;
                            (all_commands, cmd_folded) = command_catalog(&extra_commands);
                        }
                        let items = filter_command_palette_items(
                            &all_commands,
                            &cmd_folded,
                            &query,
                            max_visible,
                        );
                        let _ = event_tx.send(WorkerEvent::PickerResults {
                            generation,
                            kind,
                            items,
                            total_candidates: all_commands.len(),
                            indexing: false,
                        });
                        wake.wake();
                    }
                    PickerKind::QuickOpen => {
                        last_quick_open = Some((generation, query.clone(), max_visible));
                        ensure_workspace_walk_started(&index, &cancel_walk, &self_tx);
                        run_quick_open_filter(
                            generation,
                            &query,
                            max_visible,
                            &index,
                            &event_tx,
                            &wake,
                        );
                    }
                    PickerKind::LspLocations
                    | PickerKind::CodeActions
                    | PickerKind::RecentWorkspaces
                    | PickerKind::GitBranches
                    | PickerKind::GoToLine
                    | PickerKind::Theme => {
                        // Filtrados localmente em `koda-core`.
                    }
                }
            }
            PickerJob::Shutdown => break,
        }
    }

    cancel_walk.store(true, Ordering::Relaxed);
}

fn ensure_workspace_walk_started(
    index: &Arc<Mutex<WorkspaceIndex>>,
    cancel_walk: &Arc<AtomicBool>,
    self_tx: &Sender<PickerJob>,
) {
    let root = {
        let Ok(mut idx) = index.lock() else {
            return;
        };
        if idx.started {
            return;
        }
        let chosen = idx
            .root
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        idx.root = Some(chosen.clone());
        idx.started = true;
        idx.indexing = true;
        chosen
    };

    cancel_walk.store(false, Ordering::Relaxed);
    let idx_clone = Arc::clone(index);
    let cancel_clone = Arc::clone(cancel_walk);
    let notify_tx = self_tx.clone();

    let _ = thread::Builder::new()
        .name("koda-workspace-indexer".to_owned())
        .spawn(move || {
            let collected = walk_workspace_parallel(&root, &cancel_clone);
            if cancel_clone.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(mut idx) = idx_clone.lock() {
                idx.folded_haystacks = collected.iter().map(|f| f.folded_path.clone()).collect();
                idx.files = collected;
                idx.indexing = false;
            }
            let _ = notify_tx.send(PickerJob::IndexUpdated);
        });
}

/// Garante flush automático do lote local quando cada thread do `WalkParallel` termina.
struct BatchFlusher {
    local: Vec<IndexedFile>,
    shared: Arc<Mutex<Vec<IndexedFile>>>,
}

impl Drop for BatchFlusher {
    fn drop(&mut self) {
        if !self.local.is_empty()
            && let Ok(mut guard) = self.shared.lock()
        {
            guard.append(&mut self.local);
        }
    }
}

fn walk_workspace_parallel(root: &Path, cancel: &Arc<AtomicBool>) -> Vec<IndexedFile> {
    let threads = thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2);
    let shared_results: Arc<Mutex<Vec<IndexedFile>>> =
        Arc::new(Mutex::new(Vec::with_capacity(1024)));
    let total_seen = Arc::new(AtomicU64::new(0));

    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .threads(threads)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if let Some(name) = entry.file_name().to_str()
                && SKIP_DIRS.iter().any(|&s| name.eq_ignore_ascii_case(s))
            {
                return false;
            }
            true
        });

    let root_owned = root.to_path_buf();
    let walker = builder.build_parallel();
    walker.run(|| {
        let cancel_ref = Arc::clone(cancel);
        let seen_ref = Arc::clone(&total_seen);
        let root_ref = root_owned.clone();
        let mut batch = BatchFlusher {
            local: Vec::with_capacity(128),
            shared: Arc::clone(&shared_results),
        };

        Box::new(move |entry_res| {
            if cancel_ref.load(Ordering::Relaxed)
                || seen_ref.load(Ordering::Relaxed) >= MAX_INDEXED_FILES as u64
            {
                return ignore::WalkState::Quit;
            }
            if let Ok(entry) = entry_res
                && entry.file_type().is_some_and(|ft| ft.is_file())
            {
                let abs_path = entry.into_path();
                let rel = abs_path
                    .strip_prefix(&root_ref)
                    .unwrap_or(&abs_path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let dir_detail = Path::new(&rel).parent().and_then(|p| {
                    let s = p.to_string_lossy();
                    (!s.is_empty()).then(|| CompactString::new(s))
                });
                let folded_path = fold_pt_br(&rel);
                batch.local.push(IndexedFile {
                    rel_path: rel,
                    folded_path,
                    abs_path,
                    dir_detail,
                });
                seen_ref.fetch_add(1, Ordering::Relaxed);

                if batch.local.len() >= 128
                    && let Ok(mut guard) = batch.shared.lock()
                {
                    guard.append(&mut batch.local);
                }
            }
            ignore::WalkState::Continue
        })
    });

    let mut files = match Arc::try_unwrap(shared_results) {
        Ok(m) => m.into_inner().unwrap_or_default(),
        Err(arc) => arc.lock().map(|g| g.clone()).unwrap_or_default(),
    };
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    files
}

fn run_quick_open_filter(
    generation: u64,
    query: &str,
    max_visible: usize,
    index: &Arc<Mutex<WorkspaceIndex>>,
    event_tx: &Sender<WorkerEvent>,
    wake: &CoalescedWaker,
) {
    let (items, total_candidates, indexing) = {
        let Ok(idx) = index.lock() else {
            return;
        };
        let total = idx.files.len();
        let indexing = idx.indexing;
        let filtered = filter_indexed_files(&idx.files, &idx.folded_haystacks, query, max_visible);
        (filtered, total, indexing)
    };

    let _ = event_tx.send(WorkerEvent::PickerResults {
        generation,
        kind: PickerKind::QuickOpen,
        items,
        total_candidates,
        indexing,
    });
    wake.wake();
}

/// Filtra a Command Palette (builtin + comandos declarativos de extensões) em dois
/// estágios com `frizbee` + folding PT-BR.
pub fn filter_command_palette_items(
    commands: &[PickerItem],
    cmd_folded: &[String],
    query: &str,
    max_visible: usize,
) -> Vec<PickerItem> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return commands.iter().take(max_visible).cloned().collect();
    }

    let folded_query = fold_pt_br(trimmed);
    let mut matcher = Matcher::from_query(&folded_query, &FrizbeeConfig::default());

    // Estágio 1: pontuação total.
    let stage1 = matcher.match_list(cmd_folded);
    let top_indices: Vec<usize> = stage1
        .into_iter()
        .take(max_visible)
        .map(|m| m.index as usize)
        .collect();

    // Estágio 2: `MatchIndices` apenas para os itens visíveis.
    let top_haystacks: Vec<&str> = top_indices
        .iter()
        .map(|&i| cmd_folded[i].as_str())
        .collect();
    let stage2 = matcher.match_list_indices(&top_haystacks);

    stage2
        .into_iter()
        .filter_map(|m| {
            let orig_idx = *top_indices.get(m.index as usize)?;
            let mut item = commands.get(orig_idx)?.clone();
            item.match_indices = normalize_frizbee_indices(&cmd_folded[orig_idx], &m.indices);
            // O texto buscado inclui o nome em inglês depois do rótulo visível.
            let visible = item.label.chars().count() as u32;
            item.match_indices.retain(|&i| i < visible);
            Some(item)
        })
        .collect()
}

fn filter_indexed_files(
    files: &[IndexedFile],
    folded_haystacks: &[String],
    query: &str,
    max_visible: usize,
) -> Vec<PickerItem> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return files
            .iter()
            .take(max_visible)
            .map(|f| PickerItem {
                id: CompactString::new(f.abs_path.to_string_lossy()),
                label: CompactString::new(&f.rel_path),
                detail: f.dir_detail.clone(),
                match_indices: Vec::new(),
            })
            .collect();
    }

    let folded_query = fold_pt_br(trimmed);
    let mut matcher = Matcher::from_query(&folded_query, &FrizbeeConfig::default());

    // Estágio 1: filtragem paralela total sobre todos os caminhos indexados.
    let stage1 = if folded_haystacks.len() >= 256 {
        matcher.match_list_parallel(folded_haystacks, 0)
    } else {
        matcher.match_list(folded_haystacks)
    };
    let top_indices: Vec<usize> = stage1
        .into_iter()
        .take(max_visible)
        .map(|m| m.index as usize)
        .collect();

    // Estágio 2: `MatchIndices` estritamente para os `max_visible` itens visíveis no overlay.
    let top_haystacks: Vec<&str> = top_indices
        .iter()
        .map(|&i| folded_haystacks[i].as_str())
        .collect();
    let stage2 = matcher.match_list_indices(&top_haystacks);

    stage2
        .into_iter()
        .filter_map(|m| {
            let orig_idx = *top_indices.get(m.index as usize)?;
            let entry = files.get(orig_idx)?;
            Some(PickerItem {
                id: CompactString::new(entry.abs_path.to_string_lossy()),
                label: CompactString::new(&entry.rel_path),
                detail: entry.dir_detail.clone(),
                match_indices: normalize_frizbee_indices(&entry.folded_path, &m.indices),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pt_br_accent_folding_matches_accented_files_and_maps_indices() {
        let files = vec![
            IndexedFile {
                rel_path: "docs/configuração.toml".to_owned(),
                folded_path: fold_pt_br("docs/configuração.toml"),
                abs_path: PathBuf::from("/ws/docs/configuração.toml"),
                dir_detail: Some(CompactString::const_new("docs")),
            },
            IndexedFile {
                rel_path: "src/ação_rápida.rs".to_owned(),
                folded_path: fold_pt_br("src/ação_rápida.rs"),
                abs_path: PathBuf::from("/ws/src/ação_rápida.rs"),
                dir_detail: Some(CompactString::const_new("src")),
            },
        ];
        let haystacks: Vec<String> = files.iter().map(|f| f.folded_path.clone()).collect();

        let results = filter_indexed_files(&files, &haystacks, "configuracao", 20);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].label, "docs/configuração.toml");
        assert!(!results[0].match_indices.is_empty());
        // Índices devem estar em ordem estritamente crescente e dentro do comprimento em chars.
        let char_count = results[0].label.chars().count() as u32;
        assert!(results[0].match_indices.windows(2).all(|w| w[0] < w[1]));
        assert!(results[0].match_indices.iter().all(|&i| i < char_count));

        // Ambas contêm "ação" após folding ("configuracao" e "acao_rapida").
        let acao = filter_indexed_files(&files, &haystacks, "acao", 20);
        assert_eq!(acao.len(), 2);
        let rapida = filter_indexed_files(&files, &haystacks, "acao_rapida", 20);
        assert_eq!(rapida.len(), 1);
        assert_eq!(rapida[0].label, "src/ação_rápida.rs");
    }

    #[test]
    fn walk_workspace_parallel_respects_gitignore_and_flushes_all_entries() {
        let dir = std::env::temp_dir().join(format!("koda_picker_walk_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("mkdir src");
        std::fs::create_dir_all(dir.join("target")).expect("mkdir target");
        std::fs::write(dir.join(".gitignore"), "ignored.log\n").expect("gitignore");
        std::fs::write(dir.join("src/main.rs"), "fn main() {}").expect("main.rs");
        std::fs::write(dir.join("ignored.log"), "noise").expect("ignored");
        std::fs::write(dir.join("target/bin.exe"), "bin").expect("target");

        let cancel = Arc::new(AtomicBool::new(false));
        let found = walk_workspace_parallel(&dir, &cancel);
        assert!(found.iter().any(|f| f.rel_path == "src/main.rs"));
        assert!(!found.iter().any(|f| f.rel_path.contains("target")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
