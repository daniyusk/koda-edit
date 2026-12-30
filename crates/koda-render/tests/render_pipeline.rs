//! Testes integrados do pipeline `koda-core -> koda-render (SceneBuilder + TextSystem + NullBackend)`.

use koda_core::{Action, ImeEvent, InputEvent, SplitAxis};
use koda_render::{
    FontConfig, FontManager, FontStyleKey, FontTextMeasurer, NullBackend, SceneBuilder,
    SurfaceBackend, TextSystem,
};

#[test]
fn editor_core_render_frame_translates_into_two_flat_gpu_slices_without_hot_reallocs() {
    let config = FontConfig::default();
    let measurer = FontTextMeasurer::new(config.clone());
    let mut text_system = TextSystem::new(config);

    let mut editor = koda_core::EditorCore::new();
    editor.config_mut().line_height_px = measurer.metrics().line_height;
    editor.config_mut().status_bar_height_px = 24.0;

    // Edita texto ASCII + acentuação + emoji + seleção + split BSP + IME preedit.
    editor.dispatch(
        InputEvent::Action(Action::InsertText(
            "fn main() {\n    let msg = \"Olá 🚀\";\n}\n".into(),
        )),
        &measurer,
    );
    editor.dispatch(
        InputEvent::Action(Action::DocStart {
            extend_selection: true,
        }),
        &measurer,
    );
    editor.dispatch(
        InputEvent::Action(Action::SplitPane(SplitAxis::Vertical)),
        &measurer,
    );
    editor.dispatch(
        InputEvent::Ime(ImeEvent::Preedit {
            text: "ção".into(),
            cursor: Some((0, 4)),
        }),
        &measurer,
    );

    let frame = editor.build_render_frame((1024.0, 768.0), &measurer);

    let mut scene = SceneBuilder::new();
    let mut backend = NullBackend::new(1024, 768, 1.0);
    backend.dual_source_supported = true;

    // Frame 1: aquece o atlas e buffers internos.
    scene
        .render_to_backend(&frame, &mut text_system, &mut backend)
        .expect("render frame 1 succeeds");

    assert_eq!(backend.frame_count, 1);
    // Deve conter quads para fundos dos 2 painéis, gutters, divisores BSP, linha ativa,
    // seleções, cursores, preedit e barra de status.
    assert!(
        backend.last_quads.len() >= 10,
        "expected rich quad scene, got {}",
        backend.last_quads.len()
    );
    // Caso o host possua fontes do sistema (Windows/macOS/Linux desktop), deve emitir glifos
    // e ter enviado patches para o atlas GPU.
    if text_system.fonts().loaded_face_count() > 0 {
        assert!(
            !backend.last_glyphs.is_empty(),
            "expected shaped glyphs when system fonts are available"
        );
        assert!(
            !backend.uploaded_patches.is_empty(),
            "expected atlas patches on cold frame"
        );
    }

    // Frame 2 (cache quente): zero novos patches de atlas e zero realocação dos Vecs de cena.
    let caps_after_warmup = scene.buffer_capacities();
    let patches_after_warmup = backend.uploaded_patches.len();

    scene
        .render_to_backend(&frame, &mut text_system, &mut backend)
        .expect("render frame 2 succeeds");

    assert_eq!(backend.frame_count, 2);
    assert_eq!(
        scene.buffer_capacities(),
        caps_after_warmup,
        "SceneBuilder Vec capacities must stay stable on steady-state frames"
    );
    assert_eq!(
        backend.uploaded_patches.len(),
        patches_after_warmup,
        "GlyphAtlas must hit cache on steady-state frames without re-uploading"
    );

    // Ocultar cursor para o ciclo de piscar deve omitir o quad do cursor quando não há preedit.
    editor.dispatch(InputEvent::Ime(ImeEvent::Disabled), &measurer);
    let clean_frame = editor.build_render_frame((1024.0, 768.0), &measurer);
    scene.set_cursor_visible(true);
    scene
        .render_to_backend(&clean_frame, &mut text_system, &mut backend)
        .expect("render with cursor");
    let quads_with_cursor = backend.last_quads.len();

    scene.set_cursor_visible(false);
    scene
        .render_to_backend(&clean_frame, &mut text_system, &mut backend)
        .expect("render without cursor");
    let quads_without_cursor = backend.last_quads.len();
    assert!(
        quads_without_cursor < quads_with_cursor,
        "hiding cursor blink must omit cursor quad(s)"
    );
}

