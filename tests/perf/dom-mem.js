#!/usr/bin/env node
// dom-mem.js — KYVELIX-W59P3: DOM-parse memory + latency bench.
//
// Serves a github-sized HTML fixture from a local HTTP server, loads it via
// CDP (raw WebSocket, no driver), and samples /proc/<engine-pid>/status VmRSS
// at three points:
//   idle      — after Target.createTarget (engine + one blank tab)
//   plateau   — when document.readyState first leaves 'loading'
//               (DOM parse done = the "DOM-parse plateau")
//   settled   — readyState 'complete' + 1 s (subresources done)
// It also reports navigate→plateau and navigate→complete latency, the parsed
// node count, and creates a SECOND target to show the process-wide prelude
// bytecode cache serving it (run with KYVELIX_PRELUDE_TIMING=1 and read the
// engine's stderr for the [phase4] lines).
//
// Usage:
//   node tests/perf/dom-mem.js [--engine BIN] [--html PATH] [--port N]
//                              [--label STR] [--rounds N]
// Env: KYVELIX_ENGINE_BIN (default: release binary next to CARGO_TARGET_DIR
//      or ./target), KYVELIX_PRELUDE_TIMING=1 to also dump [phase4] lines.
//
// Exit code 0 always (it is a measurement, not a gate); the numbers are the
// deliverable. Target: plateau - idle < 15 MB for ~525 KB HTML.

'use strict';

const http = require('http');
const fs = require('fs');
const path = require('path');
const { spawn } = require('child_process');

function arg(name, dflt) {
    const i = process.argv.indexOf('--' + name);
    if (i >= 0 && i + 1 < process.argv.length) return process.argv[i + 1];
    return dflt;
}

const ENGINE = arg('engine', process.env.KYVELIX_ENGINE_BIN || process.env.WPT_ENGINE_BIN ||
    path.join(__dirname, '..', '..', 'target', 'x86_64-unknown-linux-gnu', 'release', 'kyvelix'));
const HTML_PATH = arg('html', '/mnt/sharedata/test-data/web/rust_github.html');
const CDP_PORT = parseInt(arg('port', process.env.KYVELIX_WPT_CDP_PORT || '9790'), 10);
const LABEL = arg('label', path.basename(HTML_PATH));
const ROUNDS = parseInt(arg('rounds', '1'), 10);

function rssKb(pid) {
    try {
        const st = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
        const m = /^VmRSS:\s+(\d+) kB$/m.exec(st);
        return m ? parseInt(m[1], 10) : -1;
    } catch (_) { return -1; }
}

// ---- minimal CDP client ----------------------------------------------------
class Cdp {
    constructor(ws) {
        this.ws = ws;
        this.nextId = 1;
        this.pending = new Map();
        this.events = [];
        ws.addEventListener('message', (ev) => {
            const msg = JSON.parse(ev.data);
            if (msg.id !== undefined && this.pending.has(msg.id)) {
                const { resolve, reject } = this.pending.get(msg.id);
                this.pending.delete(msg.id);
                if (msg.error) reject(new Error(JSON.stringify(msg.error)));
                else resolve(msg.result);
            } else if (msg.method) {
                this.events.push(msg);
            }
        });
    }
    send(method, params, sessionId) {
        const id = this.nextId++;
        const msg = { id, method, params: params || {} };
        if (sessionId) msg.sessionId = sessionId;
        this.ws.send(JSON.stringify(msg));
        return new Promise((resolve, reject) => this.pending.set(id, { resolve, reject }));
    }
    static async connect(url) {
        const ws = new WebSocket(url);
        await new Promise((res, rej) => {
            ws.addEventListener('open', res, { once: true });
            ws.addEventListener('error', rej, { once: true });
        });
        return new Cdp(ws);
    }
}

async function waitFor(fn, timeoutMs, pollMs, label) {
    const t0 = Date.now();
    for (;;) {
        const v = await fn();
        if (v) return v;
        if (Date.now() - t0 > timeoutMs) throw new Error('timeout waiting for ' + label);
        await new Promise((r) => setTimeout(r, pollMs));
    }
}

async function evalIn(cdp, sessionId, expr) {
    const r = await cdp.send('Runtime.evaluate', {
        expression: expr, returnByValue: true, awaitPromise: false,
    }, sessionId);
    if (r.exceptionDetails) return { __exc: String(r.exceptionDetails.exception && r.exceptionDetails.exception.description || r.exceptionDetails.text) };
    return r.result && r.result.value;
}

