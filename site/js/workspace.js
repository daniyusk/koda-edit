// A janela do Koda na página: explorador, abas, editor, terminal e ir para arquivo.
(() => {
  const { $, $$, el, icon, seen, run, clamp, still, L, t, buffer: B } = Koda;
  const root = $('#koda');
  const docs = new Map(B.FILES.map(([name, text]) => [name, B.create(name, t(text))]));
  const short = name => name.split('/').at(-1);
  let tabs = ['src/config.rs', 'src/main.rs'];
  let active = tabs[0];
  let folded = false;
  const touched = new Set();
  const touch = () => { for (const call of touched) call(); touched.clear(); tour.stop?.(); };

  // Estrutura
  const rail = el('div', { class: 'ws-rail', role: 'toolbar', 'aria-label': L('Painéis', 'Panels'), 'aria-orientation': 'vertical' });
  const tree = el('div', { class: 'ws-tree' });
  const side = el('div', { class: 'ws-side' }, el('div', { class: 'ws-title' }, L('Explorador', 'Explorer')), tree);
  const strip = el('div', { class: 'ws-tabs', role: 'tablist', 'aria-label': L('Arquivos abertos', 'Open files') });
  const hostNode = el('div', { class: 'ws-code' });
  const output = el('div', { class: 'ws-out', tabindex: 0, role: 'log', 'aria-label': L('Saída do terminal', 'Terminal output') });
  const command = el('input', { type: 'text', 'aria-label': L('Comando do terminal', 'Terminal command'), spellcheck: 'false', autocapitalize: 'off', autocomplete: 'off', placeholder: 'cargo test' });
  const term = el('div', { class: 'ws-term' }, el('div', { class: 'ws-term-top' }, el('span', {}, 'Terminal'), el('small', {}, L('simulado nesta página', 'simulated on this page')), el('button', { type: 'button', 'aria-label': L('Fechar terminal', 'Close terminal'), onclick: () => panel('term', false) }, icon('x'))), output, el('form', { onsubmit: event => { event.preventDefault(); const text = command.value.trim(); command.value = ''; if (text) execute(text); } }, el('span', { 'aria-hidden': 'true' }, '$'), command));
  const chat = el('div', { class: 'ws-chat' });
  const spot = el('span', {}, 'Ln 1, Col 1');
  const kind = el('span', {}, 'Rust');
  const count = el('span', { class: 'ws-count' });
  const foot = el('div', { class: 'ws-foot' }, el('span', {}, 'main'), count, el('span', { class: 'gap' }), spot, kind, el('span', {}, 'UTF-8'));
  const views = el('div', { class: 'ws-views seg', role: 'group', 'aria-label': L('Parte da janela', 'Window view') }, el('i', { 'aria-hidden': 'true' }), ...[['code', L('Código', 'Code')], ['chat', L('Agentes', 'Agents')]].map(([id, name]) => el('button', { type: 'button', 'aria-pressed': String(id === 'chat'), onclick: () => show(id) }, name)));
  root.append(views, rail, side, el('div', { class: 'ws-main' }, strip, hostNode, term), chat, foot);
  root.dataset.view = 'chat';

  const editor = Koda.editor(hostNode, {
    touch,
    change(doc, at) {
      spot.textContent = `Ln ${at.line + 1}, Col ${at.col + 1}`;
      kind.textContent = doc.name.endsWith('.rs') ? 'Rust' : doc.name.endsWith('.toml') ? 'TOML' : 'Markdown';
      count.textContent = doc.cursors.length > 1 ? `${doc.cursors.length} ${t(L('cursores', 'cursors'))}` : '';
      paintState();
    },
  });

  // Abas e árvore
  function paintState() {
    for (const node of $$('[data-file]', root)) {
      const doc = docs.get(node.dataset.file);
      node.classList.toggle('dirty', doc.text !== doc.saved);
      node.classList.toggle('changed', doc.text !== doc.base);
    }
  }
  function drawTabs() {
    strip.replaceChildren(...tabs.map(name => el('div', { class: `ws-tab${name === active ? ' on' : ''}`, 'data-file': name },
      el('button', { type: 'button', role: 'tab', 'aria-selected': String(name === active), onclick: () => { touch(); open(name); editor.focus(); } }, icon('file'), short(name)),
      tabs.length > 1 ? el('button', { type: 'button', class: 'ws-close', 'aria-label': `${t(L('Fechar', 'Close'))} ${short(name)}`, onclick: () => { touch(); close(name); } }, icon('x')) : null)));
    const row = (name, deep) => el('button', { type: 'button', class: `${deep ? 'deep' : ''}${name === active ? ' on' : ''}`, 'data-file': name, onclick: () => { touch(); open(name); editor.focus(); } }, icon('file'), el('span', {}, short(name)), el('b', { 'aria-label': L('modificado', 'modified') }, 'M'));
    tree.replaceChildren(el('button', { type: 'button', class: `folder${folded ? ' shut' : ''}`, 'aria-expanded': String(!folded), onclick: () => { folded = !folded; drawTabs(); $('.folder', tree).focus(); } }, icon('down'), el('span', {}, 'src')),
      ...(folded ? [] : [row('src/config.rs', true), row('src/main.rs', true)]), row('Cargo.toml'), row('README.md'));
    paintState();
  }
  function open(name) {
    if (!tabs.includes(name)) tabs = [...tabs, name];
    active = name;
    drawTabs();
    editor.open(docs.get(name));
  }
  Koda.onLang(() => {
    // Só traduzir o arquivo de exemplo enquanto não houver histórico de edição.
    for (const [name, source] of B.FILES) {
      const doc = docs.get(name);
      if (doc.base === t(source) || doc.past.length || doc.next.length) continue;
      doc.text = doc.saved = doc.base = t(source);
      doc.cursors = [{ a: 0, h: 0 }];
    }
    drawTabs();
    editor.draw();
  });
  function close(name) {
    const at = tabs.indexOf(name);
    tabs = tabs.filter(tab => tab !== name);
    if (name === active) open(tabs[Math.min(at, tabs.length - 1)]); else drawTabs();
    editor.focus();
  }
  function save() { const doc = docs.get(active); doc.saved = doc.text; paintState(); }

  // Painéis
  const panels = { side: true, term: false, chat: true };
  const buttons = {};
  function panel(name, on = !panels[name]) {
    panels[name] = on;
    root.classList.toggle(`no-${name}`, !on);
    buttons[name].setAttribute('aria-pressed', String(on));
    if (name !== 'side') (name === 'term' ? term : chat).inert = !on;
    if (name === 'term' && on && !output.childNodes.length) output.append(el('p', { class: 'dim' }, L('Experimente cargo test, cargo check, git status ou ls.', 'Try cargo test, cargo check, git status or ls.')));
  }
  const tool = (name, label, glyph, act) => {
    const button = el('button', { type: 'button', 'aria-label': label, title: label, onclick: () => { touch(); act(); } }, icon(glyph));
    if (name in panels) buttons[name] = button;
    rail.append(button);
  };
  tool('side', L('Explorador', 'Explorer'), 'tree', () => panel('side'));
  tool('find', L('Ir para arquivo (Ctrl+P)', 'Go to File (Ctrl+P)'), 'find', () => palette());
  tool('term', 'Terminal', 'term', () => { panel('term'); if (panels.term) command.focus({ preventScroll: true }); });
  tool('chat', L('Agentes', 'Agents'), 'k', () => panel('chat'));
  $('.i:last-child', buttons.chat).setAttribute('viewBox', '0 0 64 64');
  function show(id) {
    root.dataset.view = id;
    $$('button', views).forEach((button, i) => button.setAttribute('aria-pressed', String(['code', 'chat'][i] === id)));
  }

  // Terminal simulado: o resultado depende do código que está na janela.
  const bug = () => docs.get('src/config.rs').text.split('\n').findIndex(line => line.includes('.unwrap()'));
  function result(text) {
    const changed = [...docs.values()].filter(doc => doc.saved !== doc.base).map(doc => ` M ${doc.name}`);
    if (/^cargo test$/.test(text)) return bug() < 0
      ? ['running 3 tests', 'test default_theme ... ok', 'test tab_width ... ok', 'test missing_file ... ok', 'test result: ok. 3 passed; 0 failed']
      : ['running 3 tests', 'test default_theme ... ok', 'test tab_width ... ok', 'test missing_file ... FAILED', 'test result: FAILED. 2 passed; 1 failed'];
    if (/^cargo check$/.test(text)) return ['    Checking demo-app v0.1.0', '    Finished `dev` profile'];
    if (/^git status( --short)?$/.test(text)) return changed.length ? changed : [t(L('Nada mudou desde o último commit.', 'Nothing changed since the last commit.'))];
    if (text === 'ls') return ['Cargo.toml  README.md  src'];
    return [t(L('Esta página só simula cargo test, cargo check, git status e ls.', 'This page only simulates cargo test, cargo check, git status and ls.'))];
  }
  function print(body, text) {
    body.append(el('span', { class: /FAILED/.test(text) ? 'bad' : / ok|Finished/.test(text) ? 'good' : '' }, `${text}\n`));
    output.scrollTop = output.scrollHeight;
  }
  function shell(text) {
    panel('term', true);
    const body = el('pre', {}, `$ ${text}\n`);
    output.append(body);
    output.scrollTop = output.scrollHeight;
    return body;
  }
  async function execute(text) {
    if (text === 'clear') return output.replaceChildren();
    const body = shell(text);
    for (const line of result(text)) {
      print(body, line);
      if (!still) await new Promise(resolve => setTimeout(resolve, 110));
    }
  }

  // Ir para arquivo
  let box = null;
  function palette() {
    if (box) return shut();
    const field = el('input', { type: 'text', placeholder: L('Buscar arquivos pelo nome', 'Search files by name'), 'aria-label': L('Buscar arquivos pelo nome', 'Search files by name'), spellcheck: 'false', role: 'combobox', 'aria-expanded': 'true', 'aria-controls': 'ws-list' });
    const list = el('div', { class: 'ws-list', id: 'ws-list', role: 'listbox' });
    box = el('div', { class: 'ws-palette' }, field, list);
    let at = 0;
    let found = [];
    const go = name => { shut(); show('code'); open(name); editor.focus(); };
    const draw = () => {
      const wish = field.value.toLowerCase().replace(/\s/g, '');
      const match = name => { let i = 0; const hits = []; [...name.toLowerCase()].forEach((char, n) => { if (char === wish[i]) { hits.push(n); i++; } }); return i === wish.length ? hits : null; };
      found = [...docs.keys()].map(name => [name, match(name)]).filter(([, hits]) => hits);
      at = clamp(at, 0, Math.max(0, found.length - 1));
      list.replaceChildren(...(found.length ? found.map(([name, hits], i) => el('div', { class: i === at ? 'on' : '', role: 'option', id: `ws-o${i}`, 'aria-selected': String(i === at), onpointerdown: event => { event.preventDefault(); go(name); } }, icon('file'), el('span', {}, ...[...name].map((char, n) => (hits.includes(n) ? el('b', {}, char) : char))))) : [el('p', {}, L('Nenhum arquivo com esse nome.', 'No file with that name.'))]));
      field.setAttribute('aria-activedescendant', `ws-o${at}`);
    };
    field.addEventListener('input', () => { at = 0; draw(); });
    field.addEventListener('keydown', event => {
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') { event.preventDefault(); at = (at + (event.key === 'ArrowDown' ? 1 : -1) + found.length) % (found.length || 1); draw(); } else if (event.key === 'Enter') { event.preventDefault(); if (found[at]) go(found[at][0]); } else if (event.key === 'Escape') { event.preventDefault(); event.stopPropagation(); shut(); editor.focus(); }
    });
    field.addEventListener('blur', shut);
    root.append(box);
    draw();
    field.focus({ preventScroll: true });
    return field;
  }
  function shut() { const old = box; box = null; old?.remove(); }

  root.addEventListener('keydown', event => {
    if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
    const act = { p: () => palette(), s: save, b: () => panel('side'), '`': () => panel('term'), "'": () => panel('term') }[event.key.toLowerCase()];
    if (!act || event.shiftKey) return;
    event.preventDefault();
    touch();
    act();
  });

  // Passeios: cada botão usa o editor de verdade, e qualquer clique ou tecla assume o controle.
  const tour = { stop: null };
  function play(script) {
    touch();
    let live = true;
    tour.stop = () => { live = false; tour.stop = null; };
    const wait = ms => new Promise(resolve => setTimeout(resolve, still ? 0 : ms));
    const step = async (ms, act) => { await wait(ms); if (!live) throw tour; act(); };
    script(step).catch(reason => { if (reason !== tour) throw reason; }).finally(() => { if (live) tour.stop = null; });
  }
  const TOURS = {
    cursores: () => play(async step => {
      show('code');
      open('src/config.rs');
      const doc = docs.get(active);
      const lines = doc.text.split('\n');
      const at = lines.findIndex((line, i) => /^ +pub /.test(line) && /^ +pub /.test(lines[i + 1] || ''));
      if (at < 0) return;
      await step(200, () => { const h = B.offset(doc, at, 7); doc.cursors = [{ a: h, h }]; editor.draw(true); });
      await step(420, () => editor.stack(1));
      await step(300, () => {});
      for (const char of '(crate)') await step(95, () => { B.insert(doc, char); editor.draw(); });
    }),
    arquivo: () => play(async step => {
      const field = palette() || palette();
      for (const char of 'main') await step(150, () => { field.value += char; field.dispatchEvent(new Event('input')); });
      await step(620, () => { shut(); show('code'); open('src/main.rs'); });
    }),
    terminal: () => { touch(); show('code'); panel('term', true); execute('cargo test'); },
    agente: () => { touch(); show('chat'); panel('chat', true); Koda.work.ask('fix', 'agent'); },
  };
  $$('[data-tour]').forEach(button => { button.onclick = () => TOURS[button.dataset.tour](); });

  // A janela chega inclinada e assenta com a rolagem.
  if (!still) {
    let near = false;
    const lean = () => {
      const rect = root.parentElement.getBoundingClientRect();
      const enter = 1 - Koda.easeOut(1 - clamp((rect.top - innerHeight * .2) / (innerHeight * .75)));
      const leave = clamp((innerHeight * .5 - rect.bottom) / (innerHeight * .5));
      const turn = enter * 26 - leave * 20;
      root.style.transform = enter + leave < .002 ? '' : `perspective(1500px) rotateX(${turn.toFixed(2)}deg) scale(${(1 - enter * .1 - leave * .14).toFixed(4)})`;
      root.style.opacity = 1 - leave * .8;
      return false;
    };
    seen(root.parentElement, on => { near = on; if (on) run(lean); }, { rootMargin: '20% 0px' });
    addEventListener('scroll', () => { if (near) run(lean); }, { passive: true });
  }

  let agentEdit = null;
  const swap = (doc, line, text) => {
    const start = B.offset(doc, line, 0);
    const end = B.offset(doc, line, Infinity);
    const keep = doc.cursors;
    doc.cursors = [{ a: start, h: end }];
    B.insert(doc, text, 'agent');
    if (keep.length > 1) doc.cursors = [doc.cursors[0]];
    doc.saved = doc.text;
  };
  const repair = line => { const whole = line.match(/^(\s*)Ok\((.+)\.unwrap\(\)\)$/); return whole ? whole[1] + whole[2] : line.replace('.unwrap()', '?'); };
  Koda.work = {
    root,
    chat,
    bug,
    print,
    shell,
    output: result,
    wide: () => innerWidth > 900,
    onTouch: call => touched.add(call),
    inset: () => parseFloat(getComputedStyle(hostNode).getPropertyValue('--gutter')) || 58,
    change() { const lines = docs.get('src/config.rs').text.split('\n'); const at = bug(); return at < 0 ? null : { lines, at, next: repair(lines[at]) }; },
    look(on = true) {
      if (on === false) return void editor.mark(-1);
      if (active !== 'src/config.rs') open('src/config.rs');
      const line = bug();
      editor.mark(line);
      return editor.row(line);
    },
    fix(proposal) {
      const current = Koda.work.change();
      if (!current || current.at !== proposal.at || current.lines[current.at] !== proposal.lines[proposal.at]) return false;
      const { lines, at, next } = current;
      agentEdit = { was: lines[at], now: next };
      swap(docs.get('src/config.rs'), at, next);
      open('src/config.rs');
      editor.flash(at);
      return true;
    },
    canUndo: () => Boolean(agentEdit) && docs.get('src/config.rs').text.split('\n').includes(agentEdit.now),
    unfix() {
      if (!Koda.work.canUndo()) return false;
      const doc = docs.get('src/config.rs');
      const line = doc.text.split('\n').indexOf(agentEdit.now);
      swap(doc, line, agentEdit.was);
      agentEdit = null;
      open('src/config.rs');
      editor.flash(line);
      return true;
    },
  };
  for (const name of Object.keys(panels)) panel(name, panels[name]);
  const start = docs.get('src/config.rs');
  const home = B.offset(start, 8, Infinity);
  start.cursors = [{ a: home, h: home }];
  open(active);
})();
