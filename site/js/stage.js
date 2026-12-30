// Abertura e cena guiada pela rolagem: K -> arquivo -> código no editor.
(() => {
  const { $, $$, clamp, lerp, range, easeOut, easeInOut, run, el, seen, rust, paint, FILE } = Koda;
  const stage = $('.stage');
  const pin = $('.stage-pin');
  const canvas = $('.stage-canvas');
  const hero = $('.hero');
  const mark = $('.stage-mark');
  const words = $$('.hero [data-wide]');
  const beats = $$('.beat');
  const shell = $('.shell');
  const code = $('.shell-code');
  const still = Koda.still;

  FILE.forEach((line, i) => code.append(el('div', { class: 'ln', 'data-n': i + 1 }, paint(line, el('code')))));

  const small = innerWidth < 760;
  let field = null;
  try { field = Koda.glyphs(canvas, small); } catch (error) { console.warn('Koda: WebGL indisponível', error); }
  if (!field) document.documentElement.classList.add('no-gl');

  const state = { p1: 1, p2: 0, time: 0, flow: 0, tx: -.5, ty: 0, px: -9999, py: -9999, push: 0, dim: 1, x: 0, y: 0, scale: 1 };
  const aim = { p: 0, x: 0, y: 0, push: 0, tx: 0, ty: 0 };
  let progress = 0;
  let intro = still ? 1 : 0;
  let visible = true;
  let box = { w: 1, h: 1 };

  function place() {
    box = { w: canvas.clientWidth, h: canvas.clientHeight };
    if (!field) return;
    field.resize(box.w, box.h);
    const narrow = box.w < 760;
    const stacked = narrow && box.h > 540;
    const content = Math.min(box.w, 1360);
    const space = box.h - hero.offsetHeight - 120;
    state.scale = stacked ? Math.min(box.w * .32, Math.max(40, space * .4)) : Math.min((box.h - 105) * .4, content * .16);
    state.x = stacked ? box.w * .5 : box.w * .5 + content * .275;
    state.y = stacked ? 80 + space * .5 : (box.h + 68) * .5;
    const base = pin.getBoundingClientRect();
    const letters = [];
    $$('.ln code', code).forEach((row, line) => {
      const rect = row.getBoundingClientRect();
      const width = rect.width / Math.max(1, row.textContent.length);
      if (rect.bottom > code.getBoundingClientRect().bottom) return;
      let col = 0;
      for (const [kind, text] of rust(FILE[line])) {
        for (const char of text) {
          if (char !== ' ') letters.push({ char, tone: { k: .9, f: .6, t: .6 }[kind] ?? .2, x: rect.left - base.left + (col + .5) * width, y: rect.top - base.top + rect.height / 2 });
          col++;
        }
      }
    });
    field.code(letters, parseFloat(getComputedStyle(code).fontSize));
    wake();
  }

  const read = () => {
    const rect = stage.getBoundingClientRect();
    aim.p = clamp(-rect.top / Math.max(1, rect.height - box.h));
    wake();
  };

  // No celular, a palavra larga para antes da borda.
  const fit = wide => clamp(wide, 74, box.w < 760 ? 92 : 112);
  // Cada quadro só muda transform, opacity e a largura da fonte do título.
  function title(p) {
    const gone = range(p, .03, .13);
    hero.style.opacity = 1 - gone;
    hero.style.transform = `translate3d(0,${-gone * 60}px,0)`;
    hero.style.visibility = gone >= 1 ? 'hidden' : '';
    const enter = easeOut(range(intro, .1, 1));
    words.forEach(word => {
      const [from, wide, out] = word.dataset.wide.split(' ').map(Number);
      const to = fit(wide);
      word.style.fontStretch = `${lerp(lerp(fit(from), to, enter), fit(out), easeInOut(range(p, 0, .12))).toFixed(1)}%`;
    });
  }

  const windows = [[.19, .4], [.4, .61], [.7, 1.2]];
  function show(p) {
    beats.forEach((beat, i) => {
      const [a, b] = windows[i];
      const on = Math.min(range(p, a, a + .05), 1 - range(p, b - .04, b));
      beat.style.opacity = on;
      beat.style.transform = `translate3d(0,${(p < (a + b) / 2 ? 1 - on : on - 1) * 26}px,0)`;
      beat.style.visibility = on ? 'visible' : 'hidden';
    });
    if (!field) mark.style.opacity = 1 - range(p, .03, .15);
    const frame = range(p, .66, .8);
    shell.style.opacity = frame;
    code.style.opacity = field ? range(p, .925, .96) : frame;
    shell.classList.toggle('live', p > .95);
    state.dim = 1 - range(p, .94, .975);
  }

  function paintFrame(now, dt) {
    if (intro < 1) intro = Math.min(1, intro + dt / 2100);
    progress = Math.abs(aim.p - progress) < .0002 ? aim.p : lerp(progress, aim.p, 1 - Math.exp(-dt / 90));
    const scrolled = range(progress, .04, .3);
    state.p1 = Math.max(scrolled, 1 - easeInOut(intro));
    state.p2 = range(progress, .58, .93);
    state.time += dt / 1000;
    state.flow = (state.flow + dt / 1000 * lerp(.035, .11, range(progress, .1, .4)) * (1 - state.p2)) % 1;
    const follow = 1 - Math.exp(-dt / 160);
    state.push = lerp(state.push, aim.push, follow);
    state.px = state.px < -999 ? aim.x : lerp(state.px, aim.x, 1 - Math.exp(-dt / 60));
    state.py = state.py < -999 ? aim.y : lerp(state.py, aim.y, 1 - Math.exp(-dt / 60));
    state.tx = lerp(state.tx, -.42 + aim.tx * .38 + Math.sin(state.time * .5) * .06, follow);
    state.ty = lerp(state.ty, aim.ty * .22, follow);
    title(progress);
    show(progress);
    if (field && state.dim > 0) field.draw(state);
    const resting = progress === aim.p && (state.p2 === 1 || !field) && intro === 1;
    return visible && !document.hidden && !resting;
  }
  const wake = () => { if (visible && !still) run(paintFrame); };

  Koda.onLang(place);
  if (still) {
    intro = 1;
    const once = () => { place(); words.forEach(word => { word.style.fontStretch = `${fit(Number(word.dataset.wide.split(' ')[1]))}%`; }); Object.assign(state, { p1: 0, tx: -.42, ty: 0 }); field?.draw(state); };
    document.fonts.ready.then(once);
    addEventListener('resize', once);
    Koda.onLang(once);
    return;
  }
  document.fonts.ready.then(() => { place(); read(); progress = aim.p; if (progress > .05) intro = 1; });
  new ResizeObserver(() => { place(); read(); }).observe(pin);
  addEventListener('scroll', read, { passive: true });
  seen(stage, on => { visible = on; wake(); });
  document.addEventListener('visibilitychange', wake);
  pin.addEventListener('pointermove', event => {
    if (event.pointerType === 'touch') return;
    const rect = pin.getBoundingClientRect();
    Object.assign(aim, { x: event.clientX - rect.left, y: event.clientY - rect.top, push: 1 });
    aim.tx = aim.x / box.w * 2 - 1;
    aim.ty = aim.y / box.h * 2 - 1;
    wake();
  });
  pin.addEventListener('pointerleave', () => { aim.push = 0; });
})();
