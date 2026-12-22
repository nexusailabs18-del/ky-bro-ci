#!/usr/bin/env node
// KYVELIX-AGENTA-CHROMEREF: M4 capture — records the raw CDP Network event
// stream for a fixed navigation matrix, from ANY CDP-speaking engine.
//
// The same script runs against real Chrome-for-Testing 131 (the reference) and
// against the KYVELIX engine, so the two captures are directly comparable.
//
// A raw WebSocket CDP client is used deliberately (not puppeteer-core): the
// KYVELIX engine does not emit `Target.attachedToTarget` in response to an
// explicit `Target.attachToTarget`, which makes puppeteer's
// `CDPSession` creation fail ("CDPSession creation failed." at
// Connection.js:186). The raw client only needs sessionId routing, which both
// engines implement.
//
// Usage:
//   node tests/chrome-reference/capture.js --engine chrome --out tests/chrome-reference/chrome/matrix.json
//   node tests/chrome-reference/capture.js --engine kyvelix --cdp ws://127.0.0.1:9333/devtools/browser/XXX \
//        --out tests/chrome-reference/ours/matrix.json
//
// Volatile fields are normalized so the capture is stable across runs:
//   timestamp      -> tMs (ms since the case's first event, 0.1ms resolution)
//   wallTime       -> wallTimeOffsetMs (ms since the case's first wallTime)
//   requestId      -> requestIdShape (digits -> 'N') + requestIdIndex (ordinal)
//   loaderId       -> loaderIdShape + loaderIdIndex
//   frameId        -> frameIdShape + frameIdIndex
//   headers        -> sorted key list + FNV-1a value hash
//   remotePort     -> 'PORT'
//   timing         -> key list only (values are ms-since-requestTime, volatile)

'use strict';

const fs = require('fs');
const path = require('path');
const http = require('http');
const { spawn } = require('child_process');
const WebSocket = require('ws');

const CHROME_BIN =
  process.env.KYVELIX_CHROME_BIN ||
  '/mnt/temp/chrome-for-testing/chrome-linux64/chrome';
const FIXTURE_BASE = process.env.KYVELIX_CHROMEREF_BASE || 'http://127.0.0.1:9500';

const args = process.argv.slice(2);
function argValue(flag, dflt) {
  const i = args.indexOf(flag);
  return i >= 0 && args[i + 1] ? args[i + 1] : dflt;
}

const ENGINE = argValue('--engine', 'chrome');
const OUT = argValue('--out', null);
const CDP = argValue('--cdp', null);
const CHROME_PORT = parseInt(argValue('--chrome-port', '9224'), 10);
const SETTLE_MS = parseInt(argValue('--settle', '2500'), 10);

// ---------------------------------------------------------------------------
// The M4 matrix. Each case is one navigation; the recorded stream is every
// Network-domain event the engine emits for it.
// ---------------------------------------------------------------------------
const MATRIX = [
  { name: 'simple', kind: 'goto', url: `${FIXTURE_BASE}/chrome-ref/simple.html` },
  { name: 'subresources', kind: 'goto', url: `${FIXTURE_BASE}/chrome-ref/subresources.html` },
  { name: 'redirect-chain', kind: 'goto', url: `${FIXTURE_BASE}/chrome-ref/redirect-start.html` },
  { name: 'xhr', kind: 'goto', url: `${FIXTURE_BASE}/chrome-ref/xhr.html` },
  { name: 'fetch', kind: 'goto', url: `${FIXTURE_BASE}/chrome-ref/fetch.html` },
  { name: 'iframe', kind: 'goto', url: `${FIXTURE_BASE}/chrome-ref/iframe.html` },
  { name: 'data-url', kind: 'goto', url: 'data:text/html;charset=utf-8,%3Ch1%3Edata-url-target%3C%2Fh1%3E' },
  { name: 'post-form', kind: 'goto', url: `${FIXTURE_BASE}/chrome-ref/post-form.html` },
  { name: 'missing-404', kind: 'goto', url: `${FIXTURE_BASE}/chrome-ref/nope.html` },
];

