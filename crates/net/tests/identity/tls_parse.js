#!/usr/bin/env node
// KYVELIX-WKA29: dependency-free TLS ClientHello parser + JA3/JA4 computer.
//
// Shared by capture-server.js (TCP/TLS) and quic_capture.js (H3/QUIC CRYPTO
// frame). Every field is recorded in wire order so the two sides of the
// capture (Chrome 131 and our engine) can be diffed field by field.
'use strict';

const crypto = require('crypto');

const GREASE = new Set([
  0x0a0a, 0x1a1a, 0x2a2a, 0x3a3a, 0x4a4a, 0x5a5a, 0x6a6a, 0x7a7a, 0x8a8a, 0x9a9a,
  0xaaaa, 0xbaba, 0xcaca, 0xdada, 0xeaea, 0xfafa,
]);
const isGrease = (v) => GREASE.has(v);

const EXT_NAMES = {
  0: 'server_name',
  1: 'max_fragment_length',
  5: 'status_request',
  10: 'supported_groups',
  11: 'ec_point_formats',
  13: 'signature_algorithms',
  16: 'application_layer_protocol_negotiation',
  18: 'signed_certificate_timestamp',
  21: 'padding',
  23: 'extended_master_secret',
  27: 'compress_certificate',
  28: 'record_size_limit',
  35: 'session_ticket',
  41: 'pre_shared_key',
  42: 'early_data',
  43: 'supported_versions',
  44: 'cookie',
  45: 'psk_key_exchange_modes',
  47: 'certificate_authorities',
  49: 'post_handshake_auth',
  50: 'signature_algorithms_cert',
  51: 'key_share',
  57: 'quic_transport_parameters',
  65281: 'renegotiation_info',
  17513: 'application_settings_old(17513)',
  17613: 'application_settings(17613)',
  30032: 'channel_id',
  65037: 'encrypted_client_hello',
};

const hex4 = (v) => v.toString(16).padStart(4, '0');
const u16list = (buf, off) => {
  const out = [];
  for (let i = off; i + 1 < buf.length; i += 2) out.push(buf.readUInt16BE(i));
  return out;
};
const sha12 = (s) => crypto.createHash('sha256').update(s).digest('hex').slice(0, 12);

function readU24(buf, off) {
  return (buf[off] << 16) | (buf[off + 1] << 8) | buf[off + 2];
}

// ---------------------------------------------------------------------------
// record layer -> handshake bytes
// ---------------------------------------------------------------------------
function handshakeBytes(raw) {
  // Concatenate the payload of every handshake record (Chrome can fragment).
  let out = Buffer.alloc(0);
  let p = 0;
  while (p + 5 <= raw.length) {
    const type = raw[p];
    const len = raw.readUInt16BE(p + 3);
    if (p + 5 + len > raw.length) break;
    if (type === 22) out = Buffer.concat([out, raw.subarray(p + 5, p + 5 + len)]);
    p += 5 + len;
    if (type !== 22) break;
  }
  return out;
}

// ---------------------------------------------------------------------------
// ClientHello parse
// ---------------------------------------------------------------------------
function parseClientHello(buf) {
  if (!buf || buf.length < 4) return null;
  if (buf[0] !== 1) return null; // handshake type = client_hello
  const bodyLen = readU24(buf, 1);
  const body = buf.subarray(4, 4 + bodyLen);
  const ch = {
    handshake_len: bodyLen,
    legacy_version: body.readUInt16BE(0),
    session_id_len: body[34],
    session_id_hex: body.subarray(35, 35 + body[34]).toString('hex'),
    ciphers: [],
    compression: [],
    extensions: [],
  };
  let p = 35 + body[34];
  const csLen = body.readUInt16BE(p);
  p += 2;
  for (let i = 0; i < csLen; i += 2) ch.ciphers.push(body.readUInt16BE(p + i));
  p += csLen;
  const compLen = body[p];
  p += 1;
  for (let i = 0; i < compLen; i++) ch.compression.push(body[p + i]);
  p += compLen;
  const extTotal = body.readUInt16BE(p);
  p += 2;
  const extEnd = Math.min(p + extTotal, body.length);
  while (p + 4 <= extEnd) {
    const type = body.readUInt16BE(p);
    const len = body.readUInt16BE(p + 2);
    const data = body.subarray(p + 4, p + 4 + len);
    ch.extensions.push({ type, len, data });
    p += 4 + len;
  }
  return ch;
}

