// Idioma, títulos ligados à rolagem, navegação, copiar e o nome no rodapé.
(() => {
  const { $, $$, clamp, lerp, run, seen, easeOut, still, L, t } = Koda;

  const META = {
    title: L('Koda. Código gigante, editor leve', 'Koda. Giant code, light editor'),
    text: L('Editor de código nativo e aberto, feito em Rust. Abre 30 milhões de linhas e tem agentes que só mexem no que você aprovar.', 'A native, open-source code editor written in Rust. It opens 30 million lines, and its agents only touch what you approve.'),
  };
  Koda.onLang(() => { document.title = t(META.title); $('meta[name=description]').content = t(META.text); });


  // Títulos abrem a largura das letras conforme sobem na tela, e fecham na volta.
  const titles = $$('.big[data-open]');
  if (!still) {
    const near = new Set();
    const open = () => {
      for (const node of near) {
        const rect = node.getBoundingClientRect();
        const on = easeOut(1 - clamp((rect.top - innerHeight * .42) / (innerHeight * .58)));
        node.style.fontStretch = `${lerp(54, 100, on).toFixed(1)}%`;
      }
      return false;
    };
    for (const node of titles) seen(node, on => { if (on) near.add(node); else near.delete(node); run(open); }, { rootMargin: '30% 0px' });
    addEventListener('scroll', () => { if (near.size) run(open); }, { passive: true });
  }

  // A marca da navegação segue a seção em vista.
  const pill = $('.nav-pill');
  const links = $$('.nav nav a');
  let current = null;
  function mark(id = current) {
    current = id;
    const link = links.find(a => a.hash === `#${id}`);
    links.forEach(a => (a === link ? a.setAttribute('aria-current', 'true') : a.removeAttribute('aria-current')));
    pill.style.opacity = link ? 1 : 0;
    if (!link) return;
    pill.style.width = `${link.offsetWidth}px`;
    pill.style.transform = `translateX(${link.offsetLeft}px)`;
  }
  $$('main > section').forEach(section => seen(section, on => { if (on) mark(section.id); }, { rootMargin: '-45% 0px -54% 0px' }));
  const refreshMark = () => mark();
  Koda.onLang(refreshMark);
  new ResizeObserver(refreshMark).observe($('.nav nav'));

  // Seletores: a marca desliza até a opção escolhida.
  $$('.seg').forEach(group => {
    const slide = () => {
      const on = $('[aria-pressed=true]', group);
      const bar = $('i', group);
      bar.style.width = `${on.offsetWidth}px`;
      bar.style.transform = `translateX(${on.offsetLeft}px)`;
    };
    new MutationObserver(slide).observe(group, { subtree: true, attributeFilter: ['aria-pressed'] });
    new ResizeObserver(slide).observe(group);
    document.fonts.ready.then(slide);
    Koda.onLang(slide);
  });

  const copy = $('#copiar');
  const label = $('span', copy);
  const IDLE = L('Copiar comandos', 'Copy commands');
  let timer = 0;
  copy.onclick = async () => {
    try {
      await navigator.clipboard.writeText($$('.cmd code span').map(line => line.textContent).join('\n'));
      label.textContent = t(L('Copiado', 'Copied'));
    } catch {
      getSelection().selectAllChildren($('.cmd code'));
      label.textContent = t(L('Selecionado. Use Ctrl+C', 'Selected. Press Ctrl+C'));
    }
    clearTimeout(timer);
    timer = setTimeout(() => { label.textContent = t(IDLE); }, 2200);
  };

  // Rodapé: a página sobe e as letras se abrem; perto do ponteiro, elas alargam e as vizinhas cedem.
  const foot = $('.foot');
  const word = $('.word');
  const letters = $$('span', word).map(node => ({ node, now: 54, goal: 54 }));
  if (!still) {
    let held = false;
    const step = (now, dt) => {
      let moving = false;
      for (const letter of letters) {
        letter.now = lerp(letter.now, letter.goal, 1 - Math.exp(-dt / 110));
        if (Math.abs(letter.now - letter.goal) > .15) moving = true; else letter.now = letter.goal;
        letter.node.style.fontStretch = `${letter.now.toFixed(1)}%`;
      }
      return moving;
    };
    const aim = values => { letters.forEach((letter, i) => { letter.goal = values[i]; }); run(step); };
    const lift = () => {
      if (held) return;
      const shown = clamp((innerHeight - $('#instalar').getBoundingClientRect().bottom) / foot.offsetHeight);
      aim(letters.map((_, i) => lerp(50, 100, clamp(shown * 1.5 - i * .14))));
    };
    word.addEventListener('pointermove', event => {
      held = true;
      const pull = letters.map((_, i) => Math.exp(-Math.pow((event.clientX / word.clientWidth - (i + .5) / 4) / .2, 2)));
      const sum = pull.reduce((a, b) => a + b, 0) || 1;
      aim(pull.map(p => 60 + p / sum * 88 + p * 28));
    });
    word.addEventListener('pointerleave', () => { held = false; lift(); });
    addEventListener('scroll', () => { if ($('#instalar').getBoundingClientRect().bottom < innerHeight * 1.2) lift(); }, { passive: true });
    lift();
  }

  Koda.applyLang();
})();
