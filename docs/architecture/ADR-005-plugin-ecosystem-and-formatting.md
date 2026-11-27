# ADR-005: Arquitetura da Fase 5 — Ecossistema de Extensões e Plugins (`koda-plugin`) e Pipeline de Formatação

- **Status:** Aceito
- **Data:** 2026-11-27
- **Escopo:** `crates/koda-plugin`, `crates/koda-text`, `crates/koda-core`, `crates/koda-lsp`, `crates/koda-syntax`, `crates/koda-app`
- **Pré-requisitos:** [ADR-001](ADR-001-text-engine-core.md) (`koda-text`), [ADR-002](ADR-002-core-and-gpu-render.md) (`koda-core`, `koda-render`, `koda-app`), [ADR-003](ADR-003-marks-search-syntax.md) (`MarkTree`, busca Dual-Tier e `koda-syntax`) e [ADR-004](ADR-004-lsp-client-and-intelligence.md) (`koda-lsp` e inteligência semântica)

---

## 1. Contexto e Requisitos

Com a Fase 4 concluída (`koda-lsp` com transporte JSON-RPC 2.0 sobre `std::thread`, sincronização causal UTF-8/UTF-16, diagnósticos e *Inlay Hints* na `MarkTree`, `InlayMap`, snippets e *undercurls* SDF em 2 draw calls), o `koda-edit` dispõe de um núcleo de edição completo e competitivo. A **Fase 5** introduz **extensibilidade segura** e um **pipeline de formatação de código de alta qualidade** — cobrindo extensões declarativas (temas, *keymaps*, *snippets*, pacotes de linguagem, definições LSP e formatters CLI), plugins programáveis isolados e formatação com preservação de contexto — sem abrir mão de nenhum dos pilares arquiteturais das fases anteriores:

1. **`koda-core` 100% síncrono e headless:** zero dependências de runtimes Wasm (`wasmi`/`wasmtime`), diff (`imara-diff`), `serde`, `cap-std` ou runtimes async (`tokio`/`smol`).
2. **Orçamento de renderização e memória inalterados:** manter exatamente **2 draw calls instanciados** (`QuadInstance` 32 B + `GlyphInstance` 32 B) em `koda-render`, `size_of::<SpanEntry>() == 16` bytes em `koda-text` e latência zero no loop de eventos `winit` (todo código de extensão executa fora da thread principal).
3. **Imunidade a arquivos gigantes (Tier 2 / linhas minificadas):** nenhum plugin ou formatter pode materializar um arquivo de centenas de megabytes em RAM, poluir o LRU Page Cache interativo do viewport ou travar a thread principal.
4. **Segurança *fail-closed* e *deny-by-default*:** abrir um repositório desconhecido nunca pode executar código local, alterar `.git/**`, invocar shells (`sh -c`/`cmd /C`), executar scripts `.bat`/`.cmd` no Windows ou vazar dados pela rede.
5. **Preservação de cursor, marcas e histórico em formatação:** aplicar a saída de formatters CLI, plugins ou servidores LSP preguiçosos jamais pode substituir o buffer inteiro de forma destrutiva.

---

## 2. Topologia Atualizada do Workspace

O grafo de dependências do workspace permanece um DAG acíclico estrito. O novo crate `crates/koda-plugin` depende de `crates/koda-text` (para `BufferSnapshot`, `TextSummary`, `ByteOffset`, `ChangeSet`, `MarkTree` / `PluginLayerAllocator`) e pode reutilizar primitivas de supervisão/isolamento de processos da Fase 4 (`crates/koda-lsp` ou módulo compartilhado de processo isolado), mantendo desacoplamento total de `koda-core`, `koda-render`, `koda-app` e qualquer camada de UI/GPU:

