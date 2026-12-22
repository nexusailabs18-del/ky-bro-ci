#!/usr/bin/env node
// KYVELIX-AGENTA-CHROMEREF: M6 fingerprint baseline — a CreepJS-style probe
// suite run against real Chrome-for-Testing 131 (reference) and against the
// KYVELIX engine, producing the ours-vs-Chrome delta list the M6 gate wants.
//
// The probe is a single self-contained JS expression evaluated via
// Runtime.evaluate, so both engines run byte-identical code. It covers the
// surface CreepJS-style detectors actually fingerprint:
//   navigator, screen, window geometry, Intl/locale/timezone, Date/DST,
//   Math.random entropy, WebGL vendor/renderer/params/extensions, Canvas 2D
//   text+geometry hash, CSS feature queries, Performance timing shape,
//   Error.stack format, Function.prototype.toString, storage availability,
//   and API presence.
//
// Both engines are pinned to a 1280x720 viewport via
// Emulation.setDeviceMetricsOverride so geometry is comparable.
//
// KYVELIX must run WITHOUT KYVELIX_VIRTUAL_VIEWPORT (that flag freezes
// Math.random and Date, which would invalidate the entropy probes).
//
// Usage:
//   node tests/chrome-reference/probe-fingerprint.js --engine chrome --out tests/chrome-reference/chrome/fingerprint.json
//   node tests/chrome-reference/probe-fingerprint.js --engine kyvelix --cdp ws://... --out tests/chrome-reference/ours/fingerprint.json

'use strict';

const fs = require('fs');
const path = require('path');
const http = require('http');
const { spawn } = require('child_process');
const WebSocket = require('ws');

const CHROME_BIN =
  process.env.KYVELIX_CHROME_BIN ||
  '/mnt/temp/chrome-for-testing/chrome-linux64/chrome';
// KYVELIX-W81C: per-wave profile dir so concurrent waves never share a
// Chrome user-data-dir (Chrome locks it exclusively).
const CHROME_PROFILE_DIR =
  process.env.KYVELIX_CHROME_PROFILE_DIR ||
  '/mnt/temp/w81c-chrome-fp-profile';
const PROBE_URL = process.env.KYVELIX_CHROMEREF_PROBE_URL || 'http://127.0.0.1:9500/chrome-ref/fp-probe.html';

const args = process.argv.slice(2);
function argValue(flag, dflt) {
  const i = args.indexOf(flag);
  return i >= 0 && args[i + 1] ? args[i + 1] : dflt;
}
const ENGINE = argValue('--engine', 'chrome');
const OUT = argValue('--out', null);
const CDP = argValue('--cdp', null);
const CHROME_PORT = parseInt(argValue('--chrome-port', '9226'), 10);

