//! KYVELIX-W763A: the offline loopback fixture corpus shared by the two new
//! `kyvelix-gate-runner verify` gates ([`crate::verify_fp`] fingerprint gate and
//! [`crate::verify_frame`] frame-realm perf gate).
//!
//! Everything a release reviewer needs is **embedded in the gate-runner
//! binary** — probe pages, the iframe child realm, the dedicated worker and the
//! two frame-heavy fixtures — and served from a `127.0.0.1` socket that this
//! module owns. No repo checkout, no `node`, no `python3 -m http.server`, no
//! third-party network: the gates run from prebuilt bins only.
//!
//! The pages are the W750A probe corpus (`/tmp/opencode/w750a/probes`) with the
//! W752A/W757A corrections folded in:
//!
//! * the canvas hash is sampled **after every GL step** (create → `getParameter`
//!   → `getSupportedExtensions` → `getExtension` → `MAX_TEXTURE_SIZE` →
//!   viewport/clear → `drawArrays`) because the W752A bug flipped the 2D hash on
//!   the *first* `gl.getParameter()`, not on `getContext`;
//! * the child realm is a real same-origin document (`/child.html`) so the
//!   top-vs-iframe equality is measured across two realm installs;
//! * the worker is a real dedicated worker (its own realm) — the W752A worker
//!   tell was "constructor exists, round trip times out";
//! * `__ky*` leak scanning happens on `Object.keys`, `getOwnPropertyNames` and
//!   `in` (a name on the prototype chain is invisible to `keys`);
//! * every value is coerced in JS to a string/number/bool so the engine's
//!   `undefined`-as-`{"type":"undefined"}` CDP serialization cannot produce a
//!   shape the Rust side misreads.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;

use crate::harness::CdpClient;

