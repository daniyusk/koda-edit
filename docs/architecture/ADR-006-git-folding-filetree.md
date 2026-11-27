# ADR-006: Arquitetura da Fase 6A — Integração Git Segura (`koda-git`), Code Folding Bidirecional (`FoldMap`) e Explorador de Arquivos Virtualizado (`SidebarDock` + `FileTreeState`)

- **Status:** Aceito
- **Data:** 2026-11-27
- **Escopo:** `crates/koda-git`, `crates/koda-text`, `crates/koda-core`, `crates/koda-render`, `crates/koda-app`
- **Pré-requisitos:** [ADR-001](ADR-001-text-engine-core.md) (`koda-text`), [ADR-002](ADR-002-core-and-gpu-render.md) (`koda-core`, `koda-render`, `koda-app`), [ADR-003](ADR-003-marks-search-syntax.md) (`MarkTree`, busca Dual-Tier e `koda-syntax`), [ADR-004](ADR-004-lsp-client-and-intelligence.md) (`koda-lsp`, `InlayMap` e supervisão de processos) e [ADR-005](ADR-005-plugin-ecosystem-and-formatting.md) (`koda-plugin`, *Workspace Trust* fail-closed e `imara-diff 0.2.0`)

---

## 1. Contexto e Requisitos

Com a conclusão da Fase 5 (`koda-plugin` com extensões declarativas, `wasmi 2.0.3`, *Workspace Trust* criptográfico com pinagem SHA-256, `CapabilityGuard` e pipeline de formatação com `imara-diff 0.2.0`), o `koda-edit` consolidou extensibilidade segura e edição semântica avançada. A **Fase 6A** entrega três capacidades essenciais para fluxo diário em bases de código reais — **integração Git segura**, **Code Folding bidirecional** e **Explorador de Arquivos virtualizado** — preservando integralmente os contratos estruturais do projeto:

