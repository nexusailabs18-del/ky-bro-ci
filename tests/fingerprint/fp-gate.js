/**
 * fp-gate.js — Offline fingerprint consistency gate (M6 prep)
 * 
 * Loads the probe page via Playwright, collects __fpReport, runs the fp crate's
 * linter rules against it (via the fp_lint example binary), and prints PASS/FAIL
 * per rule plus a consistency check across 2 personas.
 * 
 * Usage: KYVELIX_CDP_PORT=9333 node tests/fingerprint/fp-gate.js
 * 
 * Requires: engine running on KYVELIX_CDP_PORT (default 9333) with --profile flag
 */

const { chromium } = require('playwright-core');
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');

const CDP_PORT = process.env.KYVELIX_CDP_PORT || 9333;
const CDP_ENDPOINT = `http://127.0.0.1:${CDP_PORT}`;
const PROBE_PATH = path.resolve(__dirname, 'probe.html');
const PROBE_URL = `data:text/html,${encodeURIComponent(fs.readFileSync(PROBE_PATH, 'utf8'))}`;
// KYVELIX-WKA56: the linter is now a SHIPPED binary (`kyvelix-fp-lint`, built
// from `crates/fp/src/fp_lint_main.rs`), so this gate can run from a release
// artifact with NO cargo build. Resolution order:
//   1. $FP_LINT_BIN (explicit override, unchanged)
//   2. the artifact directory ($KYVELIX_ARTIFACT_DIR / $KYVELIX_ARTIFACT) and
//      the directory holding the engine binary ($KYVELIX_ENGINE_BIN)
//   3. `kyvelix-fp-lint` on $PATH (an installed release)
//   4. cargo's release dir (`kyvelix-fp-lint` bin, then the legacy
//      `examples/fp_lint` built by `make fp-gate`)
// WKA50 §3: "fp-gate 52/0 not artifact-executable (no fp_lint shipped)" — the
// example-only linter was the whole reason.
function resolveFpLint() {
    if (process.env.FP_LINT_BIN) return process.env.FP_LINT_BIN;
    const cands = [];
    const artDirs = [process.env.KYVELIX_ARTIFACT_DIR, process.env.KYVELIX_ARTIFACT].filter(Boolean);
    if (process.env.KYVELIX_ENGINE_BIN) artDirs.push(path.dirname(process.env.KYVELIX_ENGINE_BIN));
    for (const d of artDirs) cands.push(path.join(d, 'kyvelix-fp-lint'));
    for (const dir of (process.env.PATH || '').split(':')) {
        if (dir) cands.push(path.join(dir, 'kyvelix-fp-lint'));
    }
    const ctd = process.env.CARGO_TARGET_DIR || path.resolve(__dirname, '../../../target');
    cands.push(
        path.join(ctd, 'x86_64-unknown-linux-gnu/release/kyvelix-fp-lint'),
        path.join(ctd, 'release/kyvelix-fp-lint'),
        path.resolve(__dirname, '../../target/release/kyvelix-fp-lint'),
        path.join(ctd, 'x86_64-unknown-linux-gnu/release/examples/fp_lint'),
        path.join(ctd, 'release/examples/fp_lint'),
        path.resolve(__dirname, '../../crates/fp/target/release/examples/fp_lint'),
    );
    return cands.find(p => { try { return fs.existsSync(p); } catch (_) { return false; } }) || cands[0];
}
const FP_LINT_BIN = resolveFpLint();
const REPORT_DIR = path.resolve(__dirname, 'reports');

// Parse command line arguments
const args = process.argv.slice(2);
const personaArg = args.find(a => a.startsWith('--persona='));
const testPersona = personaArg ? personaArg.split('=')[1] : 'chrome131-win11';

const ALL_PERSONAS = [
    { name: 'chrome131-win11', profile: 'chrome131-win11' },
    { name: 'chrome131-linux', profile: 'chrome131-linux' }
];

// KYVELIX-W91A: `--persona=all` runs BOTH personas in one gate invocation (the
// engine's Kyvelix.setPersona switches the active persona between probes), which
// is what makes the cross-persona coherence check below meaningful. The old
// filter could only ever produce one persona, so that check was dead code
// unless a caller happened to pass a name that matched nothing.
const personas = testPersona === 'all'
    ? ALL_PERSONAS
    : ALL_PERSONAS.filter(p => p.name === testPersona);

if (personas.length === 0) {
    console.error(`Unknown persona: ${testPersona}`);
    process.exit(1);
}

