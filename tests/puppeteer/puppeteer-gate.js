// M9 Puppeteer gate (readme.md SECTION 13): ≥95% pass on runnable subset
// Covers: page, frame, network, evaluation, input, screenshots, navigation
//
// Usage:
//   npm install puppeteer-core@22.0.0 --save-dev
//   kyvelix --remote-debugging-port 9333 &
//   node tests/puppeteer/puppeteer-gate.js

const puppeteer = require('puppeteer-core');

const TEST_URL = 'http://example.com';
const BLANK_URL = 'about:blank';

let passed = 0;
let failed = 0;
const failures = [];

async function runTest(name, fn) {
  try {
    await fn();
    console.log(`✓ ${name}`);
    passed++;
  } catch (e) {
    console.log(`✗ ${name}: ${e.message}`);
    failed++;
    failures.push({ name, error: e.message });
  }
}

async function sleep(ms) {
  return new Promise(r => setTimeout(r, ms));
}

(async () => {
  const browser = await puppeteer.connect({
    browserURL: 'http://127.0.0.1:9333',
    defaultViewport: { width: 1280, height: 720 }
  });
  console.log('Connected to Kyvelix via CDP');
  console.log('Browser version:', await browser.version());

  const contexts = await browser.browserContexts();
  const context = contexts[0] || await browser.createIncognitoBrowserContext();
  const pages = await context.pages();
  const page = pages[0] || await context.newPage();

  // ===== NAVIGATION =====
  await runTest('page.goto (about:blank)', async () => {
    await page.goto(BLANK_URL, { waitUntil: 'load' });
    const url = page.url();
    if (!url.startsWith('about:')) throw new Error(`Expected about: URL, got ${url}`);
  });

  await runTest('page.goto (http)', async () => {
    const response = await page.goto(TEST_URL, { waitUntil: 'load' });
    if (!response || response.status() !== 200) throw new Error(`Navigation failed: ${response?.status()}`);
  });

  await runTest('page.goBack / goForward', async () => {
    await page.goto('http://example.com/', { waitUntil: 'load' });
    await page.goto('http://example.com/#anchor', { waitUntil: 'load' });
    await page.goBack({ waitUntil: 'load' });
    await page.goForward({ waitUntil: 'load' });
  });

  await runTest('page.reload', async () => {
    const response = await page.reload({ waitUntil: 'load' });
    if (!response || response.status() !== 200) throw new Error(`Reload failed: ${response.status()}`);
  });

  // ===== EVALUATION =====
  await runTest('page.evaluate (simple)', async () => {
    const result = await page.evaluate(() => 1 + 1);
    if (result !== 2) throw new Error(`Expected 2, got ${result}`);
  });

  await runTest('page.evaluate (async)', async () => {
    const result = await page.evaluate(async () => {
      await new Promise(r => setTimeout(r, 10));
      return 'async-result';
    });
    if (result !== 'async-result') throw new Error(`Expected async-result, got ${result}`);
  });

  await runTest('page.evaluate (with args)', async () => {
    const result = await page.evaluate((a, b) => a + b, 5, 7);
    if (result !== 12) throw new Error(`Expected 12, got ${result}`);
  });

  await runTest('page.evaluateHandle', async () => {
    const handle = await page.evaluateHandle(() => ({ foo: 'bar' }));
    const result = await handle.jsonValue();
    if (result.foo !== 'bar') throw new Error(`Expected {foo: 'bar'}, got ${JSON.stringify(result)}`);
    await handle.dispose();
  });

  await runTest('page.$eval / $$eval', async () => {
    await page.setContent('<div id="test">hello</div><span class="item">1</span><span class="item">2</span>');
    const text = await page.$eval('#test', el => el.textContent);
    if (text !== 'hello') throw new Error(`Expected "hello", got "${text}"`);
    const count = await page.$$eval('.item', els => els.length);
    if (count !== 2) throw new Error(`Expected 2 items, got ${count}`);
  });

  // ===== FRAME =====
  await runTest('page.mainFrame', async () => {
    const frame = page.mainFrame();
    if (!frame) throw new Error('mainFrame is null');
    const url = frame.url();
    if (!url.includes('example.com')) throw new Error(`Expected example.com in frame URL, got ${url}`);
  });

  await runTest('frame.evaluate', async () => {
    const frame = page.mainFrame();
    const result = await frame.evaluate(() => 'frame-result');
    if (result !== 'frame-result') throw new Error(`Expected frame-result, got ${result}`);
  });

  await runTest('frame.childFrames (iframe)', async () => {
    await page.setContent('<iframe src="about:blank"></iframe>');
    await sleep(100);
    const frames = page.mainFrame().childFrames();
    if (frames.length !== 1) throw new Error(`Expected 1 child frame, got ${frames.length}`);
    const result = await frames[0].evaluate(() => 'iframe-result');
    if (result !== 'iframe-result') throw new Error(`Expected iframe-result, got ${result}`);
  });

  // ===== NETWORK =====
  await runTest('page.waitForResponse', async () => {
    const [response] = await Promise.all([
      page.waitForResponse(r => r.url().includes('example.com') && r.status() === 200),
      page.goto(TEST_URL, { waitUntil: 'load' })
    ]);
    if (response.status() !== 200) throw new Error(`Expected 200, got ${response.status()}`);
  });

  await runTest('page.setRequestInterception', async () => {
    await page.setRequestInterception(true);
    page.on('request', req => {
      if (req.url().includes('favicon')) req.abort();
      else req.continue();
    });
    await page.goto(TEST_URL, { waitUntil: 'load' });
    await page.setRequestInterception(false);
    page.removeAllListeners('request');
  });

  await runTest('response.headers / buffer', async () => {
    const response = await page.goto(TEST_URL, { waitUntil: 'load' });
    const headers = response.headers();
    if (!headers['content-type']) throw new Error('Missing content-type header');
    const buffer = await response.buffer();
    if (!buffer || buffer.length === 0) throw new Error('Empty response buffer');
  });

  // ===== INPUT =====
  await runTest('page.click', async () => {
    await page.setContent('<button id="btn">Click me</button>');
    await page.click('#btn');
  });

  await runTest('page.type', async () => {
    await page.setContent('<input id="inp" />');
    await page.type('#inp', 'hello world');
    const value = await page.$eval('#inp', el => el.value);
    if (value !== 'hello world') throw new Error(`Expected "hello world", got "${value}"`);
  });

  await runTest('page.keyboard.type / press', async () => {
    await page.setContent('<input id="inp2" />');
    await page.focus('#inp2');
    await page.keyboard.type('keyboard test');
    await page.keyboard.press('Enter');
    const value = await page.$eval('#inp2', el => el.value);
    if (value !== 'keyboard test') throw new Error(`Expected "keyboard test", got "${value}"`);
  });

  await runTest('page.mouse.click / move', async () => {
    await page.setContent('<div id="area" style="width:100px;height:100px;background:red"></div>');
    await page.mouse.move(50, 50);
    await page.mouse.click(50, 50);
  });

  // ===== SCREENSHOTS =====
  await runTest('page.screenshot (full page)', async () => {
    await page.setContent('<div style="height:2000px;background:linear-gradient(red,blue)"></div>');
    const buffer = await page.screenshot({ fullPage: true });
    if (!buffer || buffer.length < 1000) throw new Error(`Screenshot too small: ${buffer?.length} bytes`);
  });

  await runTest('page.screenshot (viewport)', async () => {
    const buffer = await page.screenshot({ fullPage: false });
    if (!buffer || buffer.length < 100) throw new Error(`Viewport screenshot too small: ${buffer?.length} bytes`);
  });

  await runTest('page.screenshot (element)', async () => {
    await page.setContent('<div id="el" style="width:100px;height:100px;background:green"></div>');
    const element = await page.$('#el');
    const buffer = await element.screenshot();
    if (!buffer || buffer.length < 100) throw new Error(`Element screenshot too small: ${buffer?.length} bytes`);
  });

  // ===== PAGE API =====
  await runTest('page.title', async () => {
    await page.goto(TEST_URL, { waitUntil: 'load' });
    const title = await page.title();
    if (!title.includes('Example')) throw new Error(`Expected "Example" in title, got "${title}"`);
  });

  await runTest('page.content', async () => {
    await page.setContent('<html><body><p>test content</p></body></html>');
    const content = await page.content();
    if (!content.includes('test content')) throw new Error('Content missing expected text');
  });

  await runTest('page.setContent', async () => {
    await page.setContent('<p>dynamic content</p>');
    const text = await page.$eval('p', el => el.textContent);
    if (text !== 'dynamic content') throw new Error(`Expected "dynamic content", got "${text}"`);
  });

  await runTest('page.waitForSelector', async () => {
    await page.setContent('<div id="wait-me">appeared</div>');
    const el = await page.waitForSelector('#wait-me', { timeout: 5000 });
    const text = await el.evaluate(e => e.textContent);
    if (text !== 'appeared') throw new Error(`Expected "appeared", got "${text}"`);
  });

  await runTest('page.waitForFunction', async () => {
    await page.setContent('<div id="fn-test">0</div>');
    await page.evaluate(() => {
      setTimeout(() => document.getElementById('fn-test').textContent = '1', 50);
    });
    await page.waitForFunction(() => document.getElementById('fn-test').textContent === '1', { timeout: 5000 });
  });

  // ===== COOKIES / STORAGE =====
  await runTest('page.cookies', async () => {
    await page.goto(TEST_URL, { waitUntil: 'load' });
    const cookies = await page.cookies();
    if (!Array.isArray(cookies)) throw new Error('Cookies not an array');
  });

  await runTest('page.setCookie / deleteCookie', async () => {
    await page.setCookie({ name: 'test', value: 'value', domain: 'example.com' });
    const cookies = await page.cookies('http://example.com');
    const found = cookies.find(c => c.name === 'test');
    if (!found || found.value !== 'value') throw new Error('Cookie not set correctly');
    await page.deleteCookie({ name: 'test', domain: 'example.com' });
    const after = await page.cookies('http://example.com');
    const stillThere = after.find(c => c.name === 'test');
    if (stillThere) throw new Error('Cookie not deleted');
  });

  await runTest('localStorage / sessionStorage', async () => {
    await page.goto(TEST_URL, { waitUntil: 'load' });
    await page.evaluate(() => {
      localStorage.setItem('ls-key', 'ls-value');
      sessionStorage.setItem('ss-key', 'ss-value');
    });
    const ls = await page.evaluate(() => localStorage.getItem('ls-key'));
    const ss = await page.evaluate(() => sessionStorage.getItem('ss-key'));
    if (ls !== 'ls-value') throw new Error(`localStorage mismatch: ${ls}`);
    if (ss !== 'ss-value') throw new Error(`sessionStorage mismatch: ${ss}`);
  });

  // ===== CONSOLE / DIALOGS =====
  await runTest('page.on(console)', async () => {
    let caught = false;
    page.on('console', msg => { if (msg.text().includes('puppeteer-test')) caught = true; });
    await page.evaluate(() => console.log('puppeteer-test'));
    await sleep(50);
    if (!caught) throw new Error('Console message not received');
  });

  await runTest('page.on(dialog)', async () => {
    let dialogHandled = false;
    page.on('dialog', async dialog => {
      if (dialog.message() === 'test alert') {
        await dialog.accept();
        dialogHandled = true;
      }
    });
    await page.evaluate(() => alert('test alert'));
    await sleep(100);
    if (!dialogHandled) throw new Error('Dialog not handled');
  });

  // ===== VIEWPORT / USER AGENT =====
  await runTest('page.setViewport', async () => {
    await page.setViewport({ width: 800, height: 600 });
    const vp = page.viewport();
    if (vp.width !== 800 || vp.height !== 600) throw new Error(`Viewport mismatch: ${JSON.stringify(vp)}`);
  });

  await runTest('page.setUserAgent', async () => {
    await page.setUserAgent('CustomAgent/1.0');
    const ua = await page.evaluate(() => navigator.userAgent);
    if (!ua.includes('CustomAgent/1.0')) throw new Error(`User agent not set: ${ua}`);
  });

  // ===== PDF (if supported) =====
  await runTest('page.pdf', async () => {
    await page.setContent('<h1>PDF Test</h1>');
    const buffer = await page.pdf({ format: 'A4', printBackground: true });
    if (!buffer || buffer.length < 100) throw new Error(`PDF too small: ${buffer?.length} bytes`);
  });

  // ===== CLEANUP =====
  await browser.close();

  // ===== SUMMARY =====
  console.log('\n========== PUPPETEER GATE SUMMARY ==========');
  console.log(`Passed: ${passed}`);
  console.log(`Failed: ${failed}`);
  console.log(`Total:  ${passed + failed}`);
  const pct = ((passed / (passed + failed)) * 100).toFixed(1);
  console.log(`Pass rate: ${pct}%`);

  if (failures.length > 0) {
    console.log('\nFailures:');
    failures.forEach(f => console.log(`  - ${f.name}: ${f.error}`));
  }

  if (passed / (passed + failed) >= 0.95) {
    console.log('\nM9 PUPPETEER GATE: PASS (≥95%)');
    process.exit(0);
  } else {
    console.log('\nM9 PUPPETEER GATE: FAIL (<95%)');
    process.exit(1);
  }
})().catch(e => {
  console.error('FATAL:', e);
  process.exit(1);
});