// ---------------------------------------------------------------------------
// The probe. Returns a flat JSON object of "path -> value".
// ---------------------------------------------------------------------------
const PROBE = String.raw`
(function () {
  var out = {};
  function set(k, v) {
    try { out[k] = (v === undefined) ? '__undefined__' : v; }
    catch (e) { out[k] = '__throw__:' + e.message; }
  }
  function safe(fn) { try { return fn(); } catch (e) { return '__throw__:' + (e && e.message); } }

  // ---- navigator ----
  var navProps = ['userAgent','appVersion','platform','vendor','product','productSub','language','languages',
    'hardwareConcurrency','deviceMemory','maxTouchPoints','vendorSub','oscpu','cookieEnabled','pdfViewerEnabled',
    'webdriver','doNotTrack','appCodeName','appName','onLine','javaEnabled'];
  for (var i = 0; i < navProps.length; i++) {
    (function (p) { set('navigator.' + p, safe(function () {
      if (typeof navigator[p] === 'function') return String(navigator[p]());
      var v = navigator[p];
      return (v && v.constructor && v.constructor.name === 'Array') ? JSON.stringify(v) : v;
    })); })(navProps[i]);
  }
  set('navigator.plugins.length', safe(function(){return navigator.plugins ? navigator.plugins.length : null;}));
  set('navigator.plugins.names', safe(function(){
    if (!navigator.plugins) return null;
    var a=[]; for (var i=0;i<navigator.plugins.length;i++) a.push(navigator.plugins[i].name);
    return JSON.stringify(a);
  }));
  set('navigator.mimeTypes.length', safe(function(){return navigator.mimeTypes ? navigator.mimeTypes.length : null;}));
  set('navigator.userAgentData', safe(function(){
    if (!navigator.userAgentData) return '__absent__';
    var d = navigator.userAgentData;
    return JSON.stringify({brands: d.brands, mobile: d.mobile, platform: d.platform,
      highEntropy: safe(function(){ return d.getHighEntropyValues ? 'present' : 'absent'; })});
  }));
  set('navigator.connection', safe(function(){
    if (!navigator.connection) return '__absent__';
    var c = navigator.connection;
    return JSON.stringify({effectiveType: c.effectiveType, downlink: c.downlink, rtt: c.rtt, saveData: c.saveData});
  }));

  // ---- screen ----
  var scr = ['width','height','availWidth','availHeight','availLeft','availTop','colorDepth','pixelDepth','isExtended'];
  for (var i = 0; i < scr.length; i++) set('screen.' + scr[i], safe(function(){return screen[scr[i]];}));
  set('screen.orientation', safe(function(){
    if (!screen.orientation) return '__absent__';
    return JSON.stringify({type: screen.orientation.type, angle: screen.orientation.angle});
  }));

  // ---- window geometry ----
  set('window.devicePixelRatio', safe(function(){return window.devicePixelRatio;}));
  set('window.innerWidth', safe(function(){return window.innerWidth;}));
  set('window.innerHeight', safe(function(){return window.innerHeight;}));
  set('window.outerWidth', safe(function(){return window.outerWidth;}));
  set('window.outerHeight', safe(function(){return window.outerHeight;}));
  set('window.screenX', safe(function(){return window.screenX;}));
  set('window.screenY', safe(function(){return window.screenY;}));
  set('window.scrollX', safe(function(){return window.scrollX;}));
  set('document.documentElement.clientWidth', safe(function(){return document.documentElement.clientWidth;}));
  set('document.documentElement.clientHeight', safe(function(){return document.documentElement.clientHeight;}));

  // ---- Intl / locale / timezone ----
  set('Intl.DateTimeFormat.resolvedOptions', safe(function(){
    var r = new Intl.DateTimeFormat().resolvedOptions();
    return JSON.stringify({locale: r.locale, timeZone: r.timeZone, calendar: r.calendar,
      numberingSystem: r.numberingSystem, hour12: r.hour12, weekday: r.weekday, era: r.era});
  }));
  set('Intl.NumberFormat.resolvedOptions', safe(function(){
    var r = new Intl.NumberFormat().resolvedOptions();
    return JSON.stringify({locale: r.locale, numberingSystem: r.numberingSystem});
  }));
  set('Intl.DateTimeFormat.supportedLocalesOf', safe(function(){
    return new Intl.DateTimeFormat().resolvedOptions().timeZone;
  }));
  set('Date.timezoneOffset', safe(function(){return new Date().getTimezoneOffset();}));
  set('Date.DST.jan', safe(function(){return new Date(2024,0,15).getTimezoneOffset();}));
  set('Date.DST.jul', safe(function(){return new Date(2024,6,15).getTimezoneOffset();}));
  set('Date.toString', safe(function(){return String(new Date(0));}));
  set('Date.toLocaleString', safe(function(){return new Date(0).toLocaleString();}));
  set('Date.toLocaleDateString', safe(function(){return new Date(0).toLocaleDateString();}));
  set('Date.toLocaleTimeString', safe(function(){return new Date(0).toLocaleTimeString();}));

  // ---- Math.random entropy ----
  set('Math.random.samples', safe(function(){
    var a = []; for (var i = 0; i < 8; i++) a.push(Math.random());
    return JSON.stringify(a);
  }));
  set('Math.random.distinct', safe(function(){
    var s = {}; for (var i = 0; i < 200; i++) s[Math.random()] = 1;
    return Object.keys(s).length;
  }));
  set('Math.random.monotonic', safe(function(){
    var prev = -1, mono = true;
    for (var i = 0; i < 50; i++) { var v = Math.random(); if (v === prev) mono = false; prev = v; }
    return mono;
  }));
  set('Math.random.firstTwo', safe(function(){
    return Math.random().toString().slice(0, 18) + '|' + Math.random().toString().slice(0, 18);
  }));

  // ---- WebGL ----
  set('WebGL.vendor', safe(function(){
    var c = document.createElement('canvas'); var gl = c.getContext('webgl') || c.getContext('experimental-webgl');
    if (!gl) return '__absent__';
    var d = gl.getExtension('WEBGL_debug_renderer_info');
    return d ? gl.getParameter(d.UNMASKED_VENDOR_WEBGL) : gl.getParameter(gl.VENDOR);
  }));
  set('WebGL.renderer', safe(function(){
    var c = document.createElement('canvas'); var gl = c.getContext('webgl') || c.getContext('experimental-webgl');
    if (!gl) return '__absent__';
    var d = gl.getExtension('WEBGL_debug_renderer_info');
    return d ? gl.getParameter(d.UNMASKED_RENDERER_WEBGL) : gl.getParameter(gl.RENDERER);
  }));
  set('WebGL.version', safe(function(){
    var c = document.createElement('canvas'); var gl = c.getContext('webgl');
    return gl ? gl.getParameter(gl.VERSION) : '__absent__';
  }));
  set('WebGL.shadingLanguageVersion', safe(function(){
    var c = document.createElement('canvas'); var gl = c.getContext('webgl');
    return gl ? gl.getParameter(gl.SHADING_LANGUAGE_VERSION) : '__absent__';
  }));
  set('WebGL.params', safe(function(){
    var c = document.createElement('canvas'); var gl = c.getContext('webgl');
    if (!gl) return '__absent__';
    var names = ['MAX_TEXTURE_SIZE','MAX_VIEWPORT_DIMS','MAX_RENDERBUFFER_SIZE','MAX_VERTEX_ATTRIBS',
      'MAX_VARYING_VECTORS','MAX_VERTEX_UNIFORM_VECTORS','MAX_FRAGMENT_UNIFORM_VECTORS','MAX_TEXTURE_IMAGE_UNITS',
      'MAX_COMBINED_TEXTURE_IMAGE_UNITS','ALIASED_LINE_WIDTH_RANGE','ALIASED_POINT_SIZE_RANGE'];
    var o = {};
    for (var i = 0; i < names.length; i++) { try { o[names[i]] = gl.getParameter(gl[names[i]]); } catch (e) {} }
    return JSON.stringify(o);
  }));
  set('WebGL.extensions', safe(function(){
    var c = document.createElement('canvas'); var gl = c.getContext('webgl');
    if (!gl) return '__absent__';
    var e = gl.getSupportedExtensions();
    return e ? JSON.stringify(e.sort()) : null;
  }));
  set('WebGL.pixelReadback', safe(function(){
    var c = document.createElement('canvas'); c.width = 2; c.height = 2;
    var gl = c.getContext('webgl');
    if (!gl) return '__absent__';
    gl.clearColor(0.2, 0.4, 0.6, 1.0); gl.clear(gl.COLOR_BUFFER_BIT);
    var px = new Uint8Array(4); gl.readPixels(0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, px);
    return JSON.stringify(Array.prototype.slice.call(px));
  }));

  // ---- Canvas 2D ----
  set('Canvas2D.textHash', safe(function(){
    var c = document.createElement('canvas'); c.width = 320; c.height = 60;
    var x = c.getContext('2d');
    x.textBaseline = 'top'; x.font = '16px Arial';
    x.fillStyle = '#f60'; x.fillRect(0, 0, 200, 30);
    x.fillStyle = '#069'; x.font = '14px Arial';
    x.fillText('Kyvelix\u2666\ufffd\u4e2d\u6587', 2, 2);
    x.fillStyle = 'rgba(102,204,0,0.7)'; x.font = '18px Times';
    x.fillText('Cwm fjord bank glyphs vext quiz \u1e9e', 2, 30);
    var d = x.getImageData(0, 0, 320, 60).data;
    var h = 2166136261;
    for (var i = 0; i < d.length; i++) { h ^= d[i]; h = (h * 16777619) >>> 0; }
    return ('00000000' + h.toString(16)).slice(-8);
  }));
  set('Canvas2D.geometryHash', safe(function(){
    var c = document.createElement('canvas'); c.width = 200; c.height = 100;
    var x = c.getContext('2d');
    x.globalCompositeOperation = 'multiply';
    x.fillStyle = 'rgb(255,0,255)'; x.beginPath(); x.arc(50, 50, 40, 0, Math.PI * 2, true); x.closePath(); x.fill();
    x.fillStyle = 'rgb(0,255,255)'; x.beginPath(); x.arc(100, 50, 40, 0, Math.PI * 2, true); x.closePath(); x.fill();
    x.fillStyle = 'rgb(255,255,0)'; x.rect(0, 0, 100, 50);
    var d = x.getImageData(0, 0, 200, 100).data;
    var h = 2166136261;
    for (var i = 0; i < d.length; i++) { h ^= d[i]; h = (h * 16777619) >>> 0; }
    return ('00000000' + h.toString(16)).slice(-8);
  }));
  set('Canvas2D.fontMetrics', safe(function(){
    var c = document.createElement('canvas'); var x = c.getContext('2d');
    x.font = '16px Arial';
    var m = x.measureText('Kyvelix fingerprint');
    return JSON.stringify({width: m.width, actualBoundingBoxAscent: m.actualBoundingBoxAscent,
      actualBoundingBoxDescent: m.actualBoundingBoxDescent, fontBoundingBoxAscent: m.fontBoundingBoxAscent});
  }));
  set('Canvas2D.toDataURL.prefix', safe(function(){
    var c = document.createElement('canvas'); c.width = 8; c.height = 8;
    var x = c.getContext('2d'); x.fillStyle = '#123'; x.fillRect(0,0,8,8);
    var u = c.toDataURL();
    return u.slice(0, 40);
  }));

  // ---- CSS feature surface ----
  set('CSS.supports', safe(function(){
    var qs = ['display: grid','display: flex','(hover: hover)','(prefers-color-scheme: dark)',
      '(prefers-reduced-motion: reduce)','(-webkit-touch-callout: none)','(any-pointer: coarse)',
      'backdrop-filter: blur(2px)','color: color(display-p3 1 0 0)','accent-color: red'];
    var o = {};
    for (var i = 0; i < qs.length; i++) o[qs[i]] = CSS.supports(qs[i]);
    return JSON.stringify(o);
  }));
  set('CSS.matchMedia.dark', safe(function(){return matchMedia('(prefers-color-scheme: dark)').matches;}));
  set('CSS.matchMedia.hover', safe(function(){return matchMedia('(hover: hover)').matches;}));
  set('CSS.matchMedia.pointer', safe(function(){return matchMedia('(any-pointer: fine)').matches;}));
  set('CSS.computed.body', safe(function(){
    var s = getComputedStyle(document.body);
    return JSON.stringify({fontFamily: s.fontFamily, fontSize: s.fontSize, color: s.color,
      backgroundColor: s.backgroundColor, lineHeight: s.lineHeight});
  }));
  set('CSS.computed.html', safe(function(){
    var s = getComputedStyle(document.documentElement);
    return JSON.stringify({fontFamily: s.fontFamily, fontSize: s.fontSize, color: s.color});
  }));

  // ---- Performance ----
  set('performance.timeOrigin', safe(function(){return typeof performance.timeOrigin === 'number';}));
  set('performance.now.resolution', safe(function(){
    var a = performance.now(), b = performance.now();
    return (b - a) === 0 ? 'coarse-or-equal' : 'sub-ms';
  }));
  set('performance.getEntriesByType.navigation', safe(function(){
    var n = performance.getEntriesByType('navigation');
    if (!n || !n.length) return '__absent__';
    var e = n[0];
    return JSON.stringify(Object.keys(e.toJSON ? e.toJSON() : e).sort());
  }));
  set('performance.memory', safe(function(){
    return performance.memory ? JSON.stringify({jsHeapSizeLimit: performance.memory.jsHeapSizeLimit}) : '__absent__';
  }));

  // ---- Error stack format ----
  set('Error.stack.format', safe(function(){
    try { null.x; } catch (e) { return String(e.stack).split('\n').slice(0, 2).join(' || '); }
    return '__no-throw__';
  }));
  set('Error.message.format', safe(function(){
    try { null.x; } catch (e) { return e.name + ': ' + e.message; }
    return '__no-throw__';
  }));

  // ---- Function.prototype.toString ----
  set('Function.toString.native', safe(function(){return Function.prototype.toString.call(Math.sin).slice(0, 60);}));
  set('Function.toString.bound', safe(function(){return Function.prototype.toString.call(function(){}.bind(null)).slice(0, 40);}));

  // ---- API presence ----
  var apis = ['Worker','SharedWorker','ServiceWorker','WebSocket','EventSource','XMLHttpRequest','fetch','Request','Response',
    'Headers','AbortController','ReadableStream','WritableStream','TransformStream','Blob','File','FileReader','FormData',
    'URLSearchParams','URL','TextEncoder','TextDecoder','structuredClone','queueMicrotask','requestAnimationFrame',
    'cancelAnimationFrame','requestIdleCallback','ResizeObserver','IntersectionObserver','MutationObserver',
    'PerformanceObserver','ReportingObserver','CustomEvent','Event','EventTarget','AbortSignal','crypto','subtle',
    'indexedDB','localStorage','sessionStorage','caches','showOpenFilePicker','showDirectoryPicker',
    'Notification','Geolocation','MediaDevices','getUserMedia','SpeechSynthesis','speechSynthesis','AudioContext',
    'OfflineAudioContext','Gamepad','Bluetooth','USB','Serial','HID','NDEFReader','PaymentRequest','Credentials',
    'WebAuthentication','PublicKeyCredential','Credential','Notification','Permissions','PermissionStatus',
    'VisualViewport','screen','openDatabase','webkitRequestFileSystem','WeakRef','FinalizationRegistry',
    'Proxy','Reflect','BigInt','WebAssembly','Atomics','SharedArrayBuffer','BroadcastChannel','MessageChannel',
    'MessagePort','CloseEvent','ErrorEvent','PromiseRejectionEvent','TrustedTypePolicy','TrustedTypes',
    'CSSLayerBlockRule','CSSNestedDeclarations','Navigation','NavigationActivation','ViewTransition',
    'Sanitizer','Iterator','Set','WeakSet','WeakMap','RegExp','Date','Intl','Temporal','CompressionStream',
    'DecompressionStream','FileSystemHandle','StorageManager','Navigator','navigator','window','self','globalThis'];
  for (var i = 0; i < apis.length; i++) {
    (function (n) { set('api.' + n, safe(function () {
      var v;
      try { v = (typeof window !== 'undefined') ? window[n] : undefined; } catch (e) {}
      if (v === undefined) { try { v = globalThis[n]; } catch (e) {} }
      if (v === undefined) return '__absent__';
      return typeof v;
    })); })(apis[i]);
  }

  // ---- Storage ----
  set('storage.localStorage', safe(function(){
    try { localStorage.setItem('__kyprobe', '1'); var v = localStorage.getItem('__kyprobe'); localStorage.removeItem('__kyprobe'); return 'rw:' + v; }
    catch (e) { return '__throw__:' + e.name; }
  }));
  set('storage.sessionStorage', safe(function(){
    try { sessionStorage.setItem('__kyprobe', '1'); var v = sessionStorage.getItem('__kyprobe'); sessionStorage.removeItem('__kyprobe'); return 'rw:' + v; }
    catch (e) { return '__throw__:' + e.name; }
  }));
  set('storage.indexedDB', safe(function(){ return typeof indexedDB !== 'undefined' ? 'present' : '__absent__'; }));
  set('storage.cookieEnabled', safe(function(){ return navigator.cookieEnabled; }));

  // ---- misc ----
  set('misc.protocol', safe(function(){return location.protocol;}));
  set('misc.origin', safe(function(){return location.origin;}));
  set('misc.charset', safe(function(){return document.characterSet;}));
  set('misc.compatMode', safe(function(){return document.compatMode;}));
  set('misc.hidden', safe(function(){return document.hidden;}));
  set('misc.visibilityState', safe(function(){return document.visibilityState;}));
  set('misc.readyState', safe(function(){return document.readyState;}));
  set('misc.cookie', safe(function(){return document.cookie === '' ? '(empty)' : '(set)';}));
  set('misc.doNotTrack', safe(function(){return navigator.doNotTrack;}));
  set('misc.globalThis.keys', safe(function(){
    var a = Object.getOwnPropertyNames(globalThis).sort();
    return a.length + ':' + a.slice(0, 5).join(',');
  }));
  set('misc.window.keys', safe(function(){
    var a = Object.getOwnPropertyNames(window).sort();
    return a.length + ':' + a.slice(0, 5).join(',');
  }));
  set('misc.document.all', safe(function(){return typeof document.all;}));
  set('misc.toStringTag', safe(function(){return Object.prototype.toString.call(window);}));
  set('misc.navigator.toStringTag', safe(function(){return Object.prototype.toString.call(navigator);}));
  set('misc.screen.toStringTag', safe(function(){return Object.prototype.toString.call(screen);}));

  return JSON.stringify(out);
})()
`;