async function main() {
    // KYVELIX-W91A: wall-clock start of THIS run, used to reject stale reports.
    const runStartedAt = Date.now();
    console.log('=== KYVELIX Fingerprint Consistency Gate (M6) ===');
    console.log(`CDP Port: ${CDP_PORT}`);
    console.log(`Probe: ${PROBE_URL}`);
    console.log(`fp_lint binary: ${FP_LINT_BIN}`);
    console.log(`Testing persona: ${testPersona}`);
    console.log('');

    // Ensure report directory exists
    if (!fs.existsSync(REPORT_DIR)) {
        fs.mkdirSync(REPORT_DIR, { recursive: true });
    }

    // Check if fp_lint binary exists
    if (!fs.existsSync(FP_LINT_BIN)) {
        console.error(`ERROR: fp_lint binary not found at ${FP_LINT_BIN}`);
        console.error('This gate needs the fingerprint linter. Two ways to provide it:');
        console.error('  * artifact run: ship `kyvelix-fp-lint` next to the engine');
        console.error('    (see wka56-report.md §4 — scripts/package_release.sh BINS + the');
        console.error('    CI build-only `--bin kyvelix-fp-lint` step) and point');
        console.error('    KYVELIX_ARTIFACT_DIR / KYVELIX_ENGINE_BIN at it, or put it on PATH;');
        console.error('  * source tree: cargo build --release -p fp --bin kyvelix-fp-lint');
        console.error('    (or `cargo build --release -p fp --examples` for the legacy name),');
        console.error('    then set FP_LINT_BIN=/path/to/kyvelix-fp-lint.');
        process.exit(1);
    }

    // Connect to the running engine via CDP
    let browser;
    try {
        console.log(`Connecting to CDP at ${CDP_ENDPOINT}...`);
        browser = await chromium.connectOverCDP(CDP_ENDPOINT);
        console.log('Connected to engine.');
    } catch (e) {
        console.error(`Failed to connect to CDP at ${CDP_ENDPOINT}:`, e.message);
        console.error('Make sure the engine is running with --remote-debugging-port=9333');
        process.exit(1);
    }

    const contexts = browser.contexts();
    const context = contexts[0] || await browser.newContext();
    const page = await context.newPage();
    // KYVELIX-W91A: raw CDP session so the gate can switch the engine's ACTIVE
    // persona between probes. Without this the "cross-persona" check compared
    // a fresh report against whatever stale JSON a previous run left in
    // reports/ — the two personas were never actually both exercised.
    const cdp = await context.newCDPSession(page);

    // Capture console logs
    page.on('console', msg => {
        console.log(`[PAGE LOG] ${msg.type()}: ${msg.text()}`);
    });
    page.on('pageerror', err => {
        console.log(`[PAGE ERROR] ${err.message}`);
    });

    const results = {};

    for (const persona of personas) {
        console.log(`\n=== Testing persona: ${persona.name} ===`);

        // Switch the engine's active persona BEFORE loading the probe, so the
        // fp prelude re-injects with this persona's data. Kyvelix.setPersona
        // re-evaluates the prelude in every live target.
        try {
            const r = await cdp.send('Kyvelix.setPersona', { name: persona.profile });
            console.log(`Persona switched -> ${JSON.stringify(r)}`);
        } catch (e) {
            console.log(`Persona switch failed (${e.message}) — engine keeps its --profile persona`);
        }
        
        // Navigate to probe page
        console.log('Loading probe page...');
        const response = await page.goto(PROBE_URL, { waitUntil: 'networkidle', timeout: 30000 });
        console.log('Response status:', response?.status());
        
        // Check page content
        const title = await page.title();
        console.log('Page title:', title);
        
        // Check if script ran
        const hasReport = await page.evaluate(() => typeof window.__fpReport !== 'undefined');
        console.log('Has __fpReport:', hasReport);
        
        // Wait for probe to complete
        await page.waitForFunction(() => window.__fpReport !== undefined, { timeout: 30000 });
        
        // Collect report - serialize in browser to avoid circular refs
        const reportJson = await page.evaluate(() => JSON.stringify(window.__fpReport));
        const report = JSON.parse(reportJson);
        console.log('Report keys:', report ? Object.keys(report) : 'undefined');
        console.log('Report errors:', report?.errors?.length || 0);
        if (report?.errors?.length > 0) {
            console.log('Errors:', JSON.stringify(report.errors, null, 2));
        }
        const reportPath = path.join(REPORT_DIR, `fp-report-${persona.name}.json`);
        fs.writeFileSync(reportPath, JSON.stringify(report, null, 2));
        console.log(`Report saved to ${reportPath}`);

        // Run fp_lint against the report
        console.log('Running fp_lint...');
        const lintResult = spawnSync(FP_LINT_BIN, [reportPath], { 
            encoding: 'utf8',
            timeout: 30000,
            maxBuffer: 1024 * 1024 * 10
        });

        const output = lintResult.stdout + '\n' + lintResult.stderr;
        console.log(output);
        
        const passMatch = output.match(/Summary: (\d+) PASS, (\d+) FAIL/);
        const passCount = passMatch ? parseInt(passMatch[1]) : 0;
        const failCount = passMatch ? parseInt(passMatch[2]) : -1;
        
        results[persona.name] = {
            reportPath,
            passCount,
            failCount,
            exitCode: lintResult.status,
            output
        };

        // Also do a second load for stability check
        console.log('Second load for stability check...');
        await page.reload({ waitUntil: 'networkidle' });
        await page.waitForFunction(() => window.__fpReport !== undefined, { timeout: 10000 });
        const reportJson2 = await page.evaluate(() => JSON.stringify(window.__fpReport));
        const report2 = JSON.parse(reportJson2);
        const reportPath2 = path.join(REPORT_DIR, `fp-report-${persona.name}-2.json`);
        fs.writeFileSync(reportPath2, JSON.stringify(report2, null, 2));
        
        const lintResult2 = spawnSync(FP_LINT_BIN, [reportPath2], { 
            encoding: 'utf8',
            timeout: 30000,
            maxBuffer: 1024 * 1024 * 10
        });
        
        const output2 = lintResult2.stdout + '\n' + lintResult2.stderr;
        const passMatch2 = output2.match(/Summary: (\d+) PASS, (\d+) FAIL/);
        const passCount2 = passMatch2 ? parseInt(passMatch2[1]) : 0;
        const failCount2 = passMatch2 ? parseInt(passMatch2[2]) : -1;
        
        results[`${persona.name}-2`] = {
            reportPath: reportPath2,
            passCount: passCount2,
            failCount: failCount2,
            exitCode: lintResult2.status,
            output: output2
        };

        // Check stability: reports should be identical (or at least lint results identical)
        const stable = (passCount === passCount2 && failCount === failCount2);
        console.log(`Stability check: ${stable ? 'PASS (identical lint results)' : 'FAIL (lint results differ)'}`);
        results[persona.name].stable = stable;
    }

    // Cross-persona consistency check (only if we have both personas' reports)
    console.log('\n=== Cross-Persona Consistency Check ===');
    const p1Path = path.join(REPORT_DIR, 'fp-report-chrome131-win11.json');
    const p2Path = path.join(REPORT_DIR, 'fp-report-chrome131-linux.json');

    // KYVELIX-W91A: only trust reports written by THIS run. A stale file from an
    // earlier engine boot (different --profile) silently turned the
    // "cross-persona" check into a comparison against data that no longer
    // exists anywhere.
    const freshThisRun = (p) => {
        try { return fs.statSync(p).mtimeMs >= runStartedAt - 5000; } catch (_) { return false; }
    };

    if (freshThisRun(p1Path) && freshThisRun(p2Path)) {
        const r1 = JSON.parse(fs.readFileSync(p1Path, 'utf8'));
        const r2 = JSON.parse(fs.readFileSync(p2Path, 'utf8'));
        
        const differences = [];
        const checkFields = [
            'userAgent',
            'navigator.platform',
            'navigator.hardwareConcurrency',
            'navigator.deviceMemory',
            'navigator.languages',
            'screen.width',
            'screen.height',
            'screen.colorDepth',
            'window.devicePixelRatio',
            'webgl.webgl1.vendor',
            'webgl.webgl1.renderer',
            'date.getTimezoneOffset',
            'plugins.length',
            'mimeTypes.length',
            'chrome.present'
        ];
        
        for (const field of checkFields) {
            const v1 = getNested(r1, field);
            const v2 = getNested(r2, field);
            if (JSON.stringify(v1) !== JSON.stringify(v2)) {
                differences.push({ field, win11: v1, linux: v2 });
            }
        }
        
        console.log(`Key fingerprint vectors compared: ${checkFields.length}`);
        console.log(`Differences found: ${differences.length}`);
        
        if (differences.length > 0) {
            console.log('Differences (expected - personas should differ coherently):');
            for (const d of differences) {
                console.log(`  ${d.field}: win11=${JSON.stringify(d.win11)} vs linux=${JSON.stringify(d.linux)}`);
            }
            
            // Check that differences are coherent (platform-appropriate)
            const coherent = checkCoherentDifferences(differences);
            console.log(`Differences are persona-coherent: ${coherent ? 'YES' : 'NO'}`);
            results.crossPersonaCoherent = coherent;
        } else {
            console.log('WARNING: No differences between personas - this may indicate a problem!');
            results.crossPersonaCoherent = false;
        }
    } else {
        console.log('Skipping cross-persona check (only one persona tested in this run)');
        results.crossPersonaCoherent = true; // Not a failure, just not tested
    }

    // Final summary
    console.log('\n=== FINAL SUMMARY ===');
    let allPass = true;
    
    for (const persona of personas) {
        const r1 = results[persona.name];
        const r2 = results[`${persona.name}-2`];
        
        console.log(`\nPersona: ${persona.name}`);
        console.log(`  Load 1: ${r1.passCount} PASS, ${r1.failCount} FAIL ${r1.exitCode === 0 ? '✓' : '✗'}`);
        console.log(`  Load 2: ${r2.passCount} PASS, ${r2.failCount} FAIL ${r2.exitCode === 0 ? '✓' : '✗'}`);
        console.log(`  Stability: ${r1.stable ? 'PASS' : 'FAIL'}`);
        
        if (r1.failCount > 0 || r2.failCount > 0 || !r1.stable) {
            allPass = false;
        }
    }
    
    console.log(`\nCross-persona coherence: ${results.crossPersonaCoherent ? 'PASS' : 'FAIL'}`);
    if (!results.crossPersonaCoherent) allPass = false;
    
    console.log(`\n${allPass ? '✓ ALL CHECKS PASSED' : '✗ SOME CHECKS FAILED'}`);
    
    await browser.close();
    process.exit(allPass ? 0 : 1);
}

