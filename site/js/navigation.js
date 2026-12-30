// Os dois menus compartilham o fechamento por Escape, foco e clique fora.
(() => {
  const { $, $$ } = Koda;
  const language = $('#idioma');
  const sections = $('.nav-toggle');
  const options = $$('[data-lang]');
  let active = null;

  function close(restoreFocus = false) {
    if (!active) return;
    const button = active;
    active = null;
    button.setAttribute('aria-expanded', 'false');
    $('#languages').hidden = true;
    if (restoreFocus) button.focus({ preventScroll: true });
  }

  function toggle(button) {
    const wasOpen = button === active;
    close();
    if (wasOpen) return;
    active = button;
    button.setAttribute('aria-expanded', 'true');
    if (button === language) $('#languages').hidden = false;
    const panel = document.getElementById(button.getAttribute('aria-controls'));
    $('[aria-pressed=true], a', panel).focus({ preventScroll: true });
  }

  language.onclick = () => toggle(language);
  sections.onclick = () => toggle(sections);
  $('#sections').addEventListener('click', () => close());
  matchMedia('(max-width:820px)').addEventListener('change', () => close());
  document.addEventListener('keydown', event => {
    if (event.key === 'Escape') close(true);
  });
  function dismiss(event) {
    if (!active || active.contains(event.target)) return;
    const panel = document.getElementById(active.getAttribute('aria-controls'));
    if (!panel.contains(event.target)) close();
  }
  document.addEventListener('pointerdown', dismiss);
  document.addEventListener('focusin', dismiss);

  Koda.onLang(lang => {
    $('span', language).textContent = lang.toUpperCase();
    for (const item of options) item.setAttribute('aria-pressed', String(item.dataset.lang === lang));
  });
  for (const item of options) item.onclick = () => {
    close(true);
    const lang = item.dataset.lang;
    if (lang === Koda.lang) return;
    Koda.setLang(lang);
    const url = new URL(location.href);
    if (url.searchParams.has('lang') && url.protocol !== 'file:') {
      url.searchParams.set('lang', lang);
      history.replaceState(history.state, '', url);
    }
    if (!Koda.still) {
      $('.globe', language).animate([{ transform: 'rotateY(0)' }, { transform: 'rotateY(360deg)' }], { duration: 520, easing: 'ease-out' });
      $('span', language).animate([{ opacity: 0, transform: 'translateY(6px)' }, { opacity: 1, transform: 'none' }], { duration: 230 });
    }
  };
})();
