//! KYVELIX-WKA18: **hydration gate** + **API-surface gate**, artifact-runnable
//! (`kyvelix-gate-runner hydration`, alias `wka18`).
//!
//! # Why this gate exists
//!
//! On 2026-12-24 two major sites silently returned **0-70 chars** of extracted
//! text: the page's own JS threw on a missing DOM/BOM API and its error
//! boundary replaced the document. WKA11 pinned the causes:
//!
//! | missing API | who calls it | effect |
//! |---|---|---|
//! | `ChildNode.after/before/replaceWith` (native model only) | React 19 hydration commit, Next App-Router flight rows | root throws, the boundary replaces `<html>` |
//! | `visualViewport.addEventListener/removeEventListener` | react-dom `ViewportMetrics`, Next top-window listener | same |
//! | `ResizeObserver.observe/unobserve/disconnect` | React 19 dev overlay, Next router | same |
//! | EventTarget on `performance` / `screen` / `document.fonts` | analytics / `PerformanceObserver` polyfills / font-ready | narrow degrade |
//!
//! Neither the fingerprint gate nor the frame gate looks at this: both measure
//! surfaces that still *work* while hydration is broken, so a page can pass
//! every existing check and still extract a 70-char error page.
//!
//! # Gate 1 - hydration (`hydration`)
//!
//! Two fixtures shaped like the real failures (React-19-shaped and
//! Next-App-Router-shaped) are embedded in this module and served from an
//! in-process `127.0.0.1` socket. Each performs the commit a real framework
//! does (comment-marker insertion through `after`/`before`/`replaceWith`, a
//! `visualViewport` layout-effect subscription, class/style commit work,
//! font-ready and microtask checks) and, exactly like React 19 / Next,
//! replaces the document with an error boundary on any throw
//! (`<html id="__error__">` / `<html id="__next_error__">`).
//!
//! The engine is driven in **four arms** - `{extraction, render}` x
//! `{native, prelude}` DOM model - and two fixtures per arm. `extraction` is
//! the published scraping config (where the failure was *silent*); `render`
//! removes extraction mode so `document.readyState` reaches `complete` and the
//! fixture's own hydration surface is the only thing under test. The DOM model
//! is forced with `KYVELIX_NATIVE_DOM=1|0` because the two-model divergence is
//! the bug: on the pin WKA11 measured, `after` existed on the prelude model
//! but not on the native one.
//!
//! Per (arm, fixture) the gate asserts:
//!
//! 1. `page-complete` - the fixture document parsed to its end (`render`:
//!    `readyState === 'complete'`; `extraction`: the same, or the fixture's own
//!    post-parse sentinel - extraction mode suppresses the load tail, exactly
//!    the contract WKA15's policy gate uses);
//! 2. `hydration-ok` - `window.__fixtureResult === 'HYDRATED_OK'`
//!    (`ERROR_BOUNDARY` / `NEXT_ERROR_BOUNDARY` is the framework's own verdict);
//! 3. `extracted-text` - the **engine's** `Kyvelix.extract` text length is at
//!    least the fixture's server-rendered visible text (the text that must
//!    survive hydration);
//! 4. `root-intact` - `<html>` was not re-tagged `__error__` /
//!    `__next_error__`, the root element still carries its `data-wka18`
//!    marker, and the body does not read "Application error";
//! 5. `no-missing-api-error` - no uncaught page error (window `error` /
//!    `unhandledrejection`, or a recorded step throw) mentions a missing API
//!    (`is not a function`, `is not defined`, `Cannot read propert`, ...).
//!
//! # Gate 2 - API surface (`api`)
//!
//! A trimmed WKA11 probe: a **curated** list of names Chrome 131 has and that
//! actually broke sites (`[API_NAMES]`) is evaluated on **both** DOM models.
//! Names are generated from one Rust table, so the probe and the expectation
//! cannot drift. A `must-absent` set (`document.createEventObject`,
//! `window.attachEvent`, `window.event` - all `undefined` in Chrome 131) is
//! reported as evidence, never gated, so a "fix" cannot quietly add
//! non-Chrome surface.
//!
//! Both gates run from **prebuilt bins only** (embedded corpus, loopback
//! server, engine driven over CDP): no workspace, no `cargo`, no Node, no
//! corpus. Exit codes: 0 = every gated check passed, 1 = a check failed,
//! 2 = setup error (bad args, missing engine, busy port).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::async_ready::native_extract;
use crate::harness::{CdpClient, EngineProcess};
use crate::verify::{resolve_engine_meta, VerifyConfig};

/// Wave tag written into the JSON.
pub const HYDRATION_WAVE: &str = "WKA18";

/// Default CDP port for the gate (distinct from verify 10780, policy 10775,
/// soak 9555, scrape 9577 and WPT 9433/9443 so concurrent waves cannot collide).
pub const DEFAULT_HYDRATION_PORT: u16 = 10_790;

/// Per-fixture navigation budget.
pub const DEFAULT_NAV_TIMEOUT_MS: u64 = 20_000;

/// Settle window after the completion predicate, so late timers/microtasks the
/// fixture scheduled have run before the diagnostics are read.
pub const SETTLE_MS: u64 = 120;

/// Marker the API probe page carries in its body text.
pub const API_MARKER: &str = "WKA18-API-MARKER";

// ===========================================================================
// Embedded fixture corpus (served from the gate-runner binary itself)
// ===========================================================================

/// Shared head prelude: the page-error trap (the engine emits no
/// `Runtime.exceptionThrown`, so the only observable uncaught-error channel is
/// the page's own listener) plus the post-parse sentinel.
const HEAD_TRAP: &str = r##"<script>
window.__pageErrors = [];
window.addEventListener('error', function (e) {
  try { window.__pageErrors.push(String((e && e.message) || e)); } catch (_) {}
});
window.addEventListener('unhandledrejection', function (e) {
  try {
    var r = e && e.reason;
    window.__pageErrors.push(String((r && r.message) || r || 'rejection'));
  } catch (_) {}
});
document.addEventListener('DOMContentLoaded', function () { window.__wka18Parsed = 'dcl'; });
window.__wka18Head = 'ok';
</script>"##;

/// React-19-shaped hydration fixture (WKA11 fixture + WKA18 markers).
pub const REACT19_HTML: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>wka18 react19-shaped hydration fixture</title>
<script>window.__SSR__={items:["alpha","beta","gamma"]};</script>
HEAD_TRAP_PLACEHOLDER
</head>
<body>
<div id="root" data-wka18="react19"><ul id="list"><li data-i="0">alpha</li><li data-i="1">beta</li><li data-i="2">gamma</li></ul>
<p id="tail">server-rendered tail paragraph that must survive hydration</p></div>
<script>
// Minimal React-19-shaped hydration commit. The failure mode this reproduces:
// the commit inserts comment markers and sibling nodes with ChildNode.after/before/replaceWith,
// reads visualViewport.addEventListener for layout effects, and probes document.createEventObject
// (React 19's IE-detection path in react-dom's legacy feature checks).
(function () {
  var log = window.__fixture = [];
  function step(name, fn) { try { var v = fn(); log.push([name, 'ok', typeof v === 'string' ? v : typeof v]); return true; }
    catch (e) { log.push([name, 'THROW', String((e && e.name) + ': ' + (e && e.message)).slice(0, 140)]); return false; } }
  var root = document.getElementById('root');
  var list = document.getElementById('list');
  var tail = document.getElementById('tail');
  var ok = true;

  // 1. legacy feature detection (React's canUseDOM / isEventSupported path)
  ok = step('createEventObject', function () { return typeof document.createEventObject; }) && ok;
  // 2. hydration marker insertion: text/comment siblings around every SSR child (React commit)
  ok = step('after', function () { var m = document.createComment('$'); list.firstChild.after(m); return m.parentNode === list; }) && ok;
  ok = step('before', function () { var m = document.createComment('/'); list.firstChild.before(m); return m.parentNode === list; }) && ok;
  ok = step('replaceWith', function () { var t = document.createTextNode('alpha'); list.querySelector('li').replaceWith(t); return t.parentNode === list; }) && ok;
  // 3. layout effect subscription on the visual viewport (react-dom's ViewportMetrics)
  ok = step('visualViewport.addEventListener', function () {
    if (!window.visualViewport) return 'novv';
    var h = function () {}; window.visualViewport.addEventListener('resize', h);
    window.visualViewport.removeEventListener('resize', h); return 'subscribed'; }) && ok;
  // 4. commit-time style/class work on the tail node
  ok = step('classList', function () { tail.classList.add('hydrated'); return tail.classList.contains('hydrated'); }) && ok;
  ok = step('setAttribute', function () { tail.setAttribute('data-hydrated', '1'); return tail.getAttribute('data-hydrated'); }) && ok;
  // 5. fonts/ready + microtask + structuredClone (React 19 preload/transition path)
  ok = step('document.fonts.ready', function () { return document.fonts && typeof document.fonts.ready; }) && ok;
  ok = step('queueMicrotask', function () { queueMicrotask(function () {}); return 'queued'; }) && ok;
  ok = step('structuredClone', function () { var c = structuredClone({ a: 1 }); return c.a === 1 ? 'cloned' : 'bad'; }) && ok;
  ok = step('requestIdleCallback', function () { return typeof requestIdleCallback; }) && ok;

  if (!ok) {
    // what React/Next do: the root throws, the error boundary replaces the document
    document.documentElement.id = '__error__';
    document.body.innerHTML = '<h1>Application error</h1><p>This page couldn\'t load. Reload to try again.</p>';
    window.__fixtureResult = 'ERROR_BOUNDARY';
  } else {
    var p = document.createElement('p');
    p.id = 'status'; p.textContent = 'HYDRATED-OK ' + window.__SSR__.items.length;
    root.appendChild(p);
    window.__fixtureResult = 'HYDRATED_OK';
  }
})();
</script>
</body></html>
"##;

