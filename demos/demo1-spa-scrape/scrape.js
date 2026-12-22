// Demo 1 — SPA scrape (M12 acceptance).
// Stock Playwright 1.49 (zero client patches) attempts to scrape a JS-heavy
// local SPA rendered client-side by the KYVELIX engine.
//
// Exit codes: 0 = PASS, 1 = client/script error, 2 = ENGINE GAP (diagnosed).
//
// Usage:
//   kyvelix --remote-debugging-port=9666 &
//   node scrape.js
const http = require('http');
const fs = require('fs');
const path = require('path');
const { chromium } = require('playwright-core');

const CDP_PORT = process.env.KYVELIX_PORT || 9666;

function serveFixture() {
  const html = fs.readFileSync(path.join(__dirname, 'fixture.html'), 'utf8');
  return new Promise(resolve => {
    const srv = http.createServer((req, res) => {
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      res.end(html);
    });
    srv.listen(0, '127.0.0.1', () => resolve(srv));
  });
}

(async () => {
  const srv = await serveFixture();
  const url = `http://127.0.0.1:${srv.address().port}/`;
  console.log('fixture served at', url);

  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${CDP_PORT}`);
  console.log('connected; version =', browser.version());

  // Create the page target explicitly (tests/m3-playwright-gate.js pattern).
  const browserSession = await browser.newBrowserCDPSession();
  const { targetId } = await browserSession.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await browserSession.send('Target.attachToTarget', { targetId, flatten: true });
  const send = (m, p) => browserSession.send(m, p, { sessionId });

  // NOTE: Playwright's high-level page.goto works (G1 fixed); raw CDP
  // Page.navigate is used here for directness (still 100% stock Playwright
  // client library).
  const nav = await send('Page.navigate', { url });
  console.log('Page.navigate:', JSON.stringify(nav));

  // Wait for the SPA's client-side render.
  let rendered = false;
  for (let i = 0; i < 20 && !rendered; i++) {
    await new Promise(r => setTimeout(r, 250));
    const r = await send('Runtime.evaluate', {
      expression: 'document.body && document.body.dataset && document.body.dataset.ready === "true"',
      returnByValue: true,
    });
    rendered = r.result && r.result.value === true;
  }

  if (!rendered) {
    // Diagnose: did the fetched document's scripts execute at all?
    const probe = await send('Runtime.evaluate', {
      expression: 'JSON.stringify({hasBody: !!document.body, ran: !!window.__ran_marker, products: document.querySelectorAll ? document.querySelectorAll(".product").length : -1})',
      returnByValue: true,
    }).catch(() => null);
    console.log('post-nav page state:', probe && probe.result ? probe.result.value : '(unavailable)');
    console.error('ENGINE GAP G2: Page.navigate fetches + parses the document (Rust DOM),');
    console.error('but inline page scripts are NOT executed in the JS context on commit');
    console.error('(cdp/src/dispatch.rs commit_navigation). A JS-heavy SPA therefore never');
    console.error('renders. Blocked until navigation executes page scripts.');
    await browser.close?.(); srv.close();
    process.exit(2);
  }

  const scrapePage = async () => {
    const r = await send('Runtime.evaluate', {
      expression: `JSON.stringify([...document.querySelectorAll('.product')].map(el => ({
        sku: el.dataset.sku,
        name: el.querySelector('.name').textContent,
        price: el.querySelector('.price').textContent,
        inStock: el.querySelector('.stock').textContent === 'In stock',
      })))`,
      returnByValue: true,
    });
    return JSON.parse(r.result.value);
  };

  let products = await scrapePage();
  for (let i = 0; i < 2; i++) {
    const prev = products.length;
    await send('Runtime.evaluate', { expression: 'document.getElementById("load-more").click()', returnByValue: true });
    for (let j = 0; j < 20; j++) {
      await new Promise(r => setTimeout(r, 250));
      products = await scrapePage();
      if (products.length > prev) break;
    }
  }
  await send('Runtime.evaluate', { expression: 'document.querySelector(".product:not([data-sku=\\"SKU-1003\\"]) .add").click()', returnByValue: true });
  const cart = await send('Runtime.evaluate', { expression: 'document.getElementById("cart-n").textContent', returnByValue: true });

  await browser.close?.();
  srv.close();

  const result = { url, count: products.length, cartCount: cart.result.value, products };
  console.log(JSON.stringify(result, null, 2));
  if (products.length !== 12) throw new Error(`expected 12 products, got ${products.length}`);
  if (products[0].name !== 'Widget A') throw new Error('first product mismatch');
  if (cart.result.value !== '1') throw new Error(`cart count mismatch: ${cart.result.value}`);
  console.log('DEMO 1 PASS — SPA scraped unchanged with stock Playwright');
  process.exit(0);
})().catch(e => { console.error('DEMO 1 FAIL:', e.message); process.exit(1); });
