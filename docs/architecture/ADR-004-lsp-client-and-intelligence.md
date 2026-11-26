# ADR-004: Arquitetura da Fase 4 — Cliente LSP 3.17/3.18 (`koda-lsp`), Inteligência de Código e Undercurls SDF

- **Status:** Aceito
- **Data:** 2026-11-26
- **Escopo:** `crates/koda-lsp`, `crates/koda-text`, `crates/koda-core`, `crates/koda-render`, `crates/koda-app`
- **Pré-requisitos:** [ADR-001](ADR-001-text-engine-core.md) (`koda-text`), [ADR-002](ADR-002-core-and-gpu-render.md) (`koda-core`, `koda-render`, `koda-app`) e [ADR-003](ADR-003-marks-search-syntax.md) (`MarkTree`, busca Dual-Tier e `koda-syntax`)

---

## 1. Contexto e Requisitos

Com a Fase 3 concluída (`MarkTree` persistente em `koda-text`, busca/substituição Dual-Tier streaming, abas BSP, mouse/pickers e `koda-syntax` com Tree-sitter 0.27.2), o `koda-edit` já oferece usabilidade diária sólida para edição de texto e código. A **Fase 4** introduz **inteligência semântica via Language Server Protocol (LSP 3.17/3.18)** — cobrindo diagnósticos em tempo real, *Inlay Hints*, *Completion*, *Hover*, *Go to Definition*, *References*, *Code Actions*, *Rename* e *Signature Help* — sem violar nenhum dos pilares de arquitetura estabelecidos nas fases anteriores:

1. **`koda-core` 100% síncrono e headless:** zero dependências de JSON, URIs, sockets/pipes ou runtimes async (`tokio`/`smol`).
2. **Zero degradação em arquivos gigantes (Tier 2 / linhas minificadas):** um arquivo de 500 MiB ou JSON minificado de linha única jamais pode disparar serialização de megabytes em JSON-RPC nem travar servidores de linguagem.
3. **Resiliência de processos e segurança (*Workspace Trust*):** processos filhos de servidores externos não podem executar código não confiável silenciosamente, não podem travar em *deadlock* de `stderr` e nunca podem virar processos órfãos/zumbis ao encerrar o editor.
4. **Orçamento estrito de renderização (2 Draw Calls):** diagnósticos (*undercurls* senoidais) e *Inlay Hints* devem operar integralmente dentro da arquitetura existente de **2 draw calls instanciados** (`QuadInstance` 32 B + `GlyphInstance` 32 B), sem texturas auxiliares nem MSAA.

---

## 2. Topologia Atualizada do Workspace

O grafo de dependências permanece um DAG acíclico rigoroso. O novo crate `crates/koda-lsp` depende apenas de `crates/koda-text` dentro do workspace (para `BufferSnapshot`, `TextSummary`, `ByteOffset`, conversões UTF-8/UTF-16 e `TextEditEvent`), enquanto `crates/koda-app` atua como integrador entre `koda-core` (`CoreEffect` / `WorkerEvent` + `WakeHandle`) e o coordenador de servidores de `koda-lsp`:

```text
                       ┌───────────────────────────────────────────────┐
                       │             koda-app  (bin `koda`)            │
                       │   winit, IME, DirtyFlags, WakeHandle,         │
                       │   WorkerPool (I/O, Search, Syntax, LSP)       │
                       └───────────────────────┬───────────────────────┘
                                               │
           ┌───────────────────┬───────────────┴───────────────┬───────────────────┐
           ▼                   ▼                               ▼                   ▼
┌────────────────────┐ ┌────────────────────┐       ┌────────────────────┐ ┌────────────────────┐
│     koda-core      │ │    koda-render     │       │    koda-syntax     │ │      koda-lsp      │
│  100% síncrono,    │ │  SurfaceBackend,   │       │  Tree-sitter       │ │  LSP 3.17/3.18,    │
│  CoreEffect,       │ │  wgpu 2 DC,        │       │  0.27.2,           │ │  std::thread I/O,  │
│  InlayMap/Overlays,│ │  Undercurl SDF     │       │  GrammarProvider,  │ │  crossbeam,        │
│  zero serde/async  │ │  em QuadInstance   │       │  HighlightSpan VP  │ │  serde_json+url    │
└─────────┬──────────┘ └─────────┬──────────┘       └─────────┬──────────┘ └─────────┬──────────┘
          │                      │                            │                      │
          └──────────────────────┴──────────────┬─────────────┴──────────────────────┘
                                                ▼
                       ┌───────────────────────────────────────────────┐
                       │                   koda-text                   │
                       │  B+ Tree Dual-Tier, MarkTree (Bias::Left/     │
                       │  Right), TextSummary, DisplayMap, Viewport2D  │
                       └───────────────────────────────────────────────┘
```

