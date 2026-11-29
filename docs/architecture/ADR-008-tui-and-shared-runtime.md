# ADR-008: Runtime Compartilhado (`koda-runtime`) e Frontend Terminal Nativo (`koda-tui`)

- **Status:** Aceito
- **Data:** 2026-11-29
- **Escopo:** `Cargo.toml`, `crates/koda-runtime`, `crates/koda-tui`, `crates/koda-app`
- **Pré-requisitos:** [ADR-001](ADR-001-text-engine-core.md) (`koda-text`), [ADR-002](ADR-002-core-and-gpu-render.md) (`koda-core`, `koda-render`, `koda-app`), [ADR-006](ADR-006-git-folding-filetree.md) (`koda-git`, `FoldMap`, `FileTreeState`) e [ADR-007](ADR-007-lean-uri-and-dependency-hygiene.md) (higiene de dependências pré-TUI)

---

## 1. Contexto e Objetivos

Após a conclusão da Fase 6A e da limpeza de dependências do ADR-007, o `koda-edit` possui um núcleo editorial 100% síncrono e headless (`koda-core`) com pipeline completo de edição, LSP, plugins, Git e árvore de arquivos. Para atender fluxos em SSH, containers, sessões `tmux`/Neovim-like e ambientes sem servidor gráfico, a **Fase 6B** introduz um frontend terminal nativo (**`crates/koda-tui`**) compartilhando toda a infraestrutura de workers OS com o frontend desktop (`crates/koda-app`) por meio de um novo crate dedicado: **`crates/koda-runtime`**.

Metas não negociáveis da Fase 6B:

1. **Reuso total sem duplicação:** os **11 workers OS** (`io`, `watcher`, `search`, `syntax`, `picker`, `lsp`, `ws-edit`, `format`, `plugin`, `git`, `file-tree`) saem de `koda-app` para `koda-runtime`, mantendo `koda-core` 100% síncrono, determinístico e livre de I/O, threads ou dependências de UI.
2. **Binário TUI ultraleve (`< 6–8 MiB` release):** zero `winit`, zero `wgpu`, zero pilha de fontes (`fontique`/`harfrust`/`skrifa`), zero `arboard`, e com as features `wasm-plugins` (`wasmi`) e `desktop-trash` (`trash`) **desabilitadas por padrão** em `koda-tui`.
3. **0% de uso de CPU em repouso:** nenhum polling periódico (`poll(16ms)` ou ticks constantes); bloqueio infinito por I/O/canal no loop principal com despertar coalescido via `WakeSignal`.
4. **0 alocações por frame em regime permanente:** grade dupla de células (`Cell` = 24 bytes `Copy`) com diff incremental e buffer de saída reaproveitado entre frames.
5. **Segurança e robustez de terminal real:** sondagem determinística com deadline rígido, tratamento de armadilhas POSIX/macOS/Windows e teardown blindado mesmo sob `panic = "abort"` e sinais fatais.

---

## 2. Topologia Atualizada do Workspace

O grafo de dependências mantém-se um DAG acíclico estrito. `koda-core` continua isolado na base da camada de aplicação, enquanto `koda-runtime` consolida os workers headless consumidos tanto por `koda-app` (GPU/desktop) quanto por `koda-tui` (TTY/terminal):

```text
          ┌───────────────────────────────────┐        ┌───────────────────────────────────┐
          │          koda-app (`koda`)        │        │       koda-tui (`koda-tui`)       │
          │  winit 0.30, arboard,             │        │  termina 0.4.0 (TtyBackend),      │
          │  default: wasm-plugins,           │        │  Cell (24 B), OSC 52,             │
          │           desktop-trash           │        │  default: sem wasm/trash          │
          └─────────┬───────────────┬─────────┘        └─────────┬───────────────┬─────────┘
                    │               │                            │               │
                    ▼               │                            │               │
          ┌─────────────────┐       │                            │               │
          │   koda-render   │       │                            │               │
          │ wgpu 2 DC + SDF │       │                            │               │
          └────────┬────────┘       ▼                            ▼               │
                   │      ┌───────────────────────────────────────────────┐      │
                   │      │                 koda-runtime                  │      │
                   │      │ 11 workers OS (io, watcher, search, syntax,   │      │
                   │      │ picker, lsp, ws-edit, format, plugin, git,    │      │
                   │      │ file-tree), WakeSignal (CoalescedWaker),      │      │
                   │      │ ClipboardPort, notify, ignore                 │      │
                   │      └──┬──────┬───────┬──────┬──────┬──────┬──────┬─┘      │
                   │         │      │       │      │      │      │      │        │
                   ▼         ▼      ▼       ▼      ▼      ▼      ▼      ▼        ▼
             ┌─────────────────┐ ┌──────┐ ┌────┐ ┌─────┐ ┌───────┐ ┌───────────┐
             │    koda-core    │ │koda- │ │koda│ │koda-│ │koda-  │ │ koda-git  │
             │ 100% síncrono   │ │syntax│ │-lsp│ │plugn│ │text   │ │imara-diff │
             └────────┬────────┘ └──┬───┘ └─┬──┘ └──┬──┘ └───────┘ └─────┬─────┘
                      │             │       │       │        ▲           │
                      └─────────────┴───────┴───────┴────────┴───────────┘
```

