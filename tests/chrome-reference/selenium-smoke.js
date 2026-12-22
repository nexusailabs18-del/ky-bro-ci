#!/usr/bin/env node
// KYVELIX-AGENTA-CHROMEREF: M9 Selenium smoke.
//
// Part 1 (reference): drives REAL Chrome-for-Testing 131 through
// chromedriver 131 via selenium-webdriver, against the fixture server, to
// prove the harness works and to record what a W3C-WebDriver client expects.
//
// Part 2 (gap analysis): checks whether the KYVELIX engine can be driven the
// same way. KYVELIX speaks CDP, not W3C WebDriver, so this part only PROBES
// for a bridge (a /session HTTP endpoint on the debugging port) and records
// the result — it does not attempt a hack.
//
// Usage:
//   node tests/chrome-reference/selenium-smoke.js [--port 9500] [--chrome-port 9227]
//
// Env:
//   KYVELIX_CHROME_BIN      path to chrome-for-testing chrome
//   KYVELIX_CHROMEDRIVER    path to chromedriver
//   KYVELIX_CDP_PORT        KYVELIX --remote-debugging-port (default 9333)

'use strict';

const { Builder, By, Key, until } = require('selenium-webdriver');
const http = require('http');
const fs = require('fs');
const path = require('path');

const args = process.argv.slice(2);
function argValue(flag, dflt) {
  const i = args.indexOf(flag);
  return i >= 0 && args[i + 1] ? args[i + 1] : dflt;
}

const FIXTURE_PORT = parseInt(argValue('--port', '9500'), 10);
const CHROME_PORT = parseInt(argValue('--chrome-port', '9227'), 10);
const CHROME_BIN = process.env.KYVELIX_CHROME_BIN || '/mnt/temp/chrome-for-testing/chrome-linux64/chrome';
const CHROMEDRIVER = process.env.KYVELIX_CHROMEDRIVER || '/mnt/temp/chrome-for-testing/chromedriver-linux64/chromedriver';
const KYVELIX_CDP_PORT = parseInt(process.env.KYVELIX_CDP_PORT || '9333', 10);
const FIXTURE = `http://127.0.0.1:${FIXTURE_PORT}`;