```text
                       ┌───────────────────────────────────────────────────────┐
                       │                 koda-app  (bin `koda`)                │
                       │   winit, IME, DirtyFlags, WakeHandle,                 │
                       │   WorkerPool (I/O, Search, Syntax, LSP, Plugin/Fmt)   │
                       └───────────────────────────┬───────────────────────────┘
                                                   │
       ┌─────────────────┬─────────────────┬───────┴─────────┬─────────────────┐
       ▼                 ▼                 ▼                 ▼                 ▼
┌──────────────┐  ┌──────────────┐  ┌──────────────┐  ┌──────────────┐  ┌──────────────────┐
│  koda-core   │  │ koda-render  │  │ koda-syntax  │  │   koda-lsp   │  │   koda-plugin    │
│ 100% síncrono│  │SurfaceBackend│  │ Tree-sitter  │  │ LSP 3.17/18, │  │ plugin.toml,     │
│ CoreEffect,  │  │ wgpu 2 DC,   │  │ 0.27.2,      │  │ std::thread, │  │ wasmi 2.0.3,     │
│ zero wasmi/  │  │ Quad+Glyph   │  │ GrammarProv.,│  │ IsolatedChild│  │ CapabilityGuard, │
│ serde/async  │  │ 32B + SDF    │  │ Highlight VP │  │ serde_json   │  │ Trust, imara-diff│
└──────┬───────┘  └──────┬───────┘  └──────┬───────┘  └──────┬───────┘  └────────┬─────────┘
       │                 │                 │                 │                   │
       └─────────────────┴─────────────────┴────────┬────────┴───────────────────┘
                                                    ▼
                       ┌───────────────────────────────────────────────────────┐
                       │                       koda-text                       │
                       │  B+ Tree Dual-Tier, MarkTree (SpanEntry 16 B,         │
                       │  PluginLayerAllocator 8..=31), ChangeSet, Viewport2D  │
                       └───────────────────────────────────────────────────────┘
```

### Fronteiras Obrigatórias

- **`koda-text`:** expõe `BufferSnapshot`, leitura posicional com bypass do LRU Page Cache em Tier 2, `ChangeSet` atômico e `MarkTree` (mantendo `SpanEntry` em 16 bytes e expondo alocação dos 24 bits livres `8..=31` via `PluginLayerAllocator`). Zero dependências de `wasmi`, `imara-diff` ou `toml-spanner`.
- **`koda-core`:** **jamais** depende de `koda-plugin`, `wasmi`, `wasmtime`, `imara-diff`, `serde_json`, `url`, `cap-std` ou runtimes async. Expressa intenções de plugins, confiança de workspace (`:workspace-trust`) e formatação como dados puros em `CoreEffect` e consome resultados tipados devolvidos pelo host via eventos síncronos.
- **`koda-plugin`:** concentra carregamento e validação de `plugin.toml` (`toml-spanner` sem `serde`), catálogo de extensões declarativas, runtime Wasm (`wasmi 2.0.3` + ABI `koda_env`), clientes de plugins *out-of-process* sobre `stdio`, máquina de estados de *Workspace Trust* com pinagem SHA-256, `CapabilityGuard` *deny-by-default* e o pipeline de formatação com `imara-diff 0.2.0`. Nunca depende de `koda-core`, `koda-render`, `koda-app`, `winit`, `wgpu`, `wasmi_wasi`, `wasmtime` ou runtimes async (`tokio`/`smol`).
- **`koda-app`:** conecta `CoreEffect::Plugin*` / `CoreEffect::Format*` / `CoreEffect::WorkspaceTrust*` aos workers `std::thread` do `koda-plugin` e entrega `WorkerEvent` ao `EditorCore` com `WakeHandle` coalescido.

---

## 3. Decisões Arquiteturais

### 3.1. Arquitetura Híbrida: Extensões Declarativas + Plugins Programáveis Sandboxed

A grande maioria das personalizações de um editor moderno não precisa executar código arbitrário. Separar estritamente **extensões declarativas (dados puros)** de **plugins programáveis (código isolado)** reduz drasticamente a superfície de ataque, elimina latência de startup e mantém o consumo de memória perto de zero.

#### 1. Extensões Declarativas via `plugin.toml` (Zero Execução de Código)

Todo pacote de extensão descreve seu manifesto em `plugin.toml`, parseado exclusivamente com **`toml-spanner`** (zero `serde`, com diagnósticos precisos de span para erros de sintaxe/validação sem derrubar a sessão):

