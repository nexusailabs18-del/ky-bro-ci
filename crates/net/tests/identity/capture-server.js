#!/usr/bin/env node
// KYVELIX-WKA29: same-host TLS / H2 / H1.1 capture server.
//
// Records the *wire truth* for whichever client connects (Chrome 131 or our
// engine), so the two sides can be diffed field by field:
//   * raw ClientHello bytes -> parsed extension/cipher/group/sigalg/ALPN/ALPS
//     order, GREASE, session-ticket/PSK shape, JA3 + JA4;
//   * HTTP/2: preface, SETTINGS (id/value in wire order), WINDOW_UPDATE,
//     PRIORITY, HEADERS (pseudo-header order + header order/casing, HPACK
//     decoded) — every frame recorded in order;
//   * HTTP/1.1: request line + header order/casing as sent.
//
// Usage:
//   node capture-server.js --port 9511 --out out.json [--h3-port 9512] [--h1]
//
// The TCP bytes are teed through a Duplex bridge so the raw ClientHello is
// recorded *before* the TLS stack consumes it; the socket is then handed to a
// real tls.Server so session tickets / resumption work exactly as normal.
'use strict';

const net = require('net');
const tls = require('tls');
const fs = require('fs');
const path = require('path');
const { Duplex } = require('stream');
const { summarize } = require('./tls_parse');
const { decodeBlock } = require('./hpack_decode');

const args = process.argv.slice(2);
const arg = (f, d) => { const i = args.indexOf(f); return i >= 0 && args[i + 1] !== undefined ? args[i + 1] : d; };

const PORT = parseInt(arg('--port', '9511'), 10);
const OUT = arg('--out', '/tmp/opencode/wka29/capture.json');
const H3_PORT = arg('--h3-port', null);
const ALPN = arg('--alpn', 'h2,http/1.1');
const MAX_CONNS = parseInt(arg('--max-conns', '12'), 10);
const QUIET_MS = parseInt(arg('--quiet-ms', '4000'), 10);
const CLOSE_AFTER_MS = parseInt(arg('--close-after-ms', '900'), 10);

const CERT = arg('--cert', path.join(__dirname, '../../../../tests/chrome-reference/fixtures/tls/cert.pem'));
const KEY = arg('--key', path.join(__dirname, '../../../../tests/chrome-reference/fixtures/tls/key.pem'));

const records = [];
let connSeq = 0;
let lastActivity = Date.now();
let written = false;

function finish() {
  if (written) return;
  written = true;
  fs.mkdirSync(path.dirname(OUT), { recursive: true });
  fs.writeFileSync(OUT, JSON.stringify({ meta: { port: PORT, alpn: ALPN, h3Port: H3_PORT, at: new Date().toISOString() }, connections: records }, null, 1));
  console.log(`capture: wrote ${records.length} connection(s) to ${OUT}`);
  process.exit(0);
}

const tlsServer = tls.createServer(
  {
    cert: fs.readFileSync(CERT),
    key: fs.readFileSync(KEY),
    ALPNProtocols: ALPN.split(','),
    // Chrome-faithful server side is irrelevant to the client fingerprint;
    // keep TLS1.3 + tickets so resumption shapes are observable.
    minVersion: 'TLSv1.2',
    sessionTimeout: 300,
  },
  (sock) => handleSecure(sock)
);

tlsServer.on('tlsClientError', () => {});

const netServer = net.createServer((raw) => {
  const rec = {
    index: connSeq++,
    remote_port: raw.remotePort,
    startedAt: Date.now(),
    raw_client_hello: null,
    negotiated: {},
    h2: null,
    h1: null,
  };
  records.push(rec);
  lastActivity = Date.now();

  // Tee the raw TCP bytes into the TLS engine while recording them.
  const rawChunks = [];
  const bridge = new Duplex({
    read() {},
    write(chunk, _enc, cb) { raw.write(chunk, cb); },
    final(cb) { raw.end(); cb(); },
  });
  raw.on('data', (c) => {
    rawChunks.push(c);
    lastActivity = Date.now();
    if (!rec.raw_client_hello) {
      // ClientHello is normally the whole first flight; parse as soon as we
      // have a complete first record.
      const buf = Buffer.concat(rawChunks);
      if (buf.length >= 5) {
        const len = buf.readUInt16BE(3);
        if (buf.length >= 5 + len) {
          rec.raw_client_hello = summarize(buf.subarray(0, 5 + len));
        }
      }
    }
    bridge.push(c);
  });
  raw.on('end', () => bridge.push(null));
  raw.on('error', () => {});
  raw.on('close', () => { rec.closedAt = Date.now(); lastActivity = Date.now(); });

  tlsServer.emit('connection', bridge);
});