// ---------------------------------------------------------------------------
// Per-extension decode into diff-friendly values
// ---------------------------------------------------------------------------
function describeExtensions(ch) {
  const out = [];
  for (const e of ch.extensions) {
    const d = { type: e.type, hex: hex4(e.type), name: isGrease(e.type) ? 'GREASE' : (EXT_NAMES[e.type] || 'unknown'), len: e.len };
    const b = e.data;
    switch (e.type) {
      case 0: { // server_name
        if (b.length > 2) {
          const nlen = b.readUInt16BE(3);
          d.sni = b.subarray(5, 5 + nlen).toString();
        }
        break;
      }
      case 10: d.groups = u16list(b, 2); break;
      case 11: d.point_formats = Array.from(b.subarray(1)); break;
      case 13: d.sigalgs = u16list(b, 2); break;
      case 16: {
        const alpn = [];
        let i = 2;
        while (i < b.length) { const n = b[i]; alpn.push(b.subarray(i + 1, i + 1 + n).toString()); i += 1 + n; }
        d.alpn = alpn;
        break;
      }
      case 43: d.versions = u16list(b, 1); break;
      case 45: d.psk_kex_modes = Array.from(b.subarray(1)); break;
      case 27: d.compress_cert = u16list(b, 1); break;
      case 51: {
        const shares = [];
        let i = 2;
        while (i + 4 <= b.length) {
          const g = b.readUInt16BE(i);
          const kl = b.readUInt16BE(i + 2);
          shares.push({ group: g, key_len: kl, key_head: b.subarray(i + 4, i + 4 + Math.min(kl, 8)).toString('hex') });
          i += 4 + kl;
        }
        d.key_shares = shares;
        break;
      }
      case 17513:
      case 17613: {
        const protos = [];
        let i = 2;
        while (i < b.length) { const n = b[i]; protos.push(b.subarray(i + 1, i + 1 + n).toString()); i += 1 + n; }
        d.alps_protocols = protos;
        break;
      }
      case 5: case 18: case 35: case 21: case 23: case 49: case 65281: case 65037:
      default:
        d.body_head = b.subarray(0, 12).toString('hex');
        break;
    }
    out.push(d);
  }
  return out;
}

// ---------------------------------------------------------------------------
// JA3 / JA4
// ---------------------------------------------------------------------------
function ja3(ch) {
  const ciphers = ch.ciphers.filter((c) => !isGrease(c)).map(hex4).join('-');
  const exts = ch.extensions.filter((e) => !isGrease(e.type)).map((e) => hex4(e.type)).join('-');
  const groups = (ch.extensions.find((e) => e.type === 10)?.data ?? Buffer.alloc(0));
  const g = groups.length > 2 ? u16list(groups, 2).filter((x) => !isGrease(x)).join('-') : '';
  const pf = ch.extensions.find((e) => e.type === 11)?.data;
  const pfS = pf ? Array.from(pf.subarray(1)).join('-') : '';
  const str = `771,${ciphers},${exts},${g},${pfS}`;
  return { string: str, md5: crypto.createHash('md5').update(str).digest('hex') };
}

function ja4(ch) {
  const ciphers = ch.ciphers.filter((c) => !isGrease(c));
  const exts = ch.extensions.filter((e) => !isGrease(e.type));
  const sv = ch.extensions.find((e) => e.type === 43);
  // supported_versions starts with a GREASE version in Chrome's hello; the
  // version char comes from the first NON-GREASE entry.
  let ver = ch.legacy_version;
  if (sv && sv.data.length >= 3) {
    const vs = u16list(sv.data, 1).filter((v) => !isGrease(v));
    if (vs.length) ver = vs[0];
  }
  const verChar = { 0x0304: '13', 0x0303: '12', 0x0302: '11', 0x0301: '10' }[ver] || '00';
  const sni = ch.extensions.some((e) => e.type === 0) ? 'd' : 'i';
  const alpnExt = ch.extensions.find((e) => e.type === 16);
  let alpn = '00';
  if (alpnExt && alpnExt.data.length > 3) {
    const n = alpnExt.data[2];
    alpn = alpnExt.data.subarray(3, 3 + n).toString().slice(0, 2);
  }
  const a = `t${verChar}${sni}${String(ciphers.length).padStart(2, '0')}${String(exts.length).padStart(2, '0')}${alpn}`;
  const b = sha12(ciphers.map(hex4).sort().join(','));
  // FoxIO JA4 'c': the extension list is SORTED (Chrome shuffles extension
  // order per connection, so wire order cannot be hashed), SNI (0000) and
  // ALPN (0010) are excluded, and the signature_algorithms list is appended
  // in wire order after an underscore.
  const sa = ch.extensions.find((e) => e.type === 13);
  const sigalgs = sa ? u16list(sa.data, 2).filter((v) => !isGrease(v)).map(hex4).join(',') : '';
  const extPart = exts.filter((e) => e.type !== 0 && e.type !== 16).map((e) => hex4(e.type)).sort().join(',');
  const c = sha12(`${extPart}_${sigalgs}`);
  return `${a}_${b}_${c}`;
}

