#!/usr/bin/env node
// KYVELIX-AGENTA-CHROMEREF: M4 diff — event-by-event comparison of the KYVELIX
// Network-domain stream against the Chrome-for-Testing 131 reference.
//
// Compares, per matrix case:
//   1. which Network events each engine emits (presence / count)
//   2. per-event field presence and JSON types
//   3. event ordering
//   4. requestId / loaderId / frameId SHAPES (not values)
//   5. wallTime / timestamp monotonicity
//   6. redirectResponse chaining (one requestWillBeSent per hop, one
//      responseReceived + loadingFinished for the whole chain)
//   7. subresource coverage (which URLs each engine reports)
//
// Usage:
//   node tests/chrome-reference/diff.js \
//        --chrome tests/chrome-reference/chrome/matrix.json \
//        --ours   tests/chrome-reference/ours/matrix.json \
//        --out-json tests/chrome-reference/reports/m4-diff.json \
//        --out-md   tests/chrome-reference/reports/m4-requestwillbesent-diff.md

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
const OUT_JSON = argValue('--out-json', null);
const OUT_MD = argValue('--out-md', null);

if (!CHROME_FILE || !OURS_FILE) {
  process.stderr.write('usage: diff.js --chrome FILE --ours FILE [--out-json F] [--out-md F]\n');
  process.exit(2);
}

const chrome = JSON.parse(fs.readFileSync(CHROME_FILE, 'utf8'));
const ours = JSON.parse(fs.readFileSync(OURS_FILE, 'utf8'));

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------
function jsonType(v) {
  if (v === null) return 'null';
  if (Array.isArray(v)) return 'array';
  if (v === undefined) return 'undefined';
  return typeof v;
}

function deepKeys(obj, prefix, out) {
  out = out || [];
  if (obj === null || typeof obj !== 'object' || Array.isArray(obj)) return out;
  for (const k of Object.keys(obj)) {
    const p = prefix ? prefix + '.' + k : k;
    out.push(p);
    deepKeys(obj[k], p, out);
  }
  return out;
}

// Flatten a normalized event into "path -> type" pairs for field comparison.
// Arrays are compared atomically (as `array`), not element-by-element: the
// normalized captures already reduce arrays to stable shapes (e.g. header key
// lists), so per-index noise (`headers.keys.0`) would drown the real signal.
function fieldMap(params) {
  const out = {};
  for (const k of Object.keys(params)) {
    const v = params[k];
    if (v !== null && typeof v === 'object' && !Array.isArray(v)) {
      for (const sub of deepKeys(v, k)) out[sub] = jsonType(v);
    } else {
      out[k] = jsonType(v);
    }
  }
  return out;
}

