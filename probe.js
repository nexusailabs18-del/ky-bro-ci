const { chromium } = require('playwright');

async function probe(url, label) {
  console.log(`\n=== Probing ${label}: ${url} ===`);
  const browser = await chromium.connectOverCDP('http://127.0.0.1:9333');
  const context = browser.contexts()[0];
  const page = context.pages()[0] || await context.newPage();
  
  try {
    const response = await page.goto(url, { waitUntil: 'load', timeout: 30000 });
    console.log(`Status: ${response?.status()}`);
    
    const title = await page.title();
    console.log(`Title: ${title}`);
    
    const readyState = await page.evaluate(() => document.readyState);
    console.log(`readyState: ${readyState}`);
    
    const nodeCount = await page.evaluate(() => document.getElementsByTagName('*').length);
    console.log(`DOM nodes: ${nodeCount}`);
    
    // Check for load event
    const loadEventFired = await page.evaluate(() => window.__kyLoadEventFired || false);
    console.log(`loadEventFired (shim): ${loadEventFired}`);
    
    await browser.close();
    return { url, title, readyState, nodeCount, success: readyState === 'complete' };
  } catch (e) {
    console.log(`ERROR: ${e.message}`);
    await browser.close();
    return { url, error: e.message, success: false };
  }
}

async function main() {
  const urls = [
    ['http://example.com', 'example.com'],
    ['https://github.com', 'github.com'],
    ['https://build.nvidia.com', 'build.nvidia.com'],
    ['https://wikipedia.org', 'wikipedia.org'],
  ];
  
  const results = [];
  for (const [url, label] of urls) {
    const result = await probe(url, label);
    results.push(result);
  }
  
  console.log('\n=== SUMMARY ===');
  for (const r of results) {
    if (r.success) {
      console.log(`✓ ${r.url}: readyState=${r.readyState}, title="${r.title}", nodes=${r.nodeCount}`);
    } else {
      console.log(`✗ ${r.url}: ${r.error || 'readyState not complete'}`);
    }
  }
  
  const allPass = results.every(r => r.success);
  process.exit(allPass ? 0 : 1);
}

main().catch(e => {
  console.error(e);
  process.exit(1);
});