/// Summarize a bare handshake message (QUIC CRYPTO-frame payloads have no TLS
/// record layer in front of them).
function summarizeHandshake(hs, rawLen) {
  const ch = parseClientHello(hs);
  if (!ch) return { error: 'not a ClientHello', raw_len: rawLen ?? hs.length, raw_hex: hs.toString('hex') };
  return summarizeHello(ch, rawLen ?? hs.length, hs);
}

function summarize(raw) {
  const hs = handshakeBytes(raw);
  return summarizeHandshake(hs, raw.length);
}

function summarizeHello(ch, rawLen, hs) {
  const exts = describeExtensions(ch);
  return {
    raw_len: rawLen,
    raw_hex: hs.toString('hex'),
    legacy_version: hex4(ch.legacy_version),
    session_id_len: ch.session_id_len,
    session_id_hex: ch.session_id_hex,
    cipher_count: ch.ciphers.length,
    ciphers: ch.ciphers.map((c) => (isGrease(c) ? 'GREASE' : hex4(c))),
    compression: ch.compression,
    extension_count: ch.extensions.length,
    extension_order: ch.extensions.map((e) => (isGrease(e.type) ? 'GREASE' : hex4(e.type))),
    extension_names: exts.map((e) => e.name),
    extensions: exts,
    grease_ext_positions: ch.extensions.map((e, i) => (isGrease(e.type) ? i : -1)).filter((i) => i >= 0),
    grease_cipher_positions: ch.ciphers.map((c, i) => (isGrease(c) ? i : -1)).filter((i) => i >= 0),
    has_psk: ch.extensions.some((e) => e.type === 41),
    has_session_ticket: ch.extensions.some((e) => e.type === 35),
    alps_codepoints: ch.extensions.filter((e) => e.type === 17513 || e.type === 17613).map((e) => e.type),
    alps_protocols: exts.filter((e) => e.type === 17513 || e.type === 17613).map((e) => e.alps_protocols),
    ja3: ja3(ch),
    ja4: ja4(ch),
    // Convenience: the fields the drift gate pins.
    pin: {
      legacy_version: hex4(ch.legacy_version),
      ciphers: ch.ciphers.map((c) => (isGrease(c) ? 'GREASE' : hex4(c))).join(','),
      extension_order: ch.extensions.map((e) => (isGrease(e.type) ? 'GREASE' : hex4(e.type))).join(','),
      groups: (exts.find((e) => e.type === 10)?.groups || []).map((g) => (isGrease(g) ? 'GREASE' : hex4(g))).join(','),
      sigalgs: (exts.find((e) => e.type === 13)?.sigalgs || []).map(hex4).join(','),
      versions: (exts.find((e) => e.type === 43)?.versions || []).map(hex4).join(','),
      alpn: (exts.find((e) => e.type === 16)?.alpn || []).join(','),
      alps: exts.filter((e) => e.type === 17513 || e.type === 17613).map((e) => `${e.type}:${(e.alps_protocols || []).join(',')}`).join('|'),
      key_share_groups: (exts.find((e) => e.type === 51)?.key_shares || []).map((k) => (isGrease(k.group) ? 'GREASE' : hex4(k.group))).join(','),
      psk_kex_modes: (exts.find((e) => e.type === 45)?.psk_kex_modes || []).join(','),
      compress_cert: (exts.find((e) => e.type === 27)?.compress_cert || []).map(hex4).join(','),
      point_formats: (exts.find((e) => e.type === 11)?.point_formats || []).join(','),
      session_id_len: ch.session_id_len,
      has_psk: ch.extensions.some((e) => e.type === 41),
      has_session_ticket: ch.extensions.some((e) => e.type === 35),
      ja4: ja4(ch),
      // Full QUIC transport-parameters extension body (hex), for the H3 arm.
      transport_params: (() => {
        const e = ch.extensions.find((x) => x.type === 57);
        return e ? e.data.toString('hex') : null;
      })(),
    },
  };
}

module.exports = { summarize, summarizeHandshake, parseClientHello, handshakeBytes, ja3, ja4, isGrease, hex4, EXT_NAMES };

if (require.main === module) {
  const fs = require('fs');
  const hex = fs.readFileSync(process.argv[2], 'utf8').trim().replace(/[^0-9a-f]/gi, '');
  const s = summarize(Buffer.from(hex, 'hex'));
  console.log(JSON.stringify(s, null, 1));
}
