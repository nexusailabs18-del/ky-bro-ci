// Kyvelix backend-node prelude — Node.js-compatible surface on QuickJS.
// Installed once per context by NodeWebApiRegistry::register_all, AFTER the
// QuickJS web-api host fns and the node host fns are registered.
// Placeholders __KY_*__ are substituted by the Rust side before eval.
(function () {
'use strict';
var g = globalThis;

// ================= byte helpers =================
function utf8Encode(str) {
  var bytes = [];
  for (var i = 0; i < str.length; i++) {
    var cp = str.charCodeAt(i);
    if (cp >= 0xD800 && cp <= 0xDBFF && i + 1 < str.length) {
      var lo = str.charCodeAt(i + 1);
      if (lo >= 0xDC00 && lo <= 0xDFFF) { cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00); i++; }
    }
    if (cp < 0x80) bytes.push(cp);
    else if (cp < 0x800) bytes.push(0xC0 | (cp >> 6), 0x80 | (cp & 0x3F));
    else if (cp < 0x10000) bytes.push(0xE0 | (cp >> 12), 0x80 | ((cp >> 6) & 0x3F), 0x80 | (cp & 0x3F));
    else bytes.push(0xF0 | (cp >> 18), 0x80 | ((cp >> 12) & 0x3F), 0x80 | ((cp >> 6) & 0x3F), 0x80 | (cp & 0x3F));
  }
  return Uint8Array.from(bytes);
}
function utf8Decode(bytes) {
  var out = '';
  for (var i = 0; i < bytes.length;) {
    var b = bytes[i], cp, len;
    if (b < 0x80) { cp = b; len = 1; }
    else if ((b & 0xE0) === 0xC0) { cp = b & 0x1F; len = 2; }
    else if ((b & 0xF0) === 0xE0) { cp = b & 0x0F; len = 3; }
    else if ((b & 0xF8) === 0xF0) { cp = b & 0x07; len = 4; }
    else { out += '�'; i++; continue; }
    var ok = true;
    for (var j = 1; j < len; j++) {
      if (i + j >= bytes.length || (bytes[i + j] & 0xC0) !== 0x80) { ok = false; break; }
      cp = (cp << 6) | (bytes[i + j] & 0x3F);
    }
    if (!ok) { out += '�'; i++; continue; }
    if (cp < 0x10000) out += String.fromCharCode(cp);
    else { cp -= 0x10000; out += String.fromCharCode(0xD800 + (cp >> 10), 0xDC00 + (cp & 0x3FF)); }
    i += len;
  }
  return out;
}
var B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
function bytesToB64(bytes) {
  var out = '';
  for (var i = 0; i < bytes.length; i += 3) {
    var b0 = bytes[i], b1 = i + 1 < bytes.length ? bytes[i + 1] : 0, b2 = i + 2 < bytes.length ? bytes[i + 2] : 0;
    var n = (b0 << 16) | (b1 << 8) | b2;
    out += B64[(n >> 18) & 63] + B64[(n >> 12) & 63];
    out += (i + 1 < bytes.length) ? B64[(n >> 6) & 63] : '=';
    out += (i + 2 < bytes.length) ? B64[n & 63] : '=';
  }
  return out;
}
function b64ToBytes(s) {
  s = String(s).replace(/[^A-Za-z0-9+/=]/g, '');
  var bytes = [];
  var acc = 0, bits = 0;
  for (var i = 0; i < s.length; i++) {
    var c = s.charAt(i);
    if (c === '=') break;
    var v = B64.indexOf(c);
    if (v < 0) continue;
    acc = (acc << 6) | v; bits += 6;
    if (bits >= 8) { bits -= 8; bytes.push((acc >> bits) & 0xFF); }
  }
  return Uint8Array.from(bytes);
}
function bytesToHex(bytes) {
  var out = '';
  for (var i = 0; i < bytes.length; i++) out += (bytes[i] < 16 ? '0' : '') + bytes[i].toString(16);
  return out;
}
function hexToBytes(s) {
  s = String(s).replace(/[^0-9a-fA-F]/g, '');
  var bytes = new Uint8Array(s.length >> 1);
  for (var i = 0; i < bytes.length; i++) bytes[i] = parseInt(s.substr(i * 2, 2), 16);
  return bytes;
}
function bytesToBinary(bytes) {
  var s = '';
  for (var i = 0; i < bytes.length; i++) s += String.fromCharCode(bytes[i]);
  return s;
}
function binaryToBytes(s) {
  var b = new Uint8Array(s.length);
  for (var i = 0; i < s.length; i++) b[i] = s.charCodeAt(i) & 0xFF;
  return b;
}
function utf16leEncode(str) {
  var b = new Uint8Array(str.length * 2);
  for (var i = 0; i < str.length; i++) {
    var c = str.charCodeAt(i);
    b[i * 2] = c & 0xFF; b[i * 2 + 1] = (c >> 8) & 0xFF;
  }
  return b;
}
function utf16leDecode(bytes) {
  var out = '';
  for (var i = 0; i + 1 < bytes.length; i += 2) out += String.fromCharCode(bytes[i] | (bytes[i + 1] << 8));
  return out;
}
function normalizeEncoding(enc) {
  var e = String(enc == null ? 'utf8' : enc).toLowerCase().replace(/[-_]/g, '');
  if (e === 'utf8' || e === 'utf') return 'utf8';
  if (e === 'utf16le' || e === 'ucs2' || e === 'unicode') return 'utf16le';
  if (e === 'latin1' || e === 'binary') return 'latin1';
  if (e === 'base64' || e === 'base64url') return 'base64';
  if (e === 'hex') return 'hex';
  if (e === 'ascii') return 'ascii';
  return e;
}
function encodeBytes(str, enc) {
  switch (normalizeEncoding(enc)) {
    case 'utf8': return utf8Encode(String(str));
    case 'utf16le': return utf16leEncode(String(str));
    case 'latin1': return binaryToBytes(String(str));
    case 'ascii': { var b = binaryToBytes(String(str)); for (var i = 0; i < b.length; i++) b[i] &= 0x7F; return b; }
    case 'base64': return b64ToBytes(str);
    case 'hex': return hexToBytes(str);
    default: return utf8Encode(String(str));
  }
}
function decodeBytes(bytes, enc) {
  switch (normalizeEncoding(enc)) {
    case 'utf8': return utf8Decode(bytes);
    case 'utf16le': return utf16leDecode(bytes);
    case 'latin1': return bytesToBinary(bytes);
    case 'ascii': { var s = bytesToBinary(bytes), o = ''; for (var i = 0; i < s.length; i++) o += String.fromCharCode(s.charCodeAt(i) & 0x7F); return o; }
    case 'base64': return bytesToB64(bytes);
    case 'hex': return bytesToHex(bytes);
    default: return utf8Decode(bytes);
  }
}
// ================= process =================
function ProcessExit(code) {
  this.name = 'ProcessExit';
  this.code = code | 0;
  this.message = 'process.exit(' + (code | 0) + ')';
  if (Error.captureStackTrace) Error.captureStackTrace(this, ProcessExit);
}
ProcessExit.prototype = Object.create(Error.prototype);
ProcessExit.prototype.constructor = ProcessExit;

var envSnapshot = {};
try { envSnapshot = __kyvelix_node_env() || {}; } catch (_) { envSnapshot = {}; }

var nextTickQueue = [];
var nextTickScheduled = false;
function runNextTicks() {
  nextTickScheduled = false;
  var i = 0;
  while (i < nextTickQueue.length) {
    var item = nextTickQueue[i++];
    try { item[0].apply(null, item[1]); } catch (e) { reportError(e); }
  }
  nextTickQueue.length = 0;
  pumpTimers();
}
function reportError(e) {
  try {
    if (typeof console !== 'undefined' && console.error) console.error(e);
  } catch (_) { /* swallow */ }
}

var process = {
  pid: (function () { try { return __kyvelix_node_pid(); } catch (_) { return 0; } })(),
  ppid: (function () { try { return __kyvelix_node_ppid(); } catch (_) { return 0; } })(),
  platform: '__KY_PLATFORM__',
  arch: '__KY_ARCH__',
  version: '__KY_NODE_VERSION__',
  versions: { node: '__KY_NODE_VERSION__'.replace(/^v/, ''), modules: '115', quickjs: '0.10.1', kyvelix: '0.1.0' },
  release: { name: 'node', sourceUrl: '', headersUrl: '', libUrl: '' },
  execPath: (function () { try { return __kyvelix_node_exec_path(); } catch (_) { return 'kyvelix'; } })(),
  argv: [],
  argv0: 'node',
  execArgv: [],
  env: envSnapshot,
  title: 'node',
  exitCode: 0,
  debugPort: 9229,
  config: {},
  features: {},
  allowedNodeEnvironmentFlags: new Set(),
  noDeprecation: false,
  throwDeprecation: false,
  traceDeprecation: false,
  traceWarnings: false,
  cwd: function () { try { return __kyvelix_node_cwd(); } catch (_) { return '/'; } },
  chdir: function (dir) {
    var r = __kyvelix_node_chdir(String(dir));
    if (!r || !r.ok) {
      var e = new Error("ENOENT: no such file or directory, chdir '" + dir + "'");
      e.code = (r && r.code) || 'ENOENT'; e.syscall = 'chdir'; e.path = String(dir);
      throw e;
    }
  },
  nextTick: function (cb) {
    var args = new Array(arguments.length - 1);
    for (var i = 1; i < arguments.length; i++) args[i - 1] = arguments[i];
    if (typeof cb !== 'function') throw new TypeError('callback must be a function');
    nextTickQueue.push([cb, args]);
    if (!nextTickScheduled) {
      nextTickScheduled = true;
      queueMicrotask(runNextTicks);
    }
  },
  hrtime: function (prev) {
    var t = __kyvelix_node_hrtime();
    var sec = t[0], nano = t[1];
    if (prev) {
      sec -= prev[0]; nano -= prev[1];
      if (nano < 0) { sec -= 1; nano += 1e9; }
    }
    return [sec, nano];
  },
  uptime: function () { try { return __kyvelix_node_uptime(); } catch (_) { return 0; } },
  memoryUsage: function () {
    try { return __kyvelix_node_memory_usage(); } catch (_) { return { rss: 0, heapTotal: 0, heapUsed: 0, external: 0, arrayBuffers: 0 }; }
  },
  cpuUsage: function (prev) { try { return __kyvelix_node_cpu_usage(prev ? JSON.stringify(prev) : null); } catch (_) { return { user: 0, system: 0 }; } },
  resourceUsage: function () { return { userCPUTime: 0, systemCPUTime: 0, maxRSS: 0 }; },
  exit: function (code) {
    var c = code === undefined ? (process.exitCode || 0) : (code | 0);
    process.exitCode = c;
    throw new ProcessExit(c);
  },
  abort: function () { throw new ProcessExit(134); },
  kill: function (pid, signal) {
    var sig = signal === undefined ? 'SIGTERM' : signal;
    var r = __kyvelix_node_kill(pid | 0, String(sig));
    if (r && r.ok) return true;
    var e = new Error('kill ESRCH'); e.code = 'ESRCH'; e.errno = -3; e.syscall = 'kill';
    throw e;
  },
  umask: function () { return 0; },
  getegid: function () { return 1000; },
  geteuid: function () { return 1000; },
  getgid: function () { return 1000; },
  getuid: function () { return 1000; },
  getgroups: function () { return [1000]; },
  setuid: function () {}, setgid: function () {}, setegid: function () {}, seteuid: function () {}, setgroups: function () {},
  getgroups2: undefined,
  emitWarning: function (warning, type, code) {
    var msg = typeof warning === 'string' ? warning : (warning && warning.message) || String(warning);
    if (typeof console !== 'undefined' && console.error) console.error('(' + (type || 'Warning') + ') ' + msg);
  },
  binding: function () { throw new Error('process.binding is not supported in the Kyvelix node backend'); },
  dlopen: function () { throw new Error('process.dlopen is not supported in the Kyvelix node backend'); },
  cwd0: undefined,
};
process.argv = [process.execPath];
process.stdout = { fd: 1, isTTY: false, columns: 80, rows: 24,
  write: function (chunk) { try { __kyvelix_node_stdout_write(String(chunk)); } catch (_) {} return true; },
  end: function () {}, on: function () { return process.stdout; }, once: function () { return process.stdout; },
  writeHead: function () {}, cork: function () {}, uncork: function () {} };
process.stderr = { fd: 2, isTTY: false, columns: 80, rows: 24,
  write: function (chunk) { try { __kyvelix_node_stderr_write(String(chunk)); } catch (_) {} return true; },
  end: function () {}, on: function () { return process.stderr; }, once: function () { return process.stderr; },
  writeHead: function () {}, cork: function () {}, uncork: function () {} };
process.stdin = { fd: 0, isTTY: false, readable: true,
  resume: function () { return process.stdin; }, pause: function () { return process.stdin; },
  on: function () { return process.stdin; }, once: function () { return process.stdin; },
  setEncoding: function () { return process.stdin; }, setRawMode: function () { return process.stdin; },
  read: function () { return null; }, push: function () {}, unshift: function () {} };
// Minimal EventEmitter-ish surface on process (Node's process is an EventEmitter).
var processListeners = {};
process.on = function (ev, cb) { (processListeners[ev] = processListeners[ev] || []).push(cb); return process; };
process.once = function (ev, cb) { var w = function () { process.removeListener(ev, w); return cb.apply(this, arguments); }; return process.on(ev, w); };
process.addListener = process.on;
process.prependListener = function (ev, cb) { (processListeners[ev] = processListeners[ev] || []).unshift(cb); return process; };
process.prependOnceListener = function (ev, cb) { var w = function () { process.removeListener(ev, w); return cb.apply(this, arguments); }; return process.prependListener(ev, w); };
process.removeListener = process.off = function (ev, cb) { var l = processListeners[ev]; if (l) { var i = l.indexOf(cb); if (i >= 0) l.splice(i, 1); } return process; };
process.removeAllListeners = function (ev) { if (ev === undefined) processListeners = {}; else delete processListeners[ev]; return process; };
process.listeners = function (ev) { return (processListeners[ev] || []).slice(); };
process.listenerCount = function (ev) { return (processListeners[ev] || []).length; };
process.eventNames = function () { return Object.keys(processListeners); };
process.setMaxListeners = function () { return process; };
process.getMaxListeners = function () { return 10; };
process.emit = function (ev) {
  var l = (processListeners[ev] || []).slice();
  var args = Array.prototype.slice.call(arguments, 1);
  for (var i = 0; i < l.length; i++) { try { l[i].apply(process, args); } catch (e) { reportError(e); } }
  return l.length > 0;
};
process.hrtime.bigint = function () { var t = __kyvelix_node_hrtime(); return BigInt(t[0]) * 1000000000n + BigInt(t[1]); };
g.process = process;
g.global = g;
// ================= timers =================
// JS-side timer heap. Delay-0 timers fire on the microtask queue; delayed
// timers fire when the host pumps (globalThis.__kyvelix_node_pump_timers),
// which the CDP layer does per frame and process.nextTick drains do
// opportunistically. Real-time delivery of delay>0 timers requires the host
// event loop to pump — same contract as the browser prelude.
var timerId = 0;
var timerQueue = [];
function nowMs() {
  try { if (typeof __kyvelix_timer_now === 'function') return __kyvelix_timer_now(); } catch (_) {}
  return Date.now();
}
function pumpTimers() {
  var now = nowMs();
  for (var i = 0; i < timerQueue.length;) {
    var t = timerQueue[i];
    if (t.cancelled) { timerQueue.splice(i, 1); continue; }
    if (t.when <= now) {
      timerQueue.splice(i, 1);
      if (t.interval > 0 && !t.cancelled) { t.when = now + t.interval; timerQueue.push(t); }
      try { t.cb.apply(null, t.args); } catch (e) { reportError(e); }
    } else { i++; }
  }
}
g.__kyvelix_node_pump_timers = pumpTimers;
function addTimer(cb, delay, args, interval) {
  if (typeof cb !== 'function') throw new TypeError('callback must be a function');
  var d = Number(delay); if (!isFinite(d) || d < 0) d = 0;
  var t = { id: ++timerId, cb: cb, args: args, when: nowMs() + d, interval: interval ? Math.max(1, Math.floor(d)) : 0, cancelled: false };
  timerQueue.push(t);
  if (d === 0) queueMicrotask(pumpTimers);
  return t.id;
}
function clearTimer(id) {
  for (var i = 0; i < timerQueue.length; i++) {
    if (timerQueue[i].id === id) { timerQueue[i].cancelled = true; timerQueue.splice(i, 1); return; }
  }
}
function setTimeout(cb, delay) { return addTimer(cb, delay, Array.prototype.slice.call(arguments, 2), false); }
function setInterval(cb, delay) { return addTimer(cb, delay, Array.prototype.slice.call(arguments, 2), true); }
function clearTimeout(id) { clearTimer(id); }
function clearInterval(id) { clearTimer(id); }
var immediateId = 0;
var immediateQueue = [];
var immediateScheduled = false;
function runImmediates() {
  immediateScheduled = false;
  var q = immediateQueue;
  immediateQueue = [];
  for (var i = 0; i < q.length; i++) {
    if (q[i].cancelled) continue;
    try { q[i].cb.apply(null, q[i].args); } catch (e) { reportError(e); }
  }
}
function setImmediate(cb) {
  if (typeof cb !== 'function') throw new TypeError('callback must be a function');
  var rec = { id: ++immediateId, cb: cb, args: Array.prototype.slice.call(arguments, 1), cancelled: false };
  immediateQueue.push(rec);
  if (!immediateScheduled) { immediateScheduled = true; queueMicrotask(runImmediates); }
  return rec.id;
}
function clearImmediate(id) {
  for (var i = 0; i < immediateQueue.length; i++) if (immediateQueue[i].id === id) { immediateQueue[i].cancelled = true; return; }
}
if (typeof g.setTimeout === 'undefined') {
  g.setTimeout = setTimeout; g.clearTimeout = clearTimeout;
  g.setInterval = setInterval; g.clearInterval = clearInterval;
  g.setImmediate = setImmediate; g.clearImmediate = clearImmediate;
}

// ================= console =================
if (typeof g.console === 'undefined') {
  var consoleWrite = function (stream, args) {
    var line = args.map(function (a) {
      if (typeof a === 'string') return a;
      try { return JSON.stringify(a); } catch (_) { return String(a); }
    }).join(' ') + '\n';
    try {
      if (stream === 2) { __kyvelix_node_stderr_write(line); } else { __kyvelix_node_stdout_write(line); }
    } catch (_) {}
  };
  g.console = {
    log: function () { consoleWrite(1, Array.prototype.slice.call(arguments)); },
    info: function () { consoleWrite(1, Array.prototype.slice.call(arguments)); },
    debug: function () { consoleWrite(1, Array.prototype.slice.call(arguments)); },
    warn: function () { consoleWrite(2, Array.prototype.slice.call(arguments)); },
    error: function () { consoleWrite(2, Array.prototype.slice.call(arguments)); },
    trace: function () { consoleWrite(2, Array.prototype.slice.call(arguments)); },
    dir: function (obj) { consoleWrite(1, [String(obj)]); },
    assert: function (cond) { if (!cond) consoleWrite(2, ['Assertion failed:'].concat(Array.prototype.slice.call(arguments, 1))); },
    count: function () {}, countReset: function () {},
    time: function () {}, timeEnd: function () {}, timeLog: function () {},
    group: function () {}, groupCollapsed: function () {}, groupEnd: function () {},
    table: function (o) { consoleWrite(1, [String(o)]); },
    clear: function () {},
  };
}

// ================= Buffer =================
function makeBuffer(u8) { Object.setPrototypeOf(u8, Buffer.prototype); return u8; }
function Buffer(arg, encodingOrOffset, length) {
  if (typeof arg === 'number') {
    var b = new Uint8Array(arg);
    if (typeof encodingOrOffset === 'string') { b.fill(0); }
    return makeBuffer(b);
  }
  if (typeof arg === 'string') return Buffer.from(arg, encodingOrOffset);
  if (arg instanceof ArrayBuffer || (typeof SharedArrayBuffer !== 'undefined' && arg instanceof SharedArrayBuffer)) {
    var off = encodingOrOffset || 0;
    var len = length === undefined ? arg.byteLength - off : length;
    return makeBuffer(new Uint8Array(arg, off, len));
  }
  if (ArrayBuffer.isView(arg)) return makeBuffer(new Uint8Array(arg.buffer.slice(arg.byteOffset, arg.byteOffset + arg.byteLength)));
  if (Array.isArray(arg)) return makeBuffer(Uint8Array.from(arg));
  return makeBuffer(new Uint8Array(0));
}
Buffer.prototype = Object.create(Uint8Array.prototype);
Buffer.prototype.constructor = Buffer;
Buffer[Symbol.species] = Uint8Array;
Buffer.poolSize = 8192;
Buffer.INSPECT_MAX_BYTES = 50;
Buffer.kMaxLength = 2147483647;
Buffer.from = function (value, encodingOrOffset, length) {
  if (typeof value === 'string') return makeBuffer(encodeBytes(value, encodingOrOffset || 'utf8'));
  if (value instanceof ArrayBuffer || (typeof SharedArrayBuffer !== 'undefined' && value instanceof SharedArrayBuffer)) {
    var off = encodingOrOffset || 0;
    var len = length === undefined ? value.byteLength - off : length;
    return makeBuffer(new Uint8Array(value, off, len));
  }
  if (ArrayBuffer.isView(value)) return makeBuffer(new Uint8Array(value.buffer.slice(value.byteOffset, value.byteOffset + value.byteLength)));
  if (Array.isArray(value)) return makeBuffer(Uint8Array.from(value));
  if (value == null) throw new TypeError('The first argument must be of type string, Buffer, ArrayBuffer, Array, or Array-like Object');
  return makeBuffer(Uint8Array.from(value));
};
Buffer.alloc = function (size, fill, encoding) {
  var b = makeBuffer(new Uint8Array(size));
  if (fill !== undefined) b.fill(fill, 0, size, encoding);
  return b;
};
Buffer.allocUnsafe = function (size) { return makeBuffer(new Uint8Array(size)); };
Buffer.allocUnsafeSlow = function (size) { return makeBuffer(new Uint8Array(size)); };
Buffer.isBuffer = function (b) { return b instanceof Buffer; };
Buffer.isEncoding = function (enc) {
  return /^(utf8|utf-8|utf16le|ucs2|ucs-2|utf16le|base64|base64url|hex|latin1|binary|ascii)$/i.test(String(enc));
};
Buffer.byteLength = function (string, encoding) {
  if (typeof string !== 'string') return string.length !== undefined ? string.length : string.byteLength;
  return encodeBytes(string, encoding || 'utf8').length;
};
Buffer.concat = function (list, totalLength) {
  if (!Array.isArray(list)) throw new TypeError('list must be an Array');
  var total = totalLength;
  if (total === undefined) { total = 0; for (var i = 0; i < list.length; i++) total += list[i].length; }
  var out = makeBuffer(new Uint8Array(total));
  var offset = 0;
  for (var j = 0; j < list.length; j++) {
    var buf = list[j];
    out.set(buf.subarray(0, Math.min(buf.length, total - offset)), offset);
    offset += buf.length;
    if (offset >= total) break;
  }
  return out;
};
Buffer.compare = function (a, b) {
  var len = Math.min(a.length, b.length);
  for (var i = 0; i < len; i++) { if (a[i] !== b[i]) return a[i] < b[i] ? -1 : 1; }
  return a.length === b.length ? 0 : (a.length < b.length ? -1 : 1);
};
Buffer.prototype.toString = function (encoding, start, end) {
  var s = start === undefined ? 0 : start, e = end === undefined ? this.length : end;
  return decodeBytes(this.subarray(s, e), encoding || 'utf8');
};
Buffer.prototype.toJSON = function () { return { type: 'Buffer', data: Array.prototype.slice.call(this) }; };
Buffer.prototype.equals = function (other) {
  if (!other || this.length !== other.length) return false;
  for (var i = 0; i < this.length; i++) if (this[i] !== other[i]) return false;
  return true;
};
Buffer.prototype.compare = function (target, targetStart, targetEnd, sourceStart, sourceEnd) {
  var a = this.subarray(sourceStart || 0, sourceEnd === undefined ? this.length : sourceEnd);
  var b = target.subarray(targetStart || 0, targetEnd === undefined ? target.length : targetEnd);
  return Buffer.compare(a, b);
};
Buffer.prototype.copy = function (target, targetStart, sourceStart, sourceEnd) {
  targetStart = targetStart || 0; sourceStart = sourceStart || 0; sourceEnd = sourceEnd === undefined ? this.length : sourceEnd;
  var n = Math.min(sourceEnd - sourceStart, target.length - targetStart);
  for (var i = 0; i < n; i++) target[targetStart + i] = this[sourceStart + i];
  return n;
};
Buffer.prototype.write = function (string, offset, length, encoding) {
  if (typeof offset === 'string') { encoding = offset; offset = 0; length = undefined; }
  else if (typeof length === 'string') { encoding = length; length = undefined; }
  offset = offset || 0;
  var bytes = encodeBytes(String(string), encoding || 'utf8');
  var n = Math.min(bytes.length, this.length - offset);
  if (length !== undefined) n = Math.min(n, length);
  this.set(bytes.subarray(0, n), offset);
  return n;
};
Buffer.prototype.fill = function (value, start, end, encoding) {
  start = start || 0; end = end === undefined ? this.length : end;
  if (typeof value === 'string') {
    var bytes = encodeBytes(value, encoding || 'utf8');
    if (bytes.length === 0) return this;
    for (var i = start; i < end; i++) this[i] = bytes[(i - start) % bytes.length];
    return this;
  }
  if (typeof value === 'number') { Uint8Array.prototype.fill.call(this, value & 0xFF, start, end); return this; }
  if (value && value.length !== undefined) {
    var b = value;
    for (var j = start; j < end; j++) this[j] = b[(j - start) % b.length];
    return this;
  }
  return this;
};
Buffer.prototype.indexOf = function (value, byteOffset, encoding) {
  var needle = typeof value === 'string' ? encodeBytes(value, encoding || 'utf8') : (typeof value === 'number' ? Uint8Array.from([value & 0xFF]) : value);
  if (!needle || needle.length === 0) return -1;
  var start = byteOffset || 0;
  outer: for (var i = start; i + needle.length <= this.length; i++) {
    for (var j = 0; j < needle.length; j++) if (this[i + j] !== needle[j]) continue outer;
    return i;
  }
  return -1;
};
Buffer.prototype.includes = function (value, byteOffset, encoding) { return this.indexOf(value, byteOffset, encoding) !== -1; };
Buffer.prototype.slice = function (start, end) { return makeBuffer(Uint8Array.prototype.subarray.call(this, start, end)); };
Buffer.prototype.subarray = function (start, end) { return makeBuffer(Uint8Array.prototype.subarray.call(this, start, end)); };
Buffer.prototype.readUIntLE = function (offset, byteLength) { var v = 0; for (var i = byteLength - 1; i >= 0; i--) v = v * 256 + this[offset + i]; return v; };
Buffer.prototype.readUIntBE = function (offset, byteLength) { var v = 0; for (var i = 0; i < byteLength; i++) v = v * 256 + this[offset + i]; return v; };
Buffer.prototype.readIntLE = function (offset, byteLength) { var v = this.readUIntLE(offset, byteLength); var max = Math.pow(2, byteLength * 8 - 1); return v >= max ? v - 2 * max : v; };
Buffer.prototype.readIntBE = function (offset, byteLength) { var v = this.readUIntBE(offset, byteLength); var max = Math.pow(2, byteLength * 8 - 1); return v >= max ? v - 2 * max : v; };
Buffer.prototype.writeUIntLE = function (value, offset, byteLength) { var v = Number(value); for (var i = 0; i < byteLength; i++) { this[offset + i] = v & 0xFF; v = Math.floor(v / 256); } return offset + byteLength; };
Buffer.prototype.writeUIntBE = function (value, offset, byteLength) { var v = Number(value); for (var i = byteLength - 1; i >= 0; i--) { this[offset + i] = v & 0xFF; v = Math.floor(v / 256); } return offset + byteLength; };
Buffer.prototype.writeIntLE = Buffer.prototype.writeUIntLE;
Buffer.prototype.writeIntBE = Buffer.prototype.writeUIntBE;
Buffer.prototype.readUInt8 = function (o) { return this[o]; };
Buffer.prototype.readInt8 = function (o) { var v = this[o]; return v & 0x80 ? v - 256 : v; };
Buffer.prototype.readUInt16LE = function (o) { return this[o] | (this[o + 1] << 8); };
Buffer.prototype.readUInt16BE = function (o) { return (this[o] << 8) | this[o + 1]; };
Buffer.prototype.readInt16LE = function (o) { var v = this.readUInt16LE(o); return v & 0x8000 ? v - 65536 : v; };
Buffer.prototype.readInt16BE = function (o) { var v = this.readUInt16BE(o); return v & 0x8000 ? v - 65536 : v; };
Buffer.prototype.readUInt32LE = function (o) { return (this[o] | (this[o + 1] << 8) | (this[o + 2] << 16) | (this[o + 3] << 24)) >>> 0; };
Buffer.prototype.readUInt32BE = function (o) { return ((this[o] << 24) | (this[o + 1] << 16) | (this[o + 2] << 8) | this[o + 3]) >>> 0; };
Buffer.prototype.readInt32LE = function (o) { return this.readUInt32LE(o) | 0; };
Buffer.prototype.readInt32BE = function (o) { return this.readUInt32BE(o) | 0; };
Buffer.prototype.writeUInt8 = function (v, o) { this[o] = v & 0xFF; return o + 1; };
Buffer.prototype.writeInt8 = function (v, o) { this[o] = v & 0xFF; return o + 1; };
Buffer.prototype.writeUInt16LE = function (v, o) { this[o] = v & 0xFF; this[o + 1] = (v >> 8) & 0xFF; return o + 2; };
Buffer.prototype.writeUInt16BE = function (v, o) { this[o] = (v >> 8) & 0xFF; this[o + 1] = v & 0xFF; return o + 2; };
Buffer.prototype.writeInt16LE = Buffer.prototype.writeUInt16LE;
Buffer.prototype.writeInt16BE = Buffer.prototype.writeUInt16BE;
Buffer.prototype.writeUInt32LE = function (v, o) { this[o] = v & 0xFF; this[o + 1] = (v >>> 8) & 0xFF; this[o + 2] = (v >>> 16) & 0xFF; this[o + 3] = (v >>> 24) & 0xFF; return o + 4; };
Buffer.prototype.writeUInt32BE = function (v, o) { this[o] = (v >>> 24) & 0xFF; this[o + 1] = (v >>> 16) & 0xFF; this[o + 2] = (v >>> 8) & 0xFF; this[o + 3] = v & 0xFF; return o + 4; };
Buffer.prototype.writeInt32LE = Buffer.prototype.writeUInt32LE;
Buffer.prototype.writeInt32BE = Buffer.prototype.writeUInt32BE;
Buffer.prototype.readFloatLE = function (o) { return new DataView(this.buffer, this.byteOffset + o, 4).getFloat32(0, true); };
Buffer.prototype.readFloatBE = function (o) { return new DataView(this.buffer, this.byteOffset + o, 4).getFloat32(0, false); };
Buffer.prototype.readDoubleLE = function (o) { return new DataView(this.buffer, this.byteOffset + o, 8).getFloat64(0, true); };
Buffer.prototype.readDoubleBE = function (o) { return new DataView(this.buffer, this.byteOffset + o, 8).getFloat64(0, false); };
Buffer.prototype.writeFloatLE = function (v, o) { new DataView(this.buffer, this.byteOffset + o, 4).setFloat32(0, v, true); return o + 4; };
Buffer.prototype.writeFloatBE = function (v, o) { new DataView(this.buffer, this.byteOffset + o, 4).setFloat32(0, v, false); return o + 4; };
Buffer.prototype.writeDoubleLE = function (v, o) { new DataView(this.buffer, this.byteOffset + o, 8).setFloat64(0, v, true); return o + 8; };
Buffer.prototype.writeDoubleBE = function (v, o) { new DataView(this.buffer, this.byteOffset + o, 8).setFloat64(0, v, false); return o + 8; };
g.Buffer = Buffer;
// ================= path =================
function makePath(sep, delimiter) {
  var isPosix = sep === '/';
  function isSep(c) { return c === '/' || (!isPosix && c === '\\'); }
  function normalizeArray(parts, allowAboveRoot) {
    var res = [];
    for (var i = 0; i < parts.length; i++) {
      var p = parts[i];
      if (!p || p === '.') continue;
      if (p === '..') {
        if (res.length && res[res.length - 1] !== '..') res.pop();
        else if (allowAboveRoot) res.push('..');
        continue;
      }
      res.push(p);
    }
    return res;
  }
  function normalize(p) {
    p = String(p);
    if (p.length === 0) return '.';
    var absolute = isAbsolute(p);
    var trailingSep = isSep(p.charAt(p.length - 1));
    var parts = p.split(/[\\/]+/);
    var norm = normalizeArray(parts, !absolute);
    var out = (absolute ? sep : '') + norm.join(sep);
    if (!out) out = absolute ? sep : '.';
    if (trailingSep && out.length > 1 && out.charAt(out.length - 1) !== sep) out += sep;
    return out;
  }
  function isAbsolute(p) {
    p = String(p);
    if (isPosix) return p.charAt(0) === '/';
    return /^([a-zA-Z]:[\\/]|\\\\)/.test(p);
  }
  function join() {
    var parts = [];
    for (var i = 0; i < arguments.length; i++) {
      var arg = arguments[i];
      if (typeof arg !== 'string') throw new TypeError('Path must be a string. Received ' + typeof arg);
      if (arg) parts.push(arg);
    }
    if (parts.length === 0) return '.';
    return normalize(parts.join(sep));
  }
  function resolve() {
    var resolved = '';
    var absolute = false;
    for (var i = arguments.length - 1; i >= -1; i--) {
      var p = i >= 0 ? String(arguments[i]) : process.cwd();
      if (typeof p !== 'string') throw new TypeError('Path must be a string');
      if (!p) continue;
      resolved = p + (resolved ? sep + resolved : '');
      if (isAbsolute(p)) { absolute = true; break; }
    }
    var parts = resolved.split(/[\\/]+/);
    var norm = normalizeArray(parts, !absolute);
    var out = (absolute ? sep : '') + norm.join(sep);
    return out || (absolute ? sep : '.');
  }
  function dirname(p) {
    p = String(p);
    if (p.length === 0) return '.';
    var end = p.length;
    while (end > 0 && isSep(p.charAt(end - 1))) end--;
    var idx = -1;
    for (var i = end - 1; i >= 0; i--) { if (isSep(p.charAt(i))) { idx = i; break; } }
    if (idx === -1) return isAbsolute(p) ? sep : '.';
    if (idx === 0) return sep;
    var head = p.slice(0, idx);
    while (head.length > 1 && isSep(head.charAt(head.length - 1))) head = head.slice(0, -1);
    return head;
  }
  function basename(p, ext) {
    p = String(p);
    var end = p.length;
    while (end > 0 && isSep(p.charAt(end - 1))) end--;
    var start = end;
    while (start > 0 && !isSep(p.charAt(start - 1))) start--;
    var base = p.slice(start, end);
    if (ext && base.length >= ext.length && base.slice(base.length - ext.length) === ext) base = base.slice(0, base.length - ext.length);
    return base;
  }
  function extname(p) {
    p = String(p);
    var base = basename(p);
    if (base === '.' || base === '..') return '';
    var idx = base.lastIndexOf('.');
    if (idx <= 0) return '';
    return base.slice(idx);
  }
  function relative(from, to) {
    var fromR = resolve(from), toR = resolve(to);
    if (fromR === toR) return '';
    var fromParts = fromR.split(sep).filter(Boolean);
    var toParts = toR.split(sep).filter(Boolean);
    var common = 0;
    while (common < fromParts.length && common < toParts.length && fromParts[common] === toParts[common]) common++;
    var out = [];
    for (var i = common; i < fromParts.length; i++) out.push('..');
    for (var j = common; j < toParts.length; j++) out.push(toParts[j]);
    return out.join(sep);
  }
  function parse(p) {
    p = String(p);
    var root = '';
    var rest = p;
    if (isAbsolute(p)) { root = isPosix ? sep : (p.match(/^[a-zA-Z]:[\\/]/) || [sep])[0]; rest = p.slice(root.length); }
    var dir = dirname(p);
    var base = basename(p);
    var ext = extname(base);
    var name = ext ? base.slice(0, base.length - ext.length) : base;
    return { root: root, dir: dir, base: base, ext: ext, name: name };
  }
  function format(obj) {
    if (!obj || typeof obj !== 'object') throw new TypeError('Parameter "pathObject" must be an object');
    var dir = obj.dir || obj.root || '';
    var base = obj.base || ((obj.name || '') + (obj.ext || ''));
    if (!dir) return base;
    if (dir === obj.root) return dir + base;
    return dir + sep + base;
  }
  var path = {
    sep: sep, delimiter: delimiter,
    normalize: normalize, join: join, resolve: resolve,
    isAbsolute: isAbsolute, relative: relative,
    dirname: dirname, basename: basename, extname: extname,
    parse: parse, format: format,
    toNamespacedPath: function (p) { return p; },
    matchesGlob: function () { return false; },
  };
  return path;
}
var path = makePath('/', ':');
path.posix = path;
path.win32 = makePath('\\', ';');
path.posix.posix = path.posix; path.posix.win32 = path.win32;
path.win32.posix = path.posix; path.win32.win32 = path.win32;
// ================= url =================
function qpEncode(s) { return encodeURIComponent(String(s)).replace(/%20/g, '+'); }
function qpDecode(s) { return decodeURIComponent(String(s).replace(/\+/g, ' ')); }
function URLSearchParams(init) {
  this._pairs = [];
  if (init == null) return;
  if (typeof init === 'string') {
    var s = init.charAt(0) === '?' ? init.slice(1) : init;
    if (!s) return;
    var parts = s.split('&');
    for (var i = 0; i < parts.length; i++) {
      if (!parts[i]) continue;
      var eq = parts[i].indexOf('=');
      if (eq < 0) this._pairs.push([qpDecode(parts[i]), '']);
      else this._pairs.push([qpDecode(parts[i].slice(0, eq)), qpDecode(parts[i].slice(eq + 1))]);
    }
  } else if (Array.isArray(init)) {
    for (var j = 0; j < init.length; j++) this._pairs.push([String(init[j][0]), String(init[j][1])]);
  } else if (typeof init === 'object') {
    if (init instanceof URLSearchParams) { this._pairs = init._pairs.slice(); return; }
    for (var k in init) if (Object.prototype.hasOwnProperty.call(init, k)) this._pairs.push([k, String(init[k])]);
  }
}
URLSearchParams.prototype.append = function (name, value) { this._pairs.push([String(name), String(value)]); };
URLSearchParams.prototype.delete = function (name) { name = String(name); this._pairs = this._pairs.filter(function (p) { return p[0] !== name; }); };
URLSearchParams.prototype.get = function (name) { name = String(name); for (var i = 0; i < this._pairs.length; i++) if (this._pairs[i][0] === name) return this._pairs[i][1]; return null; };
URLSearchParams.prototype.getAll = function (name) { name = String(name); return this._pairs.filter(function (p) { return p[0] === name; }).map(function (p) { return p[1]; }); };
URLSearchParams.prototype.has = function (name) { return this.get(name) !== null; };
URLSearchParams.prototype.set = function (name, value) {
  name = String(name); value = String(value);
  var found = false;
  this._pairs = this._pairs.filter(function (p) {
    if (p[0] === name) { if (found) return false; found = true; p[1] = value; }
    return true;
  });
  if (!found) this._pairs.push([name, value]);
};
URLSearchParams.prototype.sort = function () { this._pairs.sort(function (a, b) { return a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0; }); };
URLSearchParams.prototype.forEach = function (cb, thisArg) { var self = this; this._pairs.slice().forEach(function (p) { cb.call(thisArg, p[1], p[0], self); }); };
URLSearchParams.prototype.keys = function () { return this._pairs.map(function (p) { return p[0]; })[Symbol.iterator](); };
URLSearchParams.prototype.values = function () { return this._pairs.map(function (p) { return p[1]; })[Symbol.iterator](); };
URLSearchParams.prototype.entries = function () { return this._pairs.map(function (p) { return [p[0], p[1]]; })[Symbol.iterator](); };
URLSearchParams.prototype[Symbol.iterator] = URLSearchParams.prototype.entries;
Object.defineProperty(URLSearchParams.prototype, 'size', { get: function () { return this._pairs.length; } });
URLSearchParams.prototype.toString = function () {
  return this._pairs.map(function (p) { return qpEncode(p[0]) + '=' + qpEncode(p[1]); }).join('&');
};

function normalizeUrlPath(p) {
  var absolute = p.charAt(0) === '/';
  var parts = p.split('/');
  var out = [];
  for (var i = 0; i < parts.length; i++) {
    var seg = parts[i];
    if (seg === '' || seg === '.') continue;
    if (seg === '..') { if (out.length) out.pop(); continue; }
    out.push(seg);
  }
  var joined = out.join('/');
  if (absolute) joined = '/' + joined;
  if (p.length > 0 && p.charAt(p.length - 1) === '/' && joined.charAt(joined.length - 1) !== '/') joined += '/';
  return joined || (absolute ? '/' : '');
}
function parseUrlString(input) {
  var m = /^([a-zA-Z][a-zA-Z0-9+.-]*):(\/\/)?([^/?#]*)([^?#]*)(\?[^#]*)?(#.*)?$/.exec(input);
  if (!m) return null;
  var protocol = m[1].toLowerCase() + ':';
  var hasAuthority = !!m[2];
  var authority = m[3] || '';
  var path = m[4] || '';
  var search = m[5] || '';
  var hash = m[6] || '';
  var auth = '', hostport = authority;
  var at = authority.lastIndexOf('@');
  if (at >= 0) { auth = authority.slice(0, at); hostport = authority.slice(at + 1); }
  var username = '', password = '';
  if (auth) {
    var ci = auth.indexOf(':');
    if (ci >= 0) { username = auth.slice(0, ci); password = auth.slice(ci + 1); } else username = auth;
  }
  var hostname = hostport, port = '';
  var colon = hostport.lastIndexOf(':');
  if (colon >= 0 && /^[0-9]+$/.test(hostport.slice(colon + 1))) { hostname = hostport.slice(0, colon); port = hostport.slice(colon + 1); }
  hostname = hostname.toLowerCase();
  if (!path && (hasAuthority || protocol === 'file:')) path = '/';
  path = normalizeUrlPath(path);
  return { protocol: protocol, hasAuthority: hasAuthority, username: username, password: password,
           hostname: hostname, port: port, pathname: path, search: search, hash: hash };
}
function serializeUrl(u) {
  var out = u.protocol;
  var auth = u.username ? u.username + (u.password ? ':' + u.password : '') + '@' : '';
  var host = u.hostname + (u.port ? ':' + u.port : '');
  if (u.hasAuthority || host || u.protocol === 'file:') out += '//' + auth + host;
  out += u.pathname || (u.hasAuthority || host ? '/' : '');
  out += u.search || '';
  out += u.hash || '';
  return out;
}
function URL(input, base) {
  var inputStr = String(input).trim();
  if (base !== undefined) {
    var baseStr = String(base);
    if (!/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(inputStr)) {
      var b = parseUrlString(baseStr);
      if (!b) throw new TypeError('Invalid base URL: ' + base);
      if (inputStr.charAt(0) === '#') {
        inputStr = serializeUrl({ protocol: b.protocol, hasAuthority: b.hasAuthority, username: b.username, password: b.password, hostname: b.hostname, port: b.port, pathname: b.pathname, search: b.search, hash: inputStr });
      } else if (inputStr.charAt(0) === '?') {
        inputStr = serializeUrl({ protocol: b.protocol, hasAuthority: b.hasAuthority, username: b.username, password: b.password, hostname: b.hostname, port: b.port, pathname: b.pathname, search: inputStr, hash: '' });
      } else if (inputStr.slice(0, 2) === '//') {
        inputStr = b.protocol + inputStr;
      } else if (inputStr.charAt(0) === '/') {
        inputStr = b.protocol + '//' + (b.username ? b.username + (b.password ? ':' + b.password : '') + '@' : '') + b.hostname + (b.port ? ':' + b.port : '') + inputStr;
      } else {
        var dir = b.pathname.slice(0, b.pathname.lastIndexOf('/') + 1);
        inputStr = b.protocol + '//' + (b.username ? b.username + (b.password ? ':' + b.password : '') + '@' : '') + b.hostname + (b.port ? ':' + b.port : '') + normalizeUrlPath(dir + inputStr);
      }
    }
  }
  var p = parseUrlString(inputStr);
  if (!p) throw new TypeError('Invalid URL: ' + input);
  this._protocol = p.protocol; this._hasAuthority = p.hasAuthority;
  this._username = p.username; this._password = p.password;
  this._hostname = p.hostname; this._port = p.port;
  this._pathname = p.pathname; this._search = p.search; this._hash = p.hash;
  this._searchParams = null;
}
Object.defineProperty(URL.prototype, 'protocol', { get: function () { return this._protocol; }, set: function (v) { this._protocol = String(v).toLowerCase().replace(/:*$/, ':'); } });
Object.defineProperty(URL.prototype, 'username', { get: function () { return this._username; }, set: function (v) { this._username = String(v); } });
Object.defineProperty(URL.prototype, 'password', { get: function () { return this._password; }, set: function (v) { this._password = String(v); } });
Object.defineProperty(URL.prototype, 'hostname', { get: function () { return this._hostname; }, set: function (v) { this._hostname = String(v).toLowerCase(); } });
Object.defineProperty(URL.prototype, 'port', { get: function () { return this._port; }, set: function (v) { this._port = String(v || ''); } });
Object.defineProperty(URL.prototype, 'host', { get: function () { return this._hostname + (this._port ? ':' + this._port : ''); }, set: function (v) { var s = String(v); var i = s.lastIndexOf(':'); if (i >= 0 && /^[0-9]+$/.test(s.slice(i + 1))) { this._hostname = s.slice(0, i).toLowerCase(); this._port = s.slice(i + 1); } else { this._hostname = s.toLowerCase(); this._port = ''; } } });
Object.defineProperty(URL.prototype, 'pathname', { get: function () { return this._pathname; }, set: function (v) { this._pathname = normalizeUrlPath(String(v)); } });
Object.defineProperty(URL.prototype, 'search', { get: function () { return this._search; }, set: function (v) { var s = String(v); this._search = s ? (s.charAt(0) === '?' ? s : '?' + s) : ''; this._searchParams = null; } });
Object.defineProperty(URL.prototype, 'hash', { get: function () { return this._hash; }, set: function (v) { var s = String(v); this._hash = s ? (s.charAt(0) === '#' ? s : '#' + s) : ''; } });
Object.defineProperty(URL.prototype, 'origin', { get: function () {
  if (this._protocol === 'http:' || this._protocol === 'https:' || this._protocol === 'ws:' || this._protocol === 'wss:' || this._protocol === 'ftp:') return this._protocol + '//' + this.host;
  if (this._protocol === 'file:') return 'file://';
  return 'null';
} });
Object.defineProperty(URL.prototype, 'searchParams', { get: function () { if (!this._searchParams) this._searchParams = new URLSearchParams(this._search); return this._searchParams; } });
Object.defineProperty(URL.prototype, 'href', { get: function () { return serializeUrl(this); }, set: function (v) { var u = new URL(v); this._protocol = u._protocol; this._hasAuthority = u._hasAuthority; this._username = u._username; this._password = u._password; this._hostname = u._hostname; this._port = u._port; this._pathname = u._pathname; this._search = u._search; this._hash = u._hash; this._searchParams = null; } });
URL.prototype.toString = function () { return this.href; };
URL.prototype.toJSON = function () { return this.href; };
URL.canParse = function (input, base) { try { new URL(input, base); return true; } catch (_) { return false; } };

function urlParse(urlString, parseQueryString, slashesDenoteHost) {
  var rest = String(urlString);
  var hash = null, query = null, protocol = null, slashes = null, auth = null, host = null, hostname = null, port = null;
  var hashIdx = rest.indexOf('#');
  if (hashIdx >= 0) { hash = rest.slice(hashIdx); rest = rest.slice(0, hashIdx); }
  var qIdx = rest.indexOf('?');
  if (qIdx >= 0) { query = rest.slice(qIdx + 1); rest = rest.slice(0, qIdx); }
  var pm = /^([a-zA-Z][a-zA-Z0-9+.-]*:)/.exec(rest);
  if (pm) { protocol = pm[1].toLowerCase(); rest = rest.slice(protocol.length); }
  if (rest.slice(0, 2) === '//' || (slashesDenoteHost && rest.charAt(0) === '/')) {
    slashes = true;
    rest = rest.slice(2);
    var slashIdx = rest.search(/[/?#]/);
    var authority = slashIdx === -1 ? rest : rest.slice(0, slashIdx);
    rest = slashIdx === -1 ? '' : rest.slice(slashIdx);
    var at = authority.lastIndexOf('@');
    if (at >= 0) { auth = authority.slice(0, at); authority = authority.slice(at + 1); }
    var colon = authority.lastIndexOf(':');
    if (colon >= 0 && /^[0-9]+$/.test(authority.slice(colon + 1))) { hostname = authority.slice(0, colon).toLowerCase(); port = authority.slice(colon + 1); }
    else hostname = authority.toLowerCase();
    host = port ? hostname + ':' + port : hostname;
  }
  var pathname = rest || (slashes ? '/' : '');
  var path = pathname + (query !== null ? '?' + query : '');
  return {
    protocol: protocol, slashes: slashes, auth: auth, host: host, hostname: hostname, port: port,
    pathname: pathname, path: path,
    search: query !== null ? '?' + query : null,
    query: parseQueryString ? (query ? querystring.parse(query) : {}) : query,
    hash: hash, href: String(urlString),
  };
}
function urlFormat(obj) {
  if (!obj || typeof obj !== 'object') throw new TypeError('Parameter "urlObject" must be an object, not ' + typeof obj);
  var protocol = obj.protocol ? (String(obj.protocol).slice(-1) === ':' ? String(obj.protocol) : String(obj.protocol) + ':') : '';
  var slashes = obj.slashes || (!protocol && (obj.host || obj.hostname)) ? '//' : (protocol && (obj.host || obj.hostname || obj.slashes) ? '//' : '');
  var auth = obj.auth ? obj.auth + '@' : '';
  var host = obj.host || (obj.hostname ? (obj.hostname + (obj.port ? ':' + obj.port : '')) : '');
  var pathname = obj.pathname || '';
  var search = obj.search || (obj.query ? (typeof obj.query === 'string' ? '?' + obj.query : '?' + querystring.stringify(obj.query)) : '');
  if (search && search.charAt(0) !== '?') search = '?' + search;
  var hash = obj.hash ? (String(obj.hash).charAt(0) === '#' ? String(obj.hash) : '#' + obj.hash) : '';
  return protocol + slashes + auth + host + pathname + search + hash;
}
function urlResolve(from, to) {
  try { return new URL(String(to), String(from)).href; } catch (_) { return String(to); }
}
function urlResolveObject(from, to) { return urlParse(urlResolve(from, to)); }
function fileURLToPath(url) {
  var u = typeof url === 'string' ? new URL(url) : url;
  if (!u || u.protocol !== 'file:') throw new TypeError('The URL must be of scheme file');
  var pathname = u.pathname;
  try { pathname = decodeURIComponent(pathname); } catch (_) {}
  if (/^\/[a-zA-Z]:/.test(pathname)) pathname = pathname.slice(1);
  return pathname;
}
function pathToFileURL(p) {
  var resolved = path.resolve(String(p));
  var encoded = resolved.split('/').map(function (seg) { return encodeURIComponent(seg); }).join('/');
  if (encoded.charAt(0) !== '/') encoded = '/' + encoded;
  return new URL('file://' + encoded);
}
var url = {
  URL: URL, URLSearchParams: URLSearchParams,
  parse: urlParse, format: urlFormat, resolve: urlResolve, resolveObject: urlResolveObject,
  fileURLToPath: fileURLToPath, pathToFileURL: pathToFileURL,
  domainToASCII: function (d) { return String(d); }, domainToUnicode: function (d) { return String(d); },
  Url: function Url() {},
};
// ================= events =================
function EventEmitter() { this._events = Object.create(null); this._maxListeners = 10; }
EventEmitter.defaultMaxListeners = 10;
EventEmitter.prototype.setMaxListeners = function (n) { this._maxListeners = n; return this; };
EventEmitter.prototype.getMaxListeners = function () { return this._maxListeners; };
EventEmitter.prototype.on = EventEmitter.prototype.addListener = function (event, listener) {
  if (typeof listener !== 'function') throw new TypeError('listener must be a function');
  (this._events[event] = this._events[event] || []).push(listener);
  return this;
};
EventEmitter.prototype.prependListener = function (event, listener) {
  if (typeof listener !== 'function') throw new TypeError('listener must be a function');
  (this._events[event] = this._events[event] || []).unshift(listener);
  return this;
};
EventEmitter.prototype.once = function (event, listener) {
  var self = this;
  var wrapper = function () { self.removeListener(event, wrapper); return listener.apply(this, arguments); };
  wrapper.listener = listener;
  return this.on(event, wrapper);
};
EventEmitter.prototype.prependOnceListener = function (event, listener) {
  var self = this;
  var wrapper = function () { self.removeListener(event, wrapper); return listener.apply(this, arguments); };
  wrapper.listener = listener;
  return this.prependListener(event, wrapper);
};
EventEmitter.prototype.removeListener = EventEmitter.prototype.off = function (event, listener) {
  var list = this._events[event];
  if (!list) return this;
  for (var i = list.length - 1; i >= 0; i--) {
    if (list[i] === listener || list[i].listener === listener) list.splice(i, 1);
  }
  if (list.length === 0) delete this._events[event];
  return this;
};
EventEmitter.prototype.removeAllListeners = function (event) {
  if (event === undefined) this._events = Object.create(null); else delete this._events[event];
  return this;
};
EventEmitter.prototype.listeners = function (event) {
  return (this._events[event] || []).map(function (l) { return l.listener || l; });
};
EventEmitter.prototype.rawListeners = function (event) { return (this._events[event] || []).slice(); };
EventEmitter.prototype.listenerCount = function (event) { return (this._events[event] || []).length; };
EventEmitter.prototype.eventNames = function () { return Object.keys(this._events); };
EventEmitter.prototype.emit = function (event) {
  var list = this._events[event];
  var args = Array.prototype.slice.call(arguments, 1);
  if (!list || list.length === 0) {
    if (event === 'error') {
      var err = args[0];
      if (err instanceof Error) throw err;
      var e = new Error('Unhandled error.' + (args.length ? ' ' + args.join(' ') : ''));
      e.context = args[0];
      throw e;
    }
    return false;
  }
  var snapshot = list.slice();
  for (var i = 0; i < snapshot.length; i++) snapshot[i].apply(this, args);
  return true;
};
EventEmitter.once = function (emitter, name) {
  return new Promise(function (resolve, reject) {
    function onEvent() { emitter.removeListener('error', onError); resolve(Array.prototype.slice.call(arguments)); }
    function onError(err) { emitter.removeListener(name, onEvent); reject(err); }
    emitter.once(name, onEvent);
    if (name !== 'error') emitter.once('error', onError);
  });
};
EventEmitter.listenerCount = function (emitter, event) { return emitter.listenerCount(event); };
EventEmitter.setMaxListeners = function (n, ...targets) { if (targets.length === 0) EventEmitter.defaultMaxListeners = n; else targets.forEach(function (t) { t.setMaxListeners(n); }); };

// ================= util =================
function inspectValue(value, depth, seen) {
  if (value === null) return 'null';
  if (value === undefined) return 'undefined';
  var t = typeof value;
  if (t === 'string') return "'" + value.replace(/\\/g, '\\\\').replace(/'/g, "\\'").replace(/\n/g, '\\n').replace(/\r/g, '\\r').replace(/\t/g, '\\t') + "'";
  if (t === 'number' || t === 'boolean' || t === 'bigint') return String(value);
  if (t === 'symbol') return String(value);
  if (t === 'function') return '[Function: ' + (value.name || 'anonymous') + ']';
  if (value instanceof Date) return isNaN(value.getTime()) ? 'Invalid Date' : value.toISOString();
  if (value instanceof RegExp) return String(value);
  if (value instanceof Error) return value.stack || (value.name + ': ' + value.message);
  if (typeof Buffer !== 'undefined' && Buffer.isBuffer(value)) {
    var head = value.subarray(0, 50).toString('hex').replace(/(.{2})/g, '$1 ').trim();
    return '<Buffer ' + head + (value.length > 50 ? ' ... ' + (value.length - 50) + ' more bytes' : '') + '>';
  }
  if (seen.indexOf(value) >= 0) return '[Circular]';
  if (depth <= 0) return Array.isArray(value) ? '[Array]' : '[Object]';
  seen.push(value);
  var out;
  if (Array.isArray(value)) {
    out = '[ ' + value.map(function (v) { return inspectValue(v, depth - 1, seen); }).join(', ') + ' ]';
  } else {
    var keys = Object.keys(value);
    var ctor = value.constructor && value.constructor.name && value.constructor.name !== 'Object' ? value.constructor.name + ' ' : '';
    out = ctor + '{ ' + keys.map(function (k) { return k + ': ' + inspectValue(value[k], depth - 1, seen); }).join(', ') + ' }';
  }
  seen.pop();
  return out;
}
function inspect(obj, options) {
  var depth = 2;
  if (typeof options === 'number') depth = options;
  else if (options && typeof options.depth === 'number') depth = options.depth;
  return inspectValue(obj, depth, []);
}
function format(fmt) {
  var args = Array.prototype.slice.call(arguments, 1);
  if (typeof fmt !== 'string') {
    var parts = [inspect(fmt)];
    for (var i = 0; i < args.length; i++) parts.push(inspect(args[i]));
    return parts.join(' ');
  }
  var out = '', argIdx = 0;
  for (var i = 0; i < fmt.length; i++) {
    var ch = fmt.charAt(i);
    if (ch !== '%') { out += ch; continue; }
    var spec = fmt.charAt(++i);
    if (spec === '%') { out += '%'; continue; }
    if (argIdx >= args.length) { out += '%' + spec; continue; }
    var a = args[argIdx++];
    switch (spec) {
      case 's': out += String(a); break;
      case 'd': out += String(Number(a)); break;
      case 'i': out += String(parseInt(a, 10)); break;
      case 'f': out += String(parseFloat(a)); break;
      case 'j': try { out += JSON.stringify(a); } catch (_) { out += '[Circular]'; } break;
      case 'o': case 'O': out += inspect(a); break;
      case 'c': break; // CSS directive, ignored
      default: out += '%' + spec; argIdx--; break;
    }
  }
  for (; argIdx < args.length; argIdx++) out += (out ? ' ' : '') + (typeof args[argIdx] === 'string' ? args[argIdx] : inspect(args[argIdx]));
  return out;
}
function formatWithOptions(options) {
  var args = Array.prototype.slice.call(arguments, 1);
  return format.apply(null, args);
}
function promisify(fn) {
  if (typeof fn !== 'function') throw new TypeError('The "original" argument must be of type function');
  if (fn.__promisified__) return fn.__promisified__;
  var p = function () {
    var self = this;
    var args = Array.prototype.slice.call(arguments);
    return new Promise(function (resolve, reject) {
      args.push(function (err, val) {
        if (err) reject(err); else resolve(val);
      });
      fn.apply(self, args);
    });
  };
  p.__promisified__ = p;
  return p;
}
function callbackify(fn) {
  if (typeof fn !== 'function') throw new TypeError('The "original" argument must be of type function');
  return function () {
    var args = Array.prototype.slice.call(arguments);
    var cb = args.pop();
    if (typeof cb !== 'function') throw new TypeError('The last argument must be of type function');
    Promise.resolve().then(function () { return fn.apply(this, args); }.bind(this)).then(
      function (v) { cb(null, v); },
      function (e) { cb(e); }
    );
  };
}
function inherits(ctor, superCtor) {
  if (ctor == null || superCtor == null) throw new TypeError('The "ctor" and "superCtor" arguments must be functions');
  Object.setPrototypeOf(ctor.prototype, superCtor.prototype);
  Object.defineProperty(ctor, 'super_', { value: superCtor, writable: true, configurable: true });
}
function deprecate(fn, msg) {
  var warned = false;
  return function () {
    if (!warned) { warned = true; process.emitWarning(msg, 'DeprecationWarning'); }
    return fn.apply(this, arguments);
  };
}
function debuglog(section) {
  var enabled = String(process.env.NODE_DEBUG || '').split(',').map(function (s) { return s.trim().toLowerCase(); }).indexOf(String(section).toLowerCase()) >= 0;
  return enabled ? function () { console.error('%s %s', section, format.apply(null, arguments)); } : function () {};
}
function deepEqual(a, b, strict, seen) {
  if (strict ? Object.is(a, b) : a == b) return true;
  if (typeof a !== 'object' || typeof b !== 'object' || a === null || b === null) return strict ? Object.is(a, b) : a == b;
  seen = seen || [];
  for (var i = 0; i < seen.length; i++) if (seen[i][0] === a && seen[i][1] === b) return true;
  seen.push([a, b]);
  if (a instanceof Date || b instanceof Date) return a instanceof Date && b instanceof Date && a.getTime() === b.getTime();
  if (a instanceof RegExp || b instanceof RegExp) return a instanceof RegExp && b instanceof RegExp && String(a) === String(b);
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  if (typeof Buffer !== 'undefined' && Buffer.isBuffer(a) !== Buffer.isBuffer(b)) return false;
  if (typeof Buffer !== 'undefined' && Buffer.isBuffer(a) && Buffer.isBuffer(b)) return a.equals(b);
  var ka = Object.keys(a), kb = Object.keys(b);
  if (ka.length !== kb.length) return false;
  for (var j = 0; j < ka.length; j++) {
    var k = ka[j];
    if (!Object.prototype.hasOwnProperty.call(b, k)) return false;
    if (!deepEqual(a[k], b[k], strict, seen)) return false;
  }
  return true;
}
var utilTypes = {
  isAnyArrayBuffer: function (v) { return v instanceof ArrayBuffer || (typeof SharedArrayBuffer !== 'undefined' && v instanceof SharedArrayBuffer); },
  isArrayBufferView: function (v) { return ArrayBuffer.isView(v); },
  isArgumentsObject: function (v) { return Object.prototype.toString.call(v) === '[object Arguments]'; },
  isArrayBuffer: function (v) { return v instanceof ArrayBuffer; },
  isAsyncFunction: function (v) { return v && v.constructor && v.constructor.name === 'AsyncFunction'; },
  isBigInt64Array: function (v) { return v instanceof BigInt64Array; },
  isBigUint64Array: function (v) { return v instanceof BigUint64Array; },
  isBooleanObject: function (v) { return v instanceof Boolean; },
  isBoxedPrimitive: function (v) { return v instanceof Boolean || v instanceof Number || v instanceof String || v instanceof Symbol || v instanceof BigInt; },
  isDataView: function (v) { return v instanceof DataView; },
  isDate: function (v) { return v instanceof Date; },
  isExternal: function () { return false; },
  isFloat32Array: function (v) { return v instanceof Float32Array; },
  isFloat64Array: function (v) { return v instanceof Float64Array; },
  isGeneratorFunction: function (v) { return v && v.constructor && v.constructor.name === 'GeneratorFunction'; },
  isGeneratorObject: function (v) { return v && typeof v.next === 'function' && typeof v.throw === 'function'; },
  isInt8Array: function (v) { return v instanceof Int8Array; },
  isInt16Array: function (v) { return v instanceof Int16Array; },
  isInt32Array: function (v) { return v instanceof Int32Array; },
  isMap: function (v) { return v instanceof Map; },
  isMapIterator: function (v) { return v && typeof v.next === 'function' && v[Symbol.toStringTag] === 'Map Iterator'; },
  isModuleNamespaceObject: function (v) { return v && v[Symbol.toStringTag] === 'Module'; },
  isNativeError: function (v) { return v instanceof Error; },
  isNumberObject: function (v) { return v instanceof Number; },
  isPromise: function (v) { return v instanceof Promise; },
  isProxy: function (v) { return false; },
  isRegExp: function (v) { return v instanceof RegExp; },
  isSet: function (v) { return v instanceof Set; },
  isSetIterator: function (v) { return v && typeof v.next === 'function' && v[Symbol.toStringTag] === 'Set Iterator'; },
  isSharedArrayBuffer: function (v) { return typeof SharedArrayBuffer !== 'undefined' && v instanceof SharedArrayBuffer; },
  isStringObject: function (v) { return v instanceof String; },
  isSymbolObject: function (v) { return v instanceof Symbol; },
  isTypedArray: function (v) { return ArrayBuffer.isView(v) && !(v instanceof DataView); },
  isUint8Array: function (v) { return v instanceof Uint8Array; },
  isUint8ClampedArray: function (v) { return v instanceof Uint8ClampedArray; },
  isUint16Array: function (v) { return v instanceof Uint16Array; },
  isUint32Array: function (v) { return v instanceof Uint32Array; },
  isWeakMap: function (v) { return v instanceof WeakMap; },
  isWeakSet: function (v) { return v instanceof WeakSet; },
};
var util = {
  format: format, formatWithOptions: formatWithOptions, inspect: inspect,
  promisify: promisify, callbackify: callbackify, inherits: inherits,
  deprecate: deprecate, debuglog: debuglog,
  types: utilTypes,
  isArray: Array.isArray,
  isBoolean: function (v) { return typeof v === 'boolean'; },
  isNull: function (v) { return v === null; },
  isNullOrUndefined: function (v) { return v == null; },
  isNumber: function (v) { return typeof v === 'number'; },
  isString: function (v) { return typeof v === 'string'; },
  isSymbol: function (v) { return typeof v === 'symbol'; },
  isUndefined: function (v) { return v === undefined; },
  isRegExp: function (v) { return v instanceof RegExp; },
  isObject: function (v) { return v !== null && typeof v === 'object'; },
  isFunction: function (v) { return typeof v === 'function'; },
  isPrimitive: function (v) { return v === null || typeof v !== 'object'; },
  isBuffer: function (v) { return typeof Buffer !== 'undefined' && Buffer.isBuffer(v); },
  isDate: function (v) { return v instanceof Date; },
  isError: function (v) { return v instanceof Error; },
  isDeepStrictEqual: function (a, b) { return deepEqual(a, b, true, []); },
  _extend: Object.assign,
  TextEncoder: typeof TextEncoder !== 'undefined' ? TextEncoder : undefined,
  TextDecoder: typeof TextDecoder !== 'undefined' ? TextDecoder : undefined,
  getSystemErrorName: function (errno) { return 'Unknown'; },
  stripVTControlCharacters: function (s) { return String(s).replace(/\x1B\[[0-9;]*m/g, ''); },
};
// ================= assert =================
function AssertionError(options) {
  options = options || {};
  this.name = 'AssertionError';
  this.message = options.message || 'assertion failed';
  this.actual = options.actual;
  this.expected = options.expected;
  this.operator = options.operator || '==';
  this.generatedMessage = !options.message;
  if (Error.captureStackTrace) Error.captureStackTrace(this, AssertionError);
  else this.stack = new Error(this.message).stack;
}
AssertionError.prototype = Object.create(Error.prototype);
AssertionError.prototype.constructor = AssertionError;
function assert(value, message) {
  if (!value) throw new AssertionError({ message: typeof message === 'string' ? message : 'The expression evaluated to a falsy value:\n\n  assert(' + inspect(value) + ')\n', actual: value, expected: true, operator: '==' });
}
assert.AssertionError = AssertionError;
assert.ok = assert;
assert.fail = function (actual, expected, message, operator) {
  throw new AssertionError({ message: message || 'Failed', actual: actual, expected: expected, operator: operator || 'fail' });
};
assert.equal = function (actual, expected, message) {
  if (actual != expected) throw new AssertionError({ message: message || 'Expected values to be loosely equal:\n\n' + inspect(actual) + ' != ' + inspect(expected), actual: actual, expected: expected, operator: '==' });
};
assert.notEqual = function (actual, expected, message) {
  if (actual == expected) throw new AssertionError({ message: message || 'Expected values to be loosely unequal', actual: actual, expected: expected, operator: '!=' });
};
assert.strictEqual = function (actual, expected, message) {
  if (!Object.is(actual, expected)) throw new AssertionError({ message: message || 'Expected values to be strictly equal:\n\n' + inspect(actual) + ' !== ' + inspect(expected), actual: actual, expected: expected, operator: 'strictEqual' });
};
assert.notStrictEqual = function (actual, expected, message) {
  if (Object.is(actual, expected)) throw new AssertionError({ message: message || 'Expected values to be strictly unequal', actual: actual, expected: expected, operator: 'notStrictEqual' });
};
assert.deepEqual = function (actual, expected, message) {
  if (!deepEqual(actual, expected, false, [])) throw new AssertionError({ message: message || 'Expected values to be loosely deep-equal', actual: actual, expected: expected, operator: 'deepEqual' });
};
assert.notDeepEqual = function (actual, expected, message) {
  if (deepEqual(actual, expected, false, [])) throw new AssertionError({ message: message || 'Expected values to not be loosely deep-equal', actual: actual, expected: expected, operator: 'notDeepEqual' });
};
assert.deepStrictEqual = function (actual, expected, message) {
  if (!deepEqual(actual, expected, true, [])) throw new AssertionError({ message: message || 'Expected values to be strictly deep-equal', actual: actual, expected: expected, operator: 'deepStrictEqual' });
};
assert.notDeepStrictEqual = function (actual, expected, message) {
  if (deepEqual(actual, expected, true, [])) throw new AssertionError({ message: message || 'Expected values to not be strictly deep-equal', actual: actual, expected: expected, operator: 'notDeepStrictEqual' });
};
assert.throws = function (fn, error, message) {
  if (typeof fn !== 'function') throw new TypeError('The "fn" argument must be of type function');
  try { fn(); } catch (e) {
    if (error == null) return e;
    if (typeof error === 'function' && e instanceof error) return e;
    if (error instanceof RegExp && error.test(String(e && e.message || e))) return e;
    if (typeof error === 'object' && !(error instanceof RegExp)) {
      for (var k in error) { if (String(e && e[k]) !== String(error[k])) throw new AssertionError({ message: message || 'Thrown error does not match expected properties', actual: e, expected: error, operator: 'throws' }); }
      return e;
    }
    throw new AssertionError({ message: message || 'Got unwanted exception: ' + (e && e.message), actual: e, expected: error, operator: 'throws' });
  }
  throw new AssertionError({ message: message || 'Missing expected exception', operator: 'throws' });
};
assert.doesNotThrow = function (fn, message) {
  try { fn(); } catch (e) { throw new AssertionError({ message: message || 'Got unwanted exception: ' + (e && e.message), actual: e, operator: 'doesNotThrow' }); }
};
assert.ifError = function (value) { if (value) throw value; };
assert.match = function (string, regexp, message) {
  if (!regexp.test(string)) throw new AssertionError({ message: message || ('The input did not match the regular expression ' + regexp), actual: string, expected: regexp, operator: 'match' });
};
assert.doesNotMatch = function (string, regexp, message) {
  if (regexp.test(string)) throw new AssertionError({ message: message || ('The input was expected to not match ' + regexp), actual: string, expected: regexp, operator: 'doesNotMatch' });
};
assert.rejects = function (asyncFn, error, message) {
  return Promise.resolve().then(function () { return typeof asyncFn === 'function' ? asyncFn() : asyncFn; }).then(
    function () { throw new AssertionError({ message: message || 'Missing expected rejection', operator: 'rejects' }); },
    function (e) {
      if (error == null) return e;
      if (typeof error === 'function' && e instanceof error) return e;
      if (error instanceof RegExp && error.test(String(e && e.message || e))) return e;
      throw e;
    }
  );
};
assert.doesNotReject = function (asyncFn, message) {
  return Promise.resolve().then(function () { return typeof asyncFn === 'function' ? asyncFn() : asyncFn; }).catch(function (e) {
    throw new AssertionError({ message: message || 'Got unwanted rejection: ' + (e && e.message), actual: e, operator: 'doesNotReject' });
  });
};

// ================= querystring =================
var querystring = {
  parse: function (str, sep, eq, options) {
    sep = sep || '&'; eq = eq || '=';
    var maxKeys = options && typeof options.maxKeys === 'number' ? options.maxKeys : 1000;
    var out = {};
    if (typeof str !== 'string' || str.length === 0) return out;
    var pairs = str.split(sep);
    var count = 0;
    for (var i = 0; i < pairs.length && count < maxKeys; i++) {
      var pair = pairs[i];
      if (!pair) continue;
      var idx = pair.indexOf(eq);
      var k = idx < 0 ? pair : pair.slice(0, idx);
      var v = idx < 0 ? '' : pair.slice(idx + eq.length);
      k = decodeURIComponent(k.replace(/\+/g, ' '));
      v = decodeURIComponent(v.replace(/\+/g, ' '));
      if (Object.prototype.hasOwnProperty.call(out, k)) {
        if (!Array.isArray(out[k])) out[k] = [out[k]];
        out[k].push(v);
      } else {
        out[k] = v;
      }
      count++;
    }
    return out;
  },
  stringify: function (obj, sep, eq) {
    sep = sep || '&'; eq = eq || '=';
    if (obj == null) return '';
    var parts = [];
    for (var k in obj) {
      if (!Object.prototype.hasOwnProperty.call(obj, k)) continue;
      var v = obj[k];
      var ek = encodeURIComponent(k);
      if (Array.isArray(v)) {
        for (var i = 0; i < v.length; i++) parts.push(ek + eq + encodeURIComponent(String(v[i])));
      } else if (v !== undefined) {
        parts.push(ek + eq + encodeURIComponent(String(v)));
      }
    }
    return parts.join(sep);
  },
  encode: function (obj, sep, eq) { return querystring.stringify(obj, sep, eq); },
  decode: function (str, sep, eq, options) { return querystring.parse(str, sep, eq, options); },
  escape: function (s) { return encodeURIComponent(String(s)); },
  unescape: function (s) { return decodeURIComponent(String(s).replace(/\+/g, ' ')); },
};
// ================= fs =================
function fsError(code, syscall, path, message) {
  var e = new Error((code || 'EIO') + ': ' + (message || 'operation failed') + ', ' + syscall + " '" + path + "'");
  e.code = code || 'EIO';
  e.errno = -2;
  e.syscall = syscall;
  e.path = path;
  return e;
}
function fsCheck(r, syscall, path) {
  if (!r || !r.ok) throw fsError(r && r.code, syscall, path, r && r.message);
  return r;
}
function makeStats(s) {
  var st = {
    dev: s.dev || 0, ino: s.ino || 0, mode: s.mode || 0, nlink: s.nlink || 1,
    uid: s.uid || 0, gid: s.gid || 0, rdev: s.rdev || 0, size: s.size || 0,
    blksize: s.blksize || 4096, blocks: s.blocks || 0,
    atimeMs: s.atimeMs || 0, mtimeMs: s.mtimeMs || 0, ctimeMs: s.ctimeMs || 0, birthtimeMs: s.birthtimeMs || 0,
    isFile: function () { return !!s.isFile; },
    isDirectory: function () { return !!s.isDirectory; },
    isSymbolicLink: function () { return !!s.isSymbolicLink; },
    isBlockDevice: function () { return false; },
    isCharacterDevice: function () { return false; },
    isFIFO: function () { return false; },
    isSocket: function () { return false; },
  };
  st.atime = new Date(st.atimeMs); st.mtime = new Date(st.mtimeMs);
  st.ctime = new Date(st.ctimeMs); st.birthtime = new Date(st.birthtimeMs);
  return st;
}
function makeDirent(e) {
  return {
    name: e.name,
    isFile: function () { return !!e.isFile; },
    isDirectory: function () { return !!e.isDirectory; },
    isSymbolicLink: function () { return !!e.isSymbolicLink; },
    isBlockDevice: function () { return false; },
    isCharacterDevice: function () { return false; },
    isFIFO: function () { return false; },
    isSocket: function () { return false; },
  };
}
function bufferFromHostB64(b64) { return makeBuffer(b64ToBytes(b64 || '')); }
var fs = {
  constants: {
    O_RDONLY: 0, O_WRONLY: 1, O_RDWR: 2, O_CREAT: 64, O_EXCL: 128, O_TRUNC: 512, O_APPEND: 1024,
    F_OK: 0, R_OK: 4, W_OK: 2, X_OK: 1,
    S_IFMT: 61440, S_IFREG: 32768, S_IFDIR: 16384, S_IFLNK: 40960, S_IFIFO: 4096, S_IFSOCK: 49152,
    COPYFILE_EXCL: 1, COPYFILE_FICLONE: 2, COPYFILE_FICLONE_FORCE: 4,
    UV_FS_O_FILEMAP: 0,
  },
  readFileSync: function (path, options) {
    var enc = typeof options === 'string' ? options : (options && options.encoding) || null;
    var r = fsCheck(__kyvelix_node_fs_read_file(String(path)), 'open', String(path));
    var bytes = b64ToBytes(r.b64);
    if (enc && enc !== 'buffer') return decodeBytes(bytes, enc);
    return makeBuffer(bytes);
  },
  writeFileSync: function (path, data, options) {
    var enc = typeof options === 'string' ? options : (options && options.encoding) || 'utf8';
    var flag = (options && options.flag) || 'w';
    var bytes;
    if (typeof data === 'string') bytes = encodeBytes(data, enc);
    else if (data instanceof Uint8Array) bytes = data;
    else if (data instanceof ArrayBuffer) bytes = new Uint8Array(data);
    else if (ArrayBuffer.isView(data)) bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    else bytes = encodeBytes(String(data), enc);
    fsCheck(__kyvelix_node_fs_write_file(String(path), bytesToB64(bytes), flag === 'a' || flag === 'a+'), 'open', String(path));
  },
  appendFileSync: function (path, data, options) {
    var enc = typeof options === 'string' ? options : (options && options.encoding) || 'utf8';
    var bytes = typeof data === 'string' ? encodeBytes(data, enc) : (data instanceof Uint8Array ? data : new Uint8Array(data));
    fsCheck(__kyvelix_node_fs_write_file(String(path), bytesToB64(bytes), true), 'open', String(path));
  },
  existsSync: function (path) { try { return !!__kyvelix_node_fs_exists(String(path)); } catch (_) { return false; } },
  statSync: function (path, options) {
    return makeStats(fsCheck(__kyvelix_node_fs_stat(String(path), true), 'stat', String(path)));
  },
  lstatSync: function (path, options) {
    return makeStats(fsCheck(__kyvelix_node_fs_stat(String(path), false), 'lstat', String(path)));
  },
  readdirSync: function (path, options) {
    var r = fsCheck(__kyvelix_node_fs_readdir(String(path)), 'scandir', String(path));
    var withTypes = options && typeof options === 'object' && options.withFileTypes;
    var enc = typeof options === 'string' ? options : (options && options.encoding) || 'utf8';
    var entries = r.entries || [];
    if (withTypes) return entries.map(makeDirent);
    return entries.map(function (e) { return e.name; });
  },
  mkdirSync: function (path, options) {
    var recursive = !!(options && (options === true || options.recursive));
    var r = fsCheck(__kyvelix_node_fs_mkdir(String(path), recursive), 'mkdir', String(path));
    return recursive ? (r.path || undefined) : undefined;
  },
  rmdirSync: function (path, options) {
    var recursive = !!(options && (options === true || options.recursive));
    fsCheck(__kyvelix_node_fs_rm(String(path), recursive, false), 'rmdir', String(path));
  },
  rmSync: function (path, options) {
    options = options || {};
    fsCheck(__kyvelix_node_fs_rm(String(path), !!options.recursive, !!options.force), 'rm', String(path));
  },
  unlinkSync: function (path) { fsCheck(__kyvelix_node_fs_unlink(String(path)), 'unlink', String(path)); },
  renameSync: function (oldPath, newPath) { fsCheck(__kyvelix_node_fs_rename(String(oldPath), String(newPath)), 'rename', String(oldPath)); },
  copyFileSync: function (src, dest, flags) { fsCheck(__kyvelix_node_fs_copy(String(src), String(dest)), 'copyfile', String(src)); },
  realpathSync: function (path) { return fsCheck(__kyvelix_node_fs_realpath(String(path)), 'realpath', String(path)).path; },
  accessSync: function (path, mode) { fsCheck(__kyvelix_node_fs_access(String(path), mode === undefined ? 0 : mode | 0), 'access', String(path)); },
  chmodSync: function (path, mode) { fsCheck(__kyvelix_node_fs_chmod(String(path), mode | 0), 'chmod', String(path)); },
  utimesSync: function (path, atime, mtime) {
    var toMs = function (t) { return t instanceof Date ? t.getTime() : Number(t) * 1000; };
    fsCheck(__kyvelix_node_fs_utimes(String(path), toMs(atime), toMs(mtime)), 'utime', String(path));
  },
  symlinkSync: function (target, path, type) { fsCheck(__kyvelix_node_fs_symlink(String(target), String(path)), 'symlink', String(path)); },
  readlinkSync: function (path) { return fsCheck(__kyvelix_node_fs_readlink(String(path)), 'readlink', String(path)).path; },
  mkdtempSync: function (prefix) { return fsCheck(__kyvelix_node_fs_mkdtemp(String(prefix)), 'mkdtemp', String(prefix)).path; },
  truncateSync: function (path, len) {
    len = len || 0;
    var cur = fs.existsSync(path) ? fs.readFileSync(path) : Buffer.alloc(0);
    var out = Buffer.alloc(len);
    cur.copy(out, 0, 0, Math.min(cur.length, len));
    fs.writeFileSync(path, out);
  },
  openSync: function () { throw new Error('fs.openSync is not supported by the Kyvelix node backend'); },
  createReadStream: function (path, options) {
    var rs = new Readable({
      read: function () {},
    });
    process.nextTick(function () {
      try {
        var data = fs.readFileSync(path);
        rs.push(data);
        rs.push(null);
      } catch (e) {
        rs.destroy(e);
      }
    });
    return rs;
  },
  createWriteStream: function (path, options) {
    var ws = new Writable({
      write: function (chunk, encoding, cb) {
        try {
          var bytes = typeof chunk === 'string' ? encodeBytes(chunk, encoding || 'utf8') : chunk;
          __kyvelix_node_fs_write_file(String(path), bytesToB64(bytes), true);
          cb();
        } catch (e) { cb(e); }
      },
    });
    return ws;
  },
};
function fsAsync(name, fn) {
  return function () {
    var args = Array.prototype.slice.call(arguments);
    var cb = args[args.length - 1];
    if (typeof cb !== 'function') throw new TypeError('Callback must be a function');
    args = args.slice(0, -1);
    process.nextTick(function () {
      try {
        var result = fn.apply(null, args);
        cb(null, result);
      } catch (e) {
        cb(e);
      }
    });
  };
}
fs.readFile = fsAsync('readFile', fs.readFileSync);
fs.writeFile = fsAsync('writeFile', fs.writeFileSync);
fs.appendFile = fsAsync('appendFile', fs.appendFileSync);
fs.stat = fsAsync('stat', fs.statSync);
fs.lstat = fsAsync('lstat', fs.lstatSync);
fs.readdir = fsAsync('readdir', fs.readdirSync);
fs.mkdir = fsAsync('mkdir', fs.mkdirSync);
fs.rmdir = fsAsync('rmdir', fs.rmdirSync);
fs.rm = fsAsync('rm', fs.rmSync);
fs.unlink = fsAsync('unlink', fs.unlinkSync);
fs.rename = fsAsync('rename', fs.renameSync);
fs.copyFile = fsAsync('copyFile', fs.copyFileSync);
fs.realpath = fsAsync('realpath', fs.realpathSync);
fs.access = fsAsync('access', fs.accessSync);
fs.chmod = fsAsync('chmod', fs.chmodSync);
fs.utimes = fsAsync('utimes', fs.utimesSync);
fs.readlink = fsAsync('readlink', fs.readlinkSync);
fs.mkdtemp = fsAsync('mkdtemp', fs.mkdtempSync);
// fs.promises
var fsp = {};
['readFile', 'writeFile', 'appendFile', 'stat', 'lstat', 'readdir', 'mkdir', 'rmdir', 'rm', 'unlink', 'rename', 'copyFile', 'realpath', 'access', 'chmod', 'utimes', 'readlink', 'mkdtemp'].forEach(function (name) {
  var syncFn = fs[name + 'Sync'];
  fsp[name] = function () {
    var args = Array.prototype.slice.call(arguments);
    return new Promise(function (resolve, reject) {
      process.nextTick(function () {
        try { resolve(syncFn.apply(null, args)); } catch (e) { reject(e); }
      });
    });
  };
});
fs.promises = fsp;
// ================= os =================
var os = {
  hostname: function () { try { return __kyvelix_node_os_hostname(); } catch (_) { return 'localhost'; } },
  type: function () { return '__KY_OS_TYPE__'; },
  platform: function () { return '__KY_PLATFORM__'; },
  arch: function () { return '__KY_ARCH__'; },
  machine: function () { return '__KY_ARCH__'; },
  release: function () { try { return __kyvelix_node_os_release(); } catch (_) { return 'unknown'; } },
  version: function () { try { return __kyvelix_node_os_release(); } catch (_) { return 'unknown'; } },
  uptime: function () { try { return __kyvelix_node_os_uptime(); } catch (_) { return 0; } },
  loadavg: function () { try { return __kyvelix_node_os_loadavg(); } catch (_) { return [0, 0, 0]; } },
  totalmem: function () { try { return __kyvelix_node_os_totalmem(); } catch (_) { return 0; } },
  freemem: function () { try { return __kyvelix_node_os_freemem(); } catch (_) { return 0; } },
  availableParallelism: function () { try { return __kyvelix_node_os_cpus().length; } catch (_) { return 1; } },
  cpus: function () { try { return __kyvelix_node_os_cpus(); } catch (_) { return []; } },
  networkInterfaces: function () { return {}; },
  homedir: function () { try { return __kyvelix_node_os_homedir(); } catch (_) { return '/'; } },
  tmpdir: function () { try { return __kyvelix_node_os_tmpdir(); } catch (_) { return '/tmp'; } },
  endianness: function () { return '__KY_ENDIANNESS__'; },
  EOL: '\n',
  devNull: '/dev/null',
  userInfo: function () { return { uid: 1000, gid: 1000, username: 'user', homedir: os.homedir(), shell: '/bin/sh' }; },
  constants: {
    signals: { SIGHUP: 1, SIGINT: 2, SIGQUIT: 3, SIGILL: 4, SIGTRAP: 5, SIGABRT: 6, SIGBUS: 7, SIGFPE: 8, SIGKILL: 9, SIGUSR1: 10, SIGSEGV: 11, SIGUSR2: 12, SIGPIPE: 13, SIGALRM: 14, SIGTERM: 15, SIGCHLD: 17, SIGCONT: 18, SIGSTOP: 19, SIGTSTP: 20 },
    errno: { EPERM: 1, ENOENT: 2, ESRCH: 3, EINTR: 4, EIO: 5, ENXIO: 6, E2BIG: 7, ENOEXEC: 8, EBADF: 9, ECHILD: 10, EAGAIN: 11, ENOMEM: 12, EACCES: 13, EFAULT: 14, EBUSY: 16, EEXIST: 17, EXDEV: 18, ENODEV: 19, ENOTDIR: 20, EISDIR: 21, EINVAL: 22, ENFILE: 23, EMFILE: 24, ENOTTY: 25, ETXTBSY: 26, EFBIG: 27, ENOSPC: 28, ESPIPE: 29, EROFS: 30, EMLINK: 31, EPIPE: 32, EDOM: 33, ERANGE: 34 },
    priority: { PRIORITY_LOW: 19, PRIORITY_BELOW_NORMAL: 10, PRIORITY_NORMAL: 0, PRIORITY_ABOVE_NORMAL: -7, PRIORITY_HIGH: -14, PRIORITY_HIGHEST: -20 },
  },
};

// ================= stream =================
function Readable(options) {
  EventEmitter.call(this);
  this.readable = true;
  this._readableState = { ended: false, endEmitted: false, destroyed: false };
  this._read = (options && options.read) || function () {};
  this._buffer = [];
}
Readable.prototype = Object.create(EventEmitter.prototype);
Readable.prototype.constructor = Readable;
Readable.prototype._read = function () {};
Readable.prototype.push = function (chunk) {
  if (chunk === null) {
    this._readableState.ended = true;
    var self = this;
    process.nextTick(function () { self.emit('end'); self.emit('close'); });
    return true;
  }
  var self = this;
  process.nextTick(function () { self.emit('data', chunk); });
  return true;
};
Readable.prototype.read = function () { return this._buffer.shift() || null; };
Readable.prototype.pipe = function (dest) {
  var self = this;
  this.on('data', function (chunk) { dest.write(chunk); });
  this.on('end', function () { if (typeof dest.end === 'function') dest.end(); });
  this.on('error', function (err) { dest.emit('error', err); });
  return dest;
};
Readable.prototype.pause = function () { return this; };
Readable.prototype.resume = function () { return this; };
Readable.prototype.isPaused = function () { return false; };
Readable.prototype.unpipe = function () { return this; };
Readable.prototype.unshift = function (chunk) { this._buffer.unshift(chunk); };
Readable.prototype.destroy = function (err) {
  this._readableState.destroyed = true;
  if (err) this.emit('error', err);
  this.emit('close');
  return this;
};
Readable.prototype.setEncoding = function () { return this; };
Readable.prototype.wrap = function () { return this; };
Readable.from = function (iterable, options) {
  var r = new Readable(options);
  Promise.resolve().then(async function () {
    try {
      for await (var item of iterable) r.push(item);
      r.push(null);
    } catch (e) { r.destroy(e); }
  });
  return r;
};
function Writable(options) {
  EventEmitter.call(this);
  this.writable = true;
  this._writableState = { finished: false, destroyed: false };
  this._write = (options && options.write) || function (chunk, enc, cb) { cb(); };
}
Writable.prototype = Object.create(EventEmitter.prototype);
Writable.prototype.constructor = Writable;
Writable.prototype.write = function (chunk, encoding, cb) {
  if (typeof encoding === 'function') { cb = encoding; encoding = undefined; }
  var self = this;
  var enc = encoding || 'utf8';
  try {
    this._write(chunk, enc, function (err) {
      if (err) { self.emit('error', err); if (cb) cb(err); return; }
      if (cb) cb(null);
    });
  } catch (e) {
    this.emit('error', e);
    if (cb) cb(e);
  }
  return true;
};
Writable.prototype.end = function (chunk, encoding, cb) {
  if (typeof chunk === 'function') { cb = chunk; chunk = undefined; }
  var self = this;
  var finish = function () {
    self._writableState.finished = true;
    self.emit('finish');
    self.emit('close');
    if (cb) cb();
  };
  if (chunk !== undefined && chunk !== null) this.write(chunk, encoding, finish);
  else process.nextTick(finish);
  return this;
};
Writable.prototype.destroy = function (err) {
  this._writableState.destroyed = true;
  if (err) this.emit('error', err);
  this.emit('close');
  return this;
};
Writable.prototype.cork = function () {};
Writable.prototype.uncork = function () {};
Writable.prototype.setDefaultEncoding = function () { return this; };
function Duplex(options) {
  Readable.call(this, options);
  Writable.call(this, options);
  this.allowHalfOpen = !(options && options.allowHalfOpen === false);
}
Duplex.prototype = Object.create(Readable.prototype);
Duplex.prototype.constructor = Duplex;
Object.getOwnPropertyNames(Writable.prototype).forEach(function (k) {
  if (k !== 'constructor' && !(k in Duplex.prototype)) Duplex.prototype[k] = Writable.prototype[k];
});
function Transform(options) {
  Duplex.call(this, options);
  this._transform = (options && options.transform) || function (chunk, enc, cb) { cb(null, chunk); };
  this._flush = (options && options.flush) || function (cb) { cb(); };
}
Transform.prototype = Object.create(Duplex.prototype);
Transform.prototype.constructor = Transform;
Transform.prototype._write = function (chunk, enc, cb) {
  var self = this;
  this._transform(chunk, enc, function (err, data) {
    if (err) { cb(err); return; }
    if (data !== null && data !== undefined) self.push(data);
    cb();
  });
};
function PassThrough(options) { Transform.call(this, options); }
PassThrough.prototype = Object.create(Transform.prototype);
PassThrough.prototype.constructor = PassThrough;
PassThrough.prototype._transform = function (chunk, enc, cb) { cb(null, chunk); };
var stream = {
  Readable: Readable, Writable: Writable, Duplex: Duplex, Transform: Transform, PassThrough: PassThrough,
  Stream: Readable,
  finished: function (s, cb) {
    if (typeof cb !== 'function') return new Promise(function (res, rej) { stream.finished(s, function (err) { err ? rej(err) : res(); }); });
    var done = false;
    var onEnd = function () { if (!done) { done = true; cb(null); } };
    var onErr = function (e) { if (!done) { done = true; cb(e); } };
    s.once('end', onEnd); s.once('finish', onEnd); s.once('error', onErr); s.once('close', onEnd);
  },
  pipeline: function () {
    var args = Array.prototype.slice.call(arguments);
    var cb = typeof args[args.length - 1] === 'function' ? args.pop() : null;
    var streams = args;
    for (var i = 0; i < streams.length - 1; i++) streams[i].pipe(streams[i + 1]);
    var last = streams[streams.length - 1];
    var done = function (err) { if (cb) cb(err || null); };
    if (last && typeof last.on === 'function') { last.on('finish', function () { done(null); }); last.on('error', done); }
    return last;
  },
};
// ================= builtins registry + require =================
var builtins = {};
var builtinCache = {};
function defineBuiltin(name, factory) { builtins[name] = factory; }
function isBuiltin(name) { return Object.prototype.hasOwnProperty.call(builtins, name); }
function loadBuiltin(name) {
  if (!builtinCache[name]) builtinCache[name] = builtins[name]();
  return builtinCache[name];
}
defineBuiltin('fs', function () { return fs; });
defineBuiltin('path', function () { return path; });
defineBuiltin('url', function () { return url; });
defineBuiltin('buffer', function () { return { Buffer: Buffer, SlowBuffer: Buffer, INSPECT_MAX_BYTES: 50, kMaxLength: Buffer.kMaxLength, transcode: function () { throw new Error('buffer.transcode is not supported'); } }; });
defineBuiltin('events', function () { return { EventEmitter: EventEmitter, default: EventEmitter, once: EventEmitter.once, listenerCount: EventEmitter.listenerCount, setMaxListeners: EventEmitter.setMaxListeners, captureRejections: false, captureRejectionSymbol: Symbol.for('nodejs.rejection'), defaultMaxListeners: 10 }; });
defineBuiltin('process', function () { return process; });
defineBuiltin('os', function () { return os; });
defineBuiltin('util', function () { return util; });
defineBuiltin('util/types', function () { return utilTypes; });
defineBuiltin('assert', function () { return assert; });
defineBuiltin('assert/strict', function () {
  var strict = function (value, message) { return assert.ok(value, message); };
  for (var k in assert) strict[k] = assert[k];
  strict.equal = assert.strictEqual;
  strict.notEqual = assert.notStrictEqual;
  strict.deepEqual = assert.deepStrictEqual;
  strict.notDeepEqual = assert.notDeepStrictEqual;
  strict.ok = strict;
  return strict;
});
defineBuiltin('querystring', function () { return querystring; });
defineBuiltin('stream', function () { return stream; });
defineBuiltin('stream/promises', function () {
  return {
    pipeline: function () {
      var args = Array.prototype.slice.call(arguments);
      return new Promise(function (resolve, reject) {
        stream.pipeline.apply(null, args.concat([function (err) { err ? reject(err) : resolve(); }]));
      });
    },
    finished: function (s) { return new Promise(function (resolve, reject) { stream.finished(s, function (err) { err ? reject(err) : resolve(); }); }); },
  };
});
var timersModule = {
  setTimeout: setTimeout, clearTimeout: clearTimeout,
  setInterval: setInterval, clearInterval: clearInterval,
  setImmediate: setImmediate, clearImmediate: clearImmediate,
  promises: {
    setTimeout: function (ms, value) { return new Promise(function (resolve) { setTimeout(function () { resolve(value); }, ms); }); },
    setImmediate: function (value) { return new Promise(function (resolve) { setImmediate(function () { resolve(value); }); }); },
  },
};
defineBuiltin('timers', function () { return timersModule; });
defineBuiltin('timers/promises', function () { return timersModule.promises; });
defineBuiltin('module', function () {
  return {
    Module: Module,
    createRequire: function (filename) {
      var dir = String(filename);
      var idx = dir.lastIndexOf('/');
      dir = idx >= 0 ? dir.slice(0, idx) : '.';
      return makeRequire(dir, null);
    },
    builtinModules: Object.keys(builtins),
    isBuiltin: function (name) { return isBuiltin(String(name).replace(/^node:/, '')); },
  };
});

var moduleCache = {};
function Module(id, parent) {
  this.id = id;
  this.filename = id;
  this.loaded = false;
  this.exports = {};
  this.children = [];
  this.parent = parent || null;
  this.paths = [];
}
function makeRequire(parentDir, parentModule) {
  function require(id) {
    id = String(id);
    var bare = id.indexOf('node:') === 0 ? id.slice(5) : id;
    if (isBuiltin(bare)) return loadBuiltin(bare);
    var dir = parentDir || process.cwd();
    var r = __kyvelix_node_resolve(id, dir);
    if (!r || !r.ok) {
      var e = new Error("Cannot find module '" + id + "'" + (r && r.error ? ' (' + r.error + ')' : ''));
      e.code = 'MODULE_NOT_FOUND';
      throw e;
    }
    var filename = r.path;
    if (Object.prototype.hasOwnProperty.call(moduleCache, filename)) return moduleCache[filename].exports;
    var module = new Module(filename, parentModule || null);
    moduleCache[filename] = module;
    if (parentModule) parentModule.children.push(module);
    var srcR = __kyvelix_node_read_module(filename);
    if (!srcR || !srcR.ok) {
      delete moduleCache[filename];
      var e2 = new Error("Cannot read module '" + filename + "'" + (srcR && srcR.error ? ': ' + srcR.error : ''));
      e2.code = 'MODULE_NOT_FOUND';
      throw e2;
    }
    if (/\.json$/i.test(filename)) {
      try { module.exports = JSON.parse(srcR.source); } catch (e3) { delete moduleCache[filename]; throw e3; }
      module.loaded = true;
      return module.exports;
    }
    if (/\.node$/i.test(filename)) {
      delete moduleCache[filename];
      var e4 = new Error('Native (.node) modules are not supported by the Kyvelix node backend');
      e4.code = 'ERR_DLOPEN_DISABLED';
      throw e4;
    }
    var dirname = filename.slice(0, filename.lastIndexOf('/')) || '/';
    var localRequire = makeRequire(dirname, module);
    var wrapper;
    try {
      wrapper = new Function('exports', 'require', 'module', '__filename', '__dirname', srcR.source);
    } catch (e5) {
      delete moduleCache[filename];
      throw e5;
    }
    try {
      wrapper.call(module.exports, module.exports, localRequire, module, filename, dirname);
    } catch (e6) {
      delete moduleCache[filename];
      throw e6;
    }
    module.loaded = true;
    return module.exports;
  }
  require.resolve = function (id) {
    id = String(id);
    var bare = id.indexOf('node:') === 0 ? id.slice(5) : id;
    if (isBuiltin(bare)) return bare;
    var dir = parentDir || process.cwd();
    var r = __kyvelix_node_resolve(id, dir);
    if (!r || !r.ok) {
      var e = new Error("Cannot find module '" + id + "'");
      e.code = 'MODULE_NOT_FOUND';
      throw e;
    }
    return r.path;
  };
  require.resolve.paths = function (id) {
    var dir = parentDir || process.cwd();
    var paths = [];
    var cur = dir;
    for (;;) {
      paths.push(cur + '/node_modules');
      var idx = cur.lastIndexOf('/');
      if (idx <= 0) break;
      cur = cur.slice(0, idx);
    }
    return paths;
  };
  require.cache = moduleCache;
  require.extensions = { '.js': 'js', '.json': 'json', '.node': 'node' };
  require.main = undefined;
  return require;
}
var rootRequire = makeRequire(null, null);
g.require = rootRequire;

// ================= globals =================
g.Buffer = Buffer;
g.process = process;
g.URL = URL;
g.URLSearchParams = URLSearchParams;
g.EventEmitter = EventEmitter;
if (typeof g.TextEncoder === 'undefined') {
  g.TextEncoder = function TextEncoder() {};
  g.TextEncoder.prototype.encode = function (input) { return utf8Encode(String(input === undefined ? '' : input)); };
  g.TextEncoder.prototype.encodeInto = function (source, destination) {
    var bytes = utf8Encode(String(source));
    var n = Math.min(bytes.length, destination.length);
    destination.set(bytes.subarray(0, n));
    return { read: String(source).length, written: n };
  };
}
if (typeof g.TextDecoder === 'undefined') {
  g.TextDecoder = function TextDecoder(label) { this.encoding = label || 'utf-8'; this.fatal = false; this.ignoreBOM = false; };
  g.TextDecoder.prototype.decode = function (input) {
    if (!input) return '';
    var bytes = input instanceof Uint8Array ? input : new Uint8Array(input.buffer || input);
    return utf8Decode(bytes);
  };
}
if (typeof g.atob === 'undefined') g.atob = function (s) { return bytesToBinary(b64ToBytes(s)); };
if (typeof g.btoa === 'undefined') g.btoa = function (s) { return bytesToB64(binaryToBytes(String(s))); };
})();
