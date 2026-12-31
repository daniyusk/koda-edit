# AGENTS.md — Governança Arquitetural do `koda-edit`

Este arquivo define as regras obrigatórias para qualquer engenheiro humano ou agente de IA que criar, modificar ou revisar código neste repositório. Nenhuma conveniência local pode violar os invariantes abaixo.

---

## 1. Princípios de Engenharia

- **DRY com discernimento:** extraia lógica duplicada real, mas não crie abstrações genéricas antes da necessidade concreta.
- **Funções pequenas, arquivos coesos e SRP estrito:** cada função deve fazer uma única coisa bem definida, com fluxo claro e sem efeitos colaterais ocultos. Módulos novos ou refatorados devem ter como meta **<= 300–400 linhas** por arquivo; god-objects concentrando múltiplos domínios são proibidos.
- **Módulos profundos, zero abstrações prematuras:** esconda complexidade atrás de interfaces simples e estáveis; evite *traits*, camadas de indireção ou *crates* vazios sem consumidor real. Proibido `Box<dyn Trait>` no hot-path (`koda-core`, loop principal de `SessionDriver`, renderização).
- **Zero dependências desnecessárias:** cada nova dependência no `Cargo.toml` deve justificar seu custo de compilação, superfície de segurança e tamanho binário. Prefira `core`/`std` quando suficiente. O workspace raiz deve manter `resolver = "3"`.
- **Privacy-first por construção:** zero telemetria, zero chamadas de rede silenciosas, zero coleta de métricas externas.
- **Separação estrita de camadas (sem acoplamento reverso):**
  - `crates/koda-process` é a infraestrutura mínima compartilhada de supervisão de processos filhos (Unix `process_group(0)` / Windows `Job Object`), drenagem limitada de `stderr` e, atrás da feature opcional `jsonrpc`, framing `Content-Length` JSON-RPC 2.0 sobre `stdio`. Nunca introduza dependências de UI, GPU, `koda-text`, `koda-core` ou runtimes async dentro de `koda-process`.
  - `crates/koda-text` é uma *Text Engine* puramente headless (incluindo `MarkTree`, `FoldMap` no `DisplayMap`, `History` CoW e `BackingStore` criptografado de spill). Nunca introduza dependências de UI, sistema de janelas, GPU, fontes de sistema operacional, LSP, Git ou runtimes de plugins (`wasmi`/`wasmtime`) dentro de `koda-text`.
  - `crates/koda-syntax` é o motor headless de análise e destaque sintático incremental construído exclusivamente sobre `koda-text`. Nunca introduza dependências de UI, janela, GPU, `koda-core`, `koda-render`, `koda-app` ou runtimes async dentro de `koda-syntax`.
  - `crates/koda-lsp` é o cliente headless do protocolo LSP 3.17/3.18 construído sobre `koda-text` e `koda-process` (`jsonrpc`), operando sobre `std::thread` dedicadas e `crossbeam-channel` (sem código `unsafe` próprio após extração de `koda-process`). Nunca introduza dependências de UI, janela, GPU, `koda-core`, `koda-render`, `koda-app` ou runtimes async (`tokio`/`smol`) dentro de `koda-lsp`.
  - `crates/koda-plugin` é o ecossistema headless de extensões declarativas (`plugin.toml` via `toml-spanner` sem `serde`), plugins programáveis sandboxed (`wasmi 2.0.3` com ABI `koda_env` ou *out-of-process* persistente via `koda-process/jsonrpc`), *Workspace Trust* fail-closed, `CapabilityGuard` e pipeline de formatação (`imara-diff 0.2.0`), construído sobre `koda-text` e `koda-process` (sem depender de `koda-lsp`). Nunca introduza dependências de UI, janela, GPU, `koda-core`, `koda-render`, `koda-app`, `wasmi_wasi`, `wasmtime` ou runtimes async (`tokio`/`smol`) dentro de `koda-plugin`.
  - `crates/koda-git` é o subsistema headless de integração Git segura (*fail-closed* em modo restrito, execução endurecida de `git` em modo confiável, `GitHunkIndex` dedicado via `imara-diff` e cache LRU efêmero de blame), construído exclusivamente sobre `koda-text`, `koda-process` e `imara-diff` em workers `std::thread` (sem código `unsafe` próprio). Nunca introduza dependências de UI, janela, GPU, `koda-core`, `koda-render`, `koda-app`, `libgit2`/`git2`, `gix` ou runtimes async (`tokio`/`smol`) dentro de `koda-git`.
  - `crates/koda-core` é um orquestrador puramente síncrono e headless construído sobre `koda-text`, estruturado internamente em **6 sub-controladores por valor** (`Workspace`, `InputController`, `FindSession`, `OverlayStack`, `LspCoordinator`, `DockState`) + `FrameScratch` reciclável + `chrome_layout` puro (compartilhado entre `koda-render` e `koda-tui`). Nunca introduza dependências de janela, renderização, tipografia, TUI (`termina`/`crossterm`/`ratatui`/`termwiz`), `koda-runtime`, `koda-term`, `koda-lsp`, `koda-plugin`, `koda-git`, `koda-process`, `wasmi`, `wasmtime`, `imara-diff`, `vte`, `serde_json`, `url`, `notify`, `ignore`, `trash` ou runtimes async dentro de `koda-core`.
  - `crates/koda-term` é o subsistema headless de emulação de terminal integrado e PTY nativo (`vte 0.15.0`, `rustix` no Unix e `windows-sys` ConPTY no Windows, atrás da trait `TermEngine`), construído exclusivamente sobre `koda-core` (`ScreenCell`/`PackedColor`) e `koda-text`. Nunca introduza dependências de UI, janela, GPU, `koda-runtime`, `koda-render`, `koda-app`, `koda-tui`, `portable-pty`, `alacritty_terminal` ou runtimes async dentro de `koda-term`.
  - `crates/koda-runtime` é o orquestrador headless compartilhado dos workers OS (`io`, `watcher`, `search`, `syntax`, `picker`, `lsp`, `ws-edit`, `format`, `plugin`, `git`, `file-tree`, `spill`/`wal` e suporte a sessões PTY) e do `SessionDriver<H: UiHost>` monomorfizado, desacoplado de qualquer UI via `WakeSignal` (`CoalescedWaker` com `AtomicBool`), `ClipboardPort` reativa e inversão de dependências (`TrashAdapter`, `PluginEngineFactory`), com subsistemas opcionais via `dep:` (`lsp`, `git`, `syntax`, `term`). Nunca introduza dependências de `winit`, `wgpu`, `koda-render`, `termina`, `trash`, `wasmi` ou runtimes async dentro de `koda-runtime`.
  - `crates/koda-render` isola a renderização GPU e a pilha tipográfica atrás de `SurfaceBackend`, traduzindo `koda_core::RenderFrame` e `koda_core::chrome_layout` em exatamente 2 draw calls GPU sem conhecer o loop de eventos (`ApplicationHandler`) nem mutar o estado de sessão de `koda-core` ou de `koda-agent-ui` (acoplado somente atrás da feature opcional `agents`).
  - `crates/koda-models`, `crates/koda-agent-tools`, `crates/koda-agents` e `crates/koda-agent-ui` formam o subsistema opcional **Koda Agents** ([ADR-014](docs/architecture/ADR-014-optional-koda-agents.md)), habilitado em `koda-app` e `koda-render` exclusivamente atrás da feature Cargo `agents` (jamais puxado por `koda-core`, `koda-runtime`, `koda-tui` ou `--no-default-features`), operando sobre `std::thread` + `crossbeam-channel` + `ureq` (Schannel no Windows; `rustls` com provedor único `ring` no Linux/macOS, sem `aws-lc-sys`/`cmake` duplicado), com `#![forbid(unsafe_code)]` em `koda-agents`, `koda-agent-tools` e `koda-agent-ui`, endurecimento Git completo (`§7`) e backoff de rename Windows (`§11`).
  - `crates/koda-app` é a casca fina executável desktop (`bin koda`) que implementa `UiHost`, provedores nativos de clipboard (`windows-sys 0.61` / `wayland-client`+`x11rb` / `objc2-app-kit` atrás de `ClipboardPort`), `TrashAdapter` (`trash`) e `PluginEngineFactory` (`wasmi`), conectando o loop `winit` ao `SessionDriver`, ao `koda-core` e ao `koda-render`.
  - `crates/koda-tui` é a casca fina executável terminal nativa (`bin koda-tui`) que implementa `UiHost`, backend TTY (`termina 0.4.0` atrás de `TtyBackend`), renderizador em células (`ScreenCell` 24 B de `koda-core::cell` consumindo `koda_core::chrome_layout`) e clipboard híbrido (nativo local / `DECRQM 5522` + OSC 5522 / OSC 52 sobre SSH), conectando-se ao `SessionDriver` sem `trash`, `wasmi` ou `wgpu` por padrão.

---

## 2. Invariantes Inegociáveis do `koda-text`

Qualquer alteração que quebre um dos 7 invariantes abaixo deve ser rejeitada imediatamente:

1. **Coordenada canônica `ByteOffset(usize)` em UTF-8 válido:**
   - Toda posição e intervalo canônico no documento é expresso em `ByteOffset(usize)`.
   - Nenhum corte, inserção, deleção ou cursor pode pousar no meio de uma sequência UTF-8 multibyte.
   - Coordenadas em linhas, colunas, UTF-16 ou visuais são projeções derivadas, nunca a fonte primária de verdade.

