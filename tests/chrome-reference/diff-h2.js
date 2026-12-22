#!/usr/bin/env node
// KYVELIX-AGENTA-CHROMEREF: M5 H2 fingerprint diff — Chrome-for-Testing 131
// reference vs the KYVELIX engine's declared H2 profile.
//
// Because KYVELIX never negotiates HTTP/2 (ALPN http/1.1 only), there is no
// live capture to diff. This script therefore compares:
//   1. ALPN offered/negotiated
//   2. client SETTINGS: membership, WIRE ORDER, and values
//   3. connection WINDOW_UPDATE delta
//   4. priority mechanism (HEADERS-embedded + `priority:` header vs
//      standalone PRIORITY / PRIORITY_UPDATE frames)
//   5. pseudo-header order and header order
// and emits a plan for what must change to make a live capture possible.
//
// Usage:
//   node tests/chrome-reference/diff-h2.js --chrome tests/chrome-reference/chrome/h2.json \
//        --ours tests/chrome-reference/ours/h2.json \
//        --out-md tests/chrome-reference/reports/m5-h2-fingerprint.md \
//        --out-json tests/chrome-reference/reports/m5-h2-diff.json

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
  process.stderr.write('usage: diff-h2.js --chrome FILE --ours FILE [--out-md F] [--out-json F]\n');
  process.exit(2);
}

const chrome = JSON.parse(fs.readFileSync(CHROME_FILE, 'utf8'));
const ours = JSON.parse(fs.readFileSync(OURS_FILE, 'utf8'));
const C = chrome.h2;
const O = ours.h2;

const findings = [];
function add(severity, area, chromeVal, oursVal, note) {
  findings.push({ severity, area, chrome: chromeVal, ours: oursVal, note });
}

// --- 1. ALPN ---
const cAlpn = C.alpn;
const oAlpn = (O.alpnOffered || []).join(', ');
if (cAlpn !== 'h2') add('P0', 'ALPN', cAlpn, oAlpn, 'Chrome reference did not negotiate h2 — recapture');
else if (!(O.alpnOffered || []).includes('h2'))
  add('P0', 'ALPN', 'h2 negotiated', oAlpn + ' (h2 NOT offered)', 'KYVELIX cannot negotiate HTTP/2 at all — the whole h2 module is unreachable');

// --- 2. SETTINGS ---
const cSettings = C.clientSettings || [];
const oSettings = O.settings || [];
const cIds = cSettings.map((s) => s.id);
const oIds = oSettings.map((s) => s.id);

const missingSettings = cSettings.filter((s) => !oIds.includes(s.id));
const extraSettings = oSettings.filter((s) => !cIds.includes(s.id));
const commonIds = cIds.filter((id) => oIds.includes(id));
const valueDiffs = [];
for (const id of commonIds) {
  const cv = cSettings.find((s) => s.id === id).value;
  const ov = oSettings.find((s) => s.id === id).value;
  if (cv !== ov) valueDiffs.push({ id, name: cSettings.find((s) => s.id === id).name, chrome: cv, ours: ov });
}
const orderDiffers = JSON.stringify(cIds) !== JSON.stringify(oIds);

for (const s of missingSettings)
  add('P0', 'SETTINGS', `id=${s.id} (${s.name}) value=${s.value}`, 'absent', 'Chrome sends this SETTINGS parameter; ours does not');
for (const s of extraSettings)
  add('P1', 'SETTINGS', 'absent', `id=${s.id} (${s.name}) value=${s.value}`, 'ours sends a SETTINGS parameter Chrome does not');
for (const d of valueDiffs)
  add('P1', 'SETTINGS', `${d.name}=${d.chrome}`, `${d.name}=${d.ours}`, 'value mismatch');
if (orderDiffers)
  add('P1', 'SETTINGS-order', cIds.join(','), oIds.join(','), 'SETTINGS are sent in a different wire order (H2 fingerprint element)');

// --- 3. WINDOW_UPDATE ---
const cWU = (C.connectionWindowUpdates || []).find((w) => w.streamId === 0);
if (cWU && O.initialConnectionWindowUpdate !== undefined) {
  if (cWU.delta !== O.initialConnectionWindowUpdate)
    add('P2', 'WINDOW_UPDATE', `delta=${cWU.delta}`, `delta=${O.initialConnectionWindowUpdate}`, 'connection WINDOW_UPDATE delta differs');
  else add('P3', 'WINDOW_UPDATE', `delta=${cWU.delta}`, `delta=${O.initialConnectionWindowUpdate}`, 'match');
}

