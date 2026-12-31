//! Thread dedicada de análise sintática incremental (`koda-syntax-worker`).
//!
//! Executa fora da thread principal de UI:
//! - **Camada 1:** portão `O(1)` via `TextSummary` (`max_syntax_bytes`, `max_syntax_line_bytes`).
//! - **Camada 2:** `Parser::parse_with_options` sobre folhas do `BufferSnapshot`
//!   com cancelamento via `AtomicBool` e `parser.reset()` obrigatório.
//! - **Camada 3:** coalescência de jobs pendentes para o mesmo `DocumentId` e
//!   aplicação de `TextEditEvent` via `tree.edit(&input_edit)`.
//! - **Camada 6:** desalocação (`drop`) de `ParsedTree`s substituídas ou fechadas
//!   estritamente nesta thread worker, eliminando pausas de `ts_tree_delete` na UI.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use compact_str::CompactString;
use crossbeam_channel::{Receiver, Sender};
use koda_core::{DocumentId, SyntaxMode as CoreSyntaxMode};
use koda_syntax::{
    CompiledLanguage, GrammarProvider, HybridGrammarProvider, LanguageRegistration, ParseOutcome,
    ParsedTree, Parser, SyntaxConfig, Tree, admit_document, extract_bounded_first_line,
    extract_fold_ranges, parse_embedded, parse_snapshot_with_options, text_edit_to_input_edit,
};
use koda_text::{BufferSnapshot, TextEditEvent};

use crate::CoalescedWaker;

use super::WorkerEvent;

/// Trabalho enviado pela thread principal à thread `koda-syntax-worker`.
#[derive(Debug)]
pub(crate) enum SyntaxJob {
    /// Analisa (inicialmente ou incrementalmente) `snapshot` na revisão `rev`.
    Parse {
        doc_id: DocumentId,
        path: PathBuf,
        rev: u64,
        snapshot: BufferSnapshot,
        edits: Vec<TextEditEvent>,
        full_reparse: bool,
        max_bytes: usize,
        max_line_bytes: usize,
        cancel: Arc<AtomicBool>,
    },
    /// Registra dinamicamente pacotes de linguagem de extensões declarativas e invalida
    /// entradas afetadas do cache de linguagens compiladas (suporta `highlights_only = true`).
    RegisterLanguages(Vec<LanguageRegistration>),
    /// Remove o estado sintático de um documento fechado (liberando sua `Tree` no worker).
    CloseDoc { doc_id: DocumentId },
    /// **Camada 6:** libera uma [`ParsedTree`] substituída pela UI fora da thread principal.
    DropTree(ParsedTree),
    /// Encerra a thread worker de forma limpa.
    Shutdown,
}

struct WorkerDocState {
    language: CompactString,
    tree: Option<Tree>,
    /// Revisão mais recente para a qual `tree` já teve `tree.edit(...)` aplicado
    /// (mesmo que um parse intermediário tenha sido cancelado).
    tree_rev: u64,
}

/// Loop principal da thread `koda-syntax-worker`.
pub(crate) fn run_syntax_worker(
    rx: Receiver<SyntaxJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
) {
    let provider = HybridGrammarProvider::new();
    run_syntax_worker_with_provider(rx, event_tx, wake, &provider);
}

