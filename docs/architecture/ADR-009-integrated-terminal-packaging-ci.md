# ADR-009: Terminal Integrado (`koda-term`), Gramáticas Offline, Crash Reporter Privacy-First e Empacotamento/CI

- **Status:** Aceito
- **Data:** 2026-11-30
- **Escopo:** `Cargo.toml`, `crates/koda-core`, `crates/koda-term`, `crates/koda-tui`, `crates/koda-syntax`, `crates/koda-runtime`, `crates/koda-app`, empacotamento e CI multiplataforma
- **Pré-requisitos:** [ADR-002](ADR-002-core-and-gpu-render.md) (`koda-core`, `koda-render`, `koda-app`), [ADR-003](ADR-003-marks-search-syntax.md) (`koda-syntax` e `libloading`), [ADR-005](ADR-005-plugin-ecosystem-and-formatting.md) (extensões declarativas e confiança), [ADR-007](ADR-007-lean-uri-and-dependency-hygiene.md) (`[profile.release]` com `panic = "abort"` e higiene de dependências) e [ADR-008](ADR-008-tui-and-shared-runtime.md) (`koda-runtime`, `koda-tui` e célula de 24 B)

---

## 1. Contexto e Objetivos

Com a consolidação do editor headless (`koda-core`), do runtime compartilhado (`koda-runtime`), da interface GPU (`koda-render` + `koda-app`) e do frontend terminal nativo (`koda-tui`), a **Fase 6C** fecha a entrega de produto multiplataforma do `koda-edit` em quatro frentes integradas:

1. **Terminal integrado nativo (`crates/koda-term`):** emulador VT headless e gerenciador direto de PTY do sistema operacional sem dependências pesadas (`portable-pty` ou `alacritty_terminal`), compartilhando a célula de 24 bytes (`ScreenCell`) com `koda-tui` via `koda-core::cell`.
2. **Distribuição enxuta e rápida (`[profile.dist]`):** perfil de build dedicado para releases multiplataforma combinando compactação global (`opt-level = "s"`, `lto = "fat"`) com velocidade máxima nos hot paths (`opt-level = 3` em crates críticos).
3. **7 pacotes declarativos de linguagem offline com verificação criptográfica:** gramáticas nativas + queries `.scm` empacotadas para funcionamento 100% offline, validadas obrigatoriamente por SHA-256 antes do carregamento dinâmico via `libloading` e compatíveis com o piso `glibc 2.28` no Linux.
4. **Crash reporter local privacy-first e pipeline de CI/empacotamento:** captura determinística de falhas compatível com `panic = "abort"`, gravando apenas metadados técnicos e endereços relativos localmente em `$DATA_DIR/koda/crashes/` (`0o600`), sem rede, sem buffers e sem caminhos de projeto.

---

## 2. Topologia Atualizada do Workspace

O grafo de dependências permanece um DAG acíclico estrito. `ScreenCell` e `PackedColor` são promovidos para `koda-core::cell`, eliminando duplicação entre `koda-tui` e `koda-term`. `koda-term` depende apenas de `koda-core`, `koda-text`, `vte` e primitivas de PTY do SO (`rustix` / `windows-sys`):

```text
          ┌───────────────────────────────────┐        ┌───────────────────────────────────┐
          │          koda-app (`koda`)        │        │       koda-tui (`koda-tui`)       │
          └─────────┬───────────────┬─────────┘        └─────────┬───────────────┬─────────┘
                    │               │                            │               │
                    ▼               │                            │               │
          ┌─────────────────┐       ▼                            ▼               │
          │   koda-render   │     ┌───────────────────────────────────────┐      │
          └────────┬────────┘     │             koda-runtime              │      │
                   │              │  workers OS + orquestração PTY/term   │      │
                   │              └──┬─────────┬────────┬────────┬────────┘      │
                   │                 │         │        │        │               │
                   │                 ▼         │        │        │               │
                   │         ┌───────────────┐ │        │        │               │
                   │         │   koda-term   │ │        │        │               │
                   │         │ vte 0.15.0    │ │        │        │               │
                   │         │ rustix/ConPTY │ │        │        │               │
                   │         └───────┬───────┘ │        │        │               │
                   │                 │         │        │        │               │
                   ▼                 ▼         ▼        ▼        ▼               ▼
             ┌────────────────────────────────────┐  ┌──────┐ ┌────┐ ┌─────┐ ┌───────┐
             │             koda-core              │  │koda- │ │koda│ │koda-│ │koda-  │
             │  ScreenCell (24 B), PackedColor,   │  │syntax│ │-lsp│ │plugn│ │text   │
             │  FocusTarget::Terminal / CopyMode  │  └──────┘ └────┘ └─────┘ └───────┘
             └────────────────────────────────────┘
```

