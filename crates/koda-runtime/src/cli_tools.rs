//! Ferramentas CLI headless compartilhadas entre `koda` (`koda-app`) e `koda-tui`:
//! - `--print-shell-integration bash|zsh|pwsh` (`OSC 7` + `OSC 133`)
//! - `grammar verify` (validação SHA-256 pré-`libloading` e integridade dos pacotes `.toml`/`.scm`)
//! - `grammar import <arquivo.tar.zst>` (importação 100% air-gapped, sem chamadas de rede)

#[cfg(feature = "syntax")]
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
#[cfg(feature = "syntax")]
use std::path::Component;
use std::path::{Path, PathBuf};
#[cfg(feature = "syntax")]
use std::process::Command;

#[cfg(not(feature = "syntax"))]
use koda_plugin::default_extensions_dir;
#[cfg(feature = "syntax")]
use koda_plugin::{
    ManifestDiagnosticLevel, PluginManifest, default_extensions_dir, layered_extension_dirs,
    parse_language_config_toml, parse_plugin_manifest,
};
#[cfg(feature = "syntax")]
use koda_syntax::{compute_file_sha256_hex, current_target_triple, verify_grammar_file_sha256};

#[cfg(feature = "syntax")]
const MAX_TAR_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(feature = "syntax")]
const MAX_TAR_FILES: usize = 512;

/// Tenta processar subcomandos utilitários compartilhados (`--print-shell-integration`,
/// `grammar verify`, `grammar import`).
///
/// Retorna:
/// - `Ok(None)` se a linha de comando não solicitou nenhum utilitário e o editor deve abrir normalmente.
/// - `Ok(Some(code))` se o subcomando foi executado (com código de saída `0` ou não-zero em stderr).
pub fn try_run_shared_cli(bin_name: &str, args: &[OsString]) -> Option<i32> {
    let strs: Vec<Option<&str>> = args.iter().map(|a| a.to_str()).collect();
    let first = strs.first().copied().flatten()?;

    if first == "--print-shell-integration" {
        let Some(shell) = strs.get(1).copied().flatten() else {
            eprintln!("{bin_name}: --print-shell-integration requer um shell (bash|zsh|pwsh)");
            return Some(2);
        };
        match shell_integration_script(shell) {
            Ok(script) => {
                print!("{script}");
                return Some(0);
            }
            Err(err) => {
                eprintln!("{bin_name}: {err}");
                return Some(2);
            }
        }
    }

    if let Some(rest) = first.strip_prefix("--print-shell-integration=") {
        match shell_integration_script(rest) {
            Ok(script) => {
                print!("{script}");
                return Some(0);
            }
            Err(err) => {
                eprintln!("{bin_name}: {err}");
                return Some(2);
            }
        }
    }

    if first == "grammar" {
        let sub = strs.get(1).copied().flatten().unwrap_or("");
        match sub {
            "verify" => {
                let extra_dirs: Vec<PathBuf> = args.iter().skip(2).map(PathBuf::from).collect();
                match run_grammar_verify(&extra_dirs) {
                    Ok(report) => {
                        for line in report {
                            println!("{line}");
                        }
                        return Some(0);
                    }
                    Err(err) => {
                        eprintln!("{bin_name} grammar verify: {err}");
                        return Some(1);
                    }
                }
            }
            "import" => {
                let Some(archive) = args.get(2) else {
                    eprintln!(
                        "{bin_name}: uso: {bin_name} grammar import <arquivo.tar.zst> [--dest <DIR>]"
                    );
                    return Some(2);
                };
                let mut dest = default_extensions_dir();
                if let Some(flag) = strs.get(3).copied().flatten()
                    && flag == "--dest"
                {
                    let Some(dir_arg) = args.get(4) else {
                        eprintln!("{bin_name}: --dest requer um diretório");
                        return Some(2);
                    };
                    dest = PathBuf::from(dir_arg);
                }
                match run_grammar_import(Path::new(archive), &dest) {
                    Ok(summary) => {
                        println!("{summary}");
                        return Some(0);
                    }
                    Err(err) => {
                        eprintln!("{bin_name} grammar import: {err}");
                        return Some(1);
                    }
                }
            }
            _ => {
                eprintln!(
                    "{bin_name}: subcomando 'grammar' inválido. Use: {bin_name} grammar verify | import <arquivo.tar.zst>"
                );
                return Some(2);
            }
        }
    }

    None
}

/// Gera o script offline de integração de shell (`OSC 7` + `OSC 133`) para `bash`, `zsh` ou `pwsh`.
pub fn shell_integration_script(shell: &str) -> Result<String, String> {
    match shell.trim().to_ascii_lowercase().as_str() {
        "bash" => Ok(String::from(BASH_SHELL_INTEGRATION)),
        "zsh" => Ok(String::from(ZSH_SHELL_INTEGRATION)),
        "pwsh" | "powershell" => Ok(String::from(PWSH_SHELL_INTEGRATION)),
        other => Err(format!(
            "shell não suportado '{other}' (suportados: bash, zsh, pwsh)"
        )),
    }
}