- **Temas (`[themes]`):** paletas de cores e estilos de tokens semânticos/sintáticos.
- **Keymaps (`[keymaps]`):** mapeamentos declarativos de sequências de teclas para `Action`/comandos nomeados.
- **Snippets (`[snippets]`):** templates por linguagem integrados diretamente ao motor de snippets da Fase 4 (`MARK_LAYER_SNIPPET_TABSTOPS`).
- **Pacotes de Linguagem (`[languages]`):** associações de extensão/shebang/glob, caminho da gramática nativa (`.dll`/`.so`/`.dylib` carregada via `GrammarProvider` de `koda-syntax` com arena permanente sem `drop` de `libloading::Library`), arquivos de queries `.scm` (`highlights.scm`, `injections.scm`, `locals.scm`, `indents.scm`) e flag explícita **`highlights_only = true`** para linguagens que desejam apenas destaque sintático leve sem iniciar servidor LSP.
- **Definições LSP (`[lsp]`):** especificação declarativa de comando, argumentos, `root_markers` e opções padrão (sujeitas ao portão de *Workspace Trust* quando originárias do workspace).
- **Formatters CLI (`[formatters]`):** especificação declarativa de binário, argumentos, entrada via `stdin`/arquivo, extensões/linguagens alvo e timeout (sujeitos ao `CapabilityGuard` e *Workspace Trust*).

Carregar extensões declarativas executa **zero bytecode** e **zero subprocessos**.

#### 2. Plugins Programáveis em Dois Perfis Isolados (Workers `std::thread`)

Quando uma extensão requer lógica imperativa (comandos customizados, transformações de texto, provedores de anotações/inlays customizados, integrações de ferramentas), ela executa obrigatoriamente **fora da thread principal**, em workers `std::thread` dedicados sob um de dois modelos:

| Perfil | Runtime / Transporte | Caso de Uso | Isolamento e Custo |
| --- | --- | --- | --- |
| **Sandboxed Wasm (Padrão)** | **`wasmi 2.0.3`** (interpretador de registradores em Rust puro) + ABI própria **`koda_env`** | Comandos de edição, linters leves, decorações na `MarkTree`, provedores de snippets/inlays, utilitários de texto | Zero páginas RWX/JIT, binário enxuto, startup sub-milissegundo, `set_fuel` determinístico, `StoreLimits` 16 MiB, **sem `wasmi_wasi`** e **sem `wasmtime` JIT** |
| **Out-of-Process Persistente (`privileged`)** | Subprocesso persistente sobre `stdio` (framing JSON-RPC / `Content-Length`) reutilizando o supervisor da Fase 4 | Ferramentas externas pesadas, integração Git/build/debug, clientes nativos que exigem acesso controlado ao SO | Isolamento de OS (`process_group(0)` / Windows Job Object), drenagem paralela de `stderr`, shutdown ordenado (`shutdown` → `exit` → sinal gracioso → `waitpid`), exige **Workspace Trust** + `CapabilityGuard` |

**Por que `wasmi 2.0.3` sem `wasmi_wasi` e sem `wasmtime` JIT?**
- `wasmtime` + Cranelift adiciona dezenas de megabytes ao binário, tempo significativo de compilação, alocação de páginas executáveis JIT (RWX/W^X) e grande superfície de segurança para um editor minimalista.
- `wasmi 2.0.3` utiliza compilação direta para bytecode baseado em registradores com overhead mínimo de binário, inicialização instantânea, contagem determinística de *fuel* e zero código nativo gerado em runtime.
- Omitir `wasmi_wasi` impede exposição acidental de capacidades ambientes POSIX (file descriptors, variáveis de ambiente, relógio de alta resolução, argumentos de processo). Toda interação com o editor passa estritamente pela ABI mínima e auditável **`koda_env`**, onde cada chamada de host verifica o `CapabilityGuard`.

---

### 3.2. Proteção de Memória Wasm (`koda_env`) e Guarda Tier 2

Um plugin mal escrito (ou malicioso) pode tentar ler um arquivo de log de 2 GiB inteiro para dentro da memória linear Wasm ou prender um worker em loop infinito. O contrato da ABI `koda_env` elimina essas classes de falha por construção:

