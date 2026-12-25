#!/usr/bin/env node
// KYVELIX-WKA29: HTTP/3 / QUIC Initial-packet capture.
//
// A UDP sink that records every Initial datagram a client sends, removes
// header protection and decrypts the payload with the RFC 9001 Initial keys
// derived from the client's DCID, then extracts the TLS ClientHello from the
// CRYPTO frame. Nothing is ever answered, so the client retries a few times
// and falls back to TCP — which is exactly what a passive observer sees.
//
// Records: datagram size/shape, version, DCID/SCID lengths, token length,
// packet-number length, CRYPTO length, the full ClientHello summary (JA3/JA4,
// extension order, ALPS, GREASE) and the QUIC transport parameters.
//
// Usage: node quic_capture.js --port 9662 --out h3.json [--quiet-ms 8000]
'use strict';

const dgram = require('dgram');
const crypto = require('crypto');
const fs = require('fs');
const { summarizeHandshake } = require('./tls_parse');

const args = process.argv.slice(2);
const arg = (f, d) => { const i = args.indexOf(f); return i >= 0 && args[i + 1] !== undefined ? args[i + 1] : d; };
const PORT = parseInt(arg('--port', '9662'), 10);
const OUT = arg('--out', '/tmp/opencode/wka29/h3.json');
const QUIET_MS = parseInt(arg('--quiet-ms', '8000'), 10);

const SALTS = {
  1: Buffer.from('38762cf7f55934b34d179ae6a4c80cadccbb7f0a', 'hex'), // RFC 9001 v1
  0x6b3343cf: Buffer.from('0dede3def700a6db819381be6e269dcbf9bd2ed9', 'hex'), // v2
};

function hkdfExtract(salt, ikm) {
  return crypto.createHmac('sha256', salt).update(ikm).digest();
}
function hkdfExpandLabel(secret, label, length) {
  const full = `tls13 ${label}`;
  const info = Buffer.concat([
    Buffer.from([length >> 8, length & 0xff, full.length]),
    Buffer.from(full, 'latin1'),
    Buffer.from([0]),
  ]);
  return crypto.createHmac('sha256', secret).update(Buffer.concat([info, Buffer.from([1])])).digest().subarray(0, length);
}

function initialKeys(dcid, version) {
  const salt = SALTS[version] || SALTS[1];
  const initial = hkdfExtract(salt, dcid);
  const client = hkdfExpandLabel(initial, 'client in', 32);
  return {
    key: hkdfExpandLabel(client, 'quic key', 16),
    iv: hkdfExpandLabel(client, 'quic iv', 12),
    hp: hkdfExpandLabel(client, 'quic hp', 16),
  };
}

function varint(buf, p) {
  // BigInt throughout: an 8-byte varint exceeds JS's 32-bit bitwise ops (and
  // `1 << 56` is 0), which silently desynchronized transport-parameter parses.
  const first = buf[p];
  const n = 1 << (first >> 6);
  let v = BigInt(first & 0x3f);
  for (let i = 1; i < n; i++) v = (v << 8n) | BigInt(buf[p + i]);
  return { value: v <= 9007199254740991n ? Number(v) : v.toString(), len: n };
}

function aesEcb(key, block) {
  const c = crypto.createCipheriv('aes-128-ecb', key, null);
  c.setAutoPadding(false);
  return Buffer.concat([c.update(block), c.final()]);
}

