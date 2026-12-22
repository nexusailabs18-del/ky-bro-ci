//! KYVELIX-W82C — engine conformance shims for the vendored QuickJS-NG 0.10.1.
//!
//! Installed once per context in [`crate::runtime::Runtime::new_context`],
//! before any consumer prelude (CDP dom-prelude, worker prelude, test262
//! runner prelude) runs, so every QuickJS context in the process — CDP
//! targets, workers, and the test262 runner alike — sees the same patched
//! builtins.
//!
//! Three engine gaps are patched (all wrapped in IIFEs, so no globals leak;
//! intrinsics are captured in closure locals so page scripts cannot
//! retarget them):
//!
//! - **KYVELIX-W82C-A — Iterator helpers** (ES2026 close semantics): the C
//!   implementation in `js_iterator_helper_next` calls `IteratorClose` on
//!   *every* abrupt completion — including an abrupt `IteratorStepValue`
//!   (throwing `next()` / `done` / `value` getter / non-object result),
//!   which per spec must propagate **without** closing — and it does not
//!   latch the helper into the completed state after an abrupt completion.
//!   `Iterator.prototype.{drop,filter,flatMap,map,take}` are replaced with
//!   spec-exact JS closures and `%IteratorHelperPrototype%.{next,return}`
//!   with generic JS implementations (state in a WeakMap, so helper objects
//!   keep their native prototype and have no own properties). The immediate
//!   consumers `{every,some,find,forEach,reduce}` are replaced as well,
//!   including close-on-argument-validation-failure and the take/drop
//!   limit range checks.
//! - **KYVELIX-W82C-B — `Date.prototype.set*`**: a non-finite argument must
//!   set `[[DateValue]]` to NaN (MakeDay/MakeTime/MakeDate → NaN →
//!   TimeClip(NaN)); the C `set_date_field` returns NaN but keeps the old
//!   time. The 14 setters are wrapped: brand-check via `getTime`, coerce the
//!   declared arguments with `ToNumber` (once — no double `valueOf`), and
//!   route any non-finite argument through `setTime(NaN)`.
//! - **KYVELIX-W82C-C — `DataView.prototype.byteLength/byteOffset`**: per
//!   `IsViewOutOfBounds` the getters return `+0` for a detached buffer or a
//!   view pushed out of bounds by a resizable-buffer shrink; the C getters
//!   throw a TypeError instead. The getters are wrapped: brand-check via
//!   the `buffer` getter (which never throws for detached/OOB), then the
//!   native getter, mapping its TypeError to `0`.
//! - **KYVELIX-W105A — `Function.prototype` surface** (the jsrt-owned
//!   leakers reported by KYVELIX-W99A §4.3/§4.4): QuickJS's three extra
//!   own accessors (`fileName`/`lineNumber`/`columnNumber`) are removed so
//!   the own-key set matches V8, and `Function.prototype.toString` is
//!   overridden so (a) every function this file installs reports V8's
//!   native-code form instead of its raw JS source — the six
//!   `Date.prototype.set*` leakers — and (b) a real native is serialised
//!   on one line like V8 instead of QuickJS's multi-line form. The
//!   override is installed at context creation, i.e. *below* every
//!   consumer prelude (cdp dom-prelude, fp prelude, worker prelude), so
//!   those keep ownership of the method and delegate here for anything
//!   they do not recognise.