/// Next-App-Router-shaped hydration fixture (WKA11 fixture + WKA18 markers).
pub const NEXTJS_HTML: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>wka18 nextjs-shaped hydration fixture</title>
<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"title":"fixture"},"__N_SSG":true},"page":"/","buildId":"wka11"}</script>
<script>self.__next_f=self.__next_f||[];self.__next_f.push([1,"0:[\"$\",\"$L1\",null,{\"children\":\"nextjs-shaped fixture body\"}]\n"]);</script>
HEAD_TRAP_PLACEHOLDER
</head>
<body>
<div id="__next" data-wka18="nextjs"><main id="main"><h1 id="h">nextjs-shaped fixture</h1><p id="p">streamed paragraph</p><a id="lnk" href="/other">link</a></main></div>
<script>
// Next.js App-Router-shaped client hydration commit (React 19 internals via the "c" node handle):
// c.after(...) on a flight-row comment, visualViewport.addEventListener for the layout effect,
// and a global error boundary that replaces <html id="__next_error__"> on any throw.
(function () {
  var log = window.__fixture = [];
  function step(name, fn) { try { var v = fn(); log.push([name, 'ok', typeof v === 'string' ? v : typeof v]); return true; }
    catch (e) { log.push([name, 'THROW', String((e && e.name) + ': ' + (e && e.message)).slice(0, 140)]); return false; } }
  var main = document.getElementById('main'), h = document.getElementById('h');
  var ok = true;
  ok = step('flight-marker.after', function () { var c = document.createComment('$L1'); h.after(c); return c.parentNode === main; }) && ok;
  ok = step('flight-marker.before', function () { var c = document.createComment('$'); h.before(c); return c.parentNode === main; }) && ok;
  ok = step('visualViewport.addEventListener', function () {
    if (!window.visualViewport) return 'novv';
    var fn = function () {}; window.visualViewport.addEventListener('resize', fn);
    window.visualViewport.removeEventListener('resize', fn); return 'subscribed'; }) && ok;
  ok = step('next-data', function () { return JSON.parse(document.getElementById('__NEXT_DATA__').textContent).buildId; }) && ok;
  ok = step('hydrate-root-text', function () { var t = document.getElementById('p'); t.textContent = 'hydrated paragraph'; return t.textContent; }) && ok;
  ok = step('link.prefetch-anchor', function () { var a = document.getElementById('lnk'); a.setAttribute('data-prefetch', '1'); return a.getAttribute('data-prefetch'); }) && ok;
  if (!ok) {
    document.documentElement.id = '__next_error__';
    document.body.innerHTML = '<h1>Application error: a client-side exception has occurred</h1><p>This page couldn\'t load.</p>';
    window.__fixtureResult = 'NEXT_ERROR_BOUNDARY';
  } else {
    var s = document.createElement('p'); s.id = 'status'; s.textContent = 'HYDRATED-OK nextjs';
    main.appendChild(s); window.__fixtureResult = 'HYDRATED_OK';
  }
})();
</script>
</body></html>
"##;

/// Tranquil page the API probe is evaluated in.
pub const API_PROBE_HTML: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>wka18 api surface probe</title></head>
<body><div id="api-host" data-wka18="api">WKA18-API-MARKER</div>
<script>window.__wka18ApiScript = 1;</script>
</body></html>
"##;

/// The fixtures with the shared head trap substituted in (built once).
pub fn react19_full() -> &'static str {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    P.get_or_init(|| REACT19_HTML.replace("HEAD_TRAP_PLACEHOLDER", HEAD_TRAP))
}

pub fn nextjs_full() -> &'static str {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    P.get_or_init(|| NEXTJS_HTML.replace("HEAD_TRAP_PLACEHOLDER", HEAD_TRAP))
}

/// One hydration fixture under test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixtureSpec {
    /// CLI/report name.
    pub name: &'static str,
    /// Route served by the loopback server.
    pub path: &'static str,
    /// `data-wka18` marker the root element must keep.
    pub marker: &'static str,
    /// Server-rendered visible text that must survive hydration (the
    /// `extracted-text` threshold is its non-whitespace length).
    pub ssr_text: &'static str,
    /// `<html id>` values a framework error boundary sets.
    pub bad_html_ids: &'static [&'static str],
}

/// The two fixtures (order is the report order).
pub const FIXTURES: [FixtureSpec; 2] = [
    FixtureSpec {
        name: "react19",
        path: "/react19.html",
        marker: "react19",
        ssr_text: "alpha beta gamma server-rendered tail paragraph that must survive hydration",
        bad_html_ids: &["__error__"],
    },
    FixtureSpec {
        name: "nextjs",
        path: "/nextjs.html",
        marker: "nextjs",
        ssr_text: "nextjs-shaped fixture streamed paragraph link",
        bad_html_ids: &["__next_error__"],
    },
];

/// Visible-text length: **non-whitespace** characters, so an extraction pass
/// that joins block elements with (or without) a separator cannot change the
/// number. The gate is a "did the text survive hydration" claim, not a
/// whitespace-normalisation claim.
pub fn visible_len(s: &str) -> usize {
    s.chars().filter(|c| !c.is_whitespace()).count()
}

/// The `extracted-text` threshold for a fixture: the visible (non-whitespace)
/// length of its server-rendered text - the text that must survive hydration.
/// An error boundary replaces it with the framework's own error page; the
/// React-19 page is below the 66-char threshold (54), the Next-shaped page (70)
/// is above its 41, so `root-intact` / `hydration-ok` are the checks that catch
/// the Next boundary. The length check is the "silently 0-70 chars" guard.
pub fn text_threshold(spec: &FixtureSpec) -> usize {
    visible_len(spec.ssr_text)
}

// ===========================================================================
// API-surface probe table (one source of truth: Rust table -> generated JS)
// ===========================================================================

/// One curated name the engine must expose on both DOM models.
#[derive(Debug, Clone, Copy)]
pub struct ApiReq {
    /// Report id.
    pub id: &'static str,
    /// JS expression (no trailing semicolon) evaluated for its `typeof`.
    pub js: &'static str,
    /// Expected `typeof` result.
    pub expect: &'static str,
}

/// The curated surface: exactly the names WKA11 measured as breaking real
/// sites (React 19 / Next hydration) or degrading their libraries.
pub const API_NAMES: &[ApiReq] = &[
    ApiReq { id: "Element.after", js: "document.createElement('div').after", expect: "function" },
    ApiReq { id: "Element.before", js: "document.createElement('div').before", expect: "function" },
    ApiReq { id: "Element.replaceWith", js: "document.createElement('div').replaceWith", expect: "function" },
    ApiReq { id: "Text.after", js: "document.createTextNode('x').after", expect: "function" },
    ApiReq { id: "Text.before", js: "document.createTextNode('x').before", expect: "function" },
    ApiReq { id: "Text.replaceWith", js: "document.createTextNode('x').replaceWith", expect: "function" },
    ApiReq { id: "Comment.after", js: "document.createComment('c').after", expect: "function" },
    ApiReq { id: "Comment.before", js: "document.createComment('c').before", expect: "function" },
    ApiReq { id: "Comment.replaceWith", js: "document.createComment('c').replaceWith", expect: "function" },
    ApiReq { id: "visualViewport.addEventListener", js: "(window.visualViewport || {}).addEventListener", expect: "function" },
    ApiReq { id: "visualViewport.removeEventListener", js: "(window.visualViewport || {}).removeEventListener", expect: "function" },
    ApiReq { id: "visualViewport.dispatchEvent", js: "(window.visualViewport || {}).dispatchEvent", expect: "function" },
    ApiReq { id: "ResizeObserver.observe", js: "(function () { try { return new ResizeObserver(function () {}).observe; } catch (e) { return 'ctor:' + String(e && e.message || e).slice(0, 40); } })()", expect: "function" },
    ApiReq { id: "ResizeObserver.unobserve", js: "(function () { try { return new ResizeObserver(function () {}).unobserve; } catch (e) { return 'ctor:' + String(e && e.message || e).slice(0, 40); } })()", expect: "function" },
    ApiReq { id: "ResizeObserver.disconnect", js: "(function () { try { return new ResizeObserver(function () {}).disconnect; } catch (e) { return 'ctor:' + String(e && e.message || e).slice(0, 40); } })()", expect: "function" },
    ApiReq { id: "document.fonts.add", js: "(document.fonts || {}).add", expect: "function" },
    ApiReq { id: "document.fonts.load", js: "(document.fonts || {}).load", expect: "function" },
    ApiReq { id: "document.fonts.check", js: "(document.fonts || {}).check", expect: "function" },
    ApiReq { id: "document.fonts.forEach", js: "(document.fonts || {}).forEach", expect: "function" },
    ApiReq { id: "document.fonts.iterator", js: "(document.fonts || {})[Symbol.iterator]", expect: "function" },
    ApiReq { id: "document.fonts.size", js: "(document.fonts || {}).size", expect: "number" },
    ApiReq { id: "performance.addEventListener", js: "(window.performance || {}).addEventListener", expect: "function" },
    ApiReq { id: "performance.removeEventListener", js: "(window.performance || {}).removeEventListener", expect: "function" },
    ApiReq { id: "performance.dispatchEvent", js: "(window.performance || {}).dispatchEvent", expect: "function" },
    ApiReq { id: "screen.addEventListener", js: "(window.screen || {}).addEventListener", expect: "function" },
    ApiReq { id: "screen.removeEventListener", js: "(window.screen || {}).removeEventListener", expect: "function" },
    ApiReq { id: "document.fonts.addEventListener", js: "(document.fonts || {}).addEventListener", expect: "function" },
    ApiReq { id: "document.fonts.removeEventListener", js: "(document.fonts || {}).removeEventListener", expect: "function" },
];