1. **Proibição de `get_all_text()` e `get_line()` sem teto:**
   - A ABI `koda_env` **não expõe** nenhuma função que materialize o documento completo ou uma linha lógica inteira sem limite horizontal (preservando o Invariante 5 de `koda-text`).
   - Toda leitura de conteúdo do documento pelo plugin ocorre exclusivamente via:
     ```rust
     // Assinatura conceitual da ABI `koda_env`:
     // Lê no máximo `min(max_bytes, 65_536)` bytes a partir de `start_byte`,
     // ajustando o fim para a fronteira UTF-8 válida imediatamente anterior
     // (nunca cortando no meio de um caractere multibyte).
     koda_env::read_range(doc_handle: u32, start_byte: u64, max_bytes: u32, dst_ptr: u32) -> i64
     ```
   - **Teto por chamada:** `max_bytes <= 64 KiB` (`65_536` bytes).
   - **Orçamento acumulado por invocação:** cada invocação de handler de plugin possui um contador estrito de bytes lidos com teto de **4 MiB (`4_194_304` bytes)**. Ultrapassar o orçamento retorna erro estruturado (`ERR_READ_BUDGET_EXCEEDED`) sem encerrar o editor.
   - **Bypass do LRU Page Cache em Tier 2 (> 64 MiB):** quando o `BufferSnapshot` pertence ao Tier 2, `read_range` executa leitura posicional direta sobre um leitor local privado do worker (com buffer de 64 KiB), **nunca** poluindo nem desalojando páginas do LRU Page Cache interativo do viewport (mesma disciplina da busca Dual-Tier da Fase 3).

2. **Teto Determinístico de CPU (`set_fuel`) e Memória (`StoreLimits`):**
   - Antes de cada chamada a função exportada do módulo Wasm, o worker configura `store.set_fuel(invocation_fuel_budget)` (ex.: orçamento calibrado para responder em poucos milissegundos). Esgotar o *fuel* interrompe o interpretador de forma limpa (`TrapCode::OutOfFuel`), devolve erro recuperável ao host e protege os workers contra loops infinitos.
   - Todo `wasmi::Store` é associado a um `StoreLimits` (via `Store::limiter`) impondo teto absoluto de **16 MiB (`16 * 1024 * 1024` bytes)** de memória linear Wasm, além de tetos conservadores para tabelas (`table_elements`) e instâncias.

3. **Reciclagem de `wasmi::Store` Contra *High-Water Mark* de Memória Linear:**
   - Pela especificação WebAssembly, `memory.grow` só expande a memória linear e **nunca** a encolhe. Se um plugin processa um pico pontual de 14 MiB, o `wasmi::Store` reteria esses 14 MiB pelo resto da sessão.
   - **Política de reciclagem:** o `wasmi::Module` compilado (imutável e compartilhável) permanece em cache em memória, enquanto o `wasmi::Store` + instância são reciclados automaticamente quando:
     - a memória linear alocada excede um limiar de retenção em repouso (ex.: > 2 MiB após o retorno da invocação), **ou**
     - o contador de invocações do `Store` atinge o ciclo de reciclagem (ex.: a cada `N` invocações ou após qualquer *trap* de `OutOfFuel`/memória).
   - O *drop* do `Store` antigo ocorre na própria thread worker, devolvendo imediatamente a memória linear ao alocador do SO com zero impacto na thread principal.

---

### 3.3. Isolamento na `MarkTree` sem Inflar `SpanEntry` (`16 B`)

Plugins precisam registrar anotações persistentes que acompanhem edições do usuário (ex.: diagnósticos de linters customizados, marcadores de cobertura de testes, *inlays* de Git blame, destaques semânticos esparsos ou bookmarks). Contudo, misturar marcas de plugins nas camadas do núcleo impediria limpeza isolada quando um plugin falha ou é descarregado, e adicionar um campo `plugin_id` dentro de `SpanEntry` violaria o contrato de memória de **16 bytes**.

A solução aproveita integralmente o layout bit-packed existente em `crates/koda-text/src/marks/mod.rs`:

```text
SpanEntry (exatamente 16 bytes em 64-bit, alinhamento 8):
┌───────────────────────────┬──────────────────┬───────────────────────────────────────────────┐
│ rel_start: usize (8 B)    │ len: u32 (4 B)   │ id_and_flags: u32 (4 B)                       │
└───────────────────────────┴──────────────────┴───────────────────────────────────────────────┘
                                                ├── bits  0..24: MarkId (24 bits)
                                                ├── bit   24   : start_bias (Left/Right)
                                                ├── bit   25   : end_bias   (Left/Right)
                                                ├── bits 26..31: layer_id   (5 bits → 0..=31)
                                                └── bit   31   : active     (1 bit)

child_layer_mask: u32 (nos nós internos da MarkTree):
  bits  0..=7  (8 camadas do núcleo):
    0 = MARK_LAYER_DIAG_ERROR       (LSP)
    1 = MARK_LAYER_DIAG_WARNING     (LSP)
    2 = MARK_LAYER_DIAG_INFO        (LSP)
    3 = MARK_LAYER_DIAG_HINT        (LSP)
    4 = MARK_LAYER_LSP_INLAYS       (LSP InlayMap)
    5 = MARK_LAYER_SNIPPET_TABSTOPS (Snippets)
    6..=7 = Reservadas para núcleo  (ex.: folds / bookmarks futuros)

  bits  8..=31 (24 camadas dinâmicas de plugins):
    Alocadas sob demanda a `PluginId` via `PluginLayerAllocator`
```

