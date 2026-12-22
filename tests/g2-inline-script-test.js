// G2 regression test (WORKTRACK backlog): Page.navigate must execute the
// fetched document's inline <script> contents in the target's JS context,
// after DOM parse, with `location` defined. Raw CDP over stock
// playwright-core (no high-level page API).
//
// Usage:
//   kyvelix --remote-debugging-port=9555 &
//   node g2-inline-script-test.js
const http = require('http');
const { chromium } = require('playwright-core');

const PORT = process.env.KYVELIX_PORT || 9555;

const HTML = `<!DOCTYPE html><html><head><title>g2 test</title></head>
<body><div id="x">before</div>
<script>
window.__rendered = true;
document.getElementById('x').textContent = 'done';
window.__loc = location.protocol + '//' + location.host + location.pathname;
window.__order = (window.__order || 0) + 1;
</script>
<script>window.__order2 = (window.__order || 0) + 1;</script>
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
  const url = `http://127.0.0.1:${srv.address().port}/page`;
  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${PORT}`);
  const session = await browser.newBrowserCDPSession();
  const { targetId } = await session.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await session.send('Target.attachToTarget', { targetId, flatten: true });
  const send = (m, p) => session.send(m, p, { sessionId });

  await send('Runtime.enable', {});
  await send('Page.enable', {});
  const nav = await send('Page.navigate', { url });
  if (!nav.frameId) throw new Error('Page.navigate returned no frameId');

  const evalJs = async (expression) => {
    const r = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
    if (r.exceptionDetails) throw new Error('eval exception: ' + JSON.stringify(r.exceptionDetails.text));
    return r.result && r.result.value;
  };

  if (await evalJs('window.__rendered === true') !== true) {
    throw new Error('inline script did not run (window.__rendered)');
  }
  console.log('inline script ran ok');

  const text = await evalJs("document.getElementById('x').textContent");
  if (text !== 'done') throw new Error(`DOM mutation missing: #x = ${JSON.stringify(text)}`);
  console.log('DOM mutation ok:', text);

  const loc = await evalJs('window.__loc');
  if (loc !== url) throw new Error(`location mismatch: ${JSON.stringify(loc)} != ${url}`);
  console.log('location ok:', loc);

  const order = await evalJs('window.__order2');
  if (order !== 2) throw new Error(`script order wrong: __order2 = ${order}`);
  console.log('document-order script execution ok');

  const title = await evalJs('document.title');
  if (title !== 'g2 test') throw new Error(`title mismatch: ${JSON.stringify(title)}`);
  console.log('document.title ok');

  await browser.close?.();
  srv.close();
  console.log('G2-INLINE-SCRIPT PASS');
  process.exit(0);
})().catch(e => { console.error('G2-INLINE-SCRIPT FAIL:', e.message); process.exit(1); });