// ---------------------------------------------------------------------------
// Normalization helpers
// ---------------------------------------------------------------------------
function shapeOfId(v) {
  if (typeof v !== 'string') return null;
  return v.replace(/[0-9]+/g, 'N');
}

function hashString(s) {
  let h = 2166136261 >>> 0;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619) >>> 0;
  }
  return ('00000000' + h.toString(16)).slice(-8);
}

class IdIndexer {
  constructor() { this.map = new Map(); }
  index(v) {
    if (typeof v !== 'string') return null;
    if (!this.map.has(v)) this.map.set(v, this.map.size);
    return this.map.get(v);
  }
}

function normalizeHeaders(headers) {
  if (!headers || typeof headers !== 'object') return null;
  const keys = Object.keys(headers).sort();
  const values = keys.map((k) => `${k}: ${headers[k]}`).join('\n');
  return { keys, valueHash: hashString(values) };
}

function normalizeResponse(resp) {
  if (!resp || typeof resp !== 'object') return resp;
  const out = {};
  for (const k of Object.keys(resp)) {
    const v = resp[k];
    switch (k) {
      case 'headers': out.headers = normalizeHeaders(v); break;
      case 'requestHeaders': out.requestHeaders = normalizeHeaders(v); break;
      case 'requestHeadersText': out.requestHeadersText = typeof v === 'string' ? hashString(v) : v; break;
      case 'remoteIPAddress': out.remoteIPAddress = v === '' ? '' : 'IP'; break;
      case 'remotePort': out.remotePort = 'PORT'; break;
      case 'responseTime': out.responseTime = 'TIME'; break;
      case 'timing': out.timing = v && typeof v === 'object' ? Object.keys(v).sort() : v; break;
      case 'connectionId': out.connectionId = 'CONNID'; break;
      case 'securityDetails':
        out.securityDetails = v && typeof v === 'object' ? {
          protocol: v.protocol,
          keyExchangeGroup: v.keyExchangeGroup,
          cipher: v.cipher,
          certificateId: 'CERTID',
          subjectName: v.subjectName,
          validFrom: 'TIME',
          validTo: 'TIME',
          certificateTransparencyCompliance: v.certificateTransparencyCompliance,
          encryptedClientHello: v.encryptedClientHello,
        } : v;
        break;
      default: out[k] = v;
    }
  }
  return out;
}

function normalizeRequest(req) {
  if (!req || typeof req !== 'object') return req;
  const out = {};
  for (const k of Object.keys(req)) {
    const v = req[k];
    if (k === 'headers') out.headers = normalizeHeaders(v);
    else out[k] = v;
  }
  return out;
}

function normalizeInitiator(init, ctx) {
  if (!init || typeof init !== 'object') return init;
  const out = {};
  for (const k of Object.keys(init)) {
    const v = init[k];
    if (k === 'frameId') { out.frameId = 'FID'; out.frameIdIndex = ctx.frames.index(v); }
    else if (k === 'nodeId') out.nodeId = 'NODEID';
    else out[k] = v;
  }
  return out;
}

function normalizeParams(method, p, ctx) {
  const out = {};
  for (const k of Object.keys(p)) {
    const v = p[k];
    switch (k) {
      case 'timestamp':
        out.tMs = ctx.baseTs === null ? 0 : Math.round((v - ctx.baseTs) * 10000) / 10;
        break;
      case 'wallTime':
        out.wallTimeOffsetMs = ctx.baseWall === null ? 0 : Math.round((v - ctx.baseWall) * 1000);
        break;
      case 'requestId':
        out.requestIdShape = shapeOfId(v);
        out.requestIdIndex = ctx.requests.index(v);
        break;
      case 'loaderId':
        out.loaderIdShape = shapeOfId(v);
        out.loaderIdIndex = ctx.loaders.index(v);
        break;
      case 'networkId': out.networkIdShape = shapeOfId(v); break;
      case 'frameId':
        out.frameIdShape = shapeOfId(v);
        out.frameIdIndex = ctx.frames.index(v);
        break;
      case 'parentFrameId':
        out.parentFrameIdShape = shapeOfId(v);
        out.parentFrameIdIndex = ctx.frames.index(v);
        break;
      case 'initiator': out.initiator = normalizeInitiator(v, ctx); break;
      case 'request': out.request = normalizeRequest(v); break;
      case 'redirectResponse': out.redirectResponse = normalizeResponse(v); break;
      case 'response': out.response = normalizeResponse(v); break;
      case 'headers': out.headers = normalizeHeaders(v); break;
      case 'requestHeaders': out.requestHeaders = normalizeHeaders(v); break;
      case 'headersText': out.headersText = typeof v === 'string' ? hashString(v) : v; break;
      case 'requestHeadersText': out.requestHeadersText = typeof v === 'string' ? hashString(v) : v; break;
      default: out[k] = v;
    }
  }
  return out;
}