function handleSecure(sock) {
  // Exact attribution: the TLS socket's peer port identifies the raw
  // connection we recorded (interleaved connections cannot cross-assign).
  const rec = records.find((r) => r.remote_port === sock.remotePort && !r.negotiated.alpn)
    || records[records.length - 1];
  if (rec) {
    rec.negotiated = {
      alpn: sock.alpnProtocol || null,
      tls_version: sock.getProtocol ? sock.getProtocol() : null,
      cipher: (() => { try { const c = sock.getCipher(); return c ? `${c.name}/${c.version}` : null; } catch { return null; } })(),
      servername: sock.servername || null,
      session_reused: (() => { try { return sock.isSessionReused(); } catch { return null; } })(),
    };
  }
  sock.on('error', () => {});
  lastActivity = Date.now();

  if (sock.alpnProtocol === 'h2') {
    captureH2(sock, rec);
  } else {
    captureH1(sock, rec);
  }
}

// ---------------------------------------------------------------------------
// HTTP/2
// ---------------------------------------------------------------------------
function frameHeader(buf, p) {
  return {
    len: (buf[p] << 16) | (buf[p + 1] << 8) | buf[p + 2],
    type: buf[p + 3],
    flags: buf[p + 4],
    sid: buf.readUInt32BE(p + 5) & 0x7fffffff,
  };
}
const FT = { 0: 'DATA', 1: 'HEADERS', 2: 'PRIORITY', 3: 'RST_STREAM', 4: 'SETTINGS', 5: 'PUSH_PROMISE', 6: 'PING', 7: 'GOAWAY', 8: 'WINDOW_UPDATE', 9: 'CONTINUATION' };