/// Names that must stay `undefined` in Chrome 131 (WKA11: identical in Chrome,
/// so a "fix" must not add them). Reported as evidence, never gated.
pub const ABSENT_NAMES: &[ApiReq] = &[
    ApiReq { id: "document.createEventObject", js: "document.createEventObject", expect: "undefined" },
    ApiReq { id: "window.attachEvent", js: "window.attachEvent", expect: "undefined" },
    ApiReq { id: "window.event", js: "window.event", expect: "undefined" },
];

/// JS that classifies the active DOM model (native arena vs prelude JS DOM).
/// WKA11: native keys `_h,_nt,_tag,…`; prelude keys `nodeType,localName,_ownerDoc`
/// plus `document.__kyvelix_v2`.
pub const MODEL_PROBE_JS: &str = r#"
  var __el = null, __keys = [];
  try { __el = document.createElement('div'); __keys = Object.keys(__el); } catch (e) { __el = null; __keys = []; }
  var __native = false, __prelude = false;
  try { __native = !!(__el && ('_h' in __el || __keys.indexOf('_h') >= 0 || __keys.indexOf('_nt') >= 0 || __keys.indexOf('_tag') >= 0)); } catch (e) {}
  try { __prelude = !!(document.__kyvelix_v2) || __keys.indexOf('nodeType') >= 0 || __keys.indexOf('localName') >= 0 || __keys.indexOf('_ownerDoc') >= 0; } catch (e) {}
  out.model = __native ? 'native' : (__prelude ? 'prelude' : 'unknown');
  out.ctor = '';
  try { out.ctor = String(__el && __el.constructor && __el.constructor.name); } catch (e) {}
  out.doc_keys = (function () { try { var k = Object.keys(document); return k.slice(0, 40).join(','); } catch (e) { return ''; } })();
"#;

/// Build the one-shot API probe expression. Every name comes from
/// [`API_NAMES`] / [`ABSENT_NAMES`], so the probe cannot drift from the
/// expectation table.
pub fn api_probe_expr() -> String {
    let mut s = String::from(
        "(function(){var out={};function T(fn,k){try{var v=fn();var t=typeof v;\
         out[k]=(t==='string'&&String(v).indexOf('ctor:')===0)?String(v):t;}\
         catch(e){out[k]='throw:'+String((e&&e.message)||e).slice(0,60);}}",
    );
    for r in API_NAMES.iter().chain(ABSENT_NAMES.iter()) {
        s.push_str(&format!("T(function(){{return {};}},{:?});", r.js, r.id));
    }
    s.push_str(MODEL_PROBE_JS);
    s.push_str("return JSON.stringify(out);})()");
    s
}

/// Route table for the embedded corpus.
pub fn route(path: &str) -> Option<(&'static str, Vec<u8>)> {
    let (ctype, body): (&'static str, &str) = match path {
        "/" | "/react19.html" => ("text/html; charset=utf-8", react19_full()),
        "/nextjs.html" => ("text/html; charset=utf-8", nextjs_full()),
        "/api.html" => ("text/html; charset=utf-8", API_PROBE_HTML),
        _ => return None,
    };
    Some((ctype, body.as_bytes().to_vec()))
}

/// In-process loopback fixture server (embedded corpus, thread per connection).
pub struct HydrationServer {
    pub port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HydrationServer {
    pub fn start() -> Result<Self> {
        let listener =
            TcpListener::bind(("127.0.0.1", 0)).context("bind the WKA18 fixture server")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        std::thread::spawn(move || serve_conn(stream));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self { port, stop, handle: Some(handle) })
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for HydrationServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_conn(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2000)));
    let mut buf = [0u8; 4096];
    let mut req: Vec<u8> = Vec::new();
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") || req.len() > 8192 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&req).to_string();
    let path = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let path = path.split('?').next().unwrap_or("/").to_string();
    let (status, ctype, body): (&str, &str, Vec<u8>) = match route(&path) {
        Some((c, b)) => ("200 OK", c, b),
        None => ("404 Not Found", "text/plain", b"not found".to_vec()),
    };
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        ctype,
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

// ===========================================================================
// Which surfaces run
// ===========================================================================

/// A gated surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Hydration,
    Api,
}

impl Gate {
    pub fn parse(s: &str) -> Option<Gate> {
        match s.trim() {
            "hydration" => Some(Gate::Hydration),
            "api" | "api-surface" => Some(Gate::Api),
            _ => None,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Gate::Hydration => "hydration",
            Gate::Api => "api",
        }
    }
}

/// Engine configuration for an arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The published scraping config (`KYVELIX_EXTRACTION_MODE=1`).
    Extraction,
    /// Full render (extraction mode unset).
    Render,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim() {
            "extraction" | "extract" => Some(Mode::Extraction),
            "render" => Some(Mode::Render),
            _ => None,
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Mode::Extraction => "extraction",
            Mode::Render => "render",
        }
    }
    /// `(envs, unset)` for the engine child.
    pub fn env(self) -> (Vec<(&'static str, &'static str)>, Vec<&'static str>) {
        match self {
            Mode::Extraction => (
                vec![
                    ("KYVELIX_EXTRACTION_MODE", "1"),
                    ("KYVELIX_NAV_DEADLINE_MS", "20000"),
                ],
                vec!["KYVELIX_EXTRACTION_JSC"],
            ),
            Mode::Render => (
                vec![],
                vec![
                    "KYVELIX_EXTRACTION_MODE",
                    "KYVELIX_EXTRACTION_JSC",
                    "KYVELIX_NAV_DEADLINE_MS",
                ],
            ),
        }
    }
}

/// The two DOM models, forced through `KYVELIX_NATIVE_DOM` (WKA11: the
/// two-model divergence is the bug, so both are measured).
pub const MODELS: [(&'static str, &'static str); 2] = [("native", "1"), ("prelude", "0")];

// ===========================================================================
// Observations (pure data)
// ===========================================================================

/// Parsed in-page diagnostics for one fixture run.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Diag {
    #[serde(default)]
    pub href: String,
    #[serde(default)]
    pub ready_state: String,
    #[serde(default)]
    pub parsed: String,
    #[serde(default)]
    pub html_id: String,
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub root_marker: String,
    /// DOM model actually serving this page (`native` / `prelude` / `unknown`).
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub body_len: usize,
    #[serde(default)]
    pub body_has_error_text: bool,
    #[serde(default)]
    pub steps: Vec<Vec<String>>,
    #[serde(default)]
    pub page_errors: Vec<String>,
}

/// One named check row.
#[derive(Debug, Clone)]
pub struct CheckRow {
    pub name: &'static str,
    pub pass: bool,
    pub detail: String,
}

/// Substrings that identify a missing-API throw (`x.after is not a function`,
/// `visualViewport is not defined`, `Cannot read properties of undefined`).
pub const MISSING_API_PATTERNS: &[&str] = &[
    "is not a function",
    "is not defined",
    "is not a constructor",
    "cannot read propert",
    "undefined is not",
    "null is not",
    "cannot set propert",
];

fn mentions_missing_api(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    MISSING_API_PATTERNS.iter().any(|p| low.contains(*p))
}

/// The first uncaught page error / recorded step throw that names a missing
/// API (kind + message).
pub fn first_missing_api(diag: &Diag) -> Option<String> {
    for e in &diag.page_errors {
        if mentions_missing_api(e) {
            return Some(format!("page-error: {}", e));
        }
    }
    for step in &diag.steps {
        if step.len() >= 3 && step[1] == "THROW" && mentions_missing_api(&step[2]) {
            return Some(format!("step {}: {}", step[0], step[2]));
        }
    }
    None
}

/// The first recorded step throw (any message) - reported with `hydration-ok`.
pub fn first_throw(diag: &Diag) -> Option<String> {
    diag.steps
        .iter()
        .find(|s| s.len() >= 3 && s[1] == "THROW")
        .map(|s| format!("step {}: {}", s[0], s[2]))
}

/// Apply the five hydration checks to one observed run. Pure (unit-tested).
pub fn evaluate_fixture(
    spec: &FixtureSpec,
    mode: Mode,
    url: &str,
    diag: &Diag,
    extract_ok: bool,
    extract_len: usize,
    elapsed_ms: f64,
) -> Vec<CheckRow> {
    let href_ok = diag.href.starts_with(url);
    // Extraction mode suppresses the load-event tail, so "the page reached its
    // end" is `readyState === 'complete'` OR the fixture's own post-parse
    // sentinel (the contract WKA15's policy gate uses). Render mode is strict.
    let completed = diag.ready_state == "complete"
        || (mode == Mode::Extraction
            && (diag.parsed == "dcl" || !diag.result.is_empty()));
    let mut out = Vec::new();
    out.push(CheckRow {
        name: "page-complete",
        pass: href_ok && completed,
        detail: format!(
            "href={} readyState={} parsed={} result={} elapsed={:.0}ms",
            if href_ok { "fixture" } else { diag.href.as_str() },
            diag.ready_state,
            if diag.parsed.is_empty() { "-" } else { diag.parsed.as_str() },
            if diag.result.is_empty() { "-" } else { diag.result.as_str() },
            elapsed_ms
        ) + &format!(
            " model={}",
            if diag.model.is_empty() { "unknown" } else { diag.model.as_str() }
        ),
    });

    let hydrated = diag.result == "HYDRATED_OK";
    out.push(CheckRow {
        name: "hydration-ok",
        pass: hydrated,
        detail: match first_throw(diag) {
            Some(t) if !hydrated => format!(
                "__fixtureResult={} first throw {}",
                if diag.result.is_empty() { "(unset)" } else { diag.result.as_str() },
                t
            ),
            _ => format!(
                "__fixtureResult={}",
                if diag.result.is_empty() { "(unset)" } else { diag.result.as_str() }
            ),
        },
    });

    let threshold = text_threshold(spec);
    out.push(CheckRow {
        name: "extracted-text",
        pass: extract_ok && extract_len >= threshold,
        detail: format!(
            "Kyvelix.extract {} chars (threshold {}, body {} chars){}",
            extract_len,
            threshold,
            diag.body_len,
            if extract_ok { "" } else { " — extraction unavailable" }
        ),
    });

    // The boundary signals are the `<html id>` and the root marker: both error
    // paths set the id AND replace the body, so the marker cannot survive. The
    // body-text heuristic is NOT gated: the native model's `body.textContent`
    // includes `<script>` source (measured WKA18 demo: 3333 chars on a 78-char
    // page), which is a separate fidelity finding, not a hydration verdict.
    let root_ok = !spec.bad_html_ids.iter().any(|id| *id == diag.html_id.as_str())
        && diag.root_marker == spec.marker;
    out.push(CheckRow {
        name: "root-intact",
        pass: root_ok,
        detail: format!(
            "htmlId={} rootMarker={} errorText={}",
            if diag.html_id.is_empty() { "-" } else { diag.html_id.as_str() },
            if diag.root_marker.is_empty() { "(missing)" } else { diag.root_marker.as_str() },
            diag.body_has_error_text
        ),
    });

    let missing = first_missing_api(diag);
    out.push(CheckRow {
        name: "no-missing-api-error",
        pass: missing.is_none(),
        detail: match missing {
            Some(m) => m,
            None => format!(
                "0 missing-API errors ({} page error(s), {} step(s))",
                diag.page_errors.len(),
                diag.steps.len()
            ),
        },
    });
    out
}

