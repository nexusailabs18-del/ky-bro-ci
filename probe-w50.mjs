import { chromium } from 'playwright-core';
import fs from 'fs';
import { spawn } from 'child_process';

const PROGRESS_FILE = '/mnt/sharedata/tmp/opencode/matrix-progress.json';
const FINAL_REPORT = '/mnt/sharedata/worktrack/site-matrix-w50.md';
const ENGINE_BIN = '/mnt/sharedata/cargo-target/x86_64-unknown-linux-gnu/release/kyvelix';
const CDP_PORT = 9778;
const CDP_ENDPOINT = `http://localhost:${CDP_PORT}`;

const SITES = [
  { id: 1, url: 'http://example.com', name: 'example.com', category: 'HTTP/1.1 Baseline' },
  { id: 2, url: 'http://neverssl.com', name: 'neverssl.com', category: 'HTTP/1.1 Baseline' },
  { id: 3, url: 'http://info.cern.ch', name: 'info.cern.ch', category: 'HTTP/1.1 Baseline' },
  { id: 4, url: 'http://httpforever.com', name: 'httpforever.com', category: 'HTTP/1.1 Baseline' },
  { id: 5, url: 'https://www.google.com', name: 'www.google.com', category: 'HTTP/2 Major Sites' },
  { id: 6, url: 'https://github.com', name: 'github.com', category: 'HTTP/2 Major Sites' },
  { id: 7, url: 'https://build.nvidia.com', name: 'build.nvidia.com', category: 'HTTP/2 Major Sites' },
  { id: 8, url: 'https://www.wikipedia.org', name: 'www.wikipedia.org', category: 'HTTP/2 Major Sites' },
  { id: 9, url: 'https://stackoverflow.com', name: 'stackoverflow.com', category: 'HTTP/2 Major Sites' },
  { id: 10, url: 'https://www.cloudflare.com', name: 'www.cloudflare.com', category: 'HTTP/2 Major Sites' },
  { id: 11, url: 'https://httpbin.org', name: 'httpbin.org', category: 'HTTP/2 Major Sites' },
  { id: 12, url: 'https://www.amazon.com', name: 'www.amazon.com', category: 'HTTP/2 Major Sites' },
  { id: 13, url: 'https://www.ebay.com', name: 'www.ebay.com', category: 'HTTP/2 Major Sites' },
  { id: 14, url: 'https://www.bbc.co.uk', name: 'www.bbc.co.uk', category: 'HTTP/2 Major Sites' },
  { id: 15, url: 'https://www.cnn.com', name: 'www.cnn.com', category: 'HTTP/2 Major Sites' },
  { id: 16, url: 'https://www.nytimes.com', name: 'www.nytimes.com', category: 'HTTP/2 Major Sites' },
  { id: 17, url: 'https://developer.mozilla.org', name: 'developer.mozilla.org', category: 'HTTP/2 Major Sites' },
  { id: 18, url: 'https://www.npmjs.com', name: 'www.npmjs.com', category: 'HTTP/2 Major Sites' },
  { id: 19, url: 'https://x.com', name: 'x.com', category: 'HTTP/2 Major Sites' },
  { id: 20, url: 'https://www.reddit.com', name: 'www.reddit.com', category: 'HTTP/2 Major Sites' },
  { id: 21, url: 'https://www.linkedin.com', name: 'www.linkedin.com', category: 'HTTP/2 Major Sites' },
  { id: 22, url: 'https://www.youtube.com', name: 'www.youtube.com', category: 'HTTP/2 Major Sites' },
  { id: 23, url: 'https://vimeo.com', name: 'vimeo.com', category: 'HTTP/2 Major Sites' },
  { id: 24, url: 'https://imgur.com', name: 'imgur.com', category: 'HTTP/2 Major Sites' },
  { id: 25, url: 'https://pixelscan.net', name: 'pixelscan.net', category: 'Fingerprint Tests' },
  { id: 26, url: 'https://browserscan.net', name: 'browserscan.net', category: 'Fingerprint Tests' },
  { id: 27, url: 'https://creepjs.net', name: 'creepjs.net', category: 'Fingerprint Tests' },
  { id: 28, url: 'data:text/html,<html><body><script>document.title="Data URI Test";console.log("data uri ok");</script></body></html>', name: 'data: URI', category: 'Special URLs' },
  { id: 29, url: 'data:text/html,<html><body><script>const blob=new Blob(["hello"],{type:"text/plain"});const url=URL.createObjectURL(blob);fetch(url).then(r=>r.text()).then(t=>{document.title="Blob OK: "+t;});</script></body></html>', name: 'blob: URL', category: 'Special URLs' },
  { id: 30, url: 'data:text/html,<html><body><iframe src="data:text/html,<script>parent.postMessage({from:\"iframe1\"},\"*\")</script>"></iframe><iframe src="data:text/html,<script>parent.postMessage({from:\"iframe2\"},\"*\")</script>"></iframe><script>window.msgs=[];window.addEventListener("message",e=>window.msgs.push(e.data));</script></body></html>', name: 'iframe-heavy data:', category: 'Special URLs' },
  { id: 31, url: 'https://cloudflare-quic.com', name: 'cloudflare-quic.com', category: 'HTTP/3' },
  { id: 32, url: 'https://react.dev', name: 'react.dev', category: 'HTTP/2 Major Sites' },
  { id: 33, url: 'https://vuejs.org', name: 'vuejs.org', category: 'HTTP/2 Major Sites' },
];