// ---------------------------------------------------------------------------
// Minimal raw CDP client
// ---------------------------------------------------------------------------
class CdpClient {
  constructor(ws) {
    this.ws = ws;
    this.id = 0;
    this.pending = new Map();
    this.handlers = new Map(); // method -> Set(fn)
    ws.on('message', (data) => {
      let m;
      try { m = JSON.parse(data); } catch (e) { return; }
      if (m.id !== undefined && this.pending.has(m.id)) {
        const { res, rej } = this.pending.get(m.id);
        this.pending.delete(m.id);
        if (m.error) rej(new Error(m.error.code + ': ' + m.error.message));
        else res(m.result);
        return;
      }
      if (m.method) {
        const set = this.handlers.get(m.method);
        if (set) for (const fn of set) fn(m.params || {}, m.sessionId);
      }
    });
  }
  send(method, params, sessionId, timeoutMs = 20000) {
    const i = ++this.id;
    const msg = { id: i, method, params: params || {} };
    if (sessionId) msg.sessionId = sessionId;
    return new Promise((res, rej) => {
      const timer = setTimeout(() => {
        this.pending.delete(i);
        rej(new Error('timeout: ' + method));
      }, timeoutMs);
      this.pending.set(i, {
        res: (v) => { clearTimeout(timer); res(v); },
        rej: (e) => { clearTimeout(timer); rej(e); },
      });
      this.ws.send(JSON.stringify(msg));
    });
  }
  on(method, fn) {
    if (!this.handlers.has(method)) this.handlers.set(method, new Set());
    this.handlers.get(method).add(fn);
  }
  off(method, fn) {
    const s = this.handlers.get(method);
    if (s) s.delete(fn);
  }
  close() { try { this.ws.close(); } catch (e) {} }
}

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

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------
const NETWORK_EVENTS = [
  'Network.requestWillBeSent',
  'Network.requestWillBeSentExtraInfo',
  'Network.responseReceived',
  'Network.responseReceivedExtraInfo',
  'Network.loadingFinished',
  'Network.loadingFailed',
  'Network.dataReceived',
  'Network.requestServedFromCache',
  'Network.resourceChangedPriority',
  'Network.eventSourceMessageReceived',
  'Network.webSocketCreated',
  'Network.webSocketWillSendHandshakeRequest',
];

async function captureCase(client, testCase) {
  const events = [];
  const ctx = {
    baseTs: null,
    baseWall: null,
    requests: new IdIndexer(),
    loaders: new IdIndexer(),
    frames: new IdIndexer(),
  };

  const handlerFor = (method) => (p) => {
    if (ctx.baseTs === null && typeof p.timestamp === 'number') ctx.baseTs = p.timestamp;
    if (ctx.baseWall === null && typeof p.wallTime === 'number') ctx.baseWall = p.wallTime;
    events.push({ method, params: normalizeParams(method, p, ctx) });
  };
  const bound = NETWORK_EVENTS.map((m) => [m, handlerFor(m)]);
  for (const [m, fn] of bound) client.on(m, fn);

  // Fresh target per case so requestId/loaderId counters start clean.
  let targetId = null;
  let sessionId = null;
  try {
    const t = await client.send('Target.createTarget', { url: 'about:blank' });
    targetId = t.targetId;
    const a = await client.send('Target.attachToTarget', { targetId, flatten: true });
    sessionId = a.sessionId;
    await client.send('Network.enable', {}, sessionId);
    await client.send('Page.enable', {}, sessionId);

    if (testCase.kind === 'goto') {
      try {
        await client.send('Page.navigate', { url: testCase.url }, sessionId);
      } catch (e) {
        events.push({ method: '__navigateError', params: { message: String(e && e.message) } });
      }
    }
  } catch (e) {
    events.push({ method: '__setupError', params: { message: String(e && e.message) } });
  }

  await new Promise((r) => setTimeout(r, testCase.settleMs || SETTLE_MS));

  for (const [m, fn] of bound) client.off(m, fn);

  const result = { url: testCase.url, kind: testCase.kind, targetId, sessionId, events };
  if (targetId) {
    try { await client.send('Target.closeTarget', { targetId }); } catch (e) {}
  }
  return result;
}

