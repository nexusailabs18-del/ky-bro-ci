#!/usr/bin/env node
// B7 probe: how much layout / style work the engine does around a scrape.
//
// Navigates one URL in a fresh tab, optionally calls `Kyvelix.extract`, then
// prints the CDP `Performance.getMetrics` counters as one JSON object:
//
//   {"ok":true,"extract_len":N,"metrics":{"LayoutCount":..,"RecalcStyleCount":..,...}}
//
// Usage: perf-probe.mjs <cdp-port> <url> [--extract] [timeout-ms]
// Node >= 21. No npm dependencies.

const port = process.argv[2];
const url = process.argv[3];
const args = process.argv.slice(4);
const doExtract = args.includes("--extract");
const timeoutMs = Number(args.find((a) => /^\d+$/.test(a)) || 20000);
if (!port || !url) {
  console.error("usage: perf-probe.mjs <cdp-port> <url> [--extract] [timeout-ms]");
  process.exit(2);
}

const base = `http://127.0.0.1:${port}`;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const finish = (o) => {
  process.stdout.write(JSON.stringify(o) + "\n");
  process.exit(0);
};

let version = null;
for (let i = 0; i < 80 && !version; i++) {
  try {
    const r = await fetch(`${base}/json/version`);
    if (r.ok) version = await r.json();
  } catch {
    await sleep(125);
  }
}
if (!version) finish({ ok: false, error: "CDP /json/version unreachable" });

const ws = new WebSocket(version.webSocketDebuggerUrl);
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
    m.error ? reject(new Error(JSON.stringify(m.error))) : resolve(m.result);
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
  return new Promise((resolve) => {
    const w = { pred, resolve };
    waiters.push(w);
    setTimeout(() => {
      const i = waiters.indexOf(w);
      if (i >= 0) waiters.splice(i, 1);
      resolve(null);
    }, ms);
  });
}

try {
  await new Promise((res, rej) => {
    ws.addEventListener("open", res, { once: true });
    ws.addEventListener("error", rej, { once: true });
  });

  const target = await call("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await call("Target.attachToTarget", {
    targetId: target.targetId,
    flatten: true,
  });
  await call("Runtime.enable", {}, sessionId);
  await call("Page.enable", {}, sessionId);
  let perf = true;
  try {
    await call("Performance.enable", {}, sessionId);
  } catch {
    perf = false;
  }

  const loadP = waitFor(
    (m) => m.method === "Page.loadEventFired" && (!m.sessionId || m.sessionId === sessionId),
    8000,
  );
  await call("Page.navigate", { url }, sessionId);
  await loadP;
  await sleep(250);

  let extractLen = null;
  if (doExtract) {
    for (let i = 0; i < 3; i++) {
      try {
        const r = await call("Kyvelix.extract", {}, sessionId);
        if (r && r.ok) {
          extractLen = ((r.extract || r).text || "").length;
          break;
        }
      } catch {}
      await sleep(200);
    }
  }

  let metrics = null;
  if (perf) {
    const m = await call("Performance.getMetrics", {}, sessionId);
    metrics = {};
    const raw = m && m.metrics;
    if (Array.isArray(raw)) for (const { name, value } of raw) metrics[name] = value;
    else if (raw && typeof raw === "object") Object.assign(metrics, raw);
    else metrics._raw = m;
  }

  await call("Target.closeTarget", { targetId: target.targetId }).catch(() => {});
  ws.close();
  finish({ ok: true, extract_len: extractLen, metrics });
} catch (e) {
  try {
    ws.close();
  } catch {}
  finish({ ok: false, error: String(e) });
}
