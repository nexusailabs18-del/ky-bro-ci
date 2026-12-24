//! KYVELIX-W755A — engine-level web-surface extras: a real epoch
//! `performance.timeOrigin`, the full `console` surface, persona-consistent
//! `Intl`, and (JSC) a heap instrument that reports real bytes.
//!
//! The extras are installed at context creation by BOTH backends
//! (`crates/jsrt/src/engine_extras.js`), so these tests drive a bare
//! `Runtime`/`Context` — no cdp prelude, no fp prelude — exactly the way a
//! standalone jsrt consumer (testkit, test262, worker realm) sees the world.
//!
//! QuickJS assertions run in the default build. The JSC ones are gated on
//! `backend-jsc` (the CI matrix runs `cargo test -p jsrt` with default
//! features; the JSC arm is additionally exercised end-to-end by the artifact
//! probes and by `KYVELIX_MEM_DEBUG=1` `js_heap=` lines).

use jsrt::{Context, Runtime};

fn rt_ctx() -> (Runtime, Context) {
    let rt = Runtime::new().expect("runtime");
    let ctx = rt.new_context().expect("context");
    (rt, ctx)
}

fn eval_str(ctx: &mut Context, code: &str) -> String {
    let r = ctx
        .eval(code, "w755a.js")
        .result
        .expect("eval should succeed");
    let v = r.value.unwrap_or(serde_json::Value::Null);
    match v {
        serde_json::Value::String(s) => s,
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// 1. performance.timeOrigin — W750A HIGH #4
// ---------------------------------------------------------------------------

#[test]
fn w755a_performance_time_origin_is_epoch_not_boot_ticks() {
    let (_rt, mut ctx) = rt_ctx();
    // The tell W750A measured: Date.now() - (timeOrigin + now()) was
    // 1,797,475,652,170 ms because quickjs-ng seeds timeOrigin with
    // CLOCK_MONOTONIC ms since boot (594,925,756.17 = 1970-01-07).
    let delta = eval_str(
        &mut ctx,
        "(function(){var d = Date.now() - (performance.timeOrigin + performance.now()); \
          return String(Math.round(d));})()",
    );
    let delta: f64 = delta.parse().expect("delta is numeric");
    assert!(
        delta.abs() < 5_000.0,
        "performance.timeOrigin must be a real epoch: delta was {delta} ms"
    );
    let origin = eval_str(&mut ctx, "String(performance.timeOrigin)");
    let origin: f64 = origin.parse().expect("timeOrigin numeric");
    // 2020-01-01 .. 2100-01-01 in ms: an epoch, not 1970-01-07.
    assert!(
        (1_577_836_800_000.0..4_102_444_800_000.0).contains(&origin),
        "timeOrigin {origin} is not an epoch millisecond value"
    );
    // Chrome reports a fractional timeOrigin (sub-ms clock); a boot-tick
    // integer is itself a tell.
    assert_eq!(
        eval_str(&mut ctx, "String(Number.isInteger(performance.timeOrigin))"),
        "false",
        "timeOrigin should carry a sub-millisecond component"
    );
}

#[test]
fn w755a_performance_now_is_monotonic_and_named_like_chrome() {
    let (_rt, mut ctx) = rt_ctx();
    assert_eq!(
        eval_str(
            &mut ctx,
            "(function(){var a=[];for(var i=0;i<2000;i++)a.push(performance.now());\
              var bad=0;for(var j=1;j<a.length;j++){if(a[j]<a[j-1])bad++;}\
              return String(bad);})()"
        ),
        "0",
        "performance.now() must never go backwards"
    );
    assert_eq!(eval_str(&mut ctx, "performance.now.name"), "now");
    assert_eq!(
        eval_str(
            &mut ctx,
            "(function(){try{return Object.getOwnPropertyDescriptor(performance,'timeOrigin').get.name}\
              catch(e){return 'ERR'}})()"
        ),
        "get timeOrigin"
    );
    // Chrome's `performance` is a Performance instance (W750A item 17).
    assert_eq!(
        eval_str(&mut ctx, "Object.prototype.toString.call(performance)"),
        "[object Performance]"
    );
    // 0.1 ms-class resolution (a 1 ms integer clock is the JSC tell, W750A
    // item 17; QuickJS keeps its native hrtime).
    assert_eq!(
        eval_str(
            &mut ctx,
            "(function(){var md=Infinity,a=[];for(var i=0;i<500;i++)a.push(performance.now());\
              for(var j=1;j<a.length;j++){var d=a[j]-a[j-1];if(d>0&&d<md)md=d;}\
              return String(md<0.01);})()"
        ),
        "true",
        "performance.now() should resolve below 10 microseconds on QuickJS"
    );
}

// ---------------------------------------------------------------------------
// 2. console — W750A item 18 / W752A item (5)
// ---------------------------------------------------------------------------

const CONSOLE_METHODS: &[&str] = &[
    "assert",
    "clear",
    "count",
    "countReset",
    "debug",
    "dir",
    "dirxml",
    "error",
    "group",
    "groupCollapsed",
    "groupEnd",
    "info",
    "log",
    "profile",
    "profileEnd",
    "table",
    "time",
    "timeEnd",
    "timeLog",
    "timeStamp",
    "trace",
    "warn",
];

#[test]
fn w755a_console_has_the_standard_surface() {
    let (_rt, mut ctx) = rt_ctx();
    let code = format!(
        "[{}].map(function(k){{return typeof console[k];}}).join(',')",
        CONSOLE_METHODS
            .iter()
            .map(|m| format!("'{m}'"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let got = eval_str(&mut ctx, &code);
    let missing: Vec<&str> = CONSOLE_METHODS
        .iter()
        .zip(got.split(','))
        .filter(|(_, t)| *t != "function")
        .map(|(m, _)| *m)
        .collect();
    assert!(missing.is_empty(), "console methods missing: {missing:?}");
}

#[test]
fn w755a_console_extra_methods_are_native_shaped_and_safe() {
    let (_rt, mut ctx) = rt_ctx();
    // A JS-source console method is a liveness tell (W105A); every installed
    // function reports V8's native form.
    assert_eq!(
        eval_str(&mut ctx, "String(console.debug)"),
        "function debug() { [native code] }"
    );
    // None of them may throw, including on odd arguments.
    assert_eq!(
        eval_str(
            &mut ctx,
            "(function(){var bad=[];var arg=function(){};\
              var calls=[function(){console.assert(false,'x');},function(){console.count('k');},\
                function(){console.countReset('k');},function(){console.time('t');},\
                function(){console.timeLog('t');},function(){console.timeEnd('t');},\
                function(){console.group('g');},function(){console.groupCollapsed('g');},\
                function(){console.groupEnd();},function(){console.table([1,2]);},\
                function(){console.dir({a:1});},function(){console.trace('t');},\
                function(){console.clear();},function(){console.timeStamp('s');}];\
              for(var i=0;i<calls.length;i++){try{calls[i]();}catch(e){bad.push(i);}}\
              try{console.debug(arg);}catch(e){bad.push('debug');}\
              return bad.join(',');})()"
        ),
        "",
        "no console method may throw"
    );
    // Non-enumerable own props: `Object.keys(console)` stays empty like
    // Chrome (methods live on the prototype there).
    assert_eq!(eval_str(&mut ctx, "Object.keys(console).join(',')"), "");
}

// ---------------------------------------------------------------------------
// 3. Intl — W750A HIGH #10/#11
// ---------------------------------------------------------------------------

#[test]
fn w755a_intl_fixup_reads_the_persona_and_is_idempotent() {
    // QuickJS has no ICU: the fp prelude installs a locale-blind `Intl`. Here
    // we install a minimal stand-in with the same shape (locale-blind date +
    // number + list) and drive the SAME `__kyEngineFixups()` re-run the
    // prelude-install path uses, so this pins the fixup contract without cdp.
    let (_rt, mut ctx) = rt_ctx();
    let out = eval_str(
        &mut ctx,
        r#"(function(){
  var I = globalThis[Symbol.for('kyvelix.internal')];
  I.__kyvelix_timezone = 'Europe/Berlin';
  I.__kyvelix_locale = 'de-DE';
  I.__kyvelix_local_date = function(t){ return new Date(t + 60*60000); };
  // locale-blind Intl (what fp installs when the engine has no ICU)
  function loc(l){ return (typeof l === 'string' && l) || I.__kyvelix_locale || 'en-US'; }
  function DT(locales, opts){ this._l = loc(locales); this._o = opts || {}; }
  DT.prototype.resolvedOptions = function(){ return { locale: this._l, timeZone: this._o.timeZone || I.__kyvelix_timezone }; };
  DT.prototype.format = function(d){ var x = new Date(d === undefined ? Date.now() : d);
    return (x.getUTCMonth()+1)+'/'+x.getUTCDate()+'/'+x.getUTCFullYear(); };
  DT.prototype.formatToParts = function(){ return []; };
  DT.supportedLocalesOf = function(l){ return l; };
  function NF(locales, opts){ this._l = loc(locales); this._o = opts || {}; }
  NF.prototype.resolvedOptions = function(){ var o=this._o; return { locale:this._l,
    style:o.style||'decimal', currency:o.currency,
    minimumFractionDigits:(o.minimumFractionDigits!==undefined?o.minimumFractionDigits:(o.style==='currency'?2:0)),
    maximumFractionDigits:(o.maximumFractionDigits!==undefined?o.maximumFractionDigits:(o.style==='currency'?2:3)),
    useGrouping:o.useGrouping!==false }; };
  NF.prototype.format = function(n){ var o=this.resolvedOptions(); var v=Number(n);
    var s=v.toFixed(o.maximumFractionDigits); var parts=s.split('.');
    if(o.useGrouping) parts[0]=parts[0].replace(/\B(?=(\d{3})+(?!\d))/g,',');
    s=parts.join('.');
    if(o.style==='currency'&&o.currency) s=(o.currency==='USD'?'$':o.currency+' ')+s;
    return s; };
  NF.supportedLocalesOf = function(l){ return l; };
  function LF(locales, opts){ this._l = loc(locales); this._o = opts || {}; }
  LF.prototype.resolvedOptions = function(){ return { locale:this._l, type:this._o.type||'conjunction' }; };
  LF.prototype.format = function(items){ var l=(items||[]).map(String);
    return l.slice(0,-1).join(', ')+(l.length>2?',':'')+' and '+l[l.length-1]; };
  LF.supportedLocalesOf = function(l){ return l; };
  function PR(locales, options){ this._l = loc(locales); this._o = options || {}; }
  PR.prototype.resolvedOptions = function(){ return { locale: this._l, type: 'cardinal' }; };
  PR.prototype.select = function(n){ return Number(n) === 1 ? 'one' : 'other'; };
  PR.supportedLocalesOf = function(l){ return l; };
  function callable(K){ var f=function(a,b){return new K(a,b);}; f.prototype=K.prototype; f.supportedLocalesOf=K.supportedLocalesOf; return f; }
  var real = { DateTimeFormat: callable(DT), NumberFormat: callable(NF), ListFormat: callable(LF),
    PluralRules: callable(PR) };
  Object.defineProperty(globalThis,'Intl',{value:real,writable:true,configurable:true});
  I.__kyEngineFixups();
  var d = new Date(Date.UTC(2020,2,15,12,34,56));
  var ro = new Intl.DateTimeFormat().resolvedOptions();
  return JSON.stringify({
    de: new Intl.DateTimeFormat('de-DE').format(d),
    en: new Intl.DateTimeFormat('en-US').format(d),
    def: new Intl.DateTimeFormat().format(d),
    gb: new Intl.DateTimeFormat('en-GB').format(d),
    ja: new Intl.DateTimeFormat('ja-JP').format(d),
    eur: new Intl.NumberFormat('de-DE',{style:'currency',currency:'EUR'}).format(1234.5),
    usd: new Intl.NumberFormat('en-US',{style:'currency',currency:'USD'}).format(1234.5),
    num: new Intl.NumberFormat('de-DE').format(1234567.891),
    list: new Intl.ListFormat('en',{type:'conjunction'}).format(['a','b','c']),
    tz: ro.timeZone, loc: ro.locale,
    nfLoc: new Intl.NumberFormat().resolvedOptions().locale,
    noNewPlural: (function(){ try { Intl.PluralRules(); return 'no'; } catch(e) { return e.name; } })(),
    noNewList: (function(){ try { Intl.ListFormat(); return 'no'; } catch(e) { return e.name; } })(),
    callableDTF: (function(){ try { return typeof Intl.DateTimeFormat(); } catch(e) { return 'THROW'; } })(),
    ctor: Intl.DateTimeFormat.prototype.constructor === Intl.DateTimeFormat,
    inst: (new Intl.DateTimeFormat()) instanceof Intl.DateTimeFormat,
    sameFmt: (function(){ var x = new Intl.DateTimeFormat(); return x.format === x.format; })(),
    protoThrows: (function(){ try { Intl.DateTimeFormat.prototype.format; return 'no'; } catch(e) { return e.name; } })(),
    // idempotent: a second fixup run must not double-wrap
    twice: (function(){ var a = Intl.DateTimeFormat; I.__kyEngineFixups(); return a === Intl.DateTimeFormat; })()
  });
})()"#,
    );
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    assert_eq!(s("de"), "15.3.2020", "de-DE date pattern");
    assert_eq!(s("en"), "3/15/2020", "en-US date pattern");
    assert_eq!(s("def"), "15.3.2020", "default locale is the persona's");
    assert_eq!(s("gb"), "15/03/2020", "en-GB date pattern");
    assert_eq!(s("ja"), "2020/3/15", "ja-JP date pattern");
    assert_eq!(s("eur"), "1.234,50\u{a0}\u{20ac}", "de-DE EUR currency");
    assert_eq!(s("usd"), "$1,234.50", "en-US USD currency");
    assert_eq!(s("num"), "1.234.567,891", "de-DE grouping");
    assert_eq!(s("list"), "a, b, and c", "en list with Oxford comma");
    assert_eq!(s("tz"), "Europe/Berlin");
    // ICU minimisation: the resolved locale of "de-DE" is "de" (Chrome).
    assert_eq!(s("loc"), "de");
    assert_eq!(s("nfLoc"), "de");
    // These constructors require `new` (Chrome throws a TypeError otherwise).
    assert_eq!(s("noNewPlural"), "TypeError");
    assert_eq!(s("noNewList"), "TypeError");
    // DateTimeFormat/NumberFormat stay callable without `new`.
    assert_eq!(s("callableDTF"), "object");
    assert_eq!(v["ctor"], serde_json::json!(true), "prototype.constructor");
    assert_eq!(v["inst"], serde_json::json!(true), "instanceof");
    assert_eq!(
        v["sameFmt"],
        serde_json::json!(true),
        "format is a cached accessor"
    );
    assert_eq!(
        s("protoThrows"),
        "TypeError",
        "prototype.format brand check"
    );
    assert_eq!(v["twice"], serde_json::json!(true), "fixup is idempotent");
}

#[test]
fn w755a_no_engine_globals_leak() {
    let (_rt, mut ctx) = rt_ctx();
    assert_eq!(
        eval_str(
            &mut ctx,
            "Object.getOwnPropertyNames(globalThis).filter(function(k){return /^__ky/.test(k);}).join(',')"
        ),
        "",
        "the extras unit must not leave __ky* globals on the global object"
    );
    // The internal registry is symbol-keyed (invisible to Object.keys/JSON).
    assert_eq!(
        eval_str(&mut ctx, "String(Object.keys(globalThis).filter(function(k){return /kyvelix/i.test(k);}).length)"),
        "0"
    );
}

// ---------------------------------------------------------------------------
// 4. JSC heap instrument — W745A's "heap_stats is vacuous" finding
// ---------------------------------------------------------------------------

#[cfg(feature = "backend-jsc")]
#[test]
fn w755a_jsc_heap_stats_reports_real_bytes() {
    use jsrt::backends::jsc::{JscHeapStats, JscRuntime};
    use jsrt::engine::{JsContextHandle, JsValueHandle};
    let rt = JscRuntime::new();
    let mut ctx = rt.new_context_concrete().expect("jsc context");
    let base = ctx.heap_stats().expect("statistics object");
    eprintln!("W755A jsc heap base={base:?}");
    if !base.available() {
        eprintln!("W755A SKIP: JSGetMemoryUsageStatistics reports no heap bytes");
        return;
    }
    let base_bytes = base.bytes_used().expect("bytes when available");
    assert!(base_bytes > 0, "heapSize must be a real byte count");
    // Allocate ~40 MB of live objects and re-read: the instrument must move.
    let r = ctx
        .eval(
            "(function(){var a=[];for(var i=0;i<400000;i++){a.push({i:i,s:'x'+i,p:{v:i}});}\
             globalThis.__w755a_keep=a;return a.length;})()",
            "w755a-heap.js",
        )
        .expect("eval");
    assert_eq!(r.to_display_string(), "400000");
    let grown = ctx
        .heap_stats()
        .expect("statistics object")
        .bytes_used()
        .expect("bytes");
    eprintln!(
        "W755A jsc heap grown={grown} (+{} KB)",
        (grown - base_bytes) / 1024
    );
    assert!(
        grown > base_bytes + 1_000_000,
        "heapSize must grow with live allocations: {base_bytes} -> {grown}"
    );
    // `bytes_used` is None — never 0 — when the library cannot report.
    let zero = JscHeapStats::default();
    assert!(!zero.available());
    assert_eq!(zero.bytes_used(), None);
}