// ---------------------------------------------------------------------------
// CDP driver (raw WebSocket, shared by both engines)
// ---------------------------------------------------------------------------
class Cdp {
  constructor(ws) {
    this.ws = ws;
    this.id = 0;
    this.pending = new Map();
    ws.on('message', (d) => {
      let m;
      try { m = JSON.parse(d); } catch (e) { return; }
      if (m.id !== undefined && this.pending.has(m.id)) {
        const p = this.pending.get(m.id);
        this.pending.delete(m.id);
        if (m.error) p.rej(new Error(m.error.code + ': ' + m.error.message));
        else p.res(m.result);
      }
    });
  }
  send(method, params, sessionId, timeoutMs = 30000) {
    const i = ++this.id;
    const msg = { id: i, method, params: params || {} };
    if (sessionId) msg.sessionId = sessionId;
    return new Promise((res, rej) => {
      const timer = setTimeout(() => { this.pending.delete(i); rej(new Error('timeout: ' + method)); }, timeoutMs);
      this.pending.set(i, { res: (v) => { clearTimeout(timer); res(v); }, rej: (e) => { clearTimeout(timer); rej(e); } });
      this.ws.send(JSON.stringify(msg));
    });
  }
  close() { try { this.ws.close(); } catch (e) {} }
}

