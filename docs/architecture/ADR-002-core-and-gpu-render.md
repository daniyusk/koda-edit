# ADR-002: Arquitetura da Fase 2 — Orquestrador Headless (`koda-core`), Motor GPU (`koda-render`) e Shell de Aplicação (`koda-app`)

- **Status:** Aceito
- **Data:** 2026-11-26
- **Escopo:** `crates/koda-core`, `crates/koda-render`, `crates/koda-app`
- **Pré-requisito:** [ADR-001](ADR-001-text-engine-core.md) (`crates/koda-text`, concluído e congelado quanto a acoplamento reverso)

---

## 1. Contexto e Requisitos

Com a Fase 1 (`crates/koda-text`) concluída — entregando B+ Tree Dual-Tier, I/O posicional com LRU Page Cache, transações multi-cursor, árvore de revisões e virtualização 2D (`DisplayMap` / `Viewport2D`) — a Fase 2 constrói as camadas superiores que transformam a *Text Engine* em um editor desktop completo, mantendo intactos o startup instantâneo, o baixíssimo consumo de RAM/VRAM e a portabilidade headless.

Requisitos arquiteturais determinantes:

1. **Preservação absoluta de `koda-text`:** nenhum código de UI, janela, GPU, gerenciamento de documentos ou sistema de arquivos de aplicação pode vazar para `crates/koda-text`.
2. **Orquestração 100% headless e testável (`koda-core`):** todo o estado do editor (documentos, comandos, ações, salvamento atômico, recarregamento por alteração externa) deve operar sem GPU, sem janela e sem runtime async, permitindo testes determinísticos rápidos e futuros frontends alternativos (TUI, CLI, testes integrados).
3. **Orçamento estrito de GPU e latência (`koda-render`):** o editor não é um jogo 3D; alocações agressivas de VRAM, múltiplos frames em voo ou pipelines complexos degradam latência de digitação (*input-to-photon*) e consumo de memória residente.
4. **Tipografia moderna e sob demanda:** suporte a shaping completo, *ligatures*, scripts complexos e emojis coloridos `COLRv1`, sem o custo de mapear ansiosamente todas as fontes do sistema operacional no startup.
5. **Consumo zero em idle e entrada internacional impecável (`koda-app`):** 0% de uso de CPU/GPU quando o usuário não está interagindo, sem perda de acentuação em layouts com *dead keys* (ABNT2, US-Intl) ou IME.

---

## 2. Topologia do Workspace e Direção de Dependências

O grafo de dependências do workspace é estritamente acíclico (DAG em diamante):

```text
                ┌──────────────────────────────┐
                │    koda-app  (bin `koda`)    │
                │  winit loop, IME, DirtyFlags │
                └──────────────┬───────────────┘
                               │
               ┌───────────────┴───────────────┐
               ▼                               ▼
┌──────────────────────────────┐ ┌──────────────────────────────┐
│          koda-core           │ │         koda-render          │
│  Orquestrador headless,      │ │  SurfaceBackend, wgpu (2 DC),│
│  documentos, comandos, I/O   │ │  fontique/harfrust/skrifa/   │
│  síncrono e notify watcher   │ │  zeno/etagere                │
└──────────────┬───────────────┘ └──────────────┬───────────────┘
               │                                │
               └───────────────┬────────────────┘
                               ▼
                ┌──────────────────────────────┐
                │          koda-text           │
                │  Text Engine headless (F1)   │
                └──────────────────────────────┘
```

### Fronteiras Obrigatórias

- **`koda-core` proibido de depender de:** `winit`, `wgpu`, `skrifa`, `crossterm`, `tokio`, `async-std` ou qualquer crate gráfico/async.
- **`koda-render`:** isola detalhes de GPU e fontes atrás de `SurfaceBackend`, implementa `koda_text::TextMeasurer` e traduz `koda_core::RenderFrame` em instâncias GPU (`SceneBuilder`), sem acoplar ao loop de eventos nem mutar estado de sessão de `koda-core`.
- **`koda-app`:** concentra exclusivamente o loop de eventos do SO (`winit`), tradução de eventos em comandos do `koda-core` e submissão de quadros ao `koda-render`.

---

## 3. Decisões Arquiteturais

### 3.1. Orquestrador Headless e Concorrência de Disco Síncrona (`koda-core`)

#### Por que `std::thread` + canais + `BufferSnapshot` (`Arc`), sem runtime async

Operações de disco em um editor local (abrir arquivo, salvar, indexar Tier 2 em segundo plano, reagir a eventos do sistema de arquivos) são de baixa cardinalidade e naturalmente expressas por *workers* dedicados com canais bloqueantes. Introduzir `tokio` ou `async-std` adicionaria dezenas de crates transitivos, maior tempo de compilação, maior tamanho de binário e complexidade de coloração `async` sem ganho mensurável de latência.

