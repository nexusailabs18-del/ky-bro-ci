# KYVELIX Release Status (Wave C — 2026-12-22)

Release freeze is in progress (FINAL-PLAN-20261222.md). The merged final release
report now lives at `/mnt/sharedata/worktrack/w613a-final-release.md` (W605A
structure + W606A/W607A/W608A/W609A/W611A results). It is finalized as
`wFIN-final-report.md` by the Wave C verification agent after the W612A rebuild
that folds in the W611A cdp fixes (new pin pending).

## Latest verified state (central pin `1adeb331…`, pre-W611A build)
- **Engine pin:** `1adeb3317a2c6e240b555dc2c10a3b83a5b64e5b4543faafe0c7846aed476e93`, 24,712,968 B (23.6 MiB), mtime 2026-12-22 08:57:44 UTC. **W611A cdp edits are newer than this pin → new pin pending W612A.** (Last pins: W577A `e67316ab…`, W588A `15655909…`, W557A `e9ff9128…`.)
- **Gates:** **7/7 PASS** (W606A — m3-playwright 1.3 s, puppeteer 4.2 s, selenium 4.4 s, har 24.3 s, fp-gate 7.8 s, ja4-gate 555.1 s; bench-gate isolated rerun PASS cold 12.38 ms / RTT p50 0.156 p99 0.408 ms / blank RSS 9 MB).
- **WPT:** W525A latest full 1572P / 75F / 121KF / 4REG of 1772 (baseline 1548/88/123/13); `.dat` 1945/1945. 2 carried REG (window-extends-event-target, request-reset-attributes) **fixed in-tree + verified Pass 3/3** (W601A) ⇒ 0 expected. W607A full run pending on old pin; new-pin run pending W612A. W577A subsets dom/events 169P/0F/0REG, css 257P/5F/0REG, fetch 341P/59F/0REG.
- **Soak 100 tabs (W606A):** QuickJS 626.6 MB (6.3 MB/tab, 129.5 s), JSC 1159.2 MB (12.33 MB/tab, 266.6 s), 0 nav failures, PASS ≤2 GB.
- **TTE (W609A central pin):** QJS example/HN 13.17/23.18 ms; JSC 77.43/115.89 ms. (W606A real-network run inflated: QJS 2011/4170 ms, JSC 815/2585 ms — host-load, not a gate.) W537A QJS scripted 132.8 ms; W549A Next.js 934.5 ms, GitHub 329.9 ms.
- **Startup/memory (W609A):** `--version` 3.36 ms, CDP-ready 6.27–8.55 ms, first-tab 111.9 ms, blank-tab 25.45 MB QJS / 83.2 MB JSC, VmSize 235,736 kB; binary 23.6 MiB.
- **Compat:** extraction + default puppeteer 34/35 (known `$eval`); selenium 14/14; replay A==C identical (18/18); probes 576/576 DIFF 0 (W608A).
- **Jobs/sec (W608A, contended):** pool QJS 9.48 vs Chrome 8.10–9.34; single QJS 3.63 vs 2.17; static20 QJS 450.5 ms (load-inflated). JSC 100-tab pool >2 GB under load — re-verify idle.
- **W611A fixes (source, cargo check green):** async host bridge wired, native-DOM kid cache + `ClearChildren`, computed-style `link_memo` + sheet cache 6→12, `document.write`/`writeln`/`open`/`close`. New pin pending W612A.
- **Tests:** jsrt 345/415, dom 287, css 177, layout 248/1I, fp 104/107, net 1022, stor 157, cdp 242, kyvelix 34 — 0 failed; testkit last green W551A 376.

## Pending before freeze
W612A rebuild folding in the W611A cdp fixes → new pin, then full WPT + 7/7 gates
+ soak + replay + probe + puppeteer + startup/TTE/jobs on the new sha256
(placeholders in `w613a-final-release.md` §0–§12); confirm carried-REG = 0;
record final sha256; docs sync; then STOP.