function httpGetJson(u) {
  return new Promise((res, rej) => {
    http.get(u, (r) => {
      let b = '';
      r.on('data', (c) => (b += c));
      r.on('end', () => { try { res(JSON.parse(b)); } catch (e) { rej(e); } });
    }).on('error', rej);
  });
}

async function waitForPort(port, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try { await httpGetJson(`http://127.0.0.1:${port}/json/version`); return true; }
    catch (e) { await new Promise((r) => setTimeout(r, 250)); }
  }
  return false;
}

async function runProbe(cdp, sessionId) {
  const r = await cdp.send(
    'Runtime.evaluate',
    { expression: PROBE, returnByValue: true, awaitPromise: false },
    sessionId,
    60000
  );
  if (r.exceptionDetails) {
    throw new Error('probe threw: ' + JSON.stringify(r.exceptionDetails).slice(0, 400));
  }
  const val = r.result && r.result.value;
  if (typeof val !== 'string') throw new Error('probe returned non-string: ' + JSON.stringify(r.result).slice(0, 300));
  return JSON.parse(val);
}

async function main() {
  let chromeProc = null;
  let wsUrl = CDP;

  if (ENGINE === 'chrome') {
    chromeProc = spawn(
      CHROME_BIN,
      [
        '--headless=new', '--no-sandbox', '--disable-gpu', '--no-first-run',
        '--no-default-browser-check', `--remote-debugging-port=${CHROME_PORT}`,
        `--user-data-dir=${CHROME_PROFILE_DIR}`,
        '--window-size=1280,720', 'about:blank',
      ],
      { stdio: ['ignore', 'ignore', 'pipe'] }
    );
    let stderr = '';
    chromeProc.stderr.on('data', (d) => (stderr += d.toString()));
    const ok = await waitForPort(CHROME_PORT, 30000);
    if (!ok) throw new Error('chrome CDP not up: ' + stderr.slice(-400));
    const ver = await httpGetJson(`http://127.0.0.1:${CHROME_PORT}/json/version`);
    wsUrl = ver.webSocketDebuggerUrl;
  }

  const ws = new WebSocket(wsUrl, { perMessageDeflate: false, maxPayload: 256 * 1024 * 1024 });
  await new Promise((res, rej) => { ws.on('open', res); ws.on('error', rej); });
  const cdp = new Cdp(ws);

  const version = await cdp.send('Browser.getVersion', {}, null, 10000).catch(() => null);

  const t = await cdp.send('Target.createTarget', { url: 'about:blank' });
  const a = await cdp.send('Target.attachToTarget', { targetId: t.targetId, flatten: true });
  const sid = a.sessionId;
  await cdp.send('Runtime.enable', {}, sid);
  await cdp.send('Page.enable', {}, sid);

  // Pin both engines to the same viewport so geometry is comparable.
  await cdp.send(
    'Emulation.setDeviceMetricsOverride',
    { width: 1280, height: 720, deviceScaleFactor: 1, mobile: false },
    sid
  ).catch(() => {});

  let navOk = true;
  try {
    await cdp.send('Page.navigate', { url: PROBE_URL }, sid);
  } catch (e) {
    navOk = false;
  }
  await new Promise((r) => setTimeout(r, 2500));

  const probe = await runProbe(cdp, sid);

  const out = {
    meta: {
      engine: ENGINE,
      browserVersion: version ? version.product + '/' + version.revision : wsUrl,
      userAgent: version ? version.userAgent : null,
      probeUrl: PROBE_URL,
      navigated: navOk,
      viewport: '1280x720 (Emulation.setDeviceMetricsOverride)',
      capturedAt: new Date().toISOString(),
      probeFieldCount: Object.keys(probe).length,
    },
    probe,
  };

  if (OUT) {
    fs.mkdirSync(path.dirname(OUT), { recursive: true });
    fs.writeFileSync(OUT, JSON.stringify(out, null, 2) + '\n');
    process.stdout.write(`wrote ${OUT} (${Object.keys(probe).length} fields)\n`);
  } else {
    process.stdout.write(JSON.stringify(out, null, 2) + '\n');
  }

  cdp.close();
  if (chromeProc) { try { chromeProc.kill('SIGKILL'); } catch (e) {} }
  process.exit(0);
}

main().catch((e) => {
  process.stderr.write('probe failed: ' + (e && e.stack ? e.stack : String(e)) + '\n');
  process.exit(1);
});
