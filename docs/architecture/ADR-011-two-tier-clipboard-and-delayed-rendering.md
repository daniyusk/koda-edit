# ADR-011: Área de Transferência (`Clipboard`) em Duas Camadas, Delayed Rendering e Streaming por Plataforma

- **Status:** Aceito
- **Data:** 2026-11-30
- **Escopo:** `crates/koda-core`, `crates/koda-runtime`, `crates/koda-app`, `crates/koda-tui`
- **Pré-requisitos:** [ADR-001](ADR-001-text-engine-core.md) (`BufferSnapshot` CoW e bypass de LRU), [ADR-008](ADR-008-tui-and-shared-runtime.md) (`koda-runtime`, `ClipboardPort` e `koda-tui`), [ADR-010](ADR-010-cow-history-aead-spill-and-wal.md) (`apply_bulk_single_pass` e `TextSummary`)

---

## 1. Contexto e Problemas Diagnosticados

O modelo anterior de clipboard (`CoreEffect::SetClipboard(String)` + `ClipboardPort::set_text(&str)` síncrono sobre `arboard` / `Osc52Clipboard`) falhava em três dimensões críticas de escala e latência:

1. **Corte silencioso de `16 MiB` (`MAX_CLIPBOARD_BYTES`):** `EditorCore::extract_active_selection_text` retornava `None` sem qualquer feedback acima de `16 MiB`, ignorando silenciosamente `Action::Copy` e abortando silenciosamente `Action::Cut`.
2. **Picos de memória e bloqueio da UI thread (`winit`):** copiar seleções de até `16 MiB` materializava uma `String` contígua no core, movia-a para o loop `winit` e executava conversão síncrona UTF-8 → UTF-16 via `arboard` na thread de eventos (~48 MiB de pico no Windows + travamento de frame).
3. **Retenção permanente no TUI e limitações de SSH:** `Osc52Clipboard::set_text` mantinha cópia ilimitada em `self.last_copied: String` sem encolher a capacidade, além de não aproveitar clipboard nativo local nem negociação moderna sobre SSH (`OSC 5522`).

---

## 2. Decisões Arquiteturais

### 2.1. Camada 1 — Clipboard Interno Zero-Copy (`koda-core`)

`koda-core` substitui o corte rígido de `16 MiB` por uma representação em dois formatos (`ClipboardPayload`):

```rust
pub enum ClipboardPayload {
    /// Textos curtos (<= 4 KiB) inlineados sem reter snapshot.
    Inline(CompactString),
    /// Captura O(1) via nós CoW da B+ Tree, sem materialização contígua.
    SnapshotSlice {
        snapshot: BufferSnapshot,
        ranges: SmallVec<[ByteRange<usize>; 1]>, // ou inline-1 equivalente sem dependência extra
        total_bytes: u64,
        os_seq_token: u64,
    },
}
```

- **Captura `Ctrl+C` / `Ctrl+X` em $O(1)$:**
  - Para seleções `<= 4 KiB`, grava `ClipboardPayload::Inline(CompactString)` diretamente.
  - Para seleções `> 4 KiB` (inclusive centenas de megabytes em arquivos Tier 2), captura `ClipboardPayload::SnapshotSlice` clonando apenas o `Arc` do `BufferSnapshot` e os intervalos selecionados — **zero alocação de `String`**, **zero bloqueio de I/O** e **sem limite artificial de `16 MiB`**.
  - `Action::Cut` agora sempre funciona de forma consistente em qualquer tamanho de seleção.
- **Colagem `Ctrl+V` em $O(1)$ com detecção externa:**
  - Antes de solicitar leitura ao SO, o host verifica em $O(1)$ se o clipboard externo foi alterado desde o `os_seq_token` registrado:
    - **Windows:** `GetClipboardSequenceNumber()` (sem `OpenClipboard`).
    - **macOS:** `NSPasteboard.changeCount`.
    - **Linux:** notificação de perda de propriedade (`cancelled` no Wayland / `SelectionClear` no X11).
  - Se o clipboard externo **não** mudou, `koda-core` cola diretamente a partir do `ClipboardPayload::SnapshotSlice` interno usando **`apply_bulk_single_pass`**, compartilhando nós `Arc<LeafNode>` / `FilePiece` CoW sem alocar nenhuma `String` intermediária.
  - Se o clipboard externo mudou, solicita o payload ao provedor da Camada 2 (`ClipboardPort` reativa).

