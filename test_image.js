const { chromium } = require('playwright');
(async () => {
  const browser = await chromium.connectOverCDP('http://localhost:9777');
  const page = await browser.newPage();
  const errors = [];
  page.on('console', msg => {
    if (msg.type() === 'error') errors.push(msg.text());
  });
  await page.goto('https://www.wikipedia.org', { waitUntil: 'load', timeout: 30000 });
  await page.waitForTimeout(3000);
  const result = await page.evaluate(() => {
    // Test Image constructor
    const img = new Image();
    img.src = 'https://www.wikipedia.org/static/images/icons/wikipedia.png';
    return new Promise((resolve) => {
      img.onload = () => resolve({
        hasImageConstructor: typeof Image === 'function',
        naturalWidth: img.naturalWidth,
        naturalHeight: img.naturalHeight,
        complete: img.complete
      });
      img.onerror = () => resolve({ error: 'load failed' });
      setTimeout(() => resolve({ timeout: true }), 5000);
    });
  });
  console.log('Console errors:', errors);
  console.log('Image test:', result);
  await browser.close();
  process.exit(errors.some(e => e.includes('Image is not defined')) ? 1 : 0);
})();