---

## 3. Decisões Arquiteturais

### 3.1. Promoção de `ScreenCell` (24 B `Copy`) e `PackedColor` para `koda-core::cell`

- **Fonte única de verdade:** `PackedColor`, `CellFlags`, `CellStyle` e `ScreenCell` passam a residir em `crates/koda-core/src/cell.rs`, mantendo exatamente o contrato de tamanho em tempo de compilação:
  ```rust
  const _: () = assert!(std::mem::size_of::<ScreenCell>() == 24);
  ```
- **Reuso sem duplicação:** tanto `koda-tui::render::CellGrid` quanto a grade em memória de `koda-term` consomem `koda_core::ScreenCell` e `koda_core::PackedColor` diretamente, preservando o layout `Copy` de 24 bytes e o armazenamento inline de até 8 bytes UTF-8 com arena de overflow para grafemas compostos.

---

### 3.2. Emulador de Terminal e PTY Nativo (`crates/koda-term`)

#### Parser VT e Abstração `TermEngine`
- **Parser `vte = "0.15.0"`:** configurado estritamente com `default-features = false, features = ["std"]` para garantir zero crates transitivos novos no grafo de build.
- **Encapsulamento atrás de `TermEngine`:** toda a máquina de estado VT (grade ativa, *alternate screen*, scrollback aparado, modos DECSET/DECRST, paleta SGR, cursor, `OSC 7` / `OSC 8` / `OSC 133`) fica encapsulada atrás da trait `TermEngine`, permitindo testes unitários determinísticos sem PTY real e eventual troca ou instrumentação de backend.
- **Teto rígido de scrollback:** o histórico de linhas roladas fora da tela visível opera em anel limitado estritamente em bytes (`max_scrollback_bytes = 8 MiB` por padrão), aparando linhas mais antigas assim que o orçamento é atingido para evitar crescimento ilimitado de RAM diante de comandos verbosos (`find /`, logs infinitos).
- **Proibição de wrappers pesados:** é estritamente proibido depender de `portable-pty` ou `alacritty_terminal`.

#### Invariantes de PTY no Windows (ConPTY via `windows-sys`)
Para eliminar deadlocks no encerramento e evitar processos filhos órfãos no Windows:
1. **Sem herança de cursor:** jamais passar a flag `PSEUDOCONSOLE_INHERIT_CURSOR` em `CreatePseudoConsole`, prevenindo bloqueios síncronos de consulta de posição de cursor durante a inicialização.
2. **Fechamento imediato dos handles do lado ConPTY:** logo após `CreatePseudoConsole` retornar `S_OK`, fechar imediatamente `pty_in_read` e `pty_out_write` no processo pai; manter qualquer uma dessas pontas aberta impede a entrega de `EOF` ao pipe de leitura quando o shell termina.
3. **Criação suspensa + Job Object antes de resumir:** spawnar o shell filho com `CREATE_SUSPENDED` e associar o handle do processo a um `Job Object` configurado com `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` **antes** de chamar `ResumeThread`, garantindo que toda a árvore de subprocessos seja encerrada se o editor abortar.
4. **Sondagem dinâmica de `ReleasePseudoConsole`:** usar `GetProcAddress` em `kernel32.dll` para resolver `ReleasePseudoConsole` quando disponível em versões modernas do Windows antes de `ClosePseudoConsole`, evitando o deadlock clássico de drenagem do pipe de saída do ConPTY.

