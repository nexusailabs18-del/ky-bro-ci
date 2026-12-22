#!/usr/bin/env node
// M11 E5 gate: 100-tab soak, 100 tabs ≤ 2.0 GB (readme.md §12, §10.1 Soak row)
//
// Usage:
//   kyvelix --remote-debugging-port=9555 &
//   node scripts/soak.js [--tabs 100] [--navs 100] [--port 9555]
//
// Env: KYVELIX_PID (engine process to monitor; if unset, reads RSS via /json/version? no — required for RSS).
// RSS is sampled from /proc/<pid>/status (VmRSS/VmHWM) of the engine process.

const puppeteer = require('puppeteer-core');
const fs = require('fs');

const args = {};
for (let i = 2; i < process.argv.length - 1; i += 2) {
  args[process.argv[i].replace(/^--/, '')] = process.argv[i + 1];
}
const PORT = parseInt(args.port || '9555', 10);
const TABS = parseInt(args.tabs || '100', 10);
const NAVS = parseInt(args.navs || '100', 10);
const BUDGET_BYTES = 2.0 * 1024 * 1024 * 1024;
const CONCURRENCY = 10; // tabs navigating in parallel

function readRssKb(pid) {
  const status = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
  const rss = parseInt(status.match(/^VmRSS:\s+(\d+)\s*kB/m)[1], 10);
  const hwm = parseInt(status.match(/^VmHWM:\s+(\d+)\s*kB/m)[1], 10);
  return { rssKb: rss, hwmKb: hwm };
}

function procArgv(pid) {
  try {
    return fs.readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0').filter(s => s.length > 0);
  } catch (_) { return []; }
}

function isEngineProc(pid) {
  const argv = procArgv(pid);
  if (argv.length === 0) return false;
  const exe = argv[0];
  return exe === 'kyvelix' || exe.endsWith('/kyvelix');
}

function childPids(pid) {
  try {
    return fs.readFileSync(`/proc/${pid}/task/${pid}/children`, 'utf8').trim().split(/\s+/).filter(Boolean).map(Number);
  } catch (_) { return []; }
}

// `make soak` launches the engine under `timeout`, so KYVELIX_PID can name the
// wrapper (a ~2 MB C program) instead of the engine. Walk down to the real
// engine process so VmRSS/VmHWM sampling measures the process the ≤2 GB
// budget actually applies to.
function resolveEnginePid(pid) {
  if (isEngineProc(pid)) return pid;
  const queue = [[pid, 0]];
  while (queue.length) {
    const [cur, depth] = queue.shift();
    if (depth > 3) continue;
    for (const kid of childPids(cur)) {
      if (isEngineProc(kid)) return kid;
      queue.push([kid, depth + 1]);
    }
  }
  return pid;
}

const sleep = (ms) => new Promise(r => setTimeout(r, ms));

// KYVELIX-REALMS-PHASE4 (wave-27 race fix): `make soak` used to `sleep 2`
// before launching this script, which raced engine startup of the ~164 MB
// debug binary — puppeteer's `connect({browserURL})` does a single fetch and
// fails outright ("fetch failed") when the port is not listening yet. Poll
// the CDP HTTP endpoint instead, so the soak no longer depends on a fixed
// startup delay.
async function waitForEngine(port, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  let lastErr = null;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/json/version`);
      if (res.ok) return await res.json();
      lastErr = new Error(`HTTP ${res.status}`);
    } catch (e) {
      lastErr = e;
    }
    await sleep(100);
  }
  throw new Error(`engine did not answer on port ${port} within ${timeoutMs} ms: ${lastErr && lastErr.message}`);
}

// Mixed local corpus — NO external network.
const CORPUS = [
  'about:blank',
  'data:text/html,<html><body><h1>soak</h1><script>1+1</script></body></html>',
  'data:text/html,<html><body><div id="a">x</div><script>document.getElementById("a").textContent="y"</script></body></html>',
  'data:text/html,<html><body><ul><li>1</li><li>2</li></ul><script>document.querySelectorAll("li").length</script></body></html>',
  'data:text/html,<html><body><canvas id="c" width="10" height="10"></canvas><script>document.title="t"</script></body></html>',
];

(async () => {
  const pid = process.env.KYVELIX_PID ? parseInt(process.env.KYVELIX_PID, 10) : null;
  if (!pid) {
    console.error('KYVELIX_PID not set — point it at the engine process');
    process.exit(2);
  }
  const version = await waitForEngine(PORT, 60000);
  console.log(`Engine ready: ${version.Browser || 'kyvelix'} (${version['Protocol-Version'] || '?'})`);
  const browser = await puppeteer.connect({ browserURL: `http://127.0.0.1:${PORT}`, defaultViewport: { width: 800, height: 600 } });
  const enginePid = resolveEnginePid(pid);
  if (enginePid !== pid) console.log(`Resolved engine pid ${pid} -> ${enginePid} (KYVELIX_PID named a wrapper process)`);
  console.log(`Connected (engine pid=${enginePid})`);

  const base = readRssKb(enginePid);
  console.log(`Baseline: VmRSS=${base.rssKb} kB VmHWM=${base.hwmKb} kB`);

  const t0 = Date.now();
  const pages = [];
  for (let i = 0; i < TABS; i++) {
    const page = await browser.newPage();
    pages.push(page);
    if ((i + 1) % 20 === 0) {
      const s = readRssKb(enginePid);
      console.log(`[${i + 1} tabs] VmRSS=${s.rssKb} kB`);
    }
  }

  const samples = [];
  let navCount = 0;
  for (let round = 0; round < NAVS; round++) {
    // each tab navigates once per round; CONCURRENCY tabs in parallel
    for (let b = 0; b < TABS; b += CONCURRENCY) {
      const batch = pages.slice(b, b + CONCURRENCY);
      await Promise.all(batch.map(async (page, j) => {
        const url = CORPUS[(round + b + j) % CORPUS.length];
        await page.goto(url, { waitUntil: 'load', timeout: 30000 });
      }));
      navCount += batch.length;
    }
    if ((round + 1) % 10 === 0) {
      const s = readRssKb(enginePid);
      samples.push({ round: round + 1, navCount, rssKb: s.rssKb, hwmKb: s.hwmKb });
      console.log(`[round ${round + 1}/${NAVS}] navs=${navCount} VmRSS=${s.rssKb} VmHWM=${s.hwmKb}`);
    }
  }

  const end = readRssKb(enginePid);
  const highWaterKb = Math.max(end.hwmKb, ...samples.map(s => s.hwmKb));
  const perTabKb = highWaterKb / TABS;

  // Leak heuristic: RSS growth per navigation in first half vs second half of rounds.
  const half = Math.floor(samples.length / 2);
  const slope = (a, b) => (b.rssKb - a.rssKb) / (b.navCount - a.navCount);
  const firstHalfSlope = half > 0 ? slope(samples[0], samples[half]) : 0;
  const lastHalfSlope = half > 0 ? slope(samples[half], samples[samples.length - 1]) : 0;

  console.log('\n===== SOAK RESULT =====');
  console.log(`tabs:            ${pages.length}`);
  console.log(`navigations:     ${navCount} (${NAVS} rounds × ${TABS} tabs)`);
  console.log(`duration:        ${((Date.now() - t0) / 1000).toFixed(1)} s`);
  console.log(`final VmRSS:     ${end.rssKb} kB`);
  console.log(`high-water:      ${highWaterKb} kB (${(highWaterKb / 1024).toFixed(1)} MB)`);
  console.log(`per-tab avg:     ${perTabKb.toFixed(1)} kB`);
  console.log(`growth kB/nav:   first half ${firstHalfSlope.toFixed(3)}, second half ${lastHalfSlope.toFixed(3)}`);

  let fail = false;
  if (pages.length !== TABS) { console.log(`FAIL: expected ${TABS} tabs, got ${pages.length}`); fail = true; }
  if (highWaterKb > BUDGET_BYTES / 1024) { console.log(`FAIL: high-water ${(highWaterKb / 1024).toFixed(1)} MB > 2048 MB budget`); fail = true; }
  if (lastHalfSlope > firstHalfSlope * 1.5 && lastHalfSlope > 0.05) {
    console.log(`FAIL: leak heuristic — RSS growth not flattening (first ${firstHalfSlope.toFixed(3)}, second ${lastHalfSlope.toFixed(3)} kB/nav)`);
    fail = true;
  }
  if (fail) { console.log('SOAK: FAIL'); process.exit(1); }
  console.log('SOAK: PASS');
  await browser.disconnect();
})().catch(e => { console.error('SOAK ERROR:', e.message); process.exit(2); });