/// Fingerprint probe page (W750A corpus + W752A/W757A corrections).
pub const PROBE_HTML: &str = r##"<!doctype html>
<html><head><meta charset="utf-8"><title>kyvelix fp gate</title></head>
<body><div id="host">fp-gate</div>
<script>
(function () {
  function hashCanvas() {
    var c = document.createElement('canvas');
    c.width = 240; c.height = 60;
    var x = c.getContext('2d');
    if (!x) { return 0; }
    x.textBaseline = 'top';
    x.font = '14px Arial';
    x.fillStyle = '#f60'; x.fillRect(10, 10, 80, 20);
    x.fillStyle = '#069'; x.fillText('Kyvelix W750A', 2, 30);
    x.beginPath(); x.arc(120, 30, 15, 0, Math.PI * 2);
    x.fillStyle = 'rgba(102,204,0,0.7)'; x.fill();
    var d = x.getImageData(0, 0, 240, 60).data;
    var h = 0;
    for (var i = 0; i < d.length; i += 4) {
      h = (Math.imul(h, 31) + d[i] + d[i + 1] * 3 + d[i + 2] * 7 + d[i + 3] * 11) | 0;
    }
    return h >>> 0;
  }
  function hashStr(s) {
    var h = 0;
    for (var i = 0; i < s.length; i++) { h = (Math.imul(h, 31) + s.charCodeAt(i)) | 0; }
    return h >>> 0;
  }
  function glStr(gl, name) {
    try {
      var v = gl.getParameter(gl[name]);
      if (typeof v === 'string') { return v; }
      return String(v);
    } catch (e) { return 'ERR'; }
  }
  function tzString() {
    try { return String(Intl.DateTimeFormat().resolvedOptions().timeZone || ''); } catch (e) { return ''; }
  }
  function syncPart(out) {
    // ---- canvas stability across the GL init sequence (W752A #2, W757A #1)
    var steps = [];
    steps.push(hashCanvas());
    var g = null;
    try {
      var c1 = document.createElement('canvas');
      g = c1.getContext('webgl') || c1.getContext('experimental-webgl');
    } catch (e) { out.err.push('glctx:' + String(e).slice(0, 60)); g = null; }
    steps.push(hashCanvas());
    var webgl = { supported: !!g };
    var exts = [];
    if (g) {
      try { g.getParameter(g.VERSION); } catch (e) {}
      steps.push(hashCanvas());
      try { exts = g.getSupportedExtensions() || []; } catch (e) { exts = []; }
      steps.push(hashCanvas());
      try { g.getExtension('WEBGL_debug_renderer_info'); } catch (e) {}
      steps.push(hashCanvas());
      try { g.getParameter(g.MAX_TEXTURE_SIZE); } catch (e) {}
      steps.push(hashCanvas());
      var g2 = null;
      try {
        var c2 = document.createElement('canvas');
        c2.width = 64; c2.height = 64;
        g2 = c2.getContext('webgl');
      } catch (e) { g2 = null; }
      if (g2) {
        try {
          g2.viewport(0, 0, 64, 64);
          g2.clearColor(0.1, 0.2, 0.3, 1.0);
          g2.clear(g2.COLOR_BUFFER_BIT);
        } catch (e) {}
        try {
          var b = g2.createBuffer();
          g2.bindBuffer(g2.ARRAY_BUFFER, b);
          g2.bufferData(g2.ARRAY_BUFFER, new Float32Array([0, 0, 1, 0, 0, 1]), g2.STATIC_DRAW);
          g2.drawArrays(g2.TRIANGLES, 0, 3);
        } catch (e) {}
      }
      steps.push(hashCanvas());
      webgl.vendor = glStr(g, 'VENDOR');
      webgl.renderer = glStr(g, 'RENDERER');
      webgl.version = glStr(g, 'VERSION');
      webgl.maxTexture = (function () {
        try { return String(g.getParameter(g.MAX_TEXTURE_SIZE)); } catch (e) { return 'ERR'; }
      })();
      webgl.extCount = exts.length;
      webgl.extHash = hashStr(exts.slice().sort().join(','));
      var dbg = null;
      try { dbg = g.getExtension('WEBGL_debug_renderer_info'); } catch (e) { dbg = null; }
      webgl.unmaskedVendor = dbg ? glStr(g, 'UNMASKED_VENDOR_WEBGL') : 'no-dbg';
      webgl.unmaskedRenderer = dbg ? glStr(g, 'UNMASKED_RENDERER_WEBGL') : 'no-dbg';
      webgl.paramsHash = hashStr([
        webgl.vendor, webgl.renderer, webgl.version, webgl.maxTexture,
        String(webgl.extCount), String(webgl.extHash), webgl.unmaskedRenderer
      ].join('|'));
    }
    var stable = true;
    for (var s = 1; s < steps.length; s++) { if (steps[s] !== steps[0]) { stable = false; } }
    out.canvas = { steps: steps, hash: steps[0], stable: stable };

    // ---- globals leak (W752A #1): keys + own names + `in`
    var keys = [];
    var own = [];
    try { keys = Object.keys(window); } catch (e) { keys = []; }
    try { own = Object.getOwnPropertyNames(window); } catch (e) { own = []; }
    var names = keys.concat(own);
    var ky = [];
    var sus = [];
    var reKy = /__ky/i;
    var reSus = /quickjs|qjs|kyvelix|kyv|javascriptcore|node|bun|deno|__ky/i;
    for (var i = 0; i < names.length; i++) {
      var nm = String(names[i]);
      if (reKy.test(nm) && ky.indexOf(nm) < 0) { ky.push(nm); }
      if (reSus.test(nm) && sus.indexOf(nm) < 0) { sus.push(nm); }
    }
    var inNames = [
      '__kyScriptMark', '__kyParsePerfSpan', '__kyDocOriginFor', '__kyResolveReferrerUrl',
      '__kyCspReferrerPolicy', '__kyI', '__kyNamedParseSyncVer', '__kyTrustedDispatch',
      '__kyvelix_hit_test', '__kyInstallCanvas2D', '__kyNoisePixels', '__kyCanvasGLOnly'
    ];
    var inLeaks = [];
    for (var j = 0; j < inNames.length; j++) {
      try { if (inNames[j] in window) { inLeaks.push(inNames[j]); } } catch (e) {}
    }
    out.globals = {
      keys: keys.length, own: own.length,
      ky: ky.slice(0, 12), kyCount: ky.length,
      sus: sus.slice(0, 12), susCount: sus.length,
      inLeaks: inLeaks
    };

    // ---- document.all trio (W752A #5) + performance tag + timeOrigin
    out.docAll = {
      type: typeof document.all,
      truthy: !!document.all,
      eqNull: (document.all == null)
    };
    out.perf = { tag: String(Object.prototype.toString.call(performance)), skewMs: -1e12 };
    try {
      var skew = Date.now() - (performance.timeOrigin + performance.now());
      out.perf.skewMs = (typeof skew === 'number' && isFinite(skew)) ? skew : -1e12;
    } catch (e) { out.perf.skewMs = -1e12; }

    // ---- UA stylesheet: body margin (W752A #12)
    try {
      var cs = getComputedStyle(document.body);
      out.css = { marginTop: String(cs.marginTop) };
    } catch (e) {
      out.css = { marginTop: 'ERR:' + String(e).slice(0, 40) };
    }

    out.meta = {
      ua: String(navigator.userAgent),
      platform: String(navigator.platform),
      hwc: Number(navigator.hardwareConcurrency || 0),
      tz: tzString()
    };
    return webgl;
  }
  function runWorker(out, resolve) {
    var fin = false;
    var w = null;
    var tmr = setTimeout(function () { done({ ok: false, note: 'worker-timeout' }); }, 5000);
    function done(res) {
      if (fin) { return; }
      fin = true;
      try { clearTimeout(tmr); } catch (e) {}
      out.worker = res;
      try { if (w && w.terminate) { w.terminate(); } } catch (e) {}
      resolve(out);
    }
    try { w = new Worker('/worker.js'); } catch (e) {
      return done({ ok: false, note: 'worker-ctor:' + String(e).slice(0, 60) });
    }
    w.onmessage = function (ev) {
      var d = (ev && ev.data) ? ev.data : {};
      done({
        ok: d.ok === true,
        note: String(d.tag || ''),
        ua: String(d.ua || ''),
        tz: String(d.tz || '')
      });
    };
    w.onerror = function (ev) {
      var m = (ev && (ev.message || ev)) || '';
      done({ ok: false, note: 'worker-error:' + String(m).slice(0, 60) });
    };
    w.postMessage({ ping: 1 });
  }
  function runIframe(out, resolve) {
    var f = document.createElement('iframe');
    f.style.display = 'none';
    f.src = '/child.html';
    var fin = false;
    var tmr = setTimeout(function () { done({ ok: false, note: 'iframe-timeout', hash: 0, ua: '' }); }, 5000);
    function done(res) {
      if (fin) { return; }
      fin = true;
      try { clearTimeout(tmr); } catch (e) {}
      out.iframe = res;
      try { if (f.parentNode) { f.parentNode.removeChild(f); } } catch (e) {}
      runWorker(out, resolve);
    }
    f.onload = function () {
      try {
        var w = f.contentWindow;
        var h = 0;
        try { h = (w && typeof w.childCanvasHash === 'function') ? (w.childCanvasHash() >>> 0) : 0; } catch (e) { h = 0; }
        var ua = '';
        try { ua = String(w.navigator.userAgent); } catch (e) { ua = ''; }
        done({ ok: h !== 0, hash: h, ua: ua, note: 'loaded' });
      } catch (e) {
        done({ ok: false, note: 'iframe-err:' + String(e).slice(0, 60), hash: 0, ua: '' });
      }
    };
    document.body.appendChild(f);
  }
  window.fpGateProbe = function () {
    return new Promise(function (resolve) {
      var out = { ok: true, err: [] };
      try {
        out.webgl = syncPart(out);
      } catch (e) {
        out.err.push('sync:' + String(e).slice(0, 80));
        out.canvas = { steps: [], hash: 0, stable: false };
        out.webgl = { supported: false };
        out.globals = { keys: 0, own: 0, ky: [], kyCount: 0, sus: [], susCount: 0, inLeaks: [] };
        out.docAll = { type: '', truthy: true, eqNull: false };
        out.perf = { tag: '', skewMs: -1e12 };
        out.css = { marginTop: '' };
        out.meta = { ua: '', platform: '', hwc: 0, tz: '' };
      }
      runIframe(out, resolve);
    });
  };
})();
</script>
</body></html>
"##;

