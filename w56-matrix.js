// W56 33-site matrix probe — raw WebSocket CDP client against kyvelix on :9778.
// Pattern (controller-verified): createTarget -> attachToTarget(flatten) ->
// Page/Network/Runtime.enable -> Page.navigate -> wait -> Runtime.evaluate
//   const r = await s.send('Runtime.evaluate', {expression, returnByValue:true}, {sessionId});
//   const v = r.result && r.result.result ? r.result.result.value : 'EXC';
// Raw WS is used because the engine emits flattened events with a sessionId field,
// which playwright-core's client drops; raw WS also matches the r.result.result shape.
const fs = require('fs');
const http = require('http');

const PORT = 9778;
const PROGRESS = '/mnt/sharedata/tmp/opencode/matrix-progress.json';

function saveProgress(results) {
  const tmp = PROGRESS + '.tmp';
  fs.writeFileSync(tmp, JSON.stringify({ ts: new Date().toISOString(), count: results.length, results }, null, 1));
  fs.renameSync(tmp, PROGRESS); // atomic tmp+mv
}
const sleep = (ms) => new Promise(r => setTimeout(r, ms));
// extract RemoteObject value from either raw message ({result:{result:{value}}})
// or unwrapped CDP result ({result:{value}}); handles exceptionDetails too
function remoteValue(r) {
  if (!r) return 'EXC';
  if (r.exceptionDetails) return 'EXC: ' + JSON.stringify(r.exceptionDetails).slice(0, 240);
  const ro = (r.result && r.result.result) ? r.result.result : (r.result || r);
  return (ro && ro.value !== undefined) ? ro.value : 'EXC';
}
function withTimeout(p, ms, tag) {
  return Promise.race([p, new Promise((_, rej) => setTimeout(() => rej(new Error((tag || 'op') + ' timeout ' + ms + 'ms')), ms))]);
}
function getJson(path) {
  return new Promise((res, rej) => {
    http.get({ host: '127.0.0.1', port: PORT, path }, r => {
      let d = ''; r.on('data', c => d += c); r.on('end', () => { try { res(JSON.parse(d)); } catch (e) { rej(e); } });
    }).on('error', rej);
  });
}

class Cdp {
  constructor(wsUrl) {
    this.ws = new WebSocket(wsUrl);
    this.id = 0; this.pending = new Map(); this.listeners = new Map();
    this.closed = false;
    this.opened = new Promise((res, rej) => { this.ws.onopen = () => res(); this.ws.onerror = () => rej(new Error('ws error')); });
    this.ws.onmessage = (ev) => {
      let m; try { m = JSON.parse(ev.data); } catch (e) { return; }
      if (m.id) {
        const p = this.pending.get(m.id); this.pending.delete(m.id);
        if (p) { if (m.error) p.rej(new Error(m.error.message)); else p.res(m.result); }
      } else {
        const l = this.listeners.get(m.method);
        if (l) for (const f of l.slice()) { try { f(m.params, m.sessionId); } catch (e) {} }
        const any = this.listeners.get('*');
        if (any) for (const f of any.slice()) { try { f(m); } catch (e) {} }
      }
    };
    this.ws.onclose = () => {
      this.closed = true;
      for (const p of this.pending.values()) p.rej(new Error('ws closed'));
      this.pending.clear();
    };
  }
  on(method, fn) { if (!this.listeners.has(method)) this.listeners.set(method, []); this.listeners.get(method).push(fn); }
  send(method, params = {}, sessionId) {
    return new Promise((res, rej) => {
      const id = ++this.id;
      this.pending.set(id, { res, rej });
      const msg = { id, method, params };
      if (sessionId) msg.sessionId = sessionId;
      try { this.ws.send(JSON.stringify(msg)); } catch (e) { this.pending.delete(id); rej(e); }
    });
  }
  close() { try { this.ws.close(); } catch (e) {} }
}

async function connect() {
  const v = await getJson('/json/version');
  const cdp = new Cdp(v.webSocketDebuggerUrl);
  await withTimeout(cdp.opened, 10000, 'ws-open');
  return cdp;
}

const DATA_PAGE = 'data:text/html;charset=utf-8,' + encodeURIComponent(
  '<html><head><title>DataURL Test</title><script>document.title="DataURL-"+(40+2);</script></head>' +
  '<body><h1>hello data</h1><p>para</p>' +
  '<img src="data:image/gif;base64,R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==">' +
  '<script>window.__x=1;</script></body></html>');

