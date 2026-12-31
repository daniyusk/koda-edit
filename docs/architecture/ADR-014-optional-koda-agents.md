# ADR-014: Koda Agents Opcional via Feature Flag, Isolamento de Renderização e Política Low-End

- **Status:** Aceito
- **Data:** 2026-12-30
- **Relacionado:** `AGENTS.md`, `ADR-007`, `ADR-012`, `ADR-013`

---

## 1. Contexto

A introdução do subsistema **Koda Agents** (`koda-models`, `koda-agent-tools`, `koda-agents`, `koda-agent-ui`) adiciona capacidades de conversa com modelos locais/nuvem, ferramentas de workspace com aprovação explícita e integração MCP `stdio`.

Entretanto, `koda-edit` prioriza execução ultraleve em computadores antigos (*low-end*), binário enxuto, zero dependências de rede/TLS desnecessárias no núcleo e compilação compatível com `glibc 2.28` no Linux. Acoplar incondicionalmente as 4 crates de agentes + cliente HTTP/TLS em `koda-app` e `koda-render` violaria esses objetivos e misturaria o passe de renderização com mutação de estado de UI.

---

## 2. Decisões Arquiteturais

1. **Feature Cargo opcional `agents` (opt-in por padrão em `koda-app` e `koda-render`):**
   - `crates/koda-render`: `agents = ["dep:koda-agent-ui"]` (desabilitada por padrão).
   - `crates/koda-app`: `agents = ["dep:koda-agents", "dep:koda-models", "dep:koda-agent-ui", "dep:koda-agent-tools", "dep:crossbeam-channel", "dep:serde_json", "koda-render/agents"]`.
   - Builds padrão e `--no-default-features` de `koda-app`, `koda-render` e `koda-tui` **nunca** linkam `ureq`, `rustls`, `schannel` ou crates de agentes.
   - `koda-core`, `koda-text`, `koda-runtime` e `koda-tui` permanecem **100% livres** de dependências de agentes.

2. **Imutabilidade de estado em `koda-render`:**
   - `SceneBuilder::render_agents` recebe `&koda_agent_ui::View` **imutável** e grava resultados geométricos (alvos clicáveis, zonas de arraste, retângulo de cursor/IME e scroll/caret resolvidos) em `AgentPaintFeedback`, aplicado pelo host (`koda-app`) fora do passe de pintura.
   - O hot-path de renderização em `agent_scene` reutiliza tabelas de avanço do `FontManager` e buffers scratch do `SceneBuilder` sem alocações heap por frame.

3. **Pilha HTTP/TLS enxuta e sem duplicação criptográfica:**
   - Transporte síncrono bloqueante sobre `std::thread` + `crossbeam-channel` + `ureq` (zero `tokio`/`reqwest`).
   - Windows utiliza `schannel` (TLS nativo do SO).
   - Linux/macOS utilizam `rustls` com **um único provedor criptográfico** (`ring`, proibida duplicação simultânea com `aws-lc-rs`/`aws-lc-sys`/`cmake`), preservando o piso `glibc 2.28`.

4. **Hardening obrigatório em `koda-agent-tools`:**
   - Toda invocação `git` passa integralmente as 10 proteções do Invariante 1 da Fase 6A (`--no-optional-locks`, `--no-pager`, `-c core.fsmonitor=false`, `-c core.hooksPath=/dev/null|NUL`, `-c diff.autoRefreshIndex=false`, `-c safe.bareRepository=explicit`, `-c protocol.allow=never`, `-c hook.post-index-change.enabled=false`, `-c diff.external=`, além de `--no-ext-diff` e `--no-textconv` em `git diff`).
   - Substituições atômicas em disco usam `sync_data()` e *retry backoff* `[10, 20, 30, 40] ms` para `os error 5/32` no Windows (`ADR-013`).

5. **Encerramento determinístico e suporte a hardware legado:**
   - `KodaApp::cleanup_resources()` interrompe explicitamente threads/sockets de Agents antes de encerrar o loop de eventos, e `catalog::load` checa cancelamento entre etapas.
   - `RenderBackendChoice::Auto` degrada automaticamente para `Win32SoftwareBackend` no Windows quando DX12 e Vulkan falham em hardware antigo.
   - `editor.reduced_motion` em `config.toml` (e o backend `Software` automaticamente) desativam animações decorativas.

6. **Nota sobre o site institucional (`site/`):**
   - A landing page bilíngue e sua suíte Playwright/Safari (PRs #9–#14) **não devem permanecer acopladas ao repositório Rust principal** nem empilhadas sobre a branch de Agents.
   - **Ação futura registrada:** migrar `site/` (ou `website/`) e `tests/site/` para um repositório dedicado (`koda-site`), mantendo o histórico, clone e CI de `koda-edit` exclusivamente focados no editor.