function decodeInitial(dgram) {
  const rec = { size: dgram.length, hex_head: dgram.subarray(0, 24).toString('hex') };
  const b0 = dgram[0];
  if ((b0 & 0x80) === 0) { rec.error = 'short header (not Initial)'; return rec; }
  rec.first_byte = b0.toString(16).padStart(2, '0');
  rec.packet_type = (b0 >> 4) & 0x3;
  const version = dgram.readUInt32BE(1);
  rec.version = version.toString(16);
  let p = 5;
  const dcidLen = dgram[p]; p += 1;
  const dcid = dgram.subarray(p, p + dcidLen); p += dcidLen;
  const scidLen = dgram[p]; p += 1;
  const scid = dgram.subarray(p, p + scidLen); p += scidLen;
  rec.dcid_len = dcidLen;
  rec.dcid_hex = dcid.toString('hex');
  rec.scid_len = scidLen;
  const tok = varint(dgram, p); p += tok.len;
  rec.token_len = tok.value;
  const lenField = varint(dgram, p); p += lenField.len;
  rec.length_field = lenField.value;
  rec.pn_offset = p;
  // Header protection: sample 16 bytes starting 4 bytes after the pn offset.
  const sample = dgram.subarray(p + 4, p + 4 + 16);
  if (sample.length < 16) { rec.error = 'datagram too short for HP sample'; return rec; }
  const { key, iv, hp } = initialKeys(dcid, version);
  const mask = aesEcb(hp, sample);
  const first = b0 ^ (mask[0] & 0x0f);
  const pnLen = (first & 0x03) + 1;
  rec.pn_len = pnLen;
  const pnBytes = Buffer.alloc(pnLen);
  for (let i = 0; i < pnLen; i++) pnBytes[i] = dgram[p + i] ^ mask[1 + i];
  let pn = 0;
  for (const x of pnBytes) pn = pn * 256 + x;
  rec.pn = pn;
  const headerEnd = p + pnLen;
  // AAD = the *unprotected* header: first byte, then the never-protected
  // fields, then the unmasked packet number (RFC 9001 §5.3).
  const aad = Buffer.concat([Buffer.from([first]), dgram.subarray(1, p), pnBytes]);
  const ct = dgram.subarray(headerEnd, p + lenField.value);
  rec.payload_len = ct.length;
  // JS shifts are mod 32, so only the low 4 bytes of the (<= 2^31) packet
  // number may be XORed — a 0..7 loop silently corrupts nonce byte 7.
  const nonce = Buffer.from(iv);
  for (let i = 0; i < 4; i++) nonce[nonce.length - 1 - i] ^= (pn >>> (8 * i)) & 0xff;
  let plain;
  try {
    const d = crypto.createDecipheriv('aes-128-gcm', key, nonce);
    d.setAuthTag(ct.subarray(ct.length - 16));
    d.setAAD(aad);
    plain = Buffer.concat([d.update(ct.subarray(0, ct.length - 16)), d.final()]);
  } catch (e) {
    rec.error = `decrypt failed: ${e.message}`;
    return rec;
  }
  // Frames: CRYPTO (0x06) carries the ClientHello; ACK (0x02/0x03) is skipped
  // with its real length so later CRYPTO frames in the same packet are still
  // reached. Everything else is recorded by name and ends the walk.
  let q = 0;
  const frames = [];
  while (q < plain.length && frames.length < 40) {
    const t = plain[q];
    if (t === 0x00) {
      // PADDING: coalesce a run into one entry.
      let n = 0;
      while (q < plain.length && plain[q] === 0x00) { q += 1; n += 1; }
      frames.push(`PADDING(${n})`);
      continue;
    }
    if (t === 0x01) { frames.push('PING'); q += 1; continue; }
    if (t === 0x02 || t === 0x03) {
      q += 1;
      const largest = varint(plain, q); q += largest.len;
      const delay = varint(plain, q); q += delay.len;
      const rangeCount = varint(plain, q); q += rangeCount.len;
      const firstRange = varint(plain, q); q += firstRange.len;
      for (let i = 0; i < rangeCount.value; i++) {
        const gap = varint(plain, q); q += gap.len;
        const rng = varint(plain, q); q += rng.len;
      }
      if (t === 0x03) {
        for (let i = 0; i < 3; i++) { const e = varint(plain, q); q += e.len; }
      }
      frames.push(`ACK(largest=${largest.value})`);
      continue;
    }
    if (t === 0x06) {
      q += 1;
      const off = varint(plain, q); q += off.len;
      const ln = varint(plain, q); q += ln.len;
      const data = plain.subarray(q, q + ln.value);
      q += ln.value;
      frames.push(`CRYPTO(off=${off.value},len=${ln.value})`);
      // Chrome fragments the ClientHello across several Initial packets (and
      // retransmits pieces in later ones), so reassemble the CRYPTO stream and
      // only parse it once [0, handshake_len) is contiguously covered.
      const key = rec.dcid_hex || 'x';
      let st = cryptoStreams.get(key);
      if (!st) { st = { buf: Buffer.alloc(0), ranges: [] }; cryptoStreams.set(key, st); }
      const need = off.value + data.length;
      if (st.buf.length < need) {
        const grown = Buffer.alloc(need);
        st.buf.copy(grown);
        st.buf = grown;
      }
      data.copy(st.buf, off.value);
      st.ranges.push([off.value, need]);
      st.ranges.sort((a, b) => a[0] - b[0]);
      const merged = [];
      for (const r of st.ranges) {
        if (merged.length && r[0] <= merged[merged.length - 1][1]) {
          merged[merged.length - 1][1] = Math.max(merged[merged.length - 1][1], r[1]);
        } else merged.push([r[0], r[1]]);
      }
      st.ranges = merged;
      if (!rec.client_hello && st.buf.length >= 4 && st.buf[0] === 1) {
        const want = 4 + ((st.buf[1] << 16) | (st.buf[2] << 8) | st.buf[3]);
        if (merged[0][0] === 0 && merged[0][1] >= want) {
          // QUIC CRYPTO carries the bare handshake message (no TLS record).
          rec.client_hello = summarizeHandshake(st.buf.subarray(0, want));
          rec.crypto_stream_bytes = st.buf.length;
          const tp = rec.client_hello.pin && rec.client_hello.pin.transport_params;
          if (tp) rec.transport_params = decodeTransportParams(Buffer.from(tp, 'hex'));
        }
      }
      continue;
    }
    frames.push(`frame0x${t.toString(16)}`);
    break;
  }
  rec.frames = frames;
  rec.plaintext_len = plain.length;
  return rec;
}

