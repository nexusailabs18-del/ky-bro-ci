// Demo 3 — fingerprint-replica-lite.
// Runs a common bot-detection probe suite inside a KYVELIX page context
// (default injected persona prelude: fp crate, Chrome131Win11) and reports a
// consistency score.
//
// NOTE: page scripts are not executed on navigation yet (engine gap G2), so
// instead of serving fixture.html and letting it self-run, the same probe
// suite is injected into the page context via Runtime.evaluate — exactly what
// a bot-detection page would run. fixture.html is kept as the canonical
// probe page for when navigation script-execution lands.
//
// Usage:
//   kyvelix --remote-debugging-port=9666 &
//   node probe.js
const { chromium } = require('playwright-core');

const CDP_PORT = process.env.KYVELIX_PORT || 9666;

// The probe suite (mirrors fixture.html).
const PROBE_EXPR = `(function(){
  function safe(fn){ try { return fn(); } catch(e){ return 'ERR:'+e.message; } }
  var p = {
    userAgent:   safe(function(){ return navigator.userAgent; }),
    platform:    safe(function(){ return navigator.platform; }),
    vendor:      safe(function(){ return navigator.vendor; }),
    language:    safe(function(){ return navigator.language; }),
    languages:   safe(function(){ return (navigator.languages||[]).join(','); }),
    hardwareConcurrency: safe(function(){ return navigator.hardwareConcurrency; }),
    deviceMemory:safe(function(){ return navigator.deviceMemory; }),
    maxTouchPoints: safe(function(){ return navigator.maxTouchPoints; }),
    webdriver:   safe(function(){ return navigator.webdriver; }),
    screen:      safe(function(){ return [screen.width, screen.height, screen.colorDepth].join('x'); }),
    viewport:    safe(function(){ return [innerWidth, innerHeight].join('x'); }),
    timezone:    safe(function(){ return Intl.DateTimeFormat().resolvedOptions().timeZone; }),
    plugins:     safe(function(){ return navigator.plugins.length; }),
    mimeTypes:   safe(function(){ return navigator.mimeTypes.length; }),
    uaPlatformMatch: safe(function(){
      var ua = navigator.userAgent;
      if (ua.indexOf('Windows') >= 0) return navigator.platform.indexOf('Win') === 0;
      if (ua.indexOf('Mac') >= 0)     return navigator.platform.indexOf('Mac') >= 0;
      if (ua.indexOf('Android') >= 0) return true;
      if (ua.indexOf('Linux') >= 0)   return navigator.platform.indexOf('Linux') >= 0;
      return true;
    }),
    chromeObj:   safe(function(){ return typeof window.chrome; }),
  };
  return JSON.stringify(p);
})()`;

// Critical = the checks real bot detectors weight heaviest.
const CHECKS = [
  { label: 'webdriver is false', critical: true,  fn: p => p.webdriver === false },
  { label: 'UA is Chrome 131 on Windows', critical: true, fn: p => typeof p.userAgent === 'string' && p.userAgent.includes('Chrome/131') && p.userAgent.includes('Windows') },
  { label: 'UA ↔ platform consistent', critical: true, fn: p => p.uaPlatformMatch === true },
  { label: 'languages non-empty', critical: true, fn: p => typeof p.language === 'string' && p.language.length >= 2 },
  { label: 'chrome object present', critical: true, fn: p => p.chromeObj === 'object' },
  { label: 'hardwareConcurrency sane', critical: false, fn: p => typeof p.hardwareConcurrency === 'number' && p.hardwareConcurrency >= 2 },
  { label: 'screen defined', critical: false, fn: p => typeof p.screen === 'string' && !p.screen.startsWith('ERR') },
  { label: 'viewport defined', critical: false, fn: p => typeof p.viewport === 'string' && !p.viewport.startsWith('ERR') },
  { label: 'timezone resolved (Intl)', critical: false, fn: p => typeof p.timezone === 'string' && p.timezone.includes('/') },
  { label: 'plugins array present', critical: false, fn: p => typeof p.plugins === 'number' },
];

(async () => {
  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${CDP_PORT}`);
  const browserSession = await browser.newBrowserCDPSession();
  const { targetId } = await browserSession.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await browserSession.send('Target.attachToTarget', { targetId, flatten: true });

  const r = await browserSession.send('Runtime.evaluate', { expression: PROBE_EXPR, returnByValue: true }, { sessionId });
  const probes = JSON.parse(r.result.value);
  await browser.close?.();

  console.log('--- probe values (persona prelude: Chrome131Win11) ---');
  console.log(JSON.stringify(probes, null, 2));
  console.log('--- consistency checks ---');
  let passed = 0, criticalFailed = 0;
  for (const c of CHECKS) {
    let ok = false;
    try { ok = !!c.fn(probes); } catch { ok = false; }
    console.log(`${ok ? 'PASS' : 'FAIL'}  ${c.critical ? '[critical] ' : ''}${c.label}`);
    if (ok) passed++; else if (c.critical) criticalFailed++;
  }
  const score = Math.round((passed / CHECKS.length) * 100);
  console.log(`consistency score: ${score}% (${passed}/${CHECKS.length})`);
  if (criticalFailed > 0) {
    console.error(`DEMO 3 FAIL — ${criticalFailed} critical check(s) failed`);
    process.exit(1);
  }
  console.log('DEMO 3 PASS (all critical checks green; see FAIL lines above for known engine gaps)');
  process.exit(0);
})().catch(e => { console.error('DEMO 3 FAIL:', e.message); process.exit(1); });
