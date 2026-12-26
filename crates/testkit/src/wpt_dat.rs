//! html5lib tree-construction `.dat` corpus runner (M2/M7 gate item).
//!
//! The WPT tree-construction suite ships its cases as html5lib-tests `.dat`
//! files under `html/syntax/parsing/resources/`. The stock WPT runner
//! (`crate::wpt`) only discovers `*.html` / `*.any.js` / `*.window.js` and
//! skips `resources/`, so these cases are never exercised. This module adds a
//! dedicated runner:
//!
//!   1. [`parse_dat`] splits a `.dat` file into cases (`#data`, `#errors`,
//!      `#document`, `#document-fragment`, `#script-on`/`#script-off`,
//!      `#description`), mirroring the upstream `resources/test.js` parser.
//!   2. Each case is driven through the engine's own HTML parser: document
//!      cases via `document.open()/write()` (the shim's `writeIntoDoc` →
//!      `parseFragment` + `assembleDoc` path), fragment cases via
//!      `contextElement.innerHTML = input` (the shim's fragment parser).
//!   3. The resulting DOM is serialized with a faithful port of the WPT
//!      `serializeTree` (element/attr/text/comment/doctype lines, `|`+indent
//!      prefix, foreign-content prefixes, sorted attributes, template content)
//!      and compared byte-for-byte against the expected `#document`.
//!
//! Known, honest baseline gaps (documented in the run report, not worked
//! around here):
//!   * The shim's `document.write` path DOES execute parser-inserted
//!     `<script>` elements inline (`writeIntoDoc` wires the `onScript` hook,
//!     so `#script-on` cases see their side effects mid-parse, and a
//!     script's own `document.write()` is re-parsed at the current insertion
//!     point through the parser write sink). `innerHTML`-created scripts stay
//!     inert (html spec / Chrome behavior). `scripted_foster01.dat` still
//!     fails: its script removes the document element, and the post-parse
//!     `assembleDoc` synthesis re-adds html/head/body around the moved table.
//!   * `#script-off` cases are dropped, matching the upstream runner
//!     (`resources/test.js` does `filter(c => !c.scriptOff)`).
//!   * The fragment parser honors the context element's *namespace* but not
//!     its *local name* (no RCDATA/RAWTEXT/table insertion-mode switching), so
//!     context-sensitive fragment cases fail.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tungstenite::client::IntoClientRequest;

const CDP_PORT: u16 = 9453;
const STARTUP_TIMEOUT_MS: u64 = 10_000;
/// Per-read cap on any single CDP WebSocket read.
const READ_TIMEOUT_MS: u64 = 15_000;
/// Total cap for one request/response round-trip (defeats event floods).
const REQUEST_TIMEOUT_MS: u64 = 60_000;

fn cdp_port() -> u16 {
    std::env::var("KYVELIX_WPT_CDP_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(CDP_PORT)
}

// ===========================================================================
// .dat parser
// ===========================================================================

/// One html5lib-tests case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatCase {
    pub description: Option<String>,
    /// Raw `#data` — the HTML input fed to the parser.
    pub data: String,
    /// Expected serialized tree (`#document` section, `|`-prefixed, `||`
    /// unescaped). The caller prepends `#document\n` conceptually; we store the
    /// section verbatim (post-unescape) so the comparison is a plain equality
    /// against the engine's `serializeTree` output minus its root line.
    pub document: String,
    /// `#document-fragment` context element, e.g. `div`, `svg path`, `math mi`.
    pub fragment: Option<String>,
    /// True when the case carries a `#script-off` section.
    pub script_off: bool,
}

/// Unescape the html5lib `.dat` `#document` pipe convention: a literal `|` in
/// content is written `||`. Applied left-to-right, non-overlapping (so `|||`
/// collapses to `||`). The line's leading `|` indent marker is a single pipe
/// always followed by a space or content that never begins with `|`, so a
/// global replace is safe.
fn unescape_pipes(s: &str) -> String {
    s.replace("||", "|")
}