1. **`koda-core` 100% síncrono e headless:** zero dependências de subprocessos `git`, `imara-diff`, `notify`, `ignore`, `trash`, GPU ou runtimes async (`tokio`/`smol`). Toda operação de I/O, Git e file watching permanece fora da thread principal, comunicando-se exclusivamente via `CoreEffect` / `WorkerEvent` + `WakeHandle`.
2. **Orçamento estrito de renderização (`2 draw calls`):** o *gutter* de diff Git, indicadores/placeholders de dobra (`FoldMap`) e toda a interface do `SidebarDock` / `FileTreeState` convergem para os mesmos **2 draw calls instanciados** (`QuadInstance` 32 B + `GlyphInstance` 32 B) em `koda-render`, sem texturas auxiliares nem draw calls adicionais.
3. **Segurança *fail-closed* em repositórios não confiáveis:** abrir um repositório malicioso nunca pode disparar execução do binário `git`, hooks, `fsmonitor`, filtros *clean*/*smudge*, `ext-diff`/`textconv` ou travessia infinita de symlinks.
4. **Imunidade a arquivos gigantes (Tier 2) e repositórios massivos (monorepos):** tanto o diff/blame Git quanto o `FoldMap` e o Explorador de Arquivos mantêm complexidade previsível e orçamentos rígidos de memória e descritores de arquivo (*inotify watches*).

---

## 2. Topologia Atualizada do Workspace

O grafo de dependências permanece um DAG acíclico estrito. O novo crate `crates/koda-git` depende exclusivamente de `crates/koda-text` e `imara-diff` (via `[workspace.dependencies]`), mantendo desacoplamento completo de `koda-core`, `koda-render`, `koda-app` e qualquer camada de UI/GPU:

```text
                       ┌────────────────────────────────────────────────────────────┐
                       │                    koda-app  (bin `koda`)                  │
                       │   winit, IME, DirtyFlags, WakeHandle, notify 9.0.0,        │
                       │   ignore 0.4.35, trash 5.2, WorkerPool (I/O, Search,       │
                       │   Syntax, LSP, Plugin/Fmt, Git, FileTree)                  │
                       └──────────────────────────────┬─────────────────────────────┘
                                                      │
     ┌────────────────┬────────────────┬──────────────┼──────────────┬─────────────────┬────────────────┐
     ▼                ▼                ▼              ▼              ▼                 ▼                ▼
┌──────────┐    ┌───────────┐    ┌───────────┐  ┌──────────┐  ┌────────────┐   ┌─────────────┐
│koda-core │    │koda-render│    │koda-syntax│  │ koda-lsp │  │koda-plugin │   │  koda-git   │
│100% sínc.│    │SurfaceBack│    │Tree-sitter│  │LSP 3.17/8│  │plugin.toml,│   │Fail-closed, │
│LayoutRoot│    │wgpu 2 DC, │    │  0.27.2   │  │std::thrd │  │wasmi 2.0.3,│   │hardened git,│
│SidebarDck│    │Quad+Glyph │    │           │  │serde_json│  │Trust, Guard│   │GitHunkIndex │
│FileTreeSt│    │ 32B + SDF │    │           │  │          │  │imara-diff  │   │imara-diff   │
└────┬─────┘    └─────┬─────┘    └─────┬─────┘  └────┬─────┘  └─────┬──────┘   └──────┬──────┘
     │                │                │             │              │                 │
     └────────────────┴────────────────┴──────┬──────┴──────────────┴─────────────────┘
                                              ▼
                       ┌────────────────────────────────────────────────────────────┐
                       │                         koda-text                          │
                       │  B+ Tree Dual-Tier, MarkTree (0..=7 núcleo / 8..=31 plug), │
                       │  DisplayMap (InlayMap -> FoldMap -> TabMap -> WrapMap)     │
                       └────────────────────────────────────────────────────────────┘
```

### Fronteiras Obrigatórias

- **`koda-text`:** implementa `MARK_LAYER_FOLDS` (camada `6`), `MARK_LAYER_BOOKMARKS` (camada `7`), `FoldMap` / `FoldSnapshot` (`MergedFold` = 48 B) posicionado estritamente entre `InlayMap` e `TabMap` no `DisplayMap`, preservando `O(log N + W_viewport)` e fast-path $O(1)$ quando `F == 0` ou em Tier 2. Zero dependências de Git, UI ou I/O de diretório.
- **`koda-git`:** concentra a leitura passiva de `.git/HEAD` em Rust puro, a invocação endurecida do binário `git` sob `TrustState::Trusted`, o cálculo de diff em memória via `imara-diff 0.2.0` (`GitHunkIndex` com `GitHunk` = 16 B) e o cache LRU efêmero de blame. Depende **exclusivamente** de `koda-text` e `imara-diff` (sem `libgit2`/`git2`, sem `gix`, sem `koda-core`, sem runtimes async).
- **`koda-core`:** gerencia o estado síncrono de `LayoutRoot` (`SidebarDock` ortogonal a `PaneNode`), `FileTreeState` (arena preguiçosa `TreeNode` = 48 B + `visible_rows: Vec<NodeId>`), comandos de folding (incluindo auto-abertura em edições/navegação e movimento vertical em `DisplayPoint`) e projeção de sinais Git/fold/sidebar para `RenderFrame`. **Jamais** depende de `koda-git`, `imara-diff`, `notify`, `ignore` ou `trash`.
- **`koda-render`:** renderiza gutter Git (barras/triângulos de adição, modificação e deleção), controles/elipses de fold e toda a árvore do `SidebarDock` usando os mesmos **2 draw calls instanciados** (`QuadInstance` 32 B + `GlyphInstance` 32 B).
- **`koda-app`:** hospeda os workers `std::thread` do `koda-git` e do `FileTree` (leitura sob demanda filtrada com `ignore 0.4.35`, file watching específico por plataforma com `notify 9.0.0` e exclusão segura na lixeira do SO com `trash 5.2`), conectando `CoreEffect` ↔ `WorkerEvent` + `WakeHandle`.

---

## 3. Decisões Arquiteturais

### 3.1. Integração Git *Fail-Closed* e Hardening de Subprocessos (`koda-git`)

O cliente `git` oficial possui um ecossistema histórico de vetores de execução arbitrária de código ao abrir repositórios não confiáveis (`.git/config` com `core.fsmonitor`, `core.hooksPath`, `diff.external`, `filter.*.clean`/`smudge`, `core.pager`, repositórios *bare* embutidos e protocolos externos). Por outro lado, embutir `libgit2` ou `gix` inflaria drasticamente o tempo de compilação, o tamanho binário e a superfície de manutenção (C FFI/OpenSSL ou centenas de crates).

O `koda-git` adota uma arquitetura em **dois níveis estritamente acoplados ao `TrustState`** (ADR-005):

#### Nível 1 — Modo Restrito (`TrustState::Restricted` ou `TrustState::StaleConfig`): Zero Subprocessos

- É **estritamente proibido** invocar o binário `git` ou abrir/parsear `.git/config`.
- Permite-se exclusivamente a **leitura passiva de `.git/HEAD` em Rust puro** (seguindo opcionalmente um ponteiro textual `gitdir: <path>` de worktree com validação anti-traversal/tamanho máximo de poucos KiB):
  - `ref: refs/heads/<branch>` → exibe o nome da branch na barra de status com indicador de modo restrito.
  - Hash hexadecimal (40 ou 64 chars) → exibe commit *detached* abreviado.
- Qualquer pedido de status, diff de gutter, blame ou operações Git em modo restrito retorna bloqueio limpo (`GitError::WorkspaceUntrusted`) sem gerar processos filhos.

#### Nível 2 — Modo Confiável (`TrustState::Trusted`): Subprocesso `git` Endurecido

Mesmo após aprovação explícita via `:workspace-trust`, todo comando executado pelo worker `koda-git` aplica defesa em profundidade com as seguintes flags obrigatórias **antes** do subcomando (e flags de diff correspondentes):

```text
git
  --no-optional-locks
  --no-pager
  -c core.fsmonitor=false
  -c core.hooksPath=/dev/null
  -c diff.autoRefreshIndex=false
  -c safe.bareRepository=explicit
  -c protocol.allow=never
  -c hook.post-index-change.enabled=false
  <subcomando> [--no-ext-diff --no-textconv] ...
```

| Flag Obrigatória | Vetor Mitigado |
| --- | --- |
| `--no-optional-locks` | Evita criar `.git/index.lock` em leituras de fundo, eliminando contenção com comandos `git` manuais do usuário no terminal |
| `--no-pager` | Impede execução de pagers configurados (`core.pager`, `GIT_PAGER`) |
| `-c core.fsmonitor=false` | Bloqueia execução de binários/daemons de monitor de FS declarados em `.git/config` |
| `-c core.hooksPath=/dev/null` | Neutraliza ganchos de repositório durante inspeções/comandos |
| `-c diff.autoRefreshIndex=false` | Impede mutação silenciosa do `.git/index` durante operações de leitura |
| `-c safe.bareRepository=explicit` | Bloqueia ataques de repositório *bare* embutido dentro de subdiretórios |
| `-c protocol.allow=never` | Garante `network = false` (privacy-first) e impede fetch/transporte implícito |
| `-c hook.post-index-change.enabled=false` | Bloqueia disparo de hooks modernos pós-atualização do índice |
| `--no-ext-diff` e `--no-textconv` | Impede execução de ferramentas externas de diff ou conversores de texto definidos via `.gitattributes`/config |
| **Proibido `--filters` em `git cat-file`** | Ao ler o blob base (`HEAD:<path>` ou `:<path>`) para calcular diff em memória, usar apenas `git cat-file blob <rev>:<path>` (ou `--batch`), **jamais** `--filters`, evitando execução de filtros *clean*/*smudge* |