---

## 3. Decisões Arquiteturais

### 3.1. Fronteira `koda-runtime`

- **Extração dos 11 workers OS:** `io`, `watcher`, `search`, `syntax`, `picker`, `lsp`, `ws-edit`, `format`, `plugin`, `git` e `file-tree` passam a residir exclusivamente em `crates/koda-runtime`, operando sobre `std::thread` + `crossbeam-channel` + `BufferSnapshot` (`Arc`).
- **Desacoplamento de despertar (`WakeSignal` / `CoalescedWaker`):**
  - Substitui o acoplamento direto a `winit::event_loop::EventLoopProxy` por uma trait/contrato `WakeSignal` combinada a um `CoalescedWaker` baseado em `Arc<AtomicBool>` com ordenação `SeqCst` (`swap(true)` ao publicar; `store(false)` antes de drenar).
  - Em `koda-app`, o backend de `WakeSignal` encaminha para `EventLoopProxy<WakeUp>`.
  - Em `koda-tui`, o backend de `WakeSignal` escreve 1 byte em um *self-pipe* / `eventfd` (Unix) ou sinaliza um `HANDLE` / `SetEvent` (Windows) monitorado pelo multiplexador de eventos do terminal.
- **Abstração de área de transferência (`ClipboardPort`):**
  - `koda-runtime` e o executor de efeitos não dependem de `arboard` nem de sequências de terminal.
  - A UI injeta uma implementação de `ClipboardPort` (`arboard` em `koda-app`; escrita OSC 52 + colagem via *Bracketed Paste* em `koda-tui`).
- **Controle estrito de peso em features:**
  - `koda-runtime` define `wasm-plugins = ["koda-plugin/wasm-plugins"]` e `desktop-trash = ["dep:trash"]` como features opt-in (**desabilitadas por padrão** em `koda-runtime` e `koda-tui`, habilitadas por padrão em `koda-app`).
  - Quando `desktop-trash` está desabilitado, solicitações de envio para lixeira falham de forma explícita e segura (*fail-closed*), sem converter em exclusão permanente silenciosa.

---

### 3.2. Backend TTY e Probing Seguro (`termina 0.4.0` + `TtyBackend`)

- **Encapsulamento obrigatório atrás de `TtyBackend`:**
  - Toda interação com o terminal nativo é isolada atrás da trait `TtyBackend`, implementada sobre **`termina = "0.4.0"`**.
  - É **estritamente proibido** depender de `crossterm`, `ratatui` ou `termwiz` no workspace.
- **Sondagem de capacidades no startup (sem vazamento no loop principal):**
  - Na inicialização, antes de entrar no loop interativo, o TUI executa sondagem de capacidades:
    - **Kitty Keyboard Protocol:** `CSI ? u`
    - **Synchronized Output e Grapheme Clustering (`DECRQM`):** `CSI ? 2026 $ p` e `CSI ? 2027 $ p`
    - **Identificação e fallback seguro:** `XTVERSION` (`CSI > q`) seguido obrigatoriamente de uma **sentinela `CSI c` (Primary DA)** para encerrar a leitura imediatamente assim que o terminal responder à sentinela, evitando esperar o timeout completo quando o terminal não suporta `XTVERSION` ou Kitty.
  - **Parser local descartável:** toda a sondagem lê respostas em um `termina::Parser` **local e descartável**, drenando bytes até atingir o estado `ground` (evitando respostas parciais cortadas no meio de uma sequência CSI/DCS).
  - **Deadlines rígidos:** **150 ms** em sessões locais e **400 ms** quando detectada sessão remota (`SSH_CONNECTION` / `SSH_TTY` / `SSH_CLIENT`). Ao estourar o deadline ou receber `CSI c`, assume fallback conservador seguro sem travar o startup.

