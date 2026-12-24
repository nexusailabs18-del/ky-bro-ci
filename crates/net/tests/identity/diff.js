#!/usr/bin/env node
// KYVELIX-WKA29: field-by-field diff of two captures (Chrome 131 vs ours).
//
// Usage: node diff.js --chrome chrome.json --ours ours.json [--json out.json]
//
// Every row is { field, ours, chrome, match }. Volatile-by-design fields
// (GREASE ids/values, key-share key bytes, random, session ids) are compared
// structurally: presence/position/family, never literal value.
'use strict';

const fs = require('fs');

const args = process.argv.slice(2);
const arg = (f, d) => { const i = args.indexOf(f); return i >= 0 && args[i + 1] !== undefined ? args[i + 1] : d; };
const CH = arg('--chrome', null);
const OU = arg('--ours', null);
const JSONOUT = arg('--json', null);
const LABEL = arg('--label', '');

const ch = JSON.parse(fs.readFileSync(CH, 'utf8'));
const ou = JSON.parse(fs.readFileSync(OU, 'utf8'));

// Pick the representative connections: first fresh (no PSK) with ALPN, first resumed.
function pick(cap) {
  const conns = cap.connections.filter((c) => c.raw_client_hello && c.negotiated && c.negotiated.alpn);
  const fresh = conns.find((c) => !c.raw_client_hello.has_psk);
  const resumed = conns.find((c) => c.raw_client_hello.has_psk);
  return { fresh, resumed };
}
const A = pick(ch);
const B = pick(ou);

const rows = [];
const row = (field, ours, chrome, match) => rows.push({ field, ours, chrome, match: match === undefined ? String(ours) === String(chrome) : match });

function tlsRows(side, tag) {
  const a = A[tag], b = B[tag];
  if (!a || !b) { row(`${tag}: presence`, !!b, !!a, !!(a && b)); return; }
  const pa = a.raw_client_hello.pin, pb = b.raw_client_hello.pin;
  const degrease = (v) => String(v ?? '').split(',').map((x) => (/^[0-9a-f]{4}$/.test(x) && (parseInt(x, 16) & 0x0f0f) === 0x0a0a ? 'GREASE' : x)).join(',');
  const cmp = (k, field, norm) => {
    const x = degrease(norm ? norm(pb[k]) : pb[k]);
    const y = degrease(norm ? norm(pa[k]) : pa[k]);
    row(`${tag}: ${field}`, x, y);
  };
  cmp('legacy_version', 'legacy_version');
  cmp('ciphers', 'cipher suites (wire order)', (v) => String(v));
  cmp('extension_order', 'extension set (sorted; Chrome shuffles order)', (v) =>
    String(v).split(',').filter((x) => x !== 'GREASE').sort().join(','));
  cmp('groups', 'supported_groups');
  cmp('sigalgs', 'signature_algorithms');
  cmp('versions', 'supported_versions');
  cmp('alpn', 'ALPN list');
  cmp('alps', 'ALPS codepoint+protocols');
  cmp('key_share_groups', 'key_share groups');
  cmp('psk_kex_modes', 'psk_key_exchange_modes');
  cmp('compress_cert', 'compress_certificate');
  cmp('point_formats', 'ec_point_formats');
  cmp('session_id_len', 'legacy session_id length');
  cmp('has_session_ticket', 'session_ticket ext present');
  cmp('ja4', 'JA4');
  // GREASE shape
  const shape = (r) => {
    const ext = r.extension_order;
    return [
      `ext_first=${ext[0]}`, `ext_last=${ext[ext.length - 1]}`,
      `grease_ext_n=${ext.filter((x) => x === 'GREASE').length}`,
      `grease_cipher_pos=${r.grease_cipher_positions.join('|') || '-'}`,
      `grease_group_pos=${(r.pin.groups || '').split(',').indexOf('GREASE')}`,
      `grease_version_pos=${(r.pin.versions || '').split(',').indexOf('GREASE')}`,
      `grease_keyshare=${(r.pin.key_share_groups || '').split(',')[0] === 'GREASE'}`,
    ].join(';');
  };
  const sa = shape(a.raw_client_hello);
  const sb = shape(b.raw_client_hello);
  row(`${tag}: GREASE shape`, sb, sa, sb === sa);
  // extension bodies (lengths of the fixed-shape extensions)
  const lens = (r) => r.extensions.filter((e) => e.name !== 'GREASE').map((e) => `${e.hex}:${e.len}`).join(',');
  const la = lens(a.raw_client_hello).split(',').sort().join(',');
  const lb = lens(b.raw_client_hello).split(',').sort().join(',');
  row(`${tag}: extension lengths`, lb, la, la === lb);
}

