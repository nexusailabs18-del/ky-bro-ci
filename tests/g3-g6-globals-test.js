// G3–G6 regression test (WORKTRACK backlog):
//   G3: screen / navigator.plugins / navigator.mimeTypes defined (fp prelude)
//   G4: Intl shim present (quickjs-ng has no ICU) with persona timezone
//   G5: Emulation.setTimezoneOverride / setLocaleOverride reflected into JS
//   G6: Kyvelix.listPersonas / Kyvelix.setPersona CDP surface
// Raw CDP over stock playwright-core.
//
// Usage:
//   kyvelix --remote-debugging-port=9555 &
//   node g3-g6-globals-test.js
const { chromium } = require('playwright-core');

const PORT = process.env.KYVELIX_PORT || 9555;

let failures = 0;
function check(label, ok, detail) {
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${label}${ok ? '' : ' — ' + detail}`);
  if (!ok) failures++;
}

(async () => {
  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${PORT}`);
  const session = await browser.newBrowserCDPSession();
  const { targetId } = await session.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await session.send('Target.attachToTarget', { targetId, flatten: true });
  const send = (m, p) => session.send(m, p, { sessionId });
  const evalJs = async (expression) => {
    const r = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
    if (r.exceptionDetails) throw new Error('eval exception: ' + JSON.stringify(r.exceptionDetails));
    return r.result && r.result.value;
  };

  // ---- G3: screen + plugins + mimeTypes ----
  const g3 = JSON.parse(await evalJs(`JSON.stringify({
    sw: screen.width, sh: screen.height, cd: screen.colorDepth, pd: screen.pixelDepth,
    aw: screen.availWidth, ah: screen.availHeight,
    plugins: navigator.plugins.length, mimeTypes: navigator.mimeTypes.length,
    plugin0: navigator.plugins[0] && navigator.plugins[0].name,
    mt0: navigator.mimeTypes[0] && navigator.mimeTypes[0].type,
  })`));
  check('G3 screen.width=1920', g3.sw === 1920, JSON.stringify(g3));
  check('G3 screen.height=1080', g3.sh === 1080, JSON.stringify(g3));
  check('G3 screen.colorDepth=24', g3.cd === 24, JSON.stringify(g3));
  check('G3 navigator.plugins.length > 0', g3.plugins > 0, JSON.stringify(g3));
  check('G3 navigator.mimeTypes.length > 0', g3.mimeTypes > 0, JSON.stringify(g3));
  check('G3 PDF plugin present', /PDF/.test(g3.plugin0 || '') || /pdf/i.test(g3.mt0 || ''), JSON.stringify(g3));

  // ---- G4: Intl shim, persona-consistent timezone (Chrome131Win11 = America/Los_Angeles) ----
  const g4 = JSON.parse(await evalJs(`JSON.stringify({
    intl: typeof Intl,
    dtf: typeof Intl.DateTimeFormat,
    nf: typeof Intl.NumberFormat,
    tz: Intl.DateTimeFormat().resolvedOptions().timeZone,
    locale: Intl.DateTimeFormat().resolvedOptions().locale,
    lang: navigator.language,
    fmt: Intl.DateTimeFormat().format(new Date(0)),
    num: new Intl.NumberFormat('en-US').format(1234567.891),
  })`));
  check('G4 Intl defined', g4.intl === 'object', JSON.stringify(g4));
  check('G4 Intl.DateTimeFormat defined', g4.dtf === 'function', JSON.stringify(g4));
  check('G4 Intl.NumberFormat defined', g4.nf === 'function', JSON.stringify(g4));
  check('G4 timeZone is a real tz string', typeof g4.tz === 'string' && g4.tz.includes('/'), JSON.stringify(g4));
  check('G4 persona timezone (America/Los_Angeles)', g4.tz === 'America/Los_Angeles', JSON.stringify(g4));
  check('G4 locale matches navigator.language', g4.locale === g4.lang, JSON.stringify(g4));
  check('G4 NumberFormat groups', g4.num === '1,234,567.891', JSON.stringify(g4));

  // ---- G5: Emulation.setTimezoneOverride reflected into JS ----
  await send('Emulation.setTimezoneOverride', { timezoneId: 'Asia/Tokyo' });
  const tz2 = await evalJs(`Intl.DateTimeFormat().resolvedOptions().timeZone`);
  check('G5 setTimezoneOverride(Asia/Tokyo) reflected', tz2 === 'Asia/Tokyo', String(tz2));
  const off2 = await evalJs(`new Date(0).getTimezoneOffset()`);
  check('G5 getTimezoneOffset follows (-540)', off2 === -540, String(off2));

  // ---- G5: Emulation.setLocaleOverride reflected into JS ----
  await send('Emulation.setLocaleOverride', { locale: 'de-DE' });
  const lang2 = await evalJs(`navigator.language`);
  check('G5 setLocaleOverride(de-DE) → navigator.language', lang2 === 'de-DE', String(lang2));
  const loc2 = await evalJs(`Intl.DateTimeFormat().resolvedOptions().locale`);
  check('G5 Intl locale follows override', loc2 === 'de-DE', String(loc2));

  // ---- G6: Kyvelix.listPersonas / Kyvelix.setPersona ----
  const lp = await session.send('Kyvelix.listPersonas');
  check('G6 listPersonas returns personas', Array.isArray(lp.personas) && lp.personas.length >= 5, JSON.stringify(lp));
  check('G6 default persona is chrome131-win11', lp.active === 'chrome131-win11', JSON.stringify(lp.active));

  const sp = await session.send('Kyvelix.setPersona', { name: 'chrome131-macos' });
  check('G6 setPersona ok', sp.active === 'chrome131-macos', JSON.stringify(sp));
  const ua2 = await evalJs(`navigator.userAgent`);
  check('G6 UA switched to Mac', typeof ua2 === 'string' && ua2.includes('Macintosh'), String(ua2));

  // Unknown persona → clean error
  let errOk = false;
  try { await session.send('Kyvelix.setPersona', { name: 'netscape-navigator' }); }
  catch (e) { errOk = /Unknown persona/.test(e.message); }
  check('G6 unknown persona errors cleanly', errOk, '');

  // Restore default for any subsequent consumers of this engine instance.
  await session.send('Kyvelix.setPersona', { name: 'chrome131-win11' });

  await browser.close?.();
  if (failures > 0) { console.error(`G3-G6-GLOBALS FAIL (${failures} checks)`); process.exit(1); }
  console.log('G3-G6-GLOBALS PASS');
  process.exit(0);
})().catch(e => { console.error('G3-G6-GLOBALS FAIL:', e.message); process.exit(1); });
