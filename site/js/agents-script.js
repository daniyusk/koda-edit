// Roteiro da demonstração: textos, intenções e respostas prontas. Nada aqui chama um modelo.
(() => {
  const { L } = Koda;
  const plain = text => text.toLowerCase().normalize('NFD').replace(/[\u0300-\u036f]/g, '');
  const INTENTS = [
    ['plan', /planej|plano|etapas|passos|\bplan\b|\bsteps?\b/],
    ['test', /\btest|rod(e|ar)\b|cargo|execut|\brun\b/],
    ['fix', /corrig|consert|arrum|resolv|\berro\b|unwrap|panic|quebr|edit|mud(e|ar)|\bfix|\berror|\bcrash|\bchange/],
    ['explain', /expli|o que|entend|como funciona|pra que|para que|resum|expla|what|how|why|summar/],
  ];
  const intent = text => (INTENTS.find(([, rule]) => rule.test(plain(text))) || ['unknown'])[0];

  const MODES = [
    ['ask', L('Perguntar', 'Ask'), L('Só responde. Não abre nem muda arquivos.', 'Only answers. Never opens or changes files.')],
    ['edit', L('Editar', 'Edit'), L('Lê, busca e propõe mudanças.', 'Reads, searches and proposes changes.')],
    ['agent', L('Agente', 'Agent'), L('Também roda comandos que você autorizar.', 'Also runs the commands you allow.')],
    ['plan', L('Planejar', 'Plan'), L('Monta um plano, sem usar ferramentas.', 'Writes a plan, without using tools.')],
  ];
  const MODELS = [
    ['auto', L('Automático', 'Auto'), 'local', L('Escolhe um modelo local pelo modo', 'Picks a local model for the mode')],
    ['agent', 'qwen3:4b', 'local', L('Ollama, no seu computador', 'Ollama, on your computer')],
    ['coder', 'qwen2.5-coder:7b', 'local', L('Ollama, no seu computador', 'Ollama, on your computer')],
    ['router', 'qwen3-coder', 'cloud', L('OpenRouter, com a sua chave', 'OpenRouter, with your key')],
  ];
  const CONTEXT = ['src/config.rs', 'src/main.rs', 'Cargo.toml', 'git', 'terminal'];
  const PROMPTS = {
    fix: L('Corrija o erro quando o arquivo de configuração não existe', 'Fix the crash when the config file is missing'),
    explain: L('Explique o que src/config.rs faz', 'Explain what src/config.rs does'),
    test: L('Rode os testes', 'Run the tests'),
    plan: L('Planeje como recarregar a configuração sem reiniciar', 'Plan how to reload the config without restarting'),
  };
  const ALLOW = L('Permitir', 'Allow');
  const READ = [L('Ler src/config.rs?', 'Read src/config.rs?'), L('O agente quer abrir um arquivo do projeto.', 'The agent wants to open a project file.'), ALLOW];
  const DONE = L('Leu', 'Read');
  const PLANNING = L('Planejando', 'Planning');
  const RUN_TESTS = L('Rodar os testes', 'Run the tests');

  // Cada roteiro recebe o palco (agents.js) e conta a história com ele.
  const SCRIPTS = {
    async fix(s) {
      if (s.fixed) {
        await s.say(L('Não há mais `unwrap()` em `src/config.rs`. Se o arquivo não existir, `load` devolve o erro em vez de parar o programa.', 'There is no `unwrap()` left in `src/config.rs`. If the file is missing, `load` returns the error instead of stopping the program.'));
        return s.mine ? s.offer([[RUN_TESTS, () => s.send(PROMPTS.test, 'agent')], [L('Desfazer', 'Undo'), () => s.undo()]]) : undefined;
      }
      if (s.mode === 'ask') {
        await s.say(L('Achei o motivo: `load` chama `unwrap()`, então o programa para quando o arquivo não existe. No modo **Perguntar** eu só respondo.', 'Found it: `load` calls `unwrap()`, so the program stops when the file is missing. In **Ask** mode I only answer.'));
        return s.offer([[L('Mudar para Agente e corrigir', 'Switch to Agent and fix it'), () => s.again('agent')]]);
      }
      if (s.mode === 'plan') return SCRIPTS.planFix(s);
      await s.step('list', PLANNING);
      if (!await s.ask(...READ)) return s.refused();
      await s.step('file', DONE, 'src/config.rs');
      s.look();
      await s.say(L(`O problema está na linha ${s.line}. O \`unwrap()\` derruba o programa quando o arquivo não existe. \`load\` já promete um \`io::Result\`, então basta **devolver o erro** para quem chamou.`, `The problem is on line ${s.line}. \`unwrap()\` stops the program when the file is missing. \`load\` already promises an \`io::Result\`, so it can just **return the error** to the caller.`));
      const changed = () => {
        s.rest();
        return s.say(L('O arquivo mudou. Peça uma nova revisão.', 'The file changed. Ask for a new review.'));
      };
      if (!s.diff()) return changed();
      if (!await s.ask(L('Gravar em src/config.rs?', 'Write to src/config.rs?'), L('1 linha entra, 1 linha sai.', '1 line in, 1 line out.'), L('Aplicar', 'Apply'), L('Descartar', 'Discard'))) {
        s.rest();
        return s.say(L('Certo, nada foi gravado. O arquivo continua como estava.', 'Okay, nothing was written. The file is as it was.'));
      }
      if (!await s.apply()) return changed();
      await s.say(L('Pronto. Quem chama `load` agora recebe o erro e decide o que fazer.', 'Done. Callers of `load` now get the error and decide what to do.'));
      return s.offer([[RUN_TESTS, () => s.send(PROMPTS.test, 'agent')], [L('Desfazer', 'Undo'), () => s.undo()]]);
    },
    async planFix(s) {
      await s.step('list', PLANNING);
      await s.say(L('1. Trocar `unwrap()` por um retorno de erro em `load`.\n2. Conferir se `open` repassa esse erro.\n3. Criar um teste com um arquivo que não existe.', '1. Replace `unwrap()` with an error return in `load`.\n2. Check that `open` passes the error on.\n3. Add a test with a missing file.'));
      return s.offer([[L('Executar com o Agente', 'Run it with the Agent'), () => s.again('agent')]]);
    },
    async explain(s) {
      await s.step('list', L('Preparando contexto', 'Preparing context'));
      if (s.mode === 'agent' || s.mode === 'edit') {
        if (!await s.ask(...READ)) return s.refused();
        await s.step('file', DONE, 'src/config.rs');
      }
      const more = s.fixed ? ['', ''] : ['\n\nUm ponto de atenção: `load` usa `unwrap()` e **para o programa** se o arquivo não existir.', '\n\nOne thing to watch: `load` uses `unwrap()` and **stops the program** if the file is missing.'];
      await s.say(L(`Este arquivo carrega as preferências do programa. \`open\` lê o texto com \`load\` e o transforma em \`Config\`, com o tema e a largura do tab.${more[0]}`, `This file loads the program's preferences. \`open\` reads the text with \`load\` and turns it into a \`Config\`, with the theme and the tab width.${more[1]}`));
      if (!s.fixed) return s.offer([[L('Corrigir isso', 'Fix that'), () => s.send(PROMPTS.fix, 'agent')]]);
    },
    async test(s) {
      if (s.mode !== 'agent') {
        await s.say(L('Só o modo **Agente** roda comandos, e cada um pede a sua autorização.', 'Only **Agent** mode runs commands, and each one asks for your permission.'));
        return s.offer([[L('Mudar para Agente e rodar', 'Switch to Agent and run'), () => s.again('agent')]]);
      }
      if (!await s.ask(L('Executar cargo test?', 'Run cargo test?'), L('O comando roda no seu projeto.', 'The command runs in your project.'), ALLOW)) return s.refused();
      await s.step('term', L('Executando', 'Running'), 'cargo test');
      await s.terminal('cargo test');
      if (s.fixed) return s.say(L('Os 3 testes passaram, incluindo o do arquivo que não existe.', 'All 3 tests passed, including the one with the missing file.'));
      await s.say(L(`Um teste falhou: \`missing_file\`. É o \`unwrap()\` da linha ${s.line}.`, `One test failed: \`missing_file\`. It is the \`unwrap()\` on line ${s.line}.`));
      return s.offer([[L('Corrigir', 'Fix it'), () => s.send(PROMPTS.fix, 'agent')]]);
    },
    async plan(s) {
      await s.step('list', PLANNING);
      await s.say(L('1. Vigiar a pasta do arquivo de configuração.\n2. Ler e validar a nova versão fora da tela principal.\n3. Trocar a configuração só se ela for válida.\n4. Manter a anterior e avisar quando houver erro.', '1. Watch the folder that holds the config file.\n2. Read and check the new version in the background.\n3. Swap the config only if it is valid.\n4. Keep the old one and say so when there is an error.'));
      return s.note(L('No modo Planejar, nenhum arquivo é aberto ou alterado.', 'In Plan mode, no file is opened or changed.'));
    },
    async unknown(s) {
      await s.say(L('Esta demonstração só tem respostas prontas, então não vou inventar uma. No app, um modelo de verdade responde. Aqui, experimente:', 'This demo only has ready-made answers, so I will not make one up. In the app, a real model replies. Here, try:'));
      return s.offer([[L('Corrigir um erro', 'Fix an error'), () => s.send(PROMPTS.fix, 'agent')], [L('Explicar o arquivo', 'Explain the file'), () => s.send(PROMPTS.explain, 'ask')], [RUN_TESTS, () => s.send(PROMPTS.test, 'agent')]]);
    },
  };

  Koda.script = { MODES, MODELS, CONTEXT, PROMPTS, SCRIPTS, intent };
})();
