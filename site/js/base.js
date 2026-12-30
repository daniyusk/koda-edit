// Utilidades compartilhadas. Um único relógio de animação, que dorme quando nada muda.
window.Koda = (() => {
  const media = matchMedia('(prefers-reduced-motion: reduce)');
  const $ = (sel, root = document) => root.querySelector(sel);
  const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];
  const clamp = (v, a = 0, b = 1) => Math.min(b, Math.max(a, v));
  const lerp = (a, b, t) => a + (b - a) * t;
  const range = (v, a, b) => clamp((v - a) / (b - a));
  const easeInOut = t => (t < .5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2);
  const easeOut = t => 1 - Math.pow(1 - t, 4);

  // Cada tarefa devolve true enquanto precisa de outro quadro.
  const tasks = new Set();
  let frame = 0;
  let last = 0;
  function tick(now) {
    const dt = clamp(now - last || 16, 1, 50);
    last = now;
    // frame continua ocupado aqui: uma tarefa pode iniciar outra sem agendar um segundo quadro.
    for (const task of [...tasks]) if (!task(now, dt)) tasks.delete(task);
    frame = tasks.size ? requestAnimationFrame(tick) : 0;
  }
  function run(task) {
    tasks.add(task);
    if (!frame) {
      last = performance.now();
      frame = requestAnimationFrame(tick);
    }
  }

  // Dois idiomas: L guarda o par, t devolve o texto atual e setLang troca o que já está na tela.
  class Pair { constructor(pt, en) { this.pt = pt; this.en = en; } }
  const L = (pt, en) => new Pair(pt, en);
  const store = { get() { try { return localStorage.getItem('koda-lang'); } catch { return null; } }, set(v) { try { localStorage.setItem('koda-lang', v); } catch { /* sem armazenamento */ } } };
  const wish = new URLSearchParams(location.search).get('lang') || store.get() || navigator.language;
  let lang = /^pt/i.test(wish) ? 'pt' : 'en';
  const t = value => (value instanceof Pair ? value[lang] : value);
  const num = value => value.toLocaleString(lang === 'pt' ? 'pt-BR' : 'en-US');
  const heard = [];
  function applyLang() {
    const root = document.documentElement;
    root.lang = lang === 'pt' ? 'pt-BR' : 'en';
    for (const node of $$('[data-en]')) { node.pt ??= node.innerHTML; node.innerHTML = lang === 'pt' ? node.pt : node.dataset.en; }
    for (const node of $$('[data-en-label]')) { node.ptLabel ??= node.getAttribute('aria-label'); node.setAttribute('aria-label', lang === 'pt' ? node.ptLabel : node.dataset.enLabel); }
    const walk = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT | NodeFilter.SHOW_ELEMENT);
    while (walk.nextNode()) {
      const node = walk.currentNode;
      if (node.pair) node.nodeValue = t(node.pair);
      if (node.pairs) for (const [key, value] of node.pairs) node.setAttribute(key, t(value));
    }
    for (const call of heard) call(lang);
  }
  function setLang(next) { lang = next; store.set(next); applyLang(); }

  function el(tag, props = {}, ...children) {
    const node = document.createElement(tag);
    for (const [key, value] of Object.entries(props)) {
      if (key === 'class') node.className = value;
      else if (key.startsWith('on')) node.addEventListener(key.slice(2), value);
      else if (value === true) node.setAttribute(key, '');
      else if (value !== false && value != null) { if (value instanceof Pair) (node.pairs ??= []).push([key, value]); node.setAttribute(key, t(value)); }
    }
    node.append(...children.flat().filter(child => child != null).map(child => {
      if (!(child instanceof Pair)) return child;
      const text = document.createTextNode(t(child));
      text.pair = child;
      return text;
    }));
    return node;
  }

  // Avisa ao entrar e sair da tela.
  function seen(node, callback, options = {}) {
    const observer = new IntersectionObserver(entries => {
      for (const entry of entries) callback(entry.isIntersecting, entry);
    }, options);
    observer.observe(node);
    return observer;
  }

  // Cena presa à tela: o desenho é função da rolagem, então descer e subir percorrem o mesmo caminho.
  // paint(p, fim, dt, parado) recebe o progresso e devolve true se ainda precisar de quadros.
  function scene(section, paint, { tail = 0 } = {}) {
    if (media.matches) return { seek() {}, wake() {} };
    let aim = 0;
    let end = 0;
    let p = -1;
    let visible = false;
    const read = () => {
      const rect = section.getBoundingClientRect();
      const room = rect.height - innerHeight * (1 + tail);
      aim = clamp(-rect.top / room);
      end = tail ? clamp((-rect.top - room) / (innerHeight * tail)) : 0;
      wake();
    };
    const step = (now, dt) => {
      p = p < 0 || Math.abs(aim - p) < .00015 ? aim : lerp(p, aim, 1 - Math.exp(-dt / 85));
      const more = paint(p, end, dt, p === aim);
      return visible && (more || p !== aim);
    };
    const wake = () => { if (visible) run(step); };
    seen(section, on => { visible = on; if (on) read(); }, { rootMargin: '10% 0px' });
    addEventListener('scroll', () => { if (visible) read(); }, { passive: true });
    new ResizeObserver(read).observe(section.firstElementChild);
    const top = q => section.getBoundingClientRect().top + scrollY + q * (section.offsetHeight - innerHeight * (1 + tail));
    return { wake, seek: (q, smooth = true) => scrollTo({ top: top(q), behavior: smooth ? 'smooth' : 'instant' }) };
  }
  // Aparece entre a e b, some entre c e d. Fora disso, sai do foco do teclado.
  function fade(node, p, [a, b, c = 2, d = 3], rise = 28) {
    const on = Math.min(easeOut(range(p, a, b)), 1 - range(p, c, d));
    node.style.opacity = on.toFixed(3);
    node.style.transform = `translate3d(0,${((p < b ? 1 - on : on - 1) * rise).toFixed(1)}px,0)`;
    node.style.visibility = on > .01 ? 'visible' : 'hidden';
    return on;
  }

  const icon = (name, cls = '') => {
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    svg.setAttribute('class', `i ${cls}`);
    svg.setAttribute('aria-hidden', 'true');
    const use = document.createElementNS('http://www.w3.org/2000/svg', 'use');
    use.setAttribute('href', `#i-${name}`);
    svg.append(use);
    return svg;
  };

  // Realce simples de Rust, suficiente para os trechos do site.
  const RUST = /(\/\/.*)|("[^"]*")|\b(use|pub|struct|fn|let|mut|if|else|match|return|impl|for|in|self)\b|\b([A-Z]\w*|u8|u32|usize|bool)\b|\b(\w+)(?=\()|(\b\d[\d_]*\b)/g;
  const KIND = ['', 'c', 's', 'k', 't', 'f', 'n'];
  function rust(line) {
    const out = [];
    let at = 0;
    for (const m of line.matchAll(RUST)) {
      if (m.index > at) out.push(['', line.slice(at, m.index)]);
      out.push([KIND[m.findIndex((g, i) => i > 0 && g !== undefined)], m[0]]);
      at = m.index + m[0].length;
    }
    if (at < line.length) out.push(['', line.slice(at)]);
    return out;
  }
  const paint = (line, into) => {
    into.replaceChildren(...rust(line).map(([kind, text]) => (kind ? el('span', { class: `t-${kind}` }, text) : text)));
    return into;
  };

  const FILE = [
    'use std::{fs, io, path::Path};',
    '',
    'pub struct Config {',
    '    pub theme: String,',
    '    pub tab_width: u8,',
    '}',
    '',
    'fn load(path: &Path) -> io::Result<String> {',
    '    Ok(fs::read_to_string(path).unwrap())',
    '}',
    '',
    'pub fn open(path: &Path) -> io::Result<Config> {',
    '    let text = load(path)?;',
    '    Config::parse(&text)',
    '}',
  ];

  return { $, $$, clamp, lerp, range, easeInOut, easeOut, run, el, seen, icon, rust, paint, FILE, L, t, num, scene, fade, applyLang, setLang, onLang: call => heard.push(call), get lang() { return lang; }, get still() { return media.matches; }, media };
})();
document.documentElement.classList.add('js');
