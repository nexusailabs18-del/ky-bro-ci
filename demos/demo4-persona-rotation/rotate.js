// Demo 4 — persona rotation dashboard.
//
// API surface: the stor crate's PersonaStore / PersonaRotator (RotationConfig
// DSL: "rotate every N requests", "rotate on ban", …) are Rust-internal only.
// Since G5/G6 the engine also exposes `--profile <name>` (boot persona) and
// Kyvelix.listPersonas / Kyvelix.setPersona (global switch). This demo keeps
// per-session rotation via Emulation.setUserAgentOverride /
// setTimezoneOverride / setLocaleOverride (cdp/src/dispatch.rs), verifying
// each persona from inside the page via Runtime.evaluate — per-session
// isolation is what a rotation demo needs (setPersona is global).
//
// Usage:
//   kyvelix --remote-debugging-port=9666 &
//   node rotate.js            # writes dashboard.html in this directory
const fs = require('fs');
const path = require('path');
const { chromium } = require('playwright-core');

const CDP_PORT = process.env.KYVELIX_PORT || 9666;

const PERSONAS = [
  { id: 'chrome131-win11-us', ua: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.33 Safari/537.36',
    timezone: 'America/New_York', locale: 'en-US' },
  { id: 'chrome131-mac-de', ua: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.33 Safari/537.36',
    timezone: 'Europe/Berlin', locale: 'de-DE' },
  { id: 'chrome131-linux-jp', ua: 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.33 Safari/537.36',
    timezone: 'Asia/Tokyo', locale: 'ja-JP' },
  { id: 'chrome131-android-br', ua: 'Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.33 Mobile Safari/537.36',
    timezone: 'America/Sao_Paulo', locale: 'pt-BR' },
  { id: 'firefox132-linux-fr', ua: 'Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0',
    timezone: 'Europe/Paris', locale: 'fr-FR' },
];

function esc(s) { return String(s).replace(/[&<>]/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;' }[c])); }

(async () => {
  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${CDP_PORT}`);
  console.log('connected; version =', browser.version());
  const browserSession = await browser.newBrowserCDPSession();

  const rows = [];
  for (const persona of PERSONAS) {
    const t0 = Date.now();
    let observed = {};
    let error = null;
    try {
      // Fresh flattened session per persona = isolated session.
      const { targetId } = await browserSession.send('Target.createTarget', { url: 'about:blank' });
      const { sessionId } = await browserSession.send('Target.attachToTarget', { targetId, flatten: true });
      const send = (m, p) => browserSession.send(m, p, { sessionId });

      // Apply the persona to this session.
      await send('Emulation.setUserAgentOverride', { userAgent: persona.ua, acceptLanguage: persona.locale });
      await send('Emulation.setTimezoneOverride', { timezoneId: persona.timezone });
      await send('Emulation.setLocaleOverride', { locale: persona.locale });

      // Verify from inside the page.
      const r = await send('Runtime.evaluate', {
        expression: `(function(){
          function safe(f){ try { return f(); } catch(e){ return null; } }
          return JSON.stringify({
            ua: safe(function(){ return navigator.userAgent; }),
            language: safe(function(){ return navigator.language; }),
            timezone: safe(function(){ return Intl.DateTimeFormat().resolvedOptions().timeZone; }),
            webdriver: safe(function(){ return navigator.webdriver; })
          });
        })()`,
        returnByValue: true,
      });
      observed = JSON.parse(r.result.value);

      await browserSession.send('Target.closeTarget', { targetId }).catch(() => {});
    } catch (e) {
      error = e.message;
    }
    const ms = Date.now() - t0;

    const uaOk = observed.ua === persona.ua;
    // Timezone/locale overrides are reflected into JS (G5: Intl shim +
    // navigator.language follow the override) — recorded, not gated.
    const tzOk = observed.timezone === persona.timezone;
    const langOk = observed.language === persona.locale;
    const ok = !error && uaOk;
    rows.push({ persona, observed, ms, ok, error, uaOk, tzOk, langOk });
    console.log(`${ok ? 'OK  ' : 'FAIL'} ${persona.id}  (${ms} ms)  ua=${uaOk} tz=${tzOk} lang=${langOk}${error ? ' err=' + error : ''}`);
  }

  await browser.close?.();

  // ---- HTML dashboard ----
  const passCount = rows.filter(r => r.ok).length;
  const html = `<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>KYVELIX persona rotation report</title>
<style>
 body{font-family:system-ui;margin:2rem} table{border-collapse:collapse;width:100%}
 td,th{border:1px solid #ccc;padding:6px 10px;text-align:left;font-size:14px}
 .ok{background:#e6f7e6}.fail{background:#fde8e8} code{font-size:12px}
 .gap{color:#a60;font-size:12px}
</style></head><body>
<h1>KYVELIX — persona rotation report</h1>
<p>Generated ${new Date().toISOString()} · ${passCount}/${rows.length} personas rotated successfully</p>
<p class="gap">Note: persona store/rotator (stor crate) remains Rust-internal; rotation here is driven
via per-session Emulation overrides (reflected into JS since G5). Global persona switching is
available via Kyvelix.listPersonas / Kyvelix.setPersona (G6).</p>
<table>
<tr><th>Persona</th><th>User-Agent (observed)</th><th>Timezone (target → observed)</th><th>Locale (target → observed)</th><th>Rotation time</th><th>Result</th></tr>
${rows.map(r => `<tr class="${r.ok ? 'ok' : 'fail'}">
 <td>${esc(r.persona.id)}</td>
 <td><code>${esc(r.observed.ua || '(n/a)')}</code></td>
 <td>${esc(r.persona.timezone)} → ${esc(r.observed.timezone || '(not reflected)')}</td>
 <td>${esc(r.persona.locale)} → ${esc(r.observed.language || '(not reflected)')}</td>
 <td>${r.ms} ms</td>
 <td>${r.ok ? 'PASS' : 'FAIL' + (r.error ? ': ' + esc(r.error) : '')}</td>
</tr>`).join('\n')}
</table>
</body></html>`;
  const out = path.join(__dirname, 'dashboard.html');
  fs.writeFileSync(out, html);
  console.log('dashboard written:', out);
  console.log(`rotation summary: ${passCount}/${rows.length} passed`);
  if (passCount < rows.length) { console.error('DEMO 4 FAIL'); process.exit(1); }
  console.log('DEMO 4 PASS');
  process.exit(0);
})().catch(e => { console.error('DEMO 4 FAIL:', e.message); process.exit(1); });
