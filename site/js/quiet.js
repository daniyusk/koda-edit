// O verde se fecha até virar a linha de tráfego; a linha gira e vira a divisória entre janela e terminal.
(() => {
  const { $, clamp, range, lerp, easeInOut, scene, fade, run, el, paint: color, buffer, L, still } = Koda;
  const section = $('.quiet');
  const pin = $('.quiet-pin');
  const beam = $('.beam', pin);
  const words = $('.quiet-text', pin);
  const root = $('#versus');
  const canvas = $('.pulse', pin);
  const ctx = canvas.getContext('2d');

  // Os dois lados mostram os mesmos arquivos, no mesmo lugar: a linha troca só o material.
  const files = buffer.FILES.slice(0, 2).map(([name, text]) => [name.split('/')[1], text.split('\n')]);
  const code = lines => el('div', { class: 'v-code' }, ...lines.map((line, i) => el('div', { class: 'ln', 'data-n': i + 1 }, color(line, el('code')))));
  const pane = () => el('div', { class: 'v-pane', 'aria-hidden': 'true' }, ...files.map(([name, lines]) => el('div', { class: 'v-half' }, el('div', { class: 'v-tab' }, el('span', {}, name)), code(lines))));
  const win = $('.win', root);
  const tui = $('.tui', root);
  win.append(pane());
  tui.append(pane());
  const input = el('input', { type: 'range', min: 0, max: 100, value: 50, step: .1, 'aria-label': L('Comparar a janela com o terminal', 'Compare the window with the terminal') });
  const bar = el('div', { class: 'v-bar', 'aria-hidden': 'true' }, el('i'));
  root.append(bar, input);

  // No terminal, o título é refeito com caracteres, célula por célula.
  const cells = $('.v-cells', root);
  const heading = $('.v-title', root);
  function engrave() {
    const w = root.clientWidth;
    const top = heading.offsetTop - 20;
    const h = heading.offsetHeight + 50;
    if (!w || !h) return;
    const style = getComputedStyle(heading);
    const size = parseFloat(style.fontSize);
    const cw = Math.max(4, Math.round(size / 17));
    const ch = Math.round(cw * 1.5);
    const cols = Math.ceil(w / cw);
    const rows = Math.ceil(h / ch);
    const probe = Object.assign(document.createElement('canvas'), { width: cols * 3, height: rows * 3 }).getContext('2d', { willReadFrequently: true });
    probe.scale(3 / cw, 3 / ch);
    probe.font = `${style.fontWeight} ${size}px Anybody`;
    probe.letterSpacing = style.letterSpacing;
    const rise = probe.measureText('K').fontBoundingBoxAscent || size * .8;
    for (const span of heading.querySelectorAll('span')) probe.fillText(span.textContent, span.offsetLeft, heading.offsetTop + span.offsetTop - top + rise);
    const { data } = probe.getImageData(0, 0, cols * 3, rows * 3);
    const dpr = Math.min(2, devicePixelRatio || 1);
    Object.assign(cells, { width: w * dpr, height: h * dpr });
    Object.assign(cells.style, { top: `${top}px`, height: `${h}px` });
    const pen = cells.getContext('2d');
    pen.scale(dpr, dpr);
    pen.font = `700 ${ch * 1.02}px ${Koda.MONO}`;
    pen.textAlign = 'center';
    pen.textBaseline = 'middle';
    const letters = files[0][1].join('').replace(/\s/g, '');
    for (let y = 0; y < rows; y++) for (let x = 0; x < cols; x++) {
      let ink = 0;
      for (let k = 0; k < 9; k++) ink += data[(((y * 3 + (k / 3 | 0)) * cols * 3) + x * 3 + k % 3) * 4 + 3];
      if (ink < 9 * 110) continue;
      const n = (x * 7 + y * 31) % letters.length;
      pen.fillStyle = '#a3e76d';
      pen.fillRect(x * cw, y * ch, cw + .5, ch + .5);
      pen.fillStyle = '#1d3a0a';
      pen.fillText(letters[n], (x + .5) * cw, (y + .5) * ch);
    }
  }
  document.fonts.ready.then(engrave);
  Koda.onLang(engrave);

  let at = 50;
  let goal = 50;
  let speed = 0;
  const split = () => {
    tui.style.clipPath = `inset(0 0 0 ${at}%)`;
    win.style.clipPath = `inset(0 ${100 - at}% 0 0)`;
    bar.style.transform = `translateX(${at / 100 * root.clientWidth}px)`;
  };
  // Mola: mantém a velocidade quando o alvo muda.
  const spring = (now, dt) => {
    const s = dt / 1000;
    speed += ((goal - at) * 240 - speed * 27) * s;
    at = clamp(at + speed * s, 0, 100);
    const rest = Math.abs(goal - at) < .03 && Math.abs(speed) < .3;
    if (rest) { at = goal; speed = 0; }
    split();
    return !rest;
  };
  input.addEventListener('input', () => { goal = Number(input.value); if (still) { at = goal; split(); } else run(spring); });
  split();

  // Tráfego: só há onda quando alguém pede.
  const button = $('#ping');
  const note = $('.ping-note');
  let size = { w: 0, h: 0 };
  let burst = 0;
  const say = pair => { note.textContent = ''; note.append(document.createTextNode(Koda.t(pair))); note.firstChild.pair = pair; };
  function wave(time) {
    const { w, h } = size;
    ctx.clearRect(0, 0, w, h);
    ctx.beginPath();
    const center = w * 1.2 - time * w * 1.6;
    for (let x = 0; x <= w; x += 2) {
      const near = Math.exp(-Math.pow((x - center) / (w * .1), 2));
      const y = h / 2 + near * h * .4 * Math.sin(x * .07 + time * 9) * Math.sin(x * .021);
      if (x) ctx.lineTo(x, y); else ctx.moveTo(x, y);
    }
    ctx.lineWidth = 5;
    ctx.lineJoin = 'round';
    ctx.strokeStyle = '#a3e76d';
    ctx.stroke();
  }
  const finish = () => { burst = 0; pin.classList.remove('waving'); button.disabled = false; };
  const surge = (now) => {
    if (!burst) return false;
    if (burst === 1) burst = now;
    const time = (now - burst) / 2400;
    if (time >= 1) { finish(); say(L('Pronto. Voltou a zero.', 'Done. Back to zero.')); return false; }
    wave(time);
    return true;
  };
  button.onclick = () => {
    button.disabled = true;
    say(L('Você pediu, então há tráfego.', 'You asked, so there is traffic.'));
    if (still) return void setTimeout(() => { button.disabled = false; say(L('Pronto. Voltou a zero.', 'Done. Back to zero.')); }, 1500);
    burst = 1;
    pin.classList.add('waving');
    run(surge);
  };

  let swept = 50;
  function paint(p, end) {
    const { w, h } = size;
    const shut = easeInOut(range(p, 0, .15));
    const turn = easeInOut(range(p, .46, .6));
    const open = easeInOut(range(p, .6, .72));
    const thin = lerp(1, 5 / h, shut);
    const long = lerp(1, h / w, turn);
    beam.style.transform = `rotate(${90 * turn}deg) scale(${long},${thin})`;
    beam.style.visibility = open > 0 ? 'hidden' : '';
    fade(words, p, [.13, .2, .42, .47], 0);
    if (burst && p > .42) finish();
    root.style.visibility = open > 0 ? 'visible' : 'hidden';
    root.style.clipPath = open < 1 ? `inset(0 ${50 - open * 50}% 0 ${50 - open * 50}%)` : '';
    bar.firstChild.style.scale = open;
    // A rolagem leva a linha até quase tudo ser terminal e depois até quase tudo ser janela.
    const next = 50 - 42 * easeInOut(range(p, .74, .84)) + 84 * easeInOut(range(p, .86, .97));
    if (next !== swept) { swept = next; goal = next; input.value = next; run(spring); }
    pin.style.transform = end ? `scale(${1 - end * .08})` : '';
    pin.style.opacity = 1 - end * .55;
  }
  const play = scene(section, paint, { tail: 1 });
  new ResizeObserver(() => {
    const dpr = Math.min(2, devicePixelRatio || 1);
    size = { w: pin.clientWidth, h: pin.clientHeight };
    canvas.width = size.w * dpr;
    canvas.height = size.h * dpr;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    split();
    engrave();
    play.wake();
  }).observe(pin);
})();
