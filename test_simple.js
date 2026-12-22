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
    return typeof Image;
  });
  console.log('Console errors:', errors);
  console.log('Image type:', result);
  await browser.close();
  process.exit(errors.some(e => e.includes('Image is not defined')) ? 1 : 0);
})();