// Transport parameters are decoded from the ClientHello's raw extension body;
// summarize() only keeps a 12-byte head, so re-parse from the hello itself.
function decodeTransportParams(buf) {
  const out = [];
  let p = 0;
  const NAMES = {
    0x00: 'original_destination_connection_id', 0x01: 'max_idle_timeout', 0x02: 'stateless_reset_token',
    0x03: 'max_udp_payload_size', 0x04: 'initial_max_data', 0x05: 'initial_max_stream_data_bidi_local',
    0x06: 'initial_max_stream_data_bidi_remote', 0x07: 'initial_max_stream_data_uni',
    0x08: 'initial_max_streams_bidi', 0x09: 'initial_max_streams_uni', 0x0a: 'ack_delay_exponent',
    0x0b: 'max_ack_delay', 0x0c: 'disable_active_migration', 0x0d: 'preferred_address',
    0x0e: 'active_connection_id_limit', 0x0f: 'initial_source_connection_id',
    0x10: 'retry_source_connection_id', 0x11: 'version_information', 0x20: 'max_datagram_frame_size',
    0x2ab2: 'grease_quic_bit', 0xff04de1a: 'google_version',
  };
  while (p < buf.length) {
    const id = varint(buf, p); p += id.len;
    const len = varint(buf, p); p += len.len;
    const val = buf.subarray(p, p + len.value); p += len.value;
    out.push({ id: id.value, name: NAMES[id.value] || `unknown_${id.value}`, len: len.value, value: val.length <= 8 ? [...val].reduce((a, x) => a * 256 + x, 0) : val.toString('hex').slice(0, 32) });
  }
  return out;
}

// Dual-stack: Chrome resolves `localhost` to ::1 first, so a v4-only sink
// would never see its Initials.
const sock = dgram.createSocket({ type: 'udp6', ipv6Only: false });
const captures = [];
// CRYPTO stream reassembly, keyed by the client's DCID (one connection).
const cryptoStreams = new Map();
let last = Date.now();
sock.on('message', (msg, rinfo) => {
  last = Date.now();
  const rec = decodeInitial(msg);
  rec.from = `${rinfo.address}:${rinfo.port}`;
  if (captures.length < 2) rec.raw_hex = msg.toString('hex');
  captures.push(rec);
});
sock.on('error', (e) => { console.error('quic sink error:', e.message); process.exit(1); });
sock.bind(PORT, '::', () => console.log(`quic_capture listening on udp [::]:${PORT} (dual-stack)`));

function finish() {
  fs.mkdirSync(require('path').dirname(OUT), { recursive: true });
  fs.writeFileSync(OUT, JSON.stringify({ meta: { port: PORT, at: new Date().toISOString() }, datagrams: captures }, null, 1));
  console.log(`quic_capture: ${captures.length} datagram(s) -> ${OUT}`);
  process.exit(0);
}
setInterval(() => { if (captures.length && Date.now() - last > QUIET_MS) finish(); }, 250);
process.on('SIGTERM', finish);
process.on('SIGINT', finish);
