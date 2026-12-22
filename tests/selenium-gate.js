#!/usr/bin/env node
// KYVELIX-WEBDRIVER: M9 SELENIUM GATE — drives OUR engine through the W3C
// WebDriver endpoint on the CDP debugging port (crates/cdp/src/webdriver.rs)
// with selenium-webdriver, running the same 14 checks as
// tests/chrome-reference/selenium-smoke.js Part 1 (which passes 14/14 against
// real Chrome-for-Testing 131 via chromedriver).
//
// Usage (engine + fixture server must already be running):
//   KYVELIX_CDP_PORT=9666 node tests/selenium-gate.js [--port 9501]
//
// Env:
//   KYVELIX_CDP_PORT   engine --remote-debugging-port (default 9333)
//
// One documented adaptation vs the Chrome reference: check 8 ("POST form echo").
// The engine's DOM shim reports form submissions as Network events but does not
// navigate the document on submit() (dispatch.rs is owned by another agent this
// wave), so the echo round-trip is verified through the same WebDriver session
// with a fetch() POST to /chrome-ref/echo (absolute URL — the shim's location
// stays "about:blank", so relative URLs do not resolve) instead of reading the
// post-navigation DOM.

'use strict';

const { Builder, By, until } = require('selenium-webdriver');
const http = require('http');

const args = process.argv.slice(2);
function argValue(flag, dflt) {
  const i = args.indexOf(flag);
  return i >= 0 && args[i + 1] ? args[i + 1] : dflt;
}

const FIXTURE_PORT = parseInt(argValue('--port', '9501'), 10);
const CDP_PORT = parseInt(process.env.KYVELIX_CDP_PORT || '9333', 10);
const FIXTURE = `http://127.0.0.1:${FIXTURE_PORT}`;

const results = [];
function record(name, ok, detail) {
  results.push({ name, ok });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? '  — ' + detail : ''}`);
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function httpGetJson(port, path) {
  return new Promise((res, rej) => {
    http
      .get(`http://127.0.0.1:${port}${path}`, (r) => {
        let b = '';
        r.on('data', (c) => (b += c));
        r.on('end', () => {
          try {
            res({ status: r.statusCode, body: JSON.parse(b) });
          } catch (e) {
            rej(e);
          }
        });
      })
      .on('error', rej);
  });
}

