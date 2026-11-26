# ADR-003: Arquitetura da Fase 3 — Intervalos Persistentes (`MarkTree`), Busca Dual-Tier, Usabilidade Diária e Syntax Highlighting Incremental (`koda-syntax`)

- **Status:** Aceito
- **Data:** 2026-11-26
- **Escopo:** `crates/koda-text`, `crates/koda-syntax`, `crates/koda-core`, `crates/koda-render`, `crates/koda-app`
- **Pré-requisitos:** [ADR-001](ADR-001-text-engine-core.md) (`koda-text`) e [ADR-002](ADR-002-core-and-gpu-render.md) (`koda-core`, `koda-render`, `koda-app`)

---

## 1. Contexto e Requisitos

Com a Fase 1 (`koda-text`) e a Fase 2 (`koda-core`, `koda-render` e `koda-app`) concluídas, o `koda-edit` já é um editor GPU interativo com virtualização 2D real, loop de eventos zero-idle e 2 draw calls instanciados. A Fase 3 eleva o projeto à **usabilidade diária completa** para edição de código e inspeção de arquivos massivos, entregando cinco frentes integradas sem degradar startup, consumo de RAM ou latência *input-to-photon*:

1. **Infraestrutura de intervalos persistentes (`MarkTree`):** anotações ancoradas ao texto que acompanham edições de forma exata em `ByteOffset`.
2. **Busca e substituição *streaming* Dual-Tier:** varredura de alta vazão tanto em documentos Tier 1 (RAM) quanto em arquivos Tier 2 (> 64 MiB em disco) sem poluir a latência interativa do viewport nem explodir memória.
3. **Syntax highlighting incremental (`koda-syntax`):** árvore sintática incremental via `tree-sitter 0.27.2` isolada em crate headless próprio, com proteção rigorosa contra arquivos gigantes, linhas minificadas e bloqueios na thread principal.
4. **Usabilidade diária completa:** interação de mouse (clique, duplo/triplo clique, arraste, *hit-testing* recortado ao viewport), abas sobre a árvore BSP, painel Find/Replace, Command Palette e Quick Open com busca *fuzzy* SIMD.
5. **Configuração declarativa com *hot-reload* seguro:** leitura e validação de `config.toml` sem `serde` (`toml-spanner`) e aplicação atômica de `Arc<EditorConfig>` via watcher no diretório pai.

---

## 2. Topologia Atualizada do Workspace

O grafo de dependências permanece um DAG estritamente acíclico. O novo crate `crates/koda-syntax` apoia-se **exclusivamente** sobre `crates/koda-text`, preservando o núcleo da *Text Engine* livre de dependências de parsing, FFI ou gramáticas:

```text
                      ┌────────────────────────────────────────┐
                      │         koda-app  (bin `koda`)         │
                      │  winit, IME, DirtyFlags, workers,      │
                      │  notify (arquivos + config.toml)       │
                      └───────────────────┬────────────────────┘
                                          │
                  ┌───────────────────────┼───────────────────────┐
                  ▼                       ▼                       ▼
┌───────────────────────────┐ ┌───────────────────────┐ ┌───────────────────────┐
│         koda-core         │ │      koda-render      │ │      koda-syntax      │
│  Workspace, abas BSP,     │ │  SurfaceBackend, wgpu │ │  Tree-sitter 0.27.2,  │
│  Find/Replace, Palette,   │ │  (2 DC), Fontations,  │ │  GrammarProvider,     │
│  Quick Open, EditorConfig │ │  hit_test_x recortado │ │  HighlightSpan (VP)   │
└─────────────┬─────────────┘ └───────────┬───────────┘ └───────────┬───────────┘
              │                           │                         │
              └───────────────────────────┼─────────────────────────┘
                                          ▼
                      ┌────────────────────────────────────────┐
                      │               koda-text                │
                      │  B+ Tree Dual-Tier, MarkTree, busca    │
                      │  streaming, DisplayMap, Viewport2D     │
                      └────────────────────────────────────────┘
```

*(Observação: `koda-core` pode opcionalmente consumir apenas contratos/tipos de dados de highlight ou receber `HighlightSpan` já projetados pelo worker/camada de integração, sem nunca puxar UI, GPU, FFI ou runtimes async.)*

