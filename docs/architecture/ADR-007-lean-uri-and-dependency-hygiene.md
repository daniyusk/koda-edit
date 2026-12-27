# ADR-007: Conversor RFC 8089 `file://` Dedicado e Higiene de Dependências Pré-TUI (`CR-8`)

- **Status:** Aceito
- **Data:** 2026-11-28
- **Escopo:** `Cargo.toml`, `crates/koda-lsp`, `crates/koda-render`, `crates/koda-syntax`, `crates/koda-plugin`, `crates/koda-app`
- **Altera parcialmente:** [ADR-004](ADR-004-lsp-client-and-intelligence.md) (§2 — substituição de `url::Url` por `koda_lsp::Uri` RFC 8089 dedicado) e `AGENTS.md` (§5 Invariante 2 / §9)
- **Origem:** [AUDIT-001 — Etapa 5 (`CR-8`)](../audits/AUDIT-001-memory-scroll-architecture.md)

---

## 1. Contexto

A auditoria forense **AUDIT-001** identificou que o executável desktop `koda.exe` atingia **29,29 MiB** (`190` crates transitivos normais, `9` famílias duplicadas), com quatro fontes de peso desproporcional e acoplamento indevido antes da introdução do futuro frontend TUI leve:

1. **Pilha ICU4X completa arrastada por `url v2.5.9` (`36` crates + `5` proc-macros, `~8,4 MiB` `.rlib`):** `koda-lsp` e `koda-app` utilizavam `url::Url` exclusivamente para serializar/desserializar URIs LSP e converter caminhos locais em `file://` (`Url::from_file_path` / `Url::to_file_path`). O crate `url` puxava incondicionalmente `idna`, `idna_adapter`, `icu_normalizer`, `icu_properties`, `icu_collections`, `icu_locale_core`, `icu_provider`, `zerovec`, `zerotrie`, `tinystr`, `potential_utf`, `yoke`, `zerofrom`, `displaydoc` e `synstructure` — tabelas IDNA/UTS #46 completas que nunca são exercitadas em URIs `file://` locais.
2. **Duplicação tripla de `read-fonts` (`73,6 MiB` `.rlib`) e dupla de `font-types` em `koda-render`:** desalinhamento entre `skrifa 0.31` (`read-fonts 0.29.3`), `fontique 0.13` (`read-fonts 0.46.0`) e `harfrust 0.16` (`read-fonts 0.47.0`).
3. **Acoplamento de plataforma e janela em `koda-render`:** `wgpu` habilitava `vulkan` + `dx12` + `metal` simultaneamente em todos os sistemas operacionais (arrastando `ash` com `67,5 MiB` `.rlib` no build padrão Windows); `koda-render` dependia diretamente de `winit` e `arboard` (clipboard de SO).
4. **Dependências opcionais incondicionais e perfil release sem strip:** `regex` duplicado em `koda-syntax` apenas para `first_line_pattern` (shebang), `libloading 0.9` duplicado frente a `libloading 0.8` do `wgpu-hal`, `wasmi 2.0.3` incondicional em `koda-plugin`, `trash` incondicional em `koda-app`, e `[profile.release]` sem `strip = "symbols"` nem `panic = "abort"`.

---

## 2. Decisões Arquiteturais

### 2.1. Substituição de `url` por `koda_lsp::Uri` RFC 8089 Dedicado (`crates/koda-lsp/src/uri.rs`)

- **Decisão:** Remover a dependência `url` de `crates/koda-lsp` e `crates/koda-app`, substituindo-a por um tipo enxuto `koda_lsp::Uri(String)` + conversor RFC 8089 dedicado (`file_path_to_url` e `url_to_file_path`) em `crates/koda-lsp/src/uri.rs` (~330 linhas incluindo testes unitários).
- **Invariantes preservados:**
  - **Zero `lsp-types` legado / zero `fluent-uri`:** mantém a tipagem própria do protocolo LSP 3.17/3.18 sobre `serde_json::value::RawValue`.
  - **Validação estrita RFC 3986 na desserialização (`Uri::parse` / `Deserialize`):** exige esquema válido `<alpha>[<alpha>|<digit>|'+'|'-'|'.']*:` e rejeita espaços crus e caracteres de controle (`<= 0x20`, `0x7F`), preservando compatibilidade com URIs não-`file` devolvidas por servidores LSP (ex.: `https://` em `CodeDescription::href`).
  - **Cobertura completa RFC 8089 `file://`:**
    - **Windows Drive (`C:\...`, `C:/...`, verbatim `\\?\C:\...`):** produz `file:///C:/...` com percent-encoding RFC 3986 de segmentos; na decodificação aceita `file:///C:/...`, `file://localhost/C:/...`, separador legado `C|/` e `%3A`/`%3a` emitidos por servidores como `rust-analyzer` / VS Code.
    - **Windows UNC (`\\server\share\...`, `//server/share/...`, verbatim `\\?\UNC\...`):** normaliza o host para ASCII minúsculo em `file://<host>/<share>/...` e reconstrói `\\<host>\<share>\...`.
    - **POSIX (`/...`):** preserva bytes arbitrários via `OsStrExt`/`OsStringExt` em Unix, aceita autoridade vazia ou `localhost` e rejeita hosts remotos.
  - **Defesa contra entrada malformada:** rejeita caminhos relativos, bytes NUL (`\0` / `%00`), sequências percent-encoded truncadas/inválidas e `?query`/`#fragment` crus em `url_to_file_path`.