// ===========================================================================
// Driving the engine over CDP
// ===========================================================================

/// The in-page diagnostics expression. Every value is coerced to a string /
/// number / bool so the engine's `undefined`-as-`{"type":"undefined"}` CDP
/// serialization cannot produce a shape the Rust side misreads.
pub const DIAG_EXPR: &str = r#"(function () {
  var b = document.body, t = b ? String(b.textContent || '') : '';
  var root = null;
  try { root = document.getElementById('root') || document.getElementById('__next'); } catch (e) { root = null; }
  var marker = '';
  try { marker = root ? String(root.getAttribute('data-wka18') || '') : ''; } catch (e) { marker = ''; }
  var out = {
    href: String(location.href),
    ready_state: String(document.readyState),
    parsed: (typeof window.__wka18Parsed === 'string') ? window.__wka18Parsed : '',
    html_id: (document.documentElement && document.documentElement.id) ? String(document.documentElement.id) : '',
    result: (typeof window.__fixtureResult === 'string') ? window.__fixtureResult : '',
    root_marker: marker,
    model: (function () {
      try {
        var el = document.createElement('div'), k = Object.keys(el);
        var nat = false, pre = false;
        try { nat = ('_h' in el) || k.indexOf('_h') >= 0 || k.indexOf('_nt') >= 0 || k.indexOf('_tag') >= 0; } catch (e) {}
        try { pre = !!document.__kyvelix_v2 || k.indexOf('nodeType') >= 0 || k.indexOf('localName') >= 0 || k.indexOf('_ownerDoc') >= 0; } catch (e) {}
        return nat ? 'native' : (pre ? 'prelude' : 'unknown');
      } catch (e) { return 'unknown'; }
    })(),
    body_len: t.length,
    body_has_error_text: t.indexOf('Application error') >= 0,
    steps: (window.__fixture && window.__fixture.length) ? window.__fixture : [],
    page_errors: (window.__pageErrors && window.__pageErrors.length) ? window.__pageErrors : []
  };
  return JSON.stringify(out);
})()"#;

/// Poll expression: `href \u0001 readyState \u0001 __fixtureResult`.
pub const POLL_EXPR: &str = "[String(location.href), String(document.readyState), (typeof window.__fixtureResult === 'string') ? window.__fixtureResult : ''].join('\\u0001')";

/// Evaluate `expr` and parse the returned JSON string.
async fn eval_json(cdp: &mut CdpClient, session: &str, expr: &str) -> Result<Value> {
    let reply = cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": expr, "returnByValue": true }),
            Some(session),
        )
        .await?;
    if let Some(ex) = reply.get("exceptionDetails") {
        anyhow::bail!("Runtime.evaluate raised: {}", ex);
    }
    let raw = reply
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if raw.is_empty() {
        anyhow::bail!("Runtime.evaluate returned no string value: {}", reply);
    }
    serde_json::from_str(raw).with_context(|| format!("probe answer was not JSON: {}", raw))
}