- **Asserção obrigatória inalterada:**
  ```rust
  const _: () = assert!(core::mem::size_of::<SpanEntry>() == 16);
  ```
- **`PluginLayerAllocator`:** gerencia um bitmap de 24 bits (`layers 8..=31`) mapeando `PluginId -> PluginLayerSlot { layer_id: u8, generation: u32 }`. Um plugin só pode inserir, consultar ou remover marcas na camada atribuída ao seu `PluginId` (validado pelo host antes de mutar a `MarkTree`).
- **Limpeza cirúrgica em $O(\log M + K/B)$:** ao descarregar, recarregar ou encerrar um plugin com *trap*/crash, o editor executa remoção filtrada por `(1u32 << layer_id)`. Os nós internos da `MarkTree` cujo `child_layer_mask & (1 << layer_id) == 0` são podados em $O(1)$ sem sequer visitar suas folhas, removendo apenas as $K$ entradas pertencentes àquele plugin distribuídas em folhas de capacidade $B$ (`MARK_MAX_ENTRIES = 32`) em complexidade $O(\log M + K/B)$ — sem afetar diagnósticos LSP, *inlays*, snippets ou marcas de outros plugins.
- **Orçamento de GPU preservado:** decorações visuais provenientes de camadas de plugins convergem para os mesmos `QuadInstance` (32 B, incluindo *undercurls*/sublinhados/fundos SDF) e `GlyphInstance` (32 B, via `InlayMap`), mantendo estritamente **2 draw calls por frame**.

---

### 3.4. *Workspace Trust* Fail-Closed com Pinagem Criptográfica SHA-256

Repositórios clonados de terceiros frequentemente contêm configurações locais (`.koda/config.toml`, `.koda/lsp.toml`, `.koda/plugins/`, binários relativos em `./node_modules/.bin/`, `./target/`, scripts ou definições de formatters). A Fase 4 introduziu o portão conceitual de *Workspace Trust*; a Fase 5 consolida-o em uma **máquina de estados criptograficamente verificável e *fail-closed***:

```text
                       (abre diretório desconhecido)
                                     │
                                     ▼
                       ┌──────────────────────────┐
                       │  TrustState::Restricted  │ ◄─── (revogação manual)
                       │  .koda/, bins locais e   │
                       │  privileged bloqueados   │
                       └─────────────┬────────────┘
                                     │ usuário executa `:workspace-trust`
                                     │ → calcula SHA-256 canônico de `.koda/`
                                     │ → grava `$DATA_DIR/koda/workspace_trust/<sha256>.toml`
                                     ▼
                       ┌──────────────────────────┐
                       │   TrustState::Trusted    │
                       │  digest de `.koda/` ==   │
                       │  digest pinado em disco  │
                       └─────────────┬────────────┘
                                     │ `.koda/` muda em disco (git pull, checkout,
                                     │ edição externa detectada pelo watcher/re-hash)
                                     ▼
                       ┌──────────────────────────┐
                       │ TrustState::StaleConfig  │
                       │  execuções bloqueadas    │
                       │  até reaprovação         │
                       └─────────────┬────────────┘
                                     │ usuário revisa diff e executa `:workspace-trust`
                                     └──────────────────► `TrustState::Trusted`
```

#### Regras de Implementação