/// Parse a `.dat` file into cases. Faithful port of `resources/test.js`
/// `parseDat`: sections accumulate raw lines (each with a trailing `\n`); at a
/// case boundary the active section gets one char clipped (the blank-line
/// separator) before a per-section trailing-`\n` normalization runs.
pub fn parse_dat(text: &str) -> Vec<DatCase> {
    // Strip exactly one trailing newline (the file's final newline).
    let text = text.strip_suffix('\n').unwrap_or(text);
    let file_lines: Vec<&str> = text.split('\n').collect();

    // A section is (heading -> accumulated raw content incl. trailing \n).
    struct RawCase {
        sections: Vec<(String, String)>,
    }
    impl RawCase {
        fn get(&self, key: &str) -> Option<&str> {
            self.sections.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
        }
    }

    let is_heading = |line: &str| -> Option<String> {
        if !line.starts_with('#') {
            return None;
        }
        let heading = line[1..].trim();
        if heading.is_empty() {
            None
        } else {
            Some(heading.to_string())
        }
    };

    let mut cases: Vec<RawCase> = Vec::new();
    let mut data: Option<RawCase> = None;
    let mut key: Option<String> = None;

    let last = file_lines.len().saturating_sub(1);
    for (i, raw_line) in file_lines.iter().enumerate() {
        // Re-append the newline that split() removed, except on the last line.
        let line = if i == last { (*raw_line).to_string() } else { format!("{}\n", raw_line) };
        let heading = is_heading(&line);
        if let Some(heading) = heading {
            // Boundary: a new #description always starts a fresh case; a new
            // #data starts a fresh case UNLESS the current section is a
            // #description (a case may open with #description then #data).
            let boundary = data.is_some()
                && (heading == "description" || (heading == "data" && key.as_deref() != Some("description")));
            if boundary {
                let mut d = data.take().unwrap();
                if let Some(k) = &key {
                    if let Some(slot) = d.sections.iter_mut().find(|(kk, _)| kk == k) {
                        // Clip one char (the blank-line separator).
                        slot.1.pop();
                    }
                }
                cases.push(d);
            }
            if data.is_none() {
                data = Some(RawCase { sections: Vec::new() });
            }
            key = Some(heading.clone());
            data.as_mut().unwrap().sections.push((heading, String::new()));
        } else if let Some(k) = &key {
            if let Some(d) = data.as_mut() {
                if let Some(slot) = d.sections.iter_mut().find(|(kk, _)| kk == k) {
                    slot.1.push_str(&line);
                }
            }
        }
    }
    if let Some(d) = data {
        cases.push(d);
    }

    // Normalize: strip exactly one trailing \n per section; build DatCase.
    let norm = |v: Option<&str>| -> String {
        match v {
            Some(s) => s.strip_suffix('\n').unwrap_or(s).to_string(),
            None => String::new(),
        }
    };

    cases
        .into_iter()
        .map(|c| {
            let document_raw = norm(c.get("document"));
            DatCase {
                description: c.get("description").map(|s| norm(Some(s))).filter(|s| !s.is_empty()),
                data: norm(c.get("data")),
                document: unescape_pipes(&document_raw),
                fragment: c.get("document-fragment").map(|s| norm(Some(s))),
                script_off: c.get("script-off").is_some(),
            }
        })
        .collect()
}

// ===========================================================================
// JS harness — injected into the engine. Ports WPT resources/test.js.
// ===========================================================================

/// Defines `globalThis.__kyDatRun(input, mode, container)` returning
/// `{ok:true, actual}` or `{ok:false, error}`. Wrapped in an IIFE so the CDP
/// `Runtime.evaluate` `( <expr> )` wrap stays a valid expression.
const DAT_HARNESS_JS: &str = r##"(function () {
  "use strict";
  var NAMESPACES = {
    html:   "http://www.w3.org/1999/xhtml",
    math:   "http://www.w3.org/1998/Math/MathML",
    mathml: "http://www.w3.org/1998/Math/MathML",
    svg:    "http://www.w3.org/2000/svg",
    xlink:  "http://www.w3.org/1999/xlink",
    xml:    "http://www.w3.org/XML/1998/namespace",
    xmlns:  "http://www.w3.org/2000/xmlns/"
  };
  var PREFIXES = {};
  for (var p of Object.keys(NAMESPACES)) PREFIXES[NAMESPACES[p]] = p;
  PREFIXES[NAMESPACES.mathml] = "math";
  var HTML_NS = NAMESPACES.html;

  function serializeTree(root) {
    if (root && typeof root.normalize === "function") root.normalize();
    var lines = [];
    function walk(node, depth) {
      var pad = depth > 0 ? " ".repeat(2 * depth - 1) : "";
      var innerPad = " ".repeat(2 * depth + 1);
      switch (node.nodeType) {
        case 10: // DOCUMENT_TYPE_NODE
          if (node.name) {
            if (node.publicId || node.systemId) {
              lines.push("|" + pad + "<!DOCTYPE " + node.name + " \"" + (node.publicId == null ? "" : node.publicId) + "\" \"" + (node.systemId == null ? "" : node.systemId) + "\">");
            } else {
              lines.push("|" + pad + "<!DOCTYPE " + node.name + ">");
            }
          } else {
            lines.push("|" + pad + "<!DOCTYPE >");
          }
          break;
        case 9:  lines.push("#document"); break;
        case 11: lines.push("#document-fragment"); break;
        case 8:  lines.push("|" + pad + "<!-- " + node.nodeValue + " -->"); break;
        case 7:  lines.push("|" + pad + "<?" + node.target + " " + (node.data || "") + "?>"); break;
        case 3:  lines.push("|" + pad + "\"" + node.nodeValue + "\""); break;
        case 1: {
          if (node.getAttribute && node.getAttribute("data-skip") !== null) return;
          var tag = (node.namespaceURI && node.namespaceURI !== HTML_NS)
            ? PREFIXES[node.namespaceURI] + " " + node.localName
            : node.localName;
          lines.push("|" + pad + "<" + tag + ">");
          var attrs = [];
          if (node.attributes) {
            for (var a of node.attributes) {
              attrs.push([(a.namespaceURI ? PREFIXES[a.namespaceURI] + " " : "") + a.localName, a.value]);
            }
          }
          attrs.sort(function (x, y) { return x[0] === y[0] ? 0 : (x[0] > y[0] ? 1 : -1); });
          for (var pair of attrs) lines.push("|" + innerPad + pair[0] + "=\"" + pair[1] + "\"");
          if (node.namespaceURI === HTML_NS && node.localName === "template" && node.content) {
            lines.push("|" + innerPad + "content");
            for (var child of node.content.childNodes) walk(child, depth + 2);
          }
          break;
        }
      }
      for (var c of (node.childNodes || [])) walk(c, depth + 1);
    }
    walk(root, 0);
    return lines.join("\n");
  }

  function runDocument(input) {
    // document.open() clears the tree; write() parses+assembles it. We do NOT
    // call close(): close() only stashes HTML for an async content-swap that
    // would race the next case. The tree is complete after write().
    document.open();
    document.write(input);
    return serializeTree(document);
  }

  function runFragment(input, container) {
    var parts = String(container).split(" ");
    var containerEl;
    if (parts.length > 1) {
      containerEl = document.createElementNS(NAMESPACES[parts[0]], parts[0] + ":" + parts[1]);
    } else {
      containerEl = document.createElement(container);
    }
    containerEl.innerHTML = input;
    var root = (containerEl.namespaceURI === HTML_NS && containerEl.localName === "template")
      ? containerEl.content : containerEl;
    var actual = serializeTree(root);
    var lines = actual.split("\n");
    lines[0] = "#document";
    return lines.join("\n");
  }

  globalThis.__kyDatRun = function (input, mode, container) {
    try {
      if (mode === "fragment") return { ok: true, actual: runFragment(input, container) };
      return { ok: true, actual: runDocument(input) };
    } catch (e) {
      return { ok: false, error: String(e && e.message ? e.message : e) };
    }
  };
})()"##;