/// Same-origin child realm for the top-vs-iframe canvas equality check.
pub const CHILD_HTML: &str = r##"<!doctype html>
<html><head><meta charset="utf-8"><title>kyvelix fp child</title></head>
<body>child
<script>
window.childCanvasHash = function () {
  var c = document.createElement('canvas');
  c.width = 240; c.height = 60;
  var x = c.getContext('2d');
  if (!x) { return 0; }
  x.textBaseline = 'top';
  x.font = '14px Arial';
  x.fillStyle = '#f60'; x.fillRect(10, 10, 80, 20);
  x.fillStyle = '#069'; x.fillText('Kyvelix W750A', 2, 30);
  x.beginPath(); x.arc(120, 30, 15, 0, Math.PI * 2);
  x.fillStyle = 'rgba(102,204,0,0.7)'; x.fill();
  var d = x.getImageData(0, 0, 240, 60).data;
  var h = 0;
  for (var i = 0; i < d.length; i += 4) {
    h = (Math.imul(h, 31) + d[i] + d[i + 1] * 3 + d[i + 2] * 7 + d[i + 3] * 11) | 0;
  }
  return h >>> 0;
};
</script>
</body></html>
"##;

/// Dedicated worker: a round trip in a second realm (W752A #6).
pub const WORKER_JS: &str = r##"self.onmessage = function () {
  var out = { ok: true, tag: 'w763a' };
  try { out.ua = String(navigator.userAgent); } catch (e) { out.ua = ''; }
  try { out.platform = String(navigator.platform); } catch (e) { out.platform = ''; }
  try { out.hc = Number(navigator.hardwareConcurrency || 0); } catch (e) { out.hc = 0; }
  try { out.tz = String(Intl.DateTimeFormat().resolvedOptions().timeZone || ''); } catch (e) { out.tz = ''; }
  postMessage(out);
};
"##;