#[test]
fn font_manager_loads_lazily_and_handles_variation_selectors() {
    let mut fm = FontManager::new(FontConfig::default());
    // Apenas a fonte primária (no máximo 1 face) foi carregada para calcular métricas.
    assert!(
        fm.loaded_face_count() <= 1,
        "FontManager must not eagerly load all system fonts at startup (loaded {})",
        fm.loaded_face_count()
    );

    // Resolve caractere ASCII na fonte primária sem carregar fontes extras.
    let ascii = fm.resolve_font('A', None, FontStyleKey::default());
    if fm.loaded_face_count() > 0 {
        assert!(ascii.is_some());
        // Variation selectors U+FE0F (emoji) e U+FE0E (text) não devem entrar em pânico
        // e devem resolver fallback apropriado quando disponível no sistema.
        let _emoji_vs = fm.resolve_font('\u{2764}', Some('\u{FE0F}'), FontStyleKey::default());
        let _text_vs = fm.resolve_font('\u{2764}', Some('\u{FE0E}'), FontStyleKey::default());
    }
}

#[test]
fn surface_backend_subpixel_lcd_depends_on_scale_factor_1x() {
    let mut backend = NullBackend::new(1280, 720, 1.0);
    backend.dual_source_supported = true;
    assert!(backend.supports_subpixel_lcd());

    backend.resize(2560, 1440, 2.0).expect("resize succeeds");
    assert!(!backend.supports_subpixel_lcd());
    assert_eq!(backend.scale_factor(), 2.0);
}

#[test]
fn wgsl_shaders_validate_against_wgpu_30_when_adapter_is_available() {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::PRIMARY;
    desc.memory_budget_thresholds = wgpu::MemoryBudgetThresholds {
        for_resource_creation: Some(90),
        for_device_loss: Some(95),
    };
    let instance = wgpu::Instance::new(desc);
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    })) else {
        // Ambiente CI sem GPU física: pula sem falhar.
        return;
    };

    let has_dual_source = adapter
        .features()
        .contains(wgpu::Features::DUAL_SOURCE_BLENDING);
    let required_features = if has_dual_source {
        wgpu::Features::DUAL_SOURCE_BLENDING
    } else {
        wgpu::Features::empty()
    };

    let Ok((device, _queue)) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("koda-shader-validation-device"),
            required_features,
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::Manual {
                suballocated_device_memory_block_size: (4 * 1024 * 1024)..(8 * 1024 * 1024),
            },
            trace: wgpu::Trace::Off,
        }))
    else {
        return;
    };

    let _quad = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("validate-quad-wgsl"),
        source: wgpu::ShaderSource::Wgsl(
            koda_render::backend::wgpu_backend::QUAD_SHADER_WGSL.into(),
        ),
    });
    let _glyph = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("validate-glyph-wgsl"),
        source: wgpu::ShaderSource::Wgsl(
            koda_render::backend::wgpu_backend::GLYPH_SHADER_WGSL.into(),
        ),
    });
    if has_dual_source {
        let _glyph_sub = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("validate-glyph-subpixel-wgsl"),
            source: wgpu::ShaderSource::Wgsl(
                koda_render::backend::wgpu_backend::GLYPH_SUBPIXEL_SHADER_WGSL.into(),
            ),
        });
    }
}

