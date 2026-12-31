# Edição, navegação, Git e execução no Koda desktop

## Editar linhas

| Atalho | O que faz |
| --- | --- |
| Ctrl+/ | Comenta ou descomenta as linhas selecionadas |
| Tab / Shift+Tab | Com várias linhas selecionadas, aumenta ou diminui o recuo |
| Ctrl+] / Ctrl+[ | Aumenta ou diminui o recuo da linha atual |
| Alt+↑ / Alt+↓ | Move as linhas para cima ou para baixo |
| Shift+Alt+↑ / Shift+Alt+↓ | Duplica as linhas |
| Ctrl+Shift+K | Apaga as linhas |
| Ctrl+Enter / Ctrl+Shift+Enter | Abre uma linha abaixo ou acima, sem quebrar a atual |
| Ctrl+D | Seleciona a palavra e, a cada toque, a próxima ocorrência |
| Ctrl+L | Seleciona a linha e cresce uma linha por toque |
| Alt+Shift+arrastar | Seleção em coluna, um cursor por linha |

O marcador de comentário vem do pacote de linguagem (`comment_token` ou
`block_comment` em `config.toml` da extensão). Linguagens sem pacote usam uma
tabela interna: `//` em Rust, C, JS e TS, `#` em Python, TOML e shell, e
`<!-- -->` em Markdown e HTML.

Enter mantém o recuo da linha e entra um nível depois de `{`, `[` e `(`
(e de `:` em Python e YAML). Entre `{}`, o fechamento desce para a própria
linha. O recuo usa tabulação quando as linhas próximas usam; senão, usa
`tab_size` espaços.

Parênteses, colchetes, chaves e aspas fecham sozinhos. Com texto selecionado,
o par envolve a seleção. Digitar o fechamento que já está à direita só avança
o cursor, e Backspace dentro de um par vazio apaga os dois. Para desligar:

```toml
[editor]
auto_close_pairs = false
```

Os comandos leem no máximo 512 bytes do começo de cada linha. Mover ou
duplicar recusa blocos acima de 1 MiB, e Ctrl+D procura até 16 MiB por toque,
para que arquivos enormes não travem a digitação.

## Navegar no código

Use **Ctrl+P** para localizar arquivos e **Ctrl+Shift+O** para filtrar a
estrutura do arquivo ativo. Selecione com as setas e confirme com Enter.
A barra acima do código mostra o caminho e a última declaração identificada
antes do cursor. Clique no caminho para buscar arquivos, na declaração para
buscar símbolos ou no minimapa para saltar até uma linha.

O índice local reconhece declarações por palavras-chave e títulos Markdown.
Ele pode incluir declarações em comentários e não resolve escopos aninhados.
Para preservar a edição de arquivos grandes, o índice respeita os limites de
sintaxe, com teto de 4 MiB, linhas de 32 KiB, 2.048 símbolos e 512 amostras.
O minimapa é ocultado quando o painel tem até 480 pixels de largura.

Em `config.toml`, estas opções podem ser alteradas separadamente.

```toml
[editor]
breadcrumbs = true
outline = true
minimap = true
```

## Revisar alterações

Em uma pasta confiável, abra um arquivo no controle de versão para comparar
as duas versões na mesma aba. Os números à esquerda correspondem às linhas
antes e depois da mudança. Use **Alt+F5** e **Alt+Shift+F5** para percorrer
os trechos. Cada barra oferece as ações válidas naquela comparação.

- Preparar e retirar um trecho alteram o índice do Git. Revise os arquivos
  preparados antes de fazer o commit.
- Reverter um trecho de trabalho edita o arquivo aberto e permite **Ctrl+Z**.
  Se o conteúdo esperado mudou, atualize a comparação antes de tentar de novo.
- No histórico, abrir um trecho leva ao caminho correspondente na árvore atual.
  O conteúdo histórico permanece somente leitura.

## Executar e testar

Salve o arquivo e abra uma pasta de confiança. Os comandos estão no menu
**Terminal** e na paleta **Ctrl+Shift+P**. Os programas precisam estar no PATH.

| Arquivo | Ctrl+F5 | Testes | F5 |
| --- | --- | --- | --- |
| Python | Python 3 | unittest do arquivo | Depurar ou continuar |
| JavaScript, MJS e CJS | Node.js | node --test | Indisponível |
| Rust | cargo run --offline | cargo test --offline | Indisponível |

Para Rust, o Cargo roda na raiz da pasta. Para Python, clique no resultado de
um teste ou em uma linha da pilha no painel **Saída** para ir ao código.
O depurador acompanha o arquivo Python lançado. **F9** alterna o ponto de
parada da linha atual. **F10** avança, **F11** entra na função e
**Shift+F11** sai dela. **Shift+F5** interrompe a execução.
Sem pontos de parada, o depurador pausa na primeira linha executável.
A saída é limitada a 1.024 linhas por etapa. O console exibe a saída do
processo e as variáveis locais na pausa.

Para passar argumentos ao programa, crie `.koda/launch.json` com uma chave
por extensão. Os argumentos são itens separados, sem interpretação de shell.
Exemplo para um programa que recebe um arquivo de entrada e um nome.

```json
{
  "py": { "args": ["entrada.txt", "Ana Paula"] },
  "js": { "args": ["entrada.txt"] },
  "rs": { "args": ["entrada.txt"] }
}
```

Uma mudança em `.koda/` requer nova aprovação da pasta.

## Gerenciar extensões locais

Abra **Ctrl+Shift+X**. Combine texto com `@builtin`, `@workspace`,
`@installed`, `@enabled`, `@disabled` ou `@error`. Por exemplo,
`@builtin rust` mostra os pacotes integrados correspondentes.
O filtro de erros inclui ferramentas ausentes.

Escolha a pasta que contém `plugin.toml` para instalar. Para atualizar,
instale a nova pasta com o mesmo identificador. A chave opcional
`min_koda_version` em `[plugin]` usa três números, como `"0.1.0"`.
Uma versão incompatível é recusada antes da substituição.

Selecione um pacote do usuário e use a paleta para ativar, desativar ou
desinstalar. A atualização preserva o estado desativado. Pacotes desativados
ficam em `.disabled` e os removidos em `.removed` sob a pasta de extensões
do usuário. A busca consulta o catálogo local.
