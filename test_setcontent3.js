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
  
  // Check if loadIntoDocument exists
  const hasFunc = await page.evaluate(() => typeof globalThis.__kyvelix_load_document);
  console.log('__kyvelix_load_document type:', hasFunc);
  
  // Now setContent
  await page.setContent('<div id="test">hello</div><span class="item">1</span><span class="item">2</span>');
  console.log('After setContent');
  
  // Check if debug globals were set
  const debug = await page.evaluate(() => ({
    callCount: globalThis.__kyLoadIntoDocumentCallCount,
    lastHtml: globalThis.__kyLoadIntoDocumentLastHtml,
    fragCount: globalThis.__kyLoadIntoDocumentLastFragCount,
    fragChildren: globalThis.__kyLoadIntoDocumentLastFragChildren
  }));
  console.log('Debug:', JSON.stringify(debug, null, 2));
  
  const count = await page.$$eval('.item', els => els.length);
  console.log('.item count after setContent:', count);
  
  const text = await page.$eval('#test', el => el.textContent);
  console.log('#test text:', text);
  
  await browser.close();
})().catch(e => console.error('FATAL:', e));