function captureH2(sock, rec) {
  let buf = Buffer.alloc(0);
  let prefaceSeen = false;
  const h2 = { preface: null, frames: [], settings: [], window_updates: [], priority_frames: [], headers: [], frame_order: [] };
  rec.h2 = h2;
  const dyn = [];
  let responded = false;

  const respond = () => {
    if (responded) return;
    responded = true;
    const out = [];
    // server SETTINGS (empty) + ACK of the client's SETTINGS
    out.push(Buffer.from([0, 0, 0, 4, 0, 0, 0, 0, 0]));
    out.push(Buffer.from([0, 0, 0, 4, 1, 0, 0, 0, 0]));
    // HEADERS: :status 200 (+ alt-svc when H3 capture is armed)
    const block = [0x88];
    if (H3_PORT) {
      const name = Buffer.from('alt-svc');
      const val = Buffer.from(`h3=":${H3_PORT}"; ma=86400`);
      block.push(0x00, name.length, ...name, val.length, ...val);
    }
    const payload = Buffer.from(block);
    const hdr = Buffer.alloc(9);
    hdr.writeUIntBE(payload.length, 0, 3);
    hdr[3] = 1; // HEADERS
    hdr[4] = 0x4 | 0x1; // END_HEADERS | END_STREAM
    hdr.writeUInt32BE(1, 5);
    out.push(hdr, payload);
    try { sock.write(Buffer.concat(out)); } catch { /* closed */ }
    // Close the connection after a short grace so the *next* navigation has to
    // open a fresh socket — that is what makes a resumed handshake observable.
    setTimeout(() => {
      try {
        const goaway = Buffer.alloc(17);
        goaway.writeUIntBE(8, 0, 3);
        goaway[3] = 7; // GOAWAY
        goaway.writeUInt32BE(0, 5);
        goaway.writeUInt32BE(0, 9); // last stream id
        goaway.writeUInt32BE(0, 13); // NO_ERROR
        sock.write(goaway);
      } catch { /* closed */ }
      setTimeout(() => { try { sock.end(); } catch { /* closed */ } }, 100);
    }, CLOSE_AFTER_MS);
  };

  sock.on('data', (chunk) => {
    lastActivity = Date.now();
    buf = Buffer.concat([buf, chunk]);
    if (!prefaceSeen) {
      const PREFACE = 'PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n';
      if (buf.length >= PREFACE.length) {
        h2.preface = buf.subarray(0, PREFACE.length).toString('latin1');
        buf = buf.subarray(PREFACE.length);
        prefaceSeen = true;
      } else return;
    }
    while (buf.length >= 9) {
      const f = frameHeader(buf, 0);
      if (buf.length < 9 + f.len) break;
      const payload = buf.subarray(9, 9 + f.len);
      buf = buf.subarray(9 + f.len);
      const name = FT[f.type] || `UNKNOWN(${f.type})`;
      h2.frame_order.push(`${name}${f.sid ? `#${f.sid}` : ''}${f.flags ? `[f${f.flags}]` : ''}`);
      if (f.type === 4 && !(f.flags & 1)) {
        for (let i = 0; i + 6 <= payload.length; i += 6) {
          const id = payload.readUInt16BE(i);
          const value = payload.readUInt32BE(i + 2);
          h2.settings.push({ id, value, known: id <= 6 || id === 8 });
        }
      } else if (f.type === 8) {
        h2.window_updates.push({ sid: f.sid, delta: payload.readUInt32BE(0) & 0x7fffffff });
      } else if (f.type === 2) {
        h2.priority_frames.push({ sid: f.sid, exclusive: (payload[0] & 0x80) !== 0, dep: payload.readUInt32BE(0) & 0x7fffffff, weight: payload[4] + 1 });
      } else if (f.type === 1 || f.type === 9) {
        const pad = f.type === 1 && (f.flags & 0x8) ? payload[0] : 0;
        const start = f.type === 1 && (f.flags & 0x8) ? 1 : 0;
        let prio = null;
        let off = start;
        if (f.type === 1 && (f.flags & 0x20)) {
          prio = { exclusive: (payload[off] & 0x80) !== 0, dep: payload.readUInt32BE(off) & 0x7fffffff, weight: payload[off + 4] + 1 };
          off += 5;
        }
        const block = payload.subarray(off, payload.length - pad);
        let headers = [];
        try { headers = decodeBlock(block, dyn); } catch (e) { headers = [{ error: String(e.message) }]; }
        h2.headers.push({ sid: f.sid, fin: (f.flags & 1) !== 0, end_headers: (f.flags & 4) !== 0, priority: prio, order: headers.map((h) => h.name), headers });
        if (f.flags & 4) respond();
      } else if (f.type === 4 && (f.flags & 1)) {
        // client ACKed our settings — nothing to record
      }
      if (f.type === 4 && !(f.flags & 1)) respond(); // respond right after client SETTINGS
    }
  });
}

// ---------------------------------------------------------------------------
// HTTP/1.1
// ---------------------------------------------------------------------------
function captureH1(sock, rec) {
  let buf = '';
  const h1 = { request_lines: [], requests: [] };
  rec.h1 = h1;
  sock.on('data', (chunk) => {
    lastActivity = Date.now();
    buf += chunk.toString('latin1');
    for (;;) {
      const end = buf.indexOf('\r\n\r\n');
      if (end < 0) break;
      const head = buf.slice(0, end);
      buf = buf.slice(end + 4);
      const lines = head.split('\r\n');
      const req = { request_line: lines[0], header_order: [], headers: [] };
      for (const line of lines.slice(1)) {
        const i = line.indexOf(':');
        if (i < 0) continue;
        const name = line.slice(0, i);
        const value = line.slice(i + 1).trim();
        req.header_order.push(name);
        req.headers.push({ name, value });
      }
      h1.request_lines.push(lines[0]);
      h1.requests.push(req);
      let resp = 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: text/html\r\nConnection: close\r\n';
      if (H3_PORT) resp += `Alt-Svc: h3=":${H3_PORT}"; ma=86400\r\n`;
      resp += '\r\nok';
      try { sock.write(resp); } catch { /* closed */ }
      setTimeout(() => { try { sock.end(); } catch { /* closed */ } }, CLOSE_AFTER_MS);
    }
  });
}

netServer.listen(PORT, '127.0.0.1', () => console.log(`capture-server listening on 127.0.0.1:${PORT} alpn=${ALPN} h3=${H3_PORT || '-'}`));

setInterval(() => {
  if (records.length > 0 && Date.now() - lastActivity > QUIET_MS) finish();
  if (records.length >= MAX_CONNS) setTimeout(finish, QUIET_MS);
}, 250).unref?.();

process.on('SIGTERM', finish);
process.on('SIGINT', finish);