1. **Fail-Closed por Padrão (`TrustState::Restricted`):**
   - Qualquer diretório raiz sem registro válido em `$DATA_DIR/koda/workspace_trust/<sha256>.toml` abre obrigatoriamente em `TrustState::Restricted`.
   - Em `Restricted`:
     - **Permitido:** edição completa, busca Dual-Tier, `koda-syntax` com gramáticas globais confiáveis, extensões declarativas globais do usuário (temas, keymaps, snippets), servidores LSP e formatters declarados na configuração global do usuário (desde que apontem para binários fora do workspace não confiável).
     - **Bloqueado:** carregamento de `.koda/` do repositório, execução de qualquer executável/formatter/LSP declarado ou localizado no repositório e ativação de plugins `privileged` (*out-of-process* ou com capacidades elevadas).

2. **Pinagem Criptográfica SHA-256 Fora do Repositório:**
   - A chave de arquivo `<sha256>` em `$DATA_DIR/koda/workspace_trust/<sha256>.toml` é o SHA-256 do caminho canônico normalizado da raiz do workspace.
   - O arquivo de confiança (armazenado **fora** do repositório, nunca dentro de `.koda/`) persiste o **digest SHA-256 canônico da árvore `.koda/`** no instante da aprovação (ordenando lexicograficamente todos os caminhos relativos regulares sob `.koda/`, incluindo separadores de tamanho e bytes de cada arquivo, e rejeitando symlinks que escapem da raiz `.koda/`).
   - O arquivo de registro é parseado via `toml-spanner` (zero `serde`) e gravado atomicamente (*write temp + rename*).

3. **Detecção de Alteração (`TrustState::StaleConfig`):**
   - Um ataque clássico pós-confiança ocorre quando o usuário confia em um repositório hoje e faz `git pull` amanhã trazendo uma modificação maliciosa em `.koda/plugin.toml` ou `.koda/lsp.toml`.
   - O `koda-plugin` monitora `.koda/` (via watcher no diretório pai com *debounce*, consistente com ADR-002/003) e revalida o digest SHA-256 antes de disparar executáveis/plugins locais.
   - Se o digest atual divergir do digest pinado, o estado transita imediatamente para **`TrustState::StaleConfig`**: novas execuções locais e plugins `privileged` são bloqueados imediatamente e a UI informa o usuário para inspecionar e reaprovar via `:workspace-trust`.

---

### 3.5. `CapabilityGuard` Estrito (Deny-by-Default)

Mesmo em workspaces confiáveis ou para plugins instalados globalmente pelo usuário, o princípio do menor privilégio é obrigatório. Todo plugin declara as capacidades requeridas em `[capabilities]` no `plugin.toml`, e o **`CapabilityGuard`** aplica verificação *deny-by-default* antes de cada operação de host:

1. **Proibição Absoluta de Shells Intermediários:**
   - O `koda-plugin` **nunca** executa comandos através de `sh -c`, `/bin/bash -c`, `cmd /C` ou `powershell -Command`.
   - Todo processo filho é lançado via `std::process::Command::new(resolved_executable).args(explicit_args)` com `argv` estruturado e ambiente sanitizado.

2. **Allowlist Obrigatória para `exec_commands` e Bloqueio de `.bat`/`.cmd` no Windows:**
   - Um plugin não pode executar binários arbitrários: somente executáveis explicitamente listados na *allowlist* de `exec_commands` (e aprovados pelo usuário/política) podem ser invocados.
   - **Mitigação Windows (`cmd.exe` / CVE-2024-24576):** no Windows, invocar arquivos `.bat` ou `.cmd` via `CreateProcess` delega silenciosamente a interpretação da linha de comando ao `cmd.exe`, permitindo injeção de comandos por metacaracteres em argumentos. O `CapabilityGuard` **bloqueia incondicionalmente** a execução de alvos com extensão `.bat` ou `.cmd` (case-insensitive, inclusive após resolução de `PATH` e symlinks).

3. **Proteção de Sistema de Arquivos (Anti-Symlink, Anti-`..` e Proteção de `.git/**`):**
   - Qualquer capacidade de leitura/escrita em disco restringe-se estritamente a raízes explicitamente concedidas (ex.: diretório de dados privado do plugin ou subárvores específicas do workspace).
   - Todo caminho passa por validação lexical e resolução canônica rejeitando componentes `..` (*path traversal*) e verificando todos os segmentos contra *symlink escape* para fora da raiz permitida.
   - Caso `cap-std` seja utilizado para handles de diretório baseados em capacidades do SO (*openat2* / `O_NOFOLLOW`), é obrigatório fixar **`cap-primitives >= 3.4.6`** para assegurar correções contra vulnerabilidades de escape/validação de caminhos.
   - **Bloqueio incondicional de escrita em `.git/**`:** nenhum plugin ou formatter tem permissão para criar, modificar, renomear ou apagar arquivos dentro de `.git/` (ou arquivo/diretório apontado por *gitdir* em worktrees), prevenindo escalação de privilégio via `.git/hooks/*` ou `.git/config`.

