#!/usr/bin/env node
// latency-bench.js — fixed per-page overhead bench (KYVELIX-W60P1).
//
// Serves a tiny 79-byte HTML page over localhost HTTP, starts the engine, and
// measures over raw CDP (WebSocket) each step of a cold page load:
//   createTarget, attachToTarget, Page.enable, Runtime.enable,
//   Page.navigate (response), navigate -> domContentEventFired (DCL),
//   navigate -> loadEventFired.
// Reports p50/p99 over N rounds plus per-round deltas.
//
// Usage: node tests/perf/latency-bench.js [--rounds 20] [--port 9780]
//        [--engine BIN] [--label name]
// Output: prints a table; writes JSON to /mnt/sharedata/tmp/opencode/latency-bench.json

'use strict';

const http = require('http');
const { spawn } = require('child_process');
const fs = require('fs');
const path = require('path');
const WebSocket = require('ws');

function arg(name, dflt) {
    const i = process.argv.indexOf('--' + name);
    return i >= 0 && i + 1 < process.argv.length ? process.argv[i + 1] : dflt;
}

const ROUNDS = parseInt(arg('rounds', '20'), 10);
const PORT = parseInt(arg('port', '9780'), 10);
const LABEL = arg('label', 'current');
const ENGINE = arg('engine', process.env.KYVELIX_ENGINE_BIN ||
    '/mnt/sharedata/cargo-target/x86_64-unknown-linux-gnu/release/kyvelix');

const PAGE = '<!doctype html><html><head><title>T</title></head><body><p>hi</p></body></html>';

function now() { return Number(process.hrtime.bigint()) / 1e6; }
function pct(a, p) { const s = [...a].sort((x, y) => x - y); return s[Math.min(s.length - 1, Math.floor(s.length * p))]; }
function fmt(a) { return a.length ? `${pct(a, 0.5).toFixed(2)}/${pct(a, 0.99).toFixed(2)}` : '-'; }

async function main() {
    const server = http.createServer((req, res) => {
        res.writeHead(200, { 'content-type': 'text/html', 'content-length': Buffer.byteLength(PAGE) });
        res.end(PAGE);
    });
    await new Promise(r => server.listen(PORT, '127.0.0.1', r));
    const pageUrl = `http://127.0.0.1:${PORT}/`;

    const eng = spawn(ENGINE, ['--headless', `--remote-debugging-port=${PORT + 1}`], {
        stdio: ['ignore', 'pipe', 'pipe'],
        env: { ...process.env, KYVELIX_PRELUDE_TIMING: '1', KYVELIX_PERF_TIMING: '1' },
    });
    let englog = '';
    eng.stdout.on('data', d => { englog += d; });
    eng.stderr.on('data', d => { englog += d; });
    const cdpPort = PORT + 1;
    // wait for the CDP endpoint
    let version = null;
    for (let i = 0; i < 100; i++) {
        try {
            version = await new Promise((res, rej) => {
                const r = http.get({ host: '127.0.0.1', port: cdpPort, path: '/json/version', timeout: 500 }, x => {
                    let b = ''; x.on('data', c => b += c); x.on('end', () => res(JSON.parse(b)));
                });
                r.on('error', rej); r.on('timeout', () => r.destroy(new Error('t')));
            });
            break;
        } catch { await new Promise(r => setTimeout(r, 100)); }
    }
    if (!version) { console.log('engine did not start:\n' + englog); process.exit(1); }

    const ws = new WebSocket(version.webSocketDebuggerUrl, { perMessageDeflate: false });
    await new Promise((res, rej) => { ws.on('open', res); ws.on('error', rej); });
    let id = 0;
    const pend = new Map();
    const events = [];
    ws.on('message', m => {
        const j = JSON.parse(m);
        if (j.id && pend.has(j.id)) { const { res } = pend.get(j.id); pend.delete(j.id); res(j); }
        else if (j.method) events.push({ m: j.method, t: now(), p: j.params });
    });
    const send = (method, params, sessionId) => new Promise(res => {
        const i = ++id; pend.set(i, { res });
        ws.send(JSON.stringify({ id: i, method, params: params || {}, sessionId }));
    });

    const S = { create: [], attach: [], pen: [], ren: [], nav: [], dcl: [], load: [] };
    const rss0 = eng.pid ? (() => { try { return fs.readFileSync(`/proc/${eng.pid}/status`, 'utf8').match(/VmRSS:\s+(\d+)/)[1] / 1024; } catch { return 0; } })() : 0;

    for (let i = 0; i < ROUNDS; i++) {
        events.length = 0;
        const t0 = now();
        const r = await send('Target.createTarget', { url: 'about:blank' });
        S.create.push(now() - t0);
        const t1 = now();
        const a = await send('Target.attachToTarget', { targetId: r.result.targetId, flatten: true });
        S.attach.push(now() - t1);
        const sid = a.result.sessionId;
        const t2 = now();
        await send('Page.enable', {}, sid); S.pen.push(now() - t2);
        const t3 = now();
        await send('Runtime.enable', {}, sid); S.ren.push(now() - t3);
        const t4 = now();
        await send('Page.navigate', { url: pageUrl }, sid); S.nav.push(now() - t4);
        // wait for DCL + load of THIS navigate (events are global; take the next ones)
        const deadline = now() + 5000;
        let dclT = null, loadT = null;
        while (now() < deadline && (dclT === null || loadT === null)) {
            const d = events.find(e => e.m === 'Page.domContentEventFired');
            const l = events.find(e => e.m === 'Page.loadEventFired');
            if (d && dclT === null) dclT = d.t;
            if (l && loadT === null) loadT = l.t;
            if (dclT !== null && loadT !== null) break;
            await new Promise(r2 => setTimeout(r2, 2));
        }
        S.dcl.push(dclT ? dclT - t4 : 5000);
        S.load.push(loadT ? loadT - t4 : 5000);
        await send('Target.closeTarget', { targetId: r.result.targetId });
    }

    const rss1 = (() => { try { return fs.readFileSync(`/proc/${eng.pid}/status`, 'utf8').match(/VmRSS:\s+(\d+)/)[1] / 1024; } catch { return 0; } })();

    const out = {
        label: LABEL, rounds: ROUNDS, engine: ENGINE, engineVersion: version['Browser'],
        rssIdleMB: +rss0.toFixed(1), rssEndMB: +rss1.toFixed(1),
        p50_p99_ms: Object.fromEntries(Object.entries(S).map(([k, v]) => [k, { p50: +pct(v, 0.5).toFixed(2), p99: +pct(v, 0.99).toFixed(2) }])),
    };
    console.log(`\n=== latency bench [${LABEL}] rounds=${ROUNDS} ===`);
    for (const k of ['create', 'attach', 'pen', 'ren', 'nav', 'dcl', 'load']) console.log(`  ${k.padEnd(7)} p50/p99 = ${fmt(S[k])} ms`);
    console.log(`  RSS idle ${out.rssIdleMB} MB -> end ${out.rssEndMB} MB`);
    const phase = englog.split('\n').filter(l => l.includes('[phase4]') || l.includes('[perf]')).slice(0, 6);
    if (phase.length) console.log('  engine:\n    ' + phase.join('\n    '));
    fs.writeFileSync('/mnt/sharedata/tmp/opencode/latency-bench.json', JSON.stringify(out, null, 2) + '\n');
    ws.close(); eng.kill('SIGKILL'); server.close();
    process.exit(0);
}

main().catch(e => { console.error('ERR', e); process.exit(1); });
