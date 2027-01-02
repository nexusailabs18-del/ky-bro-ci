#!/usr/bin/env node
// A28 probe: navigate, then read the skip observables (textFirstStats, phaseTimings).
//
// Navigates one URL in a fresh tab and prints the native `Kyvelix.extract`
// reply as one JSON object on stdout:
//
//   {"ok":true,"extract":{...},"nav":{...},"loaded":true}
//
// The engine's `[WKA36] vis ...` telemetry is written to the engine's own
// stderr (not to this process), so the caller captures that file separately.
//
// Usage: cdp_scrape.mjs <cdp-port> <url> [timeout-ms]
//
// Node >= 21 (global fetch + WebSocket). No npm dependencies.

const port = process.argv[2];
const url = process.argv[3];
const timeoutMs = Number(process.argv[4] || 20000);
if (!port || !url) {
  console.error("usage: cdp_scrape.mjs <cdp-port> <url> [timeout-ms]");
  process.exit(2);
}

const base = `http://127.0.0.1:${port}`;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function finish(obj) {
  process.stdout.write(JSON.stringify(obj) + "\n");
  process.exit(0);
}

async function fetchVersion() {
  const r = await fetch(`${base}/json/version`);
  if (!r.ok) throw new Error(`/json/version -> ${r.status}`);
  return r.json();
}

let version = null;
for (let i = 0; i < 80 && !version; i++) {
  try {
    version = await fetchVersion();
  } catch {
    await sleep(125);
  }
}
if (!version) finish({ ok: false, error: "CDP /json/version unreachable" });

let ws;
try {
  ws = new WebSocket(version.webSocketDebuggerUrl);
} catch (e) {
  finish({ ok: false, error: `WebSocket: ${e}` });
}

let nextId = 0;
const pending = new Map();
const waiters = [];

ws.addEventListener("message", (ev) => {
  let m;
  try {
    m = JSON.parse(ev.data);
  } catch {
    return;
  }
  if (m.id && pending.has(m.id)) {
    const { resolve, reject } = pending.get(m.id);
    pending.delete(m.id);
    if (m.error) reject(new Error(JSON.stringify(m.error)));
    else resolve(m.result);
  } else if (m.method) {
    for (let i = waiters.length - 1; i >= 0; i--) {
      if (waiters[i].pred(m)) {
        waiters[i].resolve(m);
        waiters.splice(i, 1);
      }
    }
  }
});

function call(method, params = {}, sessionId) {
  const id = ++nextId;
  const msg = { id, method, params };
  if (sessionId) msg.sessionId = sessionId;
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify(msg));
    setTimeout(() => {
      if (pending.has(id)) {
        pending.delete(id);
        reject(new Error(`timeout: ${method}`));
      }
    }, timeoutMs);
  });
}

function waitFor(pred, ms) {
  return new Promise((resolve, reject) => {
    const w = { pred, resolve };
    waiters.push(w);
    setTimeout(() => {
      const i = waiters.indexOf(w);
      if (i >= 0) {
        waiters.splice(i, 1);
        reject(new Error("wait timeout"));
      }
    }, ms);
  });
}

try {
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });

  const target = await call("Target.createTarget", { url: "about:blank" });
  const attached = await call("Target.attachToTarget", {
    targetId: target.targetId,
    flatten: true,
  });
  const session = attached.sessionId;
  await call("Runtime.enable", {}, session);
  await call("Page.enable", {}, session);

  // Register the load waiter before navigating: a blocking Page.navigate can
  // deliver Page.loadEventFired before its own response.
  const loadP = waitFor(
    (m) => m.method === "Page.loadEventFired" && (!m.sessionId || m.sessionId === session),
    8000,
  ).catch(() => null);

  const nav = await call("Page.navigate", { url }, session);
  const loadEv = await loadP;
  await sleep(250);

  let extract = null;
  let lastErr = null;
  for (let i = 0; i < 3 && !extract; i++) {
    try {
      const r = await call("Kyvelix.extract", {}, session);
      if (r && r.ok) extract = r;
      else lastErr = r;
    } catch (e) {
      lastErr = String(e);
    }
    if (!extract) await sleep(200);
  }

  const stats = await call("Kyvelix.textFirstStats", {}, session).catch((e) => ({ error: String(e) }));
  const phases = await call("Kyvelix.phaseTimings", {}, session).catch((e) => ({ error: String(e) }));

  await call("Target.closeTarget", { targetId: target.targetId }).catch(() => {});
  ws.close();

  const text = (extract && extract.text) || "";
  finish({
    ok: !!(extract && extract.ok),
    extract: extract ? { ok: extract.ok, text_len: text.length, stop_reason: extract.stop_reason ?? null, head: text.slice(0, 120) } : null,
    textFirstStats: stats,
    phaseTimings: phases,
    nav, loaded: !!loadEv,
  });
} catch (e) {
  try {
    ws.close();
  } catch {}
  finish({ ok: false, error: String(e) });
}
