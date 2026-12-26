#!/usr/bin/env node
// KYVELIX-WKA29: minimal HPACK decoder (RFC 7541) — static table + Huffman.
//
// The Huffman code lengths are the RFC 7541 Appendix B table (the same table
// crates/net/src/h2/hpack.rs derives canonical codes from); codes are rebuilt
// canonically here so the harness and the engine can never disagree about what
// a captured header block means.
'use strict';

const STATIC = [
  [':authority', ''], [':method', 'GET'], [':method', 'POST'], [':path', '/'],
  [':path', '/index.html'], [':scheme', 'http'], [':scheme', 'https'], [':status', '200'],
  [':status', '204'], [':status', '206'], [':status', '304'], [':status', '400'],
  [':status', '404'], [':status', '500'], ['accept-charset', ''], ['accept-encoding', 'gzip, deflate'],
  ['accept-language', ''], ['accept-ranges', ''], ['accept', ''], ['access-control-allow-origin', ''],
  ['age', ''], ['allow', ''], ['authorization', ''], ['cache-control', ''],
  ['content-disposition', ''], ['content-encoding', ''], ['content-language', ''],
  ['content-length', ''], ['content-location', ''], ['content-range', ''], ['content-type', ''],
  ['cookie', ''], ['date', ''], ['etag', ''], ['expect', ''], ['expires', ''],
  ['from', ''], ['host', ''], ['if-match', ''], ['if-modified-since', ''], ['if-none-match', ''],
  ['if-range', ''], ['if-unmodified-since', ''], ['last-modified', ''], ['link', ''],
  ['location', ''], ['max-forwards', ''], ['proxy-authenticate', ''], ['proxy-authorization', ''],
  ['range', ''], ['referer', ''], ['refresh', ''], ['retry-after', ''], ['server', ''],
  ['set-cookie', ''], ['strict-transport-security', ''], ['transfer-encoding', ''],
  ['user-agent', ''], ['vary', ''], ['via', ''], ['www-authenticate', ''],
];

// RFC 7541 Appendix B.1 code lengths, symbols 0..256 (256 = EOS).
// Transcribed mechanically from crates/net/src/h2/hpack.rs CODE_LENGTHS.
const LEN = [
  13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 30,
  28, 28, 28, 28, 28, 28, 28, 28, 28, 6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6,
  5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10, 13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
  7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, 15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7,
  7, 6, 6, 6, 5, 6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28, 20, 22, 20, 20, 22, 22,
  22, 23, 22, 23, 23, 23, 23, 23, 24, 23, 24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22,
  23, 23, 24, 22, 21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, 21, 21, 22, 21,
  23, 22, 23, 23, 20, 22, 22, 22, 23, 22, 22, 23, 26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26,
  27, 27, 26, 24, 25, 19, 21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27, 20, 24,
  20, 21, 22, 21, 21, 23, 22, 22, 25, 25, 24, 24, 26, 23, 26, 27, 26, 26, 27, 27, 27, 27, 27,
  28, 27, 27, 27, 27, 27, 26, 30,
];

// Canonical code assignment (identical to build_huffman_table in hpack.rs).
const CODES = new Array(257).fill(0);
(() => {
  const bl = new Array(32).fill(0);
  for (const l of LEN) if (l > 0) bl[l] += 1;
  const next = new Array(32).fill(0);
  let code = 0;
  for (let bits = 1; bits <= 31; bits++) {
    code = (code + bl[bits - 1]) << 1;
    next[bits] = code >>> 0;
  }
  for (let sym = 0; sym < 257; sym++) {
    const l = LEN[sym];
    if (l > 0) { CODES[sym] = next[l]; next[l] += 1; }
  }
})();

function huffmanDecode(buf) {
  const out = [];
  let code = 0;
  let len = 0;
  const totalBits = buf.length * 8;
  for (let i = 0; i < totalBits; i++) {
    const bit = (buf[i >> 3] >> (7 - (i & 7))) & 1;
    code = ((code << 1) | bit) >>> 0;
    len += 1;
    let found = -1;
    for (let sym = 0; sym < 257; sym++) {
      if (LEN[sym] === len && CODES[sym] === code) { found = sym; break; }
    }
    if (found >= 0) {
      if (found === 256) break; // EOS
      out.push(found);
      code = 0;
      len = 0;
    } else if (len > 30) {
      throw new Error('huffman: no code match');
    }
  }
  return Buffer.from(out).toString('utf8');
}

function decodeInt(buf, pos, prefixBits) {
  const max = (1 << prefixBits) - 1;
  let v = buf[pos.i] & max;
  pos.i += 1;
  if (v === max) {
    let m = 0;
    for (;;) {
      const b = buf[pos.i++];
      v += (b & 0x7f) << m;
      m += 7;
      if ((b & 0x80) === 0) break;
    }
  }
  return v;
}

function decodeString(buf, pos) {
  const huff = (buf[pos.i] & 0x80) !== 0;
  const len = decodeInt(buf, pos, 7);
  const data = buf.subarray(pos.i, pos.i + len);
  pos.i += len;
  return huff ? huffmanDecode(data) : data.toString('utf8');
}

/// Decode a HEADERS/CONTINUATION block. `dyn` is a per-connection dynamic table
/// (array, newest first) so multi-request connections decode correctly.
function decodeBlock(block, dyn = []) {
  const pos = { i: 0 };
  const out = [];
  while (pos.i < block.length) {
    const b = block[pos.i];
    if (b & 0x80) { // indexed
      const idx = decodeInt(block, pos, 7);
      if (idx === 0) throw new Error('hpack: index 0');
      if (idx <= STATIC.length) out.push({ name: STATIC[idx - 1][0], value: STATIC[idx - 1][1] });
      else {
        const e = dyn[idx - STATIC.length - 1];
        if (!e) throw new Error(`hpack: bad dyn index ${idx}`);
        out.push(e);
      }
    } else if (b & 0x40) { // literal with incremental indexing
      const idx = decodeInt(block, pos, 6);
      const name = idx === 0 ? decodeString(block, pos) : (idx <= STATIC.length ? STATIC[idx - 1][0] : dyn[idx - STATIC.length - 1].name);
      const value = decodeString(block, pos);
      const e = { name, value };
      dyn.unshift(e);
      if (dyn.length > 128) dyn.pop();
      out.push(e);
    } else if (b & 0x20) { // dynamic table size update
      decodeInt(block, pos, 5);
    } else { // literal without indexing / never indexed
      const idx = decodeInt(block, pos, 4);
      const name = idx === 0 ? decodeString(block, pos) : (idx <= STATIC.length ? STATIC[idx - 1][0] : dyn[idx - STATIC.length - 1].name);
      const value = decodeString(block, pos);
      out.push({ name, value });
    }
  }
  return out;
}

module.exports = { decodeBlock, huffmanDecode, STATIC };