- **Leitura e salvamento sem bloqueio da thread principal:** o salvamento captura um `BufferSnapshot` (`Arc`) em $O(1)$ (ADR-001) e o envia por canal para uma `std::thread` dedicada de I/O, permitindo que o usuário continue digitando enquanto os bytes são gravados em disco.
- **Watch do diretório pai com *debounce* (`notify`):** editores, formatadores (`rustfmt`), `git` e compiladores frequentemente executam *atomic save* (escrevem em um arquivo temporário e aplicam `rename` sobre o destino), substituindo o *inode* original. Vigiar diretamente o arquivo faz o watcher perder notificações subsequentes após o primeiro rename. Portanto, o watcher **sempre** registra o **diretório pai**, filtra eventos pelo nome do arquivo monitorado e aplica uma janela de *debounce* antes de notificar o orquestrador.

---

### 3.2. Motor de Renderização GPU Minimalista (`koda-render`)

#### Inicialização Estrita de `wgpu`

Por padrão, alocadores sub-alocados de GPU em `wgpu` reservam blocos grandes voltados a cargas 3D pesadas e mantêm filas de múltiplos quadros em voo. Para um editor de texto:

1. **`MemoryHints::Manual` com blocos de 4–8 MiB:**
   ```rust
   wgpu::MemoryHints::Manual {
       suballocated_device_memory_block_size: (4 * 1024 * 1024)..(8 * 1024 * 1024),
   }
   ```
   Mantém a pegada de VRAM controlada e previsível sem fragmentação excessiva.
2. **`desired_maximum_frame_latency: 1`:**
   Reduz a fila de apresentação ao mínimo suportado pela superfície, minimizando a latência *input-to-photon* entre o pressionamento de tecla e o pixel exibido na tela.
3. **Exclusão de `gles` e `webgpu` no build desktop padrão:**
   No `Cargo.toml` de `koda-render`, `wgpu` deve usar `default-features = false` e habilitar apenas os backends nativos desktop (Vulkan, DX12, Metal) e compilação WGSL, reduzindo tempo de build, superfície de código e tamanho do binário final.

#### Isolamento via `SurfaceBackend` e Arquitetura de 2 Draw Calls Instanciados

Toda interação direta com `wgpu` é encapsulada atrás da trait `SurfaceBackend`. Isso permite testar o gerador de cena/instâncias sem GPU real (backend *null*/mock em CI) e abrir caminho para backends alternativos sem contaminar o restante da aplicação.

Cada quadro é renderizado em exatamente **2 draw calls instanciados** diretamente sobre a textura de apresentação (zero texturas MSAA intermediárias):

1. **Draw Call 1 — `QuadInstance` (32 bytes):** fundos de janela/painéis, linha ativa, seleções, cursores, bordas, divisores, scrollbars e caixas com cantos arredondados. Bordas e cantos arredondados são avaliados analiticamente por **SDF (*Signed Distance Field*) no fragment shader** com anti-aliasing em espaço de tela (`fwidth` / transição de 1 px), dispensando completamente render targets MSAA.
2. **Draw Call 2 — `GlyphInstance` (32 bytes):** todos os glifos visíveis do viewport 2D amostrados de um atlas 2D (máscaras alfa monocromáticas/subpixel e entradas coloridas RGBA8 para `COLRv1`).

#### Contratos de Memória em Tempo de Compilação (`32 B` + `32 B`)

Ambos os registros de instância ocupam exatamente meia cache line (32 bytes, alinhados a 4 bytes, `#[repr(C)]`, zero padding implícito) para maximizar throughput de upload CPU→GPU:

```rust
const _: () = assert!(core::mem::size_of::<QuadInstance>() == 32);
const _: () = assert!(core::mem::size_of::<GlyphInstance>() == 32);
```

| Estrutura | Orçamento | Campos Previstos (layout 32 B) | Papel |
| :--- | :---: | :--- | :--- |
| `QuadInstance` | **32 B** | `bounds: [f32; 4]` (16 B), `color: u32` (4 B), `border_color: u32` (4 B), `corner_radius: f32` (4 B), `border_width_and_flags: u32` (4 B) | Primitivas retangulares e SDF arredondadas (Pass 1) |
| `GlyphInstance` | **32 B** | `pos_size: [f32; 4]` (16 B), `atlas_uv_rect: [u16; 4]` (8 B), `color: u32` (4 B), `atlas_page_and_flags: u32` (4 B) | Glifos monocromáticos e coloridos `COLRv1` (Pass 2) |

*(Os nomes exatos dos campos podem evoluir durante a implementação desde que preservem `#[repr(C)]`, zero padding e o contrato rígido de 32 bytes.)*

---

### 3.3. Pilha Tipográfica Sob Demanda (`fontique` + `harfrust` + `skrifa` + `zeno` + `etagere`)

O pipeline de texto em `koda-render` é composto por cinco crates especializados e ortogonais do ecossistema Rust moderno:

| Etapa | Crate | Responsabilidade |
| :--- | :--- | :--- |
| 1. Descoberta e Fallback | `fontique` | Enumeração leve de fontes do sistema e seleção de fallback por script/estilo sob demanda |
| 2. Shaping | `harfrust` | Shaping OpenType completo em Rust puro (ligaduras, kerning, marcas combinantes, scripts complexos) |
| 3. Leitura e Cores | `skrifa` | Leitura zero-copy de tabelas OpenType, métricas, contornos vetoriais e grafos de cor `COLRv1` |
| 4. Rasterização | `zeno` | Rasterização vetorial de alta qualidade dos contornos/camadas extraídos pelo `skrifa` |
| 5. Atlas 2D | `etagere` | Empacotamento dinâmico em retângulos (*shelf/guillotine allocator*) para o atlas de glifos na GPU |

#### Por que `cosmic-text` e `swash` são proibidos

1. **Evitar `mmap` ansioso no startup:** `cosmic-text` (via `fontdb` em configuração padrão) tende a mapear ou escanear agressivamente coleções de fontes no carregamento inicial, penalizando tempo de inicialização e RSS — além de duplicar lógica de layout de parágrafo que conflita com a virtualização 2D (`DisplayMap` / `Viewport2D`) já construída em `koda-text`.
2. **Suporte confiável a `COLRv1` e manutenção moderna:** `swash` não oferece suporte completo a `COLRv1` (padrão atual de emojis vetoriais coloridos) e foi progressivamente sucedido pela pilha `skrifa` + `harfrust` + `fontique` (mantida junto ao ecossistema Linebender / Google Fonts `fontations`).

---

### 3.4. Loop de Eventos `winit`, `DirtyFlags` e Entrada Internacional (`koda-app`)

1. **`ControlFlow::Wait` / `ControlFlow::WaitUntil` obrigatório:**
   O processo permanece dormindo no *event loop* do sistema operacional quando não há entrada nem temporizador ativo (ex.: piscar do cursor ou *debounce*). `ControlFlow::Poll` é estritamente proibido para preservar bateria e evitar consumo contínuo de CPU/GPU.
2. **Coalescência via `DirtyFlags` em `about_to_wait()`:**
   Múltiplos eventos entregues no mesmo lote (ex.: rajada de *scroll*, movimentação do mouse, redimensionamento contínuo ou edição rápida) apenas ativam bits em `DirtyFlags` (`LAYOUT`, `SCENE`, `SURFACE`, `CURSOR`, etc.). Somente em `about_to_wait()` o estado pendente é reconciliado em um único `window.request_redraw()`.
3. **Bloqueio de redraw em `WindowEvent::Occluded(true)`:**
   Quando a janela está minimizada ou totalmente encoberta pelo compositor do SO, nenhum trabalho de layout ou submissão GPU é executado até receber `Occluded(false)`.
4. **Texto via `KeyEvent::text` e `WindowEvent::Ime`:**
   A inserção de texto nunca deve deduzir caracteres a partir de `PhysicalKey` ou `KeyCode`. O texto confirmado é sempre extraído de `KeyEvent::text` (respeitando *dead keys* de teclados ABNT2 e US-Intl como `´ + a -> á`, `~ + o -> õ`, `^ + e -> ê`) integrado aos eventos `WindowEvent::Ime` (`Preedit` e `Commit`) para composição de idiomas CJK e acentuação gerenciada pelo SO. Atalhos de comando (`Ctrl+S`, `Ctrl+Z`, etc.) utilizam `LogicalKey`/`PhysicalKey` + modificadores de forma explícita e separada da inserção textual.

---

## 4. Consequências e Trade-offs

### Benefícios

- **Arquitetura pronta para múltiplos frontends:** `koda-core` pode ser testado em CI headless e reutilizado por uma futura interface TUI ou modo CLI sem puxar nenhuma dependência gráfica.
- **Baixíssima latência e pegada de memória:** 2 draw calls instanciados (32 B/instância), `desired_maximum_frame_latency: 1`, blocos VRAM de 4–8 MiB e zero MSAA mantêm o editor responsivo mesmo em GPUs integradas modestas.
- **Zero custo em idle:** `ControlFlow::Wait`/`WaitUntil` + `Occluded(true)` + coalescência em `about_to_wait()` eliminam trabalho redundante.
- **Experiência nativa de escrita:** `KeyEvent::text` + `WindowEvent::Ime` + `harfrust`/`skrifa`/`COLRv1` oferecem suporte internacional real desde o primeiro dia.

### Custos Aceitos

- **Integração manual da pilha tipográfica:** compor `fontique` + `harfrust` + `skrifa` + `zeno` + `etagere` exige mais código de cola do que adotar `cosmic-text` pronto, trade-off deliberado em troca de controle total sobre lazy loading, `COLRv1` e integração limpa com a virtualização 2D de `koda-text`.
- **Restrição estrita a 2 passes de renderização:** efeitos visuais avançados (ex.: blur de fundo ou sombras multi-passe) ficam deliberadamente fora do escopo padrão para proteger o orçamento de 2 draw calls e simplicidade do renderer.
