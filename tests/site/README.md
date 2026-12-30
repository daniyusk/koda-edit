# Testes do site

Na raiz do repositório, execute `python -m http.server 4173 --bind 127.0.0.1 --directory site` para visualizar a página. Confira `http://127.0.0.1:4173/?lang=pt` e `http://127.0.0.1:4173/?lang=en`. O editor de demonstração, o agente e o terminal funcionam localmente. As respostas do agente e do terminal são simuladas.

## Testes automáticos

Com Node.js e Python 3 no PATH, execute os comandos na pasta `tests/site`.

```sh
npm ci
npx playwright install --only-shell chromium firefox webkit
npm test
```

O Playwright inicia um servidor local se necessário. A suíte cobre Firefox desktop, Chromium com perfil Pixel 7 e WebKit com perfil iPhone 13. Para rodar apenas um projeto, use `npm test -- --project=webkit`.

A CI também abre o Safari nativo no macOS. Para reproduzir em um Mac, ative a automação remota no Safari, instale `selenium==4.38.0` em um ambiente virtual e rode `python safari.py`. O teste inicia seu próprio servidor na interface de loopback.

## Aparelho físico

Os perfis móveis não validam o teclado virtual nem o comportamento das barras de um aparelho real. Em um Android conectado por USB com depuração autorizada, use `adb reverse tcp:4173 tcp:4173` e abra `http://127.0.0.1:4173`. Ao terminar, remova o redirecionamento com `adb reverse --remove tcp:4173`.

- Role até “Você para, ele para.”. Confira o título abaixo do menu e o editor sem sobreposição nas duas orientações.
- Abra o globo, troque o idioma e recarregue a página. Verifique o menu de seções.
- Toque no código, digite com acentos, apague e feche o teclado. Teste o arraste da barra lateral e do divisor entre janela e terminal.
- Role até a revisão de envio. Confira que a pergunta fica no computador até tocar em Enviar.

## Publicação

O diretório estático é `site/`. Antes de publicar, confirme que `docs/AGENTS-IA.md` e o suporte aos Agentes já chegaram à `main`. O workflow de testes não publica o site.