/// Frame-heavy fixture: `window.frameGateRun(n)` appends `n` `about:blank`
/// iframes from ONE timer callback (the W759A measurement shape) and reports
/// the engine-side `performance.now()` total, the per-realm unit and the
/// per-iframe deltas. Touching `contentWindow.document` charges a realm that
/// the engine initialises lazily to the frame that created it.
pub const FRAMES_HTML: &str = r##"<!doctype html>
<html><head><meta charset="utf-8"><title>kyvelix frame-heavy fixture</title></head>
<body><div id="host">frames</div>
<script>
window.frameGateRun = function (n) {
  return new Promise(function (resolve) {
    var host = document.getElementById('host');
    var deltas = [];
    var t0 = 0;
    var done = 0;
    // Frames are created in chunks of CHUNK per timer tick. One synchronous
    // loop of 20 is the W759A shape, but on a regressed pin that single
    // callback is long enough for the engine's own script watchdog to interrupt
    // it ("TimeoutError: Execution timed out"), which loses the measurement.
    // Chunking keeps every callback short while the reported total still spans
    // the whole 20-frame install (the pump between ticks is on the same clock).
    var CHUNK = 4;
    function tick() {
      if (done === 0) { t0 = performance.now(); }
      var stop = Math.min(done + CHUNK, n);
      for (; done < stop; done++) {
        var ts = performance.now();
        var f = document.createElement('iframe');
        f.src = 'about:blank';
        host.appendChild(f);
        try {
          var w = f.contentWindow;
          if (w && w.document) { w.document.title = 'r' + done; }
        } catch (e) {}
        deltas.push(performance.now() - ts);
      }
      if (done < n) { setTimeout(tick, 0); return; }
      var total = performance.now() - t0;
      resolve({
        n: n,
        total: total,
        perRealm: (n > 0) ? (total / n) : 0,
        deltas: deltas
      });
    }
    setTimeout(tick, 0);
  });
};
// Fire-and-poll entry point: a 20-frame run legitimately takes >10 s on a
// regressed pin, and the engine's `awaitPromise` settle budget is 10 s
// (cdp `settle_eval_state`), which would replace the measurement with
// "TimeoutError: Execution timed out". `frameGateStart` returns immediately and
// publishes its result here; the driver polls `frameGatePoll()` instead of
// awaiting one long promise.
window.frameGateStart = function (n) {
  window.__frameGateResult = { done: false, n: n, total: 0, perRealm: 0, deltas: [] };
  frameGateRun(n).then(function (r) {
    r.done = true;
    window.__frameGateResult = r;
  }, function (e) {
    window.__frameGateResult = {
      done: true, n: n, total: 0, perRealm: 0, deltas: [], error: String(e)
    };
  });
  return true;
};
window.frameGatePoll = function () {
  return window.__frameGateResult || null;
};
</script>
</body></html>
"##;

