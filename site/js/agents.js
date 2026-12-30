// Chat dos Agentes: composer, permissões e diff. O roteiro vem de agents-script.js e o código, da janela em workspace.js.
(() => {
  const { $, $$, el, icon, seen, paint, work, L, t } = Koda;
  const { MODES, MODELS, CONTEXT, PROMPTS, SCRIPTS, intent } = Koda.script;
  const root = work.chat;
  const still = Koda.still;
  const OUT = 'cubic-bezier(.23,1,.32,1)';
  const DRAWER = 'cubic-bezier(.32,.72,0,1)';
  const state = { mode: 'agent', model: 'auto', files: [], turn: null, touched: false, last: '' };
  let typing = false;
  const STOP = Symbol('interrompido');

  // Estrutura
  const log = el('div', { class: 'log', tabindex: 0, role: 'region', 'aria-label': L('Conversa', 'Conversation') });
  const live = el('p', { class: 'sr', role: 'status' });
  const input = el('textarea', { rows: 1, 'aria-label': L('Mensagem para o agente', 'Message to the agent') });
  const chips = el('div', { class: 'files' });
  const send = el('button', { type: 'button', class: 'send', 'aria-label': 'Enviar', disabled: true }, icon('up'), el('i'));
  const plus = el('button', { type: 'button', class: 'tool square', 'aria-label': L('Adicionar contexto', 'Add context'), 'aria-haspopup': 'menu' }, icon('plus'));
  const modeButton = el('button', { type: 'button', class: 'tool', 'aria-haspopup': 'menu' }, el('span', {}, ''), icon('down'));
  const modelButton = el('button', { type: 'button', class: 'tool', 'aria-haspopup': 'menu' }, el('span', {}, ''), icon('down'));
  const gate = el('div', { class: 'gate', role: 'group', 'aria-label': L('Permissão', 'Permission') });
  const box = el('div', { class: 'box' }, chips, input, el('div', { class: 'bar' }, plus, modeButton, el('span', { class: 'gap' }), modelButton, send));
  const hello = el('h3', { class: 'hello' }, L('No que vamos trabalhar em demo-app?', 'What should we work on in demo-app?'));
  const ideas = el('div', { class: 'ideas' }, ...[[L('Corrigir um erro', 'Fix an error'), 'fix', 'agent'], [L('Explicar um arquivo', 'Explain a file'), 'explain', 'ask'], [L('Rodar os testes', 'Run the tests'), 'test', 'agent'], [L('Planejar uma alteração', 'Plan a change'), 'plan', 'plan']]
    .map(([label, key, mode]) => el('button', { type: 'button', onclick: () => submit(t(PROMPTS[key]), mode) }, label)));
  const composer = el('div', { class: 'composer' }, hello, el('div', { class: 'stack' }, gate, box), ideas);
  const reset = el('button', { type: 'button', class: 'tool', onclick: restart }, L('Nova sessão', 'New session'));
  const chat = el('div', { class: 'chat' }, el('div', { class: 'chat-top' }, el('span', {}, L('Agentes', 'Agents')), reset), log, composer);
  root.append(chat, live);

  function sync() {
    $('span', modeButton).textContent = t(MODES.find(m => m[0] === state.mode)[1]);
    $('span', modelButton).textContent = t(MODELS.find(m => m[0] === state.model)[1]);
    modeButton.setAttribute('aria-label', `${t(L('Modo', 'Mode'))}: ${$('span', modeButton).textContent}`);
    modelButton.setAttribute('aria-label', `${t(L('Modelo', 'Model'))}: ${$('span', modelButton).textContent}`);
    const busy = Boolean(state.turn);
    root.classList.toggle('busy', busy);
    send.setAttribute('aria-label', t(busy ? L('Parar', 'Stop') : L('Enviar', 'Send')));
    send.disabled = !busy && !input.value.trim();
    input.placeholder = t(busy ? L('Koda está trabalhando…', 'Koda is working…') : L('Pergunte ao Koda. Use @ para adicionar contexto', 'Ask Koda. Use @ to add context'));
    chips.replaceChildren(...state.files.map(name => el('span', { class: 'chip' }, icon('file'), name, el('button', { type: 'button', 'aria-label': `${t(L('Remover', 'Remove'))} ${name}`, onclick: () => { state.files = state.files.filter(f => f !== name); sync(); input.focus(); } }, icon('x')))));
  }
  function grow() { input.style.height = 'auto'; input.style.height = `${Math.min(140, input.scrollHeight)}px`; input.style.overflowY = input.scrollHeight > 140 ? 'auto' : 'hidden'; }

  // Animações curtas, sempre a partir do estado atual
  const enter = (node, y = 10) => { if (!still) node.animate([{ opacity: 0, transform: `translateY(${y}px)` }, { opacity: 1, transform: 'none' }], { duration: 320, easing: OUT }); return node; };
  function put(node) {
    log.append(enter(node));
    log.scrollTo({ top: log.scrollHeight, behavior: still ? 'auto' : 'smooth' });
    return node;
  }
  function morph(change) {
    const before = box.getBoundingClientRect().top;
    change();
    if (still) return;
    box.animate([{ transform: `translateY(${before - box.getBoundingClientRect().top}px)` }, { transform: 'none' }], { duration: 560, easing: DRAWER });
  }

  // Controle do turno: qualquer espera pode ser interrompida
  const wait = (turn, ms) => new Promise((resolve, reject) => {
    if (turn.stopped) return reject(STOP);
    const timer = setTimeout(() => { turn.cancel = null; resolve(); }, still ? 0 : ms);
    turn.cancel = () => { clearTimeout(timer); reject(STOP); };
  });
  const rich = text => text.split(/(`[^`]+`|\*\*[^*]+\*\*)/).filter(Boolean).map(part => (part[0] === '`' ? el('code', {}, part.slice(1, -1)) : part.startsWith('**') ? el('strong', {}, part.slice(2, -2)) : part));

  function closeGate() {
    if (!gate.classList.contains('open')) return;
    const held = gate.contains(document.activeElement);
    gate.classList.remove('open');
    gate.inert = true;
    if (held) input.focus({ preventScroll: true });
  }

  function actor(turn) {
    let proposal;
    const again = mode => submit(state.last, mode);
    return {
      get fixed() { return work.bug() < 0; },
      get line() { return work.bug() + 1; },
      get mine() { return work.canUndo(); },
      get mode() { return state.mode; },
      send: submit,
      again,
      undo,
      look: () => work.look(),
      rest: () => work.look(false),
      note: text => put(el('p', { class: 'small' }, text)),
      refused: () => put(el('p', { class: 'small' }, L('Pedido recusado. Nada foi aberto nem alterado.', 'Request denied. Nothing was opened or changed.'))),
      offer(options) {
        put(el('div', { class: 'offer' }, ...options.map(([label, act]) => el('button', { type: 'button', onclick: act }, label))));
      },
      async step(name, label, code) {
        const row = put(el('p', { class: 'step doing' }, icon(name), el('span', {}, label), code ? el('code', {}, code) : null));
        await wait(turn, 650);
        row.classList.remove('doing');
      },
      async say(value) {
        const text = t(value);
        const target = put(el('div', { class: 'say' }));
        for (const block of text.split('\n')) {
          const line = el('p');
          target.append(line);
          for (const part of rich(block)) {
            const words = typeof part === 'string' ? part.split(/(?<=\s)/) : [part];
            for (const word of words) {
              line.append(typeof word === 'string' ? el('span', { class: 'w' }, word) : (word.classList.add('w'), word));
              log.scrollTop = log.scrollHeight;
              await wait(turn, 34);
            }
          }
        }
        live.textContent = text.replace(/[`*]/g, '');
      },
      ask(question, detail, yes, no = L('Negar', 'Deny')) {
        return new Promise((resolve, reject) => {
          const answer = value => { turn.cancel = null; closeGate(); resolve(value); };
          gate.inert = false;
          gate.replaceChildren(el('div', {}, el('strong', {}, question), el('span', {}, detail)),
            el('button', { type: 'button', class: 'no', onclick: () => answer(false) }, no),
            el('button', { type: 'button', class: 'yes', onclick: () => answer(true) }, yes));
          gate.classList.add('open');
          live.textContent = `${t(question)} ${t(detail)}`;
          turn.cancel = () => { closeGate(); reject(STOP); };
        });
      },
      diff() {
        proposal = work.change();
        if (!proposal) return false;
        const { lines, at, next } = proposal;
        const cut = Math.min(...[lines[at], next].map(line => line.match(/^ */)[0].length));
        const row = (kind, text) => el('div', { class: `d ${kind}` }, el('b', { 'aria-hidden': 'true' }, kind === 'add' ? '+' : '−'), paint(text.slice(cut), el('code')));
        put(el('figure', { class: 'diff' }, el('figcaption', {}, 'src/config.rs', el('span', {}, '+1 −1')), row('del', lines[at]), row('add', next)));
        return true;
      },
      // Em tela larga, o comando roda no terminal da janela. No celular, aparece no chat.
      async terminal(command) {
        const output = work.output(command);
        const body = work.wide() ? work.shell(command) : put(el('div', { class: 'term' }, el('pre', {}, `$ ${command}\n`))).firstChild;
        for (const text of output) {
          await wait(turn, 280);
          work.print(body, text);
          log.scrollTop = log.scrollHeight;
        }
        await wait(turn, 300);
        return output;
      },
      apply: () => land(turn, proposal),
    };
  }

  // A linha aprovada sai do diff e pousa no arquivo aberto.
  async function land(turn, proposal) {
    const source = $$('.d.add code', log).at(-1);
    const target = work.look();
    if (!target) return false;
    if (still || !source || !work.wide()) return work.fix(proposal);
    const a = source.getBoundingClientRect();
    const b = target.getBoundingClientRect();
    const home = work.root.getBoundingClientRect();
    const flying = el('div', { class: 'flying', 'aria-hidden': 'true' }, source.cloneNode(true));
    flying.style.left = `${a.left - home.left}px`;
    flying.style.top = `${a.top - home.top}px`;
    work.root.append(flying);
    const dx = b.left - a.left + work.inset();
    const dy = b.top - a.top;
    const flight = flying.animate([
      { transform: 'none' },
      { transform: `translate(${dx * .5}px,${dy * .5 - 46}px) scale(1.08)`, offset: .5 },
      { transform: `translate(${dx}px,${dy}px)` },
    ], { duration: 680, easing: 'cubic-bezier(.65,0,.2,1)' });
    turn.cancel = () => flight.cancel();
    await flight.finished.catch(() => {});
    turn.cancel = null;
    flying.remove();
    if (turn.stopped) throw STOP;
    return work.fix(proposal);
  }

  function undo() {
    if (state.turn || !work.unfix()) return;
    put(el('p', { class: 'small' }, L('Desfeito. O arquivo voltou ao que era.', 'Undone. The file is back to what it was.')));
  }

  async function submit(text, mode) {
    text = (t(text) ?? input.value).trim();
    if (!text || state.turn) return;
    state.touched = true;
    typing = false;
    closeMenu();
    if (mode) state.mode = mode;
    state.last = text;
    const files = state.files;
    const turn = { stopped: false, cancel: null };
    state.turn = turn;
    input.value = '';
    state.files = [];
    $$('.offer button', log).forEach(button => { button.disabled = true; });
    if (!root.classList.contains('open')) morph(() => root.classList.add('open'));
    sync();
    grow();
    put(el('div', { class: 'you' }, files.length ? el('span', { class: 'with' }, files.join(', ')) : null, text));
    const stage = actor(turn);
    try {
      const model = MODELS.find(m => m[0] === state.model);
      const cloud = model[2] === 'cloud';
      const carry = files.length ? `${t(L('Vão junto', 'Attached'))}: ${files.join(', ')}.` : t(L('Vai só a sua mensagem.', 'Only your message goes.'));
      const review = cloud ? [L('Enviar para OpenRouter (qwen3-coder)?', 'Send to OpenRouter (qwen3-coder)?'), `${carry} ${t(L('O texto sai do seu computador.', 'The text leaves your computer.'))}`] : files.length ? [L('Usar estes anexos?', 'Use these attachments?'), `${carry} ${t(L('O modelo é local.', 'The model is local.'))}`] : null;
      if (review && !await stage.ask(...review, L('Enviar', 'Send'), L('Cancelar', 'Cancel'))) stage.note(L('Envio cancelado. Nada saiu daqui.', 'Canceled. Nothing left this computer.'));
      else await SCRIPTS[intent(text)](stage);
    } catch (reason) {
      if (reason !== STOP) throw reason;
      $$('.doing', log).forEach(row => row.classList.remove('doing'));
      work.look(false);
      put(el('p', { class: 'small' }, L('Interrompido', 'Stopped')));
    } finally {
      if (state.turn === turn) state.turn = null;
      sync();
    }
  }
  function stop() {
    if (!state.turn) return;
    state.turn.stopped = true;
    state.turn.cancel?.();
  }
  function restart() {
    stop();
    typing = false;
    state.touched = true;
    setTimeout(() => {
      Object.assign(state, { files: [], last: '' });
      input.value = '';
      log.replaceChildren();
      morph(() => root.classList.remove('open'));
      sync();
      input.focus({ preventScroll: true });
    });
  }

  // Menus: modo, modelo e contexto
  let menu = null;
  function closeMenu(focus) {
    if (!menu) return;
    const { node, from } = menu;
    menu = null;
    from.removeAttribute('aria-expanded');
    node.classList.remove('open');
    node.inert = true;
    setTimeout(() => node.remove(), 160);
    if (focus) (from === plus ? input : from).focus({ preventScroll: true });
  }
  function openMenu(from, items, side) {
    if (menu?.from === from) return closeMenu(true);
    closeMenu();
    const node = el('div', { class: `menu ${side}`, role: 'menu' });
    items.forEach(([label, detail, on, pick, group]) => {
      if (group) node.append(el('p', { class: 'menu-group' }, group));
      node.append(el('button', { type: 'button', role: 'menuitemradio', 'aria-checked': String(Boolean(on)), onclick: () => { pick(); sync(); closeMenu(true); } }, el('span', {}, label, detail ? el('small', {}, detail) : null), on ? icon('check') : null));
    });
    node.addEventListener('keydown', event => {
      const all = $$('button', node);
      const at = all.indexOf(document.activeElement);
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault();
        all[(at + (event.key === 'ArrowDown' ? 1 : -1) + all.length) % all.length].focus();
      } else if (event.key === 'Tab') closeMenu();
    });
    box.append(node);
    node.offsetWidth;
    node.classList.add('open');
    from.setAttribute('aria-expanded', 'true');
    menu = { node, from };
    ($('[aria-checked=true]', node) || $('button', node)).focus({ preventScroll: true });
  }
  const touch = () => { state.touched = true; if (typing) { typing = false; input.value = ''; grow(); sync(); } };
  modeButton.onclick = () => { touch(); openMenu(modeButton, MODES.map(([id, name, detail]) => [name, detail, state.mode === id, () => { state.mode = id; }]), 'left'); };
  modelButton.onclick = () => {
    touch();
    const first = {};
    openMenu(modelButton, MODELS.map(([id, name, where, detail]) => {
      const group = first[where] ? null : (first[where] = where === 'local' ? 'Local' : L('Nuvem', 'Cloud'));
      return [name, detail, state.model === id, () => { state.model = id; }, group];
    }), 'right');
  };
  const context = () => openMenu(plus, CONTEXT.filter(name => !state.files.includes(name)).map(name => [name, '', false, () => {
    state.files = [...state.files, name].slice(0, 4);
    input.value = input.value.replace(/@$/, '');
  }]), 'left');
  plus.onclick = () => { touch(); context(); };

  input.addEventListener('input', () => { grow(); sync(); if (input.value.endsWith('@')) context(); });
  input.addEventListener('pointerdown', touch);
  input.addEventListener('keydown', event => {
    if (typing) touch();
    if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) { event.preventDefault(); submit(); }
  });
  send.onclick = () => (state.turn ? stop() : submit());
  root.addEventListener('keydown', event => {
    if (event.key !== 'Escape') return;
    if (menu) closeMenu(true); else stop();
  });
  document.addEventListener('pointerdown', event => { if (menu && !menu.node.contains(event.target) && !menu.from.contains(event.target)) closeMenu(); });

  // Na primeira visita, a demonstração começa sozinha e espera na primeira permissão.
  async function autoplay() {
    if (state.touched || still) return;
    typing = true;
    for (const char of t(PROMPTS.fix)) {
      if (!typing) return;
      input.value += char;
      grow();
      sync();
      await new Promise(resolve => setTimeout(resolve, 26));
    }
    await new Promise(resolve => setTimeout(resolve, 420));
    if (typing) submit();
  }
  const watch = seen(box, on => { if (on) { watch.disconnect(); setTimeout(autoplay, 500); } }, { threshold: 1, rootMargin: '0px 0px -4% 0px' });

  gate.inert = true;
  work.ask = (key, mode) => { stop(); setTimeout(() => submit(t(PROMPTS[key]), mode)); };
  Koda.onLang(sync);
  work.onTouch(() => { state.touched = true; if (typing) touch(); });
  sync();
  new ResizeObserver(() => { if (box.offsetWidth !== grow.at) { grow.at = box.offsetWidth; grow(); } }).observe(box);
})();