4. **Privacidade e Rede (`network = false` por Padrão):**
   - Em alinhamento com o princípio *Privacy-first por construção* (`AGENTS.md`), **`network = false`** é o padrão imutável para todos os plugins.
   - A ABI `koda_env` não expõe sockets nem clientes HTTP por padrão; qualquer capacidade futura de rede exigirá declaração explícita em `plugin.toml` e consentimento explícito por plugin, com zero tráfego silencioso.

---

### 3.6. Pipeline de Formatação com Diff em Dois Estágios (`imara-diff 0.2.0`)

Formatters externos (`rustfmt`, `prettier`, `clang-format`, `gofmt`, `ruff format`), plugins de formatação Wasm e diversos servidores LSP "preguiçosos" (que implementam `textDocument/formatting` devolvendo um único `TextEdit` de `0..doc.len()` contendo o documento inteiro formatado) apresentam um problema clássico: aplicar uma substituição total do buffer destrói a posição de todos os cursores/seleções, colapsa ou desloca marcas na `MarkTree` (diagnósticos, *inlays*, bookmarks) e grava um `ChangeSet` gigante no histórico de Undo/Redo.

O `koda-plugin` implementa um **pipeline unificado de formatação em background com diff mínimo em dois estágios**:

```text
EditorCore (thread principal, síncrono)
   │  Verifica guarda O(1) via TextSummary (bytes <= max_format_bytes)
   │  Captura BufferSnapshot (Arc CoW O(1)) + (doc_id, doc_rev)
   │  Emite CoreEffect::FormatDocument { doc_id, doc_rev, snapshot, formatter }
   ▼
koda-plugin Format Worker (std::thread, fora da thread principal)
   │  1. Verifica TrustState + CapabilityGuard (allowlist, sem shell, sem .bat/.cmd)
   │  2. Executa fonte de formatação:
   │       - Formatter CLI (IsolatedChild + stdin/stdout pipes + dreno stderr + timeout), OU
   │       - Plugin Wasm (wasmi + fuel + StoreLimits), OU
   │       - Saída de LSP preguiçoso (TextEdit cobrindo buffer inteiro)
   │  3. Se output == original: conclui como NoOp (zero edição, zero sujeira no buffer)
   │  4. Estágio 1 — Diff por linhas com `imara-diff 0.2.0` (`Algorithm::Histogram`):
   │       Alinha blocos lógicos intactos (melhor qualidade estrutural que Myers puro em código)
   │  5. Estágio 2 — Refinamento intra-hunk com `imara-diff 0.2.0` (`Algorithm::Myers`):
   │       Para cada hunk alterado (dentro de um teto de segurança por hunk), refina o diff
   │       em fronteiras UTF-8/token para isolar apenas espaços, indentação e pontuação alterados
   │  6. Converte hunks mínimos em lista ordenada de `ByteOffset` edits (`ChangeSet` atômico)
   ▼  Emite WorkerEvent::FormatCompleted { doc_id, doc_rev, edits } + WakeHandle::wake()
EditorCore (thread principal)
   │  Valida `current_doc_rev == doc_rev` (descarta se usuário editou durante formatação)
   │  Aplica `ChangeSet` atômico único → preserva cursores, `MarkTree` e 1 passo de Undo
```

#### Garantias do Pipeline de Formatação