const results = [];
function record(name, ok, detail) {
  results.push({ name, ok, detail });
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? '  — ' + detail : ''}`);
}

function sleep(ms) { return new Promise((r) => setTimeout(r, ms)); }

// ---------------------------------------------------------------------------
// Part 1: Selenium -> real Chrome (reference)
// ---------------------------------------------------------------------------
async function part1() {
  console.log('\n=== Part 1: Selenium -> Chrome-for-Testing 131 (reference) ===\n');
  const chrome = require('selenium-webdriver/chrome');
  let driver;
  try {
    driver = await new Builder()
      .forBrowser('chrome')
      .setChromeService(new chrome.ServiceBuilder(CHROMEDRIVER).setPort(9515))
      .setChromeOptions(
        new chrome.Options()
          .setChromeBinaryPath(CHROME_BIN)
          .addArguments(
            '--headless=new',
            '--no-sandbox',
            '--disable-gpu',
            '--no-first-run',
            '--no-default-browser-check',
            `--remote-debugging-port=${CHROME_PORT}`,
            '--user-data-dir=/mnt/temp/agentA-selenium-profile',
            '--window-size=1280,720'
          )
      )
      .build();

    record('session created (W3C WebDriver)', true, 'chromedriver 131.0.6778.33');

    // --- navigation ---
    await driver.get(`${FIXTURE}/chrome-ref/simple.html`);
    const title = await driver.getTitle();
    record('get + getTitle', title === 'simple', `title=${JSON.stringify(title)}`);

    const h1 = await driver.findElement(By.css('#t')).getText();
    record('findElement + getText', h1 === 'simple', `text=${JSON.stringify(h1)}`);

    // --- evaluate ---
    const ev = await driver.executeScript('return 1 + 1;');
    record('executeScript', ev === 2, `result=${ev}`);

    const ua = await driver.executeScript('return navigator.userAgent;');
    record('executeScript navigator.userAgent', typeof ua === 'string' && ua.includes('131'), ua.slice(0, 60) + '…');

    // --- subresources page: proves the harness drives a real network stack ---
    await driver.get(`${FIXTURE}/chrome-ref/subresources.html`);
    await sleep(600);
    const cssApplied = await driver.executeScript(
      'return getComputedStyle(document.getElementById("t")).fontWeight;'
    );
    // Chrome returns the computed numeric weight (700), not the keyword 'bold'.
    record('subresource CSS applied', String(cssApplied) === '700' || cssApplied === 'bold', `fontWeight=${cssApplied}`);
    const jsRan = await driver.executeScript('return JSON.stringify(window.__kyref);');
    record('subresource JS executed', jsRan && jsRan.includes('loaded'), jsRan);

    // --- form POST ---
    await driver.get(`${FIXTURE}/chrome-ref/post-form.html`);
    await sleep(800);
    const echoed = await driver.executeScript(
      'return (document.getElementById("b") || {}).textContent || document.body.innerText.slice(0, 60);'
    );
    record('POST form echo', typeof echoed === 'string' && echoed.includes('field=value'), String(echoed).slice(0, 60));

    // --- cookies ---
    await driver.manage().addCookie({ name: 'kyref', value: '1' });
    const ck = await driver.manage().getCookie('kyref');
    record('cookies set/get', !!ck && ck.value === '1', JSON.stringify(ck));

    // --- window size ---
    await driver.manage().window().setRect({ width: 1280, height: 720 });
    const rect = await driver.manage().window().getRect();
    record('window getRect', rect.width === 1280 && rect.height === 720, JSON.stringify(rect));

    // --- screenshot ---
    const shot = await driver.takeScreenshot();
    record('takeScreenshot', typeof shot === 'string' && shot.length > 1000, `${shot.length} b64 chars`);

    // --- waits ---
    await driver.get(`${FIXTURE}/chrome-ref/simple.html`);
    await driver.wait(until.elementLocated(By.css('#t')), 5000);
    record('explicit wait (until.elementLocated)', true);

    // --- back/forward ---
    await driver.get(`${FIXTURE}/chrome-ref/simple.html`);
    await driver.get(`${FIXTURE}/chrome-ref/subresources.html`);
    await driver.navigate().back();
    await sleep(400);
    const backTitle = await driver.getTitle();
    record('navigate().back()', backTitle === 'simple', `title=${JSON.stringify(backTitle)}`);

    // --- CDP coexistence: Selenium's chromedriver and a raw CDP client on the
    //     same browser — proves the two clients do not collide.
    const WebSocket = require('ws');
    const ver = await new Promise((res, rej) => {
      http.get(`http://127.0.0.1:${CHROME_PORT}/json/version`, (r) => {
        let b = '';
        r.on('data', (c) => (b += c));
        r.on('end', () => { try { res(JSON.parse(b)); } catch (e) { rej(e); } });
      }).on('error', rej);
    });
    const ws = new WebSocket(ver.webSocketDebuggerUrl, { perMessageDeflate: false });
    await new Promise((res, rej) => { ws.on('open', res); ws.on('error', rej); });
    const bver = await new Promise((res, rej) => {
      const onMsg = (d) => {
        const m = JSON.parse(d);
        if (m.id === 1) { ws.off('message', onMsg); res(m.result); }
      };
      ws.on('message', onMsg);
      ws.send(JSON.stringify({ id: 1, method: 'Browser.getVersion', params: {} }));
    });
    ws.close();
    // Chrome-for-Testing reports product as "Chrome/131.0.6778.33".
    record('CDP coexists with WebDriver', !!bver && String(bver.product).startsWith('Chrome/131'), `CDP Browser.getVersion -> ${bver.product}`);
  } catch (e) {
    record('part 1 threw', false, String(e && e.message).slice(0, 200));
  } finally {
    if (driver) { try { await driver.quit(); } catch (e) {} }
  }
}

// ---------------------------------------------------------------------------
// Part 2: can Selenium drive KYVELIX?
// ---------------------------------------------------------------------------
function httpProbe(port, paths) {
  return Promise.all(
    paths.map(
      (p) =>
        new Promise((res) => {
          const req = http.request(
            { host: '127.0.0.1', port, path: p, method: 'GET', timeout: 3000 },
            (r) => {
              let b = '';
              r.on('data', (c) => (b += c));
              r.on('end', () => res({ path: p, status: r.statusCode, body: b.slice(0, 200) }));
            }
          );
          req.on('error', (e) => res({ path: p, status: 0, body: String(e && e.message) }));
          req.on('timeout', () => { req.destroy(); res({ path: p, status: -1, body: 'timeout' }); });
          req.end();
        })
    )
  );
}