/// Plain control page: the same body skeleton with no iframes, so the frame
/// gate can separate "the page is slow" from "the frames are slow".
pub const PLAIN_HTML: &str = r##"<!doctype html>
<html><head><meta charset="utf-8"><title>kyvelix plain fixture</title></head>
<body><div id="host">plain</div>
<script>
window.plainGateRun = function () {
  return Promise.resolve({ n: 0, total: 0, perRealm: 0, deltas: [] });
};
</script>
</body></html>
"##;

/// Open a fresh target, navigate it to `url`, and wait until **that fixture
/// document** is loaded.
///
/// The `location.href` comparison is essential: a target created at
/// `about:blank` already reports `readyState === 'complete'` for the *previous*
/// document, so a bare readyState poll can observe the blank document and then
/// evaluate the probe in a realm the fixture's inline script never ran in
/// ("helper never defined" — an infrastructure error dressed as a gate
/// failure). Both conditions must hold: the URL is the fixture and the document
/// is complete.
///
/// Returns `(target_id, session_id, nav→ready ms)`; the caller owns the target.
pub async fn open_target_at(cdp: &mut CdpClient, url: &str) -> Result<(String, String, f64)> {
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
        .await?;
    if let Some(err) = nav.get("errorText") {
        let _ = cdp
            .call("Target.closeTarget", json!({ "targetId": target }), None)
            .await;
        anyhow::bail!("Page.navigate {} failed: {}", url, err);
    }
    for _ in 0..400 {
        let ready = cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": "[String(location.href), String(document.readyState)]",
                    "returnByValue": true
                }),
                Some(&session),
            )
            .await
            .ok()
            .and_then(|v| {
                let arr = v.get("result")?.get("value")?.as_array()?.clone();
                let href = arr.first().and_then(|x| x.as_str()).unwrap_or("");
                let state = arr.get(1).and_then(|x| x.as_str()).unwrap_or("");
                Some(href.starts_with(url) && state == "complete")
            })
            .unwrap_or(false);
        if ready {
            return Ok((target, session, started.elapsed().as_secs_f64() * 1000.0));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _ = cdp
        .call("Target.closeTarget", json!({ "targetId": target }), None)
        .await;
    anyhow::bail!("fixture {} never reached readyState=complete", url);
}

/// An `awaitPromise` expression that calls a fixture helper **once the page's
/// inline script has defined it**.
///
/// `document.readyState === 'complete'` is polled before this runs, but the
/// engine's page-script execution is not required to be finished at that point,
/// and a bare `fpGateProbe()` would then fail with "not a function" — an
/// infrastructure error masquerading as a gate failure. The wrapper retries for
/// ~2 s and rejects with a precise message if the helper never appears, so a
/// missing helper is still a visible failure, not a silent pass.
pub fn helper_call_expr(name: &str, args: &str) -> String {
    let mut s = String::new();
    s.push_str(
        "new Promise(function (resolve, reject) { var n = 0; (function tick() { if (typeof ",
    );
    s.push_str(name);
    s.push_str(" === 'function') { try { ");
    s.push_str(name);
    s.push('(');
    s.push_str(args);
    s.push_str(
        ").then(resolve, reject); } catch (e) { reject(e); } return; } if (++n > 200) { reject(new Error('",
    );
    s.push_str(name);
    s.push_str(" never defined')); return; } setTimeout(tick, 10); })(); })");
    s
}

/// Route table for the fixture server.
pub fn route(path: &str) -> Option<(&'static str, &'static [u8])> {
    let (ctype, body): (&'static str, &'static str) = match path {
        "/probe.html" | "/" => ("text/html; charset=utf-8", PROBE_HTML),
        "/child.html" => ("text/html; charset=utf-8", CHILD_HTML),
        "/worker.js" => ("application/javascript", WORKER_JS),
        "/frames.html" => ("text/html; charset=utf-8", FRAMES_HTML),
        "/plain.html" => ("text/html; charset=utf-8", PLAIN_HTML),
        _ => return None,
    };
    Some((ctype, body.as_bytes()))
}