### Fronteiras Obrigatórias

- **`koda-text`:** recebe `MarkTree` e primitivas de varredura/busca streaming sobre a B+ Tree Dual-Tier, mantendo zero dependências de UI, GPU, Tree-sitter ou LSP.
- **`koda-syntax`:** depende exclusivamente de `koda-text` no workspace (além das suas dependências estritas de parsing/carregamento nativo de gramáticas). Nunca depende de `koda-core`, `koda-render`, `koda-app`, `winit`, `wgpu`, `tokio` ou `wasmtime`.
- **`koda-core`:** permanece 100% headless e síncrono; integra busca, abas BSP, mouse lógico, Command Palette, Quick Open e validação de `EditorConfig` sem `serde`, `tokio` ou `rayon`.

---

## 3. Decisões Arquiteturais

### 3.1. `MarkTree` e Separação Estrita de Spans

Misturar todas as camadas visuais em uma única estrutura de intervalos persistentes (*overloaded mark tree*) destrói desempenho de edição e consumo de memória: um arquivo de 2 MiB gera facilmente centenas de milhares de tokens sintáticos ou dezenas de milhares de ocorrências de busca por caracteres comuns (como `"e"` ou `" "` — pior caso clássico de realocação/atualização a cada tecla).

Portanto, a Fase 3 impõe uma **separação rigorosa em três domínios de spans**:

| Domínio | Estrutura | Tempo de Vida | Escopo / Orçamento | Casos de Uso |
| :--- | :--- | :--- | :--- | :--- |
| **Anotações persistentes esparsas** | `MarkTree` (em `koda-text`) | Persiste através de edições (`ChangeSet` / gravidade de âncoras) | Esparsa; custo proporcional apenas às marcas ativas | Futuros diagnósticos LSP, dobras (*folds*), *inlay hints*, bookmarks, *breakpoints* |
| **Syntax highlighting** | `Vec<HighlightSpan>` reutilizado por frame | **Efêmero** (recalculado sob demanda para a janela visível) | Estritamente limitado ao `Viewport2D` (~15 KiB reutilizados por frame, zero realocação em estado estacionário) | Tokens semânticos/sintáticos produzidos por `koda-syntax` |
| **Ocorrências de busca** | `Vec<MatchSpan>` compacto | Ciclo de vida da sessão de busca ativa (invalidado/recomputado sob edição) | Teto configurável de matches materializados em RAM | Destaques de *Find* / *Find & Replace* |

**Consequências desta separação:**
- Digitar uma tecla nunca atualiza centenas de milhares de intervalos de syntax highlight ou busca dentro da `MarkTree`.
- A `MarkTree` permanece rasa, previsível em cache e dedicada exclusivamente a metadados que possuem **identidade/estado próprio** e precisam sobreviver a edições com regras claras de bias/gravidade (`Assoc::Before` / `Assoc::After`).

---

### 3.2. `koda-syntax`: Tree-sitter `0.27.2`, `GrammarProvider` Nativo e Guarda em 6 Camadas

#### 1. Fixação em `tree-sitter = "0.27.2"`
Versões da série `0.25`/`0.26` do `tree-sitter` apresentaram regressões críticas de *infinite loop* no algoritmo de recuperação de erros sobre trechos de código incompletos ou em digitação ativa. Fixar `tree-sitter = "0.27.2"` (ou superior na série corrigida) elimina essa classe de travamento na origem.

#### 2. Carregamento Nativo via `libloading` atrás de `GrammarProvider` (Zero `WasmStore` Padrão)
Embarcar `wasmtime` / `WasmStore` no binário desktop padrão inflaria severamente o tamanho do executável, o tempo de compilação (centenas de crates adicionais) e o consumo de RAM/latência de JIT no carregamento de gramáticas.

