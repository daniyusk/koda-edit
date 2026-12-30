const { test, expect } = require('@playwright/test');

const pageErrors = new WeakMap();

test.beforeEach(async ({ page }) => {
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  page.on('request', request => {
    if (new URL(request.url()).hostname !== '127.0.0.1') errors.push(request.url());
  });
  page.on('response', response => {
    if (!response.ok() && response.status() !== 304) errors.push(response.url());
  });
  pageErrors.set(page, errors);
});

test.afterEach(async ({ page }) => {
  expect(pageErrors.get(page)).toEqual([]);
});

async function visit(page, lang = 'pt') {
  await page.goto('/?lang=' + lang);
  await page.evaluate(() => document.fonts.ready);
  await expect(page.locator('html')).toHaveAttribute('lang', lang === 'pt' ? 'pt-BR' : 'en');
}

async function chooseLanguage(page, lang) {
  await page.locator('#idioma').click();
  await page.locator('[data-lang=' + lang + ']').click();
  await expect(page.locator('#languages')).toBeHidden();
  await expect(page.locator('#idioma')).toHaveText(lang.toUpperCase());
}

async function scrollScene(page, selector, progress, tail = 0) {
  await page.locator(selector).evaluate((section, [p, tail]) => {
    const top = section.getBoundingClientRect().top + scrollY;
    const room = section.offsetHeight - innerHeight * (1 + tail);
    scrollTo({ top: top + room * p, behavior: 'instant' });
  }, [progress, tail]);
}

test('scrolling alone never sends the message, including on the way back', async ({ page }) => {
  await visit(page);
  const review = page.locator('.p-review');
  const send = review.getByRole('button', { name: 'Enviar' });
  await scrollScene(page, '#privacidade', .89);
  await expect(send).toBeInViewport({ ratio: .999 });
  await expect(page.locator('.p-tells')).toHaveCSS('opacity', '0');
  await expect(review).toHaveCSS('opacity', '1');
  await send.click();
  await expect(page.locator('.p-tells')).toHaveCSS('opacity', '1');
  await expect(review).toBeHidden();
  await scrollScene(page, '#privacidade', .33);
  await expect(page.locator('.p-model.cloud')).toHaveCSS('opacity', '0');
  await scrollScene(page, '#privacidade', .89);
  await expect(send).toBeVisible();
  await expect(review).toHaveCSS('opacity', '1');
  await expect(page.locator('.p-tells')).toHaveCSS('opacity', '0');
});

test('switch language, edit two lines, undo, open files and run tests', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await visit(page);
  await page.locator('[data-tour=cursores]').click();
  await expect(page.locator('.row-line').filter({ hasText: 'pub(crate)' })).toHaveCount(2);
  await chooseLanguage(page, 'en');
  await expect(page.locator('.ws-count')).toHaveText('2 cursors');
  await expect(page.locator('.ws-close').first()).toHaveAccessibleName('Close config.rs');
  const editor = page.locator('.ed-input');
  await editor.focus();
  await page.keyboard.press('Control+z');
  await expect(page.locator('.ed-rows')).not.toContainText('pub(crate)');
  await page.keyboard.press('Control+p');
  await page.getByRole('combobox').fill('readme');
  await page.getByRole('combobox').press('Enter');
  await expect(page.locator('.ed-rows')).toContainText('Sample project');
  await page.locator('[data-tour=terminal]').click();
  await expect(page.locator('.ws-out')).toContainText('2 passed; 1 failed');
  await page.locator('.ws-term input').fill('ls');
  await page.locator('.ws-term input').press('Enter');
  await expect(page.locator('.ws-out')).toContainText('README.md');
});

test('agent requests read and write access, applies and undoes the edit', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await visit(page, 'en');
  const run = page.locator('[data-tour=agente]');
  const gate = page.locator('.gate.open');
  const code = page.locator('.ed-rows');
  await run.click();
  await gate.getByText('Deny').click();
  await expect(page.locator('.log')).toContainText('Request denied');
  await run.click();
  await gate.getByText('Allow').click();
  await expect(gate).toContainText('Write to src/config.rs?');
  await expect(code).toContainText('.unwrap()');
  await gate.getByText('Apply').click();
  await expect(code).not.toContainText('.unwrap()');
  await page.locator('.offer').getByText('Undo').click();
  await expect(code).toContainText('.unwrap()');
});

