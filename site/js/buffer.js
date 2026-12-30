// Texto do editor da página: cursores por posição, edição em todos eles e desfazer. Sem tela.
(() => {
  const FILES = [
    ['src/config.rs', Koda.FILE.join('\n')],
    ['src/main.rs', [
      'mod config;',
      '',
      'use std::{io, path::Path};',
      '',
      'fn main() -> io::Result<()> {',
      '    let path = Path::new("settings.toml");',
      '    let config = config::open(path)?;',
      '',
      '    println!("theme: {}", config.theme);',
      '    println!("tab: {}", config.tab_width);',
      '    Ok(())',
      '}',
    ].join('\n')],
    ['Cargo.toml', ['[package]', 'name = "demo-app"', 'version = "0.1.0"', 'edition = "2024"', '', '[dependencies]'].join('\n')],
    ['README.md', Koda.lang === 'pt' ? ['# demo-app', '', 'Projeto de exemplo desta página.', 'Mude o que quiser: nada sai do seu navegador.'] : ['# demo-app', '', 'Sample project for this page.', 'Change anything: nothing leaves your browser.'].join('\n')],
  ];

  function create(name, text) {
    return { name, text, base: text, saved: text, cursors: [{ a: 0, h: 0 }], past: [], next: [], stamp: 0, scroll: [0, 0] };
  }
  const from = c => Math.min(c.a, c.h);
  const to = c => Math.max(c.a, c.h);
  const lineStart = (text, at) => text.lastIndexOf('\n', at - 1) + 1;
  const lineEnd = (text, at) => { const end = text.indexOf('\n', at); return end < 0 ? text.length : end; };
  const WORD = /[\p{L}\p{N}_]/u;

  function place(doc, at) {
    const start = lineStart(doc.text, at);
    let line = 0;
    for (let i = doc.text.indexOf('\n'); i >= 0 && i < start; i = doc.text.indexOf('\n', i + 1)) line++;
    return { line, col: at - start };
  }
  function offset(doc, line, col) {
    const lines = doc.text.split('\n');
    line = Math.max(0, Math.min(lines.length - 1, line));
    let at = 0;
    for (let i = 0; i < line; i++) at += lines[i].length + 1;
    return at + Math.max(0, Math.min(lines[line].length, col));
  }
  // Cursores iguais ou sobrepostos viram um só.
  function merge(doc) {
    const list = doc.cursors.map((c, i) => ({ ...c, main: i === doc.cursors.length - 1 })).sort((x, y) => from(x) - from(y));
    const out = [];
    for (const c of list) {
      const last = out.at(-1);
      if (last && (from(c) < to(last) || (from(c) === to(last) && (from(c) === to(c) || from(last) === to(last))))) {
        const [a, b] = [from(last), Math.max(to(last), to(c))];
        Object.assign(last, last.h >= last.a ? { a, h: b } : { a: b, h: a }, { main: last.main || c.main });
      } else out.push(c);
    }
    doc.cursors = out.map(({ a, h }) => ({ a, h }));
  }
  const shot = doc => ({ text: doc.text, cursors: doc.cursors.map(c => ({ ...c })) });
  function remember(doc, kind) {
    const now = performance.now();
    if (!(kind === 'type' && doc.kind === 'type' && now - doc.stamp < 700)) doc.past.push(shot(doc));
    if (doc.past.length > 200) doc.past.shift();
    Object.assign(doc, { next: [], kind, stamp: now });
  }
  // pick(cursor) devolve [início, fim, texto novo] para cada cursor.
  function edit(doc, pick, kind = 'edit') {
    const changes = doc.cursors.map(pick);
    if (changes.every(([a, b, text]) => a === b && !text)) return false;
    remember(doc, kind);
    let shift = 0;
    let text = doc.text;
    doc.cursors = changes.map(([a, b, value]) => {
      text = text.slice(0, a + shift) + value + text.slice(b + shift);
      const at = a + shift + value.length;
      shift += value.length - (b - a);
      return { a: at, h: at };
    });
    doc.text = text;
    merge(doc);
    return true;
  }
  const insert = (doc, value, kind = 'type') => edit(doc, c => [from(c), to(c), value], kind);
  const newline = doc => edit(doc, c => {
    const head = doc.text.slice(lineStart(doc.text, from(c)), from(c));
    const deeper = /[{(\[]\s*$/.test(head) ? '    ' : '';
    return [from(c), to(c), `\n${head.match(/^ */)[0]}${deeper}`];
  });
  function erase(doc, step) {
    return edit(doc, c => {
      if (c.a !== c.h) return [from(c), to(c), ''];
      if (step > 0) return [c.h, Math.min(doc.text.length, c.h + 1), ''];
      const head = doc.text.slice(lineStart(doc.text, c.h), c.h);
      const back = head && /^ +$/.test(head) ? (head.length % 4 || 4) : 1;
      return [Math.max(0, c.h - back), c.h, ''];
    }, 'erase');
  }
  function travel(doc, back) {
    const source = back ? doc.past : doc.next;
    const target = back ? doc.next : doc.past;
    if (!source.length) return false;
    target.push(shot(doc));
    Object.assign(doc, source.pop(), { kind: null });
    return true;
  }
  function move(doc, key, keep, word) {
    doc.cursors = doc.cursors.map(c => {
      let h = c.h;
      const { line, col } = place(doc, h);
      const has = c.a !== c.h && !keep;
      if (key === 'ArrowLeft') h = has ? from(c) : word ? jump(doc.text, h, -1) : Math.max(0, h - 1);
      else if (key === 'ArrowRight') h = has ? to(c) : word ? jump(doc.text, h, 1) : Math.min(doc.text.length, h + 1);
      else if (key === 'ArrowUp') h = line ? offset(doc, line - 1, c.col ?? col) : 0;
      else if (key === 'ArrowDown') h = lineEnd(doc.text, h) < doc.text.length ? offset(doc, line + 1, c.col ?? col) : doc.text.length;
      else if (key === 'Home') { const s = lineStart(doc.text, h); const ink = s + doc.text.slice(s, lineEnd(doc.text, h)).match(/^ */)[0].length; h = h === ink ? s : ink; }
      else if (key === 'End') h = lineEnd(doc.text, h);
      const next = { a: keep ? c.a : h, h };
      if (key === 'ArrowUp' || key === 'ArrowDown') next.col = c.col ?? col;
      return next;
    });
    const columns = doc.cursors.map(c => c.col);
    const before = doc.cursors.length;
    merge(doc);
    if (doc.cursors.length === before) doc.cursors.forEach((c, i) => { if (columns[i] !== undefined) c.col = columns[i]; });
  }
  function jump(text, at, step) {
    const look = i => text[step < 0 ? i - 1 : i];
    while (look(at) && !WORD.test(look(at))) at += step;
    while (look(at) && WORD.test(look(at))) at += step;
    return at;
  }
  function word(text, at) {
    let [a, b] = [at, at];
    while (a > 0 && WORD.test(text[a - 1])) a--;
    while (b < text.length && WORD.test(text[b])) b++;
    return [a, b];
  }
  // Marca do Git por linha: nova, alterada ou nada. Compara com o texto original.
  function marks(doc) {
    const now = doc.text.split('\n');
    const old = doc.base.split('\n');
    if (doc.text === doc.base) return now.map(() => '');
    const grid = Array.from({ length: now.length + 1 }, () => new Uint16Array(old.length + 1));
    for (let i = now.length - 1; i >= 0; i--) for (let j = old.length - 1; j >= 0; j--) grid[i][j] = now[i] === old[j] ? grid[i + 1][j + 1] + 1 : Math.max(grid[i + 1][j], grid[i][j + 1]);
    const out = [];
    let gone = 0;
    for (let i = 0, j = 0; i < now.length;) {
      if (j < old.length && now[i] === old[j]) { out.push(''); i++; j++; gone = 0; } else if (j < old.length && grid[i][j + 1] >= grid[i + 1][j]) { gone++; j++; } else { out.push(gone > 0 ? 'mod' : 'add'); gone--; i++; }
    }
    return out;
  }

  Koda.buffer = { FILES, create, from, to, place, offset, merge, insert, newline, erase, edit, travel, move, word, marks, remember };
})();