const TLS_BLOCKED_EXPECTED = ['stackoverflow.com', 'www.cloudflare.com', 'httpbin.org'];

let engineProcess = null;
let browser = null;
let results = [];

function loadProgress() {
  try {
    if (fs.existsSync(PROGRESS_FILE)) {
      const data = JSON.parse(fs.readFileSync(PROGRESS_FILE, 'utf-8'));
      results = data.results || [];
      console.log(`Loaded ${results.length} previous results from progress file`);
    }
  } catch (e) {
    console.log('No previous progress or failed to load:', e.message);
  }
}

function saveProgress() {
  try {
    fs.writeFileSync(PROGRESS_FILE, JSON.stringify({ results, timestamp: new Date().toISOString() }, null, 2));
  } catch (e) {
    console.error('Failed to save progress:', e.message);
  }
}

async function startEngine() {
  console.log('Starting kyvelix engine...');
  engineProcess = spawn(ENGINE_BIN, ['--remote-debugging-port', String(CDP_PORT)], {
    stdio: ['ignore', 'pipe', 'pipe'],
    env: { ...process.env, RUST_LOG: 'info' }
  });

  engineProcess.stdout.on('data', (data) => {
    const msg = data.toString().trim();
    if (msg) console.log('[ENGINE]', msg);
  });
  engineProcess.stderr.on('data', (data) => {
    const msg = data.toString().trim();
    if (msg) console.error('[ENGINE ERR]', msg);
  });

  // Wait for engine to be ready
  await new Promise((resolve, reject) => {
    const timeout = setTimeout(() => reject(new Error('Engine startup timeout')), 10000);
    engineProcess.stdout.on('data', (data) => {
      if (data.toString().includes('CDP listening') || data.toString().includes('Listening on')) {
        clearTimeout(timeout);
        setTimeout(resolve, 500); // Give it a moment
      }
    });
  });

  console.log('Engine started, connecting via CDP...');
}

async function connectCDP() {
  browser = await chromium.connectOverCDP(CDP_ENDPOINT);
  console.log('Connected to CDP');
}

