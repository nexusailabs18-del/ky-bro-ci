#!/usr/bin/env node
// KYVELIX-AGENTA-CHROMEREF: M5 H2 fingerprint capture.
//
// Drives Chrome-for-Testing 131 against the local TLS fixture server over
// HTTP/2 with `--log-net-log` enabled, then parses the netlog into a stable
// H2 connection fingerprint:
//   - ALPN negotiated protocol
//   - client SETTINGS: id/value pairs IN WIRE ORDER
//   - server SETTINGS: id/value pairs in wire order
//   - WINDOW_UPDATE frames (connection + stream), in order
//   - HEADERS frames: pseudo-header order, priority fields, header order
//   - frame type order for the whole connection
//
// The KYVELIX engine cannot be captured the same way: its TLS stack offers
// ALPN http/1.1 only (crates/net/src/tls.rs:75), so HTTP/2 is never
// negotiated and the entire crates/net/src/h2/ module is unwired. `--ours`
// mode therefore emits the engine's DECLARED H2Profile for side-by-side
// comparison, plus the ALPN fact.
//
// Usage:
//   node tests/chrome-reference/capture-h2.js --engine chrome --out tests/chrome-reference/chrome/h2.json
//   node tests/chrome-reference/capture-h2.js --engine kyvelix --out tests/chrome-reference/ours/h2.json

'use strict';

const fs = require('fs');
const path = require('path');
const { spawn } = require('child_process');
const http = require('http');

const CHROME_BIN =
  process.env.KYVELIX_CHROME_BIN ||
  '/mnt/temp/chrome-for-testing/chrome-linux64/chrome';
const TLS_BASE = process.env.KYVELIX_CHROMEREF_TLS_BASE || 'https://127.0.0.1:9501';
const TLS_HOST = process.env.KYVELIX_CHROMEREF_TLS_HOST || '127.0.0.1:9501';

const args = process.argv.slice(2);
function argValue(flag, dflt) {
  const i = args.indexOf(flag);
  return i >= 0 && args[i + 1] ? args[i + 1] : dflt;
}
const ENGINE = argValue('--engine', 'chrome');
const OUT = argValue('--out', null);
const CHROME_PORT = parseInt(argValue('--chrome-port', '9225'), 10);
const NETLOG = argValue('--netlog', '/mnt/temp/agentA-chrome-netlog.json');

const SETTING_NAMES = {
  0x1: 'SETTINGS_HEADER_TABLE_SIZE',
  0x2: 'SETTINGS_ENABLE_PUSH',
  0x3: 'SETTINGS_MAX_CONCURRENT_STREAMS',
  0x4: 'SETTINGS_INITIAL_WINDOW_SIZE',
  0x5: 'SETTINGS_MAX_FRAME_SIZE',
  0x6: 'SETTINGS_MAX_HEADER_LIST_SIZE',
  0x8: 'SETTINGS_ENABLE_CONNECT_PROTOCOL',
};

// ---------------------------------------------------------------------------
// netlog parsing
// ---------------------------------------------------------------------------
function parseNetlog(file) {
  const raw = fs.readFileSync(file, 'utf8');
  const data = JSON.parse(raw);
  // netlog's logEventTypes maps NAME -> numeric id; invert it.
  const byId = {};
  for (const [name, id] of Object.entries(data.constants.logEventTypes || {})) byId[id] = name;
  return { data, byId, events: data.events || [] };
}

// Chrome encodes SETTINGS entries as strings:
//   "[id:1 (SETTINGS_HEADER_TABLE_SIZE) value:65536]"
function parseSettingString(s) {
  const m = /^\[id:(\d+) \(([^)]*)\) value:(-?\d+)\]$/.exec(s);
  if (!m) return { raw: s };
  const id = parseInt(m[1], 10);
  return {
    id,
    name: m[2],
    value: parseInt(m[3], 10),
    known: SETTING_NAMES[id] !== undefined,
  };
}

// Chrome encodes headers as strings: "name: value".
function parseHeaderStrings(list) {
  return (list || []).map((s) => {
    const i = s.indexOf(': ');
    if (i < 0) return { name: s, value: '' };
    return { name: s.slice(0, i), value: s.slice(i + 2) };
  });
}

function extractH2(parsed, host) {
  const out = {
    host,
    alpn: null,
    tlsVersion: null,
    cipher: null,
    clientSettings: null,
    serverSettings: null,
    connectionWindowUpdates: [],
    streamWindowUpdates: [],
    headersFrames: [],
    pings: [],
    frameOrder: [],
    streamIds: [],
    notes: [],
  };

  // 1. Locate the HTTP2_SESSION for our host; its source.id identifies every
  //    subsequent frame event for that connection.
  const sessionIds = new Set();
  for (const e of parsed.events) {
    if (parsed.byId[e.type] !== 'HTTP2_SESSION') continue;
    const h = (e.params && e.params.host) || '';
    if (h === host) sessionIds.add(e.source.id);
  }
  if (!sessionIds.size) {
    out.notes.push('no HTTP2_SESSION found for host ' + host + ' — HTTP/2 was not negotiated');
    return out;
  }

  const sessionEvents = parsed.events.filter((e) => sessionIds.has(e.source && e.source.id));
  out.sessionEventCount = sessionEvents.length;

  for (const e of sessionEvents) {
    const name = parsed.byId[e.type] || '';
    const p = e.params || {};

    if (name === 'HTTP2_SESSION_INITIALIZED') out.alpn = p.protocol;

    if (name === 'HTTP2_SESSION_SEND_SETTINGS') {
      out.clientSettings = (p.settings || []).map(parseSettingString);
      out.frameOrder.push('SETTINGS(send)');
    } else if (name === 'HTTP2_SESSION_RECV_SETTINGS') {
      out.serverSettings = (p.settings || []).map(parseSettingString);
      out.frameOrder.push('SETTINGS(recv)');
    } else if (name === 'HTTP2_SESSION_SEND_SETTINGS_ACK') {
      out.frameOrder.push('SETTINGS_ACK(send)');
    } else if (name === 'HTTP2_SESSION_RECV_SETTINGS_ACK') {
      out.frameOrder.push('SETTINGS_ACK(recv)');
    } else if (name === 'HTTP2_SESSION_SEND_WINDOW_UPDATE' || name === 'HTTP2_SESSION_RECV_WINDOW_UPDATE') {
      const rec = {
        dir: name.includes('SEND') ? 'send' : 'recv',
        streamId: p.stream_id,
        delta: p.delta,
        windowSize: p.window_size,
      };
      if (p.stream_id === 0 || p.stream_id === undefined) out.connectionWindowUpdates.push(rec);
      else out.streamWindowUpdates.push(rec);
      out.frameOrder.push('WINDOW_UPDATE(' + rec.dir + ',stream=' + rec.streamId + ',delta=' + rec.delta + ')');
    } else if (name === 'HTTP2_SESSION_UPDATE_SEND_WINDOW' || name === 'HTTP2_SESSION_UPDATE_RECV_WINDOW') {
      // Internal flow-control bookkeeping (not a wire frame), but it reveals
      // the effective window sizes.
      out.frameOrder.push('FLOWCTL_UPDATE(' + (name.includes('SEND') ? 'send' : 'recv') + ',delta=' + p.delta + ',window=' + p.window_size + ')');
    } else if (name === 'HTTP2_STREAM_UPDATE_SEND_WINDOW' || name === 'HTTP2_STREAM_UPDATE_RECV_WINDOW') {
      out.frameOrder.push('FLOWCTL_STREAM_UPDATE(stream=' + p.stream_id + ',delta=' + p.delta + ',window=' + p.window_size + ')');
    } else if (name === 'HTTP2_SESSION_UPDATE_STREAMS_SEND_WINDOW_SIZE') {
      out.frameOrder.push('FLOWCTL_STREAMS_WINDOW(delta=' + p.delta_window_size + ')');
    } else if (name === 'HTTP2_SESSION_SEND_HEADERS' || name === 'HTTP2_SESSION_RECV_HEADERS') {
      const headers = parseHeaderStrings(p.headers);
      const rec = {
        dir: name.includes('SEND') ? 'send' : 'recv',
        streamId: p.stream_id,
        fin: p.fin,
        hasPriority: p.has_priority,
        exclusive: p.exclusive,
        parentStreamId: p.parent_stream_id,
        weight: p.weight,
        headers,
        pseudoOrder: headers.filter((h) => h.name.startsWith(':')).map((h) => h.name),
        headerNames: headers.filter((h) => !h.name.startsWith(':')).map((h) => h.name),
        priorityHeader: (headers.find((h) => h.name === 'priority') || {}).value || null,
      };
      out.headersFrames.push(rec);
      if (p.stream_id !== undefined) out.streamIds.push(p.stream_id);
      out.frameOrder.push('HEADERS(' + rec.dir + ',stream=' + p.stream_id + ')');
    } else if (name === 'HTTP2_SESSION_PING') {
      out.pings.push({ type: p.type, isAck: p.is_ack, uniqueId: p.unique_id });
      out.frameOrder.push('PING(' + p.type + ')');
    } else if (name === 'HTTP2_SESSION_CLOSE') {
      out.frameOrder.push('GOAWAY/CLOSE');
    }
  }

  out.streamIds = Array.from(new Set(out.streamIds)).sort((a, b) => a - b);

  // TLS details (from the socket events feeding this session).
  for (const e of parsed.events) {
    const name = parsed.byId[e.type] || '';
    const p = e.params || {};
    if (name === 'SSL_ALPN_NEGOTIATED' && !out.alpn) out.alpn = p.alpn_protocol;
    if (name === 'SSL_VERSION_NEGOTIATED' && p.version) out.tlsVersion = p.version;
    if (name === 'SSL_CONNECT_JOB' && p.cipher && !out.cipher) out.cipher = p.cipher;
  }

  return out;
}

// ---------------------------------------------------------------------------
// Chrome driver
// ---------------------------------------------------------------------------
function httpGetJson(u) {
  return new Promise((res, rej) => {
    http
      .get(u, (r) => {
        let b = '';
        r.on('data', (c) => (b += c));
        r.on('end', () => {
          try { res(JSON.parse(b)); } catch (e) { rej(e); }
        });
      })
      .on('error', rej);
  });
}

async function waitForPort(port, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      await httpGetJson(`http://127.0.0.1:${port}/json/version`);
      return true;
    } catch (e) {
      await new Promise((r) => setTimeout(r, 250));
    }
  }
  return false;
}

async function captureChrome() {
  if (fs.existsSync(NETLOG)) fs.unlinkSync(NETLOG);
  const proc = spawn(
    CHROME_BIN,
    [
      '--headless=new',
      '--no-sandbox',
      '--disable-gpu',
      '--no-first-run',
      '--no-default-browser-check',
      '--ignore-certificate-errors',
      `--remote-debugging-port=${CHROME_PORT}`,
      `--log-net-log=${NETLOG}`,
      '--net-log-capture-mode=Everything',
      '--user-data-dir=/mnt/temp/agentA-chrome-h2-profile',
      'about:blank',
    ],
    { stdio: ['ignore', 'ignore', 'pipe'] }
  );
  let stderr = '';
  proc.stderr.on('data', (d) => (stderr += d.toString()));

  const ok = await waitForPort(CHROME_PORT, 30000);
  if (!ok) throw new Error('chrome CDP not up: ' + stderr.slice(-400));

  const ver = await httpGetJson(`http://127.0.0.1:${CHROME_PORT}/json/version`);
  const WebSocket = require('ws');
  const ws = new WebSocket(ver.webSocketDebuggerUrl, { perMessageDeflate: false });
  await new Promise((res, rej) => { ws.on('open', res); ws.on('error', rej); });

  let id = 0;
  const pending = new Map();
  ws.on('message', (d) => {
    const m = JSON.parse(d);
    if (m.id && pending.has(m.id)) {
      const p = pending.get(m.id);
      pending.delete(m.id);
      m.error ? p.rej(new Error(JSON.stringify(m.error))) : p.res(m.result);
    }
  });
  const send = (method, params, sessionId) =>
    new Promise((res, rej) => {
      const i = ++id;
      pending.set(i, { res, rej });
      const msg = { id: i, method, params: params || {} };
      if (sessionId) msg.sessionId = sessionId;
      ws.send(JSON.stringify(msg));
    });

  const t = await send('Target.createTarget', { url: 'about:blank' });
  const a = await send('Target.attachToTarget', { targetId: t.targetId, flatten: true });
  const sid = a.sessionId;
  await send('Network.enable', {}, sid);
  await send('Page.enable', {}, sid);

  const navigations = [
    `${TLS_BASE}/chrome-ref/h2-probe.html`,
    `${TLS_BASE}/chrome-ref/api/data.json`,
  ];
  const navResults = [];
  for (const u of navigations) {
    try {
      const r = await send('Page.navigate', { url: u }, sid);
      navResults.push({ url: u, result: r });
    } catch (e) {
      navResults.push({ url: u, error: String(e && e.message) });
    }
    await new Promise((r) => setTimeout(r, 2000));
  }

  // Graceful shutdown: the netlog is finalized on clean exit (SIGKILL
  // truncates it mid-JSON).
  try { await send('Browser.close'); } catch (e) {}
  await new Promise((r) => setTimeout(r, 2000));
  if (proc.exitCode === null) {
    try { proc.kill('SIGTERM'); } catch (e) {}
    await new Promise((r) => setTimeout(r, 2000));
  }
  if (proc.exitCode === null) {
    try { proc.kill('SIGKILL'); } catch (e) {}
  }
  await new Promise((r) => setTimeout(r, 500));

  return { version: ver, navResults };
}