tlsRows(ch, 'fresh');
tlsRows(ch, 'resumed');

// ---------------------------------------------------------------------------
// H2
// ---------------------------------------------------------------------------
function h2Rows() {
  const a = A.fresh?.h2, b = B.fresh?.h2;
  if (!a || !b) { row('h2: presence', !!b, !!a, !!(a && b)); return; }
  const set = (h) => h.settings.map((s) => (s.known ? `${s.id}=${s.value}` : `GREASE(${s.id & 0xffff})`)).join(',');
  const setNorm = (h) => h.settings.map((s) => (s.known ? `${s.id}=${s.value}` : 'GREASE')).join(',');
  row('h2: SETTINGS (wire order)', setNorm(b), setNorm(a), setNorm(a) === setNorm(b));
  row('h2: SETTINGS raw (GREASE id)', set(b), set(a), setNorm(a) === setNorm(b));
  const wu = (h) => h.window_updates.map((w) => `${w.sid}:${w.delta}`).join(',');
  row('h2: WINDOW_UPDATE', wu(b), wu(a), wu(a) === wu(b));
  row('h2: PRIORITY frames', b.priority_frames.length, a.priority_frames.length);
  row('h2: preface', JSON.stringify(b.preface), JSON.stringify(a.preface));
  const order = (h) => (h.headers[0]?.order || []).join(',');
  row('h2: request header order', order(b), order(a), order(a) === order(b));
  const prio = (h) => JSON.stringify(h.headers[0]?.priority);
  row('h2: HEADERS priority', prio(b), prio(a));
  const vals = (h) => (h.headers[0]?.headers || []).map((x) => `${x.name}=${x.value}`).join('\n');
  const va = vals(a), vb = vals(b);
  if (va !== vb) {
    const la = va.split('\n'), lb = vb.split('\n');
    for (let i = 0; i < Math.max(la.length, lb.length); i++) {
      if (la[i] !== lb[i]) row(`h2: header[${i}]`, lb[i] ?? '(absent)', la[i] ?? '(absent)', false);
    }
  } else row('h2: request headers (all)', 'same', 'same', true);
  // frame order, GREASE-insensitive (Chrome interleaves ACK/HEADERS)
  const fo = (h) => h.frame_order.map((f) => f.replace(/\[f\d+\]/g, '').replace(/#\d+/, '')).join(',');
  row('h2: frame order (first 6)', fo(b).split(',').slice(0, 6).join(','), fo(a).split(',').slice(0, 6).join(','), fo(a) === fo(b));
}

// ---------------------------------------------------------------------------
// H1.1
// ---------------------------------------------------------------------------
function h1Rows() {
  const find = (cap) => cap.connections.find((c) => c.h1 && c.h1.requests.length);
  const a = find(ch), b = find(ou);
  if (!a || !b) { row('h1: presence', !!b, !!a, !!(a && b)); return; }
  const ra = a.h1.requests[0], rb = b.h1.requests[0];
  row('h1: request line', rb.request_line, ra.request_line);
  row('h1: header order', rb.header_order.join(','), ra.header_order.join(','), ra.header_order.join(',') === rb.header_order.join(','));
  const vals = (r) => r.headers.map((x) => `${x.name}=${x.value}`).join('\n');
  if (vals(ra) !== vals(rb)) {
    const la = vals(ra).split('\n'), lb = vals(rb).split('\n');
    for (let i = 0; i < Math.max(la.length, lb.length); i++) if (la[i] !== lb[i]) row(`h1: header[${i}]`, lb[i] ?? '(absent)', la[i] ?? '(absent)', false);
  } else row('h1: headers (all)', 'same', 'same', true);
}

h2Rows();
h1Rows();

const fails = rows.filter((r) => !r.match);
const w = Math.max(...rows.map((r) => r.field.length), 6);
console.log(`\n### ${LABEL || ''} (${rows.length} fields, ${fails.length} mismatched)\n`);
console.log('| field | ours | chrome | match |');
console.log('|---|---|---|---|');
for (const r of rows) {
  const clip = (v) => String(v ?? '').replace(/\|/g, '\\|').slice(0, 110);
  console.log(`| ${r.field} | ${clip(r.ours)} | ${clip(r.chrome)} | ${r.match ? 'YES' : '**NO**'} |`);
}
if (JSONOUT) fs.writeFileSync(JSONOUT, JSON.stringify({ label: LABEL, rows, mismatches: fails.length }, null, 1));
process.exitCode = 0;