#### Invariantes de PTY no Unix (`rustix`)
1. **Sessão e terminal controlador no `pre_exec`:** criar o par PTY via `rustix`, abrir o lado slave, chamar `setsid()` e `ioctl(TIOCSCTTY)` para atribuir o terminal controlador ao processo filho.
2. **Restauração de sinais padrão no `pre_exec`:** redefinir `SIGPIPE`, `SIGINT`, `SIGQUIT`, `SIGTERM`, `SIGTSTP`, `SIGTTIN`, `SIGTTOU` para `SIG_DFL` e limpar a máscara de sinais (`sigprocmask`) antes do `exec`, impedindo que o shell herde sinais ignorados ou mascarados pelo editor.
3. **Encerramento em grupo de processos:** encerrar a sessão enviando `killpg(-pgid, SIGHUP)`, aguardando janela graciosa curta com fallback para `SIGKILL`, seguido obrigatoriamente de `waitpid` explícito para coletar o processo filho sem zumbis.

#### Segurança de Shell Integration, Links e Separação de Foco
- **Validação de `OSC 7` (Current Working Directory):** aceitar exclusivamente URIs no esquema `file://` cujo host seja vazio (`file:///...`), `localhost` ou exatamente igual ao hostname local da máquina. Qualquer `OSC 7` com host distinto (típico de sessões SSH remotas) é ignorado silenciosamente.
- **Allowlist de links `OSC 8`:** hiperlinks emitidos pelo terminal só podem ser abertos mediante verificação estrita do esquema na allowlist **`http`**, **`https`** ou **`mailto`**, bloqueando esquemas locais ou arbitrários (`file://`, `javascript:`, `cmd:`, etc.).
- **Separação de foco no `KeyResolver`:**
  - `FocusTarget::Terminal`: modo interativo de passthrough, encaminhando `Ctrl+C`, `Esc`, `Ctrl+D`, `Tab` e demais teclas de controle diretamente para a escrita no PTY (reservando apenas o acorde explícito do usuário para alternar foco/Copy Mode).
  - `FocusTarget::TerminalCopyMode`: modo de navegação e seleção somente-leitura sobre a grade + scrollback do terminal, permitindo mover cursor, buscar, copiar seleção e retornar ao modo PTY com `Esc`/`q`.

---

### 3.3. Perfil de Distribuição (`[profile.dist]`)

Para equilibrar tamanho de binário distribuível, tempo de inicialização, geração de símbolos destacados para diagnóstico pós-morte e desempenho máximo nos algoritmos críticos:

- **Configuração global de `[profile.dist]` (herdando de `release`):**
  - `opt-level = "s"` — reduz pressão em I-cache e tamanho do binário distribuído.
  - `lto = "fat"` e `codegen-units = 1` — otimização entre crates e eliminação de código morto global.
  - `strip = "symbols"` e `panic = "abort"` — binários finais enxutos e determinísticos.
  - `debug = "line-tables-only"` e `split-debuginfo = "packed"` — mantém tabelas de linha empacotadas para simbolização offline de crash reports sem inflar os executáveis finais.
- **Sobrescritas `opt-level = 3` nos hot paths:**
  - `koda-text`, `frizbee`, `imara-diff`, `memchr`, `vte`, `regex-automata` e `zeno` mantêm `opt-level = 3` para preservar vetorização SIMD/SWAR, busca fuzzy/substring, diff histogram/Myers, parsing VT e rasterização de glifos no máximo desempenho.

---

### 3.4. Pacotes Declarativos de Linguagem Offline e Verificação Criptográfica

- **7 pacotes declarativos offline:** distribuição padrão acompanhada de 7 pacotes declarativos de linguagem (`plugin.toml` + queries `.scm` + bibliotecas nativas Tree-sitter pré-compiladas) prontos para uso sem conexão de rede.
- **Verificação SHA-256 obrigatória pré-`dlopen`:** toda biblioteca nativa (`.dll`, `.so`, `.dylib`) referenciada por um pacote de linguagem tem seu hash **SHA-256** integralmente verificado contra o manifesto assinado/embutido **antes** de qualquer chamada a `libloading::Library::new()`. Qualquer divergência aborta o carregamento (*fail-closed*) e registra diagnóstico explícito.
- **Piso `glibc 2.28` no Linux:** os artefatos Linux (executáveis e gramáticas `.so`) são compilados visando compatibilidade binária mínima com `glibc 2.28` (Debian 10 / RHEL 8 / Ubuntu 18.04+ equivalentes), prevenindo falhas de carregamento por símbolos `GLIBC_2.32+` em ambientes corporativos e containers LTS.