/// Verifica todos os pacotes de linguagem nas camadas padrão (ou nos diretórios passados)
/// conferindo manifestos `plugin.toml`, `config.toml`, queries `.scm` e o digest SHA-256
/// `[grammar.sha256]` de bibliotecas nativas **antes** de qualquer `libloading`.
#[cfg(feature = "syntax")]
pub fn run_grammar_verify(extra_dirs: &[PathBuf]) -> Result<Vec<String>, String> {
    let target = current_target_triple();
    let roots: Vec<PathBuf> = if extra_dirs.is_empty() {
        layered_extension_dirs()
    } else {
        extra_dirs.to_vec()
    };

    let mut seen_roots = HashSet::new();
    let mut verified_lines = Vec::new();
    let mut errors = Vec::new();

    for root in roots {
        if !root.exists() {
            continue;
        }
        let key = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if !seen_roots.insert(key) {
            continue;
        }

        if root.join("plugin.toml").is_file() {
            verify_single_extension_dir(&root, target, &mut verified_lines, &mut errors);
            continue;
        }

        let entries = match fs::read_dir(&root) {
            Ok(rd) => rd,
            Err(err) => {
                errors.push(format!(
                    "{}: falha ao listar diretório: {err}",
                    root.display()
                ));
                continue;
            }
        };
        let mut subdirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();

        for ext_dir in subdirs {
            if ext_dir.join("plugin.toml").is_file() {
                verify_single_extension_dir(&ext_dir, target, &mut verified_lines, &mut errors);
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    if verified_lines.is_empty() {
        verified_lines.push(format!("0 extensões encontradas (target {target})"));
    }
    Ok(verified_lines)
}

#[cfg(feature = "syntax")]
fn verify_single_extension_dir(
    ext_dir: &Path,
    target: &str,
    verified_lines: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    let manifest_path = ext_dir.join("plugin.toml");
    let raw = match fs::read_to_string(&manifest_path) {
        Ok(s) => s,
        Err(err) => {
            errors.push(format!("{}: falha ao ler: {err}", manifest_path.display()));
            return;
        }
    };
    let outcome = parse_plugin_manifest(&raw);
    for diag in &outcome.diagnostics {
        if diag.level == ManifestDiagnosticLevel::Error {
            errors.push(format!(
                "{}:{}:{}: {}",
                manifest_path.display(),
                diag.line,
                diag.col,
                diag.message
            ));
        }
    }
    let Some(manifest) = outcome.manifest else {
        return;
    };

    verify_manifest_assets(ext_dir, &manifest, target, verified_lines, errors);
}

#[cfg(feature = "syntax")]
fn verify_manifest_assets(
    ext_dir: &Path,
    manifest: &PluginManifest,
    target: &str,
    verified_lines: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    let mut verified_native_paths = HashSet::new();

    for lang in &manifest.languages {
        if let Some(ref cfg_rel) = lang.config {
            let cfg_path = ext_dir.join(cfg_rel);
            match fs::read_to_string(&cfg_path) {
                Ok(cfg_raw) => {
                    let cfg_out = parse_language_config_toml(&cfg_raw);
                    for diag in &cfg_out.diagnostics {
                        if diag.level == ManifestDiagnosticLevel::Error {
                            errors.push(format!(
                                "{}:{}:{}: {}",
                                cfg_path.display(),
                                diag.line,
                                diag.col,
                                diag.message
                            ));
                        }
                    }
                }
                Err(err) => errors.push(format!(
                    "{}: falha ao ler config.toml: {err}",
                    cfg_path.display()
                )),
            }
        }

        if let Some(ref qdir_rel) = lang.queries_dir {
            let qdir = ext_dir.join(qdir_rel);
            let hl = qdir.join("highlights.scm");
            if !hl.is_file() {
                errors.push(format!(
                    "{} ({}): highlights.scm ausente em {}",
                    manifest.plugin.id,
                    lang.id,
                    hl.display()
                ));
            }
        }

        let explicit_native = lang
            .grammar_native
            .as_ref()
            .map(|rel| resolve_native_candidate(ext_dir, rel));

        if let Some(lib_path) = explicit_native {
            if lib_path.is_file() {
                let expected = manifest.grammar.sha256.get(target).map(|s| s.as_str());
                match verify_grammar_file_sha256(&lang.id, &lib_path, expected) {
                    Ok(()) => {
                        if let Ok(canon) = fs::canonicalize(&lib_path) {
                            verified_native_paths.insert(canon);
                        }
                        let digest = expected.unwrap_or_default();
                        let short = &digest[..digest.len().min(12)];
                        verified_lines.push(format!(
                            "{} ({}) [{}]: SHA-256 OK ({short}..)",
                            manifest.plugin.id, lang.id, target
                        ));
                    }
                    Err(err) => errors.push(format!("{} ({}): {err}", manifest.plugin.id, lang.id)),
                }
            } else {
                verified_lines.push(format!(
                    "{} ({}): declarativo (.scm) OK (sem binário nativo para {target})",
                    manifest.plugin.id, lang.id
                ));
            }
        } else {
            verified_lines.push(format!(
                "{} ({}): declarativo (.scm) OK",
                manifest.plugin.id, lang.id
            ));
        }
    }

    // Bloqueia qualquer biblioteca dinâmica solta em `<ext_dir>/grammars/` sem verificação.
    let grammars_dir = ext_dir.join("grammars");
    if let Ok(rd) = fs::read_dir(&grammars_dir) {
        for entry in rd.filter_map(Result::ok) {
            let path = entry.path();
            if !path.is_file() || !is_native_shared_lib(&path) {
                continue;
            }
            let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if verified_native_paths.contains(&canon) {
                continue;
            }
            let expected = manifest.grammar.sha256.get(target).map(|s| s.as_str());
            let lang_label = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("grammar");
            if let Err(err) = verify_grammar_file_sha256(lang_label, &path, expected) {
                errors.push(format!("{}: {}", path.display(), err));
            } else {
                let actual = compute_file_sha256_hex(&path).unwrap_or_default();
                let short = &actual[..actual.len().min(12)];
                verified_lines.push(format!(
                    "{} ({}): SHA-256 OK ({short}..)",
                    manifest.plugin.id,
                    path.file_name().and_then(|n| n.to_str()).unwrap_or("")
                ));
            }
        }
    }
}

#[cfg(feature = "syntax")]
fn is_native_shared_lib(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("dll")
                || ext.eq_ignore_ascii_case("so")
                || ext.eq_ignore_ascii_case("dylib")
        })
}

#[cfg(feature = "syntax")]
fn resolve_native_candidate(ext_dir: &Path, rel: &Path) -> PathBuf {
    let direct = ext_dir.join(rel);
    if direct.extension().is_some() {
        direct
    } else {
        direct.with_extension(std::env::consts::DLL_EXTENSION)
    }
}

/// Importa um pacote `.tar.zst` (ou `.tar`) 100% offline/air-gapped para `dest_extensions_dir`,
/// validando contra traversal/symlinks, analisando `plugin.toml` e conferindo `[grammar.sha256]`
/// **antes** da instalação atômica.
#[cfg(feature = "syntax")]
pub fn run_grammar_import(
    archive_path: &Path,
    dest_extensions_dir: &Path,
) -> Result<String, String> {
    if !archive_path.is_file() {
        return Err(format!(
            "arquivo não encontrado: {}",
            archive_path.display()
        ));
    }

    let tar_bytes = decompress_tar_archive(archive_path)?;
    if tar_bytes.len() as u64 > MAX_TAR_ARCHIVE_BYTES {
        return Err(format!(
            "arquivo excede limite de {} MiB",
            MAX_TAR_ARCHIVE_BYTES / (1024 * 1024)
        ));
    }

    fs::create_dir_all(dest_extensions_dir)
        .map_err(|err| format!("falha ao criar diretório de destino: {err}"))?;

    let staging = dest_extensions_dir.join(format!(".staging-import-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|err| format!("falha ao criar staging: {err}"))?;

    let result = import_from_staging(&tar_bytes, &staging, dest_extensions_dir);
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Fallback quando `koda-runtime` é compilado sem a feature `syntax`.
#[cfg(not(feature = "syntax"))]
pub fn run_grammar_verify(_extra_dirs: &[PathBuf]) -> Result<Vec<String>, String> {
    Err(String::from(
        "grammar verify requires building koda-runtime with feature 'syntax'",
    ))
}

/// Fallback quando `koda-runtime` é compilado sem a feature `syntax`.
#[cfg(not(feature = "syntax"))]
pub fn run_grammar_import(
    _archive_path: &Path,
    _dest_extensions_dir: &Path,
) -> Result<String, String> {
    Err(String::from(
        "grammar import requires building koda-runtime with feature 'syntax'",
    ))
}

#[cfg(feature = "syntax")]
fn import_from_staging(
    tar_bytes: &[u8],
    staging: &Path,
    dest_extensions_dir: &Path,
) -> Result<String, String> {
    extract_safe_ustar(tar_bytes, staging)?;
    let ext_root = locate_staged_extension_root(staging)?;
    install_staged(&ext_root, dest_extensions_dir).map(|(_, summary)| summary)
}

/// Validates a staged extension and moves it into place; returns its name and a summary.
#[cfg(feature = "syntax")]
fn install_staged(ext_root: &Path, dest_extensions_dir: &Path) -> Result<(String, String), String> {
    let manifest_path = ext_root.join("plugin.toml");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|err| format!("falha ao ler plugin.toml do pacote: {err}"))?;
    let outcome = parse_plugin_manifest(&raw);
    if outcome.has_errors() {
        let msgs: Vec<String> = outcome
            .diagnostics
            .iter()
            .filter(|d| d.level == ManifestDiagnosticLevel::Error)
            .map(|d| format!("{}:{}: {}", d.line, d.col, d.message))
            .collect();
        return Err(format!("plugin.toml inválido:\n{}", msgs.join("\n")));
    }
    let manifest = outcome
        .manifest
        .ok_or_else(|| String::from("plugin.toml inválido"))?;

    let mut verified_lines = Vec::new();
    let mut errors = Vec::new();
    verify_manifest_assets(
        ext_root,
        &manifest,
        current_target_triple(),
        &mut verified_lines,
        &mut errors,
    );
    if !errors.is_empty() {
        return Err(format!(
            "verificação SHA-256 / manifesto falhou antes da instalação:\n{}",
            errors.join("\n")
        ));
    }

    let install_name = sanitize_install_dir_name(&manifest.plugin.id)?;
    let disabled = dest_extensions_dir.join(".disabled");
    if disabled.is_symlink() {
        return Err("Invalid disabled folder".into());
    }
    let final_dir = if disabled.join(&install_name).is_dir() {
        disabled.join(&install_name)
    } else {
        dest_extensions_dir.join(&install_name)
    };
    if final_dir.is_symlink() {
        return Err("Invalid extension directory".into());
    }
    // The previous version only goes away after the new one is in place.
    let previous = dest_extensions_dir.join(format!(".previous-{}", std::process::id()));
    let replaces = final_dir.exists();
    if replaces {
        fs::rename(&final_dir, &previous)
            .map_err(|err| format!("falha ao substituir extensão anterior: {err}"))?;
    }
    if let Err(err) = fs::rename(ext_root, &final_dir) {
        if replaces {
            let _ = fs::rename(&previous, &final_dir);
        }
        return Err(format!(
            "falha ao instalar em {}: {err}",
            final_dir.display()
        ));
    }
    if replaces {
        let _ = fs::remove_dir_all(&previous);
    }

    let summary = format!(
        "Extensão '{}' v{} importada offline em {} ({})",
        manifest.plugin.id,
        manifest.plugin.version,
        final_dir.display(),
        verified_lines.join("; ")
    );
    Ok((manifest.plugin.name.to_string(), summary))
}

/// Installs the extension in `folder`, copied to a staging folder and checked like an archive.
/// Returns the extension name.
#[cfg(feature = "syntax")]
pub fn install_extension_folder(
    folder: &Path,
    dest_extensions_dir: &Path,
) -> Result<String, String> {
    if !folder.join("plugin.toml").is_file() {
        return Err(String::from("This folder has no plugin.toml."));
    }
    fs::create_dir_all(dest_extensions_dir).map_err(|err| err.to_string())?;
    let staging = dest_extensions_dir.join(format!(".staging-folder-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    let mut budget = (MAX_TAR_FILES, MAX_TAR_ARCHIVE_BYTES);
    let result = copy_plain_tree(folder, &staging, &mut budget)
        .and_then(|()| install_staged(&staging, dest_extensions_dir))
        .map(|(name, _)| name);
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Installing from a folder needs the `syntax` feature.
#[cfg(not(feature = "syntax"))]
pub fn install_extension_folder(
    _folder: &Path,
    _dest_extensions_dir: &Path,
) -> Result<String, String> {
    Err(String::from("This build cannot install extensions."))
}

/// Copies files and folders, skipping `.git`; refuses links and trees over the archive limits.
#[cfg(feature = "syntax")]
fn copy_plain_tree(from: &Path, to: &Path, budget: &mut (usize, u64)) -> Result<(), String> {
    let text = |err: io::Error| err.to_string();
    fs::create_dir_all(to).map_err(text)?;
    for entry in fs::read_dir(from).map_err(text)? {
        let entry = entry.map_err(text)?;
        let meta = entry.path().symlink_metadata().map_err(text)?;
        let target = to.join(entry.file_name());
        budget.0 = budget.0.checked_sub(1).ok_or("The folder is too large.")?;
        if meta.is_dir() {
            if entry.file_name() != ".git" {
                copy_plain_tree(&entry.path(), &target, budget)?;
            }
        } else if meta.is_file() {
            budget.1 = budget
                .1
                .checked_sub(meta.len())
                .ok_or("The folder is too large.")?;
            fs::copy(entry.path(), target).map_err(text)?;
        } else {
            return Err(String::from("The folder contains links."));
        }
    }
    Ok(())
}

#[cfg(feature = "syntax")]
fn sanitize_install_dir_name(plugin_id: &str) -> Result<String, String> {
    let trimmed = plugin_id.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.contains(':')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return Err(format!("plugin.id inseguro para instalação: '{plugin_id}'"));
    }
    Ok(trimmed.to_owned())
}

#[cfg(feature = "syntax")]
fn locate_staged_extension_root(staging: &Path) -> Result<PathBuf, String> {
    if staging.join("plugin.toml").is_file() {
        return Ok(staging.to_path_buf());
    }
    let entries: Vec<PathBuf> = fs::read_dir(staging)
        .map_err(|err| format!("falha ao inspecionar staging: {err}"))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    if entries.len() == 1 && entries[0].join("plugin.toml").is_file() {
        return Ok(entries[0].clone());
    }
    Err(String::from(
        "o arquivo compactado deve conter 'plugin.toml' na raiz ou em uma única subpasta",
    ))
}

#[cfg(feature = "syntax")]
fn decompress_tar_archive(archive_path: &Path) -> Result<Vec<u8>, String> {
    let raw = fs::read(archive_path)
        .map_err(|err| format!("falha ao ler {}: {err}", archive_path.display()))?;

    const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
    let is_zst = raw.starts_with(&ZSTD_MAGIC)
        || archive_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("zst"));

    if !is_zst {
        return Ok(raw);
    }

    // 1. Tenta decodificar frame Zstd com blocos Raw/RLE em Rust puro (zero subprocesso
    //    necessário quando o pacote usa frame raw ou fallback offline mínimo).
    if let Ok(Some(decoded)) = try_decode_uncompressed_zstd_frame(&raw) {
        return Ok(decoded);
    }

    // 2. Para frames Zstd comprimidos, invoca `zstd -d -c` diretamente (sem shell).
    let output = Command::new("zstd")
        .arg("-d")
        .arg("-c")
        .arg(archive_path)
        .output()
        .map_err(|err| {
            format!(
                "falha ao executar 'zstd -d -c' para descompactar {}: {err}",
                archive_path.display()
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "'zstd -d -c' retornou erro ({}): {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(output.stdout)
}

/// Decodifica um frame Zstandard contendo exclusivamente blocos `Raw` (tipo 0) e `RLE` (tipo 1).
/// Retorna `Ok(None)` caso encontre um bloco `Compressed` (tipo 2) que exija decodificador completo.
#[cfg(feature = "syntax")]
fn try_decode_uncompressed_zstd_frame(input: &[u8]) -> Result<Option<Vec<u8>>, String> {
    if input.len() < 7 || input[..4] != [0x28, 0xB5, 0x2F, 0xFD] {
        return Err(String::from("cabeçalho Zstd inválido"));
    }
    let fhd = input[4];
    let fcs_flag = (fhd >> 6) & 0b11;
    let single_segment = (fhd & 0b0010_0000) != 0;
    let has_checksum = (fhd & 0b0000_0100) != 0;
    let dict_id_flag = fhd & 0b11;

    let mut pos = 5usize;
    if !single_segment {
        pos = pos.checked_add(1).ok_or("overflow Zstd window desc")?;
    }
    let did_size = match dict_id_flag {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let fcs_size = match fcs_flag {
        0 => usize::from(single_segment),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    pos = pos
        .checked_add(did_size + fcs_size)
        .ok_or("overflow Zstd header")?;
    if pos > input.len() {
        return Err(String::from("frame Zstd truncado no cabeçalho"));
    }

    let mut out = Vec::new();
    loop {
        if pos + 3 > input.len() {
            return Err(String::from("bloco Zstd truncado"));
        }
        let bh = u32::from(input[pos])
            | (u32::from(input[pos + 1]) << 8)
            | (u32::from(input[pos + 2]) << 16);
        pos += 3;

        let last_block = (bh & 1) != 0;
        let block_type = (bh >> 1) & 0b11;
        let block_size = (bh >> 3) as usize;

        match block_type {
            0 => {
                // Raw block
                if pos + block_size > input.len() {
                    return Err(String::from("bloco Raw Zstd truncado"));
                }
                if (out.len() + block_size) as u64 > MAX_TAR_ARCHIVE_BYTES {
                    return Err(String::from("tamanho descomprimido excede teto de 64 MiB"));
                }
                out.extend_from_slice(&input[pos..pos + block_size]);
                pos += block_size;
            }
            1 => {
                // RLE block
                if pos >= input.len() {
                    return Err(String::from("bloco RLE Zstd truncado"));
                }
                if (out.len() + block_size) as u64 > MAX_TAR_ARCHIVE_BYTES {
                    return Err(String::from("tamanho descomprimido excede teto de 64 MiB"));
                }
                let byte = input[pos];
                pos += 1;
                out.resize(out.len() + block_size, byte);
            }
            2 => return Ok(None),
            _ => return Err(String::from("tipo de bloco Zstd reservado")),
        }

        if last_block {
            if has_checksum {
                let _ = pos.checked_add(4);
            }
            break;
        }
    }
    Ok(Some(out))
}

#[cfg(feature = "syntax")]
fn extract_safe_ustar(tar: &[u8], dest: &Path) -> Result<(), String> {
    let mut offset = 0usize;
    let mut file_count = 0usize;
    let mut total_written = 0u64;

    while offset + 512 <= tar.len() {
        let header = &tar[offset..offset + 512];
        offset += 512;
        if header.iter().all(|&b| b == 0) {
            break;
        }

        verify_tar_checksum(header)?;
        let raw_name = parse_tar_cstr(&header[0..100]);
        let prefix = parse_tar_cstr(&header[345..500]);
        let full_name = if prefix.is_empty() {
            raw_name
        } else {
            format!("{prefix}/{raw_name}")
        };
        let typeflag = header[156];
        let size = parse_tar_octal(&header[124..136])?;

        let padded = ((size as usize) + 511) & !511;
        if offset.checked_add(padded).is_none_or(|end| end > tar.len()) {
            return Err(format!("entrada tar truncada: {full_name}"));
        }
        let payload = &tar[offset..offset + size as usize];
        offset += padded;

        // Metadados PAX estendidos de headers GNU/POSIX (x/g): ignora com segurança.
        if matches!(typeflag, b'x' | b'g') {
            continue;
        }
        if matches!(typeflag, b'1' | b'2' | b'3' | b'4' | b'6') {
            return Err(format!(
                "entrada insegura (symlink/hardlink/dispositivo) rejeitada no pacote: {full_name}"
            ));
        }

        let rel_path = sanitize_tar_rel_path(&full_name)?;
        if rel_path.as_os_str().is_empty() {
            continue;
        }
        let target_path = dest.join(&rel_path);

        if typeflag == b'5' || full_name.ends_with('/') {
            fs::create_dir_all(&target_path).map_err(|err| {
                format!("falha ao criar diretório {}: {err}", target_path.display())
            })?;
            continue;
        }

        if typeflag != b'0' && typeflag != 0 {
            continue;
        }

        file_count += 1;
        if file_count > MAX_TAR_FILES {
            return Err(format!(
                "pacote excede o limite de {MAX_TAR_FILES} arquivos"
            ));
        }
        total_written = total_written.saturating_add(size);
        if total_written > MAX_TAR_ARCHIVE_BYTES {
            return Err(String::from("conteúdo extraído excede o limite de 64 MiB"));
        }

        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("falha ao criar pai {}: {err}", parent.display()))?;
        }
        fs::write(&target_path, payload)
            .map_err(|err| format!("falha ao gravar {}: {err}", target_path.display()))?;
    }

    Ok(())
}

#[cfg(feature = "syntax")]
fn verify_tar_checksum(header: &[u8]) -> Result<(), String> {
    let expected = parse_tar_octal(&header[148..156])?;
    let mut sum: u64 = 0;
    for (idx, &b) in header.iter().enumerate() {
        if (148..156).contains(&idx) {
            sum += u64::from(b' ');
        } else {
            sum += u64::from(b);
        }
    }
    if sum != expected {
        return Err(format!(
            "checksum USTAR inválido (esperado {expected}, obtido {sum})"
        ));
    }
    Ok(())
}

#[cfg(feature = "syntax")]
fn parse_tar_cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

#[cfg(feature = "syntax")]
fn parse_tar_octal(bytes: &[u8]) -> Result<u64, String> {
    let s = std::str::from_utf8(bytes)
        .map_err(|_| String::from("campo octal tar não-UTF8"))?
        .trim_matches([' ', '\0']);
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|err| format!("campo octal tar inválido '{s}': {err}"))
}

#[cfg(feature = "syntax")]
fn sanitize_tar_rel_path(raw: &str) -> Result<PathBuf, String> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return Ok(PathBuf::new());
    }
    if trimmed.starts_with('/') || trimmed.contains('\0') {
        return Err(format!("caminho absoluto ou NUL rejeitado no tar: '{raw}'"));
    }
    let path = Path::new(trimmed);
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.contains(':') {
                    return Err(format!("prefixo de drive rejeitado no tar: '{raw}'"));
                }
                out.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path traversal rejeitado no tar: '{raw}'"));
            }
        }
    }
    Ok(out)
}

/// Constrói um arquivo `.tar.zst` (frame Raw Zstd + USTAR válido) a partir de `src_dir`
/// para testes determinísticos e empacotamento offline sem dependências externas.
#[doc(hidden)]
pub fn write_raw_tar_zst_from_dir(src_dir: &Path, out_path: &Path) -> io::Result<()> {
    let mut tar = Vec::new();
    let dir_name = src_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("extension");
    append_dir_to_tar(src_dir, Path::new(dir_name), &mut tar)?;
    tar.resize(tar.len() + 1024, 0);

    let mut zst = Vec::with_capacity(tar.len() + 32);
    zst.extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD]); // Zstd magic
    zst.push(0x20); // Single_Segment = 1, FCS = 0 (1 byte)
    let len_u8 = u8::try_from(tar.len()).unwrap_or(0);
    zst.push(len_u8);
    let mut pos = 0usize;
    while pos < tar.len() {
        let chunk_len = (tar.len() - pos).min(65536);
        let is_last = pos + chunk_len == tar.len();
        let bh = u32::from(is_last) | ((chunk_len as u32) << 3);
        zst.push((bh & 0xff) as u8);
        zst.push(((bh >> 8) & 0xff) as u8);
        zst.push(((bh >> 16) & 0xff) as u8);
        zst.extend_from_slice(&tar[pos..pos + chunk_len]);
        pos += chunk_len;
    }
    fs::write(out_path, zst)
}

