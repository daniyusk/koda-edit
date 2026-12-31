# Koda Agents no desktop

O painel tem duas abas com a mesma conversa. **Copiloto** abre à direita do código, sem cobrir o editor. **Agentes** ocupa toda a área de trabalho, com a lista de sessões à esquerda. Clique na aba ou use **Ctrl+Shift+A** para ir e voltar. O painel cresce a partir da própria borda e o código não se reorganiza embaixo dele. Com movimento reduzido, a troca é imediata. Para abrir o painel, clique no ícone do Koda na barra lateral ou use **Ctrl+Shift+I**. O atalho leva o teclado para o painel e, se o painel já estiver com o teclado, devolve ao código. O painel começa com 384 px e aceita de 300 a 760 px. Arraste a borda esquerda para ajustar e dê dois cliques nela para voltar ao padrão. A tela usa o renderizador nativo do Koda, com o tema, o atlas de fontes e os componentes do próprio editor. Ela segue o idioma do editor (português ou inglês) e a troca vale na hora. Os nomes abaixo estão em português.

O painel é opcional ([ADR-014](architecture/ADR-014-optional-koda-agents.md)). Ele só existe em um build feito com `--features agents`. Sem essa opção, o Koda não mostra o ícone, não reserva espaço para ele e não inclui o cliente de rede.

## Rodar e fazer a primeira pergunta