async function main() {
    const html = fs.readFileSync(HTML_PATH);
    const server = http.createServer((req, res) => {
        if (req.url.startsWith('/page.html')) {
            res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8', 'Content-Length': html.length });
            res.end(html);
        } else {
            res.writeHead(404, { 'Content-Type': 'text/plain' });
            res.end('nope');
        }
    });
    await new Promise((r) => server.listen(0, '127.0.0.1', r));
    const srvPort = server.address().port;
    const pageUrl = `http://127.0.0.1:${srvPort}/page.html`;

    const errFile = `/mnt/sharedata/tmp/opencode/dom-mem-engine.err`;
    const errFd = fs.openSync(errFile, 'w');
    const engine = spawn(ENGINE, ['--remote-debugging-port=' + CDP_PORT, '--log-level=warn'], {
        stdio: ['ignore', 'ignore', errFd],
        env: { ...process.env, KYVELIX_PRELUDE_TIMING: process.env.KYVELIX_PRELUDE_TIMING || '1' },
    });
    const pid = engine.pid;
    const cleanup = () => { try { process.kill(pid, 'SIGKILL'); } catch (_) {} try { fs.closeSync(errFd); } catch (_) {} };
    process.on('exit', cleanup);

    try {
        // wait for the CDP endpoint
        const version = await waitFor(async () => {
            try {
                const r = await fetch(`http://127.0.0.1:${CDP_PORT}/json/version`);
                return await r.json();
            } catch (_) { return null; }
        }, 20000, 100, 'engine /json/version');
        const cdp = await Cdp.connect(version.webSocketDebuggerUrl);

        const report = { label: LABEL, htmlBytes: html.length, engine: ENGINE, pid, rounds: [] };

        for (let round = 0; round < ROUNDS; round++) {
            const tCreate0 = Date.now();
            const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
            const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
            await cdp.send('Page.enable', {}, sessionId);
            await cdp.send('Runtime.enable', {}, sessionId);
            // let the initial about:blank world settle
            await new Promise((r) => setTimeout(r, 150));
            const rssIdle = rssKb(pid);
            const createMs = Date.now() - tCreate0;

            const tNav0 = Date.now();
            await cdp.send('Page.navigate', { url: pageUrl }, sessionId);
            // poll readyState; sample at the parse plateau (first non-loading)
            let rssPlateau = -1, plateauMs = -1, rssComplete = -1, completeMs = -1;
            const tPoll0 = Date.now();
            for (;;) {
                const rs = await evalIn(cdp, sessionId, 'document.readyState');
                if (rs && rs !== 'loading' && rssPlateau < 0) {
                    rssPlateau = rssKb(pid);
                    plateauMs = Date.now() - tNav0;
                }
                if (rs === 'complete') {
                    rssComplete = rssKb(pid);
                    completeMs = Date.now() - tNav0;
                    break;
                }
                if (Date.now() - tPoll0 > 60000) throw new Error('readyState never completed');
                await new Promise((r) => setTimeout(r, 50));
            }
            await new Promise((r) => setTimeout(r, 1000));
            const rssSettled = rssKb(pid);

            const probe = await evalIn(cdp, sessionId,
                'JSON.stringify({title: document.title, href: location.href, rs: document.readyState, nodes: document.getElementsByTagName("*").length, bodyKids: document.body ? document.body.childNodes.length : -1})');
            let info = {};
            try { info = JSON.parse(probe); } catch (_) { info = { raw: String(probe).slice(0, 200) }; }

            report.rounds.push({
                round,
                createMs,
                rssIdleKb: rssIdle,
                rssPlateauKb: rssPlateau,
                rssCompleteKb: rssComplete,
                rssSettledKb: rssSettled,
                plateauDeltaKb: rssPlateau - rssIdle,
                settledDeltaKb: rssSettled - rssIdle,
                plateauMs,
                completeMs,
                info,
            });
            console.log(`[dom-mem] round ${round}: html=${html.length}B idle=${rssIdle}kB plateau=${rssPlateau}kB (+${rssPlateau - rssIdle}kB) complete=${rssComplete}kB settled=${rssSettled}kB (+${rssSettled - rssIdle}kB) nav->plateau=${plateauMs}ms nav->complete=${completeMs}ms create=${createMs}ms nodes=${info.nodes} title=${JSON.stringify(info.title)} href=${info.href} rs=${info.rs}`);
            await cdp.send('Target.closeTarget', { targetId });
        }

        console.log('[dom-mem] REPORT ' + JSON.stringify(report));
        fs.writeFileSync(`/mnt/sharedata/tmp/opencode/dom-mem-${LABEL}-${Date.now()}.json`, JSON.stringify(report, null, 2));
    } finally {
        cleanup();
        server.close();
        // keep the engine stderr: it carries the [phase4] prelude-cache lines
    }
}

main().catch((e) => { console.error('[dom-mem] FAIL', e); process.exit(1); });