/// Open a fresh target on `url`, wait for the completion predicate, read the
/// diagnostics **and** the engine's own `Kyvelix.extract` text. Returns
/// `(diag, extract_ok, extract_len, elapsed_ms)`; the target is closed on
/// every path.
async fn drive_fixture(
    cdp: &mut CdpClient,
    url: &str,
    mode: Mode,
    timeout: Duration,
) -> Result<(Diag, bool, usize, f64)> {
    let target: String = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?
        .get("targetId")
        .and_then(|v| v.as_str())
        .context("Target.createTarget returned no targetId")?
        .to_string();
    let session: String = cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target.clone(), "flatten": true }),
            None,
        )
        .await?
        .get("sessionId")
        .and_then(|v| v.as_str())
        .context("Target.attachToTarget returned no sessionId")?
        .to_string();
    for method in ["Runtime.enable", "Page.enable"] {
        let _ = cdp.call(method, json!({}), Some(&session)).await;
    }
    let started = Instant::now();
    let nav = cdp
        .call("Page.navigate", json!({ "url": url }), Some(&session))
        .await;
    if let Ok(v) = &nav {
        if let Some(err) = v.get("errorText") {
            let _ = cdp
                .call("Target.closeTarget", json!({ "targetId": target }), None)
                .await;
            anyhow::bail!("Page.navigate {} failed: {}", url, err);
        }
    }
    let mut done = false;
    while started.elapsed() < timeout {
        let answer = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": POLL_EXPR, "returnByValue": true }),
                Some(&session),
            )
            .await
            .ok()
            .and_then(|v| {
                v.get("result")?
                    .get("value")?
                    .as_str()
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();
        let parts: Vec<&str> = answer.split('\u{1}').collect();
        if parts.len() == 3 {
            let href = parts[0];
            let state = parts[1];
            let result = parts[2];
            if href.starts_with(url)
                && (state == "complete" || (mode == Mode::Extraction && !result.is_empty()))
            {
                done = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if done {
        tokio::time::sleep(Duration::from_millis(SETTLE_MS)).await;
    }
    let diag = match eval_json(cdp, &session, DIAG_EXPR).await {
        Ok(v) => serde_json::from_value::<Diag>(v).unwrap_or_default(),
        Err(_) => Diag::default(),
    };
    // The engine's own extraction (the artifact's shipped path): the "silently
    // 0-70 chars" failure is measured here, not from `document.body`.
    let (extract_ok, extract_len) = match native_extract(cdp, &session).await {
        Some(e) => (true, visible_len(&e.text)),
        None => (false, 0),
    };
    let _ = cdp
        .call("Target.closeTarget", json!({ "targetId": target }), None)
        .await;
    Ok((diag, extract_ok, extract_len, elapsed_ms))
}

/// Open a fresh target on `url`, wait for `readyState === 'complete'`, then
/// evaluate `expr` and parse its JSON answer.
async fn drive_expr(
    cdp: &mut CdpClient,
    url: &str,
    expr: &str,
    timeout: Duration,
) -> Result<Value> {
    let target: String = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?
        .get("targetId")
        .and_then(|v| v.as_str())
        .context("Target.createTarget returned no targetId")?
        .to_string();
    let session: String = cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target.clone(), "flatten": true }),
            None,
        )
        .await?
        .get("sessionId")
        .and_then(|v| v.as_str())
        .context("Target.attachToTarget returned no sessionId")?
        .to_string();
    for method in ["Runtime.enable", "Page.enable"] {
        let _ = cdp.call(method, json!({}), Some(&session)).await;
    }
    let started = Instant::now();
    cdp.call("Page.navigate", json!({ "url": url }), Some(&session))
        .await?;
    let mut done = false;
    while started.elapsed() < timeout {
        let answer = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": POLL_EXPR, "returnByValue": true }),
                Some(&session),
            )
            .await
            .ok()
            .and_then(|v| v.get("result")?.get("value")?.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let parts: Vec<&str> = answer.split('\u{1}').collect();
        if parts.len() == 3 && parts[0].starts_with(url) && parts[1] == "complete" {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let answer = if done {
        eval_json(cdp, &session, expr).await
    } else {
        Err(anyhow::anyhow!("{} never reached readyState=complete", url))
    };
    let _ = cdp
        .call("Target.closeTarget", json!({ "targetId": target }), None)
        .await;
    answer
}

/// Spawn the engine for one arm (`mode` env + forced DOM model).
fn spawn_arm(
    engine: &str,
    port: u16,
    mode: Mode,
    model_env: &'static str,
    js_backend: Option<&str>,
    label: &str,
) -> Result<EngineProcess> {
    let (mut envs, unset) = mode.env();
    envs.push(("KYVELIX_NATIVE_DOM", model_env));
    let extra: Vec<&str> = match js_backend {
        Some(k) if !k.is_empty() => vec!["--js-backend", k],
        _ => Vec::new(),
    };
    EngineProcess::spawn_with_env(engine, port, &extra, &envs, &unset)
        .with_context(|| format!("spawning the engine for arm {}", label))
}

/// One (mode, model) hydration arm result.
#[derive(Debug, Clone)]
pub struct FixtureRun {
    pub mode: &'static str,
    pub model: &'static str,
    pub fixture: &'static str,
    pub url: String,
    pub diag: Diag,
    pub extract_ok: bool,
    pub extract_len: usize,
    pub elapsed_ms: f64,
    pub checks: Vec<CheckRow>,
}

impl FixtureRun {
    pub fn pass(&self) -> bool {
        self.checks.iter().all(|c| c.pass)
    }
}

fn failed_run(spec: &FixtureSpec, mode: Mode, model: &'static str, url: &str, err: &str) -> FixtureRun {
    let checks = [
        "page-complete",
        "hydration-ok",
        "extracted-text",
        "root-intact",
        "no-missing-api-error",
    ]
    .iter()
    .copied()
    .map(|name| CheckRow { name, pass: false, detail: format!("arm failed: {}", err) })
    .collect();
    FixtureRun {
        mode: mode.key(),
        model,
        fixture: spec.name,
        url: url.to_string(),
        diag: Diag::default(),
        extract_ok: false,
        extract_len: 0,
        elapsed_ms: 0.0,
        checks,
    }
}

async fn run_hydration_arm(
    engine: &str,
    server: &HydrationServer,
    mode: Mode,
    model: &'static str,
    model_env: &'static str,
    port: u16,
    js_backend: Option<&str>,
    timeout: Duration,
) -> Vec<FixtureRun> {
    let label = format!("{}/{}", mode.key(), model);
    let mut proc = match spawn_arm(engine, port, mode, model_env, js_backend, &label) {
        Ok(p) => p,
        Err(e) => {
            let msg = format!("{:#}", e);
            return FIXTURES
                .iter()
                .map(|s| failed_run(s, mode, model, &server.url(s.path), &msg))
                .collect();
        }
    };
    let mut out = Vec::new();
    let connected = CdpClient::connect(&proc.ws_url).await;
    match connected {
        Err(e) => {
            let msg = format!("CDP connect: {:#}", e);
            for s in FIXTURES.iter() {
                out.push(failed_run(s, mode, model, &server.url(s.path), &msg));
            }
        }
        Ok(mut cdp) => {
            for spec in FIXTURES.iter() {
                let url = server.url(spec.path);
                let measured = drive_fixture(&mut cdp, &url, mode, timeout).await;
                match measured {
                    Ok((diag, extract_ok, extract_len, elapsed_ms)) => {
                        let checks = evaluate_fixture(
                            spec,
                            mode,
                            &url,
                            &diag,
                            extract_ok,
                            extract_len,
                            elapsed_ms,
                        );
                        out.push(FixtureRun {
                            mode: mode.key(),
                            model,
                            fixture: spec.name,
                            url,
                            diag,
                            extract_ok,
                            extract_len,
                            elapsed_ms,
                            checks,
                        });
                    }
                    Err(e) => {
                        out.push(failed_run(spec, mode, model, &url, &format!("{:#}", e)));
                    }
                }
            }
        }
    }
    proc.kill();
    out
}

// ===========================================================================
// API-surface gate
// ===========================================================================

/// One curated name's observation.
#[derive(Debug, Clone)]
pub struct ApiNameResult {
    pub id: &'static str,
    pub expect: &'static str,
    pub observed: String,
}

impl ApiNameResult {
    pub fn ok(&self) -> bool {
        self.observed == self.expect
    }
}

/// The per-arm API check: every curated name has the expected `typeof`.
///
/// The DOM model is **not** a per-arm gate: model selection is a per-page
/// engine heuristic (`KYVELIX_NATIVE_DOM` merely permits/forbids the native
/// arena), so forcing it on one page does not prove the model. What the claim
/// needs is that the curated surface exists on **both** models, which is the
/// gate-level `both-models-covered` check (see [`HydrationReport`]).
pub fn api_checks(names: &[ApiNameResult]) -> Vec<CheckRow> {
    let missing: Vec<String> = names
        .iter()
        .filter(|n| !n.ok())
        .map(|n| format!("{}={}", n.id, n.observed))
        .collect();
    vec![CheckRow {
        name: "api-surface",
        pass: missing.is_empty(),
        detail: if missing.is_empty() {
            format!("{}/{} curated names present", names.len(), names.len())
        } else {
            format!("{} of {} missing: {}", missing.len(), names.len(), missing.join(", "))
        },
    }]
}

#[derive(Debug, Clone)]
pub struct ApiRun {
    pub mode: &'static str,
    pub model_expected: &'static str,
    pub model_observed: String,
    pub ctor: String,
    pub names: Vec<ApiNameResult>,
    pub absent: Vec<ApiNameResult>,
    pub extra: Vec<(String, String)>,
    pub checks: Vec<CheckRow>,
}

impl ApiRun {
    pub fn pass(&self) -> bool {
        self.checks.iter().all(|c| c.pass)
    }
}

fn failed_api_run(mode: Mode, model: &'static str, err: &str) -> ApiRun {
    ApiRun {
        mode: mode.key(),
        model_expected: model,
        model_observed: "unknown".to_string(),
        ctor: String::new(),
        names: Vec::new(),
        absent: Vec::new(),
        extra: Vec::new(),
        checks: ["api-surface"]
            .iter()
            .copied()
            .map(|name| CheckRow { name, pass: false, detail: format!("arm failed: {}", err) })
            .collect(),
    }
}

async fn run_api_arm(
    engine: &str,
    server: &HydrationServer,
    mode: Mode,
    model: &'static str,
    model_env: &'static str,
    port: u16,
    js_backend: Option<&str>,
    timeout: Duration,
) -> ApiRun {
    let label = format!("api/{}/{}", mode.key(), model);
    let mut proc = match spawn_arm(engine, port, mode, model_env, js_backend, &label) {
        Ok(p) => p,
        Err(e) => return failed_api_run(mode, model, &format!("{:#}", e)),
    };
    let url = server.url("/api.html");
    let result: Result<Value> = async {
        let mut cdp = CdpClient::connect(&proc.ws_url).await?;
        drive_expr(&mut cdp, &url, &api_probe_expr(), timeout).await
    }
    .await;
    proc.kill();
    let answer = match result {
        Ok(v) => v,
        Err(e) => return failed_api_run(mode, model, &format!("{:#}", e)),
    };
    let map = answer.as_object().cloned().unwrap_or_default();
    let get = |k: &str| -> String {
        map.get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "(absent)".to_string())
    };
    let observed_model = get("model");
    let ctor = get("ctor");
    let names: Vec<ApiNameResult> = API_NAMES
        .iter()
        .map(|r| ApiNameResult { id: r.id, expect: r.expect, observed: get(r.id) })
        .collect();
    let absent: Vec<ApiNameResult> = ABSENT_NAMES
        .iter()
        .map(|r| ApiNameResult { id: r.id, expect: r.expect, observed: get(r.id) })
        .collect();
    let extra = vec![("ctor".to_string(), ctor.clone()), ("doc_keys".to_string(), get("doc_keys"))];
    let checks = api_checks(&names);
    ApiRun {
        mode: mode.key(),
        model_expected: model,
        model_observed: observed_model,
        ctor,
        names,
        absent,
        extra,
        checks,
    }
}

// ===========================================================================
// Report
// ===========================================================================

#[derive(Debug, Clone)]
pub struct HydrationReport {
    pub engine_path: String,
    pub engine_sha256: String,
    pub engine_size: u64,
    pub source_commit: Option<String>,
    pub js_backend: Option<String>,
    pub hydration: Vec<FixtureRun>,
    pub api: Vec<ApiRun>,
}

impl HydrationReport {
    /// Distinct DOM models actually observed across the API arms.
    pub fn api_models(&self) -> Vec<&'static str> {
        let mut seen: Vec<&'static str> = Vec::new();
        for r in &self.api {
            let m = match r.model_observed.as_str() {
                "native" => "native",
                "prelude" => "prelude",
                _ => continue,
            };
            if !seen.contains(&m) {
                seen.push(m);
            }
        }
        seen
    }

    /// The gate-level API claim: both DOM models were observed. A model that
    /// cannot be obtained is a FAIL with a name, never a silent skip - the
    /// two-model divergence is the bug this gate exists for.
    pub fn api_coverage_ok(&self) -> bool {
        let seen = self.api_models();
        seen.contains(&"native") && seen.contains(&"prelude")
    }

    /// Every gated check across both gates (including the coverage check).
    pub fn pass(&self) -> bool {
        self.hydration.iter().all(|r| r.pass())
            && self.api.iter().all(|r| r.pass())
            && self.api_coverage_ok()
    }
    fn api_coverage_check(&self) -> bool {
        self.api_coverage_ok()
    }
    pub fn failed_checks(&self) -> usize {
        self.hydration
            .iter()
            .map(|r| r.checks.iter().filter(|c| !c.pass).count())
            .sum::<usize>()
            + self
                .api
                .iter()
                .map(|r| r.checks.iter().filter(|c| !c.pass).count())
                .sum::<usize>()
            + if self.api.is_empty() || self.api_coverage_check() { 0 } else { 1 }
    }
    pub fn total_checks(&self) -> usize {
        self.hydration.iter().map(|r| r.checks.len()).sum::<usize>()
            + self.api.iter().map(|r| r.checks.len()).sum::<usize>()
            + if self.api.is_empty() { 0 } else { 1 }
    }
    /// `document.createEventObject` / `attachEvent` / `window.event` leaks.
    pub fn absent_violations(&self) -> usize {
        self.api
            .iter()
            .map(|r| r.absent.iter().filter(|n| !n.ok()).count())
            .sum()
    }
}