2. **Separação estrita entre `InternalNode` e `LeafNode` (proibido *enum bloat*):**
   - Nunca unifique `InternalNode` e `LeafNode` dentro do mesmo `enum`.
   - Utilize `Arc<InternalNode>` e `Arc<LeafNode>` separados conforme a altura da árvore, preservando densidade de cache L1/L2 e evitando desperdício de memória em cada nó.

3. **Proibido expor `mmap` como `&[u8]` no core:**
   - Nunca utilize arquivos mapeados em memória (`mmap`) expostos como slices `&[u8]` no núcleo da engine (previne `SIGBUS` em truncamento/erro de disco e *Undefined Behavior* por mutação concorrente externa em Rust).
   - O acesso Tier 2 a arquivos grandes (`> 8 MiB`) deve usar exclusivamente I/O posicional (`read_at` em Unix / `seek_read` em Windows) combinado com o `LruPageCache` de páginas de `64 KiB` (`DEFAULT_CACHE_BUDGET_BYTES = 8 MiB`) em `storage/`.
   - O particionamento de `FilePiece` escala adaptativamente conforme o tamanho do arquivo (`64 KiB` até `1 GiB`, `1 MiB` de `1 GiB..=16 GiB`, `4 MiB` acima de `16 GiB`, mantendo sempre o prefixo síncrono inicial de `256 KiB` em `64 KiB`), com todas as leituras de cursor, coordenadas, edição e `Tier2SearchRing` (`4 × 64 KiB = 256 KiB` fixos) operando em sub-janelas paginadas de `<= 64 KiB`.

4. **Fronteiras de folhas íntegras (UTF-8 e CRLF):**
   - Nunca divida uma sequência UTF-8 multibyte entre folhas adjacentes.
   - Nunca divida um par `\r\n` (CRLF) entre fronteiras de folhas adjacentes (`\r` no fim de uma folha e `\n` no início da próxima é estritamente proibido).

5. **Virtualização estritamente 2D (`O(log N + W_viewport)`):**
   - Nunca materialize, aloque ou meça uma linha lógica inteira sem limite horizontal (ex.: linhas minificadas de dezenas de megabytes não podem degradar memória ou latência).
   - Toda consulta de layout, wrapping e renderização em `layout/` deve ser limitada à janela visível (`Viewport2D`) com complexidade `O(log N + W_viewport)`.

6. **Snapshots CoW (`Arc`) vs. Histórico Invertível (`ChangeSet` + Spill):**
   - Snapshots *Copy-on-Write* via `Arc` existem para concorrência efêmera $O(1)$ (renderização, busca, indexação) e para `DeletedPayload::SnapshotSlice` em deleções `> 64 KiB` (compartilhando **um único `Arc<BufferSnapshot>` por revisão** e contabilizando exclusivamente `inline_bytes` exclusivos).
   - Undo/Redo usa `ChangeSet` invertível armazenado em uma árvore de revisões em `edit/` (`DeletedPayload::Inline` até `64 KiB`), delegando `ChangeSet::apply` automaticamente para `apply_bulk_single_pass` quando `H > 16`.
   - O orçamento de RAM do histórico (`DEFAULT_HISTORY_RAM_BUDGET = 16 MiB` ou `max(16 MiB, 1.5 * doc_inline_bytes)`) **nunca** descarta silenciosamente `current.parent`; ao exceder o teto, revisões frias transbordam assincronamente para o `BackingStore` criptografado (conforme [ADR-010](docs/architecture/ADR-010-cow-history-aead-spill-and-wal.md)).

7. **Asserções de tamanho em tempo de compilação obrigatórias:**
   - O orçamento de memória e alinhamento em cache das estruturas centrais é contrato de compilação obrigatório em plataformas de 64 bits (emendado por [ADR-010](docs/architecture/ADR-010-cow-history-aead-spill-and-wal.md) para incluir `inline_bytes: u64` em `TextSummary`, preservando `FilePiece == 56 B` via `PieceSummary` de 40 B):
     ```rust
     const _: () = assert!(core::mem::size_of::<PieceSummary>() == 40);
     const _: () = assert!(core::mem::size_of::<TextSummary>() == 48);
     const _: () = assert!(core::mem::size_of::<FilePiece>() == 56);
     const _: () = assert!(core::mem::size_of::<InternalNode>() <= 1024);
     const _: () = assert!(core::mem::size_of::<LeafNode>() <= 1088);
     ```
   - `TextBuffer::eq` deve comparar métricas de texto ignorando `inline_bytes`. Qualquer alteração que aumente o tamanho dessas structs falha o build e exige ADR explícito antes de ser considerada.

---

## 3. Invariantes Inegociáveis da Fase 2 (`koda-core`, `koda-render` e `koda-app`)

Qualquer alteração na Fase 2 que quebre um dos 6 invariantes abaixo deve ser rejeitada imediatamente:

1. **Separação estrita de dependências em `koda-core`:**
   - `koda-core` **jamais** pode depender de `winit`, `wgpu`, `skrifa`, `crossterm` ou runtimes async (`tokio`, `async-std`).
   - `crates/koda-text` permanece intocado e desacoplado; nenhuma dependência reversa para `koda-core`, `koda-render` ou `koda-app` é permitida.

2. **Inicialização restrita de `wgpu` em `koda-render`:**
   - O dispositivo `wgpu` deve ser sempre inicializado com:
     ```rust
     wgpu::MemoryHints::Manual {
         suballocated_device_memory_block_size: (4 * 1024 * 1024)..(8 * 1024 * 1024),
     }
     ```
   - A configuração de superfície deve sempre fixar `desired_maximum_frame_latency: 1`.
   - O build desktop padrão **não** pode habilitar os backends `gles` nem `webgpu` (`default-features = false`, mantendo apenas os backends nativos desktop necessários).

3. **Renderização limitada a 2 draw calls instanciados atrás de `SurfaceBackend`:**
   - Toda submissão à GPU é isolada atrás da trait `SurfaceBackend` e restrita a exatamente **2 draw calls instanciados por frame**:
     - Passe 1: `QuadInstance` (**32 bytes**), com cantos arredondados e bordas avaliados via SDF (*Signed Distance Field*) no fragment shader.
     - Passe 2: `GlyphInstance` (**32 bytes**), amostrando do atlas de glifos.
   - **Zero texturas MSAA intermediárias** são permitidas no pipeline de renderização.
   - O layout em memória das instâncias é contrato de compilação obrigatório:
     ```rust
     const _: () = assert!(core::mem::size_of::<QuadInstance>() == 32);
     const _: () = assert!(core::mem::size_of::<GlyphInstance>() == 32);
     ```

4. **Pilha tipográfica sob demanda (`fontique` + `harfrust` + `skrifa` + `zeno` + `etagere`):**
   - Descoberta e fallback de fontes via `fontique`, shaping via `harfrust`, inspeção de métricas/contornos/cores via `skrifa`, rasterização via `zeno` e empacotamento do atlas 2D via `etagere`.
   - É **estritamente proibido** depender de `cosmic-text` ou `swash`, evitando `mmap` ansioso de fontes do sistema no startup e falhas de renderização em fontes `COLRv1`.

5. **Loop de eventos `winit` orientado a demanda em `koda-app`:**
   - O loop de eventos opera estritamente sob `ControlFlow::Wait` ou `ControlFlow::WaitUntil` (proibido `ControlFlow::Poll`).
   - Mutações de estado acumulam `DirtyFlags` e são coalescidas em `about_to_wait()` antes de agendar um único redraw.
   - Redraws devem ser bloqueados enquanto a janela estiver ocluída (`WindowEvent::Occluded(true)`).
   - O texto digitado deve ser extraído exclusivamente de `KeyEvent::text` (em conjunto com eventos `WindowEvent::Ime`), garantindo suporte integral a *dead keys* (ABNT2 / US-Intl) e métodos de entrada (IME).

6. **Concorrência de disco síncrona e watcher resiliente em `koda-core`:**
   - Operações de disco fora da thread principal utilizam exclusivamente `std::thread` + canais + `BufferSnapshot` (`Arc`), sem runtimes async.
   - O monitoramento externo com `notify` deve vigiar sempre o **diretório pai** do arquivo (nunca apenas o inode/arquivo alvo, garantindo resiliência a *atomic saves* via rename) com *debounce* explícito.

---

## 4. Invariantes Inegociáveis da Fase 3 (`MarkTree`, Busca Dual-Tier, Usabilidade Diária e `koda-syntax`)

Qualquer alteração na Fase 3 que quebre um dos 6 invariantes abaixo deve ser rejeitada imediatamente:

1. **Separação Estrita de Spans (`MarkTree` vs. Efêmeros):**
   - Nunca persistir tokens de *syntax highlighting* nem resultados de busca na `MarkTree`.
   - A `MarkTree` armazena exclusivamente anotações esparsas com estado próprio (ex.: futuros diagnósticos LSP, dobras/*folds*, *inlays*, bookmarks).
   - Highlights sintáticos vivem em um `Vec<HighlightSpan>` efêmero (~15 KiB reutilizado por frame) estritamente restrito ao `Viewport2D`.
   - Ocorrências de busca vivem em um `Vec<MatchSpan>` compacto com teto configurável.

2. **Tree-sitter `>= 0.27.2` e Zero `WasmStore` Padrão (`koda-syntax`):**
   - Fixar `tree-sitter = "0.27.2"` (ou superior na série segura), evitando o loop infinito conhecido da série 0.25/0.26 em código incompleto.
   - Carregar gramáticas via `libloading` nativo atrás da trait `GrammarProvider`, sem embarcar `wasmtime`/`WasmStore` no executável padrão.
   - **Nunca** executar `drop` de um `libloading::Library` durante a vida do processo (manter handles vivos em arena/cache global dedicado) para prevenir *use-after-free* em símbolos `TSLanguage` referenciados por árvores/parsers.
   - Chamar `parser.reset()` obrigatoriamente após qualquer cancelamento via `progress_callback`.

3. **Guarda em 6 Camadas Contra Arquivos Gigantes (`koda-syntax`):**
   - Só ativar parsing Tree-sitter completo quando `summary.bytes <= max_syntax_bytes` (padrão 2–4 MiB) **e** `summary.longest_row_bytes <= max_syntax_line_bytes` (padrão 16–32 KiB).
   - Restringir consultas de highlight ao `Viewport2D` usando `QueryCursor::set_byte_range`.
   - Configurar `QueryCursor::set_match_limit` para conter padrões patológicos.
   - Reciclar periodicamente o `QueryCursor` para evitar retenção permanente de picos de memória interna.
   - Desalocar (`drop`) a `Tree` antiga assincronamente na thread worker, nunca bloqueando a thread principal.

4. **Busca Dual-Tier com Bypass de LRU e `Replace All` Seguro:**
   - Em arquivos Tier 2 (> 8 MiB), a busca deve **contornar o LRU Page Cache interativo** do viewport e usar leitura posicional direta com um anel local privado de `4 × 64 KiB` (256 KiB fixos) na thread de busca.
   - `Replace All` deve executar em passagem única atômica via `ChangeSet`, ou em modo streaming gravando para arquivo temporário seguido de reabertura Tier 2 caso exceda o orçamento de materialização em RAM.

5. **Tetos em Operações Locais e Higiene de Crates:**
   - Seleção de palavra no duplo clique limitada a uma janela local de ±256–512 bytes (nunca varrer uma linha lógica inteira).
   - `TextMeasurer::hit_test_x` recebe exclusivamente a fatia recortada do `Viewport2D`.
   - É **estritamente proibido** adicionar `ropey`, `rayon`, `tokio` ou `serde` ao núcleo; utilizar `toml-spanner` (sem `serde`), `ignore` e `frizbee` (`default-features = false, features = ["std"]`).

6. **Monitoramento Resiliente de `config.toml`:**
   - Vigiar o **diretório pai** de `config.toml` via `notify` com *debounce* explícito.
   - Validar o arquivo fora do caminho crítico e aplicar `Arc<EditorConfig>` atomicamente; erros de sintaxe ou validação jamais podem derrubar a sessão ou descartar a configuração válida anterior.

---

## 5. Invariantes Inegociáveis da Fase 4 (`koda-lsp`, Inteligência de Código e Undercurls SDF)

Qualquer alteração na Fase 4 que quebre um dos 5 invariantes abaixo deve ser rejeitada imediatamente:

1. **Isolamento Total do LSP:**
   - `koda-text` e `koda-core` **jamais** podem depender de `koda-lsp`, `serde_json`, `url` ou qualquer runtime async (`tokio`/`smol`).
   - Toda comunicação entre o núcleo síncrono e o subsistema LSP cruza a fronteira exclusivamente via `CoreEffect` (saída do núcleo) e `WorkerEvent` (entrada assíncrona entregue ao host) com `WakeHandle` coalescido.

2. **Transporte Próprio e Serialização Segura (`koda-lsp`):**
   - Implementar framing `Content-Length` próprio sobre pipes `stdin`/`stdout` em `std::thread` dedicadas, com drenagem obrigatória de `stderr` em paralelo (prevenindo *deadlock* por buffer cheio de pipe) e coordenador dirigido por `crossbeam-channel`.
   - Utilizar `serde_json` com `Box<RawValue>` no envelope JSON-RPC 2.0 para roteamento/despacho seguro e preguiçoso.
   - É **estritamente proibido** utilizar `sonic-rs` e proibido utilizar o crate legado `lsp-types` com `fluent-uri`; URIs de documentos e workspace devem usar exclusivamente `koda_lsp::Uri` (conversor RFC 8089 `file://` dedicado, conforme [ADR-007](docs/architecture/ADR-007-lean-uri-and-dependency-hygiene.md), eliminando a dependência da crate `url` e da pilha ICU4X).

3. **Gestão Segura de Processos Filhos:**
   - Iniciar servidores de linguagem estritamente sob demanda (*lazy start*) por linguagem aberta na sessão.
   - Exigir portão explícito de **Workspace Trust** antes de executar qualquer binário ou comando de servidor configurado pelo repositório aberto.
   - Isolar cada processo filho de servidor em seu próprio grupo de processos (`process_group(0)` no Unix e **Job Object** no Windows).
   - Encerrar servidores seguindo a sequência ordenada: requisição `shutdown` → notificação `exit` → sinal gracioso → `waitpid` explícito com coleta do processo filho (nunca encerrar apenas com `SIGKILL` ou `kill_on_drop`).

4. **Sincronização Causal UTF-16 e Guarda Tier 2:**
   - Anunciar `positionEncodings: ["utf-8", "utf-16"]` no handshake `initialize`, adaptando conversões de coordenadas ao encoding negociado.
   - Serializar múltiplos `contentChanges` em uma única edição/transação estritamente em **ordem decrescente de offset** (garantindo validade sequencial das coordenadas no servidor).
   - Impor **barreira causal**: executar *flush* obrigatório de todos os `didChange` pendentes antes de despachar qualquer requisição interativa (ex.: *hover*, *completion*, *definition*, *inlayHint*, *codeAction*).
   - Validar a tripla `(doc_id, lsp_version, generation)` em todas as respostas recebidas (especialmente após `$/cancelRequest`), descartando qualquer resposta obsoleta.
   - Bloquear `didOpen`/`didChange` em $O(1)$ via `TextSummary` para documentos que excedam `max_lsp_bytes` ou `max_lsp_line_bytes`, protegendo tanto o editor quanto o servidor de linguagem contra arquivos Tier 2 e linhas minificadas.

5. **MarkTree, InlayMap e 2 Draw Calls:**
   - Diagnósticos e *Inlay Hints* residem em camadas dedicadas na `MarkTree` com gravidade explícita (`Bias::Right`/`Bias::Left`), integrados à projeção visual via `InlayMap` sem violar a virtualização 2D $O(\log N + W_{\text{viewport}})$.
   - Undercurls de diagnóstico são desenhados no **Pass 1** (`QuadInstance` de **32 bytes**) via SDF senoidal analítico com correção de gradiente $\sqrt{1 + (dy/dx)^2}$ no WGSL, sem textura auxiliar nem draw call adicional.

---

## 6. Invariantes Inegociáveis da Fase 5 (`koda-plugin`, Segurança Sandboxed e Pipeline de Formatação)

Qualquer alteração na Fase 5 que quebre um dos 6 invariantes abaixo deve ser rejeitada imediatamente:

1. **Arquitetura Híbrida Declarativa + Sandboxed:**
   - Extensões declarativas (temas, *keymaps*, *snippets*, pacotes de linguagem com `.dll`/`.so` + `.scm` e modo `highlights_only`, definições LSP e formatters CLI) são carregadas via `plugin.toml` (`toml-spanner` sem `serde`) com **zero execução de código**.
   - Plugins programáveis executam exclusivamente em workers `std::thread` (fora da thread principal) sob **`wasmi 2.0.3`** com ABI própria **`koda_env`** (estritamente sem `wasmi_wasi` e sem `wasmtime` JIT no build padrão) ou em modo *out-of-process* persistente via `stdio` (reutilizando o supervisor e isolamento de processos da Fase 4).
   - `koda-text` e `koda-core` **jamais** podem depender de `koda-plugin`, `wasmi`, `wasmtime`, `imara-diff` ou runtimes async (`tokio`/`smol`); toda interação com o núcleo síncrono cruza a fronteira exclusivamente via `CoreEffect` / `WorkerEvent` + `WakeHandle`.

2. **Proteção de Memória Wasm e Tier 2:**
   - Jamais expor `get_all_text()` ou `get_line()` sem teto aos plugins.
   - Toda leitura de buffer pelos plugins deve usar exclusivamente `read_range(start, max_bytes <= 64 KiB)` com orçamento máximo de **4 MiB por invocação** e **bypass do LRU Page Cache** em arquivos Tier 2 (> 8 MiB).
   - Reciclar `wasmi::Store`s para evitar retenção permanente de RAM pelo *high-water mark* da memória linear Wasm.
   - Aplicar obrigatoriamente `set_fuel` (orçamento determinístico de execução) e `StoreLimits` com teto de **16 MiB**.

3. **Isolamento na `MarkTree` sem Inflar `SpanEntry`:**
   - Manter obrigatoriamente a asserção de tamanho em tempo de compilação:
     ```rust
     const _: () = assert!(core::mem::size_of::<SpanEntry>() == 16);
     ```
   - Alocar os **24 bits livres (`8..=31`)** da `child_layer_mask` da `MarkTree` para `PluginId` via `PluginLayerAllocator`, permitindo isolamento estrito por plugin e limpeza cirúrgica em $O(\log M + K/B)$.

4. **Workspace Trust Fail-Closed:**
   - Todo diretório desconhecido abre obrigatoriamente em `TrustState::Restricted`.
   - Configurações locais do repositório (`.koda/`), executáveis locais e plugins `privileged` exigem aprovação explícita do usuário (`:workspace-trust`) com pinagem criptográfica **SHA-256** persistida em `$DATA_DIR/koda/workspace_trust/<sha256>.toml`.
   - Se qualquer arquivo sob `.koda/` mudar em disco em relação ao digest pinado, a sessão transita imediatamente para `TrustState::StaleConfig`, bloqueando novas execuções até nova aprovação explícita.

5. **CapabilityGuard Estrito (Deny-by-Default):**
   - Modelo estritamente *deny-by-default* para todas as capacidades de plugins e formatters.
   - Proibido invocar shells intermediários (`sh -c`, `cmd /C`, `powershell -Command`).
   - *Allowlist* obrigatória para `exec_commands` (bloqueando explicitamente `.bat`/`.cmd` no Windows).
   - Validação obrigatória anti-symlink, anti-`..` (*path traversal*) e bloqueio incondicional de escrita em `.git/**` (exigindo `cap-primitives >= 3.4.6` se utilizar `cap-std`).
   - `network = false` por padrão.

6. **Formatação com Diff em Dois Estágios:**
   - Nunca substituir o buffer inteiro ao aplicar a saída de formatters CLI, plugins ou servidores LSP preguiçosos que devolvem o documento completo.
   - Aplicar obrigatoriamente **`imara-diff 0.2.0`** (**Histogram por linhas** + **refinamento intra-hunk Myers**) para sintetizar um `ChangeSet` mínimo e atômico, preservando cursor, seleções, `MarkTree` e histórico invertível de Undo/Redo.

---

## 7. Invariantes Inegociáveis da Fase 6A (`koda-git`, `FoldMap` e Explorador de Arquivos Virtualizado)

Qualquer alteração na Fase 6A que quebre um dos 4 invariantes abaixo deve ser rejeitada imediatamente:

1. **Git Fail-Closed em Modo Restrito (`koda-git`):**
   - Em `TrustState::Restricted` ou `TrustState::StaleConfig`, é **estritamente proibido** executar o binário `git` ou ler `.git/config`; permitir exclusivamente leitura passiva de `.git/HEAD` em Rust puro (para exibição segura de branch/commit na barra de status).
   - Em `TrustState::Trusted`, endurecer obrigatoriamente todo comando `git` com:
     - `--no-optional-locks`
     - `--no-pager`
     - `-c core.fsmonitor=false`
     - `-c core.hooksPath=/dev/null`
     - `-c diff.autoRefreshIndex=false`
     - `-c safe.bareRepository=explicit`
     - `-c protocol.allow=never`
     - `-c hook.post-index-change.enabled=false`
     - `--no-ext-diff`
     - `--no-textconv`
   - **Nunca** passar `--filters` ao `git cat-file` (impedindo execução arbitrária de filtros *clean*/*smudge* do repositório).
   - Toda operação Git executa fora da thread principal em workers `std::thread` e cruza a fronteira com `koda-core` exclusivamente via `CoreEffect` / `WorkerEvent` + `WakeHandle`.

2. **`GitHunkIndex` Fora da `MarkTree` e Guarda `O(1)` Tier 2:**
   - As camadas `0..=7` da `MarkTree` estão totalmente ocupadas (`0..=3` diagnósticos LSP, `4` InlayHint, `5` Snippet, `6` Fold, `7` Bookmark) e as camadas `8..=31` pertencem exclusivamente aos plugins via `PluginLayerAllocator`.
   - Nunca armazenar hunks de diff Git nem anotações de blame na `MarkTree`.
   - Armazenar hunks de diff em um **`GitHunkIndex`** dedicado e dados de blame em cache LRU efêmero, com contrato de tamanho obrigatório em tempo de compilação:
     ```rust
     const _: () = assert!(core::mem::size_of::<GitHunk>() == 16);
     ```
   - Proteger todo diff e blame pelo portão $O(1)$ de `TextSummary`: `summary.bytes <= max_git_diff_bytes` (padrão **4 MiB**) **e** `summary.longest_row_bytes <= 32 KiB`, contornando arquivos Tier 2 e linhas minificadas.

3. **`FoldMap` Dual-Layer Após `InlayMap` (`koda-text` / `koda-core`):**
   - Persistir dobras autoritativas (potencialmente aninhadas) na **camada 6** da `MarkTree` com gravidade explícita (`Bias::Right` no início / `Bias::Left` no fim).
   - Projetar intervalos disjuntos achatados em `FoldSnapshot` com contrato de tamanho obrigatório em tempo de compilação:
     ```rust
     const _: () = assert!(core::mem::size_of::<MergedFold>() == 48);
     ```
   - Posicionar `FoldMap` estritamente **entre `InlayMap` e `TabMap`** no pipeline do `DisplayMap` (`BufferSnapshot -> InlayMap -> FoldMap -> TabMap -> WrapMap -> Viewport2D`), garantindo *fast-path* pass-through em $O(1)$ quando `F == 0` ou em arquivos Tier 2.
   - Auto-abrir quaisquer folds envolventes antes de comitar edições internas ou concluir saltos de navegação, e executar movimentação vertical de cursores estritamente em `DisplayPoint`.

4. **File Tree Preguiçoso (`FileTreeState`) e `SidebarDock` Ortogonal à BSP:**
   - Nunca carregar recursivamente o diretório inteiro na abertura nem auto-expandir symlinks; ao expandir um symlink sob demanda, rastrear `(dev, ino)` contra ciclos infinitos.
   - Utilizar arena preguiçosa com `TreeNode` usando `CompactString` e contrato de tamanho obrigatório em tempo de compilação:
     ```rust
     const _: () = assert!(core::mem::size_of::<TreeNode>() == 48);
     ```
   - Projetar linhas visíveis em `visible_rows: Vec<NodeId>` para fatiamento de viewport em $O(1)$.
   - File watching por plataforma com **`notify 9.0.0`**:
     - **Linux:** `RecursiveMode::NonRecursive` exclusivamente em pastas expandidas, com `unwatch()` imediato ao recolher.
     - **macOS / Windows:** um único watch `RecursiveMode::Recursive` na raiz do workspace filtrado em memória.
   - Manter `SidebarDock` estritamente **ortogonal a `PaneNode`** dentro de `LayoutRoot` e renderizá-lo integralmente nos mesmos **2 draw calls instanciados** (`QuadInstance` 32 B + `GlyphInstance` 32 B).
   - Usar `trash` (`5.2`) exclusivamente em `koda-app` para exclusão segura na lixeira do SO.

---

## 8. Invariantes Inegociáveis da Fase 6B (`koda-runtime` e `koda-tui`)

Qualquer alteração na Fase 6B que quebre um dos 5 invariantes abaixo deve ser rejeitada imediatamente:

1. **Fronteira `koda-runtime` e Inversão de Dependências:**
   - Todos os workers OS (`io`, `watcher`, `search`, `syntax`, `picker`, `lsp`, `ws-edit`, `format`, `plugin`, `git`, `file-tree`, `spill`/`wal`) e o orquestrador monomorfizado `SessionDriver<H: UiHost>` vivem em `crates/koda-runtime`, desacoplados da UI via `WakeSignal` (`CoalescedWaker` com `AtomicBool`) e `ClipboardPort` reativa.
   - `koda-runtime` **jamais** pode depender de `trash` ou `wasmi`; expõe exclusivamente as traits de inversão `TrashAdapter` e `PluginEngineFactory` (implementadas em `koda-app`).
   - Subsistemas pesados em `koda-runtime` (`lsp`, `git`, `syntax`, `term`) são habilitados via features opcionais `dep:`. O binário padrão `koda-tui` jamais pode puxar `trash`, `wasmi` ou `wgpu` em `cargo tree -p koda-tui`.

2. **Backend TTY e Probing Seguro:**
   - Encapsular `termina 0.4.0` atrás da trait `TtyBackend` (estritamente proibido `crossterm`, `ratatui` e `termwiz`).
   - Toda sondagem de startup (`CSI ? u`, `DECRQM 2026/2027`, `XTVERSION` + sentinela `CSI c`) deve rodar em um `termina::Parser` local descartável drenando até `ground` com deadline rígido (**150 ms** local / **400 ms** SSH).

3. **0% CPU Idle e Armadilhas de SO:**
   - Jamais usar polling periódico (`poll(16ms)`).
   - Bloquear com timeout infinito em repouso (`select(2)` no macOS quando abrir `/dev/tty` devido ao `EINVAL` em `poll`/`kqueue`; `poll(2)` no Linux/BSD; `WaitForMultipleObjects` no Windows).
   - Tratar `O_NONBLOCK` herdado em `stdout` e `BrokenPipe` sem pânico.

4. **Teardown Blindado Sob `panic = "abort"`:**
   - Instalar `restore_terminal_raw()` idempotente (`AtomicBool`) em `TerminalGuard::drop`, `std::panic::set_hook`, sinais Unix *async-signal-safe* (`write`/`tcsetattr` apenas, nunca `ioctl`) e `SetConsoleCtrlHandler` no Windows.
   - Emitir estritamente na sequência: `CSI ? 2026 l` → `CSI < u` (antes de sair da *alternate screen*) → `CSI > 4 ; 0 m` → reset de paste/foco/mouse → `CSI 0 SP q` (nunca `2 SP q`) → `CSI ? 25 h` → `CSI ? 1049 l`.