### 2.2. Alinhamento Tipográfico, Backends `wgpu` por Alvo e Desacoplamento de `koda-render`

- **Alinhamento Fontations (`read-fonts` ×1, `font-types` ×1):** alinhar `fontique = "0.13"`, `harfrust = "0.15"` e `skrifa = "0.49"` sobre a mesma versão `read-fonts 0.46.x` e `font-types 0.12.x`.
- **Backends `wgpu` por alvo (`[target.'cfg(...)'.dependencies]`):**
  - `cfg(windows)`: `dx12` por padrão, mantendo `vulkan` atrás da feature opt-in `wgpu-vulkan` (elimina `ash` do build padrão Windows).
  - `cfg(target_os = "macos")`: apenas `metal`.
  - `cfg(target_os = "linux")`: apenas `vulkan`.
- **Desacoplamento de `koda-render`:**
  - Substituir `winit` em `koda-render` por `raw-window-handle = "0.6"` (`WgpuBackend::new<W: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static>`).
  - Mover `clipboard.rs` e a dependência `arboard` de `koda-render` para `koda-app`.

### 2.3. Higiene de Features Pré-TUI e Perfil Release

- **`koda-syntax`:** remover `regex` e migrar `first_line_pattern` para `regex-automata` (`meta::Builder` com `nfa_size_limit(Some(64 KiB))`, já presente no workspace via `koda-text`/`regex-cursor`); alinhar `libloading` para `"0.8"` (eliminando duplicata frente ao `wgpu-hal`).
- **`koda-plugin`:** isolar `PaginatedBufferReader` e constantes de host em `reader.rs`, colocando `wasmi` atrás da feature `wasm-plugins` (`default = ["wasm-plugins"]`), permitindo builds TUI/minimalistas com `default-features = false` mantendo extensões declarativas (`plugin.toml`), `stdio`, Trust e formatação (`imara-diff`).
- **`koda-app`:** colocar `trash` atrás da feature `desktop-trash` (`default = ["dogfood-langs", "wasm-plugins", "desktop-trash"]`) com fallback *fail-closed* seguro (nunca converte silenciosamente exclusão para lixeira em exclusão permanente).
- **`[profile.release]` (`Cargo.toml` raiz):** habilitar `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"` e `panic = "abort"` (mantendo `strip = "none"` em `[profile.bench]` para preservar `debug = "line-tables-only"`).

---

## 3. Consequências

- **Positivas:**
  - Eliminação completa da pilha ICU4X (`url`) no workspace, de `ash` no build padrão Windows, de 2 cópias redundantes de `read-fonts`, 1 cópia de `font-types`, 1 cópia de `libloading` e da dependência direta de `regex` em `koda-syntax`.
  - `koda-render` torna-se independente de `winit` e de clipboard de SO (`arboard`).
  - Redução drástica do tamanho do executável release (`koda.exe`) e da contagem de crates transitivos, preparando a base para um frontend TUI leve sem `wgpu`/`winit`/`fontique`/`wasmi`/`trash`.
- **Trade-offs aceitos:**
  - `koda_lsp::Uri` não executa normalização IDNA/Punycode de domínios internacionais (UTS #46), pois o protocolo LSP em `koda-edit` converte exclusivamente caminhos locais (`file://`) e preserva URIs externas (`https://`) como strings validadas opacas.
  - Em builds com `panic = "abort"`, falhas irrecuperáveis encerram o processo sem *unwinding* (reforçando o invariante existente de zero `unwrap()`/`expect()` em caminhos de entrada de usuário ou I/O).

---

## Emenda (2026-12): Vulkan no build padrão do Windows para GPUs AMD

**Contexto.** Em uma GPU AMD Radeon integrada (Windows 11), o backend `dx12` mantém um núcleo de CPU
ocupado com o editor parado. A thread responsável pertence ao driver (`amdxc64.dll`) e alterna
`Sleep(0)` com `WaitForSingleObject(h, 0)` a partir do primeiro frame. O loop de eventos do Koda
permanece bloqueado, como exige o Invariante 5 da Fase 2.

| Configuração | CPU em repouso (1 núcleo) |
|---|---|
| `main` em `c0dd092`, `dx12`, `--release` | 99,8–100,3% |
| Com a emenda, `vulkan` (automático), debug | 0,0% |
| Com a emenda, `--backend dx12`, debug | 76,3% |

O Radeon Anti-Lag estava ligado nessa máquina e é a causa **suspeita**, não comprovada: nenhuma
configuração do driver foi alterada para testar.

**Decisão.** `wgpu-vulkan` passa a integrar as features padrão de `koda-app`. No modo automático, o
Vulkan é tentado primeiro só quando o monitor primário é atendido por uma GPU AMD; se falhar, vale o
`dx12`. As demais GPUs no Windows continuam em `dx12`, e `--backend dx12|vulkan` força a escolha.

**Custo aceito.** `ash` volta ao build padrão do Windows, revertendo parte do ganho de compilação
desta ADR. `--no-default-features` continua disponível para builds sem Vulkan.