async function part2() {
  console.log('\n=== Part 2: can Selenium drive KYVELIX? ===\n');

  // A W3C WebDriver client needs POST /session on the driver port. KYVELIX
  // exposes CDP only. Probe for any WebDriver surface.
  const probes = await httpProbe(KYVELIX_CDP_PORT, ['/session', '/status', '/wd/hub/session', '/json/version', '/json/list']);
  for (const p of probes) {
    console.log(`  GET http://127.0.0.1:${KYVELIX_CDP_PORT}${p.path} -> ${p.status} ${p.body.slice(0, 80).replace(/\n/g, ' ')}`);
  }

  const hasSession = probes.find((p) => p.path === '/session' && p.status === 200);
  const hasStatus = probes.find((p) => p.path === '/status' && p.status === 200);
  const hasCdP = probes.find((p) => p.path === '/json/version' && p.status === 200);

  // These three are GAP-ANALYSIS FINDINGS, not test failures: the expected
  // answer for a CDP-only engine is "absent". They are recorded with
  // `finding: true` so the summary can count them separately.
  results.push({
    name: 'KYVELIX exposes GET /session (WebDriver)',
    finding: true,
    ok: !!hasSession,
    detail: hasSession ? 'present' : 'absent — no W3C WebDriver surface',
  });
  results.push({
    name: 'KYVELIX exposes GET /status (WebDriver)',
    finding: true,
    ok: !!hasStatus,
    detail: hasStatus ? 'present' : 'absent — no W3C WebDriver surface',
  });
  results.push({
    name: 'KYVELIX exposes /json/version (CDP)',
    finding: true,
    ok: !!hasCdP,
    detail: hasCdP ? 'present' : 'absent',
  });

  // Try an actual WebDriver session creation against the CDP port. This is the
  // definitive test: if it fails, there is no bridge.
  let driver;
  let sessionErr = null;
  try {
    driver = await new Builder()
      .forBrowser('chrome')
      .usingServer(`http://127.0.0.1:${KYVELIX_CDP_PORT}`)
      .build();
    results.push({ name: 'W3C WebDriver session against KYVELIX CDP port', finding: true, ok: true, detail: 'unexpectedly succeeded' });
    await driver.quit();
  } catch (e) {
    sessionErr = String(e && e.message).replace(/\s+/g, ' ').slice(0, 160);
    results.push({
      name: 'W3C WebDriver session against KYVELIX CDP port',
      finding: true,
      ok: false,
      detail: sessionErr,
    });
  }
  return { hasSession: !!hasSession, hasStatus: !!hasStatus, hasCdP: !!hasCdP, sessionErr };
}

// ---------------------------------------------------------------------------
async function main() {
  await part1();
  const gap = await part2();

  const smoke = results.filter((r) => !r.finding);
  const findings = results.filter((r) => r.finding);
  const smokePassed = smoke.filter((r) => r.ok).length;
  const out = {
    meta: {
      generatedAt: new Date().toISOString(),
      chromeBinary: CHROME_BIN,
      chromedriver: CHROMEDRIVER,
      chromeDriverVersion: '131.0.6778.33',
      seleniumVersion: require('selenium-webdriver/package.json').version,
      fixtureBase: FIXTURE,
      kyvelixCdpPort: KYVELIX_CDP_PORT,
    },
    results,
    summary: {
      referenceSmoke: { total: smoke.length, passed: smokePassed, failed: smoke.length - smokePassed },
      gapAnalysisFindings: findings,
      canSeleniumDriveKyvelix: !!(gap && gap.hasSession && gap.hasStatus),
    },
  };
  const dest = path.join(__dirname, 'reports', 'm9-selenium-smoke.json');
  fs.mkdirSync(path.dirname(dest), { recursive: true });
  fs.writeFileSync(dest, JSON.stringify(out, null, 2) + '\n');

  console.log(`\n=== reference smoke: ${smokePassed}/${smoke.length} passed ===`);
  console.log(`=== gap analysis: can Selenium drive KYVELIX? ${out.summary.canSeleniumDriveKyvelix ? 'YES' : 'NO'} ===`);
  console.log(`wrote ${dest}`);
  process.exit(0);
}

main().catch((e) => {
  console.error('selenium smoke failed:', e && e.stack ? e.stack : String(e));
  process.exit(1);
});
