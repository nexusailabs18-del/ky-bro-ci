#!/usr/bin/env node
// parse-scale.js — KYVELIX-W61P1: does the shim HTML parser scale linearly?
//
// Builds synthetic HTML of increasing size INSIDE the engine (so the CDP
// payload stays tiny) and times `div.innerHTML = html` for each size, twice
// (cold + warm). Prints ms and the doubling ratio between sizes: a linear
// parser doubles, a super-linear one multiplies by >2.
//
// Usage: node tests/perf/parse-scale.js [--port 9820] [--engine BIN]
//        [--sizes 64,128,256,512] [--unit KB]
// Exit code 0 always (measurement, not a gate).
'use strict';

const http = require('http');
const { spawn } = require('child_process');
const WebSocket = require('ws');

function arg(name, dflt) {
    const i = process.argv.indexOf('--' + name);
    return i >= 0 && i + 1 < process.argv.length ? process.argv[i + 1] : dflt;
}

const PORT = parseInt(arg('port', '9820'), 10);
const CDP = PORT + 1;
const ENGINE = arg('engine', process.env.KYVELIX_ENGINE_BIN ||
    '/mnt/sharedata/cargo-target/x86_64-unknown-linux-gnu/release/kyvelix');
const SIZES = arg('sizes', '64,128,256,512').split(',').map(Number);

function now() { return Number(process.hrtime.bigint()) / 1e6; }

async function main() {
    const eng = spawn(ENGINE, ['--headless', `--remote-debugging-port=${CDP}`],
        { stdio: ['ignore', 'pipe', 'pipe'] });
    let log = '';
    eng.stdout.on('data', d => { log += d; });
    eng.stderr.on('data', d => { log += d; });

    let version = null;
    for (let i = 0; i < 100 && !version; i++) {
        try {
            version = await new Promise((res, rej) => {
                const r = http.get({ host: '127.0.0.1', port: CDP, path: '/json/version', timeout: 500 }, x => {
                    let b = ''; x.on('data', c => b += c); x.on('end', () => res(JSON.parse(b)));
                });
                r.on('error', rej); r.on('timeout', () => r.destroy(new Error('t')));
            });
        } catch { await new Promise(r => setTimeout(r, 100)); }
    }
    if (!version) { console.log('engine did not start:\n' + log); process.exit(1); }

    const ws = new WebSocket(version.webSocketDebuggerUrl, { perMessageDeflate: false });
    await new Promise((res, rej) => { ws.on('open', res); ws.on('error', rej); });
    let id = 0;
    const pend = new Map();
    ws.on('message', m => {
        const j = JSON.parse(m);
        if (j.id && pend.has(j.id)) { const { res } = pend.get(j.id); pend.delete(j.id); res(j); }
    });
    const send = (method, params, sessionId) => new Promise(res => {
        const i = ++id; pend.set(i, { res });
        ws.send(JSON.stringify({ id: i, method, params: params || {}, sessionId }));
    });

    const { result } = await send('Target.createTarget', { url: 'about:blank' });
    const targetId = result.targetId;
    const att = await send('Target.attachToTarget', { targetId, flatten: true });
    const sid = att.result.sessionId;
    await send('Page.enable', {}, sid);
    await send('Runtime.enable', {}, sid);

    // One expression per size: build the string with a single repeat, then
    // parse it twice into a detached div. The engine's own clock is used so
    // CDP round-trips/copying do not pollute the measurement.
    const rows = [];
    for (const kb of SIZES) {
        const bytes = kb * 1024;
        const expr = `(function(){
            const unit = '<div class="c" id="i"><span>hello &amp; world</span><p>text node here</p></div>';
            const n = Math.max(1, Math.floor(${bytes} / unit.length));
            const html = unit.repeat(n);
            const d = document.createElement('div');
            const t0 = performance.now();
            d.innerHTML = html;
            const t1 = performance.now();
            const nodes = d.getElementsByTagName('*').length;
            const d2 = document.createElement('div');
            const t2 = performance.now();
            d2.innerHTML = html;
            const t3 = performance.now();
            return JSON.stringify({ bytes: html.length, n, nodes, cold: t1 - t0, warm: t3 - t2 });
        })()`;
        const r = await send('Runtime.evaluate', { expression: expr, returnByValue: true }, sid);
        const v = r.result && r.result.result && r.result.result.value;
        if (!v) { console.log(`size ${kb}KB -> no result`, JSON.stringify(r).slice(0, 300)); continue; }
        rows.push(JSON.parse(v));
    }

    console.log('\n=== shim parser scaling (div.innerHTML, engine clock) ===');
    console.log('   size KB   nodes      cold ms   warm ms   ms/MB(cold)  ratio(cold)');
    let prev = null;
    for (const r of rows) {
        const ratio = prev ? (r.cold / prev.cold) : 0;
        console.log(
            `  ${String(Math.round(r.bytes / 1024)).padStart(7)}  ${String(r.nodes).padStart(7)}` +
            `  ${r.cold.toFixed(1).padStart(9)}  ${r.warm.toFixed(1).padStart(8)}` +
            `  ${(r.cold / (r.bytes / 1048576)).toFixed(0).padStart(11)}` +
            `  ${prev ? ratio.toFixed(2).padStart(11) : ''.padStart(11)}`);
        prev = r;
    }
    console.log('  (ratio ~= 2.0 per doubling = linear; > 2 = super-linear)');

    ws.close(); eng.kill('SIGKILL');
    // Let stdout drain naturally: `process.exit()` right after console.log
    // truncates piped output (measured: the whole table vanished).
    process.exitCode = 0;
}

main().catch(e => { console.error('ERR', e); process.exit(1); });