---

### 3.5. Crash Reporter Local Privacy-First

O perfil de distribuição opera com `panic = "abort"`, onde `catch_unwind` e destrutores não se aplicam após um abort ou falha de hardware (`SIGSEGV`, `SIGABRT`, `SIGBUS`, `SIGILL`, `EXCEPTION_ACCESS_VIOLATION`):

- **Captura multiplataforma compatível com `panic = "abort"`:**
  - **Panic Hook (`std::panic::set_hook`):** captura localização de pânico (arquivo/linha estáticos do binário, módulo, versão) antes de restaurar o terminal (no `koda-tui`) e abortar.
  - **Unix (`sigaction` com `SA_ONSTACK`):** instala pilha alternativa dedicada via `sigaltstack` para sobreviver inclusive a *stack overflow*, usando exclusivamente chamadas *async-signal-safe* (`open`, `write`, `close`, `_exit`) dentro do handler.
  - **Windows (`SetUnhandledExceptionFilter`):** captura exceções estruturadas fatais registrando código de exceção, arquitetura e endereços relativos à imagem do módulo.
- **Contrato estrito de privacidade e armazenamento:**
  - Grava relatórios exclusivamente em `$DATA_DIR/koda/crashes/` com permissão `0o600` (somente leitura/escrita do usuário no Unix).
  - Contém **exclusivamente metadados técnicos** (versão do `koda-edit`, target triple, código de sinal/exceção, endereços relativos ao endereço base do binário para simbolização offline com o `split-debuginfo` correspondente).
  - **Proibido** gravar conteúdo de heap, registradores com dados arbitrários, conteúdo de buffers abertos, variáveis de ambiente ou caminhos completos de arquivos/projetos do usuário.
  - **Zero tráfego de rede:** nenhum envio automático ou telemetria em segundo plano; o relatório permanece 100% local até inspeção manual pelo usuário.

---

### 3.6. Empacotamento e CI Multiplataforma

- **Matriz de alvos suportados:**
  - **Linux:** `x86_64-unknown-linux-gnu` e `aarch64-unknown-linux-gnu` (piso `glibc 2.28`, empacotamento `.tar.gz` contendo `koda`, `koda-tui`, os 7 pacotes declarativos offline e checksums SHA-256).
  - **macOS:** `aarch64-apple-darwin` e `x86_64-apple-darwin` (`.tar.gz` / bundle `.app` e símbolos `.dSYM` empacotados).
  - **Windows:** `x86_64-pc-windows-msvc` (`.zip` portátil contendo `koda.exe`, `koda-tui.exe`, pacotes offline e `.pdb` separado).
- **Portões obrigatórios de CI:**
  - `cargo check --workspace --all-targets`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
  - Verificação de build em `--profile dist` e geração de manifestos SHA-256 para binários e gramáticas.

---

## 4. Consequências

- **Positivas:**
  - Compartilhamento limpo de `ScreenCell` (24 B) e `PackedColor` em `koda-core::cell`, garantindo zero duplicação entre `koda-tui` e `koda-term`.
  - Terminal integrado nativo com pegada mínima de dependências (`vte 0.15.0` sem bloat transitivo + chamadas diretas ao SO), protegido contra deadlocks de ConPTY, processos órfãos, vazamentos de memória em scrollback e ataques via `OSC 7`/`OSC 8`.
  - Binários de distribuição compactos com hot paths em `-O3`, gramáticas offline autenticadas por SHA-256 e crash reporting local compatível com `panic = "abort"` sem comprometer privacidade.
- **Trade-offs aceitos:**
  - O uso direto de `rustix` (Unix) e `windows-sys` ConPTY (Windows) exige blocos `unsafe` bem isolados e auditados em `koda-term` (cada qual documentado com `// SAFETY:`), em troca da eliminação completa de `portable-pty` / `alacritty_terminal` e de controle determinístico sobre handles, grupos de processos e deadlocks.
  - Endereços relativos nos relatórios de crash exigem os artefatos de debug empacotados (`split-debuginfo = "packed"`) do respectivo release para simbolização externa offline, priorizando privacidade total e compatibilidade com `panic = "abort"`.