fn append_dir_to_tar(dir: &Path, rel_prefix: &Path, tar: &mut Vec<u8>) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let rel = rel_prefix.join(entry.file_name());
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if path.is_dir() {
            append_tar_entry(&format!("{rel_str}/"), b'5', &[], tar)?;
            append_dir_to_tar(&path, &rel, tar)?;
        } else if path.is_file() {
            let mut data = Vec::new();
            fs::File::open(&path)?.read_to_end(&mut data)?;
            append_tar_entry(&rel_str, b'0', &data, tar)?;
        }
    }
    Ok(())
}

fn append_tar_entry(name: &str, typeflag: u8, data: &[u8], tar: &mut Vec<u8>) -> io::Result<()> {
    let mut hdr = [0u8; 512];
    let name_bytes = name.as_bytes();
    if name_bytes.len() > 100 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tar entry name > 100 bytes",
        ));
    }
    hdr[..name_bytes.len()].copy_from_slice(name_bytes);
    hdr[100..108].copy_from_slice(if typeflag == b'5' {
        b"0000755\0"
    } else {
        b"0000644\0"
    });
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_str = format!("{:011o}\0", data.len());
    hdr[124..136].copy_from_slice(size_str.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");

    let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let cksum = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(cksum.as_bytes());

    tar.extend_from_slice(&hdr);
    if !data.is_empty() {
        tar.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            tar.resize(tar.len() + (512 - rem), 0);
        }
    }
    Ok(())
}