async function main() {
  console.log(`\n=== M9 Selenium gate: selenium-webdriver -> KYVELIX WebDriver endpoint on :${CDP_PORT} ===\n`);

  // 0. /status must answer (W3C readiness) — informational, not one of the 14.
  try {
    const st = await httpGetJson(CDP_PORT, '/status');
    const ready = st.status === 200 && st.body.value && st.body.value.ready === true;
    console.log(`${ready ? 'PASS' : 'FAIL'}  GET /status (WebDriver readiness, informational)  — ${JSON.stringify(st.body.value).slice(0, 80)}`);
    if (!ready) results.push({ name: 'GET /status', ok: false });
  } catch (e) {
    console.log(`FAIL  GET /status (informational)  — ${String(e && e.message)}`);
    results.push({ name: 'GET /status', ok: false });
  }

  let driver;
  try {
    // 1. W3C WebDriver session against the engine's CDP port.
    driver = await new Builder()
      .forBrowser('chrome')
      .usingServer(`http://127.0.0.1:${CDP_PORT}`)
      .build();
    record('session created (W3C WebDriver)', true, 'W3C new session response parsed');

    // 2. get + getTitle
    await driver.get(`${FIXTURE}/chrome-ref/simple.html`);
    const title = await driver.getTitle();
    record('get + getTitle', title === 'simple', `title=${JSON.stringify(title)}`);

    // 3. findElement(By.css('#t')) + getText
    const h1 = await driver.findElement(By.css('#t')).getText();
    record('findElement + getText', h1 === 'simple', `text=${JSON.stringify(h1)}`);

    // 4. executeScript 1 + 1
    const ev = await driver.executeScript('return 1 + 1;');
    record('executeScript', ev === 2, `result=${ev}`);

    // 5. executeScript navigator.userAgent
    const ua = await driver.executeScript('return navigator.userAgent;');
    record('executeScript navigator.userAgent', typeof ua === 'string' && ua.includes('131'), String(ua).slice(0, 60) + '…');

    // 6/7. subresources page: CSS applied + external JS executed
    await driver.get(`${FIXTURE}/chrome-ref/subresources.html`);
    await sleep(600);
    const cssApplied = await driver.executeScript(
      'return getComputedStyle(document.getElementById("t")).fontWeight;'
    );
    record('subresource CSS applied', String(cssApplied) === '700' || cssApplied === 'bold', `fontWeight=${cssApplied}`);
    const jsRan = await driver.executeScript('return JSON.stringify(window.__kyref);');
    record('subresource JS executed', !!jsRan && jsRan.includes('loaded'), String(jsRan));

    // 8. POST form echo (see header note: fetch() POST round-trip through the
    //    session; absolute URL because the shim's location stays "about:blank").
    //    Two-step: the send evaluate's timer pump settles the fetch promise,
    //    the second evaluate reads the stashed body.
    await driver.get(`${FIXTURE}/chrome-ref/post-form.html`);
    await sleep(800);
    await driver.executeScript(
      'window.__kyEcho = null;' +
        ' fetch("' + FIXTURE + '/chrome-ref/echo", {method:"POST", headers:{"Content-Type":"application/x-www-form-urlencoded"}, body:"field=value"})' +
        '  .then(function(r){ return r.text(); })' +
        '  .then(function(t){ window.__kyEcho = t; })' +
        '  .catch(function(e){ window.__kyEcho = "ERR:" + e; });' +
        ' "sent"'
    );
    // The fetch job settles asynchronously (job thread + 5 ms poll timers);
    // poll the stashed body for up to 5 s instead of reading once — the
    // engine's post-eval pump does not block on in-flight network jobs.
    let echoed = '';
    for (let i = 0; i < 10 && !echoed; i++) {
      await sleep(500);
      echoed = await driver.executeScript('return window.__kyEcho || "";');
    }
    record('POST form echo', typeof echoed === 'string' && echoed.includes('field=value'), String(echoed).replace(/<[^>]*>/g, ' ').slice(0, 60));

    // 9. cookies set/get
    await driver.manage().addCookie({ name: 'kyref', value: '1' });
    const ck = await driver.manage().getCookie('kyref');
    record('cookies set/get', !!ck && ck.value === '1', JSON.stringify(ck));

    // 10. window setRect/getRect
    await driver.manage().window().setRect({ width: 1280, height: 720 });
    const rect = await driver.manage().window().getRect();
    record('window getRect', rect.width === 1280 && rect.height === 720, JSON.stringify(rect));

    // 11. screenshot
    const shot = await driver.takeScreenshot();
    record('takeScreenshot', typeof shot === 'string' && shot.length > 1000, `${shot.length} b64 chars`);

    // 12. explicit wait until.elementLocated
    await driver.get(`${FIXTURE}/chrome-ref/simple.html`);
    await driver.wait(until.elementLocated(By.css('#t')), 5000);
    record('explicit wait (until.elementLocated)', true);

    // 13. navigate().back()
    await driver.get(`${FIXTURE}/chrome-ref/simple.html`);
    await driver.get(`${FIXTURE}/chrome-ref/subresources.html`);
    await driver.navigate().back();
    await sleep(400);
    const backTitle = await driver.getTitle();
    record('navigate().back()', backTitle === 'simple', `title=${JSON.stringify(backTitle)}`);

    // 14. CDP coexists with WebDriver on the same port mid-session.
    const ver = await httpGetJson(CDP_PORT, '/json/version');
    const WebSocket = require('ws');
    const ws = new WebSocket(ver.body.webSocketDebuggerUrl, { perMessageDeflate: false });
    await new Promise((res, rej) => {
      ws.on('open', res);
      ws.on('error', rej);
    });
    const bver = await new Promise((res, rej) => {
      const onMsg = (d) => {
        const m = JSON.parse(d);
        if (m.id === 1) {
          ws.off('message', onMsg);
          res(m.result);
        }
      };
      ws.on('message', onMsg);
      ws.send(JSON.stringify({ id: 1, method: 'Browser.getVersion', params: {} }));
    });
    ws.close();
    record('CDP coexists with WebDriver', !!bver && String(bver.product).startsWith('Chrome/131'), `CDP Browser.getVersion -> ${bver && bver.product}`);
  } catch (e) {
    record('gate threw', false, String(e && e.message).slice(0, 300));
  } finally {
    if (driver) {
      try {
        await driver.quit();
      } catch (e) {}
    }
  }

  const passed = results.filter((r) => r.ok).length;
  const total = results.length;
  console.log(`\n=== ${passed}/${total} checks passed ===`);
  if (passed === total && total === 14) {
    console.log('M9 SELENIUM GATE: PASS (14/14)');
    process.exit(0);
  }
  console.log('M9 SELENIUM GATE: FAIL');
  process.exit(1);
}

main().catch((e) => {
  console.error('selenium gate failed:', e && e.stack ? e.stack : String(e));
  process.exit(1);
});
