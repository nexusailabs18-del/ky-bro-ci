#!/usr/bin/env node
// KYVELIX-WKA29: reduce the raw captures (Chrome 131 vs ours) into the compact
// reference the Rust drift gate (`crates/net/tests/wka29_identity_gate.rs`)
// pins. Random-by-design fields are stored as shapes, never literals.
//
// Usage: node make_reference.js --chrome-tcp A.json --chrome-h1 B.json \
//          --chrome-h3 C.json --ours-tcp D.json --ours-h1 E.json --ours-h3 F.json \
//          --out ../reference/chrome131-identity.json
'use strict';

const fs = require('fs');
const path = require('path');

const args = process.argv.slice(2);
const arg = (f, d) => { const i = args.indexOf(f); return i >= 0 && args[i + 1] !== undefined ? args[i + 1] : d; };

const read = (f) => (f ? JSON.parse(fs.readFileSync(f, 'utf8')) : null);

function varint(buf, p) {
  const first = buf[p];
  const n = 1 << (first >> 6);
  let v = BigInt(first & 0x3f);
  for (let i = 1; i < n; i++) v = (v << 8n) | BigInt(buf[p + i]);
  return { value: v <= 9007199254740991n ? Number(v) : v.toString(), len: n };
}
function tps(hex) {
  const b = Buffer.from(hex, 'hex');
  const out = [];
  let p = 0;
  while (p < b.length) {
    const id = varint(b, p); p += id.len;
    const len = varint(b, p); p += len.len;
    const val = b.subarray(p, p + len.value); p += len.value;
    out.push([id.value, val.toString('hex')]);
  }
  return out;
}

function tlsRef(cap, pickResumed) {
  const conns = (cap.connections || []).filter((c) => c.raw_client_hello && c.negotiated && c.negotiated.alpn);
  const fresh = conns.find((c) => !c.raw_client_hello.has_psk);
  const resumed = conns.find((c) => c.raw_client_hello.has_psk);
  const c = pickResumed ? resumed : fresh;
  if (!c) return null;
  const h = c.raw_client_hello;
  return {
    ja4: h.ja4,
    ja3: h.ja3.md5,
    ciphers: h.pin.ciphers,
    extensions_sorted: h.extension_order.filter((x) => x !== 'GREASE').sort().join(','),
    extension_count: h.extension_order.filter((x) => x !== 'GREASE').length,
    groups: h.pin.groups,
    sigalgs: h.pin.sigalgs,
    versions: h.pin.versions,
    alpn: h.pin.alpn,
    alps: h.pin.alps,
    key_share_groups: h.pin.key_share_groups,
    psk_kex_modes: h.pin.psk_kex_modes,
    compress_cert: h.pin.compress_cert,
    point_formats: h.pin.point_formats,
    session_id_len: h.pin.session_id_len,
    has_psk: h.pin.has_psk,
    has_session_ticket: h.pin.has_session_ticket,
    grease_ext_count: h.extension_order.filter((x) => x === 'GREASE').length,
    grease_cipher_positions: h.grease_cipher_positions,
  };
}

function h2Ref(cap) {
  const c = (cap.connections || []).find((x) => x.h2 && x.h2.headers.length);
  if (!c) return null;
  const h = c.h2;
  const first = h.headers[0];
  return {
    settings: h.settings.map((s) => (s.known ? [s.id, s.value] : ['GREASE', 'GREASE'])),
    window_updates: h.window_updates.map((w) => [w.sid, w.delta]),
    priority_frames: h.priority_frames.length,
    preface: h.preface,
    header_order: first.order,
    headers: first.headers.filter((x) => x.name).map((x) => [x.name, x.value]),
    priority: first.priority,
    alps: null,
  };
}

function h1Ref(cap) {
  const c = (cap.connections || []).find((x) => x.h1 && x.h1.requests.length);
  if (!c) return null;
  const r = c.h1.requests[0];
  return { request_line: r.request_line.replace(/127\.0\.0\.1:\d+/, 'HOST'), header_order: r.header_order, headers: r.headers };
}