---

### 3.3. Loop de Eventos com 0% CPU em Repouso e Armadilhas de SO

- **Zero polling periódico:** proibido qualquer loop baseado em `poll(16ms)` ou timers contínuos. Em repouso absoluto (cursor sólido após timeout de inatividade ou sem animações pendentes), o loop principal bloqueia com **timeout infinito**, consumindo **0% de CPU**.
- **Multiplexação de I/O nativa por plataforma (evitando armadilhas de kernel):**
  - **macOS (`/dev/tty`):** `poll(2)` e `kqueue(2)` retornam `EINVAL` para descritores de dispositivos TTY abertos via `/dev/tty` em versões do XNU/macOS. Portanto, no macOS deve-se utilizar **`select(2)`** sobre o par `(tty_fd, wake_read_fd)`.
  - **Linux e BSDs:** utilizar **`poll(2)`** sobre `(tty_fd, wake_read_fd, signal_pipe_fd)` (sem necessidade de `select` e sem o limite `FD_SETSIZE = 1024`).
  - **Windows:** utilizar **`WaitForMultipleObjects`** aguardando simultaneamente o *Console Input Handle* e o *Event Handle* do `WakeSignal` (além de evento de resize/console buffer).
- **Resiliência de descritores (`O_NONBLOCK` e `BrokenPipe`):**
  - Processos pai ou multiplexadores podem deixar `O_NONBLOCK` ativo em `stdout`/`stderr` (descritor compartilhado). Ao escrever frames, tratar `ErrorKind::WouldBlock` drenando/aguardando prontidão de escrita (ou limpando/restaurando flags com segurança apenas quando necessário) sem descartar bytes no meio de uma sequência ANSI.
  - Tratar `ErrorKind::BrokenPipe` como encerramento limpo de saída sem jamais causar pânico.

---

### 3.4. Teardown Blindado Sob `panic = "abort"`

Como `[profile.release]` utiliza `panic = "abort"` (ADR-007), destrutores de pilha (`Drop`) **não** executam durante um pânico em release, e sinais fatais (`SIGTERM`, `SIGINT`, `SIGHUP`, `SIGQUIT`) ou eventos de fechamento de console no Windows interromperiam o processo deixando o terminal preso em raw mode, alternate screen ou teclado Kitty ativo.

- **Função única idempotente `restore_terminal_raw()`:**
  - Protegida por `AtomicBool` (`compare_exchange(false, true, SeqCst)` ou flag específica de estado ativo) para garantir execução única ou idempotente sem alocação de heap.
  - Instalada simultaneamente em quatro pontos:
    1. `TerminalGuard::drop` (saída normal ou `unwind` em debug/testes).
    2. `std::panic::set_hook` (executado *antes* do abort sob `panic = "abort"`).
    3. Handlers de sinais POSIX (`SIGINT`, `SIGTERM`, `SIGHUP`, `SIGQUIT`, e restauração em `SIGTSTP`/`SIGCONT`): estritamente ***async-signal-safe***, utilizando **exclusivamente `libc::write` e `libc::tcsetattr`** sobre o fd armazenado em `AtomicI32` — **nunca `ioctl`, `println!`, `Mutex` ou alocações**.
    4. `SetConsoleCtrlHandler` no Windows (`CTRL_C_EVENT`, `CTRL_BREAK_EVENT`, `CTRL_CLOSE_EVENT`).
- **Ordem obrigatória das sequências de restauração:**
  1. `CSI ? 2026 l` — encerra qualquer *Synchronized Output* aberto para o terminal voltar a atualizar imediatamente.
  2. `CSI < u` — desempilha o modo Kitty Keyboard **obrigatoriamente antes** de sair da *alternate screen* (pois muitos terminais mantêm pilhas distintas por tela principal vs. alternativa).
  3. `CSI > 4 ; 0 m` — desativa `modifyOtherKeys` (xterm).
  4. Reset de modos auxiliares: *Bracketed Paste* (`CSI ? 2004 l`), *Focus Events* (`CSI ? 1004 l`) e *Mouse Tracking* (`CSI ? 1006 l` / `CSI ? 1003 l` / `CSI ? 1002 l` / `CSI ? 1000 l`).
  5. `CSI 0 SP q` — restaura o estilo padrão do cursor configurado pelo usuário (**nunca** `CSI 2 SP q`, que forçaria bloco fixo ignorando a preferência do usuário).
  6. `CSI ? 25 h` — torna o cursor visível novamente.
  7. `CSI ? 1049 l` — retorna da *alternate screen* para o buffer principal do terminal.
  8. Restaura `termios` original (Unix) / Console Mode original (Windows).