---

### 2.2. Camada 2 — `ClipboardPort` Reativa e Provedores Nativos Preguiçosos / Streaming

A trait `ClipboardPort` deixa de exigir materialização síncrona de `&str` na thread principal e passa a aceitar `ClipboardPayload` + consultas de `sequence_token() -> u64`, além de reportar avisos não bloqueantes para a status bar quando limites do SO ou terminal são atingidos.

O caminho de texto do `arboard` é substituído por provedores nativos enxutos por plataforma:

#### Windows (`windows-sys 0.61`)
- **Thread dedicada com janela `HWND_MESSAGE`:** todo IPC Win32 (`OpenClipboard`, `SetClipboardData`, loop `GetMessageW`) roda fora da thread principal `winit`.
- **Limiar imediato vs. Delayed Rendering:**
  - `total_bytes <= 256 KiB`: conversão rápida e `SetClipboardData(CF_UNICODETEXT, hmem)` imediato.
  - `total_bytes > 256 KiB`: registra `SetClipboardData(CF_UNICODETEXT, NULL)` (*Delayed Rendering*) retendo apenas o `ClipboardPayload::SnapshotSlice` na thread do clipboard.
- **Renderização sob demanda (`WM_RENDERFORMAT`):**
  - Quando outro aplicativo solicita o texto, usa `utf16_units` já calculados em `TextSummary` (ou soma exata dos slices via leitura com bypass de LRU) para executar um **único `GlobalAlloc(GMEM_MOVEABLE, ...)`** com o tamanho exato em UTF-16 + NUL, preenchendo em streaming por blocos de `64 KiB`.
  - **Teto configurável de exportação para SO** (padrão **`128 MiB`**): acima do teto, preserva o clipboard interno zero-copy e emite aviso explícito na status bar ao usuário.
- **Privacidade e controle de histórico do SO:**
  - Em payloads grandes ou sensíveis, publica os formatos padrão do Windows:
    - `ExcludeClipboardContentFromMonitorProcessing`
    - `CanIncludeInClipboardHistory = 0` (`DWORD(0)`)
    - `CanUploadToCloudClipboard = 0` (`DWORD(0)`)
- **Encerramento seguro (`WM_RENDERALLFORMATS`):**
  - Executa guarda dupla verificando `GetClipboardOwner() == hwnd_msg` antes de materializar, e materializa no encerramento exclusivamente quando `total_bytes <= 16 MiB` (evitando travar o fechamento do editor ao copiar centenas de megabytes).

#### Linux (`wayland-client` + `x11rb`)
- **Wayland:** suporta na ordem de prioridade `ext-data-control-v1`, `wlr-data-control` e `wl_data_device` padrão.
  - Atende eventos `send(mime_type, fd)` em thread dedicada fazendo **streaming em blocos de `64 KiB` com bypass de LRU** direto no `fd` da pipe (evitando `SIGPIPE` / tratando `EPIPE` limpo se o consumidor fechar).
  - Anuncia `x-kde-passwordMangagerHint` (`"secret"`) para payloads grandes/sensíveis quando suportado pelo compositor/gerenciador de clipboard.
  - Recebe evento `cancelled` para invalidar o `os_seq_token` em $O(1)$.
- **X11 (`x11rb`):**
  - Thread dedicada detentora da seleção `CLIPBOARD`.
  - `total_bytes <= 256 KiB`: resposta direta em `SelectionRequest`.
  - `total_bytes > 256 KiB`: protocolo **`INCR`** em chunks de **`256 KiB`** lidos em streaming (bypass LRU) até o teto configurável.
  - Recebe evento `SelectionClear` para invalidar o `os_seq_token` em $O(1)$.

