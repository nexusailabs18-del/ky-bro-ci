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
  
  // Check document content after goto
  const content1 = await page.content();
  console.log('Content after goto (first 200 chars):', content1.slice(0, 200));
  
  // Now setContent
  await page.setContent('<div id="test">hello</div><span class="item">1</span><span class="item">2</span>');
  console.log('After setContent');
  
  // Check document content after setContent
  const content2 = await page.content();
  console.log('Content after setContent (first 500 chars):', content2.slice(0, 500));
  
  const count = await page.$$eval('.item', els => els.length);
  console.log('.item count after setContent:', count);
  
  await browser.close();
})().catch(e => console.error('FATAL:', e));