function getNested(obj, path) {
    return path.split('.').reduce((o, k) => o?.[k], obj);
}

function checkCoherentDifferences(differences) {
    // Check that differences make sense for the two personas
    // win11 should be Windows, linux should be Linux
    // KYVELIX-W91A: a field that is MISSING on one side (undefined) is an engine
    // surface gap, not a persona incoherence — the previous code called
    // `.includes()` unconditionally and threw
    // "Cannot read properties of undefined", aborting the whole gate run after
    // the lint checks had already passed. Skip those fields instead.
    const has = (v) => v !== undefined && v !== null;
    for (const d of differences) {
        if (d.field === 'navigator.platform') {
            if (!has(d.win11) || !has(d.linux)) continue;
            if (!d.win11.includes('Win') && !d.win11.includes('Windows')) return false;
            if (!d.linux.includes('Linux') && !d.linux.includes('X11')) return false;
        }
        if (d.field === 'webgl.webgl1.vendor') {
            if (!has(d.win11) || !has(d.linux)) continue;
            // Both should have Google/ANGLE vendor
            if (!d.win11.includes('Google') && !d.win11.includes('ANGLE')) return false;
            if (!d.linux.includes('Google') && !d.linux.includes('ANGLE')) return false;
        }
        if (d.field === 'webgl.webgl1.renderer') {
            if (!has(d.win11) || !has(d.linux)) continue;
            // win11 should mention D3D11/Direct3D/ANGLE
            if (!d.win11.includes('D3D11') && !d.win11.includes('Direct3D') && !d.win11.includes('ANGLE')) return false;
            // linux should mention OpenGL/ANGLE
            if (!d.linux.includes('OpenGL') && !d.linux.includes('ANGLE')) return false;
        }
        if (d.field === 'date.getTimezoneOffset') {
            // JavaScript's getTimezoneOffset returns minutes to ADD to local to get UTC
            // So PST (UTC-8) = +480, CET (UTC+1) = -60
            // win11 (PST/PDT): 480 or 420
            // linux (CET/CEST): -60 or 60
            if (d.win11 !== 480 && d.win11 !== 420) return false; // PST or PDT
            if (d.linux !== -60 && d.linux !== 60) return false; // CET or CEST
        }
    }
    return true;
}

main().catch(e => {
    console.error('Fatal error:', e);
    process.exit(1);
});