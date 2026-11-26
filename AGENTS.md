# AGENTS.md — Governança Arquitetural do `koda-edit`

Este arquivo define as regras obrigatórias para qualquer engenheiro humano ou agente de IA que criar, modificar ou revisar código neste repositório. Nenhuma conveniência local pode violar os invariantes abaixo.

---

## 1. Princípios de Engenharia

- **DRY com discernimento:** extraia lógica duplicada real, mas não crie abstrações genéricas antes da necessidade concreta.
- **Funções pequenas e coesas:** cada função deve fazer uma única coisa bem definida, com fluxo claro e sem efeitos colaterais ocultos.
- **Módulos profundos, zero abstrações prematuras:** esconda complexidade atrás de interfaces simples e estáveis; evite *traits*, camadas de indireção ou *crates* vazios sem consumidor real.
- **Zero dependências desnecessárias:** cada nova dependência no `Cargo.toml` deve justificar seu custo de compilação, superfície de segurança e tamanho binário. Prefira `core`/`std` quando suficiente.
- **Privacy-first por construção:** zero telemetria, zero chamadas de rede silenciosas, zero coleta de métricas externas.
- **Separação estrita de camadas (sem acoplamento reverso):** `crates/koda-text` é uma *Text Engine* puramente headless. Nunca introduza dependências de UI, sistema de janelas, GPU, fontes de sistema operacional ou LSP dentro de `koda-text`.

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

## 3. Disciplina de `unsafe` e Qualidade de Código

- `unsafe_op_in_unsafe_fn` e `clippy::undocumented_unsafe_blocks` estão configurados como **`deny`** no workspace.
- Todo bloco `unsafe` deve ser mínimo, isolado (ex.: kernels SIMD/SWAR em `unicode/` ou wrappers de I/O posicional) e precedido por comentário `// SAFETY:` provando formalmente todas as pré-condições.
- Evite `.clone()` gratuito em caminhos quentes; prefira empréstimo (`&T`, `&str`, `&[u8]`) e pré-alocação quando o tamanho for conhecido.
- Toda API pública em `koda-text` deve possuir documentação (`missing_docs = "warn"`).

---

## 4. Anti-Patterns Proibidos

- `enum Node { Internal(InternalNode), Leaf(LeafNode) }` — viola o Invariante 2.
- `memmap2` ou `mmap` retornando `&[u8]` no core — viola o Invariante 3.
- `line_to_string()` / `collect::<String>()` sobre uma linha lógica sem recorte de viewport — viola o Invariante 5.
- `Vec<Arc<Rope>>` como pilha de Undo/Redo — viola o Invariante 6.
- Dependências de `winit`, `wgpu`, `tokio`, GUI toolkits ou protocolos LSP dentro de `crates/koda-text` — viola o desacoplamento headless.
- `unwrap()` ou `expect()` em caminhos alcançáveis por entrada de usuário ou falhas de I/O.

---

## 5. Skills e Validação Obrigatória

Consulte as skills instaladas em `.agents/skills/` para diretrizes idiomáticas de Rust, performance, segurança de memória, revisão de código, Clean Code, filosofia de design de software e SOLID.

Antes de concluir qualquer alteração ou commit, execute e garanta zero erros e zero warnings:

```bash
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