- **Isolamento de execução:** todo subprocesso `git` executa em worker `std::thread` fora da thread principal, sem shell intermediário (`Command::new("git").args(...)`), com drenagem concorrente de `stderr`, timeout explícito e isolamento de processo (semelhante ao supervisor da Fase 4).

---

### 3.2. `GitHunkIndex` (`16 B`) Fora da `MarkTree`, Cache LRU de Blame e Guarda `O(1)` Tier 2

#### Mapa Completo das 32 Camadas da `MarkTree`

Conforme o layout bit-packed de `SpanEntry` (16 B, ADR-003/ADR-005), a máscara `child_layer_mask: u32` possui exatamente 32 camadas (`0..=31`):

```text
Camadas 0..=7 (Núcleo — 100% OCUPADAS):
  0 = MARK_LAYER_DIAG_ERROR       (LSP)
  1 = MARK_LAYER_DIAG_WARNING     (LSP)
  2 = MARK_LAYER_DIAG_INFO        (LSP)
  3 = MARK_LAYER_DIAG_HINT        (LSP)
  4 = MARK_LAYER_LSP_INLAYS       (LSP InlayMap)
  5 = MARK_LAYER_SNIPPET_TABSTOPS (Snippets)
  6 = MARK_LAYER_FOLDS            (FoldMap — Fase 6A)
  7 = MARK_LAYER_BOOKMARKS        (Bookmarks — reservada/alocada no núcleo)

Camadas 8..=31 (Plugins — 24 camadas dinâmicas):
  Alocadas exclusivamente via `PluginLayerAllocator` (ADR-005)
```

