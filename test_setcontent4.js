const puppeteer = require('puppeteer-core');

(async () => {
  const browser = await puppeteer.connect({
    browserURL: 'http://127.0.0.1:9333',
    defaultViewport: { width: 1280, height: 720 }
  });
  
  const pages = await browser.pages();
  const page = pages[0] || await browser.newPage();
  
  // First, navigate to example.com
  await page.goto('http://example.com', { waitUntil: 'load' });
  console.log('After goto example.com');
  
  // Check __kyIsFrameRealm
  const isFrameRealm = await page.evaluate(() => globalThis.__kyIsFrameRealm);
  console.log('__kyIsFrameRealm after goto:', isFrameRealm);
  
  // Now setContent
  await page.setContent('<div id="test">hello</div><span class="item">1</span><span class="item">2</span>');
  console.log('After setContent');
  
  // Check __kyIsFrameRealm again
  const isFrameRealm2 = await page.evaluate(() => globalThis.__kyIsFrameRealm);
  console.log('__kyIsFrameRealm after setContent:', isFrameRealm2);
  
  const count = await page.$$eval('.item', els => els.length);
  console.log('.item count after setContent:', count);
  
  await browser.close();
})().catch(e => console.error('FATAL:', e));