// ---------------------------------------------------------------------------
// Ours: the engine's DECLARED H2 profile (no live capture is possible)
// ---------------------------------------------------------------------------
function oursDeclaredProfile() {
  // Mirrors crates/net/src/h2/fingerprint.rs H2Profile::chrome_131_windows()
  // and crates/net/src/tls.rs default_alpn().
  return {
    source: 'crates/net/src/h2/fingerprint.rs H2Profile::chrome_131_windows()',
    alpnOffered: ['http/1.1'],
    alpnSource: 'crates/net/src/tls.rs:75 (default_connector)',
    settings: [
      { id: 0x1, name: 'SETTINGS_HEADER_TABLE_SIZE', value: 65536 },
      { id: 0x2, name: 'SETTINGS_ENABLE_PUSH', value: 0 },
      { id: 0x3, name: 'SETTINGS_MAX_CONCURRENT_STREAMS', value: 1000 },
      { id: 0x4, name: 'SETTINGS_INITIAL_WINDOW_SIZE', value: 6291456 },
      { id: 0x5, name: 'SETTINGS_MAX_FRAME_SIZE', value: 16384 },
      { id: 0x6, name: 'SETTINGS_MAX_HEADER_LIST_SIZE', value: 262144 },
    ],
    sendPriority: false,
    initialConnectionWindowUpdate: 15663106,
    initialStreamWindow: 6291456,
    usePriorityUpdate: true,
    wired: false,
    wiringNote:
      'H2Profile/build_client_preface are re-exported from crates/net/src/lib.rs:31 ' +
      'but never called by crates/net/src/client.rs — the h2 module is dead code.',
  };
}

// ---------------------------------------------------------------------------
async function main() {
  let out;
  if (ENGINE === 'chrome') {
    const { version, navResults } = await captureChrome();
    if (!fs.existsSync(NETLOG)) throw new Error('netlog not written: ' + NETLOG);
    const parsed = parseNetlog(NETLOG);
    const h2 = extractH2(parsed, TLS_HOST);

    // Copy the netlog next to the report so the capture is permanent.
    const dest = path.join(__dirname, 'chrome', 'h2-netlog.json');
    fs.mkdirSync(path.dirname(dest), { recursive: true });
    fs.copyFileSync(NETLOG, dest);

    out = {
      meta: {
        engine: 'chrome',
        browserVersion: version.Browser,
        tlsBase: TLS_BASE,
        capturedAt: new Date().toISOString(),
        netlogSource: 'chrome --log-net-log (copied to tests/chrome-reference/chrome/h2-netlog.json)',
        navigations: navResults,
        netlogEventCount: parsed.events.length,
      },
      h2,
    };
  } else {
    out = {
      meta: {
        engine: 'kyvelix',
        note:
          'No live H2 capture is possible: the KYVELIX TLS stack offers ALPN ' +
          'http/1.1 only, so HTTP/2 is never negotiated. This is the engine ' +
          'DECLARED profile, for comparison against the Chrome reference.',
        capturedAt: new Date().toISOString(),
      },
      h2: oursDeclaredProfile(),
    };
  }

  if (OUT) {
    fs.mkdirSync(path.dirname(OUT), { recursive: true });
    fs.writeFileSync(OUT, JSON.stringify(out, null, 2) + '\n');
    process.stdout.write(`wrote ${OUT}\n`);
  } else {
    process.stdout.write(JSON.stringify(out, null, 2) + '\n');
  }
  process.exit(0);
}

main().catch((e) => {
  process.stderr.write('h2 capture failed: ' + (e && e.stack ? e.stack : String(e)) + '\n');
  process.exit(1);
});
