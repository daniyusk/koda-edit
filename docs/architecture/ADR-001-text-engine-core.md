# ADR-001: Arquitetura do Núcleo da Text Engine (`koda-text`)

- **Status:** Aceito
- **Data:** 2026-11-25
- **Escopo:** `crates/koda-text` (núcleo headless do `koda-edit`)

---

## 1. Contexto e Requisitos

O `koda-edit` nasce como um editor de texto e código open-source, extremamente leve, modular e *privacy-first*. Para atingir latência sub-milissegundo em edições cotidianas **e** abrir arquivos de múltiplos gigabytes (logs, dumps SQL, JSON minificado de linha única) sem travamentos nem explosão de RAM, a fundação do projeto é uma *Text Engine* headless independente (`koda-text`).

Requisitos arquiteturais determinantes:

1. **Desacoplamento total de UI/OS gráfico:** `koda-text` não conhece GPU, janelas, fontes ou protocolos de rede/LSP. Futuros crates (`koda-render`, `koda-lsp`, `koda-app`) consomem `koda-text`, nunca o contrário.
2. **Previsibilidade de memória e cache:** nós compactos, sem *enum bloat* e com orçamento de bytes validado em tempo de compilação.
3. **Segurança de memória rigorosa em Rust:** nenhuma exposição de `mmap` como `&[u8]`, eliminando `SIGBUS` e *Undefined Behavior* por mutação concorrente externa no sistema de arquivos.
4. **Escalabilidade em duas dimensões:** desempenho $O(\log N)$ em arquivos com milhões de linhas **e** $O(\log N + W_{\text{viewport}})$ em linhas gigantescas sem quebras de linha.
5. **Concorrência sem bloqueio + histórico compacto:** leituras concorrentes efêmeras em $O(1)$ combinadas a Undo/Redo com baixo consumo de memória e suporte a ramificações.

---

## 2. Decisões Arquiteturais

### 2.1. B+ Tree Dual-Tier com Nós Tipados Separadamente

O documento é representado por uma **B+ Tree persistente (Copy-on-Write via `Arc`)** com duas camadas de armazenamento nas folhas:

- **Tier 1 (RAM / Owned Chunks):** usado para documentos pequenos/médios carregados integralmente em memória e para todos os trechos recém-inseridos por edições. Elimina *syscalls* no caminho quente de digitação.
- **Tier 2 (Backing File / `FilePiece` + LRU Page Cache):** usado para arquivos grandes abertos em modo *lazy* sem copiar o arquivo inteiro para a RAM. As folhas armazenam descritores leves (`FilePiece`) apontando para intervalos imutáveis do arquivo em disco; leituras passam por I/O posicional (`pread`/`read_at` em Unix, `seek_read` em Windows) com um **LRU Page Cache** de páginas alinhadas em `storage/`.

**Por que nunca usar `mmap` exposto como `&[u8]` no core:**
Em Rust, uma referência `&[u8]` promete ao compilador imutabilidade absoluta durante seu tempo de vida. Um arquivo mapeado via `mmap` pode ser truncado ou sobrescrito por outro processo a qualquer instante, violando essa garantia (UB imediato) e podendo gerar `SIGBUS` não recuperável durante o acesso à página. O I/O posicional controlado + LRU Page Cache transforma erros de disco ou truncamentos em `Result::Err` tratáveis e 100% seguros em Rust.

**Separação estrita entre `Arc<InternalNode>` e `Arc<LeafNode>`:**
Nós internos e folhas nunca compartilham um mesmo `enum Node`. Como a B+ Tree possui altura uniforme conhecida na raiz, o nível determina estaticamente se os filhos são `Arc<InternalNode>` ou `Arc<LeafNode>`. Isso elimina *enum bloat* (padding/discriminante desperdiçado quando um variante é muito maior que o outro) e maximiza o fator de ramificação por linha de cache.

**Invariantes de fronteira de folhas:**
Toda divisão, concatenação ou carregamento em chunks garante que:
1. Nenhuma sequência UTF-8 multibyte seja cortada entre folhas adjacentes.
2. Nenhum par `\r\n` (CRLF) seja separado entre folhas adjacentes.

