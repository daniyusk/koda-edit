// A tela preta é o seu computador. Ela encolhe, a internet aparece do lado de fora,
// e a mensagem só atravessa a borda depois do clique em Enviar.
(() => {
  const { $, clamp, range, lerp, easeInOut, easeOut, scene, fade, el, icon, paint: color, FILE, L, still } = Koda;
  const section = $('.privacy');
  const pin = $('.privacy-pin');
  const chip = name => el('span', { class: 'p-chip' }, icon('file'), name);
  const title = (head, text) => el('div', { class: 'p-title' }, el('h2', {}, head), el('p', { class: 'lead' }, text));

  const pc = el('div', { class: 'p-pc' });
  const first = title(L('Seu código fica.', 'Your code stays.'), L('Com um modelo local, a pergunta vai e volta sem sair do computador.', 'With a local model, the question goes and comes back without leaving your computer.'));
  const second = title(L('Só sai se você mandar.', 'Nothing leaves unasked.'), L('Com um modelo na nuvem, o Koda para na saída e mostra o que vai junto.', 'With a cloud model, Koda stops at the exit and shows what goes along.'));
  const inside = el('span', { class: 'p-place in' }, L('Seu computador', 'Your computer'));
  const outside = el('span', { class: 'p-place out' }, L('Internet', 'Internet'));
  const code = el('div', { class: 'p-code', 'aria-hidden': 'true' }, ...FILE.map((line, i) => el('div', { class: `ln${i > 6 && i < 10 ? ' hot' : ''}`, 'data-n': i + 1 }, color(line, el('code')))));
  const model = (cls, name, detail, glyph) => el('div', { class: `p-model ${cls}` }, el('div', {}, icon(glyph)), el('strong', {}, name), el('span', {}, detail));
  const local = model('local', 'qwen3:4b', L('modelo local', 'local model'), 'term');
  const cloud = model('cloud', 'OpenRouter', L('modelo na nuvem', 'cloud model'), 'up');
  const asks = el('div', { class: 'p-asks' }, el('p', {}, L('Por que load() para o programa?', 'Why does load() stop the program?')), chip('config.rs'));
  const tells = el('div', { class: 'p-tells' }, el('p', {}, L('Porque unwrap() interrompe tudo quando o arquivo não existe.', 'Because unwrap() stops everything when the file is missing.')));
  const card = el('div', { class: 'p-card' }, asks, tells);
  const send = el('button', { type: 'button', class: 'btn lime sm' }, L('Enviar', 'Send'));
  const review = el('div', { class: 'p-review' }, el('strong', {}, L('Enviar para OpenRouter?', 'Send to OpenRouter?')),
    el('ul', {}, el('li', {}, icon('check'), L('Sua mensagem', 'Your message')), el('li', {}, icon('check'), L('config.rs, 15 linhas', 'config.rs, 15 lines')), el('li', { class: 'no' }, icon('x'), L('O resto do projeto', 'The rest of the project'))), send);
  const doors = [el('i', { class: 'p-door' }), el('i', { class: 'p-door' })];
  const flood = el('div', { class: 'p-flood', 'aria-hidden': 'true' });
  pin.append(pc, inside, outside, code, local, cloud, ...doors, review, card, el('div', { class: 'p-titles' }, first, second), flood);
  // Telas baixas e movimento reduzido usam a mesma confirmação, sem prender a rolagem.
  const compact = matchMedia('(max-height: 620px)');
  let approved = false;
  const staticView = () => still || compact.matches;
  function reset() {
    approved = false;
    pin.classList.remove('sent');
    send.textContent = Koda.t(L('Enviar', 'Send'));
  }
  function confirmStatic() {
    if (approved) return reset();
    approved = true;
    pin.classList.add('sent');
    send.textContent = Koda.t(L('Repetir', 'Replay'));
  }
  if (still) {
    send.onclick = confirmStatic;
    Koda.onLang(reset);
    return;
  }

  let g = {};
  function measure() {
    const W = pin.clientWidth;
    const H = pin.clientHeight;
    const wide = W >= 760;
    const cw = card.offsetWidth;
    const ch = card.offsetHeight;
    review.style.width = `${cw}px`;
    const box = wide ? { t: H * .33, r: W * .36, b: H * .07, l: W * .035 } : { t: 0, r: 12, b: 0, l: 12 };
    // A caixa começa abaixo do título e reserva altura para a carta e a revisão.
    const under = second.offsetTop + second.offsetHeight + 16;
    box.t = wide ? Math.max(box.t, under) : under;
    if (!wide) box.b = Math.min(H * .23, H - under - 44 - ch - 10 - review.offsetHeight - 14);
    const mid = (box.t + H - box.b) / 2;
    const wall = wide ? W - box.r : H - box.b;
    const top = box.t + 58 + ch / 2;
    g = wide
      ? { W, H, wide, cw, ch, box, wall, home: [wall - cw / 2 - 16, mid], near: [W - box.r / 2, mid], stop: [wall - cw / 2 - 16, top], far: [W - box.r / 2, mid] }
      : { W, H, wide, cw, ch, box, wall, home: [W / 2, box.t + ch / 2 + 48], near: [W / 2, H * .66], stop: [W / 2, box.t + ch / 2 + 44], far: [W / 2, H - box.b / 2 + 4] };
    const put = (node, [x, y]) => { node.style.left = `${x}px`; node.style.top = `${y}px`; };
    put(local, g.near);
    put(cloud, g.far);
    inside.style.left = `${box.l + 24}px`;
    inside.style.top = `${box.t + 18}px`;
    if (wide) put(outside, [wall + 28, box.t + 18]); else put(outside, [24, wall + 12]);
    code.style.maxHeight = `${Math.max(0, H - box.b - box.t - 90)}px`;
    code.style.left = `${box.l}px`;
    code.style.top = `${mid + 14}px`;
    code.style.width = `${Math.max(0, wall - box.l - cw - 34)}px`;
    put(review, [g.stop[0] - cw / 2, g.stop[1] + ch / 2 + 10]);
    doors.forEach((door, i) => {
      const long = (wide ? ch : cw) / 2 + 12;
      Object.assign(door.style, wide
        ? { width: '8px', height: `${long}px`, left: `${wall - 4}px`, top: `${g.stop[1] - (i ? 0 : long)}px` }
        : { height: '8px', width: `${long}px`, top: `${wall - 4}px`, left: `${W / 2 - (i ? 0 : long)}px` });
    });
  }

  const between = (a, b, t) => [lerp(a[0], b[0], t), lerp(a[1], b[1], t)];
  // Onde a carta está em cada trecho da rolagem, e o quanto ela entrou no modelo.
  function route(p) {
    if (p < .24) { const t = easeInOut(range(p, .07, .2)); return [between(g.home, g.near, t), range(p, .165, .2), 0]; }
    if (p < .4) { const t = easeInOut(range(p, .24, .34)); return [between(g.near, g.home, t), 1 - range(p, .24, .28), 1]; }
    if (p < .75) { const t = easeInOut(range(p, .46, .57)); return [between(g.home, g.stop, t), 0, 0]; }
    if (p < .84) { const t = easeInOut(range(p, .755, .83)); return [between(g.stop, g.far, t), range(p, .805, .83), 0]; }
    const t = easeInOut(range(p, .855, .92));
    return [between(g.far, g.wide ? g.home : g.stop, t), 1 - range(p, .855, .88), 1];
  }
  function paint(scroll) {
    if (staticView()) return;
    if (scroll < .55) approved = false;
    // Sem confirmação, a revisão fica na tela até a transição para a próxima seção.
    const p = approved ? scroll : Math.min(scroll, .67);
    const { box } = g;
    const out = easeInOut(range(p, .36, .5));
    pc.style.clipPath = `inset(${box.t * out}px ${box.r * out}px ${box.b * out}px ${box.l * out}px round ${26 * out}px)`;
    fade(first, p, [-1, -.5, .37, .41], 34);
    fade(second, p, [.42, .48, .92, .95], 34);
    for (const node of [inside, outside]) node.style.opacity = range(p, .46, .52) * (1 - range(p, .93, .96));

    const [[x, y], sunk, answer] = route(p);
    const swap = p >= .38 && p < .42 ? Math.abs(p - .4) / .02 : 1;
    card.style.transform = `translate(${x - g.cw / 2}px,${y - g.ch / 2}px) scale(${lerp(1, .22, easeOut(sunk))})`;
    card.style.opacity = Math.min(range(p, .03, .07), 1 - range(sunk, .3, .8), swap);
    asks.style.opacity = answer ? 0 : 1;
    tells.style.opacity = answer;

    local.style.opacity = Math.min(range(p, .03, .08), 1 - range(p, .36, .42));
    local.classList.toggle('busy', p > .19 && p < .26);
    const come = easeOut(range(p, .44, .54));
    cloud.style.opacity = come;
    cloud.style.transform = `translate(-50%,-50%) translate${g.wide ? 'X' : 'Y'}(${(1 - come) * 60}px)`;
    cloud.classList.toggle('busy', p > .825 && p < .87);

    const seenDoor = range(p, .5, .56) * (1 - range(p, .92, .95));
    const gap = easeInOut(range(p, .7, .75)) * (1 - easeInOut(range(p, .92, .95)));
    doors.forEach((door, i) => {
      door.style.opacity = seenDoor;
      const by = (i ? 1 : -1) * gap * ((g.wide ? g.ch : g.cw) / 2 + 6);
      door.style.transform = g.wide ? `translateY(${by}px)` : `translateX(${by}px)`;
    });
    const ask = fade(review, p, [.565, .62, .7, .74], -14);
    review.style.clipPath = `inset(0 0 ${(1 - ask) * 100}% 0 round 18px)`;
    const wash = easeInOut(range(scroll, .925, 1));
    review.inert = wash > 0 || ask < .9;
    flood.style.visibility = wash ? 'visible' : 'hidden';
    flood.style.clipPath = `circle(${wash * Math.hypot(g.W, g.H)}px at ${x}px ${y}px)`;
  }
  const play = scene(section, paint);
  send.onclick = () => {
    if (staticView()) return confirmStatic();
    approved = true;
    play.seek(.915);
    play.wake();
  };
  function again() {
    if (staticView()) return;
    measure();
    play.wake();
  }
  compact.addEventListener('change', () => {
    reset();
    review.inert = false;
    for (const node of [pc, inside, outside, code, local, cloud, ...doors, review, card, asks, tells, first, second, flood]) {
      node.removeAttribute('style');
    }
    again();
  });
  Koda.onLang(() => { if (staticView()) reset(); });
  new ResizeObserver(again).observe(pin);
  document.fonts.ready.then(again);
  Koda.onLang(again);
})();