const IFRAME_PAGE = 'data:text/html;charset=utf-8,' + encodeURIComponent(
  '<html><head><title>IframeHeavy</title></head><body><h1>iframes</h1>' +
  '<iframe srcdoc="<p>one</p>"></iframe>' +
  '<iframe srcdoc="<p>two</p>"></iframe>' +
  '<iframe src="data:text/html,<title>inner3</title><p>three</p>"></iframe>' +
  '<iframe src="data:text/html,<title>inner4</title><p>four</p>"></iframe>' +
  '<iframe src="about:blank"></iframe>' +
  '<iframe srcdoc="<p>six</p>"></iframe>' +
  '</body></html>');

const SITES = [
  { name: 'example.com', cat: 'HTTP/1.1 baseline', url: 'http://example.com', wait: 9000 },
  { name: 'neverssl.com', cat: 'HTTP/1.1 baseline', url: 'http://neverssl.com', wait: 9000 },
  { name: 'info.cern.ch', cat: 'HTTP/1.1 baseline', url: 'http://info.cern.ch', wait: 9000 },
  { name: 'httpforever.com', cat: 'HTTP/1.1 baseline', url: 'http://httpforever.com', wait: 9000 },
  { name: 'google.com', cat: 'Search/JS-heavy', url: 'https://www.google.com', wait: 10000 },
  { name: 'github.com', cat: 'SPA/JS-heavy', url: 'https://github.com', wait: 10000 },
  { name: 'build.nvidia.com', cat: 'Modern SPA', url: 'https://build.nvidia.com', wait: 10000 },
  { name: 'wikipedia.org', cat: 'Content-heavy', url: 'https://www.wikipedia.org', wait: 10000 },
  { name: 'stackoverflow.com', cat: 'Dev/Q&A (TLS-blocked?)', url: 'https://stackoverflow.com', wait: 10000 },
  { name: 'cloudflare.com', cat: 'WAF (TLS-blocked?)', url: 'https://www.cloudflare.com', wait: 10000 },
  { name: 'httpbin.org', cat: 'API (TLS-blocked?)', url: 'https://httpbin.org', wait: 10000 },
  { name: 'amazon.com', cat: 'E-commerce', url: 'https://www.amazon.com', wait: 10000 },
  { name: 'ebay.com', cat: 'E-commerce', url: 'https://www.ebay.com', wait: 10000 },
  { name: 'bbc.co.uk', cat: 'News', url: 'https://www.bbc.co.uk', wait: 10000 },
  { name: 'cnn.com', cat: 'News', url: 'https://www.cnn.com', wait: 10000 },
  { name: 'nytimes.com', cat: 'News/paywall', url: 'https://www.nytimes.com', wait: 10000 },
  { name: 'developer.mozilla.org', cat: 'Dev docs', url: 'https://developer.mozilla.org', wait: 10000 },
  { name: 'npmjs.com', cat: 'Dev registry', url: 'https://www.npmjs.com', wait: 10000 },
  { name: 'x.com', cat: 'Social/SPA', url: 'https://x.com', wait: 10000 },
  { name: 'reddit.com', cat: 'Social/SPA', url: 'https://www.reddit.com', wait: 10000 },
  { name: 'linkedin.com', cat: 'Social/auth', url: 'https://www.linkedin.com', wait: 10000 },
  { name: 'youtube.com', cat: 'Media-heavy', url: 'https://www.youtube.com', wait: 10000 },
  { name: 'vimeo.com', cat: 'Media-heavy', url: 'https://vimeo.com', wait: 10000 },
  { name: 'imgur.com', cat: 'Media/images', url: 'https://imgur.com', wait: 10000 },
  { name: 'pixelscan.net', cat: 'Fingerprint', url: 'https://pixelscan.net', wait: 10000 },
  { name: 'browserscan.net', cat: 'Fingerprint', url: 'https://browserscan.net', wait: 10000 },
  { name: 'creepjs replica', cat: 'Fingerprint (CreepJS)', url: 'https://abrahamjuliot.github.io/creepjs/', wait: 10000 },
  { name: 'data: URL page', cat: 'Special URL', url: DATA_PAGE, wait: 5000 },
  { name: 'blob: test', cat: 'Special URL', url: 'http://example.com', wait: 9000, blobTest: true },
  { name: 'iframe-heavy data: page', cat: 'Special URL', url: IFRAME_PAGE, wait: 6000 },
  { name: 'cloudflare-quic.com', cat: 'HTTP/3', url: 'https://cloudflare-quic.com', wait: 10000 },
  { name: 'react.dev', cat: 'React SPA', url: 'https://react.dev', wait: 10000 },
  { name: 'vuejs.org', cat: 'Vue SPA', url: 'https://vuejs.org', wait: 10000 },
];

const EXPR = 'JSON.stringify({title:document.title,dom:document.getElementsByTagName("*").length,scripts:document.scripts.length,href:location.href,ready:document.readyState,navproto:(performance.getEntriesByType("navigation")[0]||{}).protocol||"",iframes:document.querySelectorAll("iframe").length,srcdocOk:Array.from(document.querySelectorAll("iframe")).filter(f=>{try{return !!(f.contentDocument&&f.contentDocument.body&&f.contentDocument.body.innerText.length>0)}catch(e){return false}}).length})';

const BLOB_EXPR = '(async()=>{try{const b=new Blob(["<html><head><title>BlobOK</title></head><body><p>blob body</p></body></html>"],{type:"text/html"});const u=URL.createObjectURL(b);const r=await fetch(u);const t=await r.text();const ok=t.includes("BlobOK");URL.revokeObjectURL(u);let after="";try{await fetch(u);after="fetch-after-revoke-still-works"}catch(e){after="fetch-after-revoke-fails("+e.name+")"}return JSON.stringify({created:true,fetchStatus:r.status,fetchLen:t.length,containsTitle:ok,afterRevoke:after,urlPrefix:u.slice(0,7)})}catch(e){return "BLOBERR: "+(e&&e.message||e)}})()';

async function probe(cdp, site) {
  const rec = { site: site.name, cat: site.cat, url: site.url, start: new Date().toISOString() };
  let targetId = null, sessionId = null;
  const st = { ok: 0, fail: 0, fails: [], doc: null, docReqUrl: null, consoleErr: [], exc: [], logErr: [] };
  // route events: sessionId match, or no sessionId while this site is current
  const handlers = [];
  const reg = (method, fn) => { const h = (params, sid) => { if (sid === sessionId || (!sid && currentSid === sessionId)) fn(params); }; cdp.on(method, h); handlers.push([method, h]); };
  let currentSid = null; // set below via closure trick
  try {
    const t = await withTimeout(cdp.send('Target.createTarget', { url: 'about:blank' }), 15000, 'createTarget');
    targetId = t.targetId;
    const a = await withTimeout(cdp.send('Target.attachToTarget', { targetId, flatten: true }), 15000, 'attachToTarget');
    sessionId = a.sessionId;
    rec.sessionId = sessionId;
    currentSid = sessionId;

    reg('Network.loadingFinished', () => { st.ok++; });
    reg('Network.loadingFailed', (p) => { st.fail++; st.fails.push(((p && p.errorText) || 'ERR') + ' [' + ((p && p.type) || '') + ']'); });
    reg('Network.responseReceived', (p) => { if (p && p.type === 'Document') st.doc = { status: p.response.status, protocol: p.response.protocol, url: p.response.url, mime: p.response.mimeType }; });
    reg('Network.requestWillBeSent', (p) => { if (p && p.type === 'Document' && !st.docReqUrl) st.docReqUrl = p.request.url; });
    reg('Runtime.consoleAPICalled', (p) => { if (p.type === 'error') st.consoleErr.push('console.error: ' + p.args.map(x => (x.value !== undefined ? JSON.stringify(x.value) : (x.description || x.type))).join(' ').slice(0, 220)); });
    reg('Runtime.exceptionThrown', (p) => { const d = p.exceptionDetails || {}; st.exc.push(((d.exception && (d.exception.description || d.exception.value)) || d.text || '').toString().slice(0, 220)); });
    reg('Log.entryAdded', (p) => { const e = p.entry || {}; if (e.level === 'error') st.logErr.push(((e.source || '') + ' ' + (e.text || '') + ' ' + (e.url || '')).slice(0, 220)); });

    await withTimeout(cdp.send('Page.enable', {}, sessionId), 15000, 'Page.enable');
    await withTimeout(cdp.send('Network.enable', {}, sessionId), 15000, 'Network.enable');
    await withTimeout(cdp.send('Runtime.enable', {}, sessionId), 15000, 'Runtime.enable');
    await withTimeout(cdp.send('Log.enable', {}, sessionId), 15000, 'Log.enable');

    let nav = null, navErr = null;
    try { nav = await withTimeout(cdp.send('Page.navigate', { url: site.url }, sessionId), 12000, 'navigate'); }
    catch (e) { navErr = e.message; }
    rec.nav = nav || undefined;
    if (nav && nav.errorText) rec.navErrorText = nav.errorText;
    if (navErr) rec.navErr = navErr;

    await sleep(site.wait);

    let evalVal = 'EXC';
    try {
      const r = await withTimeout(cdp.send('Runtime.evaluate', { expression: EXPR, returnByValue: true }, sessionId), 10000, 'evaluate');
      evalVal = remoteValue(r);
    } catch (e) { evalVal = 'EVALERR: ' + e.message; }
    // flush queued async events with a no-op command, then let them arrive
    try { await withTimeout(cdp.send('Runtime.evaluate', { expression: '1', returnByValue: true }, sessionId), 8000, 'flush'); } catch (e) {}
    await sleep(700);
    let parsed = null;
    try { parsed = JSON.parse(evalVal); } catch (e) { parsed = null; }
    rec.evalRaw = typeof evalVal === 'string' ? evalVal.slice(0, 400) : String(evalVal).slice(0, 400);
    rec.page = parsed;

    if (site.blobTest) {
      try {
        const r = await withTimeout(cdp.send('Runtime.evaluate', { expression: BLOB_EXPR, returnByValue: true, awaitPromise: true }, sessionId), 12000, 'blobEval');
        rec.blob = remoteValue(r);
      } catch (e) { rec.blob = 'BLOBEVALERR: ' + e.message; }
      try {
        const mk = await cdp.send('Runtime.evaluate', { expression: 'URL.createObjectURL(new Blob(["<html><head><title>BlobNav</title></head><body><p id=x>blobnav</p><script>document.title+=\\"-ran\\"</script></body></html>"],{type:"text/html"}))', returnByValue: true }, sessionId);
        const u = remoteValue(mk);
        if (u && typeof u === 'string' && u.startsWith('blob:')) {
          await withTimeout(cdp.send('Page.navigate', { url: u }, sessionId), 8000, 'blobNav').catch(() => {});
          await sleep(4000);
          const r2 = await withTimeout(cdp.send('Runtime.evaluate', { expression: EXPR, returnByValue: true }, sessionId), 8000, 'blobNavEval');
          rec.blobNav = remoteValue(r2);
        } else rec.blobNav = 'no-blob-url: ' + String(u).slice(0, 60);
      } catch (e) { rec.blobNav = 'BLOBNVERR: ' + e.message; }
    }

    rec.net = { doc: st.doc, docReqUrl: st.docReqUrl, subOk: st.ok, subFail: st.fail, fails: st.fails.slice(0, 15), consoleErr: st.consoleErr.slice(0, 10), exceptions: st.exc.slice(0, 10), logErr: st.logErr.slice(0, 10) };
  } catch (e) {
    rec.error = (e && e.message) || String(e);
  } finally {
    currentSid = null;
    for (const [m, h] of handlers) { const l = cdp.listeners.get(m); if (l) { const i = l.indexOf(h); if (i >= 0) l.splice(i, 1); } }
    try { if (targetId) await withTimeout(cdp.send('Target.closeTarget', { targetId }), 8000, 'closeTarget'); } catch (e) {}
  }
  rec.end = new Date().toISOString();
  return rec;
}

