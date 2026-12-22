const puppeteer = require('puppeteer-core');
(async () => {
  const browser = await puppeteer.connect({ browserURL: 'http://127.0.0.1:9333', defaultViewport: {width:1280,height:720} });
  const ctx = (await browser.browserContexts())[0];
  const pages = await ctx.pages();
  const page = pages[0] || await ctx.newPage();
  await page.goto('about:blank', {waitUntil:'load'});
  await page.setContent('<div id="test">hello</div>');
  console.log('frame url:', page.mainFrame().url());
  console.log('content includes test:', (await page.content()).includes('id="test"'));
  try {
    const t = await page.$eval('#test', el => el.textContent);
    console.log('$eval #test =>', t);
  } catch(e) { console.log('$eval FAILED:', e.message); }
  // try in main world directly
  const r = await page.evaluate(() => document.querySelector('#test')?.textContent ?? 'NULL');
  console.log('page.evaluate querySelector =>', r);
  await browser.disconnect();
})().catch(e => { console.error(e); process.exit(1); });
