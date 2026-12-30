// A área de texto do editor: desenha as linhas e recebe teclado, mouse e toque.
(() => {
  const { el, rust, L, clamp, still, buffer: B } = Koda;

  Koda.editor = (host, on) => {
    const LINE = 26;
    const PAD = 14;
    const input = el('textarea', { class: 'ed-input', 'aria-label': L('Código. Tab insere espaços; Esc e depois Tab sai do editor', 'Code. Tab inserts spaces; Esc then Tab leaves the editor'), autocapitalize: 'off', autocomplete: 'off', autocorrect: 'off', spellcheck: 'false', wrap: 'off' });
    const rows = el('div', { class: 'ed-rows', 'aria-hidden': 'true' });
    const over = el('div', { class: 'ed-over', 'aria-hidden': 'true' });
    const ruler = el('span', { class: 'ed-ruler', 'aria-hidden': 'true' }, '0'.repeat(100));
    const page = el('div', { class: 'ed-page' }, over, rows, input, ruler);
    const view = el('div', { class: 'ed' }, page);
    host.append(view);
    let doc = null;
    let cw = 9;
    let gutter = 58;
    let marked = -1;
    let release = false;

    const measure = () => { cw = ruler.getBoundingClientRect().width / 100 / (view.getBoundingClientRect().width / view.offsetWidth || 1) || cw; gutter = parseFloat(getComputedStyle(view).getPropertyValue('--gutter')) || 58; if (doc) draw(); };
    const color = (line, name) => {
      if (name.endsWith('.rs')) return rust(line);
      if (name.endsWith('.toml')) return /^\[/.test(line) ? [['k', line]] : line.split(/("[^"]*")/).map(part => [part[0] === '"' ? 's' : '', part]);
      return [[/^#/.test(line) ? 'k' : '', line]];
    };

    function draw(reveal) {
      const lines = doc.text.split('\n');
      const git = B.marks(doc);
      const heads = new Set(doc.cursors.map(c => B.place(doc, c.h).line));
      while (rows.children.length > lines.length) rows.lastChild.remove();
      lines.forEach((line, i) => {
        let row = rows.children[i];
        if (!row) rows.append(row = el('div', { class: 'row-line' }, el('i'), el('code')));
        const key = doc.name + line;
        if (row.key !== key) {
          row.key = key;
          row.lastChild.replaceChildren(...color(line, doc.name).map(([kind, text]) => (kind ? el('span', { class: `t-${kind}` }, text) : text)));
        }
        row.className = `row-line ${git[i]}${heads.has(i) ? ' here' : ''}${marked === i ? ' mark' : ''}`;
        row.firstChild.textContent = i + 1;
      });
      const longest = lines.reduce((most, line) => Math.max(most, line.length), 0);
      page.style.width = `max(100%, ${gutter + (longest + 4) * cw}px)`;
      page.style.height = `${lines.length * LINE + PAD * 2 + 60}px`;
      const shapes = [];
      const box = (cls, line, col, width) => shapes.push(el('i', { class: cls, style: `transform:translate(${gutter + col * cw}px,${PAD + line * LINE}px);${width === undefined ? '' : `width:${width}px`}` }));
      for (const c of doc.cursors) {
        const a = B.place(doc, B.from(c));
        const b = B.place(doc, B.to(c));
        if (c.a !== c.h) for (let l = a.line; l <= b.line; l++) { const x = l === a.line ? a.col : 0; const end = l === b.line ? b.col : lines[l].length + 1; box('sel', l, x, Math.max(0, end - x) * cw); }
        const h = c.h === B.from(c) ? a : b;
        box('caret', h.line, h.col);
      }
      over.replaceChildren(...shapes);
      const at = B.place(doc, doc.cursors.at(-1).h);
      input.style.transform = `translate(${gutter + at.col * cw}px,${PAD + at.line * LINE}px)`;
      if (reveal) {
        const y = PAD + at.line * LINE;
        const x = gutter + at.col * cw;
        if (y < view.scrollTop + LINE) view.scrollTop = y - LINE; else if (y > view.scrollTop + view.clientHeight - LINE * 2) view.scrollTop = y - view.clientHeight + LINE * 2;
        if (x < view.scrollLeft + gutter) view.scrollLeft = x - gutter - 30; else if (x > view.scrollLeft + view.clientWidth - 40) view.scrollLeft = x - view.clientWidth + 80;
      }
      on.change?.(doc, at);
    }
    const act = changed => { if (changed !== false) draw(true); };

    function open(next) {
      if (doc) doc.scroll = [view.scrollLeft, view.scrollTop];
      doc = next;
      marked = -1;
      draw();
      [view.scrollLeft, view.scrollTop] = doc.scroll;
    }

    // Um caractere-guarda mantém o Backspace do teclado do celular funcionando.
    const guard = () => { input.value = ' '; input.setSelectionRange(1, 1); };
    let composing = false;
    const flush = () => {
      if (composing) return;
      const value = input.value;
      guard();
      if (!value) act(B.erase(doc, -1)); else if (value.length > 1) act(value.slice(1) === '\n' ? B.newline(doc) : B.insert(doc, value.slice(1)));
    };
    input.addEventListener('compositionstart', () => { composing = true; });
    input.addEventListener('compositionend', () => { composing = false; flush(); });
    input.addEventListener('input', flush);
    input.addEventListener('focus', () => { guard(); view.classList.add('focus'); on.touch?.(); });
    input.addEventListener('blur', () => { view.classList.remove('focus'); release = false; });

    const chosen = () => doc.cursors.filter(c => c.a !== c.h).map(c => doc.text.slice(B.from(c), B.to(c))).join('\n');
    for (const type of ['copy', 'cut']) input.addEventListener(type, event => {
      const text = chosen();
      event.preventDefault();
      if (!text) return;
      event.clipboardData.setData('text/plain', text);
      if (type === 'cut') act(B.insert(doc, '', 'cut'));
    });
    input.addEventListener('paste', event => { event.preventDefault(); act(B.insert(doc, event.clipboardData.getData('text/plain').replace(/\r\n?/g, '\n').slice(0, 20000), 'paste')); });

    input.addEventListener('keydown', event => {
      if (event.isComposing) return;
      const { key, shiftKey } = event;
      const ctrl = event.ctrlKey || event.metaKey;
      const lower = key.toLowerCase();
      let done = true;
      if (key === 'Tab') {
        if (release || shiftKey) return;
        act(B.insert(doc, '    '));
      } else if (key === 'Escape') {
        if (doc.cursors.length > 1 || doc.cursors[0].a !== doc.cursors[0].h) { const h = doc.cursors.at(-1).h; doc.cursors = [{ a: h, h }]; draw(); }
        release = true;
        event.preventDefault();
        return;
      } else if (/^(Arrow|Home$|End$)/.test(key)) {
        if (ctrl && event.altKey && /Up|Down/.test(key)) stack(key === 'ArrowUp' ? -1 : 1); else B.move(doc, key, shiftKey, ctrl);
        draw(true);
      } else if (key === 'Enter') act(B.newline(doc));
      else if (key === 'Backspace') act(B.erase(doc, -1));
      else if (key === 'Delete') act(B.erase(doc, 1));
      else if (ctrl && lower === 'a') { doc.cursors = [{ a: 0, h: doc.text.length }]; draw(); } else if (ctrl && lower === 'z') act(B.travel(doc, !shiftKey));
      else if (ctrl && lower === 'y') act(B.travel(doc, false));
      else done = false;
      release = false;
      if (done) event.preventDefault();
    });
    // Ctrl+Alt+seta: soma um cursor na linha de cima ou de baixo.
    function stack(step) {
      const last = doc.cursors.at(-1);
      const { line, col } = B.place(doc, last.h);
      const h = B.offset(doc, line + step, col);
      doc.cursors.push({ a: h, h });
      B.merge(doc);
    }

    // Ponteiro: clique, arraste, duplo clique e Alt+clique para somar cursores.
    const spot = event => {
      const rect = page.getBoundingClientRect();
      const scale = rect.width / page.offsetWidth || 1;
      return B.offset(doc, Math.floor(((event.clientY - rect.top) / scale - PAD) / LINE), Math.round(((event.clientX - rect.left) / scale - gutter) / cw));
    };
    let anchor = null;
    let touchPending = false;
    page.addEventListener('pointerdown', event => {
      if (event.button) return;
      on.touch?.();
      touchPending = event.pointerType === 'touch';
      if (touchPending) return;
      event.preventDefault();
      input.focus({ preventScroll: true });
      const at = spot(event);
      if (event.altKey) { doc.cursors.push({ a: at, h: at }); B.merge(doc); draw(); return; }
      const [a, h] = event.detail === 2 ? B.word(doc.text, at) : event.shiftKey ? [doc.cursors.at(-1).a, at] : [at, at];
      doc.cursors = [{ a, h }];
      anchor = event.detail === 2 ? null : a;
      page.setPointerCapture(event.pointerId);
      draw();
    });
    page.addEventListener('pointermove', event => { if (anchor === null) return; doc.cursors = [{ a: anchor, h: spot(event) }]; draw(); });
    for (const name of ['pointerup', 'pointercancel']) page.addEventListener(name, () => { anchor = null; });
    page.addEventListener('click', event => {
      // Alguns navegadores enviam MouseEvent no clique após um toque.
      if (!touchPending) return;
      touchPending = false;
      const at = spot(event);
      doc.cursors = [{ a: at, h: at }];
      input.focus({ preventScroll: true });
      draw();
    });

    new ResizeObserver(measure).observe(view);
    document.fonts.ready.then(measure);
    return {
      open,
      stack: step => { stack(step); draw(true); },
      draw,
      focus: () => input.focus({ preventScroll: true }),
      get doc() { return doc; },
      mark(line) { marked = line; draw(); if (line >= 0) view.scrollTo({ top: clamp(PAD + line * LINE - view.clientHeight / 2, 0, 1e6), behavior: still ? 'auto' : 'smooth' }); },
      row: line => rows.children[line],
      flash(line) { const row = rows.children[line]; if (row && !still) row.animate([{ backgroundColor: '#4a7a2a' }, { backgroundColor: 'transparent' }], { duration: 1400, easing: 'ease-out' }); },
    };
  };
})();