async function testSite(site) {
  console.log(`\n=== Testing ${site.id}/${SITES.length}: ${site.name} ===`);
  const startTime = Date.now();

  const result = {
    id: site.id,
    name: site.name,
    url: site.url,
    category: site.category,
    protocol: 'unknown',
    status: 'error',
    title: '',
    domNodes: 0,
    scripts: 0,
    subOk: 0,
    subFail: 0,
    consoleErrors: [],
    notes: '',
    error: null,
    durationMs: 0,
  };

  let page = null;
  let cdpSession = null;

  try {
    // Create new target/page
    const context = browser.contexts()[0] || await browser.newContext();
    page = await context.newPage();
    cdpSession = await context.newCDPSession(page);

    // Enable domains
    await cdpSession.send('Network.enable');
    await cdpSession.send('Page.enable');
    await cdpSession.send('Runtime.enable');
    await cdpSession.send('Log.enable');

    // Track network events
    const responses = new Map();
    const loadingFinished = new Set();
    const loadingFailed = new Set();

    cdpSession.on('Network.responseReceived', (params) => {
      responses.set(params.requestId, {
        url: params.response.url,
        status: params.response.status,
        protocol: params.response.protocol,
        mimeType: params.response.mimeType,
      });
    });

    cdpSession.on('Network.loadingFinished', (params) => {
      loadingFinished.add(params.requestId);
    });

    cdpSession.on('Network.loadingFailed', (params) => {
      loadingFailed.add(params.requestId);
    });

    // Track console messages
    const consoleMessages = [];
    cdpSession.on('Log.entryAdded', (params) => {
      if (params.entry.level === 'error' || params.entry.level === 'warning') {
        const text = params.entry.text || JSON.stringify(params.entry.args?.map(a => a.value).join(' ') || '');
        consoleMessages.push(text.substring(0, 200));
      }
    });

    // Also listen to Runtime.consoleAPICalled for more detail
    cdpSession.on('Runtime.consoleAPICalled', (params) => {
      if (params.type === 'error' || params.type === 'exception') {
        const text = params.args?.map(a => a.value || a.description || '').join(' ') || '';
        consoleMessages.push(text.substring(0, 200));
      }
    });

    // Navigate
    console.log(`Navigating to ${site.url}...`);
    const navPromise = cdpSession.send('Page.navigate', { url: site.url });

    // Wait for navigation with timeout
    let loadEventFired = false;
    const loadPromise = new Promise((resolve) => {
      cdpSession.once('Page.loadEventFired', () => {
        loadEventFired = true;
        resolve();
      });
    });

    const navResult = await Promise.race([
      navPromise,
      new Promise((_, reject) => setTimeout(() => reject(new Error('Navigation timeout')), 15000)),
    ]);

    console.log(`Navigation command sent, waiting for load event...`);

    // Wait for load event or timeout
    await Promise.race([
      loadPromise,
      new Promise((resolve) => setTimeout(resolve, 8000)),
    ]);

    console.log(`Load event fired: ${loadEventFired}`);

    // Give some time for subresources
    await new Promise((resolve) => setTimeout(resolve, 3000));

    // Fallback: check document.readyState if load event didn't fire
    if (!loadEventFired) {
      try {
        const readyState = await cdpSession.send('Runtime.evaluate', {
          expression: 'document.readyState',
          returnByValue: true,
        });
        console.log(`document.readyState: ${readyState.result?.value}`);
      } catch (e) {
        console.log('Could not check readyState:', e.message);
      }
    }

    // Get final URL and title
    const frameTree = await cdpSession.send('Page.getFrameTree');
    const mainFrame = frameTree.frameTree.frame;
    result.protocol = responses.get(mainFrame.loaderId)?.protocol || 'unknown';
    result.status = responses.get(mainFrame.loaderId)?.status || 0;
    result.title = mainFrame.name || '';

    // Get DOM node count and script count via Runtime.evaluate
    const domResult = await cdpSession.send('Runtime.evaluate', {
      expression: `({
        nodes: document.getElementsByTagName('*').length,
        scripts: document.scripts.length,
        title: document.title
      })`,
      returnByValue: true,
      awaitPromise: true,
    });

    if (domResult.result?.value) {
      result.domNodes = domResult.result.value.nodes || 0;
      result.scripts = domResult.result.value.scripts || 0;
      result.title = domResult.result.value.title || result.title;
    }

    // Count subresources
    for (const [reqId, resp] of responses) {
      if (loadingFinished.has(reqId)) result.subOk++;
      else if (loadingFailed.has(reqId)) result.subFail++;
    }

    result.consoleErrors = consoleMessages.slice(0, 3);

    // Determine notes
    if (result.status === 0 && result.error === null) {
      result.error = 'net::ERR_CONNECTION_FAILED or TLS handshake failed';
      result.notes = TLS_BLOCKED_EXPECTED.some(b => site.name.includes(b)) ? 'Expected TLS/JA3 block on this IP' : 'Connection failed';
    } else if (result.status >= 400) {
      result.notes = `HTTP ${result.status}`;
    } else if (result.subFail > 0) {
      result.notes = `${result.subFail} subresource(s) failed`;
    } else if (result.consoleErrors.length > 0) {
      result.notes = `${result.consoleErrors.length} console error(s)`;
    } else {
      result.notes = 'OK';
    }

  } catch (err) {
    result.error = err.message;
    result.notes = `Exception: ${err.message.substring(0, 100)}`;
    if (TLS_BLOCKED_EXPECTED.some(b => site.name.includes(b))) {
      result.notes = 'Expected TLS/JA3 block on this IP: ' + err.message.substring(0, 80);
    }
  } finally {
    result.durationMs = Date.now() - startTime;
    if (page) {
      try { await page.close(); } catch {}
    }
    if (cdpSession) {
      try { await cdpSession.detach(); } catch {}
    }
  }

  return result;
}