Em vez disso:
- Todas as gramáticas são obtidas atrás da trait **`GrammarProvider`**, desacoplando descoberta/carregamento do motor de parsing.
- A implementação padrão carrega bibliotecas compartilhadas nativas (`.dll`/`.so`/`.dylib`) sob demanda via **`libloading`**.
- **Política obrigatória de vida de bibliotecas dinâmicas:** **nunca** executar `drop` de um `libloading::Library` durante a vida do processo. Todos os handles carregados permanecem vivos em uma arena/cache global dedicado (ex.: `OnceLock` / arena estática), pois ponteiros `TSLanguage`, tabelas de estados e strings estáticas retornadas pela gramática têm tempo de vida vinculado ao mapeamento do módulo na memória do processo; descarregar a DLL/SO enquanto qualquer `Tree`, `Query`, `Parser` ou referência interna ainda existir causaria *use-after-free* imediato (UB / `SIGSEGV`).
- **Reset obrigatório após cancelamento:** o parsing incremental em background usa `progress_callback` para interromper trabalho obsoleto assim que o usuário digita uma nova tecla. Sempre que `parse` é cancelado via `progress_callback`, o worker **deve** chamar `parser.reset()` imediatamente antes do próximo parse, garantindo que o parser não retome um estado interno parcial/corrompido.

#### 3. Guarda em 6 Camadas Contra Arquivos Gigantes e Linhas Minificadas

Um arquivo JSON/JS minificado de 3 MiB em uma única linha ou um dump SQL de 500 MiB pode travar parsers e motores de *query* por segundos e consumir centenas de megabytes de RAM se não houver barreiras em profundidade. O `koda-syntax` aplica **6 camadas ortogonais de defesa**:

1. **Camada 1 — Limite total de bytes do documento (`max_syntax_bytes`):**
   Tree-sitter completo só é habilitado quando `summary.bytes <= max_syntax_bytes` (padrão configurável entre **2 MiB e 4 MiB**). Acima desse limite, o documento degrada graciosamente para texto sem highlight (ou modo léxico trivial futuramente), preservando $O(1)$ de memória sintática.
2. **Camada 2 — Limite da maior linha lógica (`max_syntax_line_bytes`):**
   Tree-sitter completo também exige `summary.longest_row_bytes <= max_syntax_line_bytes` (padrão configurável entre **16 KiB e 32 KiB**), lido em $O(1)$ diretamente do `TextSummary` já mantido pela B+ Tree (`ADR-001`). Isso bloqueia automaticamente arquivos minificados de linha única mesmo quando pequenos em bytes totais.
3. **Camada 3 — Recorte estrito de query ao `Viewport2D`:**
   A execução das queries de highlight (`highlights.scm`) usa obrigatoriamente `QueryCursor::set_byte_range(viewport_byte_range)`, nunca percorrendo nós fora da janela visível. Os resultados são escritos diretamente no buffer efêmero `Vec<HighlightSpan>` reutilizado por frame (~15 KiB).
4. **Camada 4 — Teto de correspondências (`set_match_limit`):**
   Cada consulta configura `QueryCursor::set_match_limit(...)` para impedir explosão combinatória em queries com predicados ou construções sintáticas patológicas (ex.: aninhamento profundo gerado por máquina).
5. **Camada 5 — Reciclagem periódica de `QueryCursor`:**
   O `QueryCursor` interno do Tree-sitter cresce seus vetores auxiliares até o maior pico já encontrado e raramente os encolhe sozinho. Reciclar periodicamente (recriar/substituir após $K$ consultas ou após picos de uso) garante devolução de memória ao alocador do SO.
6. **Camada 6 — Desalocação assíncrona (`drop`) de `Tree` antiga na thread worker:**
   Árvores Tree-sitter grandes possuem centenas de milhares de nós alocados em C (`malloc`/`free`). Fazer `drop` de uma `Tree` antiga na thread principal introduz *stutter* perceptível ao fechar abas ou substituir árvores. Toda `Tree` descartada é enviada/mantida para `drop` exclusivo na thread worker de background.

---

### 3.3. Busca e Substituição Streaming Dual-Tier com Bypass do LRU

A busca precisa funcionar de modo uniforme sobre `BufferSnapshot` (`Arc`, $O(1)$) sem bloquear a thread principal de UI, mas os padrões de acesso entre Tier 1 e Tier 2 são fundamentalmente distintos:

- **Tier 1 (RAM):** iteração direta sobre os chunks residentes das folhas da B+ Tree (`memchr` / busca literal ou regex streaming), sem *syscalls*.
- **Tier 2 (> 64 MiB em disco) — Bypass obrigatório do LRU Page Cache:**
  Se a thread de busca lesse páginas de um arquivo de 4 GiB através do **LRU Page Cache compartilhado** com o viewport interativo, uma única varredura sequencial expulsaria (*cache thrashing*) todas as páginas quentes que o usuário está vendo e rolando na tela, degradando imediatamente o tempo de frame.
  - **Solução:** na thread worker de busca, leituras de `FilePiece` Tier 2 **contornam completamente o LRU Page Cache do viewport** e realizam I/O posicional direto (`read_at` / `seek_read`) para um **anel local privado de `4 × 64 KiB` (256 KiB fixos)** pertencente exclusivamente à thread de busca.
  - O anel de 4 blocos de 64 KiB fornece *overlap* natural entre fronteiras de leitura (para casar padrões que cruzam múltiplos de 64 KiB e respeitar limites UTF-8/linha) com pegada de memória estritamente constante ($O(1)$ = 256 KiB), independente de o arquivo ter 100 MiB ou 50 GiB.
- **Teto de resultados (`Vec<MatchSpan>`):** os matches encontrados são enviados em lotes para um `Vec<MatchSpan>` compacto com limite máximo configurável (evitando OOM em buscas amplas como `"a"` em arquivos de gigabytes), preservando contagem total ou sinalizador de truncamento na UI.
- **`Replace All` atômico ou *streaming* em disco:**
  1. **Caminho rápido em memória:** quando o conjunto de substituições cabe no orçamento configurado de materialização em RAM, `Replace All` constrói e aplica todas as substituições em **passagem única atômica via `ChangeSet`** (ADR-001), garantindo `Undo` instantâneo em 1 passo e complexidade linear no número de ocorrências sem realocações quadráticas.
  2. **Fallback *streaming* para Tier 2 massivo:** se a substituição sobre um arquivo gigante exceder o orçamento de RAM (ex.: substituir milhões de ocorrências em um arquivo de vários GB), o worker executa a transformação em **streaming para um arquivo temporário** (usando o mesmo anel fixo de leitura + buffer fixo de escrita), valida o resultado e reabre o documento como novo backing file Tier 2, sem jamais esgotar a RAM do sistema.

---

### 3.4. Usabilidade Diária, Tetos em Operações Locais e Higiene de Dependências

Para que nenhuma interação cotidiana quebre a promessa de virtualização 2D ($O(\log N + W_{\text{viewport}})$) nem o orçamento de compilação/binário:

1. **Tetos estritos em operações locais de mouse e seleção:**
   - **`TextMeasurer::hit_test_x`:** recebe exclusivamente a fatia de texto já recortada horizontalmente pelo `Viewport2D` para a linha visual clicada. Nunca passa uma linha lógica inteira ao shaper ou medidor de largura.
   - **Duplo clique (seleção de palavra):** limitado a uma janela local de **±256–512 bytes** ao redor do `ByteOffset` clicado (alinhada a fronteiras UTF-8). Em arquivos minificados sem espaços, a operação termina em tempo e memória $O(1)$ em vez de escanear megabytes.
2. **Abas sobre BSP, Find/Replace, Command Palette e Quick Open:**
   - **Abas BSP:** cada folha da árvore BSP (`PaneNode`) gerencia sua lista de abas/views e aba ativa sem alterar a invariante de projeção 2D em `RenderFrame`.
   - **Quick Open e descoberta de arquivos:** a varredura do diretório do workspace roda em `std::thread` usando o crate **`ignore`** (respeitando `.gitignore`, `.ignore` e arquivos ocultos de forma consistente com `ripgrep`), alimentando o filtro interativo com o crate **`frizbee`** (`default-features = false, features = ["std"]`) para ranqueamento *fuzzy* acelerado por SIMD sem puxar dependências extras.