// ===========================================================================
// Runner
// ===========================================================================

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum DatStatus {
    Pass,
    Fail,
    /// The engine crashed / wedged / never answered for this case.
    Error,
    /// Pass in the baseline, Fail now — a regression.
    Regression,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatCaseResult {
    /// Stable key: `<file-name>::<case-index>`.
    pub test: String,
    pub file: String,
    pub index: usize,
    pub description: Option<String>,
    pub status: DatStatus,
    /// First-difference signature (for failure-pattern analysis).
    pub pattern: Option<String>,
    pub expected: String,
    pub actual: String,
}

#[derive(Debug, Clone)]
pub struct DatConfig {
    /// A `.dat` file or a directory searched recursively for `*.dat`.
    pub dat_path: PathBuf,
    pub baseline_path: PathBuf,
    pub update_baseline: bool,
    pub verbose: bool,
    pub max_cases: Option<usize>,
    pub filter: Option<String>,
}

impl Default for DatConfig {
    fn default() -> Self {
        // KYVELIX-WKA105: root-derived, never CWD-derived.
        Self::for_root(crate::wpt_paths::derive_wpt_root_lossy())
    }
}

impl DatConfig {
    /// KYVELIX-WKA105: a config anchored to an ALREADY resolved corpus root
    /// (no derivation, no CWD lookup). Used by the `--dat` mode of
    /// `kyvelix-wpt` once it has resolved `--wpt-root`.
    pub fn for_root(root: PathBuf) -> Self {
        Self {
            dat_path: root.join("html/syntax/parsing/resources"),
            baseline_path: crate::wpt_paths::default_meta_path(&root, "dat-baseline.json"),
            update_baseline: false,
            verbose: false,
            max_cases: None,
            filter: None,
        }
    }
}

/// Discover `.dat` files: a file arg yields itself; a dir is walked recursively.
fn discover_dat_files(path: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(out);
    }
    if !path.exists() {
        anyhow::bail!("dat path does not exist: {}", path.display());
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().map_or(false, |e| e == "dat") {
                out.push(p);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// A single CDP session bound to one spawned engine process. Dropping it kills
/// the engine child (never orphan it).
struct CdpSession {
    ws: WsStream,
    next_id: i64,
    session_id: String,
    target_id: String,
    child: Option<std::process::Child>,
    /// KYVELIX-WKA62: PGID of the engine (== its PID) for the deterministic
    /// process-group reap in `Drop`.
    pgid: Option<i32>,
}

type WsStream = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

/// KYVELIX-W117A: engine-binary resolution is shared with the WPT runner
/// and the bench gate (`crate::engine_resolve`): the env pin
/// (WPT_ENGINE_BIN) wins, else the most-recently-modified candidate, with
/// the startup banner + staleness warning printed once per run by
/// [`run_dat`]. Previously this runner had its own silent fallback search.
fn resolve_engine_binary() -> Result<crate::engine_resolve::EngineResolution> {
    crate::engine_resolve::resolve_engine_binary(
        crate::engine_resolve::engine_env_pin().as_deref(),
        &crate::engine_resolve::engine_candidate_paths(),
        Some(Path::new(crate::engine_resolve::ENGINE_SOURCE_ROOT)),
        false,
    )
}

/// KYVELIX-W189A: the exact `bash -c` argument that spawns one engine for a
/// `.dat` file, address-space cap included.
///
/// Factored out of [`CdpSession::start`] for two reasons:
///
///  1. it is unit-testable without spawning a process (the cap is the whole
///     point of the W187A/W189A fix, and it was previously invisible to
///     tests); and
///  2. it routes through the shared `crate::engine_resolve` resolution, so
///     this runner provably uses the same 4 GiB default, the same
///     `WPT_ENGINE_VLIMIT_KB` override and the same `0`-disables semantics as
///     the main WPT runner. Before W189A this line hardcoded
///     `ulimit -v 1048576`, so W187A's raise to 4 GiB never reached the
///     `.dat` corpus and the env override was ignored here entirely.
fn engine_spawn_arg(engine_bin: &str, port: u16) -> String {
    crate::engine_resolve::engine_exec_command(
        engine_bin,
        port,
        crate::engine_resolve::engine_vlimit_kb(),
    )
}

impl CdpSession {
    /// Spawn the engine, connect CDP, create+attach a target, inject the harness.
    async fn start(engine_bin: &str, port: u16) -> Result<Self> {
        // KYVELIX-WKA62: reuse-aware, bounded wait instead of a plain std bind.
        // The old probe aborted on a `TIME_WAIT` residue left by the previous
        // `.dat` file's engine (std does not set SO_REUSEADDR; the engine's
        // tokio listener does), so back-to-back files could not run.
        match crate::port_guard::wait_listenable(port, crate::port_guard::release_budget()).await {
            Ok(_) => {}
            Err(crate::port_guard::PortBusy::InUse) => {
                let who = crate::port_guard::find_listener(port)
                    .map(|h| h.describe())
                    .unwrap_or_else(|| "an unidentified process".to_string());
                anyhow::bail!(
                    "CDP port {} is held by {} after the release budget — free it or set \
                     KYVELIX_WPT_CDP_PORT",
                    port,
                    who
                );
            }
            Err(e) => anyhow::bail!("CDP port {} unusable: {}", port, e),
        }
        let mut spawn = Command::new("bash");
        spawn
            .arg("-c")
            .arg(engine_spawn_arg(engine_bin, port))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::port_guard::spawn_engine_in_group(&mut spawn)
            .context("spawn kyvelix")?;
        let pgid = Some(child.id() as i32);
        let stdout = child.stdout.take().context("no stdout")?;
        let reader = std::io::BufReader::new(stdout);
        let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        std::thread::spawn(move || {
            for line in reader.lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_millis(STARTUP_TIMEOUT_MS);
        let ws_url;
        loop {
            let remaining = match deadline.checked_duration_since(Instant::now()) {
                Some(r) => r,
                None => {
                    crate::port_guard::reap_engine(&mut child, pgid);
                    anyhow::bail!("timeout waiting for CDP ready");
                }
            };
            match rx.recv_timeout(remaining) {
                Ok(Ok(line)) => {
                    if line.contains("DevTools listening on") {
                        if let Some(idx) = line.find("ws://") {
                            ws_url = line[idx..].trim().to_string();
                            break;
                        }
                    }
                }
                Ok(Err(e)) => {
                    crate::port_guard::reap_engine(&mut child, pgid);
                    anyhow::bail!("engine stdout error: {}", e);
                }
                Err(_) => {
                    crate::port_guard::reap_engine(&mut child, pgid);
                    anyhow::bail!("timeout waiting for CDP ready");
                }
            }
        }

        let request = ws_url.as_str().into_client_request()?;
        let (ws, _) = timeout(
            Duration::from_millis(5000),
            tokio_tungstenite::connect_async(request),
        )
        .await
        .context("ws connect timeout")??;

        let mut sess = CdpSession {
            ws,
            next_id: 1,
            session_id: String::new(),
            target_id: String::new(),
            child: Some(child),
            pgid,
        };

        // Enable browser-level domains.
        for method in ["Runtime.enable", "Page.enable", "Log.enable"] {
            sess.request(method, json!({}), None).await?;
        }
        // Create + attach a page target.
        let created = sess.request("Target.createTarget", json!({ "url": "about:blank" }), None).await?;
        sess.target_id = created
            .get("targetId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if sess.target_id.is_empty() {
            anyhow::bail!("Target.createTarget returned no targetId");
        }
        let attached = sess
            .request(
                "Target.attachToTarget",
                json!({ "targetId": sess.target_id, "flatten": true }),
                None,
            )
            .await?;
        sess.session_id = attached
            .get("sessionId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if sess.session_id.is_empty() {
            anyhow::bail!("Target.attachToTarget returned no sessionId");
        }
        // Enable Runtime in the session and inject the harness.
        let sid = sess.session_id.clone();
        sess.request("Runtime.enable", json!({}), Some(&sid)).await?;
        sess.eval_void(DAT_HARNESS_JS).await?;
        Ok(sess)
    }

    /// Send a CDP command and wait (bounded) for its response. Returns the
    /// response's `result` object.
    async fn request(&mut self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session {
            msg["sessionId"] = json!(sid);
        }
        timeout(
            Duration::from_millis(READ_TIMEOUT_MS),
            self.ws.send(Message::Text(msg.to_string())),
        )
        .await
        .context("timeout sending CDP message (engine wedged?)")??;

        let start = Instant::now();
        loop {
            if start.elapsed() > Duration::from_millis(REQUEST_TIMEOUT_MS) {
                anyhow::bail!("total timeout waiting for {} response", method);
            }
            let next = timeout(Duration::from_millis(READ_TIMEOUT_MS), self.ws.next()).await;
            let m = match next {
                Ok(Some(m)) => m?,
                Ok(None) => anyhow::bail!("websocket closed waiting for {}", method),
                Err(_) => anyhow::bail!("read timeout waiting for {} response", method),
            };
            if let Message::Text(text) = m {
                let v: Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if v.get("id").and_then(|x| x.as_u64()) == Some(id as u64) {
                    if let Some(err) = v.get("error") {
                        anyhow::bail!("{} error: {}", method, err);
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        }
    }

    /// Evaluate an expression, returning the full `result` object (which may
    /// carry `exceptionDetails`).
    async fn eval(&mut self, expression: &str) -> Result<Value> {
        let sid = self.session_id.clone();
        self.request(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
            Some(&sid),
        )
        .await
    }

    /// Evaluate a statement whose value we discard (harness injection). Errors
    /// if the injection itself throws.
    async fn eval_void(&mut self, expression: &str) -> Result<()> {
        let result = self.eval(expression).await?;
        if result.get("exceptionDetails").is_some() {
            anyhow::bail!("harness injection threw: {}", result.get("exceptionDetails").unwrap());
        }
        Ok(())
    }
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        if !self.target_id.is_empty() {
            // Best-effort close; ignore errors (we are tearing down).
            let close = json!({
                "id": 9999, "method": "Target.closeTarget",
                "params": { "targetId": self.target_id }, "sessionId": self.session_id
            });
            // Send without awaiting a response; the socket is about to close.
            let _ = futures::executor::block_on(async {
                let _ = timeout(Duration::from_millis(200), self.ws.send(Message::Text(close.to_string()))).await;
            });
        }
        if let Some(mut child) = self.child.take() {
            // KYVELIX-WKA62: deterministic group reap (exact PGID == PID).
            crate::port_guard::reap_engine(&mut child, self.pgid.take());
        }
    }
}

/// Outcome of evaluating one case on a live session.
enum CaseOutcome {
    /// A definitive result (pass / fail / JS-exception) — no restart needed.
    Done(DatCaseResult),
    /// The engine died or wedged — the caller should restart and retry.
    Fatal,
}

impl CdpSession {
    async fn eval_case(&mut self, file: &str, index: usize, case: &DatCase) -> Result<CaseOutcome> {
        let mode = if case.fragment.is_some() { "fragment" } else { "document" };
        let container = case.fragment.clone().unwrap_or_default();
        // The reference compares against `"#document\n" + section`; serializeTree
        // (and runFragment) both emit that `#document` root line, so build the
        // full expected tree once and compare line-for-line.
        let expected = if case.document.is_empty() {
            "#document".to_string()
        } else {
            format!("#document\n{}", case.document)
        };
        let expr = format!(
            "JSON.stringify(globalThis.__kyDatRun({}, {}, {}))",
            serde_json::to_string(&case.data)?,
            serde_json::to_string(mode)?,
            serde_json::to_string(&container)?
        );
        let result = match self.eval(&expr).await {
            Ok(r) => r,
            Err(_) => return Ok(CaseOutcome::Fatal),
        };
        // A thrown JS exception surfaces as exceptionDetails — a definitive
        // (non-fatal) parse failure.
        if let Some(exc) = result.get("exceptionDetails") {
            let text = exc.get("text").and_then(|v| v.as_str()).unwrap_or("exception");
            return Ok(CaseOutcome::Done(DatCaseResult {
                test: format!("{}::{}", file, index),
                file: file.to_string(),
                index,
                description: case.description.clone(),
                status: DatStatus::Fail,
                pattern: Some("engine JS exception".to_string()),
                expected,
                actual: format!("<exception: {}>", text),
            }));
        }
        let value = result
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str());
        let Some(value) = value else {
            return Ok(CaseOutcome::Done(DatCaseResult {
                test: format!("{}::{}", file, index),
                file: file.to_string(),
                index,
                description: case.description.clone(),
                status: DatStatus::Fail,
                pattern: Some("no evaluate value".to_string()),
                expected,
                actual: String::new(),
            }));
        };
        let parsed: Value = serde_json::from_str(value).unwrap_or(Value::Null);
        let actual = parsed.get("actual").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let (status, pattern) = if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            if actual == expected {
                (DatStatus::Pass, None)
            } else {
                (DatStatus::Fail, Some(classify_diff(&expected, &actual)))
            }
        } else {
            let err = parsed.get("error").and_then(|v| v.as_str()).unwrap_or("unknown");
            (DatStatus::Fail, Some(format!("harness error: {}", err)))
        };
        Ok(CaseOutcome::Done(DatCaseResult {
            test: format!("{}::{}", file, index),
            file: file.to_string(),
            index,
            description: case.description.clone(),
            status,
            pattern,
            expected,
            actual,
        }))
    }
}

/// Classify the shape of a diff for failure-pattern aggregation.
fn classify_diff(expected: &str, actual: &str) -> String {
    let exp: Vec<&str> = expected.lines().collect();
    let act: Vec<&str> = actual.lines().collect();
    if act.is_empty() && !exp.is_empty() {
        return "empty actual output".to_string();
    }
    if exp.is_empty() && !act.is_empty() {
        return "unexpected non-empty output".to_string();
    }
    let n = exp.len().min(act.len());
    for i in 0..n {
        if exp[i] != act[i] {
            return format!(
                "line {} differs: expected[{}] vs actual[{}]",
                i + 1,
                line_kind(exp[i]),
                line_kind(act[i])
            );
        }
    }
    // One is a prefix of the other.
    if exp.len() > act.len() {
        format!("actual truncated: {} of {} lines", act.len(), exp.len())
    } else {
        format!("actual has extra lines: {} vs {} expected", act.len(), exp.len())
    }
}

/// Coarse node-type of a serialized line (for diff signatures).
fn line_kind(line: &str) -> &'static str {
    let t = line.trim_start();
    if t.starts_with("#document") {
        return "root";
    }
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.trim_start();
    if t.starts_with("<!DOCTYPE") {
        "doctype"
    } else if t.starts_with("<!--") {
        "comment"
    } else if t.starts_with("<?") {
        "pi"
    } else if t.starts_with('<') {
        "element"
    } else if t.starts_with('"') {
        "text"
    } else {
        "attr"
    }
}

/// Run every case in one `.dat` file. One engine per file; cases are isolated
/// by `document.open()`. On a crash/wedge the engine is restarted and the case
/// retried once; a second failure is recorded as `Error`.
///
/// KYVELIX-W117A: `engine_bin` is resolved (and announced) ONCE by
/// [`run_dat`] and shared by every file — the banner prints once per run,
/// not once per file.
async fn run_file(path: &Path, cfg: &DatConfig, engine_bin: &str) -> Result<Vec<DatCaseResult>> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string());
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let all_cases = parse_dat(&text);
    // Match the upstream runner: drop #script-off cases.
    let mut cases: Vec<DatCase> = Vec::new();
    for c in all_cases {
        if c.script_off {
            continue;
        }
        cases.push(c);
    }
    if let Some(filter) = &cfg.filter {
        // Filter on the raw data / description text.
        cases.retain(|c| {
            c.data.contains(filter.as_str())
                || c.description.as_deref().map_or(false, |d| d.contains(filter.as_str()))
        });
    }
    if let Some(max) = cfg.max_cases {
        cases.truncate(max);
    }

    let port = cdp_port();

    let mut results: Vec<DatCaseResult> = Vec::new();
    let mut i = 0usize;
    let mut retried: HashSet<usize> = HashSet::new();
    while i < cases.len() {
        let mut sess = match CdpSession::start(&engine_bin, port).await {
            Ok(s) => s,
            Err(e) => {
                // Could not start at all: mark the rest as errors.
                for j in i..cases.len() {
                    results.push(DatCaseResult {
                        test: format!("{}::{}", file_name, j),
                        file: file_name.clone(),
                        index: j,
                        description: cases[j].description.clone(),
                        status: DatStatus::Error,
                        pattern: Some(format!("engine start failed: {}", e)),
                        expected: cases[j].document.clone(),
                        actual: String::new(),
                    });
                }
                return Ok(results);
            }
        };
        loop {
            if i >= cases.len() {
                break;
            }
            match sess.eval_case(&file_name, i, &cases[i]).await {
                Ok(CaseOutcome::Done(r)) => {
                    if cfg.verbose {
                        eprintln!("    [{}] {:?} {}", i, r.status, r.pattern.as_deref().unwrap_or(""));
                    }
                    results.push(r);
                    i += 1;
                }
                Ok(CaseOutcome::Fatal) => {
                    if retried.insert(i) {
                        // First crash on this case: restart engine, retry it.
                        break;
                    }
                    results.push(DatCaseResult {
                        test: format!("{}::{}", file_name, i),
                        file: file_name.clone(),
                        index: i,
                        description: cases[i].description.clone(),
                        status: DatStatus::Error,
                        pattern: Some("engine crashed/wedged (retried)".to_string()),
                        expected: cases[i].document.clone(),
                        actual: String::new(),
                    });
                    i += 1;
                    break;
                }
                Err(e) => {
                    results.push(DatCaseResult {
                        test: format!("{}::{}", file_name, i),
                        file: file_name.clone(),
                        index: i,
                        description: cases[i].description.clone(),
                        status: DatStatus::Error,
                        pattern: Some(format!("eval error: {}", e)),
                        expected: cases[i].document.clone(),
                        actual: String::new(),
                    });
                    i += 1;
                    break;
                }
            }
        }
        // sess dropped here → engine killed; outer loop spawns a fresh one.
    }
    Ok(results)
}

/// Top-level entry: discover files, run each, aggregate, compare to baseline.
pub async fn run_dat(cfg: DatConfig) -> Result<()> {
    let files = discover_dat_files(&cfg.dat_path)?;
    if files.is_empty() {
        anyhow::bail!("no .dat files found under {}", cfg.dat_path.display());
    }
    let baseline = load_baseline(&cfg.baseline_path).unwrap_or_default();

    // KYVELIX-W117A: resolve the engine ONCE per run through the shared
    // path (env pin → fallback search) and announce it — the banner
    // records exactly which binary this run measures, and a fallback
    // binary older than the sources gets the loud staleness warning.
    let engine = resolve_engine_binary()?;
    crate::engine_resolve::announce(&engine, "wpt-dat");
    let engine_bin = engine.path.clone();

    let mut all_results: Vec<DatCaseResult> = Vec::new();
    let mut per_file: Vec<(String, usize, usize, usize, usize)> = Vec::new(); // name, pass, fail, error, total

    for (fi, path) in files.iter().enumerate() {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        eprintln!("[{}/{}] {}", fi + 1, files.len(), name);
        let results = run_file(path, &cfg, &engine_bin).await?;
        let pass = results.iter().filter(|r| r.status == DatStatus::Pass).count();
        let fail = results.iter().filter(|r| r.status == DatStatus::Fail).count();
        let error = results.iter().filter(|r| r.status == DatStatus::Error).count();
        let total = results.len();
        println!(
            "  {:<40} pass {:>4}  fail {:>4}  error {:>3}  (total {})",
            name, pass, fail, error, total
        );
        per_file.push((name, pass, fail, error, total));
        all_results.extend(results);
    }

    // Baseline regression detection: Pass-in-baseline → Fail-now is a
    // regression. Fail→Pass is an improvement (never fails CI).
    let mut regression_count = 0usize;
    for r in all_results.iter_mut() {
        if let Some(&base) = baseline.get(&r.test) {
            if base == DatStatus::Pass && r.status == DatStatus::Fail {
                r.status = DatStatus::Regression;
                regression_count += 1;
            }
        }
    }

    // Persist results next to the baseline.
    let results_path = cfg.baseline_path.with_file_name("dat-results.json");
    if let Some(parent) = results_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&results_path, serde_json::to_string_pretty(&all_results)?)?;

    if cfg.update_baseline {
        let mut new_baseline: HashMap<String, DatStatus> = HashMap::new();
        for r in &all_results {
            // Store the honest current status (Pass/Fail/Error).
            let stored = match r.status {
                DatStatus::Regression => DatStatus::Pass, // was a pass before
                other => other,
            };
            new_baseline.insert(r.test.clone(), stored);
        }
        if let Some(parent) = cfg.baseline_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&cfg.baseline_path, serde_json::to_string_pretty(&new_baseline)?)?;
        println!("\nBaseline written: {} ({} cases)", cfg.baseline_path.display(), new_baseline.len());
    }

    // Summary.
    let total = all_results.len();
    let pass = all_results.iter().filter(|r| r.status == DatStatus::Pass).count();
    let fail = all_results.iter().filter(|r| r.status == DatStatus::Fail).count();
    let error = all_results.iter().filter(|r| r.status == DatStatus::Error).count();

    println!("\n╔══════════════════════════════════════════════════════════════╗");
    println!("║  html5lib .dat CORPUS SUMMARY                                ║");
    println!("╠══════════════════════════════════════════════════════════════╣");
    println!("║  Files:          {:>5}                                       ║", files.len());
    println!("║  Cases:          {:>5}                                       ║", total);
    println!("║  Passed:         {:>5}  ({:>4.1}%)                            ║", pass, pct(pass, total));
    println!("║  Failed:         {:>5}  ({:>4.1}%)                            ║", fail, pct(fail, total));
    println!("║  Errors:         {:>5}                                       ║", error);
    println!("║  Regressions:    {:>5}                                       ║", regression_count);
    println!("╚══════════════════════════════════════════════════════════════╝");

    // Top failure patterns.
    print_failure_patterns(&all_results);

    if regression_count > 0 {
        println!("\n✗ REGRESSIONS DETECTED ({})", regression_count);
        for r in &all_results {
            if r.status == DatStatus::Regression {
                println!("  REGRESSION: {}", r.test);
            }
        }
        std::process::exit(1);
    } else {
        println!("\n✓ NO REGRESSIONS vs baseline");
    }
    Ok(())
}