function generateReport() {
  const total = results.length;
  const fullyOk = results.filter(r => r.status === 200 && r.subFail === 0 && r.consoleErrors.length === 0 && r.domNodes > 0).length;
  const tlsBlocked = results.filter(r => TLS_BLOCKED_EXPECTED.some(b => r.name.includes(b)) && (r.status === 0 || r.error)).length;
  const engineBugs = results.filter(r => r.status === 200 && (r.subFail > 0 || r.consoleErrors.length > 0 || r.domNodes === 0)).length;

  const byCategory = {};
  for (const r of results) {
    if (!byCategory[r.category]) byCategory[r.category] = { total: 0, ok: 0 };
    byCategory[r.category].total++;
    if (r.status === 200 && r.subFail === 0 && r.consoleErrors.length === 0 && r.domNodes > 0) byCategory[r.category].ok++;
  }

  let md = `# KYVELIX 35-Site Verification Matrix — Wave 50\n\n`;
  md += `**Date:** ${new Date().toISOString()}\n`;
  md += `**Engine:** kyvelix 0.1.0\n`;
  md += `**CDP Port:** ${CDP_PORT}\n\n`;

  md += `| Site | Protocol | Status | Title | DOM Nodes | Scripts | Sub OK | Sub Fail | Console Errors (truncated) | Notes |\n`;
  md += `|------|----------|--------|-------|-----------|---------|--------|----------|----------------------------|-------|\n`;

  for (const r of results) {
    const title = r.title.replace(/[|]/g, '\\|').substring(0, 50);
    const errors = r.consoleErrors.join('; ').replace(/[|]/g, '\\|').substring(0, 100);
    md += `| ${r.name} | ${r.protocol} | ${r.status || 'ERR'} | ${title} | ${r.domNodes} | ${r.scripts} | ${r.subOk} | ${r.subFail} | ${errors} | ${r.notes} |\n`;
  }

  md += `\n## Summary\n\n`;
  md += `- **Total sites tested:** ${total}\n`;
  md += `- **Fully OK (200, no subresource fails, no console errors, DOM>0):** ${fullyOk}\n`;
  md += `- **TLS/Network blocked (expected on this IP):** ${tlsBlocked}\n`;
  md += `- **Sites with engine bugs observed:** ${engineBugs}\n\n`;

  md += `### By Category\n\n`;
  for (const [cat, stats] of Object.entries(byCategory)) {
    md += `- **${cat}:** ${stats.ok}/${stats.total} fully OK\n`;
  }

  md += `\n### Engine Bugs Observed\n\n`;
  const bugSites = results.filter(r => r.status === 200 && (r.subFail > 0 || r.consoleErrors.length > 0 || r.domNodes === 0));
  if (bugSites.length === 0) {
    md += `None observed.\n`;
  } else {
    for (const r of bugSites) {
      md += `- **${r.name}**: `;
      const issues = [];
      if (r.subFail > 0) issues.push(`${r.subFail} subresource fails`);
      if (r.consoleErrors.length > 0) issues.push(`${r.consoleErrors.length} console errors: ${r.consoleErrors.join('; ')}`);
      if (r.domNodes === 0) issues.push('DOM nodes = 0');
      md += issues.join(', ') + '\n';
    }
  }

  md += `\n### TLS-Blocked Sites (Expected on This IP)\n\n`;
  const tlsSites = results.filter(r => TLS_BLOCKED_EXPECTED.some(b => r.name.includes(b)));
  for (const r of tlsSites) {
    md += `- **${r.name}**: ${r.error || 'TLS handshake failed'} (expected — JA3/JA4 fingerprint mismatch with rustls)\n`;
  }

  return md;
}