#[test]
fn scene_builder_projects_tabs_scrollbars_search_matches_and_overlays_in_two_draw_calls() {
    let config = FontConfig::default();
    let measurer = FontTextMeasurer::new(config.clone());
    let mut text_system = TextSystem::new(config);

    let mut editor = koda_core::EditorCore::new();
    editor.config_mut().line_height_px = measurer.metrics().line_height;
    let mut seed = "\n".repeat(60);
    seed.push_str("needle alpha\nneedle beta\nneedle gamma\n");
    editor.dispatch(
        InputEvent::Action(Action::InsertText(seed.into())),
        &measurer,
    );
    editor.dispatch(InputEvent::Action(Action::OpenReplace), &measurer);
    for ch in "needle".chars() {
        editor.dispatch(
            InputEvent::Key {
                stroke: koda_core::KeyStroke::char(ch, koda_core::Modifiers::empty()),
                text: Some(String::from(ch).into()),
            },
            &measurer,
        );
    }

    let frame = editor.build_render_frame((1024.0, 768.0), &measurer);
    assert_eq!(frame.tab_bars.len(), 1);
    assert!(frame.panes[0].scrollbar_v.is_some());
    assert_eq!(frame.panes[0].search_matches.len(), 3);
    assert_eq!(frame.overlays.len(), 1);

    let mut scene = SceneBuilder::new();
    let mut backend = NullBackend::new(1024, 768, 1.0);
    scene
        .render_to_backend(&frame, &mut text_system, &mut backend)
        .expect("render with Find/Replace overlay");
    assert_eq!(backend.frame_count, 1);
    assert!(backend.last_quads.len() >= 16);

    // Command Palette overlay também renderiza nos mesmos 2 draw calls.
    editor.dispatch(InputEvent::Action(Action::OpenCommandPalette), &measurer);
    let palette_frame = editor.build_render_frame((1024.0, 768.0), &measurer);
    assert!(!palette_frame.overlays.is_empty());
    scene
        .render_to_backend(&palette_frame, &mut text_system, &mut backend)
        .expect("render with Command Palette overlay");
    assert_eq!(backend.frame_count, 2);
}

#[test]
fn diagnostic_undercurls_render_in_pass1_with_dpi_scaled_wavelength() {
    use koda_core::{
        DiagnosticSeverity, LspDiagnosticInput, LspPosition, LspPositionEncoding, LspRange,
    };
    use koda_render::QUAD_FLAG_UNDERCURL;
    use koda_text::TextBuffer;
    use std::path::PathBuf;

    let config = FontConfig::default();
    let measurer = FontTextMeasurer::new(config.clone());
    let mut text_system = TextSystem::new(config);

    let mut editor = koda_core::EditorCore::new();
    editor.config_mut().line_height_px = measurer.metrics().line_height;
    editor.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("src/demo.rs"),
            buffer: TextBuffer::from_str("fn main() {\n    let x = nope;\n}\n"),
        },
        &measurer,
    );
    let doc_id = editor.workspace().active_document_id().expect("doc");
    editor.dispatch(
        InputEvent::LspDiagnostics {
            doc_id,
            server_id: "rust-analyzer".into(),
            version: Some(1),
            encoding: LspPositionEncoding::Utf16,
            diagnostics: vec![LspDiagnosticInput {
                range: LspRange::new(LspPosition::new(1, 12), LspPosition::new(1, 16)),
                severity: DiagnosticSeverity::Error,
                code: None,
                source: Some("rustc".into()),
                message: "cannot find value `nope`".to_owned(),
                related_information: Vec::new(),
                raw_data: None,
            }],
        },
        &measurer,
    );

    let frame = editor.build_render_frame((1024.0, 768.0), &measurer);
    assert_eq!(frame.panes[0].diagnostic_undercurls.len(), 1);

    // 1x DPI -> wavelength == 8.0 px
    let mut scene = SceneBuilder::new();
    let mut backend_1x = NullBackend::new(1024, 768, 1.0);
    scene
        .render_to_backend(&frame, &mut text_system, &mut backend_1x)
        .expect("render 1x");
    let curls_1x: Vec<_> = backend_1x
        .last_quads
        .iter()
        .filter(|q| q.is_undercurl())
        .collect();
    assert_eq!(curls_1x.len(), 1);
    assert_eq!(curls_1x[0].flags(), QUAD_FLAG_UNDERCURL);
    assert!((curls_1x[0].undercurl_wavelength_px() - 8.0).abs() < 1e-3);

    // 2x DPI -> wavelength == 16.0 px
    let mut backend_2x = NullBackend::new(2048, 1536, 2.0);
    scene
        .render_to_backend(&frame, &mut text_system, &mut backend_2x)
        .expect("render 2x");
    let curls_2x: Vec<_> = backend_2x
        .last_quads
        .iter()
        .filter(|q| q.is_undercurl())
        .collect();
    assert_eq!(curls_2x.len(), 1);
    assert!((curls_2x[0].undercurl_wavelength_px() - 16.0).abs() < 1e-3);
}