fn pct(n: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        (n as f64) * 100.0 / (total as f64)
    }
}

fn load_baseline(path: &Path) -> Result<HashMap<String, DatStatus>> {
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let content = fs::read_to_string(path)?;
    let map: HashMap<String, DatStatus> = serde_json::from_str(&content)?;
    Ok(map)
}

/// Print the 5 most common failure diff shapes with one example each.
fn print_failure_patterns(results: &[DatCaseResult]) {
    let mut counts: HashMap<&str, (usize, &DatCaseResult)> = HashMap::new();
    for r in results {
        if r.status == DatStatus::Fail || r.status == DatStatus::Error {
            let key = r.pattern.as_deref().unwrap_or("(uncategorized)");
            let entry = counts.entry(key).or_insert((0, r));
            entry.0 += 1;
        }
    }
    if counts.is_empty() {
        return;
    }
    let mut v: Vec<(&str, usize, &DatCaseResult)> =
        counts.into_iter().map(|(k, (n, r))| (k, n, r)).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    println!("\n── Top failure patterns ──");
    for (pat, n, example) in v.iter().take(5) {
        println!("  [{:>4}×] {}", n, pat);
        println!("        e.g. {} (desc: {})", example.test, example.description.as_deref().unwrap_or("-"));
        // Show the first differing line pair for a concrete example.
        let exp: Vec<&str> = example.expected.lines().collect();
        let act: Vec<&str> = example.actual.lines().collect();
        for i in 0..exp.len().min(act.len()) {
            if exp[i] != act[i] {
                println!("        expected: {}", exp[i]);
                println!("        actual:   {}", act[i]);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_splitting_basic() {
        let dat = "#data\n<div>hi</div>\n#errors\n#document\n| <div>\n|   \"hi\"\n";
        let cases = parse_dat(dat);
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].data, "<div>hi</div>");
        assert_eq!(cases[0].document, "| <div>\n|   \"hi\"");
        assert_eq!(cases[0].fragment, None);
        assert!(!cases[0].script_off);
    }

    #[test]
    fn multi_case_files() {
        let dat = "#data\na\n#document\n| \"a\"\n\n#data\nb\n#document\n| \"b\"\n";
        let cases = parse_dat(dat);
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].data, "a");
        assert_eq!(cases[0].document, "| \"a\"");
        assert_eq!(cases[1].data, "b");
        assert_eq!(cases[1].document, "| \"b\"");
    }

    #[test]
    fn description_precedes_data_same_case() {
        // A #description then #data is ONE case (not two).
        let dat = "#description\nmy desc\n#data\nx\n#document\n| \"x\"\n\n#data\ny\n#document\n| \"y\"\n";
        let cases = parse_dat(dat);
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].description.as_deref(), Some("my desc"));
        assert_eq!(cases[0].data, "x");
        assert_eq!(cases[1].description, None);
        assert_eq!(cases[1].data, "y");
    }

    #[test]
    fn pipe_unescaping() {
        assert_eq!(unescape_pipes("| \"a||b\""), "| \"a|b\"");
        assert_eq!(unescape_pipes("no pipes here"), "no pipes here");
        // Left-to-right, non-overlapping.
        assert_eq!(unescape_pipes("|||"), "||");
        assert_eq!(unescape_pipes("||||"), "||");
    }

    #[test]
    fn document_uses_unescaped_pipes() {
        let dat = "#data\n|\n#document\n| \"||\"\n";
        let cases = parse_dat(dat);
        assert_eq!(cases[0].document, "| \"|\"");
    }

    #[test]
    fn fragment_section_context() {
        let dat = "#data\ncontent\n#errors\n#document-fragment\ntextarea\n#document\n| \"content\"\n";
        let cases = parse_dat(dat);
        assert_eq!(cases[0].fragment.as_deref(), Some("textarea"));
        // Namespaced context keeps both tokens.
        let dat2 = "#data\nx\n#document-fragment\nsvg path\n#document\n| <svg path>\n";
        let cases2 = parse_dat(dat2);
        assert_eq!(cases2[0].fragment.as_deref(), Some("svg path"));
    }

    #[test]
    fn script_off_detected() {
        let dat = "#data\n<noscript>x</noscript>\n#script-off\n#document\n| <noscript>\n|   \"x\"\n";
        let cases = parse_dat(dat);
        assert!(cases[0].script_off);
        // script-on is NOT script-off.
        let dat2 = "#data\nx\n#script-on\n#document\n| \"x\"\n";
        let cases2 = parse_dat(dat2);
        assert!(!cases2[0].script_off);
    }

    #[test]
    fn doctype_and_errors_sections_preserved_as_data_boundaries() {
        let dat = "#data\n<!DOCTYPE html>hi\n#errors\n(1,1): foo\n#document\n| <!DOCTYPE html>\n| <html>\n";
        let cases = parse_dat(dat);
        assert_eq!(cases.len(), 1);
        assert_eq!(cases[0].data, "<!DOCTYPE html>hi");
        assert_eq!(cases[0].document, "| <!DOCTYPE html>\n| <html>");
    }

    // =======================================================================
    // KYVELIX-W189A: engine address-space cap parity with the WPT runner
    // =======================================================================

    /// Save / restore `WPT_ENGINE_VLIMIT_KB` around a test body: these tests
    /// mutate the process environment, so testkit must keep running with
    /// `-- --test-threads=1` (AGENTS.md).
    fn with_vlimit_var_removed<T>(f: impl FnOnce() -> T) -> T {
        const VAR: &str = crate::engine_resolve::ENGINE_VLIMIT_ENV_VAR;
        let saved = std::env::var(VAR).ok();
        std::env::remove_var(VAR);
        let out = f();
        match saved {
            Some(v) => std::env::set_var(VAR, v),
            None => std::env::remove_var(VAR),
        }
        out
    }

    /// The `.dat` runner must spawn its engine under the SAME default cap as
    /// the main WPT runner: 16 GiB (W336A raised the shared default from the
    /// 4 GiB W187A set it to; W184A measured ~6.8 MB of address space per live
    /// frame realm, so a ~105-iframe page legitimately needs ~1.06 GB, and
    /// W336A measured ~106 MB of address space per JSC tab). W187A raised the
    /// main runner's default from 1 GiB while this runner still hardcoded
    /// `ulimit -v 1048576` — the `.dat` corpus silently kept the old,
    /// too-small cap. This is the regression pin.
    #[test]
    fn dat_engine_spawn_arg_uses_the_shared_sixteen_gib_default() {
        with_vlimit_var_removed(|| {
            assert_eq!(
                crate::engine_resolve::engine_vlimit_kb(),
                crate::engine_resolve::DEFAULT_ENGINE_VLIMIT_KB
            );
            assert_eq!(crate::engine_resolve::DEFAULT_ENGINE_VLIMIT_KB, 16 * 1024 * 1024);
            assert_eq!(
                engine_spawn_arg("/mnt/engines/kyvelix", 9453),
                "ulimit -v 16777216; exec /mnt/engines/kyvelix --remote-debugging-port 9453"
            );
        });
    }

    /// The env override must reach the `.dat` runner too, in BOTH directions:
    /// a smaller value restores the old 1 GiB guard (the exact string that used
    /// to be hardcoded here), and `0` disables the cap entirely.
    #[test]
    fn dat_engine_spawn_arg_honours_the_env_override() {
        const VAR: &str = crate::engine_resolve::ENGINE_VLIMIT_ENV_VAR;
        let saved = std::env::var(VAR).ok();

        // Old 1 GiB guard, verbatim — the pre-W189A hardcoded line.
        std::env::set_var(VAR, "1048576");
        assert_eq!(crate::engine_resolve::engine_vlimit_kb(), 1024 * 1024);
        assert_eq!(
            engine_spawn_arg("/mnt/engines/kyvelix", 9453),
            "ulimit -v 1048576; exec /mnt/engines/kyvelix --remote-debugging-port 9453"
        );
        // 0 disables the cap: no `ulimit` at all, and the `exec` line stays
        // valid.
        std::env::set_var(VAR, "0");
        assert_eq!(crate::engine_resolve::engine_vlimit_kb(), 0);
        assert_eq!(
            engine_spawn_arg("/mnt/engines/kyvelix", 9453),
            "exec /mnt/engines/kyvelix --remote-debugging-port 9453"
        );
        // Garbage → the shared default, never a silent 0 cap.
        std::env::set_var(VAR, "  not-a-number  ");
        assert_eq!(
            crate::engine_resolve::engine_vlimit_kb(),
            crate::engine_resolve::DEFAULT_ENGINE_VLIMIT_KB
        );

        match saved {
            Some(v) => std::env::set_var(VAR, v),
            None => std::env::remove_var(VAR),
        }
    }

    /// Byte-identical parity with the main WPT runner's spawn line: both call
    /// `crate::engine_resolve::engine_exec_command`, so any future divergence
    /// (a re-hardcoded cap in either runner) breaks this test.
    #[test]
    fn dat_spawn_arg_is_byte_identical_to_the_wpt_runner_line() {
        with_vlimit_var_removed(|| {
            let shared = crate::engine_resolve::engine_exec_command(
                "/mnt/engines/kyvelix",
                9453,
                crate::engine_resolve::DEFAULT_ENGINE_VLIMIT_KB,
            );
            assert_eq!(engine_spawn_arg("/mnt/engines/kyvelix", 9453), shared);
        });
    }
}