Como as 8 camadas do núcleo estão completamente ocupadas (e `8..=31` pertencem aos plugins), **e** como hunks de diff Git mudam frequentemente a cada edição/recomputação sem precisar de identidade persistente por marca, armazenar hunks Git ou blame na `MarkTree` seria incorreto tanto arquiteturalmente quanto em alocação de bits.

#### Estrutura Dedicada `GitHunkIndex` (`GitHunk` = 16 B)

O diff entre o blob base do Git (obtido via `git cat-file` sem `--filters`) e o `BufferSnapshot` atual é calculado em background no `koda-git` usando **`imara-diff 0.2.0`** (`Algorithm::Histogram` por linhas — a mesma crate já promovida a `[workspace.dependencies]`). O resultado é um vetor ordenado e compacto de hunks indexados por intervalo de linhas lógicas (`0-based`):

```rust
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitHunk {
    /// Linha inicial 0-based no documento atual.
    pub start_line: u32,
    /// Quantidade de linhas afetadas no documento atual (0 para deleção pura).
    pub line_count: u32,
    /// Linha inicial correspondente no blob base (HEAD / index).
    pub base_start_line: u32,
    /// Tipo (Added / Modified / Deleted) e flags compactadas (ex.: contagem base saturada).
    pub kind_and_flags: u32,
}

const _: () = assert!(core::mem::size_of::<GitHunk>() == 16);
```

- **Consulta de viewport em `O(log H + V)`:** durante `build_render_frame`, o gutter consulta apenas a faixa de linhas lógicas visíveis via busca binária sobre `GitHunkIndex`, emitindo `QuadInstance`s (barras verticais de adição/modificação e triângulo/marcador de deleção) no Pass 1.
- **Cache LRU Efêmero de Blame:** anotações de `git blame --porcelain` (quando solicitadas pelo usuário) residem em um cache LRU efêmero por `(doc_id, doc_rev)` com teto fixo de entradas/memória, invalidado automaticamente em edições ou troca de `HEAD`, jamais persistido na `MarkTree`.
- **Guarda `O(1)` via `TextSummary` (Imunidade a Tier 2):**
  - Antes de ler blobs base ou rodar `imara-diff`/`git blame`, o núcleo e o worker verificam em $O(1)$:
    - `summary.bytes <= max_git_diff_bytes` (padrão **4 MiB** = `4 * 1024 * 1024` bytes)
    - `summary.longest_row_bytes <= 32 KiB` (`32 * 1024` bytes)
  - Documentos Tier 2 ou arquivos minificados são ignorados em $O(1)$ com zero custo de CPU/RAM e sem interferir no LRU Page Cache interativo.

---

### 3.3. Code Folding Bidirecional (`FoldMap` Dual-Layer Após `InlayMap`)

Code folding exige duas propriedades simultaneamente difíceis de conciliar em uma única estrutura:
1. **Persistência aninhada sobre edições arbitrárias:** se o usuário dobra um `if` interno e depois dobra a `fn` externa (e edita texto acima ou abaixo), desdobrar a `fn` externa deve restaurar intacto o estado dobrado do `if` interno.
2. **Projeção bidirecional ultrarrápida para o viewport 2D:** converter `BufferPoint ↔ DisplayPoint` e fatiar linhas visíveis durante renderização e hit-testing não pode percorrer intervalos sobrepostos nem quebrar `O(log N + W_viewport)`.