pub fn hydration_json(rep: &HydrationReport) -> Value {
    let mark = |c: &CheckRow| if c.pass { "PASS" } else { "FAIL" };
    json!({
        "wave": HYDRATION_WAVE,
        "gate": "hydration+api-surface",
        "engine": {
            "path": rep.engine_path,
            "size_bytes": rep.engine_size,
            "sha256": rep.engine_sha256,
            "source_commit": rep.source_commit,
        },
        "js_backend": rep.js_backend,
        "hydration": rep.hydration.iter().map(|r| json!({
            "mode": r.mode,
            "model": r.model,
            "fixture": r.fixture,
            "url": r.url,
            "elapsed_ms": r.elapsed_ms,
            "ready_state": r.diag.ready_state,
            "fixture_result": r.diag.result,
            "html_id": r.diag.html_id,
            "root_marker": r.diag.root_marker,
            "model_observed": r.diag.model,
            "body_len": r.diag.body_len,
            "extract_ok": r.extract_ok,
            "extract_len": r.extract_len,
            "page_errors": r.diag.page_errors,
            "steps": r.diag.steps,
            "checks": r.checks.iter().map(|c| json!({
                "name": c.name, "verdict": mark(c), "detail": c.detail
            })).collect::<Vec<_>>(),
            "pass": r.pass(),
        })).collect::<Vec<_>>(),
        "api": rep.api.iter().map(|r| json!({
            "mode": r.mode,
            "model_expected": r.model_expected,
            "model_observed": r.model_observed,
            "ctor": r.ctor,
            "names": r.names.iter().map(|n| json!({
                "id": n.id, "expect": n.expect, "observed": n.observed, "ok": n.ok()
            })).collect::<Vec<_>>(),
            "must_be_absent": r.absent.iter().map(|n| json!({
                "id": n.id, "expect": n.expect, "observed": n.observed, "ok": n.ok()
            })).collect::<Vec<_>>(),
            "extra": r.extra.iter().cloned().collect::<std::collections::BTreeMap<_, _>>(),
            "checks": r.checks.iter().map(|c| json!({
                "name": c.name, "verdict": mark(c), "detail": c.detail
            })).collect::<Vec<_>>(),
            "pass": r.pass(),
        })).collect::<Vec<_>>(),
        "api_models_observed": rep.api_models(),
        "api_both_models_covered": rep.api_coverage_ok(),
        "checks": rep.total_checks(),
        "failed_checks": rep.failed_checks(),
        "must_be_absent_violations": rep.absent_violations(),
        "pass": rep.pass(),
    })
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let t: String = s.chars().take(max).collect();
    format!("{}…", t)
}

fn short_sha(s: &str) -> String {
    if s.len() > 16 {
        format!("{}…", &s[..16])
    } else {
        s.to_string()
    }
}

/// The human table (per-check rows, then failure details).
pub fn render_hydration_table(rep: &HydrationReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "engine   : {} ({} B, sha256 {})\n",
        rep.engine_path,
        rep.engine_size,
        short_sha(&rep.engine_sha256)
    ));
    if let Some(c) = &rep.source_commit {
        out.push_str(&format!("commit   : {}\n", c));
    }
    out.push_str(&format!(
        "backend  : {}\n\n",
        rep.js_backend.as_deref().unwrap_or("engine default")
    ));

    out.push_str("## [1] HYDRATION\n");
    out.push_str("| arm | model | fixture | page-complete | hydration-ok | extracted-text | root-intact | no-missing-api | verdict |\n");
    out.push_str("|---|---|---|---|---|---|---|---|---|\n");
    for r in &rep.hydration {
        let cell = |name: &str| {
            r.checks
                .iter()
                .find(|c| c.name == name)
                .map(|c| if c.pass { "PASS" } else { "FAIL" })
                .unwrap_or("—")
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            r.mode,
            r.model,
            r.fixture,
            cell("page-complete"),
            cell("hydration-ok"),
            cell("extracted-text"),
            cell("root-intact"),
            cell("no-missing-api-error"),
            if r.pass() { "PASS" } else { "FAIL" }
        ));
    }
    out.push('\n');
    for r in &rep.hydration {
        for c in r.checks.iter().filter(|c| !c.pass) {
            out.push_str(&format!(
                "  FAIL {}/{}/{}: {} — {}\n",
                r.mode, r.model, r.fixture, c.name, clip(&c.detail, 300)
            ));
        }
    }
    out.push('\n');

    out.push_str("## [2] API SURFACE (curated Chrome-131 names, both models)\n");
    out.push_str("| arm | model expected | model observed | ctor | names | missing | verdict |\n");
    out.push_str("|---|---|---|---|---:|---:|---|\n");
    for r in &rep.api {
        let missing = r.names.iter().filter(|n| !n.ok()).count();
        out.push_str(&format!(
            "| {} | {} | {} | {} | {}/{} | {} | {} |\n",
            r.mode,
            r.model_expected,
            r.model_observed,
            if r.ctor.is_empty() { "-" } else { r.ctor.as_str() },
            r.names.len() - missing,
            r.names.len(),
            missing,
            if r.pass() { "PASS" } else { "FAIL" }
        ));
    }
    out.push('\n');
    for r in &rep.api {
        for c in r.checks.iter().filter(|c| !c.pass) {
            out.push_str(&format!(
                "  FAIL api/{}/{}: {} — {}\n",
                r.mode, r.model_expected, c.name, clip(&c.detail, 400)
            ));
        }
        let leaks: Vec<String> = r
            .absent
            .iter()
            .filter(|n| !n.ok())
            .map(|n| format!("{}={}", n.id, n.observed))
            .collect();
        if !leaks.is_empty() {
            out.push_str(&format!(
                "  note api/{}/{}: must-be-absent surface present (not gated): {}\n",
                r.mode,
                r.model_expected,
                leaks.join(", ")
            ));
        }
    }
    out.push('\n');
    let models = rep.api_models();
    out.push_str(&format!(
        "api models observed: {} (both required)\n",
        if models.is_empty() { "(none)".to_string() } else { models.join(", ") }
    ));
    if !rep.api.is_empty() && !rep.api_coverage_ok() {
        out.push_str("  FAIL api-coverage: both-models-covered — the curated surface was not measured on both DOM models\n");
    }
    out.push_str(&format!(
        "checks {} · failed {} · must-be-absent leaks {} (evidence, not gated)\n",
        rep.total_checks(),
        rep.failed_checks(),
        rep.absent_violations()
    ));
    out
}

// ===========================================================================
// CLI
// ===========================================================================

#[derive(Debug, Clone)]
pub struct HydrationConfig {
    pub engine_bin: Option<PathBuf>,
    pub artifact_dir: Option<PathBuf>,
    pub port: u16,
    pub js_backend: Option<String>,
    pub timeout: Duration,
    pub json_out: Option<String>,
    pub quiet: bool,
    pub gates: Vec<Gate>,
    pub modes: Vec<Mode>,
}

impl Default for HydrationConfig {
    fn default() -> Self {
        Self {
            engine_bin: None,
            artifact_dir: None,
            port: DEFAULT_HYDRATION_PORT,
            js_backend: None,
            timeout: Duration::from_millis(DEFAULT_NAV_TIMEOUT_MS),
            json_out: Some("kyvelix-wka18-hydration.json".to_string()),
            quiet: false,
            gates: vec![Gate::Hydration, Gate::Api],
            modes: vec![Mode::Extraction, Mode::Render],
        }
    }
}

pub const HYDRATION_USAGE: &str = "\
kyvelix-gate-runner hydration (alias: wka18) — hydration + API-surface gates, artifact-runnable

  --artifact DIR       release artifact directory containing the engine bin
                       (default engine: DIR/kyvelix; reads source-commit.txt +
                       kyvelix.sha256 provenance)
  --engine-bin PATH    engine binary (overrides --artifact and WPT_ENGINE_BIN)
  --port P             base CDP port; every arm uses P, P+1, … (default 10790)
  --js-backend KIND    engine --js-backend (default: engine default/auto)
  --modes LIST         extraction,render (default: both). extraction = the
                       published scraping config; render = extraction mode unset
                       (strict readyState=complete signal)
  --only LIST          hydration,api (default: both)
  --timeout-ms N       per-fixture navigation budget (default 20000)
  --json PATH          JSON report (PATH `-` prints JSON instead of the table)
  --quiet              suppress per-arm progress lines

Arms: {extraction,render} x {native,prelude KYVELIX_NATIVE_DOM} x {react19,nextjs}
fixtures. Checks per run: page-complete, hydration-ok (window.__fixtureResult),
extracted-text (Kyvelix.extract length >= the fixture's SSR visible text),
root-intact (no __error__/__next_error__ boundary, data-wka18 marker kept), and
no-missing-api-error (no page error naming a missing DOM/BOM API).

Exit codes: 0 = every gated check passed, 1 = a check failed, 2 = setup error.";

fn take<'a>(args: &'a [String], i: &mut usize, what: &str) -> Result<&'a str> {
    *i += 1;
    args.get(*i)
        .map(|s| s.as_str())
        .with_context(|| format!("{} needs a value", what))
}

/// Parse the args AFTER the `hydration`/`wka18` subcommand.
pub fn parse_hydration_args(args: &[String]) -> Result<Option<HydrationConfig>> {
    let mut cfg = HydrationConfig::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--artifact" => cfg.artifact_dir = Some(PathBuf::from(take(args, &mut i, "--artifact")?)),
            "--engine-bin" => {
                cfg.engine_bin = Some(PathBuf::from(take(args, &mut i, "--engine-bin")?))
            }
            "--port" => {
                cfg.port = take(args, &mut i, "--port")?
                    .parse()
                    .context("--port needs a port number")?
            }
            "--js-backend" => {
                let v = take(args, &mut i, "--js-backend")?;
                cfg.js_backend = if v.is_empty() { None } else { Some(v.to_string()) };
            }
            "--modes" => {
                let list = take(args, &mut i, "--modes")?;
                let mut modes = Vec::new();
                for name in list.split(',') {
                    if name.trim().is_empty() {
                        continue;
                    }
                    match Mode::parse(name) {
                        Some(m) => modes.push(m),
                        None => anyhow::bail!("unknown mode '{}' (extraction | render)", name),
                    }
                }
                if modes.is_empty() {
                    anyhow::bail!("--modes needs at least one mode");
                }
                cfg.modes = modes;
            }
            "--only" => {
                let list = take(args, &mut i, "--only")?;
                let mut gates = Vec::new();
                for name in list.split(',') {
                    if name.trim().is_empty() {
                        continue;
                    }
                    match Gate::parse(name) {
                        Some(g) => gates.push(g),
                        None => anyhow::bail!("unknown gate '{}' (hydration | api)", name),
                    }
                }
                if gates.is_empty() {
                    anyhow::bail!("--only needs at least one gate");
                }
                cfg.gates = gates;
            }
            "--timeout-ms" => {
                cfg.timeout = Duration::from_millis(
                    take(args, &mut i, "--timeout-ms")?
                        .parse()
                        .context("--timeout-ms needs milliseconds")?,
                )
            }
            "--json" => cfg.json_out = Some(take(args, &mut i, "--json")?.to_string()),
            "--quiet" => cfg.quiet = true,
            "--help" | "-h" => {
                println!("{}", HYDRATION_USAGE);
                return Ok(None);
            }
            other => anyhow::bail!("unknown argument: {} ({})", other, HYDRATION_USAGE),
        }
        i += 1;
    }
    Ok(Some(cfg))
}