### Fronteiras Obrigatórias

- **`koda-text`:** permanece 100% agnóstico a LSP, JSON e processos; expõe `TextSummary`, `BufferSnapshot`, conversões UTF-8/UTF-16 em $O(\log N)$ e a `MarkTree` em camadas (usada por diagnósticos e *inlays*).
- **`koda-core`:** **jamais** depende de `koda-lsp`, `serde_json`, `url`, `tokio` ou `smol`. Modela intenções LSP como dados puros em `CoreEffect` (ex.: abrir/sincronizar/fechar documento, solicitar *hover*/*completion*/*definition*/*inlay hints*, cancelar requisição) e consome resultados tipados devolvidos pelo host.
- **`koda-lsp`:** concentra todo o protocolo JSON-RPC 2.0, framing `Content-Length`, serialização `serde_json` (`Box<RawValue>`), URIs `url::Url`, controle de processos filhos e máquina de estados por servidor; nunca depende de `koda-core`, `koda-render`, `koda-app`, `winit`, `wgpu` ou runtimes async.
- **`koda-app`:** traduz `CoreEffect` em comandos ao coordenador `koda-lsp`, recebe `WorkerEvent` pelo canal de retorno e acorda o loop `winit` (`ControlFlow::Wait`) via `WakeHandle` coalescido (garantindo um único `EventLoopProxy::send_event` enquanto houver wakeup pendente).

---

## 3. Decisões Arquiteturais

### 3.1. Isolamento Total do LSP e Fronteira `CoreEffect` / `WorkerEvent`

Em vez de acoplar clientes assíncronos dentro do estado do editor ou introduzir um runtime `tokio`/`smol` no processo, toda a interação com servidores LSP segue o mesmo padrão determinístico de efeitos da Fase 2/3:

```text
EditorCore (thread principal, síncrono, 100% testável)
   │  emite CoreEffect::Lsp* (doc_id, lsp_version, generation, BufferSnapshot / edits)
   ▼
koda-app (dispatcher + WakeHandle coalescido)
   │  envia comando via crossbeam-channel
   ▼
koda-lsp Coordinator (std::thread)
   │  gerencia ciclo de vida, barreira causal e multiplexação de servidores
   ▼  emite WorkerEvent::Lsp* + wake_handle.wake()
koda-app (EventLoop::user_event → EditorCore::apply_lsp_event)
```

**Consequências:**
- O núcleo `koda-core` permanece determinístico e testável em testes unitários puramente síncronos (simulando respostas LSP com latência zero e sem `spawn` de processos reais).
- O custo de compilação de `serde_json` e `url` fica estritamente confinado a `crates/koda-lsp` (e ao binário final via `koda-app`), mantendo `koda-text`, `koda-syntax`, `koda-core` e `koda-render` livres de `serde`.
- O `WakeHandle` coalescido impede tempestades de *wakeups* no loop `winit` quando um servidor envia dezenas de notificações (`$/progress`, `publishDiagnostics`, `window/logMessage`) em rajada.

---

### 3.2. Transporte JSON-RPC 2.0 Próprio, Drenagem de `stderr` e Serialização Segura

#### 1. Arquitetura de Threads por Servidor (`std::thread` + `crossbeam-channel`)

Cada servidor de linguagem ativo executa em um conjunto enxuto e previsível de threads do SO, sem runtime async:

```text
                          ┌────────────────────────────────────────┐
                          │       LSP Coordinator (std::thread)    │
                          │  crossbeam::select! sobre comandos do  │
                          │  app, mensagens dos readers e timers   │
                          └──────┬───────────────▲───────────▲─────┘
                                 │ bounded/unb.  │           │
                                 ▼               │           │
                         ┌───────────────┐ ┌─────────────┐ ┌──────────────┐
                         │ Writer Thread │ │Reader Thread│ │Stderr Thread │
                         │  stdin pipe   │ │ stdout pipe │ │ stderr pipe  │
                         │Content-Length │ │Content-Len  │ │ dreno ring   │
                         │ + flush       │ │ parser      │ │ buffer log   │
                         └───────┬───────┘ └──────▲──────┘ └──────▲───────┘
                                 ▼                │               │
                         ┌────────────────────────────────────────────────┐
                         │  Language Server Child Process (isolated group)│
                         └────────────────────────────────────────────────┘
```

- **Framing `Content-Length` próprio:** o *reader* lê cabeçalhos HTTP-like (`Content-Length: <N>\r\n\r\n`, tolerando cabeçalhos opcionais como `Content-Type` em modo *case-insensitive*, com teto máximo defensivo de tamanho de payload para prevenir OOM em saída corrompida) e lê exatamente `N` bytes do `stdout` com `BufReader`. O *writer* serializa o payload JSON em buffer contíguo e grava `Content-Length: <N>\r\n\r\n<payload>` seguido de `flush()` imediato.
- **Drenagem obrigatória de `stderr` em paralelo:** muitos servidores LSP (`rust-analyzer`, `clangd`, `pyright`, `tsserver`) escrevem diagnósticos internos, *stack traces* ou logs verbosos em `stderr`. Se `stderr` for redirecionado via pipe e não for drenado continuamente por uma thread dedicada, o buffer de pipe do SO (tipicamente 4–64 KiB) enche e bloqueia permanentemente o servidor filho em `write(2)` (*pipe deadlock*). A thread dedicada de `stderr` drena linhas continuamente para um *ring buffer* limitado em memória (disponível para diagnóstico/log na UI) sem jamais bloquear o processo filho.
- **Coordenador via `crossbeam-channel`:** centraliza o roteamento de mensagens de entrada/saída, filas de `didChange` pendentes, tabela de requisições *in-flight* (`RequestId -> PendingRequest`) e timeouts de encerramento usando `crossbeam_channel::select!`, com zero `tokio` ou `smol`.

#### 2. Serialização Segura (`serde_json` + `Box<RawValue>`) e Rejeições Explícitas

- **Envelope com `serde_json::value::RawValue`:** toda mensagem JSON-RPC 2.0 recebida é desserializada primeiro em um envelope mínimo contendo `jsonrpc`, `id: Option<RequestId>`, `method: Option<CompactString>`, `params: Option<Box<RawValue>>`, `result: Option<Box<RawValue>>` e `error: Option<ResponseError>`.
  - **Vantagens:** permite roteamento por `method`/`id` sem alocar árvore genérica `serde_json::Value`; respostas obsoletas (canceladas ou com `(doc_id, lsp_version, generation)` inválido) são descartadas em $O(1)$ sem sequer desserializar o corpo `result` (ex.: listas com milhares de `CompletionItem`); erros de schema em uma notificação isolada não corrompem o transporte.
- **Proibido `sonic-rs`:** `sonic-rs` depende de caminhos `unsafe` agressivos com SIMD específico de arquitetura e cobertura desigual entre plataformas/edge-cases UTF-8. Como o gargalo de LSP reside no I/O IPC e no servidor externo, `serde_json` (100% seguro, maduro, com feature `raw_value`) oferece previsibilidade e segurança superiores sem risco de UB.
- **Proibido `lsp-types` legado com `fluent-uri` — usar `url::Url`:** versões recentes do `lsp-types` migraram para `fluent-uri` (com histórico de incompatibilidades em caminhos Windows `file:///C:/...`, normalização de letras de unidade e *percent-encoding* inconsistente frente a servidores reais), além de carregar centenas de tipos legados pesados. O `koda-lsp` define tipos enxutos e idiomáticos alinhados estritamente ao **LSP 3.17/3.18** usando **`url::Url`** (`Url::from_file_path` / `Url::to_file_path`) com normalização determinística cross-platform (incluindo *drive letters* Windows e espaços/acentos UTF-8).

---

### 3.3. Gestão Segura de Processos Filhos e *Workspace Trust*

Servidores LSP são binários arbitrários executados localmente. Gerenciá-los de forma ingênua cria vulnerabilidades graves de execução de código (RCE ao abrir um repositório malicioso) e vazamento de processos pesados (`rust-analyzer` / `clangd` consumindo gigabytes de RAM em background após fechar o editor).

1. **Inicialização sob demanda (*Lazy Start*):**
   Nenhum servidor de linguagem é iniciado no startup do `koda-edit`. Um servidor só é instanciado quando o usuário abre o primeiro documento compatível com sua linguagem (e aprovado pela guarda Tier 2). Múltiplos documentos da mesma linguagem no mesmo workspace compartilham o mesmo processo servidor.
2. **Portão de *Workspace Trust*:**
   - Configurações globais do usuário (`~/.config/koda/config.toml`) definem servidores confiáveis instalados pelo próprio usuário.
   - Qualquer binário, caminho executável, argumento ou `initializationOptions` declarado em configuração local do repositório (`.koda/lsp.toml` ou equivalente) **não pode ser executado** enquanto o diretório raiz do workspace não for explicitamente aprovado pelo usuário no portão de **Workspace Trust** (armazenado fora do repositório, na configuração local do usuário).
   - Em modo *Untrusted*, o editor continua plenamente funcional (edição, busca, Tree-sitter nativo confiável), exibindo aviso não-intrusivo e bloqueando a execução de binários controlados pelo repositório.
3. **Isolamento de Grupo de Processos por Servidor:**
   Servidores de linguagem frequentemente geram subprocessos próprios (`cargo metadata`, `rustc`, `proc-macro-srv`, `node`).
   - **Unix (`Linux`/`macOS`):** o processo filho é criado em seu próprio grupo de processos via `CommandExt::process_group(0)` (`setpgid(0, 0)`), permitindo sinalizar toda a árvore de descendentes com `killpg(-pgid, ...)`.
   - **Windows:** cada servidor é associado imediatamente a um **Windows Job Object** configurado com `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Caso o `koda-edit` termine abruptamente (ou feche o handle do Job após timeout), o kernel do Windows garante o encerramento automático de toda a árvore de processos do servidor sem deixar órfãos.
   - Todo wrapper `unsafe` de FFI do SO (`process_group` / `CreateJobObjectW` / `AssignProcessToJobObject` / `SetInformationJobObject`) é mínimo, encapsulado em módulo dedicado de processo em `koda-lsp` e acompanhado de justificativa `// SAFETY:` formal (Invariante de `unsafe`).
4. **Sequência Determinística de Encerramento (Proibido apenas `SIGKILL`/`kill_on_drop`):**
   Matar abruptamente um servidor corrompe caches incrementais em disco (`target/`, `.clangd/`, índices SQLite) e deixa processos zumbis se o pai não coletar o status de saída. O encerramento segue obrigatoriamente 4 estágios:
   1. Enviar requisição JSON-RPC **`shutdown`** e aguardar resposta (timeout configurável, ex.: 1500 ms).
   2. Enviar notificação JSON-RPC **`exit`** e fechar o `stdin` do processo filho.
   3. Aguardar saída voluntária dentro de uma janela curta (ex.: 500 ms); se ainda vivo, enviar **sinal gracioso** ao grupo (`SIGTERM` em `-pgid` no Unix; encerramento gracioso / fechamento de canais no Windows) e aguardar nova janela curta antes de escalar para `SIGKILL` / `TerminateJobObject` como último recurso.
   4. Executar **`waitpid` / `Child::wait()` explícito** em todas as trajetórias para coletar o código de saída e impedir processos zumbis.

---

### 3.4. Sincronização Causal UTF-8/UTF-16, Versionamento e Guarda Tier 2

A causa número um de bugs sutis em clientes LSP é a dessincronização entre o estado do documento no editor e o estado visto pelo servidor (especialmente sob digitação rápida, multi-cursor, *Undo/Redo* e caracteres fora do BMP como emojis de 4 bytes UTF-8 / 2 *code units* UTF-16).

#### 1. Negociação de Encoding (`positionEncodings: ["utf-8", "utf-16"]`)

- No handshake `initialize`, o cliente anuncia explicitamente `capabilities.general.positionEncodings = ["utf-8", "utf-16"]` (preferindo `utf-8` quando suportado por servidores modernos como `rust-analyzer` e `clangd` para mapeamento direto em `ByteOffset`, e recaindo transparentemente para `utf-16` quando o servidor responde `utf-16` ou omite o campo conforme padrão LSP 3.17).
- `koda-text` já mantém `TextSummary` (40 B, ADR-001) com contadores exatos de `utf16_len` por subárvore, garantindo conversão `ByteOffset <-> (line, character_utf16)` e `ByteOffset <-> (line, byte_col)` em $O(\log N)$ sem escanear o documento inteiro.

#### 2. Serialização de `contentChanges` Múltiplos em Ordem Decrescente de Offset

- Em edições multi-cursor ou transações atômicas (`ChangeSet` com múltiplos hunks), o LSP especifica que os elementos de `contentChanges` são aplicados **sequencialmente** pelo servidor, cada um sobre o estado resultante do anterior.
- Se as alterações fossem enviadas em ordem crescente de offset, a primeira alteração deslocaria as posições de todas as alterações subsequentes.
- **Regra obrigatória:** antes de serializar `textDocument/didChange`, os hunks de uma mesma transação devem ser ordenados em **ordem estritamente decrescente de offset** (`start_byte` do maior para o menor) sobre o snapshot pré-edição. Como editar um sufixo nunca altera as coordenadas `(line, character)` de qualquer prefixo anterior, todos os intervalos permanecem exatos sem recalcular offsets intermediários.

#### 3. Barreira Causal (*Causal Flush Barrier*)

- Edições de texto podem ser coalescidas brevemente para reduzir tráfego IPC, mas **nenhuma requisição interativa** (`hover`, `completion`, `definition`, `references`, `inlayHint`, `codeAction`, `rename`, `signatureHelp`) pode ultrapassar um `didChange` pendente.
- Antes de gravar qualquer requisição interativa no *writer* do servidor, o coordenador impõe uma **barreira causal**: drena e envia imediatamente todos os `textDocument/didChange` pendentes até a `lsp_version` atual do documento, garantindo que o servidor responda sempre sobre uma revisão causalmente consistente.

#### 4. Cancelamento Cooperativo (`$/cancelRequest`) e Validação `(doc_id, lsp_version, generation)`

- Quando o cursor se move, o texto muda ou o usuário dispara nova consulta da mesma categoria (ex.: nova tecla durante *completion* ou *hover*), o cliente emite `$/cancelRequest` para o `RequestId` anterior e incrementa a `generation` monotônica daquela operação.
- Como `$/cancelRequest` é *best-effort* (o servidor pode já ter gravado a resposta no pipe antes de ler o cancelamento), **toda resposta** é validada contra a tripla **`(doc_id, lsp_version, generation)`**:
  - Se `doc_id` foi fechado, `lsp_version` diverge da versão atual (para operações sensíveis à posição/texto) ou `generation` é inferior à geração ativa, a resposta é descartada imediatamente (antes mesmo de desserializar `Box<RawValue>` quando possível), eliminando *race conditions* e *ghost popups*.

#### 5. Guarda Tier 2 em $O(1)$ via `TextSummary`

Seguindo a mesma filosofia da Camada 1 do `koda-syntax` (ADR-003), o subsistema LSP nunca envia arquivos massivos ou minificados pelo pipe JSON-RPC:

- Antes de emitir `textDocument/didOpen` (e a cada transição que ultrapasse o teto em `didChange`), o cliente verifica em $O(1)$ o `TextSummary` da raiz da B+ Tree:
  - `summary.bytes <= max_lsp_bytes` (padrão configurável, ex.: **2–4 MiB**).
  - `summary.longest_row_bytes <= max_lsp_line_bytes` (padrão configurável, ex.: **16–32 KiB**).
- Se qualquer limite for excedido:
  - `didOpen` é bloqueado (o documento opera em modo degradado sem LSP, com indicação discreta na barra de status).
  - Se um documento aberto crescer além do limite durante edição, o cliente emite `textDocument/didClose` e interrompe o envio de `didChange` subsequentes, evitando travamentos no servidor e explosão de memória na serialização JSON.

---

### 3.5. `MarkTree`, `InlayMap` e Undercurls SDF em 2 Draw Calls

#### 1. Diagnósticos e *Inlay Hints* na `MarkTree`

Em plena conformidade com o Invariante 1 da Fase 3 (ADR-003), diagnósticos e *Inlay Hints* são **anotações esparsas com identidade própria** que precisam acompanhar edições do usuário instantaneamente enquanto o servidor ainda recalcula a nova versão:

- **Diagnósticos (`LAYER_LSP_DIAGNOSTICS`):** armazenados como intervalos na `MarkTree` de `koda-text` com gravidade explícita (`start_bias = Bias::Right`, `end_bias = Bias::Left` para evitar que digitar imediatamente antes ou depois de um erro expanda artificialmente o sublinhado, ou ajuste adequado para spans vazios de ponto), associados por `MarkId` à tabela compacta de metadados de diagnóstico (severidade `Error`/`Warning`/`Info`/`Hint`, código, fonte, mensagem).
- **Inlay Hints (`LAYER_LSP_INLAYS`):** armazenados como âncoras pontuais (`start == end`) em camada dedicada da `MarkTree` com gravidade **`Bias::Right`** ou **`Bias::Left`** conforme a semântica do hint (ex.: *type hint* após identificador vs. *parameter hint* antes de argumento), preservando posicionamento estável durante digitação local até o próximo refresh do servidor.
- **Substituição por camada:** ao receber um novo `publishDiagnostics` ou resposta de `textDocument/inlayHint` para o intervalo visível, apenas a camada/faixa correspondente é atualizada de forma limpa.

#### 2. `InlayMap` sobre Virtualização 2D ($O(\log N + W_{\text{viewport}})$)

Para exibir texto virtual (*Inlay Hints* de tipo e parâmetro) inline sem mutar o `TextBuffer` real e sem varrer linhas inteiras:

- O `InlayMap` consulta a camada de *inlays* da `MarkTree` **exclusivamente para a faixa de bytes do `Viewport2D`** (`query_overlapping(viewport_byte_range, LAYER_LSP_INLAYS)`), mantendo complexidade estritamente $O(\log N + \log M + W_{\text{viewport}})$.
- Projeta segmentos intercalados (*chunks* reais do buffer + *chunks* virtuais de *inlay* com estilo atenuado/pílula) na linha visual do `RenderFrame`, oferecendo mapeamento bidirecional exato entre coordenada visual de tela (clique de mouse, cursor, seleção) e `ByteOffset` canônico do documento (garantindo que o cursor nunca "entre" no texto virtual de um *inlay*).

#### 3. Undercurls SDF Senoidais no Pass 1 (`QuadInstance` 32 B)

Desenhar *undercurls* de diagnóstico usando texturas de onda pré-renderizadas introduziria *aliasing* em diferentes fatores de escala DPI, exigiria um *sampler*/atlas extra ou quebraria o orçamento de **2 draw calls instanciados**.

Em vez disso, aproveitamos os **16 bits superiores de `flags`** já existentes em `QuadInstance::border_width_and_flags` (mantendo `size_of::<QuadInstance>() == 32` bytes inalterado!):

- Quando uma flag dedicada (`QUAD_FLAG_UNDERCURL`) está ativa no `QuadInstance`, o fragment shader do Pass 1 (`quad.wgsl`) avalia diretamente a curva senoidal em coordenadas locais $(x, y)$ dentro da caixa do sublinhado (centrada verticalmente em $y_c = h / 2$):

  $$f(x) = A \sin(k x), \qquad \frac{df}{dx} = A k \cos(k x)$$

- A distância vertical bruta $|y - y_c - f(x)|$ distorce a espessura do traço nos trechos inclinados da onda (afinando onde a inclinação é maior). Aplicando a **correção analítica de gradiente de primeira ordem**:

  $$d(x, y) = \frac{|(y - y_c) - A \sin(k x)|}{\sqrt{1 + (A k \cos(k x))^2}} - \frac{t}{2}$$

  onde $A$ é a amplitude em pixels, $k = \frac{2\pi}{\lambda}$ é a frequência angular (comprimento de onda $\lambda$ escalado pelo `scale_factor` DPI) e $t$ é a espessura do traço (empacotada nos 16 bits baixos de `border_width_and_flags` em ponto fixo `1/16 px`).
- O anti-aliasing em espaço de tela usa `1.0 - smoothstep(-0.5, 0.5, d)` (idêntico às bordas arredondadas existentes em `quad.wgsl`), com fase alinhada à coordenada horizontal contínua para evitar descontinuidades entre segmentos adjacentes da mesma linha.
- **Resultado:** *undercurls* perfeitamente nítidos em qualquer DPI (100% a 400%), com espessura uniforme em cristas e inclinações, desenhados no **mesmo Draw Call 1 (`QuadInstance` 32 B)**, com **zero texturas extras**, **zero MSAA** e **zero aumento de tamanho de instância**.

---

## 4. Consequências e Trade-offs

### Benefícios

- **Núcleo `koda-core` imutavelmente enxuto e síncrono:** zero `tokio`, zero `smol`, zero `serde` em `koda-text`/`koda-core`, mantendo builds rápidos e testes de sessão 100% determinísticos.
- **Zero vazamento de processos e proteção contra RCE:** *Workspace Trust* + `process_group(0)` / Windows Job Object + drenagem de `stderr` + sequência `shutdown` → `exit` → sinal gracioso → `waitpid` eliminam as falhas operacionais clássicas de clientes LSP.
- **Consistência de coordenadas e ausência de *race conditions*:** `positionEncodings: ["utf-8", "utf-16"]`, `contentChanges` em ordem decrescente, barreira causal e validação `(doc_id, lsp_version, generation)` garantem que edições rápidas e multi-cursor não dessincronizem o servidor.
- **Imunidade a arquivos Tier 2 e orçamento de GPU preservado:** guarda $O(1)$ via `TextSummary` impede saturação do pipe IPC; `MarkTree` + `InlayMap` + *undercurls* SDF em `quad.wgsl` preservam a virtualização 2D e os exatamente 2 draw calls por frame.

### Custos Aceitos

- **Tipos LSP mantidos internamente em `koda-lsp`:** escrever apenas o subconjunto necessário do protocolo LSP 3.17/3.18 sobre `serde_json` + `url::Url` demanda manutenção explícita ao adicionar novos métodos LSP, trade-off deliberado para evitar a superfície de risco de `lsp-types` legado (`fluent-uri`), `sonic-rs` e tempos de compilação inflados.
- **Uma tríade de threads leves por servidor ativo (`writer`, `reader`, `stderr`):** consome alguns descritores/pilhas de thread do SO por servidor realmente aberto sob demanda (tipicamente 1–2 servidores por sessão), trade-off amplamente favorável frente a embarcar um runtime async completo (`tokio`) no processo inteiro.
- **Ramificação no fragment shader `quad.wgsl`:** adicionar o ramo `QUAD_FLAG_UNDERCURL` avalia `sin`/`cos`/`sqrt` apenas nos fragmentos dos pequenos retângulos de diagnóstico (coerente por *warp*/*wavefront* porque todos os pixels do mesmo quad seguem o mesmo ramo), custo insignificante na GPU frente à eliminação de qualquer textura ou draw call adicional.