#### Arquitetura Dual-Layer: `MarkTree` (Camada 6) + `FoldSnapshot` (`MergedFold` = 48 B)

1. **Camada Autoritativa (`MarkTree`, `MARK_LAYER_FOLDS = 6`):**
   - Cada dobra individual é armazenada como uma marca na camada 6 da `MarkTree` com `start_bias = Bias::Right` e `end_bias = Bias::Left`.
   - Essa gravidade garante que edições imediatamente antes da linha de abertura ou depois do fechamento desloquem o fold sem engolir o texto externo, enquanto todas as dobras aninhadas acompanham `ChangeSet`s em $O(\log M + K_{\text{crossing}})$ preservando a hierarquia completa.
   - Os candidatos de dobra podem ser alimentados por **Tree-sitter** (`folds.scm` em `koda-syntax`), **LSP** (`textDocument/foldingRange` em `koda-lsp`) ou **fallback de indentação** (headless em `koda-core`), todos convergindo para o mesmo estado autoritativo na camada 6.

2. **Camada de Projeção (`FoldSnapshot` com `MergedFold` = 48 B):**
   - A partir das marcas ativas na camada 6, constrói-se sob demanda (invalidado por geração de `MarkTree`/edição) um `FoldSnapshot` contendo um `Vec<MergedFold>` ordenado e **estritamente disjunto** (intervalos contidos em um fold externo são absorvidos pelo intervalo externo durante o *merge* linear):

```rust
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergedFold {
    /// Byte inicial (UTF-8 válido) do trecho oculto (após o prefixo visível da linha de abertura).
    pub start_byte: usize,       // 8 B
    /// Byte final (UTF-8 válido) do trecho oculto.
    pub end_byte: usize,         // 8 B
    /// Linha lógica inicial 0-based (permanece visível com placeholder `...`).
    pub start_row: u32,          // 4 B
    /// Linha lógica final 0-based absorvida na linha inicial.
    pub end_row: u32,            // 4 B
    /// Soma prefixada acumulada de linhas lógicas ocultadas antes deste fold.
    pub cumulative_hidden_rows: u32, // 4 B
    /// Quantidade de bytes ocultados acumulados (ou comprimento do placeholder / metadados).
    pub placeholder_len: u32,    // 4 B
    /// Identificador da marca externa na MarkTree + flags de estilo/origem.
    pub mark_id_and_flags: u32,  // 4 B
    /// Reservado / alinhamento explícito / contagem de folds aninhados ocultos.
    pub nested_count: u32,       // 4 B
    /// Deslocamento/âncora em bytes no espaço pós-InlayMap para mapeamento O(log F).
    pub inlay_start_offset: usize, // 8 B
}

const _: () = assert!(core::mem::size_of::<MergedFold>() == 48);
```

*(O layout exato dos campos internos pode ser refinado na implementação respeitando estritamente o contrato `size_of::<MergedFold>() == 48` bytes em 64-bit.)*

#### Posição Estrita no Pipeline `DisplayMap`

O `FoldMap` encaixa-se **estritamente entre `InlayMap` e `TabMap`**:

```text
BufferSnapshot (ByteOffset, logical_row)
      │
      ▼
  InlayMap     (injeta hints virtuais inline; preserva coordenadas de buffer)
      │
      ▼
  FoldMap      (colapsa intervalos MergedFold em um único placeholder inline;
      │         oculta linhas inteiras e quaisquer inlays contidos no interior do fold)
      ▼
   TabMap      (expande `\t` na linha já pós-inlay e pós-fold)
      │
      ▼
   WrapMap     (soft-wrap sobre a linha visual já contendo o placeholder do fold)
      │
      ▼
 Viewport2D    (recorte horizontal e vertical O(log N + log F + W_viewport))
```

