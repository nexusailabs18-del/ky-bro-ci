#!/usr/bin/env node
// Memory analysis script for kyvelix

const puppeteer = require('puppeteer-core');
const fs = require('fs');

const PORT = 9555;
const TABS = 20;

function readRssKb(pid) {
  const status = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
  const rss = parseInt(status.match(/^VmRSS:\s+(\d+)\s*kB/m)[1], 10);
  const hwm = parseInt(status.match(/^VmHWM:\s+(\d+)\s*kB/m)[1], 10);
  return { rssKb: rss, hwmKb: hwm };
}

function readSmapsRollup(pid) {
  try {
    const content = fs.readFileSync(`/proc/${pid}/smaps_rollup`, 'utf8');
    const lines = content.trim().split('\n');
    const result = {};
    for (const line of lines) {
      const [key, value] = line.split(':').map(s => s.trim());
      if (key && value) {
        result[key] = value;
      }
    }
    return result;
  } catch (e) {
    return { error: e.message };
  }
}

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
    await new Promise(r => setTimeout(r, 100));
  }
  throw new Error(`engine did not answer on port ${port} within ${timeoutMs} ms: ${lastErr && lastErr.message}`);
}

async function getCDPMemoryInfo(browser, targetId) {
  try {
    const client = await browser.createCDPSession(targetId);
    await client.send('Memory.enable');
    const domCounters = await client.send('Memory.getDOMCounters');
    await client.detach();
    return domCounters;
  } catch (e) {
    return { error: e.message };
  }
}

async function main() {
  const pid = process.env.KYVELIX_PID ? parseInt(process.env.KYVELIX_PID, 10) : null;
  if (!pid) {
    console.error('KYVELIX_PID not set');
    process.exit(2);
  }
  
  const version = await waitForEngine(PORT, 60000);
  console.log(`Engine ready: ${version.Browser || 'kyvelix'} (${version['Protocol-Version'] || '?'})`);
  const browser = await puppeteer.connect({ browserURL: `http://127.0.0.1:${PORT}`, defaultViewport: { width: 800, height: 600 } });
  console.log(`Connected (engine pid=${pid})`);

  const base = readRssKb(pid);
  const baseSmaps = readSmapsRollup(pid);
  console.log(`Baseline: VmRSS=${base.rssKb} kB VmHWM=${base.hwmKb} kB`);
  console.log(`Baseline smaps: RSS=${baseSmaps.Rss} kB Pss_Dirty=${baseSmaps.Pss_Dirty} kB Private_Dirty=${baseSmaps.Private_Dirty} kB`);

  const pages = [];
  for (let i = 0; i < TABS; i++) {
    const page = await browser.newPage();
    pages.push(page);
    if ((i + 1) % 5 === 0) {
      const s = readRssKb(pid);
      const smaps = readSmapsRollup(pid);
      console.log(`[${i + 1} tabs] VmRSS=${s.rssKb} kB (smaps RSS=${smaps.Rss} kB, Private_Dirty=${smaps.Private_Dirty} kB)`);
    }
  }

  // Get CDP Memory info for each tab
  console.log('\n=== CDP Memory.getDOMCounters per tab ===');
  const targets = await browser.targets();
  for (const target of targets) {
    if (target.type() === 'page') {
      const memInfo = await getCDPMemoryInfo(browser, target._targetId);
      console.log(`Target ${target._targetId} (${target.url()}):`, JSON.stringify(memInfo));
    }
  }

  // Navigate each tab once
  const CORPUS = [
    'about:blank',
    'data:text/html,<html><body><h1>soak</h1><script>1+1</script></body></html>',
    'data:text/html,<html><body><div id="a">x</div><script>document.getElementById("a").textContent="y"</script></body></html>',
    'data:text/html,<html><body><ul><li>1</li><li>2</li></ul><script>document.querySelectorAll("li").length</script></body></html>',
    'data:text/html,<html><body><canvas id="c" width="10" height="10"></canvas><script>document.title="t"</script></body></html>',
  ];

  for (let i = 0; i < pages.length; i++) {
    const url = CORPUS[i % CORPUS.length];
    try {
      await pages[i].goto(url, { waitUntil: 'load', timeout: 30000 });
    } catch (e) {
      console.log(`Navigation failed for tab ${i}: ${e.message}`);
    }
  }

  const afterNav = readRssKb(pid);
  const afterNavSmaps = readSmapsRollup(pid);
  console.log(`\nAfter navigation: VmRSS=${afterNav.rssKb} kB VmHWM=${afterNav.hwmKb} kB`);
  console.log(`After nav smaps: RSS=${afterNavSmaps.Rss} kB Pss_Dirty=${afterNavSmaps.Pss_Dirty} kB Private_Dirty=${afterNavSmaps.Private_Dirty} kB`);

  // Get CDP Memory info after navigation
  console.log('\n=== CDP Memory.getDOMCounters after navigation ===');
  const targetsAfter = await browser.targets();
  for (const target of targetsAfter) {
    if (target.type() === 'page') {
      const memInfo = await getCDPMemoryInfo(browser, target._targetId);
      console.log(`Target ${target._targetId} (${target.url()}):`, JSON.stringify(memInfo));
    }
  }

  // Close all tabs
  for (const page of pages) {
    await page.close();
  }

  const afterClose = readRssKb(pid);
  const afterCloseSmaps = readSmapsRollup(pid);
  console.log(`\nAfter closing all tabs: VmRSS=${afterClose.rssKb} kB VmHWM=${afterClose.hwmKb} kB`);
  console.log(`After close smaps: RSS=${afterCloseSmaps.Rss} kB Pss_Dirty=${afterCloseSmaps.Pss_Dirty} kB Private_Dirty=${afterCloseSmaps.Private_Dirty} kB`);

  const totalGrowth = afterNav.rssKb - base.rssKb;
  const perTab = totalGrowth / TABS;
  const retained = afterClose.rssKb - base.rssKb;
  
  console.log('\n===== MEMORY ANALYSIS =====');
  console.log(`Tabs: ${TABS}`);
  console.log(`Baseline RSS: ${base.rssKb} kB`);
  console.log(`After ${TABS} tabs created: ${afterNav.rssKb} kB`);
  console.log(`Total growth: ${totalGrowth} kB`);
  console.log(`Per-tab average: ${perTab.toFixed(1)} kB`);
  console.log(`After close: ${afterClose.rssKb} kB`);
  console.log(`Retained (leak): ${retained} kB`);
  console.log(`Retained per tab: ${(retained / TABS).toFixed(1)} kB`);

  await browser.disconnect();
}

main().catch(e => { console.error('ERROR:', e.message); process.exit(2); });
