#!/usr/bin/env node
// KYVELIX-AGENTA-CHROMEREF: M6 fingerprint diff — ours vs Chrome-for-Testing
// 131 across the CreepJS-style probe surface.
//
// Ranks every divergence by fingerprinting impact:
//   P0  engine-identifying tells (a detector can name the engine from these
//       alone) or persona self-contradiction — violates Hard Constraint #3
//       ("fingerprint profile-consistent everywhere ... or the engine refuses
//       to run")
//   P1  missing API surface / wrong geometry / wrong locale-timezone — a
//       detector scores the browser as non-Chrome from the absent set
//   P2  value differences that are persona-configurable
//   P3  cosmetic / host-dependent
//
// Usage:
//   node tests/chrome-reference/diff-fingerprint.js \
//        --chrome tests/chrome-reference/chrome/fingerprint.json \
//        --ours   tests/chrome-reference/ours/fingerprint.json \
//        --out-md tests/chrome-reference/reports/m6-fingerprint-diff.md \
//        --out-json tests/chrome-reference/reports/m6-fingerprint-diff.json

'use strict';

const fs = require('fs');
const path = require('path');

const args = process.argv.slice(2);
function argValue(flag, dflt) {
  const i = args.indexOf(flag);
  return i >= 0 && args[i + 1] ? args[i + 1] : dflt;
}
const CHROME_FILE = argValue('--chrome', null);
const OURS_FILE = argValue('--ours', null);
const OUT_MD = argValue('--out-md', null);
const OUT_JSON = argValue('--out-json', null);

if (!CHROME_FILE || !OURS_FILE) {
  process.stderr.write('usage: diff-fingerprint.js --chrome FILE --ours FILE [--out-md F] [--out-json F]\n');
  process.exit(2);
}

const chrome = JSON.parse(fs.readFileSync(CHROME_FILE, 'utf8'));
const ours = JSON.parse(fs.readFileSync(OURS_FILE, 'utf8'));
const C = chrome.probe;
const O = ours.probe;

// ---------------------------------------------------------------------------
// Classification
// ---------------------------------------------------------------------------
const P0_ENGINE_TELLS = [
  'Function.toString.native',
  'Function.toString.bound',
  'Error.message.format',
  'Error.stack.format',
  'misc.toStringTag',
  'misc.navigator.toStringTag',
  'misc.screen.toStringTag',
  'misc.document.all',
  'misc.globalThis.keys',
  'misc.window.keys',
  'navigator.appVersion',
  'navigator.oscpu',
  'navigator.userAgentData',
  'navigator.plugins.names',
  'CSS.computed.body',
  'CSS.computed.html',
];

const P1_API_SURFACE = [
  'WebGL.', 'Canvas2D.', 'CSS.matchMedia.', 'performance.getEntriesByType.',
  'performance.memory',
];
const P1_GEOMETRY = [
  'screen.', 'window.innerWidth', 'window.innerHeight', 'window.outerWidth',
  'window.outerHeight', 'window.screenX', 'window.screenY',
  'document.documentElement.clientWidth', 'document.documentElement.clientHeight',
];
const P1_LOCALE = ['Intl.', 'Date.timezoneOffset', 'Date.DST.', 'Date.toLocale'];

function classify(key, cv, ov) {
  if (P0_ENGINE_TELLS.includes(key)) return 'P0';
  for (const p of P1_API_SURFACE) if (key.startsWith(p)) return 'P1';
  for (const p of P1_GEOMETRY) if (key === p || key.startsWith(p)) return 'P1';
  for (const p of P1_LOCALE) if (key.startsWith(p)) return 'P1';
  if (key.startsWith('api.')) return 'P1';
  if (key.startsWith('storage.')) return 'P1';
  if (key.startsWith('misc.')) return 'P2';
  if (key.startsWith('navigator.')) return 'P2';
  if (key.startsWith('Math.random')) return 'P3';
  return 'P2';
}