/// In-process loopback fixture server (embedded corpus, thread per connection).
pub struct ProbeServer {
    pub port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ProbeServer {
    /// Bind an ephemeral loopback port and start the accept loop.
    pub fn start() -> Result<Self> {
        let listener =
            TcpListener::bind(("127.0.0.1", 0)).context("bind the W763A fixture server")?;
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
        Ok(Self {
            port,
            stop,
            handle: Some(handle),
        })
    }

    /// Absolute URL for a route (`/probe.html`, `/child.html`, …).
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }
}

impl Drop for ProbeServer {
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
    let (status, ctype, body): (&str, &str, &[u8]) = match route(&path) {
        Some((c, b)) => ("200 OK", c, b),
        None => ("404 Not Found", "text/plain", b"not found"),
    };
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        ctype,
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_route_resolves_with_a_content_type() {
        for path in [
            "/probe.html",
            "/child.html",
            "/worker.js",
            "/frames.html",
            "/plain.html",
            "/",
        ] {
            let (ctype, body) = route(path).unwrap_or_else(|| panic!("route {} missing", path));
            assert!(!ctype.is_empty(), "{} has no content type", path);
            assert!(!body.is_empty(), "{} has an empty body", path);
        }
        assert!(route("/nope").is_none());
    }

    #[test]
    fn fixtures_carry_the_w763a_contract() {
        // Bisect markers: the canvas hash is re-sampled after each GL step.
        assert!(PROBE_HTML.contains("steps.push(hashCanvas())"));
        assert!(PROBE_HTML.contains("getParameter(g.VERSION)"));
        assert!(PROBE_HTML.contains("getSupportedExtensions()"));
        assert!(PROBE_HTML.contains("getExtension('WEBGL_debug_renderer_info')"));
        assert!(PROBE_HTML.contains("getParameter(g.MAX_TEXTURE_SIZE)"));
        assert!(PROBE_HTML.contains("drawArrays"));
        // No leak: the probe's own globals must not match the /__ky/ contract.
        assert!(PROBE_HTML.contains("window.fpGateProbe"));
        assert!(!PROBE_HTML.contains("window.__ky"));
        // Child realm + worker + frame fixtures.
        assert!(CHILD_HTML.contains("window.childCanvasHash"));
        assert!(WORKER_JS.contains("postMessage"));
        assert!(FRAMES_HTML.contains("window.frameGateRun"));
        assert!(PLAIN_HTML.contains("window.plainGateRun"));
        assert!(FRAMES_HTML.contains("f.src = 'about:blank'"));
        // The frame loop is chunked so the engine's script watchdog cannot
        // interrupt the measurement (see the fixture's comment).
        assert!(FRAMES_HTML.contains("var CHUNK = 4;"));
        assert!(FRAMES_HTML.contains("setTimeout(tick, 0)"));
        // The frame run is start/poll driven: an `awaitPromise` on a >10 s run
        // would be cut by the engine's 10 s settle budget.
        assert!(FRAMES_HTML.contains("window.frameGateStart"));
        assert!(FRAMES_HTML.contains("window.frameGatePoll"));
    }

    #[test]
    fn helper_call_expr_retries_until_the_helper_exists() {
        let e = helper_call_expr("fpGateProbe", "");
        assert!(e.starts_with("new Promise(function (resolve, reject)"));
        assert!(e.contains("typeof fpGateProbe === 'function'"));
        assert!(e.contains("fpGateProbe().then(resolve, reject)"));
        assert!(e.contains("setTimeout(tick, 10)"));
        assert!(e.contains("never defined"));
        let e = helper_call_expr("frameGateRun", "20");
        assert!(e.contains("frameGateRun(20)"));
    }

    #[test]
    fn server_answers_the_probe_page_over_loopback() {
        let srv = ProbeServer::start().expect("fixture server");
        let url = srv.url("/probe.html");
        assert!(url.starts_with("http://127.0.0.1:"));
        // Raw GET (no HTTP client dependency in this unit test).
        let addr = format!("127.0.0.1:{}", srv.port);
        let mut s = std::net::TcpStream::connect(addr).expect("connect");
        s.write_all(b"GET /probe.html HTTP/1.1\r\nHost: x\r\n\r\n")
            .expect("write");
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "status: {:?}",
            &resp[..40.min(resp.len())]
        );
        assert!(resp.contains("Content-Type: text/html"));
        assert!(resp.contains("fpGateProbe"));
    }
}
