# Chrome-reference capture suite (M4 / M5 / M6 / M9)

Chrome-for-Testing **131.0.6778.33** reference captures for the KYVELIX gates.
Everything here is a **permanent** artefact: fixtures, captures, diff engines
and reports. No `/tmp` scratch, no throwaway servers.

The pinned build is the exact one `AGENTS.md` names — the same
`131.0.6778.33` that `/json/version` reports — pulled from the
chrome-for-testing JSON API
(`https://googlechromelabs.github.io/chrome-for-testing/known-good-versions-with-downloads.json`).

## Install the reference browser (one-off)

```bash
mkdir -p /mnt/temp/chrome-for-testing && cd /mnt/temp/chrome-for-testing
curl -sS -O https://storage.googleapis.com/chrome-for-testing-public/131.0.6778.33/linux64/chrome-linux64.zip
curl -sS -O https://storage.googleapis.com/chrome-for-testing-public/131.0.6778.33/linux64/chromedriver-linux64.zip
unzip -q chrome-linux64.zip && unzip -q chromedriver-linux64.zip
./chrome-linux64/chrome --version    # Google Chrome for Testing 131.0.6778.33
```

Chrome lives **outside the repo** (`/mnt/temp/chrome-for-testing/`) — it is a
tool, not source. Override with `KYVELIX_CHROME_BIN` /
`KYVELIX_CHROMEDRIVER`.

## Run everything

```bash
scripts/capture-chrome-reference.sh
```

or step by step:

```bash
# 1. fixture servers (plain HTTP + TLS with ALPN h2)
node tests/chrome-reference/fixture-server.js      --port 9500 &
node tests/chrome-reference/https-fixture-server.js --port 9501 &

# 2. KYVELIX engine (NOTE: no KYVELIX_VIRTUAL_VIEWPORT — see M6)
kyvelix --remote-debugging-port 9333 --headless &

# 3. captures + diffs
node tests/chrome-reference/capture.js  --engine chrome  --out tests/chrome-reference/chrome/matrix.json
node tests/chrome-reference/capture.js  --engine kyvelix --cdp ws://127.0.0.1:9333/devtools/browser/<id> --out tests/chrome-reference/ours/matrix.json
node tests/chrome-reference/diff.js     --chrome tests/chrome-reference/chrome/matrix.json --ours tests/chrome-reference/ours/matrix.json \
     --out-json tests/chrome-reference/reports/m4-diff.json --out-md tests/chrome-reference/reports/m4-requestwillbesent-diff.md

node tests/chrome-reference/capture-h2.js --engine chrome  --out tests/chrome-reference/chrome/h2.json
node tests/chrome-reference/capture-h2.js --engine kyvelix --out tests/chrome-reference/ours/h2.json
node tests/chrome-reference/diff-h2.js    --chrome tests/chrome-reference/chrome/h2.json --ours tests/chrome-reference/ours/h2.json \
     --out-json tests/chrome-reference/reports/m5-h2-diff.json --out-md tests/chrome-reference/reports/m5-h2-fingerprint.md

node tests/chrome-reference/probe-fingerprint.js --engine chrome  --out tests/chrome-reference/chrome/fingerprint.json
node tests/chrome-reference/probe-fingerprint.js --engine kyvelix --cdp ws://127.0.0.1:9333/devtools/browser/<id> --out tests/chrome-reference/ours/fingerprint.json
node tests/chrome-reference/diff-fingerprint.js --chrome tests/chrome-reference/chrome/fingerprint.json --ours tests/chrome-reference/ours/fingerprint.json \
     --out-json tests/chrome-reference/reports/m6-fingerprint-diff.json --out-md tests/chrome-reference/reports/m6-fingerprint-diff.md

node tests/chrome-reference/selenium-smoke.js
```

## Files

| path | what |
|---|---|
| `fixture-server.js` | plain-HTTP fixture server (redirect chains, POST echo, iframe/subresource tree, data: URLs) |
| `https-fixture-server.js` | TLS fixture server, ALPN `h2` + `http/1.1`, self-signed cert |
| `fixtures/tls/{cert,key}.pem` | self-signed cert (regenerate via `scripts/capture-chrome-reference.sh`) |
| `capture.js` | M4 — records the raw CDP `Network.*` stream for the 9-case matrix, from either engine |
| `diff.js` | M4 — event-by-event ours-vs-Chrome diff, ranked P0–P3 |
| `capture-h2.js` | M5 — Chrome `--log-net-log` H2 capture + the engine's declared `H2Profile` |
| `diff-h2.js` | M5 — H2 fingerprint comparison + closure plan |
| `probe-fingerprint.js` | M6 — CreepJS-style 212-field probe, run against either engine |
| `diff-fingerprint.js` | M6 — ours-vs-Chrome fingerprint diff, ranked by detection impact |
| `selenium-smoke.js` | M9 — Selenium→Chrome reference smoke + the drive-KYVELIX gap analysis |
| `chrome/` | Chrome reference captures (`matrix.json`, `h2.json`, `h2-netlog.json`, `fingerprint.json`) |
| `ours/` | KYVELIX captures (same shapes) |
| `reports/` | generated diffs + the M9 gap analysis |

## Why a raw CDP client instead of puppeteer-core

`capture.js` and `probe-fingerprint.js` speak CDP over a bare WebSocket
rather than through puppeteer-core. Reason: KYVELIX does **not** emit
`Target.attachedToTarget` in response to an explicit `Target.attachToTarget`,
so puppeteer's `CDPSession` creation fails (`Connection.js:186` —
"CDPSession creation failed."). The raw client only needs `sessionId`
routing, which both engines implement. This is itself a Puppeteer-parity
finding worth fixing.

## Normalisation (so captures are stable across runs)

`timestamp` → `tMs` (ms since the case's first event, 0.1 ms resolution) ·
`wallTime` → `wallTimeOffsetMs` · `requestId`/`loaderId`/`frameId` →
`<field>Shape` (digits → `N`) + `<field>Index` (ordinal) · headers → sorted
key list + FNV-1a value hash · `remotePort` → `PORT` · `timing` → key list.

## Reports

- `reports/m4-requestwillbesent-diff.md` — M4 `requestWillBeSent` parity
- `reports/m5-h2-fingerprint.md` — M5 HTTP/2 fingerprint
- `reports/m6-fingerprint-diff.md` — M6 fingerprint baseline
- `reports/m9-selenium-gap-analysis.md` — M9 Selenium smoke + bridge scope

## Safety notes

Chrome headless is ~400 MB RSS. Run the engine and Chrome concurrently only
with ≥4 GB available (`free -g`). `KYVELIX_VIRTUAL_VIEWPORT` must be **unset**
for the M6 probes — that flag freezes `Math.random`/`Date` and would
invalidate the entropy measurements.