#[test]
fn inlay_pills_and_lsp_floating_cards_render_in_exact_two_draw_calls() {
    use koda_core::{
        LspCompletionItem, LspCompletionItemDefaults, LspCompletionListResult, LspHoverResult,
        LspInlayHintInput, LspInlayHintKind, LspParameterInfo, LspPosition, LspPositionEncoding,
        LspRequestKind, LspResponsePayload, LspServerCapabilitiesSummary, LspSignatureHelpResult,
        LspSignatureInfo,
    };
    use koda_text::TextBuffer;
    use std::path::PathBuf;

    let config = FontConfig::default();
    let measurer = FontTextMeasurer::new(config.clone());
    let mut text_system = TextSystem::new(config);

    let mut editor = koda_core::EditorCore::new();
    editor.config_mut().line_height_px = measurer.metrics().line_height;
    editor.dispatch(
        InputEvent::FileLoaded {
            path: PathBuf::from("src/intel.rs"),
            buffer: TextBuffer::from_str("fn main() {\n    let x = add(1, 2);\n}\n"),
        },
        &measurer,
    );
    let doc_id = editor.workspace().active_document_id().expect("doc");

    let ready_effs = editor.dispatch(
        InputEvent::LspServerReady {
            server_id: "rust-analyzer".into(),
            language_ids: vec!["rust".into()],
            encoding: LspPositionEncoding::Utf16,
            capabilities: LspServerCapabilitiesSummary {
                supports_inlay_hints: true,
                supports_hover: true,
                ..Default::default()
            },
        },
        &measurer,
    );
    if let Some(inlay_gen) = ready_effs.iter().find_map(|e| match e {
        koda_core::CoreEffect::Runtime(koda_core::RuntimeEffect::LspRequest {
            kind: LspRequestKind::InlayHint,
            generation,
            ..
        }) => Some(*generation),
        _ => None,
    }) {
        editor.dispatch(
            InputEvent::LspResponse {
                doc_id,
                lsp_version: 1,
                generation: inlay_gen,
                kind: LspRequestKind::InlayHint,
                response: LspResponsePayload::InlayHints {
                    covered_lines: 0..3,
                    encoding: LspPositionEncoding::Utf16,
                    hints: vec![LspInlayHintInput {
                        position: LspPosition::new(1, 9),
                        label: ": i32".into(),
                        kind: Some(LspInlayHintKind::Type),
                        padding_left: false,
                        padding_right: false,
                        tooltip: None,
                    }],
                },
                error: None,
            },
            &measurer,
        );
    }

    // Abre Hover + SignatureHelp + Completion simultaneamente para validar renderização em 2 passes.
    let h_effs = editor.dispatch(InputEvent::Action(Action::LspHover), &measurer);
    let h_gen = h_effs
        .iter()
        .find_map(|e| match e {
            koda_core::CoreEffect::Runtime(koda_core::RuntimeEffect::LspRequest {
                kind: LspRequestKind::Hover,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("hover gen");
    editor.dispatch(
        InputEvent::LspResponse {
            doc_id,
            lsp_version: 1,
            generation: h_gen,
            kind: LspRequestKind::Hover,
            response: LspResponsePayload::Hover(Some(LspHoverResult {
                markdown: "```rust\nlet x: i32\n```\nInteger variable".to_owned(),
                range: None,
            })),
            error: None,
        },
        &measurer,
    );

    let s_effs = editor.dispatch(InputEvent::Action(Action::LspSignatureHelp), &measurer);
    let s_gen = s_effs
        .iter()
        .find_map(|e| match e {
            koda_core::CoreEffect::Runtime(koda_core::RuntimeEffect::LspRequest {
                kind: LspRequestKind::SignatureHelp,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("sig gen");
    editor.dispatch(
        InputEvent::LspResponse {
            doc_id,
            lsp_version: 1,
            generation: s_gen,
            kind: LspRequestKind::SignatureHelp,
            response: LspResponsePayload::SignatureHelp(Some(LspSignatureHelpResult {
                signatures: vec![LspSignatureInfo {
                    label: "fn add(a: i32, b: i32) -> i32".to_owned(),
                    documentation: Some("Sum".to_owned()),
                    parameters: vec![
                        LspParameterInfo {
                            label_byte_range: Some((7, 13)),
                            documentation: None,
                        },
                        LspParameterInfo {
                            label_byte_range: Some((15, 21)),
                            documentation: None,
                        },
                    ],
                    active_parameter: Some(0),
                }],
                active_signature: 0,
                active_parameter: Some(0),
            })),
            error: None,
        },
        &measurer,
    );

    let c_effs = editor.dispatch(InputEvent::Action(Action::LspCompletion), &measurer);
    let c_gen = c_effs
        .iter()
        .find_map(|e| match e {
            koda_core::CoreEffect::Runtime(koda_core::RuntimeEffect::LspRequest {
                kind: LspRequestKind::Completion,
                generation,
                ..
            }) => Some(*generation),
            _ => None,
        })
        .expect("comp gen");
    editor.dispatch(
        InputEvent::LspResponse {
            doc_id,
            lsp_version: 1,
            generation: c_gen,
            kind: LspRequestKind::Completion,
            response: LspResponsePayload::Completion(LspCompletionListResult {
                is_incomplete: false,
                item_defaults: LspCompletionItemDefaults::default(),
                items: vec![LspCompletionItem {
                    label: "add".into(),
                    label_detail: Some("(a, b)".into()),
                    label_description: None,
                    kind: Some(3),
                    detail: Some("fn(i32, i32) -> i32".to_owned()),
                    documentation: None,
                    deprecated: false,
                    preselect: true,
                    sort_text: None,
                    filter_text: None,
                    insert_text: None,
                    insert_text_format: None,
                    text_edit: None,
                    text_edit_text: None,
                    additional_text_edits: Vec::new(),
                    commit_characters: Vec::new(),
                    raw_item_json: None,
                    resolved: true,
                }],
                encoding: LspPositionEncoding::Utf16,
            }),
            error: None,
        },
        &measurer,
    );

    let frame = editor.build_render_frame((1024.0, 768.0), &measurer);
    assert!(frame.overlays.len() >= 3);

    let mut scene = SceneBuilder::new();
    let mut backend = NullBackend::new(1024, 768, 1.0);
    scene
        .render_to_backend(&frame, &mut text_system, &mut backend)
        .expect("render inlay + LSP overlays in 2 draw calls");
    assert_eq!(backend.frame_count, 1);
    assert!(backend.last_quads.len() >= 10);
}

#[test]
fn scene_builder_renders_git_gutter_bars_sdf_delete_triangle_and_inline_blame_in_two_draw_calls() {
    use std::sync::Arc;

    let config = FontConfig::default();
    let measurer = FontTextMeasurer::new(config.clone());
    let mut text_system = TextSystem::new(config);

    let mut editor = koda_core::EditorCore::new();
    editor.config_mut().line_height_px = measurer.metrics().line_height;
    editor.set_trust_state(koda_core::TrustState::Trusted);
    editor.dispatch(
        InputEvent::FileLoaded {
            path: std::path::PathBuf::from("demo.rs"),
            buffer: koda_text::TextBuffer::from_str("line0\nmodified\nadded\nline3\n"),
        },
        &measurer,
    );
    let doc_id = editor.workspace().active_document_id().expect("doc");
    let rev = editor.workspace().document(doc_id).expect("doc").revision();
    let base = Arc::new(koda_core::BaseBlob::new(
        "line0\nold1\nline3\nremoved\n".to_owned(),
    ));
    let index = koda_core::GitHunkIndex::new(
        vec![
            koda_core::GitHunk::new(1, 1, 1, 1), // Modified line 1
            koda_core::GitHunk::new(2, 0, 2, 1), // Added line 2
            koda_core::GitHunk::new(3, 1, 4, 0), // Deleted after line 3
        ],
        base,
    );
    editor.dispatch(
        InputEvent::GitHunksUpdated {
            doc_id,
            rev,
            index: Some(index),
        },
        &measurer,
    );
    editor.dispatch(InputEvent::Action(Action::ToggleInlineBlame), &measurer);
    editor.dispatch(
        InputEvent::GitBlameReady {
            doc_id,
            rev,
            line_0based: 0,
            blame: Some(koda_core::GitBlameInfo {
                short_oid: "363caa5".into(),
                author: "Daniel".into(),
                author_time: 1_700_000_000,
                summary: "feat(koda-git): gutter & blame".into(),
                is_uncommitted: false,
            }),
        },
        &measurer,
    );

    let frame = editor.build_render_frame((1024.0, 768.0), &measurer);
    assert_eq!(frame.panes[0].git_gutter_markers.len(), 3);
    assert!(frame.panes[0].inline_blame.is_some());

    let mut scene = SceneBuilder::new();
    let mut backend = NullBackend::new(1024, 768, 1.0);
    scene
        .render_to_backend(&frame, &mut text_system, &mut backend)
        .expect("render git gutter + inline blame");
    assert_eq!(backend.frame_count, 1);
    assert!(
        backend
            .last_quads
            .iter()
            .any(|q| q.is_git_delete_triangle()),
        "expected SDF delete triangle quad in Pass 1"
    );
}

#[test]
fn virtualized_sidebar_and_file_op_prompt_render_clipped_in_exact_two_draw_calls() {
    use koda_core::{DirEntryData, GIT_STATUS_ADDED, GIT_STATUS_MODIFIED};
    use std::collections::HashMap;
    use std::path::PathBuf;

    let config = FontConfig::default();
    let measurer = FontTextMeasurer::new(config.clone());
    let mut text_system = TextSystem::new(config);

    let mut editor = koda_core::EditorCore::new();
    editor.config_mut().line_height_px = measurer.metrics().line_height;

    let mut entries = vec![DirEntryData {
        name: "src".into(),
        is_dir: true,
        is_symlink: false,
        is_ignored: false,
        file_id: Some((1, 2)),
    }];
    for i in 0..45 {
        entries.push(DirEntryData {
            name: format!("very_long_filename_that_must_be_strictly_clipped_{i:02}.rs").into(),
            is_dir: false,
            is_symlink: false,
            is_ignored: i % 5 == 0,
            file_id: None,
        });
    }

    editor.dispatch(
        InputEvent::FileTreeSetRoot {
            root: PathBuf::from("/workspace/koda-edit"),
            root_file_id: Some((1, 1)),
            entries,
            open_sidebar: true,
        },
        &measurer,
    );

    let mut file_masks = HashMap::new();
    file_masks.insert(
        PathBuf::from("very_long_filename_that_must_be_strictly_clipped_00.rs"),
        GIT_STATUS_MODIFIED,
    );
    file_masks.insert(
        PathBuf::from("very_long_filename_that_must_be_strictly_clipped_01.rs"),
        GIT_STATUS_ADDED,
    );
    let mut dir_masks = HashMap::new();
    dir_masks.insert(PathBuf::from("src"), GIT_STATUS_MODIFIED);
    editor.dispatch(
        InputEvent::GitStatusUpdated {
            head: None,
            file_masks,
            dir_masks,
        },
        &measurer,
    );
    editor.dispatch(InputEvent::Action(Action::FocusSidebar), &measurer);
    editor.dispatch(InputEvent::Action(Action::SidebarStartFilter), &measurer);

    let frame = editor.build_render_frame((1024.0, 600.0), &measurer);
    let sidebar = frame.sidebar.as_ref().expect("sidebar visible");
    assert_eq!(
        sidebar.bounds.width,
        koda_core::EditorConfig::default().sidebar_width_px
    );
    assert_eq!(sidebar.divider_rect.width, 1.0);
    assert!(sidebar.scrollbar_v.is_some());
    assert!(sidebar.filter_input.is_some());
    // Virtualização O(1): 46 nós na arena, mas somente as linhas visíveis no viewport são projetadas.
    assert!(sidebar.rows.len() < 35);
    assert!(frame.panes[0].bounds.x >= sidebar.divider_rect.right());

    let mut scene = SceneBuilder::new();
    let mut backend = NullBackend::new(1024, 600, 1.0);
    scene
        .render_to_backend(&frame, &mut text_system, &mut backend)
        .expect("render sidebar");
    assert_eq!(backend.frame_count, 1);
    assert!(!backend.last_quads.is_empty());
    if text_system.fonts().loaded_face_count() > 0 {
        assert!(!backend.last_glyphs.is_empty());
    }

    // Verifica que nenhum glifo da sidebar ultrapassa a borda direita da sidebar (clip_rect estrito).
    for g in &backend.last_glyphs {
        let gx = g.pos_size[0];
        let gw = g.pos_size[2];
        if gx < sidebar.bounds.right() && g.pos_size[1] < 576.0 {
            assert!(
                gx + gw <= sidebar.bounds.right() + 0.5,
                "sidebar glyph leaked past sidebar right edge: gx={gx} gw={gw} right={}",
                sidebar.bounds.right()
            );
        }
    }

    // Abre prompt modal de exclusão permanente (dupla confirmação) e valida renderização nos 2 draw calls.
    editor.dispatch(
        InputEvent::Action(Action::SidebarPromptDeletePermanent),
        &measurer,
    );
    let prompt_frame = editor.build_render_frame((1024.0, 600.0), &measurer);
    assert!(
        prompt_frame
            .overlays
            .iter()
            .any(|o| matches!(o, koda_core::OverlayFrame::FileOpPrompt(_)))
    );
    scene
        .render_to_backend(&prompt_frame, &mut text_system, &mut backend)
        .expect("render with FileOpPrompt overlay");
    assert_eq!(backend.frame_count, 2);
}

#[test]
fn terminal_160x50_rle_coalesces_quads_in_two_draw_calls_without_hot_reallocs() {
    use koda_core::{
        Action, CoreEffect, PackedColor, RenderFrame, RuntimeEffect, ScreenCell,
        TermViewportSnapshot, TerminalCursorShape,
    };

    let config = FontConfig::default();
    let measurer = FontTextMeasurer::new(config.clone());
    let mut text_system = TextSystem::new(config);
    let mut core = koda_core::EditorCore::new();
    core.config_mut().line_height_px = measurer.metrics().line_height;

    let effs = core.dispatch(InputEvent::Action(Action::ToggleTerminal), &measurer);
    let term_id = effs
        .iter()
        .find_map(|e| match e {
            CoreEffect::Runtime(RuntimeEffect::TermSpawn { term_id, .. }) => Some(*term_id),
            _ => None,
        })
        .expect("term_id");

    // Cria grade 160x50 com faixas contíguas de fundo (1 faixa colorida de 80 cols por linha).
    let cols = 160u16;
    let rows = 50u16;
    let mut cells = vec![ScreenCell::default(); usize::from(cols) * usize::from(rows)];
    for r in 0..usize::from(rows) {
        for c in 0..usize::from(cols) {
            let mut cell = ScreenCell::default();
            if c < 80 {
                cell.bg = PackedColor::rgb(40, 50, 70);
            }
            cell.inline_utf8[0] = b'x';
            cell.inline_len = 1;
            cell.display_width = 1;
            cells[r * usize::from(cols) + c] = cell;
        }
    }
    core.dispatch(
        InputEvent::TermSnapshotUpdated {
            snapshot: TermViewportSnapshot {
                term_id,
                cols,
                rows,
                scrollback_len: 0,
                scrollback_offset: 0,
                top_abs_line: 0,
                cells,
                overflow_arena: Vec::new(),
                cursor_col: 2,
                cursor_row: 1,
                cursor_visible: true,
                cursor_shape: TerminalCursorShape::Block,
                alt_screen: false,
                mouse_mode: koda_core::TerminalMouseMode::None,
                mouse_sgr: false,
                bracketed_paste: false,
                application_cursor: false,
                kitty_flags: 0,
                cwd: None,
                title: "bash".to_owned(),
                prompt_marks: Vec::new(),
                visible_links: Vec::new(),
                exited: None,
            },
        },
        &measurer,
    );

    let mut frame = RenderFrame::default();
    let mut scene = SceneBuilder::new();
    let mut backend = NullBackend::new(1600, 1100, 1.0);

    core.build_render_frame_into((1600.0, 1100.0), &measurer, &mut frame);
    scene
        .render_to_backend(&frame, &mut text_system, &mut backend)
        .expect("warm frame 1");

    // RLE coalesceu 80*50=4000 células de fundo em ~50 quads (longe de 4000!).
    assert!(
        backend.last_quads.len() < 300,
        "coalescência RLE deve manter contagem de quads enxuta (<300 vs 4000), obteve {}",
        backend.last_quads.len()
    );
    if text_system.fonts().loaded_face_count() > 0 {
        assert!(!backend.last_glyphs.is_empty());
    }

    let caps_after_warm = scene.buffer_capacities();
    for _ in 0..10 {
        core.build_render_frame_into((1600.0, 1100.0), &measurer, &mut frame);
        scene
            .render_to_backend(&frame, &mut text_system, &mut backend)
            .expect("steady frame");
    }
    assert_eq!(
        scene.buffer_capacities(),
        caps_after_warm,
        "SceneBuilder deve estabilizar capacidades sem realocar com terminal 160x50"
    );
}

#[test]
fn scene_builder_renders_conflict_banner_within_two_draw_calls() {
    let config = FontConfig::default();
    let measurer = FontTextMeasurer::new(config.clone());
    let mut text_system = TextSystem::new(config);
    let mut core = koda_core::EditorCore::new();
    core.config_mut().line_height_px = measurer.metrics().line_height;
    core.dispatch(
        InputEvent::FileLoaded {
            path: std::path::PathBuf::from("banner.rs"),
            buffer: koda_text::TextBuffer::from_str("fn main() {}\n"),
        },
        &measurer,
    );
    let doc_id = core.workspace().active_document_id().expect("doc");
    core.dispatch(
        InputEvent::ExternalFileConflict {
            doc_id,
            fingerprint: None,
        },
        &measurer,
    );

    let frame = core.build_render_frame((1280.0, 800.0), &measurer);
    assert!(frame.panes[0].conflict_banner.is_some());

    let mut scene = SceneBuilder::new();
    let mut backend = NullBackend::new(1280, 800, 1.0);
    scene
        .render_to_backend(&frame, &mut text_system, &mut backend)
        .expect("render banner frame");

    assert_eq!(backend.frame_count, 1);
    assert!(!backend.last_quads.is_empty());
}