fn run_syntax_worker_with_provider(
    rx: Receiver<SyntaxJob>,
    event_tx: Sender<WorkerEvent>,
    wake: CoalescedWaker,
    provider: &dyn GrammarProvider,
) {
    let mut parser = Parser::new();
    let mut embedded_parser = Parser::new();
    let mut active_parser_lang: Option<CompactString> = None;
    let mut compiled_cache: HashMap<CompactString, Option<Arc<CompiledLanguage>>> = HashMap::new();
    let mut docs: HashMap<DocumentId, WorkerDocState> = HashMap::new();
    let mut pending: VecDeque<SyntaxJob> = VecDeque::new();

    loop {
        let job = if let Some(queued) = pending.pop_front() {
            queued
        } else {
            match rx.recv() {
                Ok(j) => j,
                Err(_) => break,
            }
        };

        match job {
            SyntaxJob::Shutdown => break,
            SyntaxJob::DropTree(old_tree) => {
                // Camada 6: `ts_tree_delete` ocorre estritamente na thread worker.
                drop(old_tree);
            }
            SyntaxJob::RegisterLanguages(regs) => {
                provider.clear_registered_languages();
                active_parser_lang = None;
                compiled_cache.clear();
                docs.clear();
                for reg in regs {
                    let lang_id = reg.language_id.clone();
                    if provider.register_language(reg).is_ok() {
                        compiled_cache.remove(&lang_id);
                    }
                }
            }
            SyntaxJob::CloseDoc { doc_id } => {
                docs.remove(&doc_id);
            }
            SyntaxJob::Parse {
                doc_id,
                mut path,
                mut rev,
                mut snapshot,
                mut edits,
                mut full_reparse,
                mut max_bytes,
                mut max_line_bytes,
                mut cancel,
            } => {
                // Coalesce jobs subsequentes já enfileirados para o mesmo `doc_id`,
                // preservando a sequência exata de `TextEditEvent`s e executando
                // imediatamente qualquer `DropTree` / `CloseDoc` intermediário.
                let mut closed = false;
                let mut shutting_down = false;
                while let Ok(next) = rx.try_recv() {
                    match next {
                        SyntaxJob::Shutdown => {
                            shutting_down = true;
                            break;
                        }
                        SyntaxJob::DropTree(old_tree) => drop(old_tree),
                        SyntaxJob::CloseDoc { doc_id: cid } => {
                            docs.remove(&cid);
                            if cid == doc_id {
                                closed = true;
                            }
                        }
                        SyntaxJob::Parse {
                            doc_id: next_doc,
                            path: next_path,
                            rev: next_rev,
                            snapshot: next_snap,
                            edits: next_edits,
                            full_reparse: next_full,
                            max_bytes: next_max_b,
                            max_line_bytes: next_max_l,
                            cancel: next_cancel,
                        } if next_doc == doc_id => {
                            closed = false;
                            path = next_path;
                            max_bytes = next_max_b;
                            max_line_bytes = next_max_l;
                            cancel = next_cancel;
                            if next_full || next_rev != rev.saturating_add(1) {
                                full_reparse = true;
                                edits.clear();
                            } else if !full_reparse {
                                edits.extend(next_edits);
                            }
                            rev = next_rev;
                            snapshot = next_snap;
                        }
                        other => pending.push_back(other),
                    }
                }
                if shutting_down {
                    break;
                }
                if closed || cancel.load(Ordering::Relaxed) {
                    continue;
                }

                let t0 = Instant::now();

                // Camada 1: portão O(1) via TextSummary antes de qualquer carga de gramática ou parse.
                let guard_cfg = SyntaxConfig {
                    max_syntax_bytes: max_bytes,
                    max_syntax_line_bytes: max_line_bytes,
                    ..SyntaxConfig::default()
                };
                if admit_document(snapshot.summary(), &guard_cfg).is_err() {
                    docs.remove(&doc_id);
                    let _ = event_tx.send(WorkerEvent::SyntaxReady {
                        overview: None,
                        doc_id,
                        rev,
                        mode: CoreSyntaxMode::PlainLargeFile,
                        parsed_tree: None,
                        folds: Vec::new(),
                        parse_us: t0.elapsed().as_micros() as u64,
                    });
                    wake.wake();
                    continue;
                }

                let first_line = extract_bounded_first_line(&snapshot);
                let Some(lang_name) = provider.detect_language(Some(&path), first_line.as_deref())
                else {
                    docs.remove(&doc_id);
                    let _ = event_tx.send(WorkerEvent::SyntaxReady {
                        overview: koda_core::navigation::Overview::build(&path, snapshot.buffer()),
                        doc_id,
                        rev,
                        mode: CoreSyntaxMode::Plain,
                        parsed_tree: None,
                        folds: Vec::new(),
                        parse_us: t0.elapsed().as_micros() as u64,
                    });
                    wake.wake();
                    continue;
                };

                let compiled = compiled_cache
                    .entry(lang_name.clone())
                    .or_insert_with(|| {
                        CompiledLanguage::load_with_provider(&lang_name, provider)
                            .ok()
                            .map(Arc::new)
                    })
                    .clone();

                let Some(compiled) = compiled else {
                    docs.remove(&doc_id);
                    let _ = event_tx.send(WorkerEvent::SyntaxReady {
                        overview: koda_core::navigation::Overview::build(&path, snapshot.buffer()),
                        doc_id,
                        rev,
                        mode: CoreSyntaxMode::Plain,
                        parsed_tree: None,
                        folds: Vec::new(),
                        parse_us: t0.elapsed().as_micros() as u64,
                    });
                    wake.wake();
                    continue;
                };

                if active_parser_lang.as_deref() != Some(compiled.name()) {
                    if parser.set_language(compiled.language()).is_err() {
                        docs.remove(&doc_id);
                        continue;
                    }
                    active_parser_lang = Some(CompactString::new(compiled.name()));
                }

                // Camada 3: prepara a árvore incremental anterior aplicando `TextEditEvent`s.
                let mut doc_state = docs.remove(&doc_id);
                let old_tree_for_parse = if let Some(ref mut st) = doc_state {
                    let same_lang = st.language == lang_name;
                    let can_chain =
                        same_lang && !full_reparse && !edits.is_empty() && st.tree_rev < rev;
                    if can_chain {
                        if let Some(ref mut prev_tree) = st.tree {
                            for ev in &edits {
                                let input_edit = text_edit_to_input_edit(ev);
                                prev_tree.edit(&input_edit);
                            }
                            st.tree_rev = rev;
                        }
                        st.tree.as_ref()
                    } else if same_lang && !full_reparse && edits.is_empty() && st.tree_rev == rev {
                        st.tree.as_ref()
                    } else {
                        st.tree = None;
                        None
                    }
                } else {
                    None
                };

                // Camada 2: parsing incremental zero-concatenação com cancelamento + parser.reset().
                match parse_snapshot_with_options(
                    &mut parser,
                    &snapshot,
                    old_tree_for_parse,
                    &cancel,
                ) {
                    ParseOutcome::Complete(new_tree) => {
                        let folds = extract_fold_ranges(
                            &new_tree, &compiled, &snapshot, &guard_cfg, &cancel,
                        );
                        let embedded = parse_embedded(
                            &mut embedded_parser,
                            &new_tree,
                            compiled.name(),
                            &snapshot,
                            &mut |name| {
                                compiled_cache
                                    .entry(CompactString::new(name))
                                    .or_insert_with(|| {
                                        CompiledLanguage::load_with_provider(name, provider)
                                            .ok()
                                            .map(Arc::new)
                                    })
                                    .clone()
                            },
                            &cancel,
                        )
                        .unwrap_or_default();
                        let parse_us = t0.elapsed().as_micros() as u64;
                        let ui_tree = ParsedTree::new(new_tree.clone(), Arc::clone(&compiled), rev)
                            .with_embedded(embedded);
                        docs.insert(
                            doc_id,
                            WorkerDocState {
                                language: lang_name.clone(),
                                tree: Some(new_tree),
                                tree_rev: rev,
                            },
                        );
                        let _ = event_tx.send(WorkerEvent::SyntaxReady {
                            overview: koda_core::navigation::Overview::build(
                                &path,
                                snapshot.buffer(),
                            ),
                            doc_id,
                            rev,
                            mode: CoreSyntaxMode::Active(lang_name),
                            parsed_tree: Some(ui_tree),
                            folds,
                            parse_us,
                        });
                        wake.wake();
                    }
                    ParseOutcome::Cancelled => {
                        // Preserva `doc_state` (com a árvore anterior já editada até `rev`)
                        // para que o próximo job possa continuar incrementalmente.
                        if let Some(st) = doc_state {
                            docs.insert(doc_id, st);
                        }
                    }
                }
            }
        }
    }

    // Libera todas as árvores na thread worker antes de encerrar.
    docs.clear();
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use crossbeam_channel::unbounded;
    use koda_core::{Arena, Document};
    use koda_text::TextBuffer;

    use super::*;

    #[test]
    fn worker_parses_rust_blocks_giant_files_and_drops_trees_off_main_thread() {
        let (tx, rx) = unbounded::<SyntaxJob>();
        let (ev_tx, ev_rx) = unbounded::<WorkerEvent>();
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake = CoalescedWaker::for_test(Arc::clone(&wake_count));

        let handle = thread::spawn(move || run_syntax_worker(rx, ev_tx, wake));

        let mut arena: Arena<DocumentId, Document> = Arena::new();
        let doc_id = arena.insert_with(|id| {
            Document::from_text(
                id,
                "pub fn answer() -> usize { 42 }\n",
                Some(PathBuf::from("src/lib.rs")),
            )
        });
        let snap = arena.get(doc_id).expect("doc").snapshot();

        tx.send(SyntaxJob::Parse {
            doc_id,
            path: PathBuf::from("src/lib.rs"),
            rev: 0,
            snapshot: snap,
            edits: Vec::new(),
            full_reparse: true,
            max_bytes: 2 * 1024 * 1024,
            max_line_bytes: 20 * 1024,
            cancel: Arc::new(AtomicBool::new(false)),
        })
        .expect("send parse");

        let ev = ev_rx.recv().expect("syntax ready");
        let parsed = match ev {
            WorkerEvent::SyntaxReady {
                doc_id: got_id,
                rev,
                mode,
                parsed_tree,
                ..
            } => {
                assert_eq!(got_id, doc_id);
                assert_eq!(rev, 0);
                #[cfg(feature = "dogfood-langs")]
                {
                    assert_eq!(
                        mode,
                        CoreSyntaxMode::Active(CompactString::const_new("rust"))
                    );
                    parsed_tree
                }
                #[cfg(not(feature = "dogfood-langs"))]
                {
                    let _ = mode;
                    parsed_tree
                }
            }
            other => panic!("unexpected worker event: {other:?}"),
        };

        // Camada 6: devolve a árvore para drop na thread worker.
        if let Some(tree) = parsed {
            tx.send(SyntaxJob::DropTree(tree)).expect("send drop tree");
        }

        // Camada 1: linha acima de max_line_bytes devolve PlainLargeFile sem alocar CST.
        let giant_line = TextBuffer::from_str(&"x".repeat(4096));
        let giant_snap = BufferSnapshot::from_buffer(&giant_line, 1);
        tx.send(SyntaxJob::Parse {
            doc_id,
            path: PathBuf::from("src/minified.rs"),
            rev: 1,
            snapshot: giant_snap,
            edits: Vec::new(),
            full_reparse: true,
            max_bytes: 2 * 1024 * 1024,
            max_line_bytes: 1024,
            cancel: Arc::new(AtomicBool::new(false)),
        })
        .expect("send giant");

        let ev2 = ev_rx.recv().expect("giant syntax ready");
        match ev2 {
            WorkerEvent::SyntaxReady {
                mode, parsed_tree, ..
            } => {
                assert_eq!(mode, CoreSyntaxMode::PlainLargeFile);
                assert!(parsed_tree.is_none());
            }
            other => panic!("unexpected worker event: {other:?}"),
        }

        tx.send(SyntaxJob::Shutdown).expect("shutdown");
        handle.join().expect("worker join");
    }
}