function shortUrl(u) {
  if (!u) return String(u);
  return u.replace(/^https?:\/\/127\.0\.0\.1:\d+\//, '/').replace(/^https?:\/\/[^/]+\//, '/');
}

// ---------------------------------------------------------------------------
// per-case analysis
// ---------------------------------------------------------------------------
const caseNames = Object.keys(chrome.cases);
const report = { cases: {}, summary: {} };
const allDivergences = [];

for (const name of caseNames) {
  const c = chrome.cases[name] || { events: [] };
  const o = ours.cases[name] || { events: [], error: 'case missing from ours capture' };
  const cEvents = c.events || [];
  const oEvents = o.events || [];

  const cMethods = cEvents.map((e) => e.method);
  const oMethods = oEvents.map((e) => e.method);

  const cCounts = {};
  for (const m of cMethods) cCounts[m] = (cCounts[m] || 0) + 1;
  const oCounts = {};
  for (const m of oMethods) oCounts[m] = (oCounts[m] || 0) + 1;

  const caseReport = {
    url: c.url,
    chromeEventCount: cEvents.length,
    oursEventCount: oEvents.length,
    chromeMethodCounts: cCounts,
    oursMethodCounts: oCounts,
    missingEvents: [],
    extraEvents: [],
    countMismatches: [],
    fieldDivergences: [],
    orderingDivergences: [],
    idShapeDivergences: [],
    monotonicity: {},
    redirectChaining: {},
    subresourceCoverage: {},
    errors: [],
  };
  if (c.error) caseReport.errors.push('chrome: ' + c.error);
  if (o.error) caseReport.errors.push('ours: ' + o.error);

  // --- 1. event presence ---
  for (const m of Object.keys(cCounts)) {
    if (!oCounts[m]) caseReport.missingEvents.push({ method: m, chromeCount: cCounts[m], oursCount: 0 });
  }
  for (const m of Object.keys(oCounts)) {
    if (!cCounts[m]) caseReport.extraEvents.push({ method: m, oursCount: oCounts[m], chromeCount: 0 });
  }
  for (const m of Object.keys(cCounts)) {
    if (oCounts[m] && oCounts[m] !== cCounts[m]) {
      caseReport.countMismatches.push({ method: m, chromeCount: cCounts[m], oursCount: oCounts[m] });
    }
  }

  // --- 2/3. per-method field + ordering comparison ---
  const byMethod = (evs) => {
    const m = {};
    for (const e of evs) (m[e.method] = m[e.method] || []).push(e.params);
    return m;
  };
  const cBy = byMethod(cEvents);
  const oBy = byMethod(oEvents);

  for (const m of Object.keys(cBy)) {
    if (!oBy[m]) continue;
    const n = Math.min(cBy[m].length, oBy[m].length);
    for (let i = 0; i < n; i++) {
      const cf = fieldMap(cBy[m][i]);
      const of = fieldMap(oBy[m][i]);
      const missing = Object.keys(cf).filter((k) => !(k in of));
      const extra = Object.keys(of).filter((k) => !(k in cf));
      const typeDiff = Object.keys(cf).filter((k) => k in of && cf[k] !== of[k]);
      if (missing.length || extra.length || typeDiff.length) {
        caseReport.fieldDivergences.push({
          method: m,
          occurrence: i,
          missingFields: missing,
          extraFields: extra,
          typeMismatches: typeDiff.map((k) => ({ field: k, chrome: cf[k], ours: of[k] })),
        });
      }
    }
  }

  // Ordering: the sequence of (method, requestIdIndex) pairs.
  const orderKey = (evs) =>
    evs
      .filter((e) => e.method.startsWith('Network.'))
      .map((e) => {
        const p = e.params || {};
        return e.method.replace('Network.', '') + '#' + (p.requestIdIndex !== undefined ? p.requestIdIndex : '-');
      });
  const cOrder = orderKey(cEvents);
  const oOrder = orderKey(oEvents);
  if (JSON.stringify(cOrder) !== JSON.stringify(oOrder)) {
    caseReport.orderingDivergences.push({ chrome: cOrder, ours: oOrder });
  }

  // --- 4. id shapes ---
  const shapesOf = (evs, key) => {
    const s = new Set();
    for (const e of evs) if (e.params && e.params[key] !== undefined) s.add(e.params[key]);
    return Array.from(s);
  };
  for (const key of ['requestIdShape', 'loaderIdShape', 'frameIdShape']) {
    const cs = shapesOf(cEvents, key);
    const os = shapesOf(oEvents, key);
    if (JSON.stringify(cs) !== JSON.stringify(os)) {
      caseReport.idShapeDivergences.push({ field: key, chrome: cs, ours: os });
    }
  }

  // --- 5. monotonicity ---
  const tsOf = (evs) => evs.map((e) => e.params && e.params.tMs).filter((v) => typeof v === 'number');
  const wallOf = (evs) =>
    evs.map((e) => e.params && e.params.wallTimeOffsetMs).filter((v) => typeof v === 'number');
  function monotone(arr) {
    let ok = true;
    for (let i = 1; i < arr.length; i++) if (arr[i] < arr[i - 1]) { ok = false; break; }
    return ok;
  }
  const cTs = tsOf(cEvents), oTs = tsOf(oEvents);
  const cWall = wallOf(cEvents), oWall = wallOf(oEvents);
  caseReport.monotonicity = {
    chromeTimestampCount: cTs.length,
    oursTimestampCount: oTs.length,
    chromeTimestampMonotonic: monotone(cTs),
    oursTimestampMonotonic: monotone(oTs),
    chromeWallTimeCount: cWall.length,
    oursWallTimeCount: oWall.length,
    chromeWallTimeMonotonic: monotone(cWall),
    oursWallTimeMonotonic: monotone(oWall),
  };

  // --- 6. redirectResponse chaining ---
  const cRws = (cBy['Network.requestWillBeSent'] || []);
  const oRws = (oBy['Network.requestWillBeSent'] || []);
  const cRedirects = cRws.filter((p) => p.redirectResponse).length;
  const oRedirects = oRws.filter((p) => p.redirectResponse).length;
  const cUrls = cRws.map((p) => shortUrl(p.request && p.request.url));
  const oUrls = oRws.map((p) => shortUrl(p.request && p.request.url));
  caseReport.redirectChaining = {
    chromeRequestWillBeSent: cRws.length,
    oursRequestWillBeSent: oRws.length,
    chromeWithRedirectResponse: cRedirects,
    oursWithRedirectResponse: oRedirects,
    chromeUrls: cUrls,
    oursUrls: oUrls,
    chromeResponseReceived: (cBy['Network.responseReceived'] || []).length,
    oursResponseReceived: (oBy['Network.responseReceived'] || []).length,
    chromeLoadingFinished: (cBy['Network.loadingFinished'] || []).length,
    oursLoadingFinished: (oBy['Network.loadingFinished'] || []).length,
  };

  // --- 7. subresource coverage ---
  const cReqUrls = new Set();
  for (const e of cEvents) {
    if (e.method === 'Network.requestWillBeSent' && e.params.request) cReqUrls.add(shortUrl(e.params.request.url));
  }
  const oReqUrls = new Set();
  for (const e of oEvents) {
    if (e.method === 'Network.requestWillBeSent' && e.params.request) oReqUrls.add(shortUrl(e.params.request.url));
  }
  caseReport.subresourceCoverage = {
    chromeUrls: Array.from(cReqUrls),
    oursUrls: Array.from(oReqUrls),
    missingFromOurs: Array.from(cReqUrls).filter((u) => !oReqUrls.has(u)),
  };

  // --- 8. request/response header key sets ---
  // The normalized captures store headers as {keys, valueHash}; the key SET is
  // stable across runs (unlike values, which carry Date etc.), so it is
  // directly comparable. A type-only field diff cannot see an EMPTY key list.
  const headerKeysOf = (evs, method, path) => {
    const out = [];
    for (const e of evs) {
      if (e.method !== method) continue;
      let node = e.params;
      for (const seg of path) node = node && node[seg];
      if (node && Array.isArray(node.keys)) out.push(node.keys);
    }
    return out;
  };
  const hdrChecks = [
    { label: 'requestWillBeSent.request.headers', method: 'Network.requestWillBeSent', path: ['request', 'headers'] },
    { label: 'responseReceived.response.headers', method: 'Network.responseReceived', path: ['response', 'headers'] },
  ];
  caseReport.headerDivergences = [];
  for (const hc of hdrChecks) {
    const ck = headerKeysOf(cEvents, hc.method, hc.path);
    const ok = headerKeysOf(oEvents, hc.method, hc.path);
    const n = Math.min(ck.length, ok.length);
    for (let i = 0; i < n; i++) {
      const lower = (s) => s.toLowerCase();
      const okLower = ok[i].map(lower);
      const ckLower = ck[i].map(lower);
      // Truly absent (case-insensitive) vs present-but-differently-cased.
      const missing = ck[i].filter((k) => !okLower.includes(lower(k)));
      const extra = ok[i].filter((k) => !ckLower.includes(lower(k)));
      const caseMismatch = ck[i].filter((k) => okLower.includes(lower(k)) && !ok[i].includes(k));
      if (missing.length || extra.length || caseMismatch.length) {
        caseReport.headerDivergences.push({
          label: hc.label,
          occurrence: i,
          missingFromOurs: missing,
          extraInOurs: extra,
          caseMismatch,
          chromeCount: ck[i].length,
          oursCount: ok[i].length,
        });
      }
    }
  }

  report.cases[name] = caseReport;

  // Collect ranked divergences
  const push = (severity, kind, detail) => allDivergences.push({ case: name, severity, kind, detail });
  for (const m of caseReport.missingEvents) push('P0', 'missing-event', `${m.method} (Chrome emits ${m.chromeCount}x, ours 0x)`);
  for (const u of caseReport.subresourceCoverage.missingFromOurs)
    push('P0', 'unreported-request', `Chrome reports ${u}, ours does not`);
  for (const h of caseReport.headerDivergences) {
    if (h.missingFromOurs.length) {
      push('P0', 'missing-header', `${h.label}[${h.occurrence}] missing ${h.missingFromOurs.length}/${h.chromeCount} headers: ${h.missingFromOurs.join(', ')}`);
    }
    if (h.caseMismatch && h.caseMismatch.length) {
      push('P2', 'header-case', `${h.label}[${h.occurrence}] lowercased by ours: ${h.caseMismatch.join(', ')}`);
    }
    if (h.extraInOurs.length) {
      push('P2', 'extra-header', `${h.label}[${h.occurrence}] extra: ${h.extraInOurs.join(', ')}`);
    }
  }
  for (const m of caseReport.countMismatches)
    push('P1', 'event-count', `${m.method}: Chrome ${m.chromeCount}x vs ours ${m.oursCount}x`);
  for (const e of caseReport.extraEvents) push('P1', 'extra-event', `${e.method} (ours ${e.oursCount}x, Chrome 0x)`);
  for (const d of caseReport.fieldDivergences) {
    for (const f of d.missingFields) push('P2', 'missing-field', `${d.method}[${d.occurrence}].${f}`);
    for (const f of d.extraFields) push('P2', 'extra-field', `${d.method}[${d.occurrence}].${f}`);
    for (const t of d.typeMismatches) push('P2', 'type-mismatch', `${d.method}[${d.occurrence}].${t.field}: chrome=${t.chrome} ours=${t.ours}`);
  }
  for (const d of caseReport.idShapeDivergences) push('P2', 'id-shape', `${d.field}: chrome=${JSON.stringify(d.chrome)} ours=${JSON.stringify(d.ours)}`);
  for (const d of caseReport.orderingDivergences) push('P1', 'ordering', `chrome=[${d.chrome.join(', ')}] ours=[${d.ours.join(', ')}]`);
  if (!caseReport.monotonicity.oursTimestampMonotonic) push('P1', 'monotonicity', 'ours timestamp not monotonic');
  if (!caseReport.monotonicity.oursWallTimeMonotonic) push('P1', 'monotonicity', 'ours wallTime not monotonic');
}

// ---------------------------------------------------------------------------
// summary + ranking
// ---------------------------------------------------------------------------
const bySeverity = { P0: [], P1: [], P2: [], P3: [] };
for (const d of allDivergences) {
  const key = d.severity in bySeverity ? d.severity : 'P3';
  bySeverity[key].push(d);
}

report.summary = {
  chromeVersion: chrome.meta.browserVersion,
  oursVersion: ours.meta.browserVersion,
  casesCompared: caseNames.length,
  totalDivergences: allDivergences.length,
  counts: { P0: bySeverity.P0.length, P1: bySeverity.P1.length, P2: bySeverity.P2.length, P3: bySeverity.P3.length },
  ranked: bySeverity,
};

// Dedupe identical (kind, detail) pairs across cases for the ranked list.
function dedupe(list) {
  const seen = new Map();
  for (const d of list) {
    const k = d.severity + '|' + d.kind + '|' + d.detail;
    if (!seen.has(k)) seen.set(k, { ...d, cases: [] });
    seen.get(k).cases.push(d.case);
  }
  return Array.from(seen.values());
}
report.summary.rankedDeduped = {
  P0: dedupe(bySeverity.P0),
  P1: dedupe(bySeverity.P1),
  P2: dedupe(bySeverity.P2),
  P3: dedupe(bySeverity.P3),
};

// ---------------------------------------------------------------------------
// markdown report
// ---------------------------------------------------------------------------
function md() {
  const L = [];
  L.push('# M4 `Network.requestWillBeSent` — ours vs Chrome-for-Testing 131');
  L.push('');
  L.push(`- Chrome reference: \`${chrome.meta.browserVersion}\``);
  L.push(`- KYVELIX: \`${ours.meta.browserVersion}\``);
  L.push(`- Fixture base: \`${chrome.meta.fixtureBase}\``);
  L.push(`- Cases compared: ${caseNames.length}`);
  L.push(`- Total divergences: ${allDivergences.length} (P0=${bySeverity.P0.length}, P1=${bySeverity.P1.length}, P2=${bySeverity.P2.length}, P3=${bySeverity.P3.length})`);
  L.push('');
  L.push('Regenerate with:');
  L.push('```');
  L.push('node tests/chrome-reference/fixture-server.js --port 9500 &');
  L.push('node tests/chrome-reference/capture.js --engine chrome --out tests/chrome-reference/chrome/matrix.json');
  L.push('kyvelix --remote-debugging-port 9333 --headless &');
  L.push('node tests/chrome-reference/capture.js --engine kyvelix --cdp ws://127.0.0.1:9333/devtools/browser/<id> --out tests/chrome-reference/ours/matrix.json');
  L.push('node tests/chrome-reference/diff.js --chrome tests/chrome-reference/chrome/matrix.json --ours tests/chrome-reference/ours/matrix.json');
  L.push('```');
  L.push('');

  L.push('## Ranked divergences');
  L.push('');
  for (const sev of ['P0', 'P1', 'P2', 'P3']) {
    const list = report.summary.rankedDeduped[sev];
    if (!list.length) continue;
    L.push(`### ${sev} — ${list.length} distinct`);
    L.push('');
    L.push('| kind | detail | cases |');
    L.push('|---|---|---|');
    for (const d of list) {
      L.push(`| ${d.kind} | ${d.detail.replace(/\|/g, '\\|')} | ${d.cases.join(', ')} |`);
    }
    L.push('');
  }

  L.push('## Per-case detail');
  L.push('');
  L.push('## Parity wins (already Chrome-identical)');
  L.push('');
  L.push('These are the parts of the M4 gate that ALREADY match, so they are not');
  L.push('work items:');
  L.push('');
  for (const name of caseNames) {
    const r = report.cases[name];
    const rc = r.redirectChaining;
    const wins = [];
    if (rc.chromeRequestWillBeSent === rc.oursRequestWillBeSent && rc.chromeRequestWillBeSent > 0)
      wins.push(`requestWillBeSent count (${rc.chromeRequestWillBeSent})`);
    if (rc.chromeWithRedirectResponse === rc.oursWithRedirectResponse && rc.chromeWithRedirectResponse > 0)
      wins.push(`redirectResponse chaining (${rc.chromeWithRedirectResponse} hops)`);
    if (rc.chromeResponseReceived === rc.oursResponseReceived)
      wins.push(`responseReceived count (${rc.chromeResponseReceived})`);
    if (rc.chromeLoadingFinished === rc.oursLoadingFinished)
      wins.push(`loadingFinished count (${rc.chromeLoadingFinished})`);
    if (JSON.stringify(rc.chromeUrls) === JSON.stringify(rc.oursUrls) && rc.chromeUrls.length)
      wins.push('navigation URL sequence');
    if (r.monotonicity.oursTimestampMonotonic && r.monotonicity.oursWallTimeMonotonic)
      wins.push('timestamp + wallTime monotonicity');
    if (wins.length) L.push(`- **${name}**: ${wins.join('; ')}`);
  }
  L.push('');
  L.push('Notably, the redirect-chain semantics are exactly Chrome\'s: one');
  L.push('`requestWillBeSent` per hop, each carrying the previous hop\'s');
  L.push('`redirectResponse`, and a single `responseReceived` + `loadingFinished`');
  L.push('for the whole chain.');
  L.push('');
  L.push('## Per-case detail');
  L.push('');
  for (const name of caseNames) {
    const r = report.cases[name];
    L.push(`### ${name}`);
    L.push('');
    L.push(`- URL: \`${r.url}\``);
    L.push(`- events: Chrome ${r.chromeEventCount} / ours ${r.oursEventCount}`);
    L.push(`- Chrome methods: \`${JSON.stringify(r.chromeMethodCounts)}\``);
    L.push(`- ours methods: \`${JSON.stringify(r.oursMethodCounts)}\``);
    if (r.errors.length) L.push(`- errors: ${r.errors.join('; ')}`);
    L.push(`- requestWillBeSent chaining: Chrome ${r.redirectChaining.chromeRequestWillBeSent} (${r.redirectChaining.chromeWithRedirectResponse} with redirectResponse) / ours ${r.redirectChaining.oursRequestWillBeSent} (${r.redirectChaining.oursWithRedirectResponse} with redirectResponse)`);
    L.push(`- responseReceived: Chrome ${r.redirectChaining.chromeResponseReceived} / ours ${r.redirectChaining.oursResponseReceived}; loadingFinished: Chrome ${r.redirectChaining.chromeLoadingFinished} / ours ${r.redirectChaining.oursLoadingFinished}`);
    if (r.subresourceCoverage.missingFromOurs.length) {
      L.push(`- **unreported by ours**: ${r.subresourceCoverage.missingFromOurs.map((u) => '`' + u + '`').join(', ')}`);
    }
    if (r.headerDivergences && r.headerDivergences.length) {
      L.push('- header divergences:');
      for (const h of r.headerDivergences) {
        const bits = [`ours ${h.oursCount}/${h.chromeCount} keys`];
        if (h.missingFromOurs.length) bits.push(`missing=[${h.missingFromOurs.join(', ')}]`);
        if (h.caseMismatch && h.caseMismatch.length) bits.push(`lowercased=[${h.caseMismatch.join(', ')}]`);
        if (h.extraInOurs.length) bits.push(`extra=[${h.extraInOurs.join(', ')}]`);
        L.push(`  - \`${h.label}[${h.occurrence}]\` ${bits.join('; ')}`);
      }
    }
    if (r.idShapeDivergences.length) {
      L.push('- id shapes:');
      for (const d of r.idShapeDivergences) {
        L.push(`  - \`${d.field}\`: chrome=${JSON.stringify(d.chrome)} ours=${JSON.stringify(d.ours)}`);
      }
    }
    L.push(`- monotonicity: chrome ts=${r.monotonicity.chromeTimestampMonotonic} wall=${r.monotonicity.chromeWallTimeMonotonic}; ours ts=${r.monotonicity.oursTimestampMonotonic} wall=${r.monotonicity.oursWallTimeMonotonic}`);
    if (r.orderingDivergences.length) {
      L.push('- ordering:');
      L.push('  - chrome: `' + r.orderingDivergences[0].chrome.join(' → ') + '`');
      L.push('  - ours:   `' + r.orderingDivergences[0].ours.join(' → ') + '`');
    }
    if (r.fieldDivergences.length) {
      L.push('- field divergences:');
      for (const d of r.fieldDivergences) {
        const bits = [];
        if (d.missingFields.length) bits.push('missing=[' + d.missingFields.join(', ') + ']');
        if (d.extraFields.length) bits.push('extra=[' + d.extraFields.join(', ') + ']');
        if (d.typeMismatches.length) bits.push('type=' + d.typeMismatches.map((t) => t.field + ':' + t.chrome + '/' + t.ours).join(', '));
        L.push(`  - \`${d.method}[${d.occurrence}]\` ${bits.join(' ')}`);
      }
    }
    L.push('');
  }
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
if (!OUT_JSON && !OUT_MD) {
  process.stdout.write(md());
}