test('settings follow scroll and keyboard, split screen responds to input', async ({ page }) => {
  await visit(page);
  await scrollScene(page, '#jeito', .68);
  await expect(page.locator('.mini')).toHaveClass(/w-fixed bare/);
  await scrollScene(page, '#jeito', .3);
  await expect(page.locator('.mini')).toHaveClass(/h-top w-fit$/);
  await page.locator('.flip').first().click();
  await expect(page.locator('.mini-tree')).toContainText('Explorer');
  const grip = page.getByRole('separator');
  const width = Number(await grip.getAttribute('aria-valuenow'));
  await grip.press('ArrowLeft');
  await expect(grip).toHaveAttribute('aria-valuenow', String(width - 24));
  await scrollScene(page, '#silencio', .73, 1);
  const slider = page.locator('#versus input');
  await expect(slider).toBeVisible();
  await slider.press('End');
  await expect(page.locator('.tui')).toHaveCSS('clip-path', /inset\(0(px|%) 0(px|%) 0(px|%) 100%\)/);
  await slider.press('Home');
  await expect(slider).toHaveValue('0');
});

test('focus the editor and type with touch or mouse', async ({ page, browserName }) => {
  const action = browserName === 'firefox' ? 'click' : 'tap';
  await visit(page, 'en');
  if (action === 'tap') await page.locator('.ws-views button').first().tap();
  await page.locator('.row-line').first()[action]({ position: { x: 65, y: 12 } });
  await expect(page.locator('.ed-input')).toBeFocused();
  await page.keyboard.insertText('Hello');
  await expect(page.locator('.row-line').first()).toContainText('Hello');
});

test('Portuguese and English fit short, narrow and wide screens', async ({ page }) => {
  await visit(page);
  for (const [width, height] of [[320, 568], [375, 667], [844, 390], [768, 1024], [1440, 900]]) {
    await page.setViewportSize({ width, height });
    for (const lang of ['en', 'pt-BR']) {
      await chooseLanguage(page, lang.slice(0, 2));
      await expect(page.locator('html')).toHaveAttribute('lang', lang);
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
      expect(overflow, lang + ' at ' + width).toBeLessThanOrEqual(0);
      await expect(page.locator('.nav-end a')).toBeInViewport({ ratio: .999 });
    }
  }
});

test('landscape and reduced motion keep an interactive privacy example', async ({ page }) => {
  await page.setViewportSize({ width: 844, height: 390 });
  await visit(page);
  const send = page.locator('.p-review button');
  await expect(page.locator('.p-tells')).toBeHidden();
  await send.click();
  await expect(page.locator('.p-tells')).toBeVisible();
  await send.click();
  await expect(page.locator('.p-tells')).toBeHidden();
  await page.setViewportSize({ width: 390, height: 844 });
  await scrollScene(page, '#privacidade', .67);
  await expect(send).toBeInViewport({ ratio: .999 });
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await visit(page, 'en');
  await expect(send).toHaveText('Send');
  await send.click();
  await expect(page.locator('.p-tells')).toBeVisible();
});

test('the agent never applies an outdated proposal', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await visit(page, 'en');
  await page.locator('[data-tour=agente]').click();
  const gate = page.locator('.gate.open');
  await gate.getByText('Allow').click();
  await expect(gate).toContainText('Write to src/config.rs?');
  const views = page.locator('.ws-views button');
  if (await views.first().isVisible()) {
    await views.first().tap();
    await page.locator('.row-line').first().tap({ position: { x: 65, y: 12 } });
  }
  const editor = page.locator('.ed-input');
  await editor.press('Control+a');
  await page.keyboard.insertText('custom code');
  await expect(page.locator('.ed-rows')).toHaveText('1custom code');
  if (await views.last().isVisible()) await views.last().click();
  await gate.getByText('Apply').click();
  await expect(page.locator('.log')).toContainText('Ask for a new review');
  await expect(page.locator('.row-line code')).toHaveText('custom code');
});