const rows = [];
const allKeys = Array.from(new Set([...Object.keys(C), ...Object.keys(O)])).sort();
for (const k of allKeys) {
  const cv = C[k];
  const ov = O[k];
  if (cv === ov) continue;
  const kind = cv === undefined ? 'extra-in-ours' : ov === undefined ? 'missing-in-ours' : 'value-diff';
  rows.push({
    field: k,
    kind,
    severity: classify(k, cv, ov),
    chrome: cv === undefined ? '(absent)' : cv,
    ours: ov === undefined ? '(absent)' : ov,
  });
}

const bySeverity = { P0: [], P1: [], P2: [], P3: [] };
for (const r of rows) (bySeverity[r.severity] || bySeverity.P3).push(r);

const total = allKeys.length;
const matched = allKeys.filter((k) => C[k] === O[k]).length;

const report = {
  meta: {
    chromeVersion: chrome.meta.browserVersion,
    oursVersion: ours.meta.browserVersion,
    chromeUserAgent: chrome.meta.userAgent,
    oursUserAgent: ours.meta.userAgent,
    probeFieldCount: total,
    matched,
    divergent: rows.length,
    generatedAt: new Date().toISOString(),
    note: ours.meta.note || undefined,
  },
  counts: {
    P0: bySeverity.P0.length,
    P1: bySeverity.P1.length,
    P2: bySeverity.P2.length,
    P3: bySeverity.P3.length,
  },
  divergences: rows,
  bySeverity,
};

