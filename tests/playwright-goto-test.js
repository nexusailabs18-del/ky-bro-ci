// G1 regression test (WORKTRACK backlog): stock Playwright 1.49
// page.goto() must not fail with "Frame has been detached".
//
// Usage:
//   kyvelix --remote-debugging-port=9555 &
//   node playwright-goto-test.js
const http = require('http');
const { chromium } = require('playwright-core');

const PORT = process.env.KYVELIX_PORT || 9555;

const HTML = `<!DOCTYPE html><html><head><title>goto test</title></head>
<body><div id="x">before</div>
<script>window.__rendered = true; document.getElementById('x').textContent = 'done';</script>
</body></html>`;

function serve() {
  return new Promise(resolve => {
    const srv = http.createServer((req, res) => {
      res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      res.end(HTML);
    });
    srv.listen(0, '127.0.0.1', () => resolve(srv));
  });
}

(async () => {
  const srv = await serve();
  const url = `http://127.0.0.1:${srv.address().port}/`;
  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${PORT}`);
  console.log('connected; version =', browser.version());

  const context = browser.contexts()[0] || await browser.newContext();
  const page = await context.newPage();
  console.log('newPage ok');

  await page.goto(url, { waitUntil: 'load', timeout: 15000 });
  console.log('page.goto ok');

  const rendered = await page.evaluate(() => window.__rendered === true);
  if (!rendered) throw new Error('inline script did not run (window.__rendered)');
  console.log('inline script ran ok');

  const text = await page.evaluate(() => document.getElementById('x').textContent);
  if (text !== 'done') throw new Error(`DOM mutation missing: #x = ${JSON.stringify(text)}`);
  console.log('DOM mutation ok:', text);

  const content = await page.content();
  if (!content.includes('goto test')) throw new Error('page.content missing title');
  console.log('page.content ok');

  await browser.close?.();
  srv.close();
  console.log('PLAYWRIGHT-GOTO PASS');
  process.exit(0);
})().catch(e => { console.error('PLAYWRIGHT-GOTO FAIL:', e.message); process.exit(1); });