1. Abra um terminal na raiz do workspace Rust e execute `cargo run --locked -p koda-app --features agents --bin koda -- --new-window --no-session`.
2. Abra o seletor de modelos com `Ctrl+M` ou clicando no nome do modelo dentro da caixa de texto. O inventário e a recomendação são calculados ao abrir. Use **Atualizar** para atualizar memória, arquivos e configuração. As opções da lista são rotas configuradas. O nome de um modelo na lista não confirma que ele já está instalado.
3. Para operação local, deixe um serviço compatível rodando em loopback. Com [Ollama](https://docs.ollama.com/openai), confira `ollama list` e selecione uma rota cujo `model` esteja disponível. Para `llama-server`, sirva um GGUF existente na porta 8080 com o alias `local-model` ou edite o registro. Nenhum servidor é iniciado pelo Koda.
4. Em **Perguntar**, escreva uma pergunta curta e pressione `Enter`. Uma mensagem sobre o daemon indica que a rota não respondeu. Confira a porta e o nome do modelo. Use `Shift+Enter` para quebrar a linha, `Esc` para interromper uma resposta ou fechar o seletor e `Ctrl+Shift+I` para voltar ao editor. Fechar o painel mantém a sessão. O botão quadrado no lugar do enviar cancela o turno.
5. Para usar uma API, defina no ambiente do processo a variável indicada no seletor, inicie o Koda e escolha um modelo do grupo **Nuvem**. Confira a URL e o conteúdo antes de aceitar. Em conversas existentes, o histórico recente do mesmo destino também pode acompanhar o pedido. Use **Nova sessão** para começar sem histórico.

| Modo | Perfil automático | Ações possíveis |
| --- | --- | --- |
| Ask | Fast, depois Coder | Responder ao texto e anexos confirmados |
| Edit | Coder com `tools = true` | Ler, buscar e propor edições |
| Agent | Coder com `tools = true` | Operações de Edit, comandos autorizados e MCP |
| Plan | Reasoning, depois Coder ou Fast | Elaborar um plano público sem executar ferramentas |

`Tab` alterna modos. Clicar em um modelo fixa a seleção manual. **Automático** restaura o roteamento. A escolha automática respeita a origem local ou remota e o orçamento estimado de memória. Reasoning depende de Plan ou de seleção explícita. Fast já atende pedidos curtos. O preenchimento automático dentro do buffer de código ainda é uma etapa posterior.

### Contexto e aprovação

- Em um workspace confiável, digite `@` e escolha com as setas e `Tab` ou `Enter`. Exemplos de filtros incluem `@arquivo:lib`, `@pasta:src`, `@terminal` e `@git`. Aceite até quatro anexos. Remova um pelo próprio marcador. A busca de sugestões usa um índice limitado a 2.048 entradas e cinco resultados visíveis.
- O arquivo aberto aparece como sugestão na caixa de texto. Ele só entra na mensagem depois de um clique.
- Cada bloco de código terminado em uma resposta tem **copiar** e **inserir no cursor**. Inserir usa o arquivo aberto, nunca um terminal, e pode ser desfeito com `Ctrl+Z`.
- Um arquivo vem do disco. Uma pasta fornece a lista imediata de até 256 entradas. O terminal usa até 30 linhas da tela ativa. Git usa o HEAD e até 64 caminhos alterados disponíveis no editor. Revise possíveis segredos, especialmente no terminal. As heurísticas de proteção são parciais.
- O envio com anexos ou para a nuvem exige revisão. A prévia temporária é removida depois da decisão. Cada ferramenta pede uma autorização própria. Na nuvem, a autorização inclui enviar o resultado da ferramenta ao provedor. Recusar encerra aquela solicitação.
- Para editar, salve os documentos modificados e feche o arquivo de destino no editor. Escolha **Aplicar** ou **Descartar** sobre o diff do arquivo. A escrita exige uma segunda aprovação e revalida o conteúdo. **Desfazer** reverte a última edição do escopo atual se o arquivo continuar como foi gravado. O MVP trata uma substituição única por proposta.
- Os cartões de atividade expõem as etapas e o plano público. Clique para expandir. O movimento respeita `KODA_REDUCED_MOTION=1`. A interface mantém até 128 blocos e 128 KiB de histórico visual.

## 1. Mapa do workspace

| Camada | Responsabilidade e entrada no código |
| --- | --- |
| [koda-models](../crates/koda-models/src/lib.rs) | Registro, roteamento, detecção de hardware e armazenamento, independentes da janela |
| [koda-agent-tools](../crates/koda-agent-tools/src/lib.rs) | `ToolCall`, esquemas, validação de argumentos, arquivos, processos e MCP |
| [koda-agents](../crates/koda-agents/src/lib.rs) | `Request`, `Mode`, `AgentEvent` e a porta para a thread do agente. Depende de models e tools |
| [koda-agent-ui](../crates/koda-agent-ui/src/lib.rs) | `View`, `Action`, texto, seleção, áreas clicáveis e quebra de linhas, sem executor ou GPU |
| [koda-render](../crates/koda-render/src/agent_scene.rs) | Painel ao lado do código: [conversa](../crates/koda-render/src/agent_scene/feed.rs), [caixa de texto](../crates/koda-render/src/agent_scene/composer.rs) e [seletor de modelos](../crates/koda-render/src/agent_scene/popover.rs) sobre o backend do editor |
| [koda-app](../crates/koda-app/src/app/agents.rs) | `Panel` liga winit, confiança da sessão, tarefas e apresentação |

O desktop já usa winit e wgpu. A cena reutiliza as duas listas de instâncias de retângulos e glifos. O editor continua dono dos documentos, do terminal e da decisão de confiança. A TUI, `koda-core` e `koda-text` ficam fora da árvore de dependências de inferência.

## 2. Registro e armazenamento

O [registro distribuído](../config/models.toml) é incorporado ao binário. Para substituir as rotas, salve uma cópia em `models.toml` na pasta pessoal de dados. No Windows, o caminho padrão é `%LOCALAPPDATA%\koda\models.toml`. Quando `KODA_DATA_DIR` estiver definida, use essa pasta. A configuração pessoal substitui o registro inteiro. Um arquivo inválido gera erro. A ausência do arquivo usa os padrões. O workspace aberto não fornece a configuração.

Exemplo mínimo com uma rota local e uma API de código válida se o provedor servir esse identificador.

```toml
max_disk_bytes = 10_737_418_240

[models.rapido]
model = "qwen2.5-coder:1.5b"
base_url = "http://127.0.0.1:11434/v1"
local = true
profile = "fast"
context = 4096
tools = false

[models.codigo]
model = "qwen/qwen3-coder"
base_url = "https://openrouter.ai/api/v1"
local = false
key_env = "OPENROUTER_API_KEY"
profile = "coder"
context = 32768
tools = true
```

[Registry, Model e Profile](../crates/koda-models/src/registry.rs) validam as rotas. Os exemplos completos incluem OpenRouter, Groq, Together, Fireworks e Hugging Face. Confirme o identificador, a janela e o suporte a ferramentas no provedor escolhido. As chaves permanecem em variáveis de ambiente. URLs locais exigem loopback e dispensam credenciais. URLs remotas exigem HTTPS. A inferência remota ocupa zero bytes de pesos locais.

[Hardware](../crates/koda-models/src/hardware.rs) mede o paralelismo disponível e consulta RAM e GPU conforme a plataforma. No Windows, DXGI informa o orçamento local disponível ao processo. No Linux, o código consulta DRM e NVIDIA quando disponíveis. No Apple Silicon considera memória unificada. Valores ausentes aparecem como indisponíveis. A estimativa usa o maior orçamento disponível entre RAM e VRAM, sem somá-los. A escolha depende do tamanho, quantização e folga para o runtime. O servidor decide o dispositivo e a alocação final.

[Storage, Inventory, CachedModel e Download](../crates/koda-models/src/storage.rs) implementam as regras de disco.

- O inventário consulta as pastas de Ollama, [Hugging Face](https://huggingface.co/docs/huggingface_hub/guides/manage-cache) e LM Studio. Considera `OLLAMA_MODELS`, `HF_HOME`, `HF_HUB_CACHE` e `LMSTUDIO_MODELS` absolutos. Verifica referências dentro da raiz e conta hardlinks uma vez. A busca é limitada a 32.768 entradas e 256 pesos compartilhados. O Koda usa as origens existentes somente para leitura.
- As rotas distribuídas vêm sem download ativo. Para habilitar **Download**, inclua os quatro campos `download_name`, `download_url`, `download_bytes` e `download_sha256` documentados no TOML em uma rota local. Use um GGUF público Q4_K_M ou IQ4_XS de origem verificada. Prefira revisão fixa e hash fornecido pelo publicador.
- A ação pede confirmação, verifica memória, tamanho e hash de candidatos existentes antes da rede. Uma varredura parcial impede baixar outra cópia quando nenhum candidato foi confirmado. Novos pesos usam arquivo temporário, verificação de cabeçalho, tamanho e SHA-256 e publicação em `models/<sha256>.gguf`. O operador deve apontar o daemon ao peso desejado. Encontrar ou baixar um arquivo não o registra automaticamente no servidor.
- O limite inicial é 10 GiB privados. Zero desativa novos downloads. Se um novo peso exceder o limite, o download é recusado até liberar espaço ou ajustar o limite. Quando o limite é reduzido abaixo do uso, **Trim LRU** remove primeiro os pesos com recibo de uso mais antigo. Dentro do limite, **Clear cache** remove os pesos gerenciados. Ambas as ações exigem confirmação, mantêm os recibos e preservam os caches externos. O último uso é estimado pela rota associada ao peso após uma resposta.

## 3. Fluxo entre backend e frontend

1. [Entrada](../crates/koda-app/src/app/agents/input.rs) traduz eventos de janela em ações. [Catálogo](../crates/koda-app/src/app/agents/catalog.rs) lê a configuração, hardware, inventário e sugestões em segundo plano. A abertura do editor não carrega pesos.
2. [Turno](../crates/koda-app/src/app/agents/turn.rs) captura o contexto autorizado e monta o pedido fora da thread gráfica. A primeira submissão efetiva cria [Agent](../crates/koda-agents/src/actor.rs) em uma thread própria. Não há runtime assíncrono: essa thread executa as ferramentas, e cada pedido ao modelo usa uma [thread de rede](../crates/koda-agents/src/provider.rs) que termina com a resposta. Parar fecha o socket, portanto o servidor local também deixa de gerar.
3. Dois [canais limitados](https://docs.rs/crossbeam-channel/latest/crossbeam_channel/) aceitam dois trabalhos e 64 eventos. Produtores podem esperar por espaço. A UI usa `try_recv`, processa até 32 eventos por ciclo com alvo de 1,4 ms e solicita novo despertar se necessário. Cada decisão pendente tem um canal de uso único. O transporte é o [ureq](https://docs.rs/ureq), com TLS do sistema: Schannel no Windows e rustls com as CAs do sistema no Linux e no macOS, onde certificados instalados só nas Chaves não são lidos. `SSL_CERT_FILE` indica outro conjunto.
4. [Orquestração](../crates/koda-agents/src/orchestration.rs) reúne contexto, pede plano ou resposta, valida e executa ferramentas autorizadas, observa resultados e emite texto ou diff. Os limites são seis rodadas e oito chamadas por turno. O cliente agrega texto SSE em lotes de cerca de 24 ms ou 2 KiB. `Stop` sinaliza o cancelamento da requisição e das ferramentas. Ele não desfaz efeitos de uma operação já concluída.
5. [AgentState](../crates/koda-agents/src/history.rs) conserva até seis turnos recentes em `Arc<str>` e um resumo extrativo de até 1.536 bytes. Trocar de workspace, confiança, endpoint ou modelo separa o histórico enviado. O uso de tokens e a velocidade exibidos são aproximações por caracteres. O limite real depende do tokenizer do modelo.

## 4. Contratos de implementação

O [ModelProvider](../crates/koda-agents/src/provider.rs) recebe o modelo, o corpo JSON e um consumidor assíncrono de texto. `OpenAiCompatible` implementa `POST /v1/chat/completions` com streaming. O [decodificador](../crates/koda-agents/src/stream.rs) reagrupa UTF-8 e argumentos fragmentados. Campos privados de raciocínio são descartados.

| Evento | Comportamento da interface |
| --- | --- |
| `Status`, `Tool` | Cartões recolhíveis de atividade e operação autorizada |
| `Delta` | Acumula apenas o trecho novo na resposta |
| `Approval`, `Diff` | Interrompe o avanço até `Agent::respond` ou cancelamento |
| `Applied`, `Reverted` | Atualiza o controle de reversão |
| `Error`, `Done` | Informa falhas e encerra o estado de execução |

O [acesso a arquivos](../crates/koda-agent-tools/src/files.rs) rejeita caminhos fora do projeto, links e nomes protegidos. A busca literal respeita regras de ignore. Os limites incluem arquivo UTF-8 de 256 KiB, resposta de ferramenta de 16 KiB, varredura de 8 MiB e diff de 24 KiB.

Os [processos](../crates/koda-agent-tools/src/process.rs) usam `koda-process`, argumentos fixos, ambiente reduzido, supervisão de subprocessos e limite de 90 segundos. Permitidos somente `cargo check`, `cargo test`, `cargo fmt --check`, `git status --short` e `git diff --stat`. Cargo opera offline. **Esta supervisão não fornece uma sandbox completa do sistema operacional.** Testes e scripts de compilação podem executar código do repositório com as permissões do usuário. Só aprove esses comandos em projetos que conhece.

Para MCP, configure `KODA_MCP_SERVER` com o caminho absoluto de um executável confiável externo ao projeto. A [integração stdio](../crates/koda-agent-tools/src/protocol.rs) suporta um servidor, uma operação por processo, inicialização, `tools/list` e `tools/call` com prazo de 30 segundos. A versão esperada é 2025-11-25. O agente solicita aprovação para cada uso. Consulte o [transporte MCP](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) e as [práticas de segurança](https://modelcontextprotocol.io/specification/2025-11-25/basic/security_best_practices) antes de conectar serviços externos.

## 5. Roadmap e verificação

| Ordem | Disponível no MVP | Próximo critério de saída |
| --- | --- | --- |
| 1. Conversa | Ask, Plan, SSE, Stop, histórico limitado | Validar latência até o primeiro token com daemons e provedores reais |
| 2. Ferramentas | Leitura, busca, processos aprovados e MCP stdio | Testar servidores reais e isolamento por plataforma |
| 3. Diff | Revisão por arquivo, recusa, gravação e reversão | Integrar mudanças com buffers abertos e aceitar blocos individuais |
| 4. Modelos | Perfis, hardware, caches, download verificado e LRU | Consultar disponibilidade no daemon sob demanda e integrar autocomplete no editor |
| 5. Interface | Layout responsivo, atividade, menções e transições reduzíveis | Medir tempo por quadro em hardware real com streams, busca e terminal simultâneos |

Execute na raiz. A galeria usa o compositor real com dados de demonstração. O teste de integração usa um servidor SSE em loopback, sem chave e sem baixar pesos.

```powershell
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --no-fail-fast -- --skip peak_memory_30m_lines_plus_active_terminal_stays_within_16mib
cargo test --locked --release -p koda-tui --test memory_30m_terminal_guard -- --nocapture
cargo test --locked -p koda-app --features agents --bin koda app::agents
cargo test --locked -p koda-agent-ui sustained_stream -- --nocapture
cargo run --locked -p koda-render --features agents --example ui_gallery -- target/agent-gallery/dark dark 1 --agents
cargo run --locked -p koda-render --features agents --example ui_gallery -- target/agent-gallery/light light 1 --agents
```

O [CI](../.github/workflows/ci.yml) executa a medição de pico de memória do terminal separadamente em release. O comando acima reproduz essa separação. O teste §sustained_stream§ mede o custo de atualizar o estado de texto com 8.192 lotes sintéticos.

A meta de 60 a 120 FPS exige medir quadros completos, incluindo apresentação GPU. Para avaliar, registre os percentis 50, 95 e 99 em build otimizado durante streaming, rolagem e execução de comandos. Compare com 16,67 ms a 60 Hz e 8,33 ms a 120 Hz. O orçamento de drenagem dos eventos não garante sozinho essas taxas.