test('keyboard and pointer can dismiss the language picker', async ({ page }) => {
  await visit(page);
  const button = page.locator('#idioma');
  await button.press('Enter');
  await expect(page.locator('[data-lang=pt]')).toBeFocused();
  await page.keyboard.press('Escape');
  await expect(button).toBeFocused();
  await button.click();
  await page.mouse.click(6, 200);
  await expect(button).toHaveAttribute('aria-expanded', 'false');
  await chooseLanguage(page, 'en');
  await page.reload();
  await expect(page.locator('html')).toHaveAttribute('lang', 'en');
  await page.setViewportSize({ width: 375, height: 700 });
  await page.locator('.nav-toggle').click();
  await page.locator('#sections a').first().click();
  await expect(page.locator('#sections')).toBeHidden();
  await expect(page).toHaveURL(/#experimente$/);
});

test('pinned title clears both the fixed header and the editor', async ({ page }) => {
  await visit(page);
  for (const [width, height] of [[1680, 760], [1024, 768], [844, 390], [390, 844], [320, 568]]) {
    await page.setViewportSize({ width, height });
    await scrollScene(page, '#topo', .98);
    await expect(page.locator('.stage-copy')).toHaveCSS('opacity', '1');
    const header = await page.locator('.nav').boundingBox();
    const title = await page.locator('.stage-copy h2').boundingBox();
    const copy = await page.locator('.stage-copy p').boundingBox();
    const editor = await page.locator('.shell').boundingBox();
    expect(title.y).toBeGreaterThan(header.y + header.height);
    expect(editor.y).toBeGreaterThan(header.y + header.height);
    expect(editor.y + editor.height).toBeLessThanOrEqual(height);
    expect(await page.locator('.stage-copy h2').evaluate(node => node.scrollWidth <= node.clientWidth)).toBe(true);
    expect(copy.x + copy.width < editor.x || copy.y + copy.height < editor.y).toBe(true);
  }
});

test('the wide sidebar, equal tabs, code and settings fit in the pinned preview', async ({ page }) => {
  await visit(page);
  for (const [width, height] of [[1680, 760], [1280, 720], [768, 1024], [844, 390], [390, 844], [320, 568]]) {
    await page.setViewportSize({ width, height });
    await scrollScene(page, '#jeito', .8);
    await expect(page.locator('.mini')).toHaveClass(/h-bottom w-fixed bare/);
    await expect(page.locator('.mini-tree strong')).toHaveText('Explorer');
    await expect(page.locator('.mini-toml')).toHaveText('language = "en"');
    await expect(page.locator('.mini')).toBeInViewport({ ratio: .999 });
    const code = page.locator('.mini-code:visible');
    if (width >= 1280) await expect(code.locator('.ln')).toHaveCount(15);
    await expect(code.locator('.ln:visible').last()).toHaveText('}');
    await expect.poll(() => page.locator('.mini').evaluate(mini => {
      const footer = mini.querySelector('.mini-status').getBoundingClientRect();
      const rows = mini.querySelectorAll('.mini-code .ln, .mini-tabs > div, .mini-tree > *');
      return [...rows].filter(row => row.offsetWidth && (
        row.scrollWidth > row.clientWidth + 1 ||
        row.getBoundingClientRect().bottom > footer.top + 1
      )).map(row => row.textContent);
    }), { message: 'Clipped preview content at ' + width }).toEqual([]);
    const copy = await page.locator('.tune-say').boundingBox();
    const menu = await page.locator('.nav').boundingBox();
    expect(copy.y + await page.locator('.tune-say').evaluate(node => parseFloat(getComputedStyle(node).paddingTop)))
      .toBeGreaterThan(menu.y + menu.height);
  }
});

test('scroll draws the pulse and retraces it without a button', async ({ page }) => {
  await visit(page, 'en');
  await expect(page.locator('.quiet-text button')).toHaveCount(0);
  const pulse = page.locator('.pulse');
  const beam = page.locator('.beam');
  const move = progress => scrollScene(page, '#silencio', progress, 1);
  const centerAmplitude = () => pulse.evaluate(canvas => {
    const { width, height } = canvas;
    const x = Math.floor(width * .45);
    const y = Math.floor(height * .4);
    const w = Math.floor(width * .1);
    const pixels = canvas.getContext('2d').getImageData(x, y, w, Math.floor(height * .2));
    let peak = 0;
    for (let i = 3; i < pixels.data.length; i += 4) {
      if (pixels.data[i] > 128) peak = Math.max(peak, Math.abs(y + Math.floor(i / (4 * w)) - height / 2));
    }
    return peak / height;
  });

  await move(.21);
  await expect(page.locator('.quiet-text')).toHaveCSS('opacity', '1');
  await expect(pulse).toBeHidden();
  await expect(beam).toHaveCSS('opacity', '1');
  await move(.335);
  await expect(pulse).toBeVisible();
  await expect.poll(centerAmplitude).toBeGreaterThan(.05);
  await move(.455);
  await expect(pulse).toBeHidden();
  await move(.335);
  await expect(pulse).toBeVisible();
  await expect.poll(centerAmplitude).toBeGreaterThan(.05);
  await move(.21);
  await expect(pulse).toBeHidden();
  await expect(beam).toHaveCSS('opacity', '1');
});

test('reduced motion keeps a static traffic divider', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await visit(page);
  await expect(page.locator('.quiet-text')).toContainText('Sem telemetria');
  await expect(page.locator('.quiet-low')).toHaveCSS('border-top-width', '5px');
  await expect(page.locator('.pulse')).toBeHidden();
  await expect(page.locator('.quiet-text button')).toHaveCount(0);
});