(async () => {
  const t0 = Date.now();
  let cdp = await connect();
  console.log('connected to ws on :' + PORT);
  let results = [];
  try {
    const prev = JSON.parse(fs.readFileSync(PROGRESS, 'utf8'));
    if (prev && Array.isArray(prev.results)) {
      results = prev.results.filter(r => r && r.site && !r.error && r.page);
      if (results.length) console.log('resuming with', results.length, 'valid existing results');
    }
  } catch (e) {}
  for (const site of SITES) {
    if (results.some(r => r.site === site.name)) { console.log(`[skip] ${site.name}`); continue; }
    if (cdp.closed) {
      for (let att = 0; att < 5 && cdp.closed; att++) {
        console.log('ws closed, reconnecting (attempt ' + (att + 1) + ') ...');
        await sleep(3000);
        try { cdp = await connect(); } catch (e) { console.log('reconnect failed:', e.message); }
      }
      if (cdp.closed) { console.log('cannot reconnect, aborting'); break; }
    }
    const t = Date.now();
    let rec;
    try { rec = await withTimeout(probe(cdp, site), 90000, 'site:' + site.name); }
    catch (e) { rec = { site: site.name, cat: site.cat, url: site.url, error: 'SITE-TIMEOUT: ' + e.message, start: new Date().toISOString(), end: new Date().toISOString() }; }
    rec.ms = Date.now() - t;
    results.push(rec);
    saveProgress(results); // after EACH site, atomic tmp+mv
    const done = results.filter(r => !r.error).length;
    const pg = rec.page;
    console.log(`[${done}/${SITES.length}] ${site.name} (${rec.ms}ms) ${rec.error ? 'ERR:' + rec.error : (pg ? `dom=${pg.dom} scripts=${pg.scripts} sub=${rec.net ? rec.net.subOk + 'ok/' + rec.net.subFail + 'fail' : '?'} status=${rec.net && rec.net.doc ? rec.net.doc.status + ' ' + rec.net.doc.protocol : (rec.navErrorText || 'none')}` : 'no-page eval=' + String(rec.evalRaw).slice(0, 60))}`);
  }
  saveProgress(results);
  console.log('DONE in', ((Date.now() - t0) / 1000).toFixed(1) + 's, results:', results.length);
  try { cdp.close(); } catch (e) {}
  process.exit(0);
})().catch(e => { console.error('FATAL', e && e.stack || e); process.exit(1); });
