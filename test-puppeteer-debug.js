const puppeteer = require('puppeteer-core');

(async () => {
  const browser = await puppeteer.connect({
    browserURL: 'http://127.0.0.1:9333',
    defaultViewport: { width: 1280, height: 720 }
  });
  console.log('Connected');
  
  const contexts = await browser.browserContexts();
  const context = contexts[0] || await browser.createIncognitoBrowserContext();
  const page = (await context.pages())[0] || await context.newPage();
  
  // Use the page target to create CDP session
  const client = await page.target().createCDPSession();
  
  client.on('*', (method, params) => {
    console.log('CDP Event:', method, JSON.stringify(params).slice(0, 200));
  });
  
  await client.send('Target.setAutoAttach', { autoAttach: true, flatten: true, waitForDebuggerOnStart: false });
  await client.send('Target.setDiscoverTargets', { discover: true });
  
  const page2 = await context.newPage();
  console.log('Page created');
  
  await page2.goto('about:blank');
  console.log('Navigated to about:blank');
  
  await browser.close();
})().catch(e => console.error(e));