**Por que entre `InlayMap` e `TabMap`?**
- **Depois de `InlayMap`:** qualquer *inlay hint* cujo ponto de ancoragem caia dentro de `[fold.start_byte, fold.end_byte]` é ocultado automaticamente junto com o bloco dobrado, enquanto *inlays* antes da abertura do fold permanecem visíveis e alinhados.
- **Antes de `TabMap` e `WrapMap`:** a linha dobrada (`fn foo(...) { ... }`) tem seu placeholder tratado como trecho inline real antes da expansão de tabs e do cálculo de *soft-wrap*, garantindo que a largura visual, o recorte horizontal e o hit-testing de clique sejam 100% exatos.

#### Fast-Path `O(1)`, Auto-Unfold e Movimento em `DisplayPoint`

- **Fast-path `O(1)` sem overhead:** quando `folds.is_empty()` (`F == 0`) ou quando o documento é Tier 2 (folding desabilitado pela guarda de tamanho), o `FoldMap` opera em **pass-through `O(1)`** sem buscas binárias nem alocações.
- **Auto-abertura obrigatória (*Auto-Unfold*):**
  - Antes de comitar qualquer edição (`ChangeSet` de digitação, colagem, formatação, `Replace All` ou `WorkspaceEdit`) que intercepte o interior de um ou mais folds ativos, o núcleo abre automaticamente apenas os folds envolventes (removendo as marcas correspondentes na camada 6 da `MarkTree`), evitando edições "cegas" em texto invisível.
  - Antes de concluir qualquer salto de navegação (`Go to Definition`, `Go to Line`, salto para resultado de busca, clique em diagnóstico ou seleção programática), todos os folds que contenham o destino são abertos automaticamente para revelar a linha alvo no viewport.
- **Navegação vertical em `DisplayPoint`:**
  - Comandos de movimentação vertical de cursor (`MoveUp`, `MoveDown`, `PageUp`, `PageDown` e suas variantes com seleção) operam em **`DisplayPoint`** (coordenadas pós-`FoldMap`), avançando visualmente de uma linha dobrada diretamente para a próxima linha visível sem nunca "entrar" ou prender o cursor dentro de centenas de linhas colapsadas.

---

### 3.4. Explorador de Arquivos Virtualizado (`FileTreeState`) e `SidebarDock` Ortogonal à BSP

#### Arena Preguiçosa (`TreeNode` = 48 B) + Projeção Plana `visible_rows`

Abrir um monorepo com 500.000 arquivos jamais pode varrer o sistema de arquivos recursivamente no startup. O `FileTreeState` (em `koda-core`, 100% headless) mantém:

1. **Carregamento estritamente preguiçoso:** apenas os filhos diretos da raiz do workspace são lidos na abertura; subdiretórios só disparam leitura assíncrona (`CoreEffect::ReadDirectory`) quando o usuário os expande explicitamente. A filtragem de entradas ignoradas (`.gitignore`, `.ignore`) usa `ignore 0.4.35` no worker de `koda-app`.
2. **Proteção explícita contra symlinks e ciclos `(dev, ino)`:**
   - Entradas de link simbólico **nunca** são auto-expandidas.
   - Quando o usuário expande explicitamente um symlink para diretório, o worker inspeciona a identidade canônica de arquivo do SO (`(dev, ino)` no Unix; `dwVolumeSerialNumber` + `(nFileIndexHigh, nFileIndexLow)` no Windows) contra a cadeia de ancestrais ativos do nó; se o identificador já constar nos ancestrais, a expansão é bloqueada com marcação visual de ciclo, impedindo recursão infinita.
3. **Arena compacta com `TreeNode` = 48 B:**
   - Todos os nós carregados vivem em uma arena indexada por `NodeId(u32)` com nome armazenado em `CompactString` (24 B inline para nomes de até 24 bytes — cobrindo >95% dos nomes de arquivo com zero alocação em heap) e contrato estrito de tamanho:

```rust
#[derive(Debug, Clone)]
pub struct TreeNode {
    /// Nome do arquivo ou diretório (inline até 24 bytes via CompactString).
    pub name: CompactString,      // 24 B
    /// Pai na arena (`NodeId::NONE` para raiz).
    pub parent: NodeId,           // 4 B
    /// Índice inicial do intervalo contíguo de filhos (ou cabeça da lista encadeada).
    pub first_child: NodeId,      // 4 B
    /// Próximo irmão no mesmo nível.
    pub next_sibling: NodeId,     // 4 B
    /// Profundidade na árvore (0..65535) + contagem/estado auxiliar.
    pub depth: u16,               // 2 B
    /// Flags compactadas (is_dir, is_symlink, is_expanded, is_loaded, is_ignored, git_status, cycle).
    pub flags: u16,               // 2 B
    /// Metadados adicionais / ícone / revisão de carregamento.
    pub meta: u32,                // 4 B
    /// Metadado de ordenação / contagem de filhos carregados.
    pub child_count: u32,         // 4 B
}

const _: () = assert!(core::mem::size_of::<TreeNode>() == 48);
```

*(O layout interno exato pode ser ajustado na implementação preservando `size_of::<TreeNode>() == 48` bytes em 64-bit com `CompactString`.)*

4. **Viewport `O(1)` via `visible_rows: Vec<NodeId>`:**
   - Sempre que uma pasta é expandida, recolhida ou atualizada pelo watcher, `visible_rows` é atualizado com a sequência DFS apenas dos nós atualmente visíveis.
   - Durante `build_render_frame`, a janela visível do explorador é um simples slice `visible_rows[first_row..end_row]` em **$O(1)$** (independente de quantos milhares de nós existam na arena).

#### Estratégia de File Watching por Plataforma (`notify 9.0.0`)

A estratégia de monitoramento de sistema de arquivos evita esgotamento de descritores no Linux e overhead de eventos no macOS/Windows:

| Plataforma | Backend `notify 9.0.0` | Modo de Watch | Política de Ciclo de Vida |
| --- | --- | --- | --- |
| **Linux** | `inotify` | `RecursiveMode::NonRecursive` | Registra watch **apenas** na raiz e nas pastas atualmente **expandidas** no `FileTreeState`. Ao recolher uma pasta, executa **`unwatch()` imediato** na pasta (e em subpastas previamente expandidas sob ela), mantendo o consumo proporcional ao número de pastas abertas na tela (dezenas) e nunca estourando `fs.inotify.max_user_watches` |
| **macOS** | `FSEvents` | `RecursiveMode::Recursive` (único na raiz) | Um único watch recursivo no diretório raiz do workspace; eventos são filtrados em memória (com *debounce*) contra o conjunto de pastas expandidas/carregadas |
| **Windows** | `ReadDirectoryChangesW` | `RecursiveMode::Recursive` (único na raiz) | Um único watch recursivo no diretório raiz do workspace; eventos são filtrados em memória (com *debounce*) contra o conjunto de pastas expandidas/carregadas |

#### Operações de Arquivo e Lixeira (`trash 5.2`)

- Operações de criação, renomeação e exclusão disparadas a partir do `FileTreeState` emitem `CoreEffect`s executados no worker de `koda-app` (respeitando validações anti-traversal e bloqueio de escrita em `.git/**`).
- Exclusões de arquivos/pastas enviam o alvo para a lixeira nativa do sistema operacional via **`trash = "5.2"`**, dependência restrita estritamente ao crate `koda-app` (jamais em `koda-core` ou `koda-text`).

#### `SidebarDock` Ortogonal a `PaneNode` dentro de `LayoutRoot`

Acoplar a barra lateral como uma folha comum da árvore BSP (`PaneNode::Leaf`) causaria bugs estruturais clássicos: dividir painéis horizontal/verticalmente redimensionaria a sidebar proporcionalmente, fechar a última aba do editor poderia colapsar ou dar foco indevido à árvore de arquivos, e comandos de navegação entre splits (`Ctrl+W`) misturariam documentos com o explorador.

Portanto, a geometria de topo do workspace passa a ser representada por **`LayoutRoot`**, mantendo **`SidebarDock` estritamente ortogonal à árvore BSP `PaneNode`**:

```text
┌─────────────────────────────────────────────────────────────────────────┐
│                             LayoutRoot                                  │
├────────────────────┬─┬──────────────────────────────────────────────────┤
│    SidebarDock     │D│                PaneNode (Árvore BSP)             │
│  (largura fixa px, │i│  ┌──────────────────────┬─────────────────────┐  │
│   lado Esq/Dir,    │v│  │   Pane A (abas...)   │   Pane B (abas...)  │  │
│   visível/oculto)  │i│  │                      │                     │  │
│                    │s│  │   Editor Viewport    │   Editor Viewport   │  │
│  FileTreeState     │o│  ├──────────────────────┴─────────────────────┤  │
│  visible_rows[..]  │r│  │            Pane C (abas...)                │  │
│  (O(1) slice)      │ │  └────────────────────────────────────────────┘  │
├────────────────────┴─┴──────────────────────────────────────────────────┤
│                              StatusBar                                  │
└─────────────────────────────────────────────────────────────────────────┘
```

- **Geometria previsível:** o `SidebarDock` reserva uma largura em pixels configurável (redimensionável por um divisor próprio independente dos divisores BSP) à esquerda ou à direita; o retângulo remanescente é entregue integralmente ao `PaneNode` raiz.
- **Renderização nos mesmos 2 draw calls GPU:** fundos da sidebar, linha selecionada/hover, guias de indentação, badges de status Git e divisória são emitidos como **`QuadInstance` (32 B)** no Pass 1; chevrons/ícones glíficos e nomes de arquivos/pastas (recortados à largura da sidebar) são emitidos como **`GlyphInstance` (32 B)** no Pass 2. Zero novos pipelines, zero texturas adicionais, zero MSAA.

---

## 4. Consequências e Trade-offs

### Benefícios

- **Segurança *fail-closed* preservada com zero peso de `libgit2`/`gix`:** em modo restrito não há nenhum processo filho nem leitura de `.git/config`, mantendo feedback imediato da branch via leitura passiva de `.git/HEAD`; em modo confiável as 10 flags de hardening + proibição de `--filters` no `cat-file` fecham a superfície de ataque conhecida do CLI `git`.
- **Orçamento de cache e camadas da `MarkTree` intacto:** manter `GitHunkIndex` (`GitHunk` = 16 B) e o cache LRU de blame fora da `MarkTree` preserva integralmente as 24 camadas dinâmicas de plugins (`8..=31`) e `size_of::<SpanEntry>() == 16`.
- **Code Folding semanticamente exato e sem regressão em Tier 2:** o design dual-layer (`MarkTree` camada 6 + `FoldSnapshot` com `MergedFold` = 48 B entre `InlayMap` e `TabMap`) preserva folds aninhados em edições, oculta inlays internos automaticamente, oferece pass-through `O(1)` quando `F == 0` ou em Tier 2 e evita armadilhas de cursor via auto-unfold e movimento em `DisplayPoint`.
- **Escalabilidade real em monorepos:** `FileTreeState` preguiçoso (`TreeNode` = 48 B + `visible_rows` `O(1)`), detecção de ciclos `(dev, ino)` em symlinks e watches `NonRecursive` com `unwatch()` imediato no Linux eliminam travamentos na abertura e esgotamento de *inotify watches*.
- **Isolamento de layout e renderização enxuta:** `SidebarDock` ortogonal a `PaneNode` em `LayoutRoot` simplifica a UX de splits/abas e mantém o renderer GPU fiel aos **2 draw calls instanciados**.

### Custos Aceitos

- **Dependência do binário `git` instalado no `PATH` para recursos completos em modo confiável:** caso o usuário não possua `git` instalado, o modo passivo ainda exibe `.git/HEAD` e os demais recursos Git degradam graciosamente sem erros fatais.
- **Reconstrução do `FoldSnapshot` ao mutar dobras:** abrir/fechar folds ou aplicar edições que tocam a camada 6 exige reconstruir o vetor achatado `Vec<MergedFold>` em $O(F \log F)$ (ou $O(F)$ sobre a `MarkTree` já ordenada). Como o número de folds ativos por documento ($F$) é tipicamente de dezenas a poucas centenas, o custo fica na casa de microssegundos e ocorre fora do hot-path quando `F == 0`.