pub(crate) const ENGINE_SHIMS_JS: &str = r#"// KYVELIX-W82C engine conformance shims (vendored QuickJS-NG 0.10.1 gaps).
// Installed per-context at creation; IIFE-wrapped so no globals leak.
// Strict mode: `this` must reach the shims verbatim (e.g. map.call(null)
// must see null, not the boxed global) and callbacks are invoked with an
// explicit undefined receiver.
(function () {
  'use strict';
  var Object_ = Object;
  var TypeError_ = TypeError;
  var RangeError_ = RangeError;
  var WeakMap_ = WeakMap;
  var Symbol_ = Symbol;
  var Number_ = Number;
  var isFinite_ = isFinite;
  var isNaN_ = isNaN;
  var Math_ = Math;
  var defineProperty_ = Object.defineProperty;
  var getOPD_ = Object.getOwnPropertyDescriptor;
  var getProto_ = Object.getPrototypeOf;
  var create_ = Object.create;
  var apply_ = Function.prototype.apply;
  // KYVELIX-W105A: every function this file installs is registered here so
  // the `Function.prototype.toString` override below serialises it in V8's
  // native-code form instead of leaking its JS source. A WeakMap keeps the
  // registry unenumerable and lets an uninstalled shim be collected.
  var nativeMask_ = new WeakMap_();

  function isObject(v) {
    return v !== null && (typeof v === 'object' || typeof v === 'function');
  }

  // Native builtin methods are non-constructible and have no `prototype`
  // own property. Mirror that with a method-shorthand wrapper: method
  // functions are genuinely non-constructible (a Proxy construct trap is
  // not enough here — this engine's Reflect.construct with a proxy
  // newTarget bypasses the trap, so isConstructor() would still be true).
  function nonConstructible(fn, name, length) {
    var holder = {
      m() { return apply_.call(fn, this, arguments); }
    };
    var m = holder.m;
    if (name !== undefined) {
      defineProperty_(m, 'name', { value: name, writable: false, enumerable: false, configurable: true });
    }
    if (length !== undefined) {
      defineProperty_(m, 'length', { value: length, writable: false, enumerable: false, configurable: true });
    }
    // KYVELIX-W105A: report as native code, not as this wrapper's source.
    nativeMask_.set(m, name === undefined ? '' : name);
    return m;
  }

  // ------------------------------------------------------------------
  // KYVELIX-W105A: Function.prototype surface. Two QuickJS-only tells,
  // both reported by KYVELIX-W99A §4.3/§4.4:
  //
  //  1. QuickJS gives `Function.prototype` three extra own accessors —
  //     `fileName`/`lineNumber`/`columnNumber` (quickjs.c:39414-39417,
  //     legacy SpiderMonkey-era debug accessors). V8/Chrome has none of
  //     them, so `Object.getOwnPropertyNames(Function.prototype)` leaks
  //     the engine to any linter that diffs the key set. They are
  //     configurable, have no consumer inside the engine (the only
  //     reference in quickjs.c is their own definition), and deleting
  //     them leaves stack traces, `new Function`, bound functions and
  //     the strict-mode caller/arguments poison pills untouched.
  //
  //  2. QuickJS serialises a native function as
  //         function sin() {
  //             [native code]
  //         }
  //     (newline + 4-space indent, quickjs.c:39389) where V8/Chrome emits
  //     one line:
  //         function sin() { [native code] }
  //     — and every JS-source function installed by THIS file (the six
  //     `Date.prototype.set*` leakers, the iterator helpers, the DataView
  //     getters) reports its own source instead. Both are closed by
  //     overriding `toString`: functions registered in `nativeMask_`
  //     report the native form, a real native is re-serialised on one
  //     line, and everything else (user source) is delegated VERBATIM to
  //     the original, so no other observable behaviour changes.
  //
  // The override is installed here, at context creation, i.e. BELOW every
  // consumer prelude (cdp dom-prelude, fp prelude, worker prelude). Those
  // keep ownership of the method and delegate here for anything they do
  // not recognise, so this is the base layer of that chain, not a
  // competitor for it.
  (function () {
    var FunctionProto = Function.prototype;
    if (!isObject(FunctionProto)) return;

    delete FunctionProto.fileName;
    delete FunctionProto.lineNumber;
    delete FunctionProto.columnNumber;

    var origToString = FunctionProto.toString;
    if (typeof origToString !== 'function') return;

    // QuickJS's native serialisation is a literal suffix, so matching it
    // exactly cannot be spoofed by a user function whose source merely
    // mentions "[native code]" (a bare `[native code]` statement is not
    // even valid JS, and any comment/string form differs in indentation
    // or in what follows the line).
    var NATIVE_SUFFIX = '() {\n    [native code]\n}';

    // V8 reports a bound native as anonymous: `bound ` only ever prefixes
    // a bound function's `name`, never a real builtin's.
    function reportedName(fn, fallback) {
      var n = fallback;
      try {
        if (typeof fn.name === 'string' && fn.name !== '') n = fn.name;
      } catch (e) { /* exotic receiver: keep the registered name */ }
      return n.indexOf('bound ') === 0 ? '' : n;
    }

    // Named `toString` on purpose: the shim's own `name` is what
    // `reportedName` reports, and Chrome's builtin is named `toString`.
    function toString() {
      var registered = nativeMask_.get(this);
      if (registered !== undefined) {
        return 'function ' + reportedName(this, registered) + '() { [native code] }';
      }
      var src = origToString.call(this);
      // User-defined function: the real source, untouched.
      if (src.indexOf(NATIVE_SUFFIX) < 0) return src;
      // Rebuild V8's one-line native form, preserving the async/generator
      // prefix QuickJS reports.
      var prefix = 'function';
      if (/^\s*async\s+function/.test(src)) prefix = 'async function';
      if (/function\s*\*/.test(src)) prefix = (prefix === 'async function' ? 'async function*' : 'function*');
      return prefix + ' ' + reportedName(this, '') + '() { [native code] }';
    }
    // The override is itself a JS function, so it must be registered too:
    // `Function.prototype.toString.call(Function.prototype.toString)`
    // has to report native code, not this shim's source.
    nativeMask_.set(toString, 'toString');

    defineProperty_(FunctionProto, 'toString', {
      value: toString,
      writable: true,
      enumerable: false,
      configurable: true
    });
  })();

  // ------------------------------------------------------------------
  // KYVELIX-W82C-A: Iterator helpers (ES2026 iterator-helpers semantics).
  // Abrupt IteratorStepValue propagates WITHOUT IteratorClose; abrupt
  // callback completions go through IfAbruptCloseIterator; the helper
  // latches completed after any abrupt completion.
  (function () {
    var IteratorProto = Iterator.prototype;
    if (!isObject(IteratorProto)) return;
    if (typeof IteratorProto.map !== 'function') return;

    var DONE = {};                    // ~done~ sentinel
    var RETC = { t: false, ret: true }; // ReturnCompletion marker
    var states = new WeakMap_();      // helper object -> state record

    function getMethod(obj, key) {
      var m = obj[key];
      if (m === undefined || m === null) return undefined;
      if (typeof m !== 'function') throw new TypeError_('iterator method is not callable');
      return m;
    }
    function throwC(v) { return { t: true, v: v }; }
    function normC() { return { t: false, ret: false }; }

    // IteratorStep: DONE or the (object) iterator result.
    function iteratorStep(rec) {
      var result = rec.nextMethod.call(rec.iterator);
      if (!isObject(result)) throw new TypeError_('Iterator result is not an object');
      if (result.done) { rec.done = true; return DONE; }
      return result;
    }
    // IteratorStepValue: DONE or the value. Abrupt completions propagate
    // as-is (the caller decides whether to close).
    function iteratorStepValue(rec) {
      var result = iteratorStep(rec);
      if (result === DONE) return DONE;
      var value;
      try { value = result.value; }
      catch (e) { rec.done = true; throw e; }
      return value;
    }
    // IteratorClose(rec, completion) -> completion record.
    function iteratorClose(rec, c) {
      var inner = null;
      var ret;
      try { ret = getMethod(rec.iterator, 'return'); }
      catch (e) { inner = throwC(e); }
      if (inner === null) {
        if (ret === undefined) return c;
        try { inner = { t: false, v: ret.call(rec.iterator) }; }
        catch (e) { inner = throwC(e); }
      }
      if (c.t) return c; // throw completion: the original error wins
      if (inner.t) return inner;
      if (!isObject(inner.v)) return throwC(new TypeError_('Iterator return result is not an object'));
      return c;
    }
    // IfAbruptCloseIterator(throwC(e), rec), then rethrow e.
    function closeThrow(rec, e) { iteratorClose(rec, throwC(e)); throw e; }

    // GetIteratorDirect (current spec does not reject a missing `next`
    // here; the TypeError surfaces on the first step).
    function getIteratorDirect(obj) {
      return { iterator: obj, nextMethod: obj.next, done: false };
    }
    // Placeholder record used for close-on-validation-failure (its
    // [[NextMethod]] is undefined, so `next` is never read).
    function placeholder(obj) {
      return { iterator: obj, nextMethod: undefined, done: false };
    }
    // GetIteratorFlattenable(obj, reject-primitives).
    function getIteratorFlattenable(obj) {
      if (!isObject(obj)) throw new TypeError_('flatMap mapper result is not an object');
      var method = getMethod(obj, Symbol_.iterator);
      var iter;
      if (method === undefined) {
        iter = obj;
      } else {
        iter = method.call(obj);
        if (!isObject(iter)) throw new TypeError_('Iterator is not an object');
      }
      return getIteratorDirect(iter);
    }

    // Capture the native %IteratorHelperPrototype% before patching so
    // helper objects keep their exact prototype (and @@toStringTag).
    var helperProto = getProto_(IteratorProto.map.call(
      { next: function () { return { done: true, value: undefined }; } },
      function (x) { return x; }
    ));

    function makeHelper(st) {
      var h = create_(helperProto);
      states.set(h, st);
      return h;
    }
    function helperNext() {
      var st = states.get(this);
      if (st === undefined) throw new TypeError_('%IteratorHelperPrototype%.next called on incompatible receiver');
      if (st.executing) throw new TypeError_('Iterator helper is already executing');
      if (st.completed) return { value: undefined, done: true };
      st.executing = true;
      var out;
      try { out = st.step(st); }
      catch (e) { st.executing = false; st.completed = true; throw e; }
      st.executing = false;
      if (out.done) st.completed = true;
      return { value: out.value, done: out.done };
    }
    function helperReturn() {
      var st = states.get(this);
      if (st === undefined) throw new TypeError_('%IteratorHelperPrototype%.return called on incompatible receiver');
      if (st.executing) throw new TypeError_('Iterator helper is already executing');
      if (st.completed) return { value: undefined, done: true };
      st.completed = true;
      // IteratorCloseAll([[UnderlyingIterators]], ReturnCompletion) —
      // reverse list order (flatMap: inner first, then outer).
      var c = RETC;
      for (var i = st.underlying.length - 1; i >= 0; i--) {
        c = iteratorClose(st.underlying[i], c);
        if (c.t) throw c.v;
      }
      return { value: undefined, done: true };
    }

    function stepMap(st) {
      var it = st.underlying[0];
      var value = iteratorStepValue(it); // abrupt: propagate, NO close
      if (value === DONE) return { done: true, value: undefined };
      var f = st.func; // plain call: Call(mapperFn, undefined, ...) — no `st` receiver
      var mapped;
      try { mapped = f(value, st.count); }
      catch (e) { closeThrow(it, e); } // IfAbruptCloseIterator
      st.count++;
      return { done: false, value: mapped };
    }
    function stepFilter(st) {
      var it = st.underlying[0];
      for (;;) {
        var value = iteratorStepValue(it);
        if (value === DONE) return { done: true, value: undefined };
        var f = st.func;
        var selected;
        try { selected = f(value, st.count); }
        catch (e) { closeThrow(it, e); }
        st.count++;
        if (selected) return { done: false, value: value };
      }
    }
    function stepDrop(st) {
      var it = st.underlying[0];
      while (st.count > 0) {
        st.count--;
        if (iteratorStep(it) === DONE) return { done: true, value: undefined };
      }
      var value = iteratorStepValue(it);
      if (value === DONE) return { done: true, value: undefined };
      return { done: false, value: value };
    }
    function stepTake(st) {
      var it = st.underlying[0];
      if (st.count === 0) {
        var c = iteratorClose(it, RETC); // limit reached: close underlying
        if (c.t) throw c.v;
        return { done: true, value: undefined };
      }
      st.count--;
      var value = iteratorStepValue(it);
      if (value === DONE) return { done: true, value: undefined };
      return { done: false, value: value };
    }
    function stepFlatMap(st) {
      var outer = st.underlying[0];
      for (;;) {
        if (st.inner === null) {
          var value = iteratorStepValue(outer); // abrupt: propagate, NO close
          if (value === DONE) return { done: true, value: undefined };
          var mapped;
          var f = st.func;
          try { mapped = f(value, st.count); }
          catch (e) { closeThrow(outer, e); }
          var innerRec;
          try { innerRec = getIteratorFlattenable(mapped); }
          catch (e) { closeThrow(outer, e); }
          st.inner = innerRec;
          st.underlying = [outer, innerRec];
        }
        var innerValue;
        try { innerValue = iteratorStepValue(st.inner); }
        catch (e) { closeThrow(outer, e); } // closes OUTER only, never inner
        if (innerValue === DONE) {
          st.inner = null;
          st.underlying = [outer];
          st.count++;
          continue;
        }
        return { done: false, value: innerValue };
      }
    }

    function checkObj(obj) {
      if (!isObject(obj)) throw new TypeError_('Iterator method called on a non-object value');
    }
    function validateCallable(obj, fn, what) {
      if (typeof fn !== 'function') {
        var e = new TypeError_(what + ' is not callable');
        iteratorClose(placeholder(obj), throwC(e)); // close underlying, then throw
        throw e;
      }
    }
    function validateLimit(obj, limit) {
      var ph = placeholder(obj);
      var num;
      try { num = Number_(limit); } // ToNumber BEFORE reading `next`
      catch (e) { iteratorClose(ph, throwC(e)); throw e; }
      function rangeErr() {
        var e = new RangeError_('Invalid limit');
        iteratorClose(ph, throwC(e));
        throw e;
      }
      if (isNaN_(num)) rangeErr();
      if (isFinite_(num) && num > 9007199254740991) rangeErr();
      var intLimit = Math_.trunc(num); // ToIntegerOrInfinity
      if (intLimit < 0) rangeErr();
      return intLimit;
    }

    function iterMap(mapperFn) {
      checkObj(this);
      validateCallable(this, mapperFn, 'mapper');
      var it = getIteratorDirect(this);
      return makeHelper({ step: stepMap, func: mapperFn, count: 0, underlying: [it], inner: null, completed: false, executing: false });
    }
    function iterFilter(predicate) {
      checkObj(this);
      validateCallable(this, predicate, 'predicate');
      var it = getIteratorDirect(this);
      return makeHelper({ step: stepFilter, func: predicate, count: 0, underlying: [it], inner: null, completed: false, executing: false });
    }
    function iterFlatMap(mapperFn) {
      checkObj(this);
      validateCallable(this, mapperFn, 'mapper');
      var it = getIteratorDirect(this);
      return makeHelper({ step: stepFlatMap, func: mapperFn, count: 0, underlying: [it], inner: null, completed: false, executing: false });
    }
    function iterDrop(limit) {
      checkObj(this);
      var intLimit = validateLimit(this, limit);
      var it = getIteratorDirect(this);
      return makeHelper({ step: stepDrop, count: intLimit, underlying: [it], inner: null, completed: false, executing: false });
    }
    function iterTake(limit) {
      checkObj(this);
      var intLimit = validateLimit(this, limit);
      var it = getIteratorDirect(this);
      return makeHelper({ step: stepTake, count: intLimit, underlying: [it], inner: null, completed: false, executing: false });
    }
    function iterEvery(predicate) {
      checkObj(this);
      validateCallable(this, predicate, 'predicate');
      var it = getIteratorDirect(this);
      var counter = 0;
      for (;;) {
        var value = iteratorStepValue(it);
        if (value === DONE) return true;
        var result;
        try { result = predicate(value, counter); }
        catch (e) { closeThrow(it, e); }
        if (!result) {
          var c = iteratorClose(it, normC());
          if (c.t) throw c.v;
          return false;
        }
        counter++;
      }
    }
    function iterSome(predicate) {
      checkObj(this);
      validateCallable(this, predicate, 'predicate');
      var it = getIteratorDirect(this);
      var counter = 0;
      for (;;) {
        var value = iteratorStepValue(it);
        if (value === DONE) return false;
        var result;
        try { result = predicate(value, counter); }
        catch (e) { closeThrow(it, e); }
        if (result) {
          var c = iteratorClose(it, normC());
          if (c.t) throw c.v;
          return true;
        }
        counter++;
      }
    }
    function iterFind(predicate) {
      checkObj(this);
      validateCallable(this, predicate, 'predicate');
      var it = getIteratorDirect(this);
      var counter = 0;
      for (;;) {
        var value = iteratorStepValue(it);
        if (value === DONE) return undefined;
        var result;
        try { result = predicate(value, counter); }
        catch (e) { closeThrow(it, e); }
        if (result) {
          var c = iteratorClose(it, normC());
          if (c.t) throw c.v;
          return value;
        }
        counter++;
      }
    }
    function iterForEach(procedure) {
      checkObj(this);
      validateCallable(this, procedure, 'procedure');
      var it = getIteratorDirect(this);
      var counter = 0;
      for (;;) {
        var value = iteratorStepValue(it);
        if (value === DONE) return undefined;
        try { procedure(value, counter); }
        catch (e) { closeThrow(it, e); }
        counter++;
      }
    }
    function iterReduce(reducer) {
      checkObj(this);
      validateCallable(this, reducer, 'reducer');
      var it = getIteratorDirect(this);
      var accumulator, counter;
      if (arguments.length < 2) {
        accumulator = iteratorStepValue(it); // abrupt: propagate, NO close
        if (accumulator === DONE) throw new TypeError_('Reduce of empty iterator with no initial value');
        counter = 1;
      } else {
        accumulator = arguments[1];
        counter = 0;
      }
      for (;;) {
        var value = iteratorStepValue(it);
        if (value === DONE) return accumulator;
        var result;
        try { result = reducer(accumulator, value, counter); }
        catch (e) { closeThrow(it, e); }
        accumulator = result;
        counter++;
      }
    }

    function replaceDataProp(obj, name, fn, length) {
      var desc = getOPD_(obj, name);
      if (!desc || typeof desc.value !== 'function') return;
      defineProperty_(obj, name, { value: nonConstructible(fn, name, length), writable: desc.writable, enumerable: desc.enumerable, configurable: desc.configurable });
    }
    replaceDataProp(IteratorProto, 'map', iterMap, 1);
    replaceDataProp(IteratorProto, 'filter', iterFilter, 1);
    replaceDataProp(IteratorProto, 'flatMap', iterFlatMap, 1);
    replaceDataProp(IteratorProto, 'drop', iterDrop, 1);
    replaceDataProp(IteratorProto, 'take', iterTake, 1);
    replaceDataProp(IteratorProto, 'every', iterEvery, 1);
    replaceDataProp(IteratorProto, 'some', iterSome, 1);
    replaceDataProp(IteratorProto, 'find', iterFind, 1);
    replaceDataProp(IteratorProto, 'forEach', iterForEach, 1);
    replaceDataProp(IteratorProto, 'reduce', iterReduce, 1);
    replaceDataProp(helperProto, 'next', helperNext, 0);
    replaceDataProp(helperProto, 'return', helperReturn, 0);
  })();

  // ------------------------------------------------------------------
  // KYVELIX-W82C-B: Date.prototype.set* — a non-finite argument must set
  // [[DateValue]] to NaN (the C set_date_field returns NaN but keeps the
  // old time value).
  (function () {
    var DateProto = Date.prototype;
    if (!isObject(DateProto)) return;
    var getTimeDesc = getOPD_(DateProto, 'getTime');
    var setTimeDesc = getOPD_(DateProto, 'setTime');
    if (!getTimeDesc || !setTimeDesc) return;
    var getTime = getTimeDesc.value;
    var setTime = setTimeDesc.value;
    var names = ['setDate', 'setFullYear', 'setHours', 'setMilliseconds',
                 'setMinutes', 'setMonth', 'setSeconds',
                 'setUTCDate', 'setUTCFullYear', 'setUTCHours', 'setUTCMilliseconds',
                 'setUTCMinutes', 'setUTCMonth', 'setUTCSeconds'];
    for (var i = 0; i < names.length; i++) {
      (function (name) {
        var desc = getOPD_(DateProto, name);
        if (!desc || typeof desc.value !== 'function') return;
        var native = desc.value;
        var arity = native.length;
        // setFullYear/setUTCFullYear are the only setters that map a NaN
        // [[DateValue]] to +0 instead of returning NaN.
        var nanToZero = name === 'setFullYear' || name === 'setUTCFullYear';
        var shim = function () {
          // Spec order: RequireInternalSlot, then capture tv = [[DateValue]]
          // BEFORE ToNumber of the arguments — a valueOf that mutates
          // `this` must not affect the computation.
          var tv = getTime.call(this); // TypeError for non-Date
          var n = arguments.length;
          var coerced = new Array(n);
          var limit = n < arity ? n : arity;
          var nonFinite = false;
          for (var j = 0; j < limit; j++) {
            var v = Number_(arguments[j]); // ToNumber — abrupt propagates, no mutation
            if (!isFinite_(v)) nonFinite = true;
            coerced[j] = v; // already a Number: native ToNumber is the identity
          }
          for (var j2 = limit; j2 < n; j2++) coerced[j2] = arguments[j2]; // extras never coerced
          if (nonFinite) {
            // MakeDay/MakeTime/MakeDate yield NaN -> TimeClip(NaN) = NaN:
            // set [[DateValue]] to NaN and return NaN.
            return setTime.call(this, NaN);
          }
          if (isNaN_(tv)) {
            if (nanToZero) {
              setTime.call(this, 0); // tv := +0; native computes from the epoch
              return native.apply(this, coerced);
            }
            return NaN; // captured tv is NaN -> return NaN, no mutation
          }
          setTime.call(this, tv); // restore captured tv (valueOf may have mutated `this`)
          return native.apply(this, coerced);
        };
        defineProperty_(DateProto, name, { value: nonConstructible(shim, name, arity), writable: desc.writable, enumerable: desc.enumerable, configurable: desc.configurable });
      })(names[i]);
    }
  })();

  // ------------------------------------------------------------------
  // KYVELIX-W82C-C: DataView byteLength/byteOffset getters — IsViewOutOfBounds
  // (detached buffer, or resizable buffer shrunk beneath the view) returns
  // +0 instead of throwing.
  (function () {
    var DVProto = DataView.prototype;
    if (!isObject(DVProto)) return;
    var bufDesc = getOPD_(DVProto, 'buffer');
    if (!bufDesc || typeof bufDesc.get !== 'function') return;
    var getBuffer = bufDesc.get; // brand check only; never throws for detached/OOB
    function shimmedGetter(native, name) {
      function getter() {
        getBuffer.call(this); // RequireInternalSlot([[DataView]]): TypeError for non-DataView
        try {
          return native.call(this);
        } catch (e) {
          if (e instanceof TypeError_) return 0; // detached / out-of-bounds -> +0
          throw e;
        }
      }
      // KYVELIX-W105A: routed through `nonConstructible` so the getter has
      // no own `prototype`, is not constructible, and reports native code
      // — a plain `function` declaration would leak all three.
      return nonConstructible(getter, 'get ' + name, 0);
    }
    var bl = getOPD_(DVProto, 'byteLength');
    var bo = getOPD_(DVProto, 'byteOffset');
    if (bl && typeof bl.get === 'function') {
      defineProperty_(DVProto, 'byteLength', { get: shimmedGetter(bl.get, 'byteLength'), set: bl.set, enumerable: bl.enumerable, configurable: bl.configurable });
    }
    if (bo && typeof bo.get === 'function') {
      defineProperty_(DVProto, 'byteOffset', { get: shimmedGetter(bo.get, 'byteOffset'), set: bo.set, enumerable: bo.enumerable, configurable: bo.configurable });
    }
  })();
})();
"#;
