#!/usr/bin/env node
// KYVELIX-REALMS-PHASE4 — iframe-heavy realm-creation probe.
//
// The 100-tab soak (`make soak`) has no iframes, so it never exercises the
// per-frame realm creation path Phase 4 speeds up. This probe does: it
// builds one page with N iframes (each of which mints a REAL QuickJS realm
// via `__kyvelix_create_frame_context`) and reports the wall time of the
// navigation, plus the per-frame realm-creation cost read back from the
// engine's own timing log.
//
// Usage:
//   kyvelix --remote-debugging-port=9555 &
//   KYVELIX_PID=$! node scripts/iframe_probe.js [--frames 40] [--port 9555]
//
// Env:
//   KYVELIX_PID      engine process (required, for RSS sampling)
//   KYVELIX_LOG      engine stderr log to scrape for `[phase4]` lines
//                    (optional; without it only the navigation timings are
//                    reported)
//
// Exit code 0 on success, 2 on a connection/protocol error.

const puppeteer = require('puppeteer-core');
const fs = require('fs');

const args = {};
for (let i = 2; i < process.argv.length - 1; i += 2) {
  args[process.argv[i].replace(/^--/, '')] = process.argv[i + 1];
}
const PORT = parseInt(args.port || '9555', 10);
const FRAMES = parseInt(args.frames || '40', 10);

// A frame document with a little script work, so realm creation is not the
// only thing being measured (but stays small enough that it is).
function frameDoc(i) {
  return `data:text/html,<html><body><h1>f${i}</h1><script>` +
    `var w = window; document.title = 'f${i}';` +
    `window.__frameOk = (w.parent !== w) && (typeof document !== 'undefined');` +
    `</script></body></html>`;
}

function readRssKb(pid) {
  try {
    const status = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
    const m = status.match(/^VmRSS:\s+(\d+)\s*kB/m);
    return m ? parseInt(m[1], 10) : null;
  } catch (_) { return null; }
}

function scrapePhase4(path) {
  if (!path) return null;
  let text;
  try { text = fs.readFileSync(path, 'utf8'); } catch (_) { return null; }
  const lines = text.split('\n').filter(l => l.includes('[phase4]'));
  const worlds = [];
  let compile = null;
  for (const line of lines) {
    const m = /world#(\d+) kind=(\w+) mode=(\w+) total=([\d.]+)ms console=([\d.]+)ms dom=([\d.]+)ms fp=([\d.]+)ms vv=([\d.]+)ms hostfns=([\d.]+)ms extras=([\d.]+)ms fallbacks=(\d+)/.exec(line);
    if (m) {
      worlds.push({
        seq: +m[1], kind: m[2], mode: m[3],
        total: +m[4], console: +m[5], dom: +m[6], fp: +m[7],
        vv: +m[8], hostfns: +m[9], extras: +m[10], fallbacks: +m[11],
      });
      continue;
    }
    const c = /compile total=([\d.]+)ms mode=(\w+) cache=\{entries:(\d+),bytes:(\d+),mem_hits:(\d+),disk_hits:(\d+),compiles:(\d+)\}/.exec(line);
    if (c) {
      compile = {
        total: +c[1], mode: c[2], entries: +c[3], bytes: +c[4],
        memHits: +c[5], diskHits: +c[6], compiles: +c[7],
      };
    }
  }
  return { worlds, compile };
}

function stats(values) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const sum = values.reduce((a, b) => a + b, 0);
  return {
    n: values.length,
    mean: sum / values.length,
    p50: sorted[Math.floor(sorted.length * 0.5)],
    p95: sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * 0.95))],
    max: sorted[sorted.length - 1],
  };
}

function fmt(s) {
  if (!s) return 'n/a';
  return `n=${s.n} mean=${s.mean.toFixed(3)}ms p50=${s.p50.toFixed(3)}ms p95=${s.p95.toFixed(3)}ms max=${s.max.toFixed(3)}ms`;
}