5. **Fidelidade Visual em Células (`ScreenCell` 24 B `Copy`):**
   - Travar contrato de compilação obrigatório em `koda-core::cell` (compartilhado entre `koda-tui` e `koda-term` sem duplicação):
     ```rust
     const _: () = assert!(core::mem::size_of::<ScreenCell>() == 24);
     ```
   - Garantir limpeza de células `CONTINUATION` em wide chars, largura `1` em `U+FF9E`/`U+FF9F`, teto de 2 células por grafema e `CUP` forçado após `COMPLEX_GRAPHEME`.
   - Emitir undercurls no formato exato `CSI 4:3 m` + `CSI 58:2::R:G:B m` (com fallback `CSI 4 m`).
   - Eliminar retenção de `16 MiB` em `Osc52Clipboard::last_copied` (colagem interna atendida pela Camada 1 zero-copy); usar clipboard nativo em sessão local (sem SSH), sondar `DECRQM CSI ? 5522 $ p` sobre SSH (chunking OSC 5522 com teto `4–8 MiB`) com fallback OSC 52 (`tui.osc52_max_bytes = 74_984`, modo puro sob `tmux` quando `set-clipboard on`) e Bracketed Paste (`2004`) com timeout para colagem externa.

---

## 9. Invariantes Inegociáveis da Fase 6C (`koda-term`, Distribuição, Gramáticas, Crash Reporter e CI)

Qualquer alteração na Fase 6C que quebre um dos 5 invariantes abaixo deve ser rejeitada imediatamente:

1. **Terminal Integrado Puro e Limitado (`koda-term`):**
   - Construir `crates/koda-term` sobre `vte = { version = "0.15.0", default-features = false, features = ["std"] }` (zero crates transitivos novos) e PTY direto ao SO (`rustix` no Unix + `windows-sys` ConPTY no Windows; estritamente proibido `portable-pty` e `alacritty_terminal`), encapsulado atrás da trait `TermEngine`.
   - Reutilizar `PackedColor` e `ScreenCell` (24 B `Copy`) diretamente de `koda_core::cell` sem duplicar definições de células em `koda-term` ou `koda-tui`.
   - Impor teto rígido em bytes no scrollback aparado (`max_scrollback_bytes = 8 MiB` padrão).

2. **Invariantes de PTY (Deadlocks e Processos Órfãos):**
   - **Windows ConPTY:** nunca habilitar `PSEUDOCONSOLE_INHERIT_CURSOR`; fechar imediatamente os handles do lado ConPTY (`pty_in_read`/`pty_out_write`) após `CreatePseudoConsole`; anexar o processo filho criado com `CREATE_SUSPENDED` a um `Job Object` (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) antes do `ResumeThread`; e sondar `ReleasePseudoConsole` dinamicamente via `GetProcAddress` para evitar deadlock no encerramento.
   - **Unix:** usar `setsid()` + `TIOCSCTTY`, restaurar sinais padrão (`SIGPIPE`, `SIGINT`, etc.) no `pre_exec` e encerrar via `killpg(-pgid, SIGHUP)` → `SIGKILL` + `waitpid` explícito.

3. **Segurança de Shell Integration e Links:**
   - Validar `OSC 7` aceitando exclusivamente `file://` com host vazio, `localhost` ou igual ao hostname local (ignorando sessões SSH remotas).
   - Abrir links `OSC 8` estritamente na allowlist `http`, `https`, `mailto`.
   - Separar `FocusTarget::Terminal` (repassando `Ctrl+C`, `Esc`, `Ctrl+D`, `Tab` diretamente ao PTY) de `FocusTarget::TerminalCopyMode`.

4. **Verificação Criptográfica de Gramáticas e Piso Linux:**
   - Validar o hash SHA-256 de todo `.dll`/`.so`/`.dylib` antes de invocar `libloading::Library::new()` nos pacotes declarativos de linguagem.
   - Fixar o piso `glibc 2.28` nos artefatos Linux de distribuição (`[profile.dist]`).

5. **Crash Reporter Privacy-First:**
   - Compatível com `panic = "abort"` (panic hook + `sigaction` com `SA_ONSTACK` no Unix / `SetUnhandledExceptionFilter` no Windows).
   - Gravar exclusivamente metadados técnicos e endereços relativos em `$DATA_DIR/koda/crashes/` (permissões `0o600` no Unix), **jamais** gravando heap, conteúdos de buffers ou caminhos de arquivos do projeto, nem realizando qualquer tráfego de rede.

---

## 10. Invariantes Inegociáveis da Fase 7 (Escala Extrema, Histórico/Spill/WAL, Clipboard em Duas Camadas e Modularidade SRP/DRY)

Qualquer alteração na Fase 7 que quebre um dos 6 invariantes abaixo deve ser rejeitada imediatamente (detalhes em [ADR-010](docs/architecture/ADR-010-cow-history-aead-spill-and-wal.md), [ADR-011](docs/architecture/ADR-011-two-tier-clipboard-and-delayed-rendering.md) e [ADR-012](docs/architecture/ADR-012-modular-decomposition-and-session-driver.md)):

1. **Histórico CoW Ilimitado, Spill AEAD e Proteção de Dados (`ADR-010`):**
   - `DeletedPayload::Inline(CompactString)` limita-se a **`<= 64 KiB`**; acima disso, `DeletedPayload::SnapshotSlice` compartilha **um único `Arc<BufferSnapshot>` por revisão** e contabiliza apenas `inline_bytes` exclusivos.
   - `ChangeSet::apply` delega automaticamente para `apply_bulk_single_pass` quando `H > 16` hunks; proibidos clones redundantes de `ChangeSet` em `Document::undo`/`redo` e `EditorCore::apply_undo_redo`.
   - O orçamento de RAM do `History` (`DEFAULT_HISTORY_RAM_BUDGET = 16 MiB` ou dinâmico `max(16 MiB, 1.5 * doc_inline_bytes)`) **jamais** pode descartar silenciosamente `current.parent`: revisões frias transbordam assincronamente para o `BackingStore`.
   - `BackingStore` usa frames independentes de `64 KiB` com cabeçalho de **36 bytes** (`magic/flags 4 B + frame_id: u64 8 B + raw_len: u32 4 B + comp_len: u32 4 B + tag AEAD 16 B`), compressão **`lz4_flex >= 0.14.2`** (*early abort* `> 87,5%` → flag `RAW`) e criptografia **`XChaCha20-Poly1305`** com chave de 256 bits e `session_salt` efêmeros exclusivamente em RAM.
   - Criação de arquivo de spill segura pelo kernel: Linux `O_TMPFILE | O_RDWR` (`0o600`, validando `statfs` `f_type != TMPFS_MAGIC` para nunca despejar em `tmpfs`) com fallback `O_CREAT | O_EXCL | O_RDWR` (`0o600`) + `unlink()`; macOS `O_CREAT | O_EXCL | O_RDWR` (`0o600`) + `unlink()`; Windows `CreateFileW` (`FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE`, `dwShareMode = 0`).
   - `Ctrl+Z` sobre revisão despejada reintroduz fatias diretamente como `LeafNode::FilePieces` decodificadas sob demanda pelo `LruPageCache` (`8 MiB` padrão), garantindo Undo sub-milissegundo sem descompressão integral.

2. **Promoção `[untitled]`, Crash-Recovery WAL Opt-in, `MarkTree` Undo e Rebind Imutável (`ADR-010`):**
   - Buffers `[untitled]` acima de **`8 MiB`** de `inline_bytes` promovem automaticamente em background para arquivo temporário Tier 2 cifrado.
   - Crash-Recovery WAL é separado do spill efêmero, estritamente configurável por `recovery.mode = "off" | "keychain" | "local_0600"` (`"off"` por padrão), com flush em lote coalescido a cada **1–2 s** no worker (**proibido `fsync` por tecla**) e validação Tier 2 por `(file_len, mtime_ns, inode/file_id)` + pré-hash **`BLAKE3`** dos primeiros e últimos `64 KiB`.
   - Undo na `MarkTree` registra apenas `SpanEntry` afetados por `splice` em contêiner inline de capacidade 4 nas camadas persistentes (`6` Fold, `7` Bookmark, `8..=31` plugins opt-in), com `MarkId` geracional (`index: u32, gen: u32`) preservando `size_of::<SpanEntry>() == 16` e `size_of::<MergedFold>() == 48`.
   - Cada `Tier2Storage` é imutável (`Arc<Tier2Storage>`): salvamento atômico constrói geração `G+1` já 100% indexada em passagem única; `History`/snapshots mantêm no máximo **1 geração pré-save viva** por documento (com fallback de fechamento temporário no Windows para FAT32/exFAT/SMB); temporários (incluindo `ReplaceAllStreamed`) usam guarda RAII acoplado ao `Arc<Tier2Storage>` (proibido vetor global `owned_temp_files`).

3. **Área de Transferência em Duas Camadas e `ClipboardPort` Reativa (`ADR-011`):**
   - **Camada 1 (`koda-core`):** proibido corte silencioso de `16 MiB`; captura `O(1)` via `ClipboardPayload::SnapshotSlice { snapshot, ranges, total_bytes, os_seq_token }` (`Inline(CompactString)` `<= 4 KiB`), checagem externa `O(1)` no `Ctrl+V` (`GetClipboardSequenceNumber` / `NSPasteboard.changeCount` / `cancelled` ou `SelectionClear`) e colagem via `apply_bulk_single_pass` sem alocar `String`.
   - **Camada 2 (`ClipboardPort` reativa):** substituir o caminho de texto do `arboard` por provedores nativos fora da UI thread — Windows (`windows-sys 0.61`, `HWND_MESSAGE`, imediato `<= 256 KiB`, `WM_RENDERFORMAT` com `GlobalAlloc` único via `utf16_units`, teto `128 MiB`, flags `ExcludeClipboardContentFromMonitorProcessing`/`CanIncludeInClipboardHistory = 0`/`CanUploadToCloudClipboard = 0`, guarda dupla `GetClipboardOwner()` no `WM_RENDERALLFORMATS` `<= 16 MiB`), Linux (`wayland-client` `ext-data-control-v1`/`wlr-data-control`/`wl_data_device` streaming `64 KiB` bypass LRU + `x-kde-passwordMangagerHint`; `x11rb` direto `<= 256 KiB` / `INCR` `256 KiB`), macOS (`objc2-app-kit` `NSPasteboardItemDataProvider` + `CurrentHostOnly` + `TransientType` + `clearContents()` antes de `terminate:`), e TUI (sem `last_copied`, nativo local, `DECRQM 5522` + OSC 5522 `4–8 MiB` / fallback OSC 52 `74_984` B + aviso na status bar).

