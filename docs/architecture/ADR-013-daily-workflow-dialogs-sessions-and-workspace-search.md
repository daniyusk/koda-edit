# ADR-013: Fechamento do Ciclo de Uso Diário — Diálogos Nativos, Sessões (`KODASESS v1`), Busca Global no Workspace e CLI

- **Status:** Aceito
- **Data:** 2026-12-03
- **Escopo:** `Cargo.toml` raiz, `crates/koda-core`, `crates/koda-runtime`, `crates/koda-app`, `crates/koda-tui`
- **Pré-requisitos:** [ADR-003](ADR-003-marks-search-syntax.md) (busca dual-tier), [ADR-008](ADR-008-tui-and-shared-runtime.md) (`koda-runtime` e `koda-tui`), [ADR-010](ADR-010-cow-history-aead-spill-and-wal.md) (`BackingStore` AEAD, `Tier2Storage` e `BLAKE3`), [ADR-012](ADR-012-modular-decomposition-and-session-driver.md) (`SessionDriver<H: UiHost>`, `CoreEffect`/`RuntimeEffect`/`HostEffect`, `WorkerEvent`)

---

## 1. Contexto e Motivação

Com a engine Tier 2 (`koda-text`), o orquestrador headless (`koda-core`), o runtime compartilhado (`koda-runtime`) e os frontends (`koda-app` e `koda-tui`) consolidados, restam quatro lacunas críticas para fechar o ciclo completo de uso diário sem introduzir regressões de latência, memória ou dependências pesadas:

1. **Diálogos Nativos de Arquivo (`Open` / `Save As`):** fluxos de abertura e salvamento precisam integrar-se aos seletores nativos do SO sem travar o loop de eventos `winit`, sem depender de crates problemáticas (`rfd`, `ashpd`, `zbus <= 5`) e com degradação previsível no terminal (`koda-tui`) ou quando portais Linux falham.
2. **Persistência de Sessão e Reload Externo:** reabrir o workspace deve restaurar abas, splits BSP, cursores, scroll e estado de `FileTree` com segurança multi-janela e zero corrupção por `File::lock()` em arquivos renomeados; além disso, alterações externas em disco ou `Reload from Disk` não devem destruir o histórico de Undo/Redo.
3. **Busca e Substituição Global no Workspace:** localizar e substituir em repositórios inteiros com `ignore`, `globset` e `regex-automata` já presentes no `Cargo.lock`, evitando `mmap` (`ripgrep#581`) e garantindo integridade em symlinks, permissões POSIX, fins de linha (`\r\n`/`\n`) e bloqueios transitórios no Windows (`zed#23907` / `xcl#2941`).
4. **CLI Completa (`stdin`, `--wait`, `-g`/`--goto`):** suportar uso como `$EDITOR` e pipelines Unix (`cmd | koda-tui -`) sem `clap`, sem falha de TTY no macOS (`mio#1377`) e sem exaurir RAM quando `stdin` ultrapassa `64 MiB`.

---

## 2. Decisões Arquiteturais — Os 4 Pilares

### 2.1. Pilar 1: Diálogos Nativos de Arquivo e `OverlayKind::PathPicker`

O núcleo `koda-core` permanece 100% agnóstico de janelas e D-Bus. Quando o usuário aciona `Open` ou `Save As` (ou salva um buffer `[untitled]`), o núcleo emite o pedido ao host (`UiHost`), com fallback universal para **`OverlayKind::PathPicker`** (em `koda-tui`, ambientes headless ou falha/timeout do portal Linux).

- **Windows (`windows-sys 0.61`, `Winc#382`):**
  - Executar `IFileOpenDialog` / `IFileSaveDialog` em thread worker dedicada inicializada com `COINIT_APARTMENTTHREADED` (STA).
  - **Proibido** passar `parent_hwnd` da thread principal para `Show(parent_hwnd)` na thread STA (causa deadlock de fila de mensagens entre threads).
  - Sequência obrigatória: `EnableWindow(parent_hwnd, FALSE)` → `Show(0)` → guarda RAII que garante `EnableWindow(parent_hwnd, TRUE)` e restaura foco em qualquer caminho de saída (incluindo cancelamento/erro).
  - Flags obrigatórias: `FOS_DONTADDTORECENT | FOS_NOCHANGEDIR`.