fn ensure_port_free(port: u16) -> Result<()> {
    use std::net::SocketAddr;
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    match TcpStream::connect_timeout(&addr, Duration::from_millis(150)) {
        Ok(_) => anyhow::bail!("port {} is already in use — pick --port", port),
        Err(_) => Ok(()),
    }
}

/// How many engine spawns the configuration needs (for the port pre-flight).
/// Hydration arms are `modes x models`; the API gate runs one arm per model in
/// the shipped extraction config (where the native arena and the prelude JS DOM
/// both exist).
pub fn arm_count(cfg: &HydrationConfig) -> u16 {
    let mut n = 0u16;
    if cfg.gates.contains(&Gate::Hydration) {
        n += (cfg.modes.len() * MODELS.len()) as u16;
    }
    if cfg.gates.contains(&Gate::Api) {
        n += MODELS.len() as u16;
    }
    n.max(1)
}

async fn run_gate(cfg: &HydrationConfig, meta: &crate::verify::EngineMeta) -> Result<HydrationReport> {
    let server = HydrationServer::start().context("starting the WKA18 fixture server")?;
    let engine = meta.path.clone();
    let mut idx = 0u16;
    let mut hydration = Vec::new();
    if cfg.gates.contains(&Gate::Hydration) {
        for mode in &cfg.modes {
            for (model, env) in MODELS.iter().copied() {
                let port = cfg.port + idx;
                idx += 1;
                if !cfg.quiet {
                    println!("[wka18] hydration arm {}/{} on port {} …", mode.key(), model, port);
                }
                let runs = run_hydration_arm(
                    &engine,
                    &server,
                    *mode,
                    model,
                    env,
                    port,
                    cfg.js_backend.as_deref(),
                    cfg.timeout,
                )
                .await;
                hydration.extend(runs);
            }
        }
    }
    let mut api = Vec::new();
    if cfg.gates.contains(&Gate::Api) {
        // The API surface is measured in the shipped extraction config: that is
        // where the native arena and the prelude JS DOM both serve pages (the
        // native arena only exists in extraction mode). `KYVELIX_NATIVE_DOM`
        // forces each model; the observed model is recorded per arm and the
        // gate-level check requires both.
        let mode = Mode::Extraction;
        for (model, env) in MODELS.iter().copied() {
            let port = cfg.port + idx;
            idx += 1;
            if !cfg.quiet {
                println!("[wka18] api arm force-{} on port {} …", model, port);
            }
            let run = run_api_arm(
                &engine,
                &server,
                mode,
                model,
                env,
                port,
                cfg.js_backend.as_deref(),
                cfg.timeout,
            )
            .await;
            api.push(run);
        }
    }
    Ok(HydrationReport {
        engine_path: meta.path.clone(),
        engine_sha256: meta.sha256.clone(),
        engine_size: meta.size_bytes,
        source_commit: meta.source_commit.clone(),
        js_backend: cfg.js_backend.clone(),
        hydration,
        api,
    })
}

/// `kyvelix-gate-runner hydration` / `wka18` entry point. Returns the process
/// exit code (0 pass, 1 check failure, 2 setup).
pub fn hydration_main(args: &[String]) -> i32 {
    let cfg = match parse_hydration_args(args) {
        Ok(Some(c)) => c,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("[wka18] argument error: {}\n{}", e, HYDRATION_USAGE);
            return 2;
        }
    };
    let vc = VerifyConfig {
        engine_bin: cfg.engine_bin.clone(),
        artifact_dir: cfg.artifact_dir.clone(),
        ..Default::default()
    };
    let meta = match resolve_engine_meta(&vc) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[wka18] setup error: {:#}", e);
            return 2;
        }
    };
    let arms = arm_count(&cfg);
    for p in 0..arms {
        if let Err(e) = ensure_port_free(cfg.port + p) {
            eprintln!("[wka18] setup error: {:#}", e);
            return 2;
        }
    }
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[wka18] failed to build the tokio runtime: {}", e);
            return 2;
        }
    };
    let report = match runtime.block_on(run_gate(&cfg, &meta)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[wka18] runtime error: {:#}", e);
            return 2;
        }
    };
    let doc = hydration_json(&report);
    let pretty = serde_json::to_string_pretty(&doc).unwrap_or_default();
    let mut json_to_stdout = false;
    match cfg.json_out.as_deref() {
        Some("-") => {
            json_to_stdout = true;
            println!("{}", pretty);
        }
        Some(path) => {
            print!("{}", render_hydration_table(&report));
            match std::fs::write(path, &pretty) {
                Ok(_) => println!("\n[wka18] json={}", path),
                Err(e) => eprintln!("[wka18] could not write {}: {}", path, e),
            }
        }
        None => print!("{}", render_hydration_table(&report)),
    }
    let verdict = if report.pass() { "PASS" } else { "FAIL" };
    if !json_to_stdout {
        println!(
            "[wka18] checks {} failed {} | WKA18_HYDRATION_DONE",
            report.total_checks(),
            report.failed_checks()
        );
        println!(
            "[wka18] hydration arms {} · api arms {} | WKA18_GATE_{}",
            report.hydration.len(),
            report.api.len(),
            verdict
        );
    }
    if report.pass() {
        0
    } else {
        1
    }
}