4. **Decomposição Modular (SRP/DRY) e `SessionDriver<H: UiHost>` (`ADR-012`):**
   - `EditorCore` encapsulado em **6 sub-controladores por valor** (`Workspace`, `InputController`, `FindSession`, `OverlayStack`, `LspCoordinator`, `DockState`) + `FrameScratch` via *split borrows*, mantendo `EditorCore::dispatch` como roteador enxuto (~120 linhas) e **0 alocações/frame** em `build_render_frame_into`.
   - `CoreEffect` particionado em `CoreEffect::Runtime(RuntimeEffect)` / `CoreEffect::Host(HostEffect)` e orquestrado por `koda_runtime::SessionDriver<H: UiHost>` monomorfizado (**zero `Box<dyn Trait>`** no hot-path), eliminando duplicação de despacho/drenagem entre `koda-app` e `koda-tui`.
   - `koda_core::chrome_layout` puro e sem alocações como fonte única de geometria e `HitLayout` para `koda-render` (2 draw calls) e `koda-tui` (`CellGrid`).
   - `crates/koda-process` unificando isolamento de grupos de processo, drenagem de `stderr` e (via feature `jsonrpc`) transporte stdio JSON-RPC entre `koda-lsp`, `koda-plugin` e `koda-git`, removendo a dependência `koda-plugin -> koda-lsp`.
   - Fatiamento de `rope.rs` e `workers/` abaixo da meta de **300–400 linhas/arquivo** e substituição das threads `koda-index-monitor` (`thread::sleep(50 ms)`) por notificação direta do `BackgroundIndexer` via `CoalescedWaker`.

5. **Blindagem Cargo (`ADR-012`):**
   - `resolver = "3"` no `Cargo.toml` raiz.
   - `koda-runtime` jamais depende de `trash` ou `wasmi` (inversão via `TrashAdapter` e `PluginEngineFactory` implementadas em `koda-app`), e subsistemas pesados (`lsp`, `git`, `syntax`, `term`) são opcionais via `dep:`.

6. **Integridade de Execução, Render $O(\log S + V_{\text{rows}})$ e Unicode Seguro:**
   - `TextBuffer::try_remove` e `TextBuffer::try_insert` devem preservar backup `Arc` de `self.root` e restaurá-lo em todo ramo `Err`.
   - `build_pane_frame` deve projetar seleções e cursores em $O(\log S + V_{\text{rows}})$ com `partition_point` (sobre `sel.to() <= vp_start`) e cursores monotônicos, reutilizando `vrow.line_range` sem varreduras quadráticas.
   - `try_prev_grapheme_boundary` deve impor `MAX_CROSS_CHUNK_SCAN_BYTES = 4096` com alinhamento seguro UTF-8; navegação e seleção de palavras devem operar sobre fronteiras de grafemas UAX #29 em `unicode/word.rs` (preservando `\r\n` e `MAX_LOCAL_QUERY_BYTES = 512`).

---

## 11. Invariantes Inegociáveis da Fase 7 — Fechamento do Ciclo de Uso Diário (`ADR-013`)

Qualquer alteração na Fase 7 (Diálogos, Sessões, Busca/Replace no Workspace e CLI) que quebre um dos 9 invariantes abaixo deve ser rejeitada imediatamente (detalhes em [ADR-013](docs/architecture/ADR-013-daily-workflow-dialogs-sessions-and-workspace-search.md)):

1. **Windows File Dialog (`Winc#382`):**
   - É **estritamente proibido** passar `parent_hwnd` da thread principal para `IFileOpenDialog::Show(parent_hwnd)` (ou `IFileSaveDialog::Show(parent_hwnd)`) em worker STA.
   - Usar obrigatoriamente `EnableWindow(parent_hwnd, FALSE)` → `Show(0)` → guarda RAII garantindo `EnableWindow(parent_hwnd, TRUE)` em qualquer caminho de saída, com flags `FOS_DONTADDTORECENT | FOS_NOCHANGEDIR`.

2. **macOS File Dialog (`figcraft#250`):**
   - É **estritamente proibido** usar `runModal` dentro do loop `winit`.
   - Usar exclusivamente `beginSheetModalForWindow:completionHandler:` na thread principal, sem reter nenhum mutex não-recursivo durante a exibição do painel.

3. **Linux Portal (`vectorcraft#592` / `photocraft#621`):**
   - É **estritamente proibido** `dlopen("libdbus-1.so.3")` oculto e proibido bloquear a thread principal em chamadas D-Bus.
   - Executar o cliente D-Bus (`org.freedesktop.portal.FileChooser`) em worker dedicado com timeout rígido de **`3 s`**, degradando automaticamente para `OverlayKind::PathPicker` em caso de timeout ou ausência de portal.

4. **Crates Bloqueadas:**
   - É **estritamente proibido** adicionar `rfd`, `ashpd`, `zbus <= 5`, `postcard`, `bitcode`, `rkyv`, `rusqlite`, `grep-searcher`, `memmap2` ou `clap` ao workspace.

5. **Locks de Sessão (`File::lock()`):**
   - **Jamais** aplicar `File::lock()` no próprio arquivo alvo de `fs::rename` (causa falha de rename no Windows e perda de lock em substituição de inode no POSIX).
   - Usar exclusivamente um arquivo **sidecar `.lock`** de inode imutável e definir `session_writer = false` para janelas secundárias abertas no mesmo workspace.

6. **Busca Global no Workspace sem `mmap` (`ripgrep#581`):**
   - Proibido `mmap` na busca global. Executar leitura sequencial em buffers de **`64 KiB`** com hints de SO (`FILE_FLAG_SEQUENTIAL_SCAN` no Windows, `POSIX_FADV_SEQUENTIAL` no Linux, `F_RDAHEAD` no macOS), filtro binário NUL nos primeiros **`8 KiB`** e tetos explícitos (`max_file_bytes`, `max_matches_per_file`, `max_total_matches`).
   - Manter contratos de tamanho em tempo de compilação:
     ```rust
     const _: () = assert!(core::mem::size_of::<SearchFileGroup>() == 32);
     const _: () = assert!(core::mem::size_of::<SearchMatchRow>() == 32);
     const _: () = assert!(core::mem::size_of::<SearchVisibleRow>() == 8);
     ```

7. **Replace All em Disco (`zed#23907` / `xcl#2941`):**
   - Resolver o alvo real de symlinks antes da escrita (sem destruir o symlink), preservar permissões POSIX (`mode`) e terminação de linha (`\r\n` vs `\n`), validar `FileFingerprint` pré-gravação (abortando se alterado externamente), chamar `sync_data()` antes do `fs::rename` e aplicar retry com backoff (`10/20/30/40 ms`) em `os error 5/32` no Windows.

8. **Reload Externo Não Destrutivo e `FileFingerprint`:**
   - Manter `const _: () = assert!(core::mem::size_of::<FileFingerprint>() == 112);` e atualizar `FileFingerprint` no `SaveCompleted`.
   - Recarregar arquivos Tier 1 (`<= 4 MiB`) via `imara-diff` sintetizando um `ChangeSet` reversível no histórico de Undo/Redo (inclusive no comando explícito `Reload from Disk` de abas sujas).

9. **CLI `stdin` e `--wait` (`mio#1377`):**
   - Ao ler entrada via `stdin` piped no TUI, reabrir `/dev/tty` com fallback `select(2)` no macOS (`CONIN$` no Windows) para leitura interativa.
   - Promover `stdin > 64 MiB` automaticamente para `BackingStore` Tier 2 cifrado, e suportar `--wait` aguardando o fechamento do documento/janela sem poluir a sessão persistente (`KODASESS v1`).

---

## 12. Disciplina de `unsafe` e Qualidade de Código

- `unsafe_op_in_unsafe_fn` e `clippy::undocumented_unsafe_blocks` estão configurados como **`deny`** no workspace.
- Todo bloco `unsafe` deve ser mínimo, isolado (ex.: kernels SIMD/SWAR em `unicode/`, wrappers de I/O posicional e `statfs`/`O_TMPFILE`/`CreateFileW` em `koda-text`, carregamento FFI via `libloading` em `koda-syntax`, isolamento de processos filho via `process_group`/Job Object exclusivamente em `koda-process`, primitivas PTY/ConPTY em `koda-term`, provedores nativos de clipboard Win32/macOS isolados no módulo de clipboard, ou handlers de crash em `sigaction`/`SetUnhandledExceptionFilter`) e precedido por comentário `// SAFETY:` provando formalmente todas as pré-condições.
- Após extração de `koda-process`, `koda-lsp`, `koda-plugin` e `koda-git` devem manter `#![forbid(unsafe_code)]`.
- Evite `.clone()` gratuito em caminhos quentes; prefira empréstimo (`&T`, `&str`, `&[u8]`) e pré-alocação quando o tamanho for conhecido.
- Toda API pública do workspace deve possuir documentação (`missing_docs = "warn"`).

