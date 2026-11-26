# AGENTS.md — Governança Arquitetural do `koda-edit`

Este arquivo define as regras obrigatórias para qualquer engenheiro humano ou agente de IA que criar, modificar ou revisar código neste repositório. Nenhuma conveniência local pode violar os invariantes abaixo.

---

## 1. Princípios de Engenharia

- **DRY com discernimento:** extraia lógica duplicada real, mas não crie abstrações genéricas antes da necessidade concreta.
- **Funções pequenas e coesas:** cada função deve fazer uma única coisa bem definida, com fluxo claro e sem efeitos colaterais ocultos.
- **Módulos profundos, zero abstrações prematuras:** esconda complexidade atrás de interfaces simples e estáveis; evite *traits*, camadas de indireção ou *crates* vazios sem consumidor real.
- **Zero dependências desnecessárias:** cada nova dependência no `Cargo.toml` deve justificar seu custo de compilação, superfície de segurança e tamanho binário. Prefira `core`/`std` quando suficiente.
- **Privacy-first por construção:** zero telemetria, zero chamadas de rede silenciosas, zero coleta de métricas externas.
- **Separação estrita de camadas (sem acoplamento reverso):**
  - `crates/koda-text` é uma *Text Engine* puramente headless. Nunca introduza dependências de UI, sistema de janelas, GPU, fontes de sistema operacional ou LSP dentro de `koda-text`.
  - `crates/koda-syntax` é o motor headless de análise e destaque sintático incremental construído exclusivamente sobre `koda-text`. Nunca introduza dependências de UI, janela, GPU, `koda-core`, `koda-render`, `koda-app` ou runtimes async dentro de `koda-syntax`.
  - `crates/koda-core` é um orquestrador puramente headless construído sobre `koda-text` (e consumidor opcional de contratos de `koda-syntax`). Nunca introduza dependências de janela, renderização, tipografia, TUI ou runtimes async dentro de `koda-core`.
  - `crates/koda-render` isola a renderização GPU e a pilha tipográfica atrás de `SurfaceBackend`, traduzindo `koda_core::RenderFrame` em instâncias GPU sem conhecer o loop de eventos (`ApplicationHandler`) nem mutar o estado de sessão de `koda-core`.
  - `crates/koda-app` é a casca fina executável (`bin koda`) que conecta o loop `winit` ao `koda-core` e ao `koda-render`.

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
   - O acesso Tier 2 a arquivos grandes deve usar exclusivamente I/O posicional (`read_at` em Unix / `seek_read` em Windows) combinado com o LRU Page Cache em `storage/`.

4. **Fronteiras de folhas íntegras (UTF-8 e CRLF):**
   - Nunca divida uma sequência UTF-8 multibyte entre folhas adjacentes.
   - Nunca divida um par `\r\n` (CRLF) entre fronteiras de folhas adjacentes (`\r` no fim de uma folha e `\n` no início da próxima é estritamente proibido).

5. **Virtualização estritamente 2D (`O(log N + W_viewport)`):**
   - Nunca materialize, aloque ou meça uma linha lógica inteira sem limite horizontal (ex.: linhas minificadas de dezenas de megabytes não podem degradar memória ou latência).
   - Toda consulta de layout, wrapping e renderização em `layout/` deve ser limitada à janela visível (`Viewport2D`) com complexidade `O(log N + W_viewport)`.

6. **Snapshots CoW (`Arc`) vs. Histórico Invertível (`ChangeSet`):**
   - Snapshots *Copy-on-Write* via `Arc` existem **exclusivamente** para concorrência efêmera $O(1)$ (ex.: leitura em background para renderização, busca ou indexação enquanto a thread principal edita).
   - Undo/Redo **não** deve reter árvores inteiras de snapshots; deve usar `ChangeSet` invertível armazenado em uma árvore de revisões em `edit/`.

7. **Asserções de tamanho em tempo de compilação obrigatórias:**
   - O orçamento de memória e alinhamento em cache das estruturas centrais é contrato de compilação obrigatório em plataformas de 64 bits:
     ```rust
     const _: () = assert!(core::mem::size_of::<TextSummary>() == 40);
     const _: () = assert!(core::mem::size_of::<FilePiece>() == 56);
     ```
   - Qualquer alteração que aumente o tamanho dessas structs falha o build e exige ADR explícito antes de ser considerada.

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
   - Em arquivos Tier 2 (> 64 MiB), a busca deve **contornar o LRU Page Cache interativo** do viewport e usar leitura posicional direta com um anel local privado de `4 × 64 KiB` (256 KiB fixos) na thread de busca.
   - `Replace All` deve executar em passagem única atômica via `ChangeSet`, ou em modo streaming gravando para arquivo temporário seguido de reabertura Tier 2 caso exceda o orçamento de materialização em RAM.

5. **Tetos em Operações Locais e Higiene de Crates:**
   - Seleção de palavra no duplo clique limitada a uma janela local de ±256–512 bytes (nunca varrer uma linha lógica inteira).
   - `TextMeasurer::hit_test_x` recebe exclusivamente a fatia recortada do `Viewport2D`.
   - É **estritamente proibido** adicionar `ropey`, `rayon`, `tokio` ou `serde` ao núcleo; utilizar `toml-spanner` (sem `serde`), `ignore` e `frizbee` (`default-features = false, features = ["std"]`).

6. **Monitoramento Resiliente de `config.toml`:**
   - Vigiar o **diretório pai** de `config.toml` via `notify` com *debounce* explícito.
   - Validar o arquivo fora do caminho crítico e aplicar `Arc<EditorConfig>` atomicamente; erros de sintaxe ou validação jamais podem derrubar a sessão ou descartar a configuração válida anterior.

---

## 5. Disciplina de `unsafe` e Qualidade de Código

- `unsafe_op_in_unsafe_fn` e `clippy::undocumented_unsafe_blocks` estão configurados como **`deny`** no workspace.
- Todo bloco `unsafe` deve ser mínimo, isolado (ex.: kernels SIMD/SWAR em `unicode/`, wrappers de I/O posicional ou carregamento FFI via `libloading` em `koda-syntax`) e precedido por comentário `// SAFETY:` provando formalmente todas as pré-condições.
- Evite `.clone()` gratuito em caminhos quentes; prefira empréstimo (`&T`, `&str`, `&[u8]`) e pré-alocação quando o tamanho for conhecido.
- Toda API pública do workspace deve possuir documentação (`missing_docs = "warn"`).

---

## 6. Anti-Patterns Proibidos

- `enum Node { Internal(InternalNode), Leaf(LeafNode) }` — viola o Invariante 2 de `koda-text`.
- `memmap2` ou `mmap` retornando `&[u8]` no core — viola o Invariante 3 de `koda-text`.
- `line_to_string()` / `collect::<String>()` sobre uma linha lógica sem recorte de viewport — viola o Invariante 5 de `koda-text`.
- `Vec<Arc<Rope>>` como pilha de Undo/Redo — viola o Invariante 6 de `koda-text`.
- Dependências de `winit`, `wgpu`, `tokio`, GUI toolkits ou protocolos LSP dentro de `crates/koda-text` — viola o desacoplamento headless.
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
- `unwrap()` ou `expect()` em caminhos alcançáveis por entrada de usuário ou falhas de I/O.

---

## 7. Skills e Validação Obrigatória

Consulte as skills instaladas em `.agents/skills/` para diretrizes idiomáticas de Rust, performance, segurança de memória, revisão de código, Clean Code, filosofia de design de software e SOLID.

Antes de concluir qualquer alteração ou commit, execute e garanta zero erros e zero warnings:

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