3. **Higiene de Crates (Proibições e Escolhas Explícitas):**
   - **Proibido adicionar ao núcleo:**
     - `ropey`: redundante; `koda-text` já provê a B+ Tree Dual-Tier com invariantes superiores (Tier 2, 2D, `FilePiece` 56 B, `TextSummary` 40 B).
     - `rayon`: cria pool global de threads com *work-stealing* fora do nosso controle de ciclo de vida, competindo com a latência do loop de eventos e adicionando custo de startup/binário; nossa concorrência usa `std::thread` dedicado + canais.
     - `tokio`: proibido desde a Fase 2 (ADR-002); zero runtime async no núcleo.
     - `serde`: evita explosão de proc-macros (`serde_derive`), tempo de compilação e monomorfização excessiva no núcleo; substituído por parsing explícito com `toml-spanner`.
   - **Dependências aprovadas para a Fase 3:**
     - `tree-sitter = "0.27.2"` e `libloading` (restritos a `koda-syntax`).
     - `toml-spanner` (parsing de `config.toml` sem `serde`, com spans de diagnóstico precisos).
     - `ignore` (travessia de workspace respeitando `.gitignore` para Quick Open).
     - `frizbee = { default-features = false, features = ["std"] }` (*fuzzy matching* SIMD para Command Palette e Quick Open).

---

### 3.5. Configuração Declarativa (`config.toml`) com Hot-Reload Atômico

A experiência de personalização de tema, fonte, limites de sintaxe (`max_syntax_bytes`, `max_syntax_line_bytes`), keybindings e comportamento do editor apoia-se em `config.toml` com recarregamento em tempo real:

1. **Watcher no diretório pai com *debounce*:**
   Seguindo o Invariante 6 da Fase 2 (ADR-002), o monitoramento via `notify` vigia sempre o **diretório pai** do `config.toml` (filtrando eventos pelo nome do arquivo e aplicando *debounce* explícito), garantindo funcionamento confiável mesmo quando o usuário edita o arquivo em outro editor que utiliza *atomic save* (`write temp` + `rename`).
2. **Parsing sem `serde` (`toml-spanner`) e validação isolada:**
   Ao detectar alteração, a leitura e o parsing com `toml-spanner` validam todos os campos e limites (clamping/rejeição de valores fora de faixa) produzindo uma nova instância imutável de `EditorConfig`.
3. **Troca atômica via `Arc<EditorConfig>` e tolerância a falhas:**
   - Se o arquivo for válido, a nova `Arc<EditorConfig>` substitui atomicamente a configuração ativa na sessão, marcando `DirtyFlags` para atualização imediata de layout/tema/renderização sem reiniciar o editor.
   - Se houver erro de sintaxe TOML, chave desconhecida crítica ou falha momentânea de I/O, a sessão **permanece intacta** com a `Arc<EditorConfig>` válida anterior e exibe diagnóstico claro (com linha/coluna providas pelos spans do `toml-spanner`), nunca aplicando `unwrap()`/`expect()` nem derrubando o processo.

---

## 4. Consequências e Trade-offs

### Benefícios

- **Latência de edição protegida em todos os cenários:** separar `MarkTree` de highlights/matches, manter `Vec<HighlightSpan>` reutilizado no viewport (~15 KiB) e desalocar `Tree` na thread worker evita pausas na thread principal mesmo em edições rápidas.
- **Imunidade a arquivos gigantes e minificados:** a guarda em 6 camadas no `koda-syntax`, os tetos locais de mouse/duplo clique e o bypass de LRU na busca Tier 2 (anel fixo de 256 KiB) garantem degradação graciosa e memória previsível.
- **Binário enxuto e build rápido:** ausência de `wasmtime`, `serde`, `tokio`, `rayon` e `ropey` mantém o grafo de dependências pequeno, auditável e com tempos de compilação controlados.
- **Hot-reload confiável:** `notify` no diretório pai + `toml-spanner` + `Arc<EditorConfig>` entregam feedback imediato ao ajustar o editor sem risco de perda de trabalho por erro de digitação no TOML.

### Custos Aceitos

- **Parsing manual de configuração com `toml-spanner`:** exige escrever código de desserialização explícito em vez de `#[derive(Deserialize)]`, trade-off deliberado em troca de zero `serde`, compilação mais rápida e diagnósticos de erro com spans exatos.
- **Gramáticas nativas via `libloading` sem descarregamento:** manter `libloading::Library` viva até o fim do processo retém alguns megabytes por linguagem realmente aberta durante a sessão, trade-off essencial para garantir segurança de memória absoluta frente aos ponteiros `TSLanguage` do Tree-sitter.
- **Dois caminhos em `Replace All`:** manter o caminho atômico em `ChangeSet` e o fallback streaming em disco adiciona complexidade controlada em troca de suportar substituições massivas em arquivos multi-GB sem OOM.