---

## 13. Anti-Patterns Proibidos

- `enum Node { Internal(InternalNode), Leaf(LeafNode) }` — viola o Invariante 2 de `koda-text`.
- `memmap2` ou `mmap` retornando `&[u8]` no core — viola o Invariante 3 de `koda-text`.
- `line_to_string()` / `collect::<String>()` sobre uma linha lógica sem recorte de viewport — viola o Invariante 5 de `koda-text`.
- `Vec<Arc<Rope>>` como pilha de Undo/Redo ou descarte silencioso de `current.parent` no `History` — viola o Invariante 6 de `koda-text` e o Invariante 1 da Fase 7.
- Comparar `inline_bytes` em `TextBuffer::eq`, aumentar `FilePiece` acima de 56 B ou `TextSummary` acima de 48 B sem ADR — viola o Invariante 7 de `koda-text`.
- Despejar arquivos de spill em `tmpfs` (RAM) sem checar `statfs` no Linux, gravar texto em claro no spill, executar `fsync` por tecla no Crash-Recovery WAL ou habilitar WAL em disco sem opt-in (`recovery.mode = "off"` padrão) — viola os Invariantes 1 e 2 da Fase 7.
- Acumular caminhos temporários em vetor global `owned_temp_files` em vez de guarda RAII acoplado ao `Arc<Tier2Storage>`, ou deixar `self.root` como `empty_leaf()` em erro de `try_remove`/`try_insert` — viola os Invariantes 2 e 6 da Fase 7.
- Cortar silenciosamente cópias/recortes acima de `16 MiB`, bloquear a UI thread com `arboard` síncrono no caminho de texto, reter `16 MiB` em `Osc52Clipboard::last_copied`, omitir flags de exclusão de histórico/cloud em payloads grandes ou omitir `clearContents()` antes de `terminate:` no macOS — viola o Invariante 3 da Fase 7.
- Reintroduzir varreduras $O(V_{\text{rows}} \cdot S)$ ou $O(S \cdot V_{\text{rows}})$ em `build_pane_frame`, retrocesso ilimitado em `try_prev_grapheme_boundary` ou classificação de palavras por `char` quebrando grafemas/CRLF — viola o Invariante 6 da Fase 7.
- Manter god-objects (`EditorCore` monolítico), duplicar despacho `CoreEffect`/`WorkerEvent` entre `koda-app` e `koda-tui`, duplicar layout de chrome fora de `koda_core::chrome_layout`, usar `Box<dyn Trait>` no hot-path, usar `thread::sleep(50 ms)` em monitor de indexação, acoplar `koda-plugin` a `koda-lsp` após extração de `koda-process`, ou adicionar `trash`/`wasmi` em `koda-runtime` — viola os Invariantes 4 e 5 da Fase 7.
- Dependências de `winit`, `wgpu`, `tokio`, GUI toolkits, protocolos LSP ou runtimes de plugins dentro de `crates/koda-text` — viola o desacoplamento headless.
- Dependências de `winit`, `wgpu`, `skrifa`, `crossterm`, `tokio` ou `async-std` dentro de `crates/koda-core` — viola o Invariante 1 da Fase 2.
- Inicializar `wgpu` sem `MemoryHints::Manual` (4–8 MiB), com `desired_maximum_frame_latency > 1` ou com features `gles`/`webgpu` no build desktop padrão — viola o Invariante 2 da Fase 2.
- Texturas MSAA intermediárias, draw calls adicionais fora de `QuadInstance` + `GlyphInstance` ou renderização GPU acoplada fora de `SurfaceBackend` — viola o Invariante 3 da Fase 2.
- Uso de `cosmic-text` ou `swash` — viola o Invariante 4 da Fase 2.
- `ControlFlow::Poll`, emissão de redraw em `Occluded(true)` ou tradução manual de teclas físicas em vez de `KeyEvent::text` + IME — viola o Invariante 5 da Fase 2.
- Vigiar diretamente o arquivo alvo no `notify` sem vigiar o diretório pai nem aplicar *debounce* — viola o Invariante 6 da Fase 2 e o Invariante 6 da Fase 3.
- Persistir tokens de *syntax highlighting* ou matches de busca na `MarkTree` — viola o Invariante 1 da Fase 3.
- Usar `tree-sitter < 0.27.2`, embarcar `wasmtime`/`WasmStore` no binário padrão, fazer `drop` de `libloading::Library` ou omitir `parser.reset()` após cancelamento via `progress_callback` — viola o Invariante 2 da Fase 3.
- Executar Tree-sitter em arquivos que ultrapassem `max_syntax_bytes` ou `max_syntax_line_bytes`, rodar `QueryCursor` sem `set_byte_range`/`set_match_limit` ou fazer `drop` da `Tree` antiga na thread principal — viola o Invariante 3 da Fase 3.
- Executar busca Tier 2 passando pelo LRU Page Cache interativo do viewport ou acumular edições de `Replace All` fora de `ChangeSet` atômico / fallback streaming em disco — viola o Invariante 4 da Fase 3.
- Passar linha lógica inteira para `TextMeasurer::hit_test_x`, fazer seleção de palavra ilimitada no duplo clique ou adicionar `ropey`, `rayon`, `tokio` ou `serde` ao núcleo — viola o Invariante 5 da Fase 3.
- Derrubar a sessão ou corromper o estado ativo ao recarregar um `config.toml` inválido — viola o Invariante 6 da Fase 3.
- Adicionar `koda-lsp`, `serde_json`, `url`, `tokio` ou `smol` em `koda-text` ou `koda-core`, ou acoplar o protocolo LSP fora da fronteira `CoreEffect`/`WorkerEvent` + `WakeHandle` — viola o Invariante 1 da Fase 4.
- Usar `sonic-rs`, `lsp-types` legado com `fluent-uri`, omitir drenagem concorrente de `stderr` ou usar runtime async para o transporte LSP — viola o Invariante 2 da Fase 4.
- Executar binários configurados pelo repositório sem portão de Workspace Trust, deixar processos filhos fora de `process_group(0)`/Job Object ou encerrar servidores apenas com `SIGKILL`/`kill_on_drop` sem `shutdown` → `exit` → sinal gracioso → `waitpid` — viola o Invariante 3 da Fase 4.
- Enviar `contentChanges` múltiplos fora da ordem decrescente de offset, despachar requisição interativa sem barreira causal de `didChange`, aceitar respostas sem validar `(doc_id, lsp_version, generation)` ou enviar `didOpen`/`didChange` para documentos acima de `max_lsp_bytes`/`max_lsp_line_bytes` — viola o Invariante 4 da Fase 4.
- Armazenar diagnósticos/inlays fora da `MarkTree`, quebrar a virtualização 2D com `InlayMap` ou adicionar textura/draw call extra para undercurls em vez do SDF senoidal no Pass 1 (`QuadInstance` 32 B) — viola o Invariante 5 da Fase 4.
- Adicionar `koda-plugin`, `wasmi`, `wasmtime` ou `imara-diff` em `koda-text` ou `koda-core`, embarcar `wasmi_wasi` ou `wasmtime` JIT no build padrão, usar `serde` para parsear `plugin.toml` ou executar plugins na thread principal — viola o Invariante 1 da Fase 5.
- Expor `get_all_text()` ou `get_line()` sem teto aos plugins, ler arquivos Tier 2 passando pelo LRU Page Cache interativo, omitir `set_fuel`/`StoreLimits` (16 MiB) ou reter `wasmi::Store` sem reciclagem após picos de memória linear — viola o Invariante 2 da Fase 5.
- Aumentar `size_of::<SpanEntry>()` acima de 16 bytes ou misturar marcas de plugins nas camadas reservadas do núcleo (`0..=7`) sem alocação via `PluginLayerAllocator` nos bits `8..=31` — viola o Invariante 3 da Fase 5.
- Abrir diretórios desconhecidos como confiáveis por padrão, executar `.koda/` ou plugins `privileged` sem aprovação explícita (`:workspace-trust`) e pinagem SHA-256 em `$DATA_DIR/koda/workspace_trust/<sha256>.toml`, ou ignorar mutações em disco de `.koda/` sem transitar para `TrustState::StaleConfig` — viola o Invariante 4 da Fase 5.
- Invocar shells (`sh -c`, `cmd /C`), executar comandos fora da allowlist `exec_commands`, permitir `.bat`/`.cmd` no Windows, omitir validação anti-symlink/anti-`..`, permitir escrita em `.git/**`, usar `cap-primitives < 3.4.6` com `cap-std` ou habilitar `network = true` por padrão — viola o Invariante 5 da Fase 5.
- Substituir o buffer inteiro ao aplicar a saída de formatters CLI, plugins ou LSPs preguiçosos sem passar pelo diff em dois estágios com `imara-diff 0.2.0` (Histogram por linhas + refinamento intra-hunk Myers) — viola o Invariante 6 da Fase 5.
- Executar o binário `git` ou ler `.git/config` em `TrustState::Restricted` / `StaleConfig`, omitir qualquer flag de hardening obrigatória em comandos `git` (`--no-optional-locks`, `--no-pager`, `-c core.fsmonitor=false`, `-c core.hooksPath=/dev/null`, `-c diff.autoRefreshIndex=false`, `-c safe.bareRepository=explicit`, `-c protocol.allow=never`, `-c hook.post-index-change.enabled=false`, `--no-ext-diff`, `--no-textconv`), ou passar `--filters` ao `git cat-file` — viola o Invariante 1 da Fase 6A.
- Adicionar `koda-git`, `trash`, `notify`, `ignore`, `libgit2`/`git2` ou `gix` em `koda-core`, ou persistir hunks de diff Git / blame na `MarkTree`, aumentar `size_of::<GitHunk>()` acima de 16 bytes ou executar diff/blame sem o portão $O(1)$ de `TextSummary` (`<= 4 MiB`, `longest_row_bytes <= 32 KiB`) — viola o Invariante 2 da Fase 6A.
- Posicionar `FoldMap` fora do intervalo entre `InlayMap` e `TabMap` no `DisplayMap`, aumentar `size_of::<MergedFold>()` acima de 48 bytes, omitir o fast-path $O(1)$ para `F == 0` / Tier 2, permitir edições ou saltos de navegação dentro de folds fechados sem auto-abertura, ou mover cursores verticalmente em linhas lógicas em vez de `DisplayPoint` — viola o Invariante 3 da Fase 6A.
- Varrer recursivamente todo o diretório do workspace na abertura do File Tree, auto-expandir symlinks ou omitir rastreamento de ciclos por `(dev, ino)`, aumentar `size_of::<TreeNode>()` acima de 48 bytes, usar `RecursiveMode::Recursive` no Linux com `notify 9.0.0` (ou omitir `unwatch()` ao recolher pastas no Linux), acoplar `SidebarDock` como folha da árvore BSP `PaneNode`, ou adicionar draw calls GPU extras para a sidebar — viola o Invariante 4 da Fase 6A.
- Duplicar workers OS fora de `crates/koda-runtime`, acoplar `koda-runtime` a `winit`/`termina`/`arboard`, ou habilitar `wasm-plugins`/`desktop-trash` por padrão em `koda-tui` — viola o Invariante 1 da Fase 6B.
- Usar `crossterm`, `ratatui` ou `termwiz`, vazar `termina` fora de `TtyBackend`, ou rodar sondagem de startup sem `termina::Parser` local descartável drenando até `ground` com deadline rígido (150 ms local / 400 ms SSH) — viola o Invariante 2 da Fase 6B.
- Usar polling periódico (`poll(16ms)`), chamar `poll`/`kqueue` sobre `/dev/tty` no macOS em vez de `select(2)`, ignorar `O_NONBLOCK` herdado em `stdout` ou entrar em pânico em `BrokenPipe` — viola o Invariante 3 da Fase 6B.
- Omitir `restore_terminal_raw()` idempotente no `Drop`, `panic::set_hook`, sinais Unix *async-signal-safe* (`write`/`tcsetattr`, nunca `ioctl`) ou `SetConsoleCtrlHandler`, ou emitir `CSI < u` após `CSI ? 1049 l` / usar `CSI 2 SP q` em vez de `CSI 0 SP q` — viola o Invariante 4 da Fase 6B.
- Aumentar `size_of::<ScreenCell>()` acima de 24 bytes, duplicar `ScreenCell`/`PackedColor` fora de `koda-core::cell`, deixar células `CONTINUATION` órfãs, atribuir largura 2 a `U+FF9E`/`U+FF9F`, omitir `CUP` após `COMPLEX_GRAPHEME`, usar formato incorreto de undercurl SGR (`4:3` + `58:2::R:G:B`), ler clipboard via OSC 52 em vez de Bracketed Paste (`2004`) com timeout, ou exceder `74_984` B no OSC 52 — viola o Invariante 5 da Fase 6B.
- Usar `portable-pty` ou `alacritty_terminal`, habilitar features transitivas extras em `vte`, vazar lógica fora de `TermEngine`, ou permitir scrollback ilimitado acima do teto em bytes (`max_scrollback_bytes = 8 MiB` padrão) — viola o Invariante 1 da Fase 6C.
- Habilitar `PSEUDOCONSOLE_INHERIT_CURSOR` no Windows, deixar `pty_in_read`/`pty_out_write` abertos após `CreatePseudoConsole`, chamar `ResumeThread` antes de anexar o processo filho ao `Job Object` (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), omitir sondagem dinâmica de `ReleasePseudoConsole`, ou omitir `setsid()`/`TIOCSCTTY`, reset de sinais no `pre_exec` e `killpg(-pgid, SIGHUP)` → `SIGKILL` + `waitpid` no Unix — viola o Invariante 2 da Fase 6C.
- Aceitar `OSC 7` com host remoto (sessões SSH) ou fora de `file://`, abrir links `OSC 8` fora da allowlist `http`/`https`/`mailto`, ou interceptar `Ctrl+C`/`Esc`/`Ctrl+D`/`Tab` em `FocusTarget::Terminal` em vez de separar `FocusTarget::TerminalCopyMode` — viola o Invariante 3 da Fase 6C.
- Carregar `.dll`/`.so`/`.dylib` via `libloading::Library::new()` sem validação prévia de hash SHA-256 ou compilar artefatos Linux com piso acima de `glibc 2.28` — viola o Invariante 4 da Fase 6C.
- Gravar conteúdo de heap, buffers ou caminhos do projeto em crash reports, omitir permissões `0o600` em `$DATA_DIR/koda/crashes/`, usar handlers não-*async-signal-safe* em `sigaction` (`SA_ONSTACK`) ou realizar tráfego de rede no crash reporter — viola o Invariante 5 da Fase 6C.
- Passar `parent_hwnd` da thread principal para `IFileOpenDialog::Show(parent_hwnd)` em worker STA no Windows (`Winc#382`), omitir `EnableWindow` RAII ou omitir `FOS_DONTADDTORECENT | FOS_NOCHANGEDIR` — viola o Invariante 1 da Fase 7 (`ADR-013`).
- Chamar `runModal` dentro do loop `winit` ou reter mutex não-recursivo durante `beginSheetModalForWindow:completionHandler:` no macOS (`figcraft#250`) — viola o Invariante 2 da Fase 7 (`ADR-013`).
- Executar `dlopen("libdbus-1.so.3")` oculto ou bloquear a thread principal em D-Bus no Linux (`vectorcraft#592` / `photocraft#621`) sem worker + timeout de `3 s` + fallback `OverlayKind::PathPicker` — viola o Invariante 3 da Fase 7 (`ADR-013`).
- Adicionar `rfd`, `ashpd`, `zbus <= 5`, `postcard`, `bitcode`, `rkyv`, `rusqlite`, `grep-searcher`, `memmap2` ou `clap` — viola o Invariante 4 da Fase 7 (`ADR-013`).
- Aplicar `File::lock()` no próprio arquivo alvo de `fs::rename` em vez de sidecar `.lock` de inode imutável, ou permitir gravação de sessão em janela secundária (`session_writer = false`) — viola o Invariante 5 da Fase 7 (`ADR-013`).
- Usar `mmap` na busca global (`ripgrep#581`), omitir hints sequenciais de SO / buffers de `64 KiB` / filtro NUL nos primeiros `8 KiB` / tetos explícitos, ou violar os tamanhos de `SearchFileGroup` (32 B), `SearchMatchRow` (32 B) e `SearchVisibleRow` (8 B) — viola o Invariante 6 da Fase 7 (`ADR-013`).
- Gravar Replace All em disco sem resolver symlinks, sem preservar permissões POSIX / `\r\n`, sem validar `FileFingerprint` pré-gravação, sem `sync_data()` ou sem retry backoff (`10/20/30/40 ms`) em `os error 5/32` no Windows (`zed#23907` / `xcl#2941`) — viola o Invariante 7 da Fase 7 (`ADR-013`).
- Omitir atualização de `FileFingerprint` (112 B) no `SaveCompleted` ou substituir buffer inteiro no reload externo Tier 1 (`<= 4 MiB`) em vez de sintetizar `ChangeSet` reversível via `imara-diff` — viola o Invariante 8 da Fase 7 (`ADR-013`).
- Ler `stdin` piped no TUI sem reabrir `/dev/tty` com fallback `select(2)` no macOS (`CONIN$` no Windows, `mio#1377`), manter `stdin > 64 MiB` em RAM em vez de promover para `BackingStore` Tier 2 cifrado, ou poluir a sessão persistente com `--wait` — viola o Invariante 9 da Fase 7 (`ADR-013`).
- `unwrap()` ou `expect()` em caminhos alcançáveis por entrada de usuário ou falhas de I/O.

---

## 14. Skills e Validação Obrigatória

Consulte as skills instaladas em `.agents/skills/` para diretrizes idiomáticas de Rust, performance, segurança de memória, revisão de código, Clean Code, filosofia de design de software e SOLID.

Antes de concluir qualquer alteração ou commit, execute e garanta zero erros e zero warnings:

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo tree -p koda-tui
```

Valide também os guardas de regressão em marcos que alterem `koda-text`, `koda-core`, `koda-runtime` ou `koda-tui`:
- `cargo test -p koda-core --test dhat_render_frame_zero_alloc` (0 alocações/frame);
- `cargo test -p koda-core --test dhat_terminal_160x50_zero_alloc` (0 alocações/frame);
- `cargo test -p koda-tui --test tui_30m_e2e` e `memory_30m_terminal_guard` (`Peak Working Set <= 16 MiB` sobre 30M linhas);
- `cargo test -p koda-text --test dhat_undo_30m -- --ignored` e `dhat_etapa3_targets -- --ignored`.