---

### 3.5. Fidelidade Visual em Células (`Cell` 24 B `Copy`)

Para atingir **0 alocações por frame** e cache locality no diff entre o buffer atual e o anterior:

- **Contrato de layout `Cell` (24 bytes `Copy`):**
  ```rust
  const _: () = assert!(core::mem::size_of::<Cell>() == 24);
  ```
  Cada célula armazena o conteúdo textual inline (para grafemas simples/BMP ou índice curto em arena de frame/cache para grafemas complexos), cores `fg`/`bg`/sublinhado compactadas, atributos SGR e flags de controle (`CONTINUATION`, `WIDE`, `COMPLEX_GRAPHEME`, `UNDERCURL`).
- **Regras estritas de largura e grafemas:**
  - **Células `CONTINUATION`:** ao sobrescrever metade de um caractere largo (CJK/emoji), limpar explicitamente a célula parceira (`CONTINUATION` ou líder anterior) com espaço antes de emitir o diff, prevenindo artefatos fantasmas.
  - **`U+FF9E` e `U+FF9F`:** marcas sonoras katakana *halfwidth* (`ﾞ`, `ﾟ`) devem ter largura **`1`** (corrigindo divergências históricas de tabelas Unicode em terminais).
  - **Teto de 2 células por grafema:** nenhum grafema pode avançar o cursor lógico mais que 2 colunas no grid.
  - **`CUP` forçado após `COMPLEX_GRAPHEME`:** após emitir qualquer grafema multi-codepoint / ZWJ / variation selector cujo avanço real de coluna varie entre emuladores de terminal, emitir obrigatoriamente posicionamento absoluto `CUP` (`CSI row ; col H`) antes da próxima célula visível para impedir dessincronização horizontal de toda a linha.
- **Undercurls de diagnósticos LSP:**
  - Quando o terminal suportar SGR estendido, emitir no formato exato:
    - Estilo undercurl: `CSI 4:3 m`
    - Cor do sublinhado (atenção aos **dois pontos duplos** `::` antes do R): `CSI 58:2::R:G:B m`
  - Fallback para terminais sem suporte a sublinhado colorido/ondulado: `CSI 4 m` (sublinhado simples).

---

### 3.6. Clipboard OSC 52 e Colagem Segura

- **OSC 52 apenas para escrita:**
  - Leitura via OSC 52 é frequentemente bloqueada por terminais modernos por segurança e introduz latência/dessincronização assíncrona no protocolo. Portanto, o TUI usa OSC 52 **exclusivamente para copiar** (`SetClipboard`), respeitando o teto de **74.984 bytes** (payload Base64 dentro do limite seguro de 100.000 bytes da especificação OSC 52 / tmux) e suporte configurável a *passthrough* `tmux` (`\x1bPtmux;\x1b...\x1b\\`).
- **Colagem via Bracketed Paste (`CSI ? 2004 h`):**
  - Toda colagem do usuário entra encapsulada entre `ESC [ 200 ~` e `ESC [ 201 ~`, com **timeout rígido** de recuperação caso a sequência final `201~` seja perdida em queda parcial de conexão, evitando travamento infinito em modo de colagem.

---

## 4. Consequências

- **Positivas:**
  - Arquitetura única de workers OS (`koda-runtime`) sem duplicação de código entre desktop (`koda-app`) e terminal (`koda-tui`).
  - Binário `koda-tui` enxuto (`< 6–8 MiB`), sem GPU, sem fontes de sistema e sem `wasmi`/`trash` no build padrão.
  - Zero polling em idle e zero alocações no render loop de células.
  - Teardown determinístico à prova de `panic = "abort"` e sinais POSIX/Windows.
- **Trade-offs aceitos:**
  - `koda-tui` exige um terminal compatível com ANSI/VT100 moderno (e degrada graciosamente em terminais sem Kitty Keyboard, DECRQM 2026/2027 ou undercurl `4:3`).
  - Plugins Wasm (`wasmi`) e exclusão para lixeira do SO (`trash`) ficam fora do build padrão do `koda-tui` (disponíveis apenas via opt-in explícito de features), mantendo extensões declarativas (`plugin.toml`), `stdio`, LSP, Git e Tree-sitter nativos intactos.