async function main() {
  let chromeProc = null;
  let wsUrl = CDP;

  if (ENGINE === 'chrome') {
    chromeProc = spawn(
      CHROME_BIN,
      [
        '--headless=new',
        '--no-sandbox',
        '--disable-gpu',
        '--no-first-run',
        '--no-default-browser-check',
        `--remote-debugging-port=${CHROME_PORT}`,
        '--user-data-dir=/mnt/temp/agentA-chrome-capture-profile',
        '--window-size=1280,720',
        'about:blank',
      ],
      { stdio: ['ignore', 'ignore', 'pipe'] }
    );
    let stderr = '';
    chromeProc.stderr.on('data', (d) => (stderr += d.toString()));
    const ok = await waitForPort(CHROME_PORT, 30000);
    if (!ok) throw new Error('chrome did not open CDP port ' + CHROME_PORT + ': ' + stderr.slice(-500));
    const ver = await httpGetJson(`http://127.0.0.1:${CHROME_PORT}/json/version`);
    wsUrl = ver.webSocketDebuggerUrl;
  }

  const ws = new WebSocket(wsUrl, { perMessageDeflate: false, maxPayload: 256 * 1024 * 1024 });
  await new Promise((res, rej) => {
    ws.on('open', res);
    ws.on('error', rej);
  });
  const client = new CdpClient(ws);

  const version = await client.send('Browser.getVersion', {}, null, 10000).catch(() => null);
  const cases = {};

  for (const testCase of MATRIX) {
    cases[testCase.name] = await captureCase(client, testCase);
  }

  const out = {
    meta: {
      engine: ENGINE,
      browserVersion: version ? version.product + '/' + version.revision : wsUrl,
      protocolVersion: version ? version['protocol-version'] : null,
      userAgent: version ? version.userAgent : null,
      capturedAt: new Date().toISOString(),
      fixtureBase: FIXTURE_BASE,
      matrix: MATRIX.map((m) => m.name),
      normalization: {
        timestamp: 'tMs = ms since first event of the case (0.1ms resolution)',
        wallTime: 'wallTimeOffsetMs = ms since first wallTime of the case',
        requestId: 'requestIdShape (digits->N) + requestIdIndex (ordinal)',
        loaderId: 'loaderIdShape + loaderIdIndex',
        frameId: 'frameIdShape + frameIdIndex',
        headers: 'sorted key list + FNV-1a value hash',
        remotePort: 'literal "PORT"',
        timing: 'key list only (values are ms-since-requestTime, volatile)',
      },
    },
    cases,
  };

  if (OUT) {
    fs.mkdirSync(path.dirname(OUT), { recursive: true });
    fs.writeFileSync(OUT, JSON.stringify(out, null, 2) + '\n');
    process.stdout.write(`wrote ${OUT}\n`);
  } else {
    process.stdout.write(JSON.stringify(out, null, 2) + '\n');
  }

  client.close();
  if (chromeProc) {
    try { chromeProc.kill('SIGKILL'); } catch (e) {}
  }
  process.exit(0);
}

main().catch((e) => {
  process.stderr.write('capture failed: ' + (e && e.stack ? e.stack : String(e)) + '\n');
  process.exit(1);
});
