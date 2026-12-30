// 30 milhões de linhas: a rolagem percorre o arquivo, e só as linhas visíveis são calculadas.
(() => {
  const { $, $$, clamp, range, lerp, scene, fade, el, L, t, num, still } = Koda;
  const TOTAL = 30_000_000;
  const section = $('.speed');
  const canvas = $('.speed-log');
  const ctx = canvas.getContext('2d');
  const rail = $('.rail', section);
  const thumb = $('i', rail);
  const odo = $('.odo', section);
  const title = $('.speed-title');
  const now = $('.speed-now');
  const facts = $$('.speed-fact');
  const note = $('.speed-note');
  const VERBS = [L('pedido aceito', 'request accepted'), L('arquivo lido', 'file read'), L('sessão aberta', 'session opened'), L('página enviada', 'page sent'), L('imagem gravada', 'image saved'), L('fila vazia', 'queue empty'), L('cópia pronta', 'copy ready'), L('tentando de novo', 'trying again')];
  let size = { w: 0, h: 0, row: 34, font: 16 };
  let line = 1;

  const digits = Array.from({ length: 8 }, () => {
    const strip = el('span', {}, ...[...'01234567890'].map(d => el('b', {}, d)));
    odo.append(el('i', {}, strip));
    return strip;
  });
  digits.forEach((d, i) => { if (i === 2 || i === 5) d.parentElement.before(el('em', {}, L('.', ','))); });

  const hash = n => { let x = Math.imul(n ^ (n >>> 15), 2246822519); x ^= x >>> 13; return (Math.imul(x, 3266489917) ^ (x >>> 16)) >>> 0; };
  const two = n => String(n).padStart(2, '0');
  function text(n) {
    const h = hash(n);
    const s = Math.floor(n / 348);
    const slow = h % 17 === 0;
    return [`${two(Math.floor(s / 3600) % 24)}:${two(Math.floor(s / 60) % 60)}:${two(s % 60)}`, slow, `${t(VERBS[slow ? 7 : (h >>> 5) % 7])}  id=${(h >>> 4).toString(16).padStart(7, '0')}  ${h % 480 + 2} ms`];
  }

  // Com velocidade, cada linha estica na vertical e vira rastro.
  function log(speed, light) {
    const { w, h, row, font } = size;
    ctx.clearRect(0, 0, w, h);
    if (light < .01) return;
    ctx.font = `${font}px ${Koda.MONO}`;
    ctx.textBaseline = 'middle';
    const narrow = w < 700;
    const middle = h * .4;
    const smear = clamp(speed / 4000);
    const left = narrow ? 16 : Math.max(w * .042, (w - 1360) / 2 + 57);
    const count = Math.ceil(h / row / 1.6) + 1;
    const base = Math.floor(line);
    for (let i = -count; i <= count; i++) {
      const n = base + i;
      if (n < 1 || n > TOTAL) continue;
      const y = middle + (n - line) * row;
      const focus = 1 - Math.min(1, Math.abs(y - middle) / (h * .5));
      const [clock, slow, rest] = text(n);
      const here = n === Math.round(line) && smear < .08;
      if (here) { ctx.globalAlpha = light; ctx.fillStyle = '#26371a'; ctx.fillRect(0, y - row / 2, w, row); }
      ctx.save();
      ctx.translate(0, y);
      ctx.scale(1, 1 + smear * 7);
      ctx.globalAlpha = (.12 + focus * .88) * (1 - smear * .66) * light;
      let x = left;
      const put = (value, color, chars) => { ctx.fillStyle = color; ctx.fillText(value, x, 0); x += chars * font * .6; };
      put(num(n).padStart(10, ' '), here ? '#a3e76d' : '#8b938b', narrow ? 12 : 14);
      if (!narrow) put(clock, '#8b938b', 12);
      put(slow ? t(L('aviso', 'warn')) : 'ok', slow ? '#fff' : '#a3e76d', narrow ? 6 : 8);
      put(rest, '#e3e7e3', 0);
      ctx.restore();
    }
  }
  function count() {
    digits.forEach((digit, i) => {
      const place = 7 - i;
      const under = line / 10 ** place;
      const carry = place === 0 ? under % 1 : clamp((under % 1) * 10 ** Math.min(place, 6) - (10 ** Math.min(place, 6) - 1));
      digit.style.transform = `translateY(${(-(Math.floor(under) % 10 + carry) / 11 * 100).toFixed(3)}%)`;
      digit.parentElement.style.opacity = line >= 10 ** place ? 1 : .26;
    });
  }

  // Devagar nas pontas, para ler as linhas; muito rápido no meio.
  const along = q => 1 + (TOTAL - 1) * (q < .5 ? .5 * (2 * q) ** 6 : 1 - .5 * (2 - 2 * q) ** 6);
  const FROM = .09;
  const TO = .6;
  const windows = [[.65, .7, .75, .78], [.765, .815, .87, .9], [.885, .935]];
  function paint(p, end, dt = 16, rest = false) {
    const q = range(p, FROM, TO);
    const before = line;
    line = along(q);
    if (rest && line > 5000 && line < TOTAL - 5000) line = Math.round(line);
    fade(title, p, [-1, -.5, .05, .1], 60);
    fade(now, p, [.07, .12, .62, .655], 40);
    rail.style.opacity = Math.min(range(p, .07, .12), 1 - range(p, .62, .65));
    facts.forEach((fact, i) => { const on = fade(fact, p, windows[i], 60); fact.firstElementChild.style.fontStretch = `${lerp(60, 100, on).toFixed(1)}%`; });
    fade(note, p, [.66, .7], 10);
    log(Math.abs(line - before) / Math.max(1, dt) * 16, lerp(.3, 1, range(p, .03, .11)) * lerp(1, .3, range(p, .61, .66)) * (1 - range(p, .95, 1)));
    count();
    thumb.style.transform = `translateX(${q * (rail.clientWidth - thumb.offsetWidth)}px)`;
    rail.q = q;
    rail.setAttribute('aria-valuenow', Math.round(line));
    rail.setAttribute('aria-valuetext', num(Math.round(line)));
    return Math.abs(line - before) > .5;
  }

  const play = scene(section, paint);
  const go = (q, smooth) => play.seek(FROM + clamp(q) * (TO - FROM), smooth);
  let grab = null;
  const drag = event => {
    const rect = rail.getBoundingClientRect();
    go((event.clientX - rect.left - grab) / (rect.width - thumb.offsetWidth), false);
  };
  rail.addEventListener('pointerdown', event => {
    if (event.button) return;
    const knob = thumb.getBoundingClientRect();
    grab = event.clientX >= knob.left && event.clientX <= knob.right ? event.clientX - knob.left : knob.width / 2;
    rail.setPointerCapture(event.pointerId);
    rail.classList.add('held');
    drag(event);
  });
  rail.addEventListener('pointermove', event => { if (grab !== null) drag(event); });
  for (const name of ['pointerup', 'pointercancel']) rail.addEventListener(name, () => { grab = null; rail.classList.remove('held'); });
  rail.addEventListener('keydown', event => {
    const by = { ArrowRight: .02, ArrowDown: .02, ArrowLeft: -.02, ArrowUp: -.02, PageDown: .1, PageUp: -.1 }[event.key];
    const to = event.key === 'Home' ? 0 : event.key === 'End' ? 1 : by ? (rail.q || 0) + by : null;
    if (to === null) return;
    event.preventDefault();
    go(to, false);
  });

  function fit() {
    const w = canvas.clientWidth;
    const h = canvas.clientHeight;
    const dpr = Math.min(2, devicePixelRatio || 1);
    canvas.width = w * dpr;
    canvas.height = h * dpr;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    size = { w, h, row: w < 700 ? 29 : 36, font: w < 700 ? 12 : 17 };
    if (still) { line = TOTAL; count(); log(0, 1); } else play.wake();
  }
  new ResizeObserver(fit).observe(canvas);
  Koda.onLang(fit);
})();
