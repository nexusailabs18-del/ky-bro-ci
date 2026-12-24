// KYVELIX-W755A — engine-level web-surface extras, installed once per context
// by BOTH backends (QuickJS via a process-cached bytecode unit, JSC by direct
// eval) BEFORE any consumer prelude (cdp console/dom prelude, fp prelude,
// worker prelude, test262 runner prelude).
//
// Why this lives in jsrt: these are *engine* surfaces, not fingerprint ones.
//  1. `performance.timeOrigin` — quickjs-ng seeds it with CLOCK_MONOTONIC ms
//     since boot (`js__hrtime_ns()/1e6`, csrc/quickjs.c `JS_AddPerformance`),
//     so on the QuickJS backend `Date.now() - (timeOrigin + now())` was
//     ~1.8e12 ms (a 57-year clock skew, W750A HIGH #4) and `timeOrigin` was
//     `1970-01-07`. JavaScriptCore ships no `performance` at all, so the dom
//     prelude synthesises one — but only when the global is absent. Both are
//     fixed here: a real epoch `timeOrigin` (the navigation/world start) with
//     a monotonic `now()` measured from it, on every backend, before any
//     prelude can capture the wrong one.
//  2. `console` — quickjs-ng has no console (no quickjs-libc); the cdp console
//     prelude installs log/info/warn/error only, leaving the other 18 standard
//     methods absent (W750A/W752A: `typeof console.debug === 'undefined'`).
//     The full surface is installed here; the cdp prelude keeps ownership of
//     the four logging levels (it rebinds them to the CDP host fn) and every
//     other method routes through the same host fn at call time.
//  3. `Intl` — the persona carries a timezone + locale (the fp prelude
//     publishes them on the internal registry). A real ICU `Intl` (JSC)
//     otherwise answers with the *host* zone/locale (`timeZone: "UTC"` next to
//     `getTimezoneOffset() === -60`, W750A HIGH #10) and a locale-blind shim
//     (QuickJS) formats every locale as en-US (W750A HIGH #11). The fixup
//     defaults `timeZone`/`locales` from the persona at call time and, when
//     the installed implementation is provably locale-blind, installs
//     locale-correct date/number/list formatters.
//
// Everything is IIFE-wrapped (no globals leak), idempotent, and re-runnable:
// `__kyEngineFixups()` is re-invoked after every prelude install so a prelude
// that installs `Intl` later (fp) is picked up too.
(function () {
  'use strict';
  var G = globalThis;
  var SYM = Symbol.for('kyvelix.internal');
  function registry() {
    try {
      var o = G[SYM];
      if (!o) { o = Object.create(null); G[SYM] = o; }
      return o;
    } catch (e) { return null; }
  }
  var INT = registry();
  if (!INT) return;
  if (INT.__kyEngineExtras === 1) {
    // Already installed in this realm: just re-apply the fixups.
    try { if (typeof INT.__kyEngineFixups === 'function') INT.__kyEngineFixups(); } catch (e) {}
    return;
  }
  INT.__kyEngineExtras = 1;

  var defineProperty_ = Object.defineProperty;
  var TypeError_ = TypeError;
  var getOPD_ = Object.getOwnPropertyDescriptor;
  var WeakMap_ = WeakMap;

  function def(o, k, d) {
    try { defineProperty_(o, k, d); return true; } catch (e) { return false; }
  }
  function hide(o, k, v) {
    return def(o, k, { value: v, writable: true, enumerable: false, configurable: true });
  }

  // ------------------------------------------------------------------
  // Native-form masking. `Function.prototype.toString` on a JS-source
  // function is a liveness tell (W105A); every function installed below is
  // registered so it serialises as `function name() { [native code] }`. The
  // chain delegates to whatever `toString` was there before (the QuickJS
  // conformance shims install theirs at context creation too), so user
  // source keeps reporting verbatim.
  // ------------------------------------------------------------------
  var mask = INT.__kyEngineMask;
  if (!(mask instanceof WeakMap_)) {
    mask = new WeakMap_();
    INT.__kyEngineMask = mask;
    (function chainToString() {
      var FP = Function.prototype;
      var prev = FP.toString;
      if (typeof prev !== 'function') return;
      function toString() {
        var n = mask.get(this);
        if (n !== undefined) return 'function ' + n + '() { [native code] }';
        return prev.call(this);
      }
      try { mask.set(toString, 'toString'); } catch (e) {}
      def(FP, 'toString', { value: toString, writable: true, enumerable: false, configurable: true });
    })();
  }
  function native(fn, name, length) {
    try { mask.set(fn, name); } catch (e) {}
    try {
      if (fn.name !== name) defineProperty_(fn, 'name', { value: name, configurable: true });
    } catch (e) {}
    if (typeof length === 'number') {
      try { defineProperty_(fn, 'length', { value: length, configurable: true }); } catch (e) {}
    }
    return fn;
  }

  // ------------------------------------------------------------------
  // KYVELIX-W767A — global-name hygiene guard (both backends).
  //
  // The dom prelude publishes two trusted-input hooks **by name**:
  // `__kyvelix_hit_test` (the WPT testdriver shim's wheel hit test) and
  // `__kyTrustedDispatch` (trusted input dispatch). It puts them on the
  // Window prototype layer when the layer forms (QuickJS) and, because
  // JavaScriptCore refuses to re-parent the global object (W296A), as
  // **non-configurable own props of `globalThis`** there. Either way one
  // line detects the engine: `'__kyvelix_hit_test' in window` is true.
  // W763A's `globals-no-leak` gate now fails on exactly that (`in` leaks on
  // QJS, own-prop leaks on JSC), and on JSC the props cannot be deleted
  // after the fact (verified on the `9b06a2d1` artifact: `delete` returns
  // false, `configurable: false`), so the publication has to be *prevented*
  // rather than undone.
  //
  // This guard is installed before every consumer prelude (engine extras run
  // at context creation), so it can refuse the definition itself:
  // `Object.defineProperty` / `Reflect.defineProperty` are wrapped and a
  // hidden name defined on the global object (or on the Window prototype
  // layer) is redirected into the internal registry
  // (`globalThis[Symbol.for('kyvelix.internal')]`) — the sanctioned hidden
  // channel the hooks already use internally (`__kyInt.__kyTrustedDispatch`,
  // `__kyInt.__kyvelix_hit_test`, see prelude.js). The *same function value*
  // stays reachable, just not through a global name, so the internal
  // dispatch path is untouched. No prelude edit and no bytecode-blob
  // regeneration is needed: the shipped QJS split blob resolves
  // `Object.defineProperty` at run time, so it sees this wrapper.
  //
  // The guard also refuses a global whose name is not a JavaScript
  // identifier — with one exception: a WebIDL **array index** (`'0'`, `'1'`,
  // … up to 2^32-2). Those are the Window object's own indexed properties
  // (its child browsing contexts: `window[0] === frames[0]`), installed by
  // the dom prelude through this very `defineProperty`, and they are legal
  // global names in Chrome (`0 in window` is true). Refusing them deleted
  // `window[0]`/`window[1]` on every page with frames — WPT
  // `dom/nodes/insertion-removing-steps/frame-post-connection-steps` failed
  // on `assert_equals(win[0], frame.contentWindow)` (WKA2). Any other
  // non-identifier name can only come from an engine bug, no page can ever
  // observe it on Chrome, and it is a one-line tell (W763A found 31 of them —
  // `NodeIteratorNod~eList` etc. — from a prelude name table that lost its
  // line separators; that table is cdp-owned, the refusal here is the
  // engine-side invariant). Refused names are recorded in
  // `INT.__kyBadGlobalNames` so tests/diagnostics can report them.
  //
  // Cost: one identity compare for the overwhelmingly common
  // `defineProperty(someObject, name, …)` call; the name scan only runs for
  // definitions on the global object itself. `Function.prototype.toString`
  // masking keeps both wrappers reporting as natives.
  // ------------------------------------------------------------------
  var getProto_ = Object.getPrototypeOf;
  var HIDDEN_HOOKS = { __kyvelix_hit_test: 1, __kyTrustedDispatch: 1 };
  var HIDDEN_LIST = ['__kyvelix_hit_test', '__kyTrustedDispatch'];
  var hiddenLayer = null; // Window prototype layer, resolved lazily
  var badNames = null; // non-identifier global names the guard refused

  function isGlobalTarget(o) {
    if (o === G) return true;
    if (hiddenLayer !== null && o === hiddenLayer) return true;
    var p = null;
    try { p = getProto_(G); } catch (e) { return false; }
    if (p === null || p === Object.prototype) return false;
    hiddenLayer = p;
    return o === p;
  }
  function isIdentName(k) {
    var c = k.charCodeAt(0);
    if (!((c >= 65 && c <= 90) || (c >= 97 && c <= 122) || c === 95 || c === 36 || c >= 128)) return false;
    for (var i = 1; i < k.length; i++) {
      c = k.charCodeAt(i);
      if (!((c >= 65 && c <= 90) || (c >= 97 && c <= 122) || (c >= 48 && c <= 57) || c === 95 || c === 36 || c >= 128)) return false;
    }
    return true;
  }
  // KYVELIX-WKA2 — a WebIDL "array index": a canonical numeric string in
  // [0, 2^32-2]. The Window object's **own indexed properties** are its child
  // browsing contexts (`window[0] === frames[0]`, `0 in window` is true in
  // Chrome), and the dom prelude installs them with
  // `Object.defineProperty(globalThis, '0', …)` (`__kyDefineNamedProp`). They
  // are therefore LEGAL global names even though they are not identifiers:
  // refusing them deleted `window[0]`/`window[1]` for every page with frames
  // (WPT dom/nodes/insertion-removing-steps/frame-post-connection-steps:
  // `assert_equals(win[0], frame.contentWindow)` got `undefined`; the guard
  // recorded `["0","1"]` in `__kyBadGlobalNames`). Only NON-index junk is
  // refused.
  function isArrayIndexName(k) {
    var n = k.length;
    if (n === 0 || n > 10) return false;
    var c = k.charCodeAt(0);
    if (c === 48) return n === 1; // "0" only: no leading zeros
    if (c < 49 || c > 57) return false;
    for (var i = 1; i < n; i++) {
      c = k.charCodeAt(i);
      if (c < 48 || c > 57) return false;
    }
    // 2^32-2 = 4294967294; a 10-digit candidate compares correctly as a
    // string because neither side has leading zeros.
    return n < 10 || k <= '4294967294';
  }
  function refuseJunk(k) {
    if (badNames === null) { badNames = []; hide(INT, '__kyBadGlobalNames', badNames); }
    if (badNames.length < 64) badNames.push(k);
    return true;
  }
  // Returns true when the definition must be swallowed.
  function guardDefine(o, k, d) {
    if (d === null || typeof d !== 'object') return false; // let the real call throw
    if (o === G) {
      var c = k.charCodeAt(0);
      if (c === 95 && k.charCodeAt(1) === 95) {
        if (HIDDEN_HOOKS[k] !== 1) return false;
        if (typeof d.value === 'function' && typeof INT[k] !== 'function') INT[k] = d.value;
        return true;
      }
      if (!isIdentName(k)) return isArrayIndexName(k) ? false : refuseJunk(k);
      return false;
    }
    if (k.charCodeAt(0) === 95 && k.charCodeAt(1) === 95 && HIDDEN_HOOKS[k] === 1 && isGlobalTarget(o)) {
      if (typeof d.value === 'function' && typeof INT[k] !== 'function') INT[k] = d.value;
      return true;
    }
    return false;
  }
  var dp0 = defineProperty_;
  var rdp0 = null;
  try {
    rdp0 = (typeof Reflect === 'object' && Reflect !== null && typeof Reflect.defineProperty === 'function')
      ? Reflect.defineProperty : null;
  } catch (e) {}
  if (typeof dp0 === 'function') {
    var dpGuard = native(function defineProperty(o, k, d) {
      if (typeof k === 'string' && guardDefine(o, k, d)) return o;
      return dp0(o, k, d);
    }, 'defineProperty', 3);
    def(Object, 'defineProperty', { value: dpGuard, writable: true, enumerable: false, configurable: true });
    if (rdp0 !== null) {
      var rdpGuard = native(function defineProperty(o, k, d) {
        if (typeof k === 'string' && guardDefine(o, k, d)) return true;
        return rdp0(o, k, d);
      }, 'defineProperty', 3);
      def(Reflect, 'defineProperty', { value: rdpGuard, writable: true, enumerable: false, configurable: true });
    }
  }

  // ------------------------------------------------------------------
  // 1. performance
  // ------------------------------------------------------------------
  (function installPerformance() {
    var P = null;
    try { P = G.performance; } catch (e) {}
    var nativeNow = (P && typeof P.now === 'function') ? P.now : null;
    // Already epoch-anchored (a previous install, or a prelude that ran
    // first): leave it alone.
    try {
      if (P && typeof P.timeOrigin === 'number' && P.timeOrigin > 1e12) return;
    } catch (e) {}
    // Chrome's `performance` is a Performance instance: its prototype carries
    // the `Performance` toStringTag, so `Object.prototype.toString.call(
    // performance)` is '[object Performance]' (W750A item 17 reported
    // '[object Object]'). A prototype of our own also survives the fp
    // prelude's performance-object clone, which rebuilds the prototype chain
    // from `Object.getPrototypeOf(original)` but copies only *string-keyed*
    // own props.
    var perfProto = Object.create(Object.prototype);
    def(perfProto, Symbol.toStringTag, { value: 'Performance', configurable: true });
    var perf = Object.create(perfProto);
    var origin = null;
    var t0 = null;
    function mono() {
      if (nativeNow) {
        try { return nativeNow.call(P); } catch (e) { /* fall through */ }
      }
      return Date.now();
    }
    // A sub-millisecond component: a real HR clock has one, and
    // `Number.isInteger(performance.timeOrigin)` is false in Chrome. Only
    // synthesised when the underlying clock is integer-resolution.
    // Only synthesise a sub-millisecond component when the clock underneath is
    // integer-resolution (JSC's `Date.now()`): a real HR clock already has one
    // and subtracting a second one would cancel it out.
    var frac = 0;
    try {
      var probe = mono() % 1;
      if (!(probe > 0 && probe < 1)) frac = Math.random();
    } catch (e) { frac = 0; }
    // Never let the sub-ms component be exactly 0: an integer timeOrigin is
    // the tell we are removing (`Number.isInteger` is false in Chrome).
    if (frac !== 0 && !(frac > 0 && frac < 1)) frac = 0.5;
    function nowImpl() {
      if (t0 === null) t0 = mono();
      var v = mono() - t0;
      return (v >= 0) ? v : 0;
    }
    // Keep the engine's own high-resolution `now` when it has one: the native
    // function object is what every `ser(performance.now)` / `.name` / shape
    // probe already saw, so only the *origin* changes (quickjs-ng's `now` is
    // CLOCK_MONOTONIC ms since boot; its `timeOrigin` was that clock's value,
    // which is the bug). Only a backend with no HR clock (JSC) gets a
    // synthesised one.
    var nowFn = native(nativeNow || function now() { return nowImpl(); }, 'now', 0);
    // The origin is derived from whatever `now()` reports, so
    // `timeOrigin + now()` tracks `Date.now()` (Chrome: the difference is
    // sub-millisecond) whether `now` is the engine's clock or ours.
    function currentNow() { return nativeNow ? mono() : nowImpl(); }
    var originGetter = native(function () {
      if (origin === null) {
        try { origin = Date.now() - currentNow() - frac; } catch (e) { origin = Date.now(); }
      }
      return origin;
    }, 'get timeOrigin', 0);
    def(perf, 'timeOrigin', { configurable: true, enumerable: true, get: originGetter });
    def(perf, 'now', { value: nowFn, writable: true, enumerable: true, configurable: true });
    var ok = def(G, 'performance', { value: perf, writable: true, enumerable: true, configurable: true });
    if (!ok) { try { G.performance = perf; } catch (e) {} }
  })();

  // ------------------------------------------------------------------
  // 2. console — the standard surface. The cdp console prelude rebinds
  //    log/info/warn/error onto the CDP host fn; everything else routes
  //    through the same host fn, looked up at call time.
  // ------------------------------------------------------------------
  (function installConsole() {
    var c = null;
    try { c = G.console; } catch (e) {}
    if (!c || (typeof c !== 'object' && typeof c !== 'function')) {
      c = {};
      def(G, 'console', { value: c, writable: true, enumerable: false, configurable: true });
    }
    function hostLog(level, args) {
      try {
        var I = G[SYM];
        var f = I && I.__kyvelix_console_log;
        if (typeof f !== 'function') return;
        var out = [];
        for (var i = 0; i < args.length; i++) {
          var a = args[i];
          try {
            if (a instanceof Error) out.push(a.name + ': ' + a.message + ' @ ' + String(a.stack).slice(0, 300));
            else out.push(JSON.stringify(a));
          } catch (e) { try { out.push(String(a)); } catch (e2) { out.push('[unserializable]'); } }
        }
        f(level, out);
      } catch (e) {}
    }
    var depth = 0;
    var timers = Object.create(null);
    var counters = Object.create(null);
    function pad() { var s = ''; for (var i = 0; i < depth; i++) s += '  '; return s; }
    function method(level, name, fn) {
      if (typeof c[name] === 'function') return; // a real/native implementation wins
      hide(c, name, native(fn, name, 0));
    }
    function noop() {}
    var joinArgs = function (args) {
      var parts = [];
      for (var i = 0; i < args.length; i++) parts.push(args[i]);
      return parts;
    };
    method('log', 'log', function () { hostLog('log', arguments); });
    method('info', 'info', function () { hostLog('info', arguments); });
    method('warn', 'warn', function () { hostLog('warn', arguments); });
    method('error', 'error', function () { hostLog('error', arguments); });
    method('debug', 'debug', function () { hostLog('debug', arguments); });
    method('info', 'dir', function (o) { hostLog('info', [o]); });
    method('info', 'dirxml', function (o) { hostLog('info', [o]); });
    method('info', 'trace', function () {
      var parts = ['Trace:'];
      for (var i = 0; i < arguments.length; i++) parts.push(arguments[i]);
      hostLog('info', parts);
      try { hostLog('info', [String(new Error().stack)]); } catch (e) {}
    });
    method('info', 'table', function (data) {
      try {
        var rows = [];
        if (data && typeof data === 'object' && typeof data.length === 'number') {
          for (var i = 0; i < data.length; i++) rows.push(JSON.stringify(data[i]));
        } else if (data && typeof data === 'object') {
          for (var k in data) rows.push(k + ': ' + JSON.stringify(data[k]));
        } else rows.push(String(data));
        hostLog('info', [rows.join('\n')]);
      } catch (e) {}
    });
    method('info', 'group', function () {
      if (arguments.length) { var a = joinArgs(arguments); a.unshift(pad()); hostLog('info', a); }
      depth++;
    });
    method('info', 'groupCollapsed', function () {
      if (arguments.length) { var a = joinArgs(arguments); a.unshift(pad()); hostLog('info', a); }
      depth++;
    });
    method('info', 'groupEnd', function () { if (depth > 0) depth--; });
    method('error', 'assert', function (cond) {
      if (cond) return;
      var rest = [];
      for (var i = 1; i < arguments.length; i++) rest.push(arguments[i]);
      if (!rest.length) rest.push('console.assert');
      rest.unshift('Assertion failed:');
      hostLog('error', rest);
    });
    method('info', 'count', function (label) {
      var k = (label === undefined) ? 'default' : String(label);
      counters[k] = (counters[k] || 0) + 1;
      hostLog('info', [k + ': ' + counters[k]]);
    });
    method('info', 'countReset', function (label) {
      counters[(label === undefined) ? 'default' : String(label)] = 0;
    });
    method('info', 'time', function (label) {
      timers[(label === undefined) ? 'default' : String(label)] = Date.now();
    });
    method('info', 'timeLog', function (label) {
      var k = (label === undefined) ? 'default' : String(label);
      if (timers[k] === undefined) return;
      var rest = [k + ': ' + (Date.now() - timers[k]) + ' ms'];
      for (var i = 1; i < arguments.length; i++) rest.push(arguments[i]);
      hostLog('info', rest);
    });
    method('info', 'timeEnd', function (label) {
      var k = (label === undefined) ? 'default' : String(label);
      if (timers[k] === undefined) return;
      var d = Date.now() - timers[k];
      delete timers[k];
      hostLog('info', [k + ': ' + d + ' ms']);
    });
    method('info', 'timeStamp', noop);
    method('info', 'clear', noop);
    method('info', 'profile', noop);
    method('info', 'profileEnd', noop);
    // WebKit-only devtools methods (JavaScriptCore's console) are not part of
    // the Chrome console surface: their presence is a "not Chrome" tell.
    try {
      var wk = ['record', 'recordEnd', 'screenshot', 'takeHeapSnapshot'];
      for (var wi = 0; wi < wk.length; wi++) {
        if (typeof c[wk[wi]] === 'function') { try { delete c[wk[wi]]; } catch (e) {} }
      }
    } catch (e) {}
  })();

  // ------------------------------------------------------------------
  // 3. Intl — persona timezone + locale, and locale-correct formatting
  //    when the installed implementation is locale-blind.
  // ------------------------------------------------------------------
  function personaTz() {
    try {
      var I = G[SYM];
      var t = I && I.__kyvelix_timezone;
      return (typeof t === 'string' && t) ? t : null;
    } catch (e) { return null; }
  }
  function personaLocale() {
    try {
      var I = G[SYM];
      var l = I && I.__kyvelix_locale;
      return (typeof l === 'string' && l) ? l : null;
    } catch (e) { return null; }
  }
  // Wall-clock fields in the persona zone. The fp prelude publishes
  // `__kyvelix_local_date(t)` (a Date whose UTC getters are the persona wall
  // clock); without it, `Date.getTimezoneOffset()` (also persona-driven).
  function wallParts(ms) {
    var d = null;
    ms = Number(ms);
    try {
      var I = G[SYM];
      if (I && typeof I.__kyvelix_local_date === 'function') d = I.__kyvelix_local_date(ms);
    } catch (e) { d = null; }
    if (!d) {
      var off = 0;
      try { off = new Date(ms).getTimezoneOffset(); } catch (e) {}
      d = new Date(ms - off * 60000);
    }
    return {
      y: d.getUTCFullYear(), mo: d.getUTCMonth() + 1, da: d.getUTCDate(),
      hh: d.getUTCHours(), mi: d.getUTCMinutes(), ss: d.getUTCSeconds()
    };
  }
  // Chrome's default (no options) numeric date pattern per locale region.
  var DATE_PATTERNS = {
    'en-US': 'M/d/y', 'en-CA': 'y-MM-dd',
    'en-GB': 'dd/MM/y', 'en-AU': 'dd/MM/y', 'en-NZ': 'dd/MM/y', 'en-IE': 'dd/MM/y',
    'en-IN': 'dd/MM/y', 'en-ZA': 'y/MM/dd',
    'de': 'd.M.y', 'fr': 'dd/MM/y', 'es': 'd/M/y', 'it': 'dd/MM/y', 'pt': 'dd/MM/y',
    'nl': 'd-M-y', 'ru': 'dd.MM.y', 'pl': 'd.MM.y', 'tr': 'd.MM.y', 'cs': 'dd.MM.y',
    'da': 'dd.MM.y', 'fi': 'd.M.y', 'sv': 'y-MM-dd', 'nb': 'dd.MM.y', 'nn': 'dd.MM.y',
    'hu': 'y. MM. dd.', 'ja': 'y/M/d', 'zh': 'y/M/d', 'ko': 'y. M. d.',
    'id': 'dd/MM/y', 'vi': 'dd/MM/y', 'th': 'd/M/y', 'el': 'd/M/y', 'he': 'd.M.y',
    'ro': 'dd.MM.y', 'sk': 'd. M. y', 'bg': 'd.MM.y', 'hr': 'dd. MM. y.', 'uk': 'dd.MM.y'
  };
  // Number separators: [group, decimal, currency-before]
  var NUM_RULES = {
    'en-US': [',', '.', true], 'en-CA': [',', '.', true], 'en-GB': [',', '.', true],
    'en-AU': [',', '.', true], 'en-NZ': [',', '.', true], 'en-IE': [',', '.', true],
    'en-IN': [',', '.', true], 'ja': [',', '.', true], 'zh': [',', '.', true],
    'ko': [',', '.', true], 'he': [',', '.', true], 'th': [',', '.', true],
    'de': ['.', ',', false], 'es': ['.', ',', false], 'it': ['.', ',', false],
    'nl': ['.', ',', false], 'da': ['.', ',', false], 'el': ['.', ',', false],
    'id': ['.', ',', false], 'tr': ['.', ',', false], 'ro': ['.', ',', false],
    'fr': ['\u202f', ',', false], 'ru': ['\u00a0', ',', false], 'sv': ['\u00a0', ',', false],
    'nb': ['\u00a0', ',', false], 'nn': ['\u00a0', ',', false], 'fi': ['\u00a0', ',', false],
    'pl': ['\u00a0', ',', false], 'cs': ['\u00a0', ',', false], 'sk': ['\u00a0', ',', false],
    'uk': ['\u00a0', ',', false], 'hu': ['\u00a0', ',', false], 'bg': ['\u00a0', ',', false],
    'hr': ['.', ',', false], 'pt': ['.', ',', false], 'vi': ['.', ',', false]
  };
  var CURRENCY_SYMBOL = {
    USD: '$', EUR: '\u20ac', GBP: '\u00a3', JPY: '\u00a5', CNY: '\u00a5', KRW: '\u20a9',
    INR: '\u20b9', RUB: '\u20bd', BRL: 'R$', CAD: 'CA$', AUD: 'A$'
  };
  var LIST_CONJ = {
    en: ['and', 'or'], de: ['und', 'oder'], fr: ['et', 'ou'], es: ['y', 'o'], it: ['e', 'o'],
    nl: ['en', 'of'], pt: ['e', 'ou'], ru: ['\u0438', '\u0438\u043b\u0438'], pl: ['i', 'lub'],
    tr: ['ve', 'veya'], sv: ['och', 'eller'], da: ['og', 'eller'], nb: ['og', 'eller'],
    fi: ['ja', 'tai'], cs: ['a', 'nebo'], hu: ['\u00e9s', 'vagy'], ja: ['\u3001', '\u307e\u305f\u306f'],
    zh: ['\u3001', '\u6216'], ko: ['\u002c', '\ub610\ub294'], id: ['dan', 'atau'], vi: ['v\u00e0', 'ho\u1eb7c']
  };
  function langOf(locale) {
    if (typeof locale !== 'string' || !locale) return '';
    var m = /^[A-Za-z]{2,3}/.exec(locale);
    return m ? m[0].toLowerCase() : '';
  }
  function datePattern(locale) {
    if (typeof locale !== 'string' || !locale) return DATE_PATTERNS['en-US'];
    if (DATE_PATTERNS[locale]) return DATE_PATTERNS[locale];
    var lang = langOf(locale);
    if (DATE_PATTERNS[lang]) return DATE_PATTERNS[lang];
    return DATE_PATTERNS['en-US'];
  }
  function numRules(locale) {
    if (typeof locale === 'string') {
      if (NUM_RULES[locale]) return NUM_RULES[locale];
      var lang = langOf(locale);
      if (NUM_RULES[lang]) return NUM_RULES[lang];
    }
    return NUM_RULES['en-US'];
  }
  function formatDateLocale(ms, locale) {
    var p = wallParts(ms);
    var pat = datePattern(locale);
    var out = '';
    for (var i = 0; i < pat.length; i++) {
      var ch = pat.charAt(i);
      if (ch === 'y') out += String(p.y);
      else if (ch === 'M') {
        if (pat.charAt(i + 1) === 'M') { out += (p.mo < 10 ? '0' + p.mo : '' + p.mo); i++; }
        else out += String(p.mo);
      } else if (ch === 'd') {
        if (pat.charAt(i + 1) === 'd') { out += (p.da < 10 ? '0' + p.da : '' + p.da); i++; }
        else out += String(p.da);
      } else out += ch;
    }
    return out;
  }
  function formatNumberLocale(v, locale, options) {
    var r = numRules(locale);
    var group = r[0], dec = r[1], curBefore = r[2];
    var opts = options || {};
    var minFd = (typeof opts.minimumFractionDigits === 'number') ? opts.minimumFractionDigits : 0;
    var maxFd = (typeof opts.maximumFractionDigits === 'number') ? opts.maximumFractionDigits : 3;
    var style = opts.style || 'decimal';
    if (style === 'currency') {
      if (typeof opts.minimumFractionDigits !== 'number') minFd = 2;
      if (typeof opts.maximumFractionDigits !== 'number') maxFd = 2;
    }
    var n = Number(v);
    if (!isFinite(n)) return String(n);
    var neg = n < 0;
    var s = Math.abs(n).toFixed(maxFd);
    if (maxFd > minFd) s = s.replace(/0+$/, '').replace(/\.$/, '');
    var dot = s.indexOf('.');
    var intPart = dot < 0 ? s : s.slice(0, dot);
    var fracPart = dot < 0 ? '' : s.slice(dot + 1);
    while (fracPart.length < minFd) fracPart += '0';
    if (group) intPart = intPart.replace(/\B(?=(\d{3})+(?!\d))/g, group);
    var body = fracPart ? (intPart + dec + fracPart) : intPart;
    if (style === 'currency') {
      var sym = CURRENCY_SYMBOL[opts.currency] || (String(opts.currency || '') + '\u00a0');
      body = curBefore ? (sym + body) : (body + '\u00a0' + sym);
    } else if (style === 'percent') {
      body = body + '%';
    }
    return (neg ? '-' : '') + body;
  }
  function formatListLocale(items, locale, options) {
    var arr = [];
    for (var i = 0; i < items.length; i++) arr.push(String(items[i]));
    if (!arr.length) return '';
    if (arr.length === 1) return arr[0];
    var lang = langOf(locale) || 'en';
    var pair = LIST_CONJ[lang] || LIST_CONJ.en;
    var word = (options && options.type === 'disjunction') ? pair[1] : pair[0];
    if (arr.length === 2) return arr[0] + ' ' + word + ' ' + arr[1];
    if (lang === 'ja' || lang === 'zh' || lang === 'ko') return arr.join(word);
    var head = arr.slice(0, arr.length - 1).join(', ');
    var oxford = (lang === 'en') ? ',' : '';
    return head + oxford + ' ' + word + ' ' + arr[arr.length - 1];
  }
  // Is the installed implementation a real ICU (JavaScriptCore) one? ICU
  // minimises the resolved locale ("de-DE" -> "de"); a JS shim echoes the
  // caller's string. One formatter, no formatting call — much cheaper than
  // the two-formatter blindness probe, and it tells us which surfaces are
  // already correct (JSC) so the rest of the fixup can skip them.
  function intlIsNative(DT) {
    try {
      var loc = new DT('de-DE').resolvedOptions().locale;
      return typeof loc === 'string' && loc !== 'de-DE';
    } catch (e) { return false; }
  }
  // Does the installed DateTimeFormat actually distinguish locales?
  function dateBlind(DT) {
    try {
      var d = new Date(Date.UTC(2020, 2, 15, 12, 34, 56));
      return String(new DT('de-DE').format(d)) === String(new DT('en-US').format(d));
    } catch (e) { return false; }
  }
  function numberBlind(NF) {
    try {
      return String(new NF('de-DE').format(1234567.891)) === String(new NF('en-US').format(1234567.891));
    } catch (e) { return false; }
  }
  // Constructors already wrapped in this realm (a WeakSet, so the marker is
  // not an enumerable own property of the builtin).
  var wrapped = INT.__kyWrappedIntl;
  if (!(wrapped instanceof WeakSet)) {
    wrapped = new WeakSet();
    INT.__kyWrappedIntl = wrapped;
  }
  function markWrapped(C) {
    try { wrapped.add(C); } catch (e) {}
  }
  function isWrapped(C) {
    try { return wrapped.has(C); } catch (e) { return false; }
  }
  // `Object.prototype.toString.call(new Intl.DateTimeFormat())` is
  // `[object Intl.DateTimeFormat]` in Chrome; a shim class without the tag is
  // `[object Object]` (another "not Chrome" leaf). Only added when missing.
  function tagProto(P, name) {
    try {
      if (Symbol.toStringTag in P) return;
      def(P, Symbol.toStringTag, { value: name, configurable: true });
    } catch (e) {}
  }
  // ICU minimises the resolved locale ("de-DE" -> "de", "en-US" -> "en-US",
  // "en-GB" -> "en-GB"): a locale is stripped of its region when the region is
  // the language's default. The fp shim echoes the caller's string verbatim,
  // so `Intl.Collator('de-DE').resolvedOptions().locale` answered 'de-DE'
  // where Chrome answers 'de' (W750A intl cell). Minimising is idempotent, so
  // this is safe on a real ICU result too.
  var DEFAULT_REGION = {
    de: 'DE', fr: 'FR', es: 'ES', it: 'IT', pt: 'BR', ru: 'RU', nl: 'NL', ja: 'JP',
    // NOT en: V8/ICU report the resolved tag "en-US" for en-US (the region is
    // part of the tag for English), while "de-DE" resolves to "de".
    ko: 'KR', zh: 'CN', sv: 'SE', da: 'DK', fi: 'FI', nb: 'NO', nn: 'NO',
    pl: 'PL', tr: 'TR', cs: 'CZ', hu: 'HU', el: 'GR', he: 'IL', ar: 'EG', th: 'TH',
    id: 'ID', vi: 'VN', uk: 'UA', ro: 'RO', sk: 'SK', bg: 'BG', hr: 'HR'
  };
  function minimizeLocale(loc) {
    if (typeof loc !== 'string') return loc;
    var m = /^([A-Za-z]{2,3})-([A-Za-z]{2})(.*)$/.exec(loc);
    if (!m) return loc;
    var lang = m[1].toLowerCase();
    if (DEFAULT_REGION[lang] === m[2].toUpperCase()) return lang + m[3];
    return loc;
  }
  function wrapResolvedLocale(P) {
    if (!P) return;
    var orig = P.resolvedOptions;
    if (typeof orig !== 'function') return;
    def(P, 'resolvedOptions', {
      value: native(function () {
        var r = orig.call(this);
        try {
          if (r && typeof r.locale === 'string') {
            var min = minimizeLocale(r.locale);
            if (min !== r.locale) r.locale = min;
          }
        } catch (e) {}
        return r;
      }, 'resolvedOptions', 0),
      writable: true, enumerable: false, configurable: true
    });
  }
  // Collator / PluralRules / RelativeTimeFormat only need the locale
  // minimisation; everything else stays with the installed implementation.
  function wrapResolvedOnly(C, name) {
    if (!C || isWrapped(C)) return C;
    markWrapped(C);
    var W = function (locales, options) {
      // Per spec these constructors are NOT callable without `new` (Chrome:
      // "Constructor Intl.<name> requires 'new'"); the fp shim made every Intl
      // constructor callable, which the W750A intl cell catches.
      if (!new.target) throw new TypeError_('Constructor Intl.' + name + " requires 'new'");
      var l = locales;
      if (l === undefined || l === null) {
        var pl = personaLocale();
        if (pl) l = pl;
      }
      return new C(l, options);
    };
    native(W, name, 0);
    markWrapped(W);
    W.prototype = C.prototype;
    try { if (typeof C.supportedLocalesOf === 'function') W.supportedLocalesOf = C.supportedLocalesOf; } catch (e) {}
    try { if (C.prototype) def(C.prototype, 'constructor', { value: W, writable: true, enumerable: false, configurable: true }); } catch (e) {}
    tagProto(C.prototype, 'Intl.' + name);
    wrapResolvedLocale(C.prototype);
    return W;
  }
  function wrapDateTimeFormat(DT, nativeIcu) {
    if (!DT || isWrapped(DT)) return DT;
    markWrapped(DT);
    // Only probe formatting when the implementation is a shim; a real ICU is
    // never locale-blind and two ICU formatters per realm are not free.
    var blind = nativeIcu ? false : dateBlind(DT);
    var localeOf = new WeakMap_();
    var W = function DateTimeFormat(locales, options) {
      var l = locales, o = options;
      if (l === undefined || l === null) {
        var pl = personaLocale();
        if (pl) l = pl;
      }
      var tz = personaTz();
      if (tz) {
        if (o === undefined || o === null) o = { timeZone: tz };
        else if (typeof o === 'object' && o.timeZone === undefined) {
          var c = {};
          for (var k in o) c[k] = o[k];
          c.timeZone = tz;
          o = c;
        }
      }
      var inst = new DT(l, o);
      if (blind) {
        try {
          var r = inst.resolvedOptions();
          localeOf.set(inst, (r && r.locale) || l || personaLocale() || 'en-US');
        } catch (e) {}
      }
      return inst;
    };
    native(W, 'DateTimeFormat', 0);
    markWrapped(W);
    W.prototype = DT.prototype;
    try { if (typeof DT.supportedLocalesOf === 'function') W.supportedLocalesOf = DT.supportedLocalesOf; } catch (e) {}
    try { if (DT.prototype) def(DT.prototype, 'constructor', { value: W, writable: true, enumerable: false, configurable: true }); } catch (e) {}
    tagProto(DT.prototype, 'Intl.DateTimeFormat');
    if (!nativeIcu) wrapResolvedLocale(DT.prototype);
    if (blind) {
      var P = DT.prototype;
      var origFormatDesc = getOPD_(P, 'format');
      var origFormat = origFormatDesc && origFormatDesc.value;
      function formatAt(self, ms) {
        try { return formatDateLocale(ms, localeOf.get(self) || personaLocale() || 'en-US'); }
        catch (e) { return origFormat ? String(origFormat.call(self, ms)) : String(new Date(ms)); }
      }
      // Spec shape: `format` is an ACCESSOR returning a bound formatter
      // (Chrome: `function get format() { [native code] }`), not a method,
      // and the bound function is cached on the instance (spec: "Let F be
      // BoundFunctionCreate…; CreateDataPropertyOrThrow(dtf, "format", F)").
      var fmtOf = new WeakMap_();
      var getFormat = native(function () {
        var self = this;
        // Brand check: like every Intl accessor, calling this on the
        // prototype (or any non-instance) is a TypeError in Chrome.
        if (!localeOf.has(self)) {
          throw new TypeError_('Method Intl.DateTimeFormat.prototype.format called on incompatible receiver');
        }
        var cached = fmtOf.get(self);
        if (cached !== undefined) return cached;
        var f = native(function (date) {
          // Spec: format() with no argument formats "now"; anything else is
          // coerced through the Date constructor (a Date, a number, a
          // parseable string), and an invalid date formats as "Invalid Date".
          var t;
          try {
            t = (date === undefined) ? Date.now()
              : (date instanceof Date ? date.getTime() : new Date(date).getTime());
          } catch (e) { t = NaN; }
          if (!isFinite(t)) return 'Invalid Date';
          return formatAt(self, t);
        }, '', 1);
        try { fmtOf.set(self, f); } catch (e) {}
        return f;
      }, 'get format', 0);
      def(P, 'format', { get: getFormat, enumerable: false, configurable: true });
    }
    return W;
  }
  function wrapNumberFormat(NF, nativeIcu) {
    if (!NF || isWrapped(NF)) return NF;
    markWrapped(NF);
    var blind = nativeIcu ? false : numberBlind(NF);
    var W = function NumberFormat(locales, options) {
      var l = locales;
      if (l === undefined || l === null) {
        var pl = personaLocale();
        if (pl) l = pl;
      }
      return new NF(l, options);
    };
    native(W, 'NumberFormat', 0);
    markWrapped(W);
    W.prototype = NF.prototype;
    try { if (typeof NF.supportedLocalesOf === 'function') W.supportedLocalesOf = NF.supportedLocalesOf; } catch (e) {}
    try { if (NF.prototype) def(NF.prototype, 'constructor', { value: W, writable: true, enumerable: false, configurable: true }); } catch (e) {}
    tagProto(NF.prototype, 'Intl.NumberFormat');
    if (!nativeIcu) wrapResolvedLocale(NF.prototype);
    if (blind) {
      var P = NF.prototype;
      var origFormat = P.format;
      var origResolved = P.resolvedOptions;
      var fn = native(function (v) {
        var opts = null, loc = null;
        try { opts = origResolved.call(this); loc = opts && opts.locale; } catch (e) {}
        try { return formatNumberLocale(v, loc || personaLocale() || 'en-US', opts || {}); }
        catch (e) { return origFormat ? String(origFormat.call(this, v)) : String(v); }
      }, 'format', 1);
      def(P, 'format', { value: fn, writable: true, enumerable: false, configurable: true });
    }
    return W;
  }
  function wrapListFormat(LF) {
    if (!LF || isWrapped(LF)) return LF;
    markWrapped(LF);
    var W = function ListFormat(locales, options) {
      if (!new.target) throw new TypeError_("Constructor Intl.ListFormat requires 'new'");
      var l = locales;
      if (l === undefined || l === null) {
        var pl = personaLocale();
        if (pl) l = pl;
      }
      return new LF(l, options);
    };
    native(W, 'ListFormat', 0);
    markWrapped(W);
    W.prototype = LF.prototype;
    try { if (typeof LF.supportedLocalesOf === 'function') W.supportedLocalesOf = LF.supportedLocalesOf; } catch (e) {}
    try { if (LF.prototype) def(LF.prototype, 'constructor', { value: W, writable: true, enumerable: false, configurable: true }); } catch (e) {}
    tagProto(LF.prototype, 'Intl.ListFormat');
    wrapResolvedLocale(LF.prototype);
    var P = LF.prototype;
    var origFormat = P.format;
    var origResolved = P.resolvedOptions;
    var fn = native(function (items) {
      var opts = null, loc = null;
      try { opts = origResolved.call(this); loc = opts && opts.locale; } catch (e) {}
      try {
        var arr = [];
        if (items) { for (var i = 0; i < items.length; i++) arr.push(items[i]); }
        return formatListLocale(arr, loc || personaLocale() || 'en-US', opts || {});
      } catch (e) { return origFormat ? String(origFormat.call(this, items)) : ''; }
    }, 'format', 1);
    def(P, 'format', { value: fn, writable: true, enumerable: false, configurable: true });
    return W;
  }
  function wrapAll(I) {
    if (!I || typeof I !== 'object') return;
    // One detection drives the whole pass: a real ICU already formats every
    // locale, minimises resolved locales and throws on a missing `new`, so
    // only the persona zone/locale *injection* is needed there. A shim needs
    // the full set.
    var nativeIcu = typeof I.DateTimeFormat === 'function' ? intlIsNative(I.DateTimeFormat) : false;
    try {
      if (typeof I.DateTimeFormat === 'function') I.DateTimeFormat = wrapDateTimeFormat(I.DateTimeFormat, nativeIcu);
    } catch (e) {}
    try {
      if (typeof I.NumberFormat === 'function') I.NumberFormat = wrapNumberFormat(I.NumberFormat, nativeIcu);
    } catch (e) {}
    if (nativeIcu) return;
    try { if (typeof I.ListFormat === 'function') I.ListFormat = wrapListFormat(I.ListFormat); } catch (e) {}
    try { if (typeof I.Collator === 'function') I.Collator = wrapResolvedOnly(I.Collator, 'Collator'); } catch (e) {}
    try { if (typeof I.PluralRules === 'function') I.PluralRules = wrapResolvedOnly(I.PluralRules, 'PluralRules'); } catch (e) {}
    try {
      if (typeof I.RelativeTimeFormat === 'function') I.RelativeTimeFormat = wrapResolvedOnly(I.RelativeTimeFormat, 'RelativeTimeFormat');
    } catch (e) {}
  }
  function intlFixup() {
    var d = null;
    try { d = getOPD_(G, 'Intl'); } catch (e) { return; }
    if (!d) return;
    if (typeof d.get === 'function') {
      // The fp prelude installs `Intl` through a lazy accessor. Do NOT force
      // it here: the moment of installation decides whether the fingerprint
      // layer runs its full surface-shape pass or the incremental one, and
      // that ordering is observable (W420A extraction-vs-full identity). Wrap
      // the getter instead, so the first page access installs exactly as it
      // would have, and the value is wrapped once, right then.
      var origGet = d.get;
      if (isWrapped(origGet)) return;
      markWrapped(origGet);
      var wrappedGet = native(function () {
        var v = origGet.call(this);
        try { wrapAll(v); } catch (e) {}
        // Termination guard: if the installer left this accessor in place,
        // pin the (now wrapped) value as a data property, exactly like a lazy
        // installer would, so no access can recurse.
        var nd = null;
        try { nd = getOPD_(G, 'Intl'); } catch (e) {}
        if (nd && nd.get === wrappedGet) {
          def(G, 'Intl', { value: v, writable: true, enumerable: nd.enumerable, configurable: true });
        }
        return v;
      }, 'get Intl', 0);
      def(G, 'Intl', { get: wrappedGet, set: d.set, enumerable: d.enumerable, configurable: true });
      return;
    }
    if (d.value && typeof d.value === 'object') wrapAll(d.value);
  }
  // KYVELIX-W767A: backstop for the global-name guard above. A hook that was
  // published by name before the guard existed (or by a path that bypasses
  // `Object.defineProperty`) is moved into the registry and removed from the
  // global object and the Window prototype layer. On an engine where the
  // publication is non-configurable the removal cannot succeed — record the
  // leftover in `INT.__kyHookLeaks` so a test/gate sees the leak instead of
  // a silent pass (the guard prevents it on every path this engine controls).
  function hookBackstop() {
    var leaks = null;
    for (var i = 0; i < HIDDEN_LIST.length; i++) {
      var n = HIDDEN_LIST[i];
      var present = false;
      try { present = (n in G); } catch (e) {}
      if (!present) continue;
      var v;
      try { v = G[n]; } catch (e) {}
      if (typeof v === 'function' && typeof INT[n] !== 'function') INT[n] = v;
      try { delete G[n]; } catch (e) {}
      var p = null;
      try { p = getProto_(G); } catch (e) {}
      if (p !== null && p !== Object.prototype) { try { delete p[n]; } catch (e) {} }
      try { if (n in G) (leaks || (leaks = [])).push(n); } catch (e) {}
    }
    if (leaks !== null) INT.__kyHookLeaks = leaks;
    else { try { delete INT.__kyHookLeaks; } catch (e) {} }
  }
  hide(INT, '__kyEngineFixups', native(function __kyEngineFixups() {
    try { intlFixup(); } catch (e) {}
    try { hookBackstop(); } catch (e) {}
  }, '__kyEngineFixups', 0));
  try { intlFixup(); } catch (e) {}
  try { hookBackstop(); } catch (e) {}
})();