// ===========================================================================
// Tests (no engine required)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_route_resolves_with_a_content_type() {
        for path in [
            "/",
            "/react19.html",
            "/nextjs.html",
            "/api.html",
        ] {
            let (ctype, body) = route(path).unwrap_or_else(|| panic!("route {} missing", path));
            assert!(ctype.contains("text/html"), "{} ctype {}", path, ctype);
            assert!(!body.is_empty(), "{} has an empty body", path);
        }
        assert!(route("/nope").is_none());
    }

    /// Both fixtures carry the WKA18 contract: the error trap, the post-parse
    /// sentinel, the root marker and the framework's own error-boundary value.
    #[test]
    fn fixtures_carry_the_wka18_contract() {
        let react = react19_full();
        assert!(react.contains("<div id=\"root\" data-wka18=\"react19\">"));
        assert!(react.contains("window.__pageErrors = []"));
        assert!(react.contains("window.__wka18Parsed = 'dcl'"));
        assert!(react.contains("document.documentElement.id = '__error__'"));
        assert!(react.contains("window.__fixtureResult = 'HYDRATED_OK'"));
        assert!(react.contains("visualViewport.addEventListener"));
        assert!(react.contains(".after(") && react.contains(".before(") && react.contains(".replaceWith("));
        assert!(!react.contains("HEAD_TRAP_PLACEHOLDER"));

        let next = nextjs_full();
        assert!(next.contains("<div id=\"__next\" data-wka18=\"nextjs\">"));
        assert!(next.contains("window.__pageErrors = []"));
        assert!(next.contains("document.documentElement.id = '__next_error__'"));
        assert!(next.contains("window.__fixtureResult = 'HYDRATED_OK'"));
        assert!(next.contains("__NEXT_DATA__"));
        assert!(!next.contains("HEAD_TRAP_PLACEHOLDER"));
    }

    /// The probe expression is generated from the table: every curated name and
    /// the model classifier are present, and no placeholder survived.
    #[test]
    fn api_probe_expr_covers_every_curated_name() {
        let e = api_probe_expr();
        for r in API_NAMES.iter().chain(ABSENT_NAMES.iter()) {
            assert!(e.contains(r.id), "probe missing {}", r.id);
            assert!(e.contains(&format!("{:?}", r.id)), "probe key {} not quoted", r.id);
        }
        assert!(e.contains("out.model"));
        assert!(e.contains("Object.keys"));
        assert!(e.ends_with("return JSON.stringify(out);})()"));
        // The generation must not leave a fixture placeholder behind.
        assert!(!e.contains("HEAD_TRAP_PLACEHOLDER"));
    }

    /// The curated list is the WKA11 "actually broke sites" set.
    #[test]
    fn curated_list_contains_the_site_breaking_names() {
        let ids: Vec<&str> = API_NAMES.iter().map(|r| r.id).collect();
        for want in [
            "Element.after",
            "Element.before",
            "Element.replaceWith",
            "Text.after",
            "Comment.after",
            "visualViewport.addEventListener",
            "visualViewport.removeEventListener",
            "ResizeObserver.observe",
            "ResizeObserver.unobserve",
            "ResizeObserver.disconnect",
            "document.fonts.add",
            "document.fonts.load",
            "document.fonts.check",
            "document.fonts.size",
            "document.fonts.iterator",
            "performance.addEventListener",
            "screen.addEventListener",
            "document.fonts.addEventListener",
        ] {
            assert!(ids.contains(&want), "missing curated name {}", want);
        }
        // `createEventObject` is Chrome-absent, so it must not be gated present.
        assert!(!ids.contains(&"document.createEventObject"));
        assert!(ABSENT_NAMES.iter().any(|r| r.id == "document.createEventObject"));
    }

    #[test]
    fn visible_len_collapses_whitespace() {
        // Non-whitespace characters only (block joins cannot change it).
        assert_eq!(visible_len("  a  b\n\tc  "), 3);
        assert_eq!(visible_len(""), 0);
        assert_eq!(visible_len("abc"), 3);
        assert_eq!(text_threshold(&FIXTURES[0]), 66);
        assert_eq!(text_threshold(&FIXTURES[1]), 41);
    }

    fn healthy_diag(url: &str) -> Diag {
        Diag {
            href: url.to_string(),
            ready_state: "complete".to_string(),
            parsed: "dcl".to_string(),
            html_id: String::new(),
            result: "HYDRATED_OK".to_string(),
            root_marker: "react19".to_string(),
            model: "native".to_string(),
            body_len: 120,
            body_has_error_text: false,
            steps: vec![
                vec!["createEventObject".into(), "ok".into(), "undefined".into()],
                vec!["after".into(), "ok".into(), "boolean".into()],
            ],
            page_errors: Vec::new(),
        }
    }

    fn verdict(rows: &[CheckRow], name: &str) -> bool {
        rows.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("{} row", name)).pass
    }

    #[test]
    fn healthy_run_passes_every_check() {
        let url = "http://127.0.0.1:1/react19.html";
        let d = healthy_diag(url);
        let rows = evaluate_fixture(&FIXTURES[0], Mode::Render, url, &d, true, 90, 30.0);
        assert_eq!(rows.len(), 5);
        for r in &rows {
            assert!(r.pass, "{} failed: {}", r.name, r.detail);
        }
    }

    /// The exact real-world failure: the fixture's error boundary replaced the
    /// document, so hydration, text, root and (usually) the missing-API scan
    /// all fail together.
    #[test]
    fn error_boundary_run_fails_the_boundary_checks() {
        let url = "http://127.0.0.1:1/react19.html";
        let mut d = healthy_diag(url);
        d.html_id = "__error__".to_string();
        d.result = "ERROR_BOUNDARY".to_string();
        d.root_marker = String::new();
        d.body_has_error_text = true;
        d.body_len = 59;
        d.steps = vec![
            vec!["after".into(), "THROW".into(), "TypeError: list.firstChild.after is not a function".into()],
        ];
        let rows = evaluate_fixture(&FIXTURES[0], Mode::Render, url, &d, true, 59, 30.0);
        assert!(!verdict(&rows, "hydration-ok"));
        assert!(!verdict(&rows, "root-intact"));
        assert!(!verdict(&rows, "no-missing-api-error"));
        assert!(!verdict(&rows, "extracted-text"), "59 < 66 must fail the text gate");
        // `page-complete` can still be true: the document did finish parsing.
        assert!(verdict(&rows, "page-complete"));
    }

    /// Extraction mode accepts the fixture's own post-parse sentinel because the
    /// mode suppresses the load tail; render mode is strict.
    #[test]
    fn page_complete_rule_is_mode_specific() {
        let url = "http://127.0.0.1:1/react19.html";
        let mut d = healthy_diag(url);
        d.ready_state = "interactive".to_string();
        let extract = evaluate_fixture(&FIXTURES[0], Mode::Extraction, url, &d, true, 90, 10.0);
        assert!(verdict(&extract, "page-complete"), "sentinel must satisfy extraction mode");
        let render = evaluate_fixture(&FIXTURES[0], Mode::Render, url, &d, true, 90, 10.0);
        assert!(!verdict(&render, "page-complete"), "render mode is strict");

        // A wrong href never counts.
        let other = healthy_diag("http://127.0.0.1:1/nextjs.html");
        let rows = evaluate_fixture(&FIXTURES[0], Mode::Render, url, &other, true, 90, 10.0);
        assert!(!verdict(&rows, "page-complete"));
    }

    #[test]
    fn missing_api_detection_matches_the_real_messages() {
        for (msg, want) in [
            ("TypeError: c.after is not a function", true),
            ("ReferenceError: visualViewport is not defined", true),
            ("TypeError: Cannot read properties of undefined (reading 'observe')", true),
            ("TypeError: x is not a constructor", true),
            ("Error: boom", false),
        ] {
            let d = Diag { page_errors: vec![msg.to_string()], ..Diag::default() };
            assert_eq!(first_missing_api(&d).is_some(), want, "{}", msg);
        }
        // A step throw is also scanned.
        let d = Diag {
            steps: vec![vec!["vv".into(), "THROW".into(), "TypeError: fn is not a function".into()]],
            ..Diag::default()
        };
        assert!(first_missing_api(&d).unwrap().contains("step vv"));
    }

    #[test]
    fn api_checks_gate_every_missing_name() {
        let names = vec![
            ApiNameResult { id: "Element.after", expect: "function", observed: "function".into() },
            ApiNameResult { id: "visualViewport.addEventListener", expect: "function", observed: "undefined".into() },
        ];
        let rows = api_checks(&names);
        assert_eq!(rows.len(), 1);
        assert!(!verdict(&rows, "api-surface"));
        assert!(rows[0].detail.contains("visualViewport.addEventListener=undefined"));

        let present = vec![
            ApiNameResult { id: "Element.after", expect: "function", observed: "function".into() },
            ApiNameResult { id: "visualViewport.addEventListener", expect: "function", observed: "function".into() },
            ApiNameResult { id: "document.fonts.size", expect: "number", observed: "number".into() },
        ];
        assert!(verdict(&api_checks(&present), "api-surface"));
        // A `typeof` string is what is compared: a function SOURCE is not a
        // `typeof` answer and must not satisfy the check.
        let source = vec![ApiNameResult {
            id: "Element.after",
            expect: "function",
            observed: "function childNodeAfter() { [native code] }".into(),
        }];
        assert!(!verdict(&api_checks(&source), "api-surface"));
    }

    #[test]
    fn report_pass_requires_both_gates() {
        let url = "http://127.0.0.1:1/react19.html";
        let good = FixtureRun {
            mode: "render",
            model: "native",
            fixture: "react19",
            url: url.to_string(),
            diag: healthy_diag(url),
            extract_ok: true,
            extract_len: 90,
            elapsed_ms: 12.0,
            checks: evaluate_fixture(&FIXTURES[0], Mode::Render, url, &healthy_diag(url), true, 90, 12.0),
        };
        let api = ApiRun {
            mode: "render",
            model_expected: "native",
            model_observed: "native".into(),
            ctor: "HTMLElement".into(),
            names: API_NAMES
                .iter()
                .map(|r| ApiNameResult { id: r.id, expect: r.expect, observed: r.expect.into() })
                .collect(),
            absent: ABSENT_NAMES
                .iter()
                .map(|r| ApiNameResult { id: r.id, expect: r.expect, observed: "object".into() })
                .collect(),
            extra: Vec::new(),
            checks: api_checks(&API_NAMES.iter().map(|r| ApiNameResult { id: r.id, expect: r.expect, observed: r.expect.into() }).collect::<Vec<_>>()),
        };
        let mut prelude = api.clone();
        prelude.model_expected = "prelude";
        prelude.model_observed = "prelude".into();
        let rep = HydrationReport {
            engine_path: "fake".into(),
            engine_sha256: "0".repeat(64),
            engine_size: 1,
            source_commit: None,
            js_backend: None,
            hydration: vec![good.clone()],
            api: vec![api.clone(), prelude],
        };
        assert!(rep.pass());
        assert_eq!(rep.failed_checks(), 0);
        assert!(rep.api_coverage_ok());

        // One model only: the gate-level coverage check fails (two-model
        // divergence is the bug, so a single model is not proof).
        let single = HydrationReport { api: vec![api.clone()], ..rep.clone() };
        assert!(!single.api_coverage_ok());
        assert!(!single.pass());
        assert_eq!(single.failed_checks(), 1);
        // Must-be-absent leaks are evidence, never gated (3 names x 2 arms).
        assert_eq!(rep.absent_violations(), 6);
        assert!(render_hydration_table(&rep).contains("must-be-absent leaks 6"));
        assert!(hydration_json(&rep)["pass"].as_bool().unwrap());

        let mut broken = rep.clone();
        broken.hydration[0].checks[1].pass = false;
        assert!(!broken.pass());
        assert_eq!(broken.failed_checks(), 1);
        assert!(!hydration_json(&broken)["pass"].as_bool().unwrap());
    }

    #[test]
    fn arm_count_covers_every_spawn() {
        let cfg = HydrationConfig::default();
        // hydration: 2 modes x 2 models = 4; api: 2 (extraction x both models)
        assert_eq!(arm_count(&cfg), 6);
        let mut only_hydration = cfg.clone();
        only_hydration.gates = vec![Gate::Hydration];
        only_hydration.modes = vec![Mode::Extraction];
        assert_eq!(arm_count(&only_hydration), 2);
        let mut only_api = cfg.clone();
        only_api.gates = vec![Gate::Api];
        assert_eq!(arm_count(&only_api), 2);
    }

    #[test]
    fn usage_and_parsing_agree() {
        let args: Vec<String> = ["--only", "api", "--modes", "render", "--port", "10888"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let cfg = parse_hydration_args(&args).expect("parse").expect("cfg");
        assert_eq!(cfg.gates, vec![Gate::Api]);
        assert_eq!(cfg.modes, vec![Mode::Render]);
        assert_eq!(cfg.port, 10888);
        assert!(parse_hydration_args(&["--only".into(), "nope".into()]).is_err());
        assert!(parse_hydration_args(&["--modes".into(), "nope".into()]).is_err());
        assert!(HYDRATION_USAGE.contains("Exit codes"));
    }

    #[test]
    fn server_serves_the_embedded_corpus_over_loopback() {
        let s = HydrationServer::start().expect("server");
        for (path, want) in [
            ("/react19.html", "data-wka18=\"react19\""),
            ("/nextjs.html", "data-wka18=\"nextjs\""),
            ("/api.html", API_MARKER),
        ] {
            let body = ureq::get(&s.url(path)).call().expect("GET").into_string().expect("body");
            assert!(body.contains(want), "{} missing {}", path, want);
        }
        assert!(ureq::get(&s.url("/missing")).call().is_err());
    }
}