(async () => {
  const pid = process.env.KYVELIX_PID ? parseInt(process.env.KYVELIX_PID, 10) : null;
  const browser = await puppeteer.connect({
    browserURL: `http://127.0.0.1:${PORT}`,
    defaultViewport: { width: 800, height: 600 },
  });
  console.log(`Connected (port ${PORT})`);
  const page = await browser.newPage();

  const html = '<html><body>' +
    Array.from({ length: FRAMES }, (_, i) => `<iframe src="${frameDoc(i)}"></iframe>`).join('') +
    '</body></html>';

  const t0 = Date.now();
  await page.goto(`data:text/html,${encodeURIComponent(html)}`, { waitUntil: 'load', timeout: 120000 });
  const navMs = Date.now() - t0;

  // Every frame realm must be a REAL realm: `contentWindow.parent !==
  // contentWindow` and its own `document` (realms Phase 3 assertion,
  // re-checked here so the probe fails loudly if bytecode install ever
  // breaks realm identity). Verified from the parent page so it does not
  // depend on Puppeteer's frame-tree attachment timing.
  const realmCheck = await page.evaluate(() => {
    const iframes = Array.from(document.querySelectorAll('iframe'));
    return {
      attached: iframes.length,
      realRealms: iframes.filter(f => {
        const w = f.contentWindow;
        return !!w && w.parent !== w && typeof w.document !== 'undefined'
          && w.document !== document && w.__frameOk === true;
      }).length,
    };
  });
  const frames = page.frames();

  const rssKb = pid ? readRssKb(pid) : null;
  const scraped = scrapePhase4(process.env.KYVELIX_LOG);

  console.log('\n===== IFRAME PROBE =====');
  console.log(`frames requested:  ${FRAMES}`);
  console.log(`iframes attached:  ${realmCheck.attached}/${FRAMES}`);
  console.log(`realms verified:   ${realmCheck.realRealms}/${FRAMES} (contentWindow.parent !== contentWindow && own document)`);
  console.log(`navigation:        ${navMs} ms`);
  if (rssKb) console.log(`engine VmRSS:      ${rssKb} kB (${(rssKb / 1024).toFixed(1)} MB)`);

  if (scraped) {
    const frameWorlds = scraped.worlds.filter(w => w.kind === 'frame');
    const mainWorlds = scraped.worlds.filter(w => w.kind === 'main');
    console.log(`\n-- engine timing log (${scraped.worlds.length} worlds) --`);
    if (scraped.compile) {
      console.log(`compile (one-time): ${scraped.compile.total.toFixed(3)} ms mode=${scraped.compile.mode} ` +
        `entries=${scraped.compile.entries} bytes=${scraped.compile.bytes} ` +
        `mem_hits=${scraped.compile.memHits} disk_hits=${scraped.compile.diskHits} compiles=${scraped.compile.compiles}`);
    }
    for (const [label, list] of [['main', mainWorlds], ['frame', frameWorlds]]) {
      if (!list.length) continue;
      console.log(`${label} world total:    ${fmt(stats(list.map(w => w.total)))}`);
      console.log(`${label} world dom:      ${fmt(stats(list.map(w => w.dom)))}`);
      console.log(`${label} world fp:       ${fmt(stats(list.map(w => w.fp)))}`);
      console.log(`${label} world hostfns:  ${fmt(stats(list.map(w => w.hostfns)))}`);
      const fb = list.reduce((a, w) => a + w.fallbacks, 0);
      console.log(`${label} fallbacks:       ${fb} (0 = every prelude installed from bytecode)`);
    }
  } else {
    console.log('\n(no KYVELIX_LOG set — engine timing breakdown not scraped)');
  }

  let fail = false;
  if (realmCheck.realRealms !== FRAMES) { console.log(`FAIL: only ${realmCheck.realRealms}/${FRAMES} frame realms verified`); fail = true; }
  const fallbacks = scraped ? scraped.worlds.reduce((a, w) => a + w.fallbacks, 0) : 0;
  if (scraped && fallbacks > 0) { console.log(`FAIL: ${fallbacks} prelude installs fell back to eval`); fail = true; }
  if (fail) { console.log('IFRAME PROBE: FAIL'); process.exit(1); }
  console.log('IFRAME PROBE: PASS');
  await browser.disconnect();
})().catch(e => { console.error('IFRAME PROBE ERROR:', e.message); process.exit(2); });