- **macOS (`objc2-app-kit`, `figcraft#250`):**
  - **Proibido** invocar `runModal` dentro do loop `winit`.
  - Utilizar exclusivamente `NSOpenPanel` / `NSSavePanel` via `beginSheetModalForWindow:completionHandler:` na thread principal, garantindo que nenhum mutex não-recursivo esteja retido durante a exibição da sheet.
- **Linux (`org.freedesktop.portal.FileChooser`, `vectorcraft#592` / `photocraft#621`):**
  - **Proibido** `dlopen("libdbus-1.so.3")` oculto e proibido bloquear a thread principal em chamadas D-Bus.
  - Executar cliente D-Bus enxuto em thread worker dedicada com timeout rígido de **`3 s`**. Em caso de ausência de portal, erro de conexão ou timeout, degradar automaticamente para `OverlayKind::PathPicker`.
- **Crates bloqueadas:** `rfd`, `ashpd`, `zbus <= 5`.

---

### 2.2. Pilar 2: Sessões (`KODASESS v1`), Sidecar `.lock` e Reload Externo Não Destrutivo

#### Formato Binário `KODASESS v1`
Proibido adicionar `postcard`, `bitcode`, `rkyv` ou `rusqlite`. A sessão é persistida em `$DATA_DIR/koda/sessions/<workspace_hash>.ksess` usando um formato binário versionado, compacto e validado por checksum:

```text
+-----------------------------------------------------------------------+
| Magic: b"KODASESS" (8 B) | Version: u32 = 1 | Flags: u32              |
| WorkspaceRoot: len (u32) + UTF-8 bytes                                |
| LayoutTree (splits BSP, pane ativo, dimensões sidebar/bottom dock)    |
| DocumentsCount: u32                                                   |
|   [0..N] Path (len + UTF-8), Cursor/Selections, Scroll,               |
|          LineEnding, FileFingerprint (112 B), Flags (pinned/dirty)    |
| Footer: BLAKE3_32 (32 B) sobre [0..footer_offset]                     |
+-----------------------------------------------------------------------+
```

- **Escrita atômica e Sidecar `.lock`:**
  - **Jamais** aplicar `File::lock()` no próprio arquivo `.ksess` alvo de `fs::rename` (no Windows falha o rename; no POSIX o rename substitui o inode e quebra a exclusão mútua).
  - Manter um arquivo sidecar `<workspace_hash>.lock` de **inode imutável** aberto para `try_lock_exclusive()`.
  - A primeira janela adquire o lock e opera com `session_writer = true`. Janelas secundárias abertas no mesmo workspace falham `try_lock_exclusive()` de forma não bloqueante, definem `session_writer = false` (modo leitura de sessão na inicialização, sem sobrescrever `.ksess` ao fechar) e exibem indicador discreto.
  - Gravação do `.ksess` usa `temp + sync_all + fs::rename` dentro da posse do `.lock`.

#### `FileFingerprint` (112 B) e Reload Externo Não Destrutivo

```rust
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFingerprint {
    pub head_hash: [u8; 32], // BLAKE3 dos primeiros <= 64 KiB
    pub tail_hash: [u8; 32], // BLAKE3 dos últimos <= 64 KiB
    pub file_id: u128,       // inode (POSIX) ou volume_serial + file_index (Windows)
    pub len: u64,            // comprimento em bytes
    pub dev: u64,            // device id (0 no Windows se embutido em file_id)
    pub mtime_secs: i64,     // segundos desde UNIX_EPOCH
    pub mtime_nanos: u32,    // sub-segundos em nanos
    pub flags: u32,          // bits de validade (ex.: has_hashes, is_symlink)
}

const _: () = assert!(core::mem::size_of::<FileFingerprint>() == 112);
```