#### macOS (`objc2-app-kit`)
- **Limiar imediato vs. Promised Data:**
  - `total_bytes <= 256 KiB`: gravação imediata em `NSPasteboard.generalPasteboard`.
  - `total_bytes > 256 KiB`: registra um `NSPasteboardItemDataProvider` (até teto configurável padrão **`128 MiB`**, com aviso na status bar acima do limite).
- **Privacidade e escopo:**
  - Publica `NSPasteboardContentsCurrentHostOnly` e o tipo marcador `org.nspasteboard.TransientType` para payloads grandes/sensíveis (impedindo sincronização Universal Clipboard / gravação em gerenciadores de histórico).
- **Prevenção de deadlock de 30 s no encerramento:**
  - Antes de `terminate:` (ou no `Drop` do provedor ao fechar o app), invoca explicitamente `clearContents()` caso ainda seja proprietário de dados prometidos grandes, evitando o travamento conhecido de 30 s do `CFPasteboardResolveAllPromisedData`.

#### Terminal (`koda-tui`)
- **Fim da retenção de `16 MiB`:** remover integralmente o campo `Osc52Clipboard::last_copied` (a colagem interna zero-copy agora é atendida pela Camada 1 no `koda-core`, sem duplicar buffers na casca TUI).
- **Sessão local (sem `SSH_CONNECTION`/`SSH_TTY`/`SSH_CLIENT`):** utiliza o provedor nativo da plataforma (Camada 2) diretamente, oferecendo clipboard de alta capacidade sem depender do emulador de terminal.
- **Sessão remota via SSH:**
  - Na sondagem de startup (`probe.rs`), incluir a consulta **`DECRQM CSI ? 5522 $ p`** (junto aos probes existentes dentro do mesmo deadline rígido de `400 ms` SSH).
  - Se o terminal suportar **OSC 5522**, transmitir em *chunking* OSC 5522 com teto configurável de **`4–8 MiB`**.
  - Caso contrário, fallback para **OSC 52** com teto **`tui.osc52_max_bytes = 74_984`**.
  - **Modo `tmux`:** quando detectado `tmux` com `set-clipboard on`, emitir OSC 52 em modo puro (sem envelope DCS `tmux;` desnecessário), preservando override explícito via configuração.
  - Sempre que a seleção exceder o teto do protocolo de saída (`OSC 5522` ou `OSC 52`), preservar a cópia interna completa na Camada 1 e exibir aviso claro na status bar informando o limite do terminal remoto.

---

## 3. Disciplina de `unsafe` e Isolamento de FFI

- Como `koda-app/src/main.rs` declara `#![forbid(unsafe_code)]`, o código FFI mínimo necessário para os provedores nativos Win32 (`windows-sys 0.61`) e macOS (`objc2-app-kit`) deve ser isolado em um módulo dedicado (alterando `koda-app` para `#![deny(unsafe_code)]` com `#[allow(unsafe_code)]` restrito exclusivamente aos arquivos de FFI de clipboard — ou em módulo compartilhado de plataforma reutilizado por `koda-app` e `koda-tui` local), com comentários `// SAFETY:` obrigatórios em cada bloco `unsafe` (`clippy::undocumented_unsafe_blocks = "deny"`).
- `koda-core` e `koda-text` permanecem 100% livres de FFI de clipboard e 100% síncronos.

---

## 4. Consequências e Trade-offs

- **Latência de `Ctrl+C` em 915 MiB:** cai de falha silenciosa / >50 ms de bloqueio para **`< 10 µs` (`O(1)`)** sem alocar a seleção na heap.
- **Zero regressão de RSS no `koda-tui`:** eliminar `last_copied` remove o vazamento permanente de 16 MiB e preserva o teto de `Peak Working Set <= 16 MiB` em 30M linhas.
- **Remoção do `arboard` no caminho de texto:** reduz dependências transitivas opacas e dá controle determinístico sobre threading, privacidade do SO, limites de memória e encerramento limpo.