---

### 2.2. Orçamento de Memória e Contratos de Compilação (`40 B` e `56 B`)

Em plataformas 64-bit, o layout das duas estruturas críticas de metadados é restrito por asserções estáticas obrigatórias:

```rust
const _: () = assert!(core::mem::size_of::<TextSummary>() == 40);
const _: () = assert!(core::mem::size_of::<FilePiece>() == 56);
```

#### `TextSummary` — 40 bytes (alinhamento 8, zero padding)

Monóide associativo agregado em cada folha e propagado até os nós internos para buscas em $O(\log N)$:

| Campo | Tipo | Tamanho | Papel |
| :--- | :--- | :---: | :--- |
| `bytes` | `usize` | 8 B | Comprimento total em bytes UTF-8 (coordenada canônica `ByteOffset`) |
| `lines` | `usize` | 8 B | Quantidade de quebras de linha (`\n`) |
| `utf16_units` | `usize` | 8 B | Unidades de código UTF-16 (tradução $O(\log N)$ para LSP) |
| `first_line_bytes` | `u32` | 4 B | Bytes antes da primeira quebra de linha (composição monoidal) |
| `last_line_bytes` | `u32` | 4 B | Bytes após a última quebra de linha (composição monoidal) |
| `longest_line_bytes` | `u32` | 4 B | Maior linha em bytes na subárvore (limites 2D e scrollbar) |
| `flags` | `u32` | 4 B | Bitflags agregáveis (`HAS_NON_ASCII`, `HAS_CRLF`, `HAS_TABS`, `HAS_NON_BMP`) |
| **Total** | | **40 B** | **Cabe em uma única cache line de 64 B com folga** |

A composição monoidal de `longest_line_bytes` entre subárvores adjacentes `A` e `B` é exata e associativa:
- Se `A.lines == 0`: `first_line = A.bytes + B.first_line`, senão `A.first_line`.
- Se `B.lines == 0`: `last_line = A.last_line + B.bytes`, senão `B.last_line`.
- `longest_line = max(A.longest_line, B.longest_line, A.last_line + B.first_line)` (saturando em `u32::MAX`).

#### `FilePiece` — 56 bytes (alinhamento 8, zero padding)

Descritor compacto de uma fatia de arquivo Tier 2 armazenado na folha sem manter os bytes do arquivo em RAM:

| Campo | Tipo | Tamanho | Papel |
| :--- | :--- | :---: | :--- |
| `summary` | `TextSummary` | 40 B | Métricas pré-indexadas (permite navegação na árvore sem tocar disco/cache) |
| `file_offset` | `u64` | 8 B | Deslocamento em bytes no arquivo de origem (suporta arquivos > 4 GiB) |
| `file_id` / handle | `u32` + `u32` (ou `Arc<BackingFile>`) | 8 B | Identificador do arquivo de origem e geração/flags (comprimento já consta em `summary.bytes`, mantendo DRY) |
| **Total** | | **56 B** | **Cabe integralmente em uma única cache line de 64 B** |

---

### 2.3. Kernels SWAR/SIMD sob Demanda e Cursor de Grafemas (`unicode/`)

O custo de análise Unicode não deve recair sobre texto ASCII puro (caso dominante em código-fonte e logs).