function h3Ref(cap) {
  const ok = (cap.datagrams || []).filter((d) => d.client_hello);
  if (!ok.length) return null;
  const d = ok[ok.length - 1];
  const ch = d.client_hello;
  const tp = tps(ch.pin.transport_params || '');
  return {
    ja4: ch.ja4,
    extensions_sorted: ch.extension_order.filter((x) => x !== 'GREASE').sort().join(','),
    extension_count: ch.extension_order.filter((x) => x !== 'GREASE').length,
    sigalgs: ch.pin.sigalgs,
    groups: ch.pin.groups,
    versions: ch.pin.versions,
    alpn: ch.pin.alpn,
    alps: ch.pin.alps,
    compress_cert: ch.pin.compress_cert,
    // Chrome permutes the parameter order per connection; the SET is the
    // fingerprint. Known ids keep their values; randomized ones keep a length.
    transport_params: tp.map(([id, v]) => {
      if (id === 18258 || id === 16741339) return [id, v];
      if (id === 15) return [id, 'empty'];
      if ([1, 3, 4, 5, 6, 7, 8, 9, 32].includes(id)) return [id, String(varint(Buffer.from(v, 'hex'), 0).value)];
      return [id, `len:${v.length / 2}`];
    }),
    datagram: { size: d.size, version: d.version, dcid_len: d.dcid_len, scid_len: d.scid_len, token_len: d.token_len },
  };
}

const out = {
  meta: {
    captured_from: 'Chrome-for-Testing 131.0.6778.204 (headless, Linux x86_64)',
    captured_at: new Date().toISOString(),
    method: 'crates/net/tests/identity/capture-server.js (raw TCP tee + TLS) and quic_capture.js (RFC 9001 Initial decrypt)',
    note: 'Chrome permutes TLS extension order and QUIC transport-parameter order per connection; both are pinned as SORTED SETS. GREASE ids/values, key-share bytes and the randomized QUIC parameter are pinned as SHAPES only.',
  },
  tls_tcp_no_sni: tlsRef(read(arg('--chrome-tcp')), false),
  tls_tcp_resumed_no_sni: tlsRef(read(arg('--chrome-tcp')), true),
  tls_tcp_sni: tlsRef(read(arg('--chrome-tcp-sni')), false),
  tls_tcp_resumed_sni: tlsRef(read(arg('--chrome-tcp-sni')), true),
  h2: h2Ref(read(arg('--chrome-tcp'))),
  h1: h1Ref(read(arg('--chrome-h1'))),
  h3: h3Ref(read(arg('--chrome-h3'))),
  // Recorded BEFORE the WKA29 H3 fixes (see the report): the TCP/H2/H1 arms
  // already matched; the H3 arm shows the two extra extensions and the extra
  // transport parameters the fix removed.
  ours_observed_pre_wka29_fix: {
    tls_tcp_no_sni: tlsRef(read(arg('--ours-tcp')), false),
    tls_tcp_resumed_no_sni: tlsRef(read(arg('--ours-tcp')), true),
    tls_tcp_sni: tlsRef(read(arg('--ours-tcp-sni')), false),
    tls_tcp_resumed_sni: tlsRef(read(arg('--ours-tcp-sni')), true),
    h2: h2Ref(read(arg('--ours-tcp'))),
    h1: h1Ref(read(arg('--ours-h1'))),
    h3: h3Ref(read(arg('--ours-h3'))),
  },
};

const dest = arg('--out', path.join(__dirname, '..', 'reference', 'chrome131-identity.json'));
fs.mkdirSync(path.dirname(dest), { recursive: true });
fs.writeFileSync(dest, JSON.stringify(out, null, 1));
console.log(`wrote ${dest}`);
for (const k of ['tls_tcp_no_sni', 'tls_tcp_resumed_no_sni', 'tls_tcp_sni', 'h3']) {
  const pre = out.ours_observed_pre_wka29_fix || {};
  console.log(` ${k}: chrome ja4=${out[k] && out[k].ja4} ours(pre-fix)=${pre[k] && pre[k].ja4}`);
}