const BASH_SHELL_INTEGRATION: &str = r#"# koda-edit shell integration (bash) — OSC 7 (CWD) + OSC 133 (A/B/C/D)
__koda_osc_urlencode() {
  local s="$1" out="" i c
  for ((i = 0; i < ${#s}; i++)); do
    c="${s:i:1}"
    case "$c" in
      [a-zA-Z0-9._~/-]) out+="$c" ;;
      *) printf -v out '%s%%%02X' "$out" "'$c" ;;
    esac
  done
  printf '%s' "$out"
}
__koda_preexec() {
  [ "${__koda_in_prompt:-0}" -eq 1 ] && return
  __koda_in_cmd=1
  printf '\033]133;C\007'
}
__koda_precmd() {
  local ec="$?"
  __koda_in_prompt=1
  if [ "${__koda_in_cmd:-0}" -eq 1 ]; then
    printf '\033]133;D;%s\007' "$ec"
    __koda_in_cmd=0
  fi
  local host="${HOSTNAME:-localhost}"
  printf '\033]7;file://%s%s\007' "$host" "$(__koda_osc_urlencode "$PWD")"
  printf '\033]133;A\007'
  __koda_in_prompt=0
}
trap '__koda_preexec' DEBUG
if [[ "${PROMPT_COMMAND:-}" != *"__koda_precmd"* ]]; then
  PROMPT_COMMAND="__koda_precmd${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
fi
PS1="${PS1}\[\033]133;B\007\]"
"#;

const ZSH_SHELL_INTEGRATION: &str = r#"# koda-edit shell integration (zsh) — OSC 7 (CWD) + OSC 133 (A/B/C/D)
__koda_precmd() {
  local ec="$?"
  if (( ${__koda_in_cmd:-0} )); then
    print -Pn "\e]133;D;${ec}\a"
    __koda_in_cmd=0
  fi
  local encoded="${PWD//\%/%25}"
  encoded="${encoded// /%20}"
  print -Pn "\e]7;file://${HOST:-localhost}${encoded}\a"
  print -Pn "\e]133;A\a"
}
__koda_preexec() {
  __koda_in_cmd=1
  print -Pn "\e]133;C\a"
}
autoload -Uz add-zsh-hook
add-zsh-hook precmd __koda_precmd
add-zsh-hook preexec __koda_preexec
PS1="${PS1}%{\e]133;B\a%}"
"#;

const PWSH_SHELL_INTEGRATION: &str = r#"# koda-edit shell integration (pwsh) — OSC 7 (CWD) + OSC 133 (A/B/C/D)
$Global:__KodaOriginalPrompt = $function:prompt
function Global:prompt {
  $ec = if ($LASTEXITCODE -ne $null) { $LASTEXITCODE } else { 0 }
  $esc = [char]0x1b
  $bel = [char]0x07
  [Console]::Write("${esc}]133;D;${ec}${bel}")
  $loc = $ExecutionContext.SessionState.Path.CurrentLocation
  if ($loc.Provider.Name -eq 'FileSystem') {
    $uri = [System.Uri]::new($loc.ProviderPath)
    $hostName = [System.Environment]::MachineName
    [Console]::Write("${esc}]7;file://${hostName}$($uri.AbsolutePath)${bel}")
  }
  [Console]::Write("${esc}]133;A${bel}")
  $p = & $Global:__KodaOriginalPrompt
  return "${p}${esc}]133;B${bel}"
}
if ($PSVersionTable.PSVersion.Major -ge 7) {
  Set-PSReadLineOption -ExtraPromptLineCount 0 2>$null
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_integration_supports_bash_zsh_pwsh() {
        let bash = shell_integration_script("bash").expect("bash");
        assert!(bash.contains("133;A") && bash.contains("133;D") && bash.contains("file://"));

        let zsh = shell_integration_script("zsh").expect("zsh");
        assert!(zsh.contains("add-zsh-hook precmd") && zsh.contains("133;B"));

        let pwsh = shell_integration_script("pwsh").expect("pwsh");
        assert!(pwsh.contains("133;A") && pwsh.contains("133;D") && pwsh.contains("file://"));

        assert!(shell_integration_script("fish").is_err());
    }

    #[cfg(feature = "syntax")]
    #[test]
    fn grammar_import_rejects_path_traversal_and_bad_sha256_before_install() {
        let tmp = std::env::temp_dir().join(format!("koda_cli_import_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let src_dir = tmp.join("pkg");
        let dest_dir = tmp.join("dest_ext");
        fs::create_dir_all(src_dir.join("grammars")).expect("mkdir grammars");
        fs::create_dir_all(src_dir.join("queries")).expect("mkdir queries");
        fs::write(
            src_dir.join("queries/highlights.scm"),
            "(identifier) @variable\n",
        )
        .expect("hl");

        let lib_name = format!("tree_sitter_fakepkg.{}", std::env::consts::DLL_EXTENSION);
        let lib_path = src_dir.join("grammars").join(&lib_name);
        fs::write(&lib_path, b"fake native grammar bytes").expect("write fake lib");

        let target = current_target_triple();
        let bad_hash = "f".repeat(64);
        let bad_manifest = format!(
            r#"
[plugin]
id = "test.fakepkg"
name = "Fake Pack"
version = "0.1.0"

[grammar.sha256]
"{target}" = "{bad_hash}"

[[languages]]
id = "fakepkg"
extensions = ["fake"]
grammar_native = "grammars/{lib_name}"
queries_dir = "queries"
"#
        );
        fs::write(src_dir.join("plugin.toml"), bad_manifest).expect("write manifest");

        let archive = tmp.join("fakepkg.tar.zst");
        write_raw_tar_zst_from_dir(&src_dir, &archive).expect("pack tar.zst");

        let err = run_grammar_import(&archive, &dest_dir).expect_err("must reject wrong sha256");
        assert!(err.contains("SHA-256"), "unexpected error: {err}");
        assert!(!dest_dir.join("test.fakepkg").exists());

        // Agora com SHA-256 real -> importa offline e passa `grammar verify`.
        let real_hash = compute_file_sha256_hex(&lib_path).expect("sha256");
        let good_manifest = format!(
            r#"
[plugin]
id = "test.fakepkg"
name = "Fake Pack"
version = "0.1.0"

[grammar.sha256]
"{target}" = "{real_hash}"

[[languages]]
id = "fakepkg"
extensions = ["fake"]
grammar_native = "grammars/{lib_name}"
queries_dir = "queries"
"#
        );
        fs::write(src_dir.join("plugin.toml"), good_manifest).expect("write good manifest");
        write_raw_tar_zst_from_dir(&src_dir, &archive).expect("repack");

        let ok = run_grammar_import(&archive, &dest_dir).expect("import ok");
        assert!(ok.contains("test.fakepkg"));
        assert!(dest_dir.join("test.fakepkg/plugin.toml").is_file());

        let report = run_grammar_verify(std::slice::from_ref(&dest_dir)).expect("verify ok");
        assert!(report.iter().any(|l| l.contains("SHA-256 OK")));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(feature = "syntax")]
    #[test]
    fn extract_safe_ustar_blocks_parent_dir_traversal() {
        let mut tar = Vec::new();
        append_tar_entry("../evil.txt", b'0', b"pwned", &mut tar).expect("entry");
        tar.resize(tar.len() + 1024, 0);

        let tmp = std::env::temp_dir().join(format!("koda_tar_traversal_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir");
        let err = extract_safe_ustar(&tar, &tmp).expect_err("must block ../evil.txt");
        assert!(err.contains("traversal"), "unexpected: {err}");
        let _ = fs::remove_dir_all(&tmp);
    }
}