- **Fast-path via `TextSummary::flags`:** se `HAS_NON_ASCII == 0`, contagens UTF-16 igualam `bytes` e limites de caracteres/grafemas são triviais (exceto CRLF, sinalizado por `HAS_CRLF`).
- **Kernels SWAR (SIMD Within A Register) e SIMD opcional:** varrem 8 bytes por instrução (SWAR portável em `u64`) ou vetores SIMD para localizar `\n`, `\r`, `\t`, bytes de continuação UTF-8 (`(b & 0xC0) != 0x80`) e detectar ASCII rapidamente durante a construção de folhas e navegação.
- **Execução sob demanda:** segmentação completa de *Extended Grapheme Clusters* (UAX #29) só é invocada em janelas locais ao redor do cursor ou do viewport ativo, nunca no documento inteiro.

---

### 2.4. Virtualização Estritamente 2D (`layout/`)

Editores que assumem linhas curtas colapsam ao abrir arquivos minificados com uma linha de 50 MB. O pipeline de layout do `koda-text` é virtualizado nos dois eixos (vertical **e** horizontal):

```text
Buffer (ByteOffset)
  └── DisplayMap
        ├── TabMap      (expansão de '\t' por paradas de tabulação)
        ├── WrapMap     (quebra visual opcional usando TextMeasurer)
        └── Viewport2D  (recorte vertical [row_start..row_end] e horizontal [col_start..col_end])
```

- **Complexidade garantida:** qualquer consulta para renderização de quadro opera em $O(\log N + W_{\text{viewport}})$, onde $N$ é o tamanho do documento e $W_{\text{viewport}}$ é a quantidade de glifos/colunas visíveis na tela.
- **Regra absoluta:** nenhuma função de layout materializa uma linha lógica inteira sem limite de largura/viewport.

---

### 2.5. Modelo de Edição, Concorrência Efêmera CoW e Histórico (`edit/`)

- **Coordenada canônica:** toda edição em `Transaction` opera sobre intervalos `ByteOffset(usize)` validados e normalizados.
- **Snapshots CoW (`Arc`) efêmeros:** clonar um snapshot imutável do buffer custa $O(1)$ (incremento atômico de referência na raiz da B+ Tree). Destina-se exclusivamente a leitores concorrentes de curta duração (renderização em outra thread, busca assíncrona, envio de estado para LSP).
- **Undo/Redo via `ChangeSet` em árvore de revisões:** manter snapshots completos no histórico desperdiçaria nós antigos da B+ Tree indefinidamente. Em vez disso, cada transação gera um `ChangeSet` compacto e determinísticamente invertível, armazenado em uma árvore de revisões (`History`) que preserva ramificações de edição sem perda de histórico.

---

### 2.6. Fronteiras de Extensão Desacopladas

Para que `koda-text` funcione como motor/framework reutilizável por diferentes frontends (GPU, TUI, headless CLI, WASM, testes):

1. **`TextMeasurer` (trait em `layout/`):** inverte a dependência de medição de largura de texto. `koda-text` solicita a largura de pequenos trechos/clusters à implementação concreta (ex.: monospace 1-célula para TUI/testes, ou shaper proporcional de GPU em `koda-render`) sem conhecer fontes ou bibliotecas gráficas.
2. **`TextEditEvent` (em `edit/`):** evento estruturado e incremental emitido a cada transação aplicada (intervalo antigo em bytes/UTF-16, texto inserido, revisão), permitindo sincronização eficiente com `koda-lsp`, parsers incrementais (ex.: Tree-sitter) e extensões.
3. **`DisplayMap` (em `layout/`):** abstração de projeção bidirecional entre coordenadas lógicas (`ByteOffset` / `Point`) e coordenadas visuais (`DisplayPoint`), permitindo extensões futuras (folds, inlay hints, virtual text) sem poluir a B+ Tree subjacente.

---

## 3. Consequências e Trade-offs

### Benefícios
- **Latência previsível:** edições locais atualizam apenas o caminho raiz-folha ($O(\log N)$) sem realocar buffers contíguos.
- **Arquivos multi-GB seguros:** Tier 2 evita cópia integral para RAM e elimina riscos de `SIGBUS`/UB associados a `mmap`.
- **Imunidade a arquivos minificados:** a virtualização 2D impede travamentos em linhas de dezenas de megabytes.
- **Reuso real como framework:** `koda-text` pode ser testado, benchmarkado e embarcado sem qualquer stack gráfica.

### Custos Aceitos
- **Complexidade estrutural maior que um Gap Buffer ou Piece Table simples:** mitigada por modularização estrita (`tree`, `storage`, `unicode`, `edit`, `layout`), testes baseados em propriedades (*property-based testing*) e asserções estáticas de layout.
- **Cópia controlada nas páginas do LRU Cache (Tier 2):** pequeno custo de cópia por *cache miss* em comparação ao `mmap` *zero-copy*, trade-off deliberado em troca de segurança de memória absoluta e resiliência a falhas de I/O.
