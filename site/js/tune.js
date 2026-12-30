// A frase é o painel de ajustes: cada palavra preta é uma opção. A rolagem troca uma por vez; o clique também.
(() => {
  const { $, $$, el, icon, paint: color, FILE, still, clamp, range, easeOut, easeInOut, scene, fade, L, t } = Koda;
  const pin = $('.tune-pin');
  const small = () => mini.clientWidth < 660;
  const home = () => (Koda.lang === 'pt' ? 'pt-BR' : 'en');
  const set = { language: home(), side: 'slim', width: 'fit', highlight: 'top', icons: true };
  const WORDS = {
    'pt-BR': { explorer: 'Explorador', search: 'Localizar em arquivos', settings: 'Configurações' },
    en: { explorer: 'Explorer', search: 'Find in Files', settings: 'Settings' },
  };
  const OPTIONS = {
    language: [L('Idioma', 'Language'), [['pt-BR', L('português', 'Portuguese')], ['en', L('inglês', 'English')]]],
    side: [L('Barra lateral', 'Sidebar'), [['slim', L('fina', 'narrow')], ['wide', L('larga', 'wide')]]],
    width: [L('Largura das abas', 'Tab width'), [['fit', L('pelo nome', 'sized by name')], ['fixed', L('todas iguais', 'all equal')]]],
    highlight: [L('Marca da aba ativa', 'Active tab mark'), [['top', L('em cima', 'on top')], ['bottom', L('embaixo', 'below')], ['none', L('invisível', 'hidden')]]],
    icons: [L('Ícones nas abas', 'Tab icons'), [[true, L('com ícones', 'with icons')], [false, L('sem ícones', 'no icons')]]],
  };
  const name = key => OPTIONS[key][1].find(([value]) => value === set[key])[1];

  // Frase
  const words = {};
  const word = key => {
    const face = el('span', {}, t(name(key)));
    const button = el('button', { type: 'button', class: 'flip', onclick: () => {
      const values = OPTIONS[key][1].map(([value]) => value);
      apply(key, values[(values.indexOf(set[key]) + 1) % values.length]);
    } }, face);
    words[key] = { button, face };
    return button;
  };
  const part = (...items) => el('span', { class: 'say-part' }, ...items);
  const line = (...items) => el('span', { class: 'say-line' }, ...items);
  const phrase = el('div', { class: 'tune-say', role: 'group', 'aria-label': L('Ajustes', 'Settings') },
    line(part(L('Koda em', 'Koda in'), word('language')), part(L('com barra', 'sidebar'), word('side'))),
    line(part(L('e abas', 'and tabs'), word('width'))),
    line(part(L('marca', 'marked'), word('highlight')), part(L('e', 'and'), word('icons'))));

  // Janela
  const tabs = el('div', { class: 'mini-tabs', 'aria-hidden': 'true' }, ...['config.rs', 'main.rs', 'README.md'].map((file, i) => el('div', { class: i ? '' : 'on' }, icon('file'), el('span', {}, file), el('b', {}, '×'))));
  const tree = el('div', { class: 'mini-tree' });
  const side = el('div', { class: 'mini-side' }, tree);
  const grip = el('div', { class: 'grip', role: 'separator', tabindex: 0, 'aria-orientation': 'vertical', 'aria-label': L('Largura da barra lateral', 'Sidebar width'), 'aria-valuemin': 0, 'aria-valuemax': 460 });
  // A versão estreita mantém as linhas de Rust legíveis sem cortar funções.
  const compact = [
    ...FILE.slice(2, 6), '',
    'impl Config {',
    '    pub fn width(',
    '        &self,',
    '    ) -> u8 {',
    '        self.tab_width',
    '    }',
    '}',
  ];
  const code = lines => el('div', { class: 'mini-code', 'aria-hidden': 'true' },
    ...lines.map((text, i) => el('div', { class: 'ln', 'data-n': i + 1 }, color(text, el('code')))));
  const toml = el('code', { class: 'mini-toml', 'aria-label': L('Linha gravada no config.toml', 'Line saved to config.toml') });
  const status = el('div', { class: 'mini-status' }, el('span', {}, 'config.toml'), toml);
  const mini = el('div', { class: 'mini' }, side, grip, el('div', { class: 'mini-main' }, tabs, code(FILE), code(compact)), status);
  pin.append(phrase, mini);

  function render() {
    const say = WORDS[set.language];
    mini.className = `mini h-${set.highlight} w-${set.width}${set.icons ? '' : ' bare'}`;
    tree.replaceChildren(el('strong', {}, say.explorer), ...['src', '  config.rs', '  main.rs', 'Cargo.toml', 'README.md'].map(file => el('span', { class: file.startsWith(' ') ? 'deep' : '' }, file.trim())), el('em', {}, say.search), el('em', {}, say.settings));
    for (const [key, { button, face }] of Object.entries(words)) {
      face.textContent = t(name(key));
      button.setAttribute('aria-label', `${t(OPTIONS[key][0])}: ${face.textContent}. ${t(L('Trocar', 'Change'))}`);
    }
  }

  // FLIP: mede antes e depois; as abas correm para o lugar novo.
  function flip(update) {
    const items = [...tabs.children];
    const before = items.map(item => item.offsetLeft);
    update();
    if (still) return;
    items.forEach((item, i) => {
      const dx = before[i] - item.offsetLeft;
      if (dx) item.animate([{ transform: `translateX(${dx}px)` }, { transform: 'none' }], { duration: 520, easing: 'cubic-bezier(.32,.72,0,1)' });
    });
  }
  const MOVE = { duration: 420, easing: 'cubic-bezier(.23,1,.32,1)' };
  function apply(key, value, quiet) {
    if (set[key] === value) return;
    const { button, face } = words[key];
    const was = button.offsetWidth;
    set[key] = value;
    flip(render);
    if (key === 'side') resize(size(value), true);
    else {
      toml.textContent = `${key} = ${typeof value === 'string' ? `"${value}"` : value}`;
      if (!still && !quiet) toml.animate([{ background: '#a3e76d', color: '#090a09' }, { background: 'transparent', color: '#a3e76d' }], { duration: 1100, easing: 'ease-out' });
    }
    if (still || quiet) return;
    button.getAnimations().forEach(a => a.cancel());
    button.animate([{ width: `${was}px` }, { width: `${button.offsetWidth}px` }], MOVE);
    face.animate([{ transform: 'translateY(105%)' }, { transform: 'none' }], MOVE);
    if (key === 'language') [...tree.children].forEach(node => node.animate([{ transform: 'translateY(14px)', opacity: 0 }, { transform: 'none', opacity: 1 }], MOVE));
  }

  // Barra lateral: segue o dedo, fecha perto do fim e reabre pelo mesmo arraste.
  const size = value => {
    const available = mini.clientWidth;
    if (small()) return value === 'wide' ? clamp(available * .36, 110, 184) : clamp(available * .24, 90, 118);
    return value === 'wide' ? Math.min(400, available * .32) : clamp(available * .21, 154, 236);
  };
  let width = size('slim');
  function resize(next, smooth) {
    const shut = small() ? 60 : 110;
    const limit = Math.min(460, mini.clientWidth * .6, mini.clientWidth - 182);
    width = next < shut ? 0 : clamp(next, shut, limit);
    grip.setAttribute('aria-valuemax', Math.round(limit));
    side.classList.toggle('glide', Boolean(smooth) && !still);
    side.style.width = `${width}px`;
    grip.setAttribute('aria-valuenow', Math.round(width));
  }
  const settle = () => {
    const value = width > (size('slim') + size('wide')) / 2 ? 'wide' : 'slim';
    if (set.side !== value) { set.side = value; render(); }
  };
  let from = null;
  grip.addEventListener('pointerdown', event => { from = { x: event.clientX, width }; grip.setPointerCapture(event.pointerId); grip.classList.add('held'); event.preventDefault(); grip.focus({ preventScroll: true }); });
  grip.addEventListener('pointermove', event => { if (from) { const was = width; const next = from.width + event.clientX - from.x; resize(next, (next < (small() ? 60 : 110)) !== (was === 0)); } });
  for (const type of ['pointerup', 'pointercancel']) grip.addEventListener(type, () => { if (from) settle(); from = null; grip.classList.remove('held'); });
  grip.addEventListener('dblclick', () => { resize(size('slim'), true); settle(); });
  grip.addEventListener('keydown', event => {
    const by = { ArrowLeft: -24, ArrowRight: 24 }[event.key];
    if (!by) return;
    event.preventDefault();
    resize(width === 0 && by > 0 ? size('slim') : width + by, true);
    settle();
  });

  // Rolagem: cada passagem por um ponto troca uma palavra. Voltar destroca.
  const other = () => (home() === 'pt-BR' ? 'en' : 'pt-BR');
  const steps = [
    { at: .33, key: 'width', values: () => ['fit', 'fixed'] },
    { at: .43, key: 'highlight', values: () => ['top', 'bottom'] },
    { at: .53, key: 'icons', values: () => [true, false] },
    { at: .63, key: 'side', values: () => ['slim', 'wide'] },
    { at: .73, key: 'language', values: () => [home(), other()] },
  ].map(step => ({ ...step, on: false }));
  const title = $('.tune-title');
  const [first, second] = $$('span', title);
  function paint(p) {
    fade(title, p, [-1, -.5, .13, .19], 80);
    first.style.fontStretch = `${(100 - easeInOut(range(p, 0, .1)) * 45).toFixed(1)}%`;
    second.style.fontStretch = `${(55 + easeInOut(range(p, 0, .1)) * 45).toFixed(1)}%`;
    fade(phrase, p, [.17, .24, .9, .95], 18);
    const up = easeOut(range(p, .15, .29)) * (1 - easeInOut(range(p, .87, .98)));
    mini.style.transform = up > .999 ? '' : `perspective(1600px) translateY(${(1 - up) * 112}%) rotateX(${(1 - up) * -18}deg)`;
    mini.style.visibility = up > .002 ? 'visible' : 'hidden';
    for (const step of steps) {
      const on = p >= step.at;
      if (on !== step.on) { step.on = on; apply(step.key, step.values()[Number(on)]); }
    }
  }
  scene($('.tuning'), paint);

  Koda.onLang(() => { set.language = steps[4].on ? other() : home(); toml.textContent = `language = "${set.language}"`; render(); });
  render();
  new ResizeObserver(() => resize(size(set.side))).observe(mini);
  resize(width);
})();
