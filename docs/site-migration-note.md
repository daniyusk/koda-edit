# Nota Arquitetural — Migração Futura de `site/` para Repositório Dedicado (`koda-site`)

- **Data:** 2026-12-30
- **Contexto:** PRs #9 a #14 (`feat/koda-site` até `feat/site-scroll-wave`) introduzem uma landing page bilíngue estática (`site/`), fontes `.woff2`, testes Playwright (`tests/site/`) e Selenium/Safari (`.github/workflows/site.yml`), originalmente empilhados sobre a branch de Koda Agents (`feat/agents-and-editor-ui`).

## Decisão Registrada

1. **Não renomear para `web/`:** em um repositório de editor desktop/TUI em Rust, `web/` sugere um target Web/WASM do próprio aplicativo e gera ambiguidade com `crates/`. Caso permaneça temporariamente no monorepo, usar `website/` ou manter `site/`.
2. **Migração futura para repositório próprio (`koda-site`):**
   - Mantém o repositório `koda-edit` exclusivamente focado no workspace Rust (clone enxuto, histórico limpo, sem `package-lock.json`, Playwright ou Selenium/Python no CI do editor).
   - Evita acoplar ciclos de deploy e copy do site de marketing às releases ou feature flags (`agents`) do editor.
3. **Passos recomendados quando a migração for executada:**
   - Criar o repositório `daniyusk/koda-site`.
   - Consolidar os commits dos PRs #9–#14 a partir da `main` (removendo a dependência da branch do PR #8) e mover `site/`, `tests/site/` e `.github/workflows/site.yml` para o novo repositório.
   - Alinhar a seção de Koda Agents no site ao estado real de distribuição (`--features agents` opt-in conforme `ADR-014`).
   - Fechar os PRs empilhados #9–#14 no repositório `koda-edit`.
