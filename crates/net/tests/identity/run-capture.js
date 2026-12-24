#!/usr/bin/env node
// KYVELIX-WKA29: drive one engine (Chrome 131 or KYVELIX) against the capture
// server and let capture-server.js record the wire truth.
//
// Two navigations, each in a fresh tab: the first is a cold handshake, the
// second should be a *resumed* handshake (PSK/session-ticket shape), because
// closing the tab drops the connection but keeps the profile's session cache.
//
// Usage:
//   node run-capture.js --engine chrome|kyvelix --url https://127.0.0.1:9511/ \
//        --cdp-port 9611 --out /tmp/opencode/wka29/ours.json
'use strict';

const { spawn } = require('child_process');
const http = require('http');
const fs = require('fs');
const path = require('path');

const args = process.argv.slice(2);
const arg = (f, d) => { const i = args.indexOf(f); return i >= 0 && args[i + 1] !== undefined ? args[i + 1] : d; };

const ENGINE = arg('--engine', 'chrome');
const URL_ = arg('--url', 'https://127.0.0.1:9511/');
const CDP_PORT = parseInt(arg('--cdp-port', '9611'), 10);
const OUT = arg('--out', '/tmp/opencode/wka29/capture.json');
const H3 = arg('--h3', null) === '1';
const CAP_ARGS = (arg('--capture-args', '') || '').split(',').filter(Boolean);
const SETTLE_MS = parseInt(arg('--settle-ms', '6000'), 10);
const CHROME_BIN = process.env.KYVELIX_CHROME_BIN || '/mnt/temp/chrome-for-testing/chrome-linux64/chrome';
const ENGINE_BIN = process.env.KYVELIX_BIN || '/mnt/sharedata/kybro-ci-artifacts/58e6d8531eca637ae44f0a5669f86fb2bcfb8489/kyvelix';
const PROFILE = arg('--profile', `/tmp/opencode/wka29/profile-${ENGINE}`);

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function getJson(pathname, method = 'GET') {
  return new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port: CDP_PORT, path: pathname, method }, (res) => {
      let s = '';
      res.on('data', (d) => (s += d));
      res.on('end', () => { try { resolve(JSON.parse(s)); } catch { resolve(s); } });
    });
    req.on('error', reject);
    req.end();
  });
}

async function waitReady(deadlineMs = 30000) {
  const t0 = Date.now();
  for (;;) {
    try { const v = await getJson('/json/version'); if (v && v.webSocketDebuggerUrl) return v; } catch { /* not yet */ }
    if (Date.now() - t0 > deadlineMs) throw new Error('CDP endpoint never came up');
    await sleep(200);
  }
}

function launch() {
  let cmd;
  let argv;
  if (ENGINE === 'chrome') {
    cmd = CHROME_BIN;
    argv = [
      '--headless=new', '--no-sandbox', '--disable-gpu', '--disable-dev-shm-usage',
      '--ignore-certificate-errors', '--no-first-run', '--no-default-browser-check',
      '--disable-background-networking', '--disable-sync', '--disable-features=Translate,OptimizationHints',
      `--user-data-dir=${PROFILE}`, `--remote-debugging-port=${CDP_PORT}`,
      ...(arg('--extra', '') ? arg('--extra', '').split(';').filter(Boolean) : []),
      'about:blank',
    ];
  } else {
    cmd = ENGINE_BIN;
    argv = [
      '--remote-debugging-port', String(CDP_PORT),
      '--accept-insecure-certs',
      '--js-backend', 'quickjs',
      ...(arg('--profile-name', null) ? ['--profile', arg('--profile-name', null)] : []),
      ...(H3 ? ['--enable-quic'] : []),
    ];
  }
  const p = spawn(cmd, argv, { stdio: ['ignore', 'pipe', 'pipe'], detached: true });
  p.stdout.on('data', () => {});
  p.stderr.on('data', () => {});
  return p;
}

async function killTree(p) {
  try { process.kill(-p.pid, 'SIGKILL'); } catch { try { p.kill('SIGKILL'); } catch { /* gone */ } }
}

async function openTab(url) {
  const enc = encodeURIComponent(url);
  const r = await getJson(`/json/new?${enc}`, 'PUT');
  if (r && r.id) return r.id;
  // Fallback: some builds want the raw URL.
  const r2 = await getJson(`/json/new?${url}`, 'PUT');
  return r2 && r2.id ? r2.id : null;
}

async function closeTab(id) {
  try { await getJson(`/json/close/${id}`, 'GET'); } catch { /* ignore */ }
}

(async () => {
  fs.mkdirSync('/tmp/opencode/wka29', { recursive: true });
  const proc = launch();
  let version;
  try {
    version = await waitReady();
    const tabs = [];
    for (let round = 0; round < 2; round++) {
      const id = await openTab(URL_);
      tabs.push(id);
      await sleep(SETTLE_MS);
      if (id) await closeTab(id);
      await sleep(1200);
    }
    fs.writeFileSync(OUT.replace(/\.json$/, '') + '.engine.json', JSON.stringify({
      engine: ENGINE,
      bin: ENGINE === 'chrome' ? CHROME_BIN : ENGINE_BIN,
      version: version.Browser || version,
      url: URL_,
      rounds: 2,
      tabs,
    }, null, 1));
    console.log(`run-capture[${ENGINE}]: navigated ${URL_} twice (${version.Browser || 'n/a'})`);
  } finally {
    await killTree(proc);
  }
  process.exit(0);
})().catch((e) => { console.error('run-capture failed:', e.message); process.exit(1); });