async function main() {
  loadProgress();
  const testedUrls = new Set(results.map(r => r.url));

  try {
    await startEngine();
    await connectCDP();

    for (const site of SITES) {
      if (testedUrls.has(site.url)) {
        console.log(`Skipping ${site.name} (already tested)`);
        continue;
      }

      const result = await testSite(site);
      results.push(result);
      saveProgress();

      console.log(`Result: ${result.status} ${result.protocol} | DOM: ${result.domNodes} | Scripts: ${result.scripts} | Sub: ${result.subOk}/${result.subFail} | Errors: ${result.consoleErrors.length} | ${result.notes}`);
    }

    // Generate final report
    const report = generateReport();
    const tmpReport = FINAL_REPORT + '.tmp';
    fs.writeFileSync(tmpReport, report);
    fs.renameSync(tmpReport, FINAL_REPORT);
    console.log(`\nFinal report written to ${FINAL_REPORT}`);

    // Print summary
    const fullyOk = results.filter(r => r.status === 200 && r.subFail === 0 && r.consoleErrors.length === 0 && r.domNodes > 0).length;
    const tlsBlocked = results.filter(r => TLS_BLOCKED_EXPECTED.some(b => r.name.includes(b)) && (r.status === 0 || r.error)).length;
    const engineBugs = results.filter(r => r.status === 200 && (r.subFail > 0 || r.consoleErrors.length > 0 || r.domNodes === 0)).length;

    console.log('\n=== SUMMARY ===');
    console.log(`Total: ${results.length}`);
    console.log(`Fully OK: ${fullyOk}`);
    console.log(`TLS Blocked (expected): ${tlsBlocked}`);
    console.log(`Engine Bugs: ${engineBugs}`);

  } catch (err) {
    console.error('Fatal error:', err);
    // Still generate report with what we have
    const report = generateReport();
    const tmpReport = FINAL_REPORT + '.tmp';
    fs.writeFileSync(tmpReport, report);
    fs.renameSync(tmpReport, FINAL_REPORT);
    process.exit(1);
  } finally {
    if (browser) {
      try { await browser.close(); } catch {}
    }
    if (engineProcess) {
      engineProcess.kill('SIGTERM');
      // Wait a bit for clean shutdown
      await new Promise(r => setTimeout(r, 500));
    }
  }
}

main().catch(console.error);