// --- 4. priority mechanism ---
const cHdr = (C.headersFrames || []).find((h) => h.dir === 'send');
if (cHdr) {
  if (cHdr.hasPriority)
    add('P1', 'PRIORITY', 'priority carried in HEADERS (has_priority=true, exclusive, parent_stream_id, weight) + `priority:` header', O.sendPriority ? 'standalone PRIORITY frames' : 'no PRIORITY frames (send_priority=false)', 'Chrome 131 embeds priority in HEADERS; ours plans standalone frames');
  if (cHdr.priorityHeader)
    add('P1', 'PRIORITY-header', `priority: ${cHdr.priorityHeader}`, O.usePriorityUpdate ? 'PRIORITY_UPDATE frames (RFC 9218)' : 'none', 'Chrome uses the RFC 9218 `priority` request header');
  add('P2', 'PRIORITY-pseudo', cHdr.pseudoOrder.join(' '), 'n/a (not wired)', 'pseudo-header order');
}

// --- ordering / frame sequence ---
const cFrameOrder = (C.frameOrder || []).filter((f) => !f.startsWith('FLOWCTL'));
add('P3', 'FRAME-ORDER', cFrameOrder.join(' | '), 'n/a (not wired)', 'Chrome frame sequence for one page + subresources');

// ---------------------------------------------------------------------------
const bySeverity = { P0: [], P1: [], P2: [], P3: [] };
for (const f of findings) (bySeverity[f.severity] || bySeverity.P3).push(f);

const report = {
  meta: {
    chromeVersion: chrome.meta.browserVersion,
    oursNote: ours.meta.note,
    generatedAt: new Date().toISOString(),
  },
  chromeAlpn: cAlpn,
  oursAlpnOffered: O.alpnOffered,
  chromeSettings: cSettings,
  oursSettings: oSettings,
  settingsComparison: {
    chromeIds: cIds,
    oursIds: oIds,
    missingInOurs: missingSettings,
    extraInOurs: extraSettings,
    valueDiffs,
    orderDiffers,
  },
  findings,
  counts: {
    P0: bySeverity.P0.length,
    P1: bySeverity.P1.length,
    P2: bySeverity.P2.length,
    P3: bySeverity.P3.length,
  },
};

function md() {
  const L = [];
  L.push('# M5 HTTP/2 fingerprint — Chrome-for-Testing 131 reference vs KYVELIX');
  L.push('');
  L.push(`- Chrome reference: \`${chrome.meta.browserVersion}\``);
  L.push(`- TLS fixture: \`${chrome.meta.tlsBase}\` (self-signed, ALPN h2+http/1.1)`);
  L.push(`- Netlog: \`tests/chrome-reference/chrome/h2-netlog.json\` (permanent copy of Chrome's \`--log-net-log\` output)`);
  L.push('');
  L.push('## Headline');
  L.push('');
  L.push('**KYVELIX never negotiates HTTP/2.** Its TLS connector offers ALPN');
  L.push('`http/1.1` only (`crates/net/src/tls.rs:75`), so `crates/net/src/h2/`');
  L.push('(2768 lines: frames/hpack/streams/flow/fingerprint) is unreachable dead');
  L.push('code — `H2Profile` and `build_client_preface` are re-exported from');
  L.push('`crates/net/src/lib.rs:31` but never called by `crates/net/src/client.rs`.');
  L.push('There is therefore no live KYVELIX H2 capture to diff; the comparison');
  L.push('below is Chrome\'s measured wire behaviour vs the engine\'s DECLARED');
  L.push('`H2Profile::chrome_131_windows()`.');
  L.push('');
  L.push('## Chrome 131 measured H2 fingerprint');
  L.push('');
  L.push(`- ALPN negotiated: \`${cAlpn}\``);
  L.push('- Client SETTINGS (wire order):');
  L.push('');
  L.push('  | # | id | name | value |');
  L.push('  |---|---|---|---|');
  cSettings.forEach((s, i) => L.push(`  | ${i} | ${s.id} | ${s.name} | ${s.value} |`));
  L.push('');
  L.push(`- Connection WINDOW_UPDATE: \`delta=${cWU ? cWU.delta : 'n/a'}, stream=0\``);
  L.push(`- Stream IDs used: \`${(C.streamIds || []).join(', ')}\` (odd, +2)`);
  L.push(`- Pings from client: \`${(C.pings || []).length}\``);
  L.push('');
  L.push('### HEADERS frames (client)');
  L.push('');
  L.push('| stream | path | pseudo order | priority hdr | weight | parent | exclusive |');
  L.push('|---|---|---|---|---|---|---|');
  for (const h of (C.headersFrames || []).filter((x) => x.dir === 'send')) {
    const p = h.headers.find((x) => x.name === ':path');
    L.push(`| ${h.streamId} | ${p ? p.value : ''} | ${h.pseudoOrder.join(' ')} | ${h.priorityHeader || '-'} | ${h.weight} | ${h.parentStreamId} | ${h.exclusive} |`);
  }
  L.push('');
  L.push('Header order of the first request (the fingerprintable part):');
  L.push('');
  L.push('```');
  for (const h of (C.headersFrames || []).filter((x) => x.dir === 'send')[0].headers)
    L.push(`${h.name}: ${h.value}`);
  L.push('```');
  L.push('');
  L.push('## Divergences');
  L.push('');
  for (const sev of ['P0', 'P1', 'P2', 'P3']) {
    if (!bySeverity[sev].length) continue;
    L.push(`### ${sev}`);
    L.push('');
    L.push('| area | Chrome 131 | KYVELIX | note |');
    L.push('|---|---|---|---|');
    for (const f of bySeverity[sev]) {
      L.push(`| ${f.area} | ${String(f.chrome).replace(/\|/g, '\\|')} | ${String(f.ours).replace(/\|/g, '\\|')} | ${f.note} |`);
    }
    L.push('');
  }
  L.push('## SETTINGS membership diff');
  L.push('');
  L.push('| id | name | Chrome | KYVELIX |');
  L.push('|---|---|---|---|');
  const allIds = Array.from(new Set([...cIds, ...oIds])).sort((a, b) => a - b);
  for (const id of allIds) {
    const cs = cSettings.find((s) => s.id === id);
    const os = oSettings.find((s) => s.id === id);
    L.push(`| ${id} | ${(cs || os).name} | ${cs ? cs.value : '—'} | ${os ? os.value : '—'} |`);
  }
  L.push('');
  L.push('## What is measurable without new infra');
  L.push('');
  L.push('- Chrome reference: **fully captured** (SETTINGS order/values, WINDOW_UPDATE,');
  L.push('  HEADERS priority fields, pseudo-header order, header order, frame sequence).');
  L.push('- KYVELIX: **nothing at the wire level** — ALPN blocks h2 entirely. The only');
  L.push('  measurable artefact is the declared `H2Profile` struct, compared above.');
  L.push('- A live KYVELIX H2 capture needs no proxy: once ALPN offers `h2`, the same');
  L.push('  `--log-net-log`-style capture can be replaced by a unit test that drives');
  L.push('  `crates/net`\'s h2 client against `tests/chrome-reference/https-fixture-server.js`');
  L.push('  and asserts the emitted frame bytes. That is the recommended gate.');
  L.push('');
  L.push('## Plan to close M5');
  L.push('');
  L.push('1. `crates/net/src/tls.rs`: offer `["h2", "http/1.1"]` (Chrome order) instead of');
  L.push('   `["http/1.1"]`. This is the single blocking change.');
  L.push('2. Wire `crates/net/src/client.rs` to `crates/net/src/h2/` on `h2` ALPN:');
  L.push('   send `build_client_preface(&profile)` (preface + SETTINGS + connection');
  L.push('   WINDOW_UPDATE), then multiplex streams.');
  L.push('3. Align `H2Profile::chrome_131_windows()` with the measured capture:');
  L.push('   - drop `MAX_CONCURRENT_STREAMS` (3) and `MAX_FRAME_SIZE` (5) — Chrome 131');
  L.push('     does not send them;');
  L.push('   - add the randomized unknown SETTINGS id (Chrome sends one per');
  L.push('     connection; value differs every run — treat as "presence", not value);');
  L.push('   - fix `initial_connection_window_update` 15663106 → 15663105;');
  L.push('   - reorder to `1,2,4,6,<unknown>`.');
  L.push('4. Priority: embed in HEADERS (`has_priority`, `exclusive`,');
  L.push('   `parent_stream_id`, `weight`) and emit the RFC 9218 `priority: u=N[, i]`');
  L.push('   header, instead of standalone PRIORITY frames.');
  L.push('5. Add a byte-level frame test asserting the emitted SETTINGS/WINDOW_UPDATE');
  L.push('   bytes against this capture.');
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
