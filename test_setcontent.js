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
  let count = await page.$$eval('.item', els => els.length);
  console.log('.item count after goto:', count);
  
  // Now setContent
  await page.setContent('<div id="test">hello</div><span class="item">1</span><span class="item">2</span>');
  console.log('After setContent');
  count = await page.$$eval('.item', els => els.length);
  console.log('.item count after setContent:', count);
  
  const text = await page.$eval('#test', el => el.textContent);
  console.log('#test text:', text);
  
  // Check document.childNodes
  const childNodes = await page.evaluate(() => document.childNodes.length);
  console.log('document.childNodes.length:', childNodes);
  
  // Check document.documentElement
  const docEl = await page.evaluate(() => document.documentElement ? document.documentElement.outerHTML.slice(0, 200) : 'null');
  console.log('document.documentElement:', docEl);
  
  await browser.close();
})().catch(e => console.error('FATAL:', e));