- **Estágio 1 — Histogram por linhas (`imara-diff 0.2.0`):** `imara-diff` é escrito em Rust puro, altamente otimizado para alocação mínima e implementa o algoritmo Histogram (o mesmo adotado pelo `git diff --histogram` e pelo `helix`), evitando alinhamentos espúrios em linhas comuns como `{`, `}` ou linhas em branco.
- **Estágio 2 — Refinamento intra-hunk Myers:** quando um formatter apenas ajusta indentação, insere vírgula final ou quebra argumentos dentro de uma linha, um diff puramente por linhas ainda substituiria a linha inteira (deslocando o cursor para o início/fim da linha). O segundo estágio roda **Myers** exclusivamente sobre os pares `(before_hunk, after_hunk)` em fronteiras UTF-8 válidas (ou tokens/palavras + espaços, recaindo ao nível de hunk caso um único hunk exceda o teto de refinamento), produzindo micro-edições cirúrgicas.
- **Imunidade a Tier 2:** documentos acima de `max_format_bytes` (verificado em $O(1)$ no `TextSummary`) são recusados de imediato com mensagem clara na barra de status, impedindo OOM ou travamentos em formatters CLI.
- **Consistência transacional:** se o documento sofrer qualquer edição enquanto o formatter executa em background (`doc_rev` mudou), o resultado obsoleto é descartado com segurança sem corromper o texto digitado pelo usuário.
- **Aplicação universal:** o motor de diff em dois estágios é reutilizado igualmente para formatters CLI, plugins Wasm e respostas `textDocument/formatting` de servidores LSP quando o servidor retorna um único `TextEdit` cobrindo o documento inteiro (ou um bloco grande equivalente).

---

## 4. Consequências e Trade-offs

### Benefícios

- **Núcleo `koda-core` preservado:** zero aumento na superfície de dependências de `koda-text`/`koda-core`; o editor continua compilando rápido e sendo testável de forma 100% síncrona e determinística.
- **Extensibilidade rica com custo zero para o caso comum:** temas, keymaps, snippets, linguagens (`highlights_only` ou completas), definições LSP e formatters CLI carregam instantaneamente via `plugin.toml` (`toml-spanner`) sem executar código.
- **Sandboxing previsível e imune a OOM/DoS:** `wasmi 2.0.3` + `koda_env` + `read_range` (<= 64 KiB, orçamento 4 MiB, bypass de LRU Tier 2) + `set_fuel` + `StoreLimits` (16 MiB) + reciclagem de `Store` garantem que um plugin defeituoso nunca congele nem esgote a memória do editor.
- **Isolamento cirúrgico na `MarkTree` sem custo de memória:** reutilizar os 24 bits livres (`8..=31`) da `child_layer_mask` via `PluginLayerAllocator` mantém `SpanEntry` em 16 bytes e permite remover todas as marcas de um plugin em $O(\log M + K/B)$.
- **Segurança em profundidade (*Defense in Depth*):** *Workspace Trust* fail-closed com pinagem SHA-256 (`Restricted` / `Trusted` / `StaleConfig`) combinado ao `CapabilityGuard` *deny-by-default* fecha vetores reais de RCE (`.koda/` adulterado pós-`git pull`, `.bat`/`.cmd` no Windows, *symlink escape*, escrita em `.git/**`).
- **Formatação de nível editorial:** o diff em dois estágios com `imara-diff 0.2.0` preserva cursores, seleções, diagnósticos/inlays na `MarkTree` e um único passo limpo de Undo/Redo mesmo diante de formatters CLI ou LSPs preguiçosos.

### Custos Aceitos

- **Limite de 24 camadas simultâneas de plugins na `MarkTree` (`bits 8..=31`):** sessões típicas mantêm poucos plugins com marcas persistentes simultâneas (enquanto highlights sintáticos permanecem efêmeros fora da `MarkTree`, conforme ADR-003). Caso um limite maior se torne necessário no futuro, será objeto de ADR específico preservando o orçamento de cache de `SpanEntry`.
- **Throughput interpretado no `wasmi 2.0.3`:** código Wasm interpretado é mais lento em laços CPU-bound intensivos do que código JIT do `wasmtime`. Este trade-off é deliberado: o `koda-edit` já executa parsing sintático (Tree-sitter nativo), busca Dual-Tier, LSP e diff (`imara-diff`) em código Rust nativo; plugins Wasm orquestram automações de edição e extensões leves onde startup instantâneo, binário pequeno, determinismo de *fuel* e ausência de páginas JIT RWX são amplamente superiores.
- **Sem compatibilidade automática com plugins WASI arbitrários:** ao omitir `wasmi_wasi` em favor de `koda_env`, plugins Wasm direcionados ao `koda-edit` compilam contra a ABI própria `koda_env` (ou operam no modo *out-of-process* `privileged`). O ganho em simplicidade, auditabilidade do `CapabilityGuard` e garantia de acesso paginado Tier 2 supera o custo de adotar WASI genérico.