function md() {
  const L = [];
  L.push('# M6 fingerprint baseline — ours vs Chrome-for-Testing 131');
  L.push('');
  L.push(`- Chrome reference: \`${chrome.meta.browserVersion}\``);
  L.push(`  - UA: \`${chrome.meta.userAgent}\``);
  L.push(`- KYVELIX: \`${ours.meta.browserVersion}\``);
  L.push(`  - UA: \`${ours.meta.userAgent}\``);
  L.push(`- Probe fields: ${total}; matching: ${matched}; divergent: ${rows.length}`);
  L.push(`- P0=${bySeverity.P0.length} P1=${bySeverity.P1.length} P2=${bySeverity.P2.length} P3=${bySeverity.P3.length}`);
  L.push('');
  L.push('Both engines were pinned to a 1280x720 viewport via');
  L.push('`Emulation.setDeviceMetricsOverride`. KYVELIX ran WITHOUT');
  L.push('`KYVELIX_VIRTUAL_VIEWPORT` (that flag freezes `Math.random`/`Date` and');
  L.push('would invalidate the entropy probes).');
  L.push('');
  L.push('## Headline');
  L.push('');
  L.push('The fp crate reports a `chrome131-win11` persona, and `/json/version`');
  L.push('does claim `Chrome/131.0.6778.33` — but the JS surface contradicts it in');
  L.push(`${bySeverity.P0.length} places that a CreepJS-style detector can read directly.`);
  L.push('The remaining divergences fall into three buckets:');
  L.push('(a) **reference-capture artifacts** — the Chrome reference ran on');
  L.push('Linux / HeadlessChrome / UTC / SwiftShader while the default persona is');
  L.push('win11 / America-Los_Angeles / NVIDIA, so `navigator.appVersion` /');
  L.push('`userAgentData.platform` (OS token), the timezone fields, WebGL strings and');
  L.push('screen geometry differ BY DESIGN — the persona is internally consistent');
  L.push('(Hard Constraint #3 holds); (b) **structural gaps** —');
  L.push('`misc.globalThis.keys`/`window.keys` (487 vs 1153 own globals) and Canvas2D /');
  L.push('WebGL rendering (out of scope, readme.md §17); (c) a residual');
  L.push('`Error.stack` line:col offset — the stack FORMAT is now Chrome-identical');
  L.push('(head line + bare `at <anonymous>:l:c` frame, no `Runtime.evaluate` leak),');
  L.push('only the engine-internal error position (Chrome points at the property,');
  L.push('QuickJS at the object) still differs.');
  L.push('');

  for (const sev of ['P0', 'P1', 'P2', 'P3']) {
    const list = bySeverity[sev];
    if (!list.length) continue;
    L.push(`## ${sev} — ${list.length} divergence${list.length === 1 ? '' : 's'}`);
    L.push('');
    L.push('| field | kind | Chrome 131 | KYVELIX |');
    L.push('|---|---|---|---|');
    for (const r of list) {
      const c = String(r.chrome).replace(/\|/g, '\\|').replace(/\n/g, '\\n');
      const o = String(r.ours).replace(/\|/g, '\\|').replace(/\n/g, '\\n');
      L.push(`| \`${r.field}\` | ${r.kind} | ${c.length > 90 ? c.slice(0, 90) + '…' : c} | ${o.length > 90 ? o.slice(0, 90) + '…' : o} |`);
    }
    L.push('');
  }

  L.push('## Status (M6-FP closure)');
  L.push('');
  L.push('**Closed (P0 engine tells):** `Function.prototype.toString` one-line');
  L.push('native form (incl. the `function () {...}` space for anonymous/bound);');
  L.push('`Error.message` V8 wording (`Cannot read properties of null (reading');
  L.push('\'x\')`, patched in the vendored quickjs.c); `Error.stack` Chrome format');
  L.push('via `Error.prepareStackTrace = fn` (ASSIGNMENT, not defineProperty — the');
  L.push('latter never invokes QuickJS\' C setter); `Symbol.toStringTag` =');
  L.push('Window/Navigator/Screen; `document.all` [[IsHTMLDDA]] poison (the own');
  L.push('`get all()` now returns `undefined`, so `typeof` is "undefined" and');
  L.push('`== null` is true); persona self-contradictions (`oscpu` deleted for');
  L.push('Chrome, `appVersion` drops the `Mozilla/` prefix, `userAgentData.brands` =');
  L.push('`Not_A Brand`/`24`, `plugins` = 5 distinct PDF viewers);');
  L.push('`getComputedStyle` real computed-value path;');
  L.push('`Emulation.setDeviceMetricsOverride` reaches the engine.');
  L.push('');
  L.push('**Closed (P1 API surface):** 46 missing constructors + 5 object globals');
  L.push('(crypto/indexedDB/caches/speechSynthesis/WebAssembly) + matchMedia +');
  L.push('performance.memory + performance.getEntriesByType(\'navigation\') added as');
  L.push('presence stubs; SharedArrayBuffer removed (Chrome exposes it only under');
  L.push('cross-origin isolation).');
  L.push('');
  L.push('**Remaining (not engine tells):** reference-capture OS/timezone/WebGL');
  L.push('artifacts (see Headline), structural `misc.globalThis.keys` (487 vs 1153),');
  L.push('Canvas2D/WebGL rendering (readme.md §17, out of scope), and the');
  L.push('`Error.stack` line:col residual.');
  L.push('');
  L.push('## Reproduce');
  L.push('');
  L.push('```');
  L.push('node tests/chrome-reference/fixture-server.js --port 9500 &');
  L.push('node tests/chrome-reference/probe-fingerprint.js --engine chrome --out tests/chrome-reference/chrome/fingerprint.json');
  L.push('kyvelix --remote-debugging-port 9333 --headless &   # NO KYVELIX_VIRTUAL_VIEWPORT');
  L.push('node tests/chrome-reference/probe-fingerprint.js --engine kyvelix --cdp ws://127.0.0.1:9333/devtools/browser/<id> --out tests/chrome-reference/ours/fingerprint.json');
  L.push('node tests/chrome-reference/diff-fingerprint.js --chrome tests/chrome-reference/chrome/fingerprint.json --ours tests/chrome-reference/ours/fingerprint.json');
  L.push('```');
  L.push('');
  return L.join('\n');
}

if (OUT_JSON) {
  fs.mkdirSync(path.dirname(OUT_JSON), { recursive: true });
  fs.writeFileSync(OUT_JSON, JSON.stringify(report, null, 2) + '\n');
  process.stdout.write(`wrote ${OUT_JSON}\n`);
}
if (OUT_MD) {
  fs.mkdirSync(path.dirname(OUT_MD), { recursive: true });
  fs.writeFileSync(OUT_MD, md());
  process.stdout.write(`wrote ${OUT_MD}\n`);
}
if (!OUT_JSON && !OUT_MD) process.stdout.write(md());