- **Atualização no `SaveCompleted`:** toda conclusão de salvamento atualiza o `FileFingerprint` do documento no núcleo, evitando falsos positivos de alteração externa causados pelo próprio `WatchParentDir`.
- **Reload não destrutivo (`Tier 1 <= 4 MiB`):** quando um arquivo limpo muda em disco ou quando o usuário aciona `Reload from Disk` (inclusive em abas sujas após confirmação), o worker lê o novo conteúdo e, para documentos `<= 4 MiB`, `koda-core` aplica **`imara-diff 0.2.0`** para sintetizar um `ChangeSet` mínimo e **reversível** no histórico de Undo/Redo (preservando cursores relativos, `MarkTree` e permitindo `Ctrl+Z` após reload acidental). Arquivos `> 4 MiB` (Tier 2) executam reabertura segura de `Arc<Tier2Storage>` com confirmação prévia se a aba estiver suja.

---

### 2.3. Pilar 3: Busca e Substituição Global no Workspace

- **Dependências promovidas (0 novas crates no `Cargo.lock`):**
  - `ignore = "0.4.35"` (travessia respeitando `.gitignore` / `.ignore`), `globset = "0.4.22"` (filtros *include*/*exclude*) e `regex-automata = "0.4.19"` (DFA/NFA sem alocação por linha).
  - **Crates bloqueadas:** `grep-searcher`, `memmap2`.
- **Leitura sequencial sem `mmap` (`ripgrep#581`):**
  - Proibido `mmap` (previne `SIGBUS` por truncamento concorrente e contenção de page faults).
  - Abrir arquivos com hints sequenciais de SO: `FILE_FLAG_SEQUENTIAL_SCAN` (Windows), `POSIX_FADV_SEQUENTIAL` (Linux) e `fcntl(..., F_RDAHEAD, 1)` (macOS).
  - Ler em buffer reutilizável de **`64 KiB`** por worker; descartar arquivos binários verificando byte `NUL` (`0x00`) nos primeiros **`8 KiB`**.
  - Aplicar tetos explícitos configuráveis (`max_file_bytes`, `max_matches_per_file`, `max_total_matches`) com sinalização clara de truncamento na UI.
- **Estruturas compactas com asserções em tempo de compilação:**

```rust
const _: () = assert!(core::mem::size_of::<SearchFileGroup>() == 32);
const _: () = assert!(core::mem::size_of::<SearchMatchRow>() == 32);
const _: () = assert!(core::mem::size_of::<SearchVisibleRow>() == 8);
```

  - `SearchFileGroup` (**32 B**): índice/slice de caminho no arena de strings, contagem de matches, offset inicial em `matches`, flags de expansão/truncamento.
  - `SearchMatchRow` (**32 B**): `file_idx: u32`, `line_number: u32`, `byte_start: u64` (ou `u32` relativo + offset de preview), intervalo do trecho no arena de snippets, `match_byte_range` dentro da linha.
  - `SearchVisibleRow` (**8 B**): discriminante compacto (cabeçalho de arquivo vs. linha de match) + índice na tabela correspondente para virtualização da lista de resultados em $O(1)$.

- **Replace All em Disco (`zed#23907` / `xcl#2941`):**
  - **Resolução de symlinks:** resolver o caminho canônico alvo (`fs::read_link` / `canonicalize`) e gravar o arquivo temporário no diretório do alvo real (nunca substituindo o symlink por arquivo regular).
  - **Preservação de metadados e EOL:** preservar permissões POSIX (`Permissions::mode`) e detectar/preservar terminação de linha predominante (`\r\n` vs `\n`).
  - **Guarda pré-gravação:** revalidar `FileFingerprint` imediatamente antes da substituição; se o arquivo mudou em disco desde a busca, abortar a gravação daquele arquivo e reportar conflito ao usuário.
  - **Durabilidade e Windows retry:** chamar `sync_data()` no arquivo temporário antes de `fs::rename`; no Windows, aplicar retry com backoff **`10 ms / 20 ms / 30 ms / 40 ms`** quando `fs::rename` retornar `os error 5` (`ERROR_ACCESS_DENIED`) ou `os error 32` (`ERROR_SHARING_VIOLATION` por antivírus/indexador).

---

### 2.4. Pilar 4: CLI (`stdin`, `--wait`, `-g`/`--goto`)

- **Parser manual enxuto:** proibido `clap` (zero custo de compile-time e tamanho binário). Suporte a arquivos posicionais, `-` (`stdin`), `-g` / `--goto <arquivo>:<linha>[:<coluna>]`, `--wait` / `-w`, `--new-window`, `--version`, `--help`.
- **Leitura segura de `stdin` piped (`mio#1377`):**
  - Em `koda-tui`, após drenar `stdin` até EOF quando `!stdin.is_terminal()`, reabrir `/dev/tty` no Unix (usando fallback **`select(2)`** no macOS devido ao `EINVAL` em `poll`/`kqueue` sobre `/dev/tty`) ou **`CONIN$`** no Windows para entrada interativa.
  - **Promoção automática `> 64 MiB`:** se o fluxo de `stdin` ultrapassar `64 MiB`, transbordar diretamente em streaming para um `BackingStore` Tier 2 cifrado (conforme [ADR-010](ADR-010-cow-history-aead-spill-and-wal.md)), mantendo o *Peak Working Set* limitado.
- **Modo `--wait`:**
  - Mantém o processo CLI aguardando o fechamento da aba/documento (ou da janela) antes de retornar código de saída `0`.
  - Documentos abertos via `--wait` (ou `stdin` efêmero) **não** devem poluir nem sobrescrever a sessão persistente `KODASESS v1` do workspace.

---

## 3. Contratos em `UiHost`, `RuntimeEffect` e `WorkerEvent`

### 3.1. Extensões em `UiHost` (`crates/koda-runtime/src/session.rs`)

- `open_file_dialog(&mut self, req: FileDialogRequest)` / `save_file_dialog(&mut self, req: FileDialogRequest)`:
  - `koda-app` dispara o fluxo nativo da plataforma (worker STA no Windows, sheet na thread principal no macOS, worker D-Bus com timeout `3 s` no Linux) e entrega o resultado de volta ao `SessionDriver`, degradando para `OverlayKind::PathPicker` em falha/timeout no Linux.
  - `koda-tui` aciona diretamente `OverlayKind::PathPicker` no núcleo sem bloqueio.
- `on_wait_targets_closed(&mut self)`: sinaliza conclusão das abas/documentos marcados para `--wait`, permitindo encerramento limpo do host.

### 3.2. Extensões em `RuntimeEffect` (`crates/koda-core/src/effect.rs`)

- **Diálogos:** `OpenNativeFileDialog { kind, default_dir, suggested_name }` (ou roteamento via `HostEffect` para `UiHost`).
- **Sessão & Reload:** `LoadSession { workspace_root }`, `SaveSession { snapshot: SessionSnapshot }`, `ReloadFile { doc_id, path, preserve_undo: bool }`.
- **Busca & Replace no Workspace:** `StartWorkspaceSearch { generation, root, query }`, `CancelWorkspaceSearch { generation }`, `StartWorkspaceReplace { generation, root, plan }`.

### 3.3. Extensões em `WorkerEvent` (`crates/koda-runtime/src/workers/protocol.rs`)

- **Diálogos:** `FileDialogCompleted { kind, paths: Vec<PathBuf>, fallback_to_picker: bool }`.
- **Sessão & Reload:** `SessionLoaded { session, session_writer: bool }`, `FileReloadDiffReady { doc_id, changeset, fingerprint }` (Tier 1) / `FileReloaded` com `FileFingerprint` atualizado, e `SaveCompleted` carregando o novo `FileFingerprint`.
- **Busca & Replace no Workspace:** `WorkspaceSearchBatch { generation, groups, rows, truncated }`, `WorkspaceSearchFinished { generation, total_files, total_matches, truncated }`, `WorkspaceReplaceFinished { generation, replaced_files, skipped_conflicts, errors }`.

---

## 4. Consequências e Trade-offs

- **Zero novas crates no `Cargo.lock`:** `regex-automata` (`0.4.19`) e `globset` (`0.4.22`) já são dependências transitivas resolvidas de `ignore` / `tree-sitter` — promovê-las para `[workspace.dependencies]` não adiciona nenhum pacote ao grafo nem aumenta o tempo de build.
- **Segurança multi-plataforma sem `rfd`/`ashpd`/`zbus`:** evita `dlopen` opaco, evita deadlocks STA/AppKit e mantém controle determinístico sobre timeouts e degradação para `PathPicker`.
- **Confiabilidade de dados:** `KODASESS v1` + sidecar `.lock`, `FileFingerprint` (112 B) e reload reversível via `imara-diff` eliminam perda silenciosa de edições ou corrupção de sessão em uso concorrente.
