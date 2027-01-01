# WORKTRACK

Recovered 2026-12-30 from GitHub (`git` + the Actions API) — the prior
coordinator session left no transcript on disk, so every line below cites a
commit, a run id, or a command whose output is in the pull request.

## 1. Which tree is authoritative

`main` carries the CI workflow; the source lives on `ci/**` snapshot branches.

| ref | sha | note |
|---|---|---|
| `main` | `cdcc7fe` | 133 crate files **behind** the newest snapshot |
| `ci/agent-20261230-144806-767421` | `ec2ea31` | the real development tree at session start |
| `ci/coord-20261230` | this branch | `ec2ea31` + the work below |

A fresh clone of `main` is therefore **not** the product. Check out a snapshot
branch, or `git diff --stat cdcc7fe ec2ea31` to see what is missing.

## 2. CI baseline

| run | branch | verdict |
|---|---|---|
| 52773677133 | `ci/agent-20261230-144806-767421` | `check` **success**; every finished `test/*` job **success**; `build`/`repro`/`package`/`cross` skipped by design on a wave push |
| 52112315624 | `ci/agent-20261227-130025-4096858` | success — `check` + all 21 `test/*` green |
| 52112732422 | `ci/build-20261227-130351` | success (28m03s) — last release artifact; `sha256sum -c SHA256SUMS` → 8/8 OK |
| 52111492880 | `ci/agent-20261227-125319-3996819` | cancelled — `check`, `test / kyvelix`, `test / cdp` failed |

A push to `ci/**` runs `check` + tests only. A release artifact needs
`workflow_dispatch` (`build_only`), a tag, or `[build]` in the head commit
message. **Nothing is built locally**; the governor only reads artifacts.

## 3. Landed in this session (each independently re-verified)

| item | change | evidence |
|---|---|---|
| Offline visibility-plan corpus | `tools/vis-fixtures/` — 6 pages + a two-port stdlib server with `--sheet-delay-ms` | `curl -sI` 200 on every page; tokens present |
| Repeatable measurement harness | `tools/measure/` — drives the shipped engine over CDP to read `VisStats` (the CLI swallows the child's stderr) | ran against artifact `52112732422`, tables below |
| WKA163 measured | the ordering defect now has numbers, not adjectives | see §4 |
| Docs corrected (WKA163 wording) | `docs/{operator-cookbook,text-scraper,site-policy,scrape-cli}.md` | the same-org CDN **is** admitted (`SAME_ORG_CDN_SUFFIXES`, `crates/jsrt/src/selector.rs:736`); the blocker is the 2-sheet cap |
| demo status corrected | `demos/README.md` | demo1 **PASS exit 0, 12 products**; demo3 **100% (10/10)**; demo4 **5/5** — all re-run against the shipped engine, contradicting the old `BLOCKED` / `70%` rows |

## 4. WKA163 — what is actually true

`KYVELIX_VIS_FETCH_CSS=1` reads same-origin sheets **before** the tier-0 verdict
(`crates/cdp/src/dispatch.rs`, the `KYVELIX-WKA36`/`WKA163` block at ~11319: the
phase gates are decided at ~11356, the tier-0 verdict only at ~11714). Measured
with artifact `52112732422` (Dec-27 tree) over a local server whose stylesheet
answers after 200 ms, 2 runs per arm:

| page | arm | text_len | sheets fetched | fetch_ms |
|---|---|---|---|---|
| `tier0-hides.html` (tier-0 answers) | off | 16942 | 0 | 0.00 |
| `tier0-hides.html` | on | **16820** | 1 | 200.88 / 201.58 |
| `escalating-shell.html` (escalates to live DOM) | off | 22 | 0 | 0.00 |
| `escalating-shell.html` | on | **22** | 1 | 200.81 / 200.93 |

Reading:

- On a page that **escalates**, the served text comes from the live DOM, which
  the plan cannot change — yet the sheets were fetched. **~201 ms for zero
  characters.** This is the defect.
- On a **tier-0-answered** page the fetch is not waste: it removed 122 chars of
  sheet-hidden text from the frozen reply, at the sheet's own latency.

The same table reproduces on the `ec2ea31` artifact (run **52774873942**):
16942 → 16820 at 200.90 / 201.00 ms, and 22 → 22 at 200.83 / 200.91 ms.

So the fix is **not** a reorder of the fetch past the extraction (the plan feeds
the tier-0 text). The fix is to gate the fetch on the verdict: fetch only when
the reply will be served from the tier-0/frozen text.

**That gate is written and CI-verified on `ci/wka163-gate` (commit `69c64a4`)**,
not merged. It decides the sufficiency verdict on the *unplanned* DOM before the
fetch and refuses the fetch when the page will escalate — sound because the plan
only removes text, so a document already insufficient cannot become sufficient by
hiding more of itself. Evidence:

| run | branch | result |
|---|---|---|
| 52781333823 | `ci/wka163-gate` | **success — 22 jobs green**, including `test / cdp` → `Running tests/wka163_fetch_gate.rs … 1 passed` |
| 52783558542 | `ci/wka163-test-only` (test without the gate) | **failure, by design** — `wka163_escalating_page_fetches_zero_sheets … FAILED`, `WKA163: escalating page paid for a sheet it cannot use: {… "live_chars":10, "skipped":false, "sufficient":false …}` |

The failing run is the important one: it shows the test detects the defect rather
than passing vacuously.

**Rev 1 was wrong for the shape verdicts, and rev 2 fixes it.** Rev 1 refused the
fetch for every non-sufficient verdict. Hiding only removes text, so it can never
repair the size gates — but it *can* repair the shape gates: `block_shape`
(`native_fastpath.rs:1430`) and the placeholder arm (`:2296`) return a verdict
that hiding removes. On those pages the fetch converts an escalation into a skip,
so rev 1 traded a latency win for coverage on exactly the SPA shells this work is
about. The rev-2 rule, taken from the check order in `tier0_gate_with` (`:1462`),
decides on the enum rather than on "insufficient":

| fetch — hiding can still help | refuse — hiding cannot help |
|---|---|
| `Sufficient`, `SufficientPayload`, `Interstitial`, `UnresolvedPlaceholder` | `Empty`, `ThinChars`, `ThinRatio`, `PayloadShell`, `UnresolvedMarker`, `UnresolvedSelector` |

`escalating-shell.html` fails at `text-thin:chars`, which is in the refuse set, so
the measured defect stays fixed. The pair of runs below is the whole argument:

| run | branch | result |
|---|---|---|
| 52791090172 | `ci/wka163-gate2` (rev 2) | **success** — `test / cdp` ok; all four directions pass |
| 52791092807 | `ci/wka163-regress` (rev-2 tests on rev 1) | **failure** — `wka163_fetch_gate_reasons` FAILED at `wka163_fetch_gate.rs:344`, `planned verdict: {… "reason":"unresolved:placeholder", "skipped":false, "sufficient":false, "tier0_chars":1157 …}` |

On rev 1 that page escalated with 1157 chars of text it could have used; on rev 2
it fetches and skips. Merging rev 2 is a review decision, not a measurement
question — the 13-site corpus still has not been re-run against either revision.


## 5. Open items

| item | where | state |
|---|---|---|
| WKA163 fetch gating | `crates/cdp/src/dispatch.rs` ~11400 | **rev 3 written and CI-verified** on `ci/wka163-marker-skip` (commit `9739ef9`, run 52973659868: 22/22 test jobs + check green). rev 3 adds `UnresolvedMarker` to the fetch match (rev 2 missed it; hiding splices a straddling marker into contiguous text) and surfaces `skip` in the scrape JSON, which previously died in engine stderr. Not merged; corpus not re-run |
| github 219 hidden words | `docs/text-scraper.md` | residual **still lost, but the raised-cap run is now measured and it is not a cap problem**: 2026-12-31, artifact `52112732422` (commit `8010379`), live network, 2 runs/arm — default cap refuses (`skip=same-org-over-cap`, 0 sheets); `KYVELIX_VIS_CSS_MAX=24` + `KYVELIX_VIS_CSS_BYTES=8388608` + 6 s timeout fetches the **whole** cascade (`/features/actions` 20 sheets / 2,664,851 B / 292–300 ms, `/torvalds/linux` 21 / 2,619,831 B / 312–358 ms, `/` 21 / 2,705,941 B / 320–340 ms; `foreign=0`, `fetched == external`, `vis_hidden=0`, 12/28/13 nodes pruned) and the reply is **byte-identical** to the off arm (3,971 / 8,269 chars, `tier0_chars` unmoved) ⇒ 0 of the 219 come back; positive control in the same session (`same-origin.html` 16,946 → 16,815, `tier0-hides.html` 16,942 → 16,820) proves the null is real. Docs corrected: "the cap is the lever" withdrawn. **2026-12-31 (worker): the 219 are post-load text, not CSS** — `/torvalds/linux` HTML: 42 `react-directory-row-commit-cell` cells, 85 `Skeleton Skeleton--text` placeholders, **0** × `Merge tag`; headless Chrome `document.body.innerText` after load: 26 × `Merge tag`, 10,118 chars / 943 words vs our `tier0` 8,269 / 760; control `/features/actions` 604 Chrome vs 610 ours ⇒ only a live-DOM lane can see them; docs moved from "sheet-content residual" to deferred render, triage in `tools/measure/README.md`. Residual itself still unrecovered |
| usa.gov 34 words | `docs/text-scraper.md` | not a bug — `hidden` is set by JS, unreachable at tier-0 |
| demo2-pipeline | `demos/README.md` | intentionally `PENDING` (scout/fanout frozen) |
| branch sprawl | 539 `ci/**` branches | 118 provably prunable (same tree as a newer snapshot); nothing deleted |

DONE WKA163 gate doc parity (rev 3 fetches for `unresolved:marker`; five docs said "not landed" and kept it in the refuse set) - commit 129b787 - CI run 52978996814
DONE github 219 hidden words (over-cap residual pinned offline: default cap refuses with `skip=same-org-over-cap` and 0 fetches, `KYVELIX_VIS_CSS_MAX=3` fetches the whole cascade and the hidden token drops; residual itself still unfixed and unmeasured on live github) - commit 5fb5292 - CI run 52982932730
DONE github 219 hidden words measured on live github at a raised cap (default cap refuses with `skip=same-org-over-cap` and 0 sheets; `KYVELIX_VIS_CSS_MAX=24` + 8 MiB byte budget fetches the whole 20-21 sheet githubassets cascade -- 2.6-2.7 MB, 292-358 ms, `fetched == external`, 12-28 nodes pruned, `vis_hidden=0` -- and the reply is byte-identical to the off arm, 3,971 / 8,269 chars with `tier0_chars` unmoved, so 0 of the 219 come back; "the cap is the lever" withdrawn in `docs/text-scraper.md` and `docs/operator-cookbook.md`; positive control `same-origin.html` 16,946 -> 16,815 and `tier0-hides.html` 16,942 -> 16,820; artifact 52112732422 = commit 8010379, 2 runs/arm, 2026-12-31) - commit fbcdbbb - CI run 52987503278
DONE github 219 hidden words residual attributed (they are **not** CSS-hidden and not a cap consequence: the github repo listing ships a `Skeleton` placeholder in each `react-directory-row-commit-cell` and the commit subjects are created by a deferred request after load — `/torvalds/linux` on artifact 52112732422: HTML 42 commit cells / 85 skeletons / 0 `Merge tag`, headless Chrome innerText 26 `Merge tag` and 10,118 chars / 943 words vs our `tier0` 8,269 / 760, control `/features/actions` 604 Chrome vs 610 ours; `docs/text-scraper.md` §3.2 + §7 and `docs/operator-cookbook.md` corrected from "sheet-content residual" to post-load text, triage recorded in `tools/measure/README.md`; the 219 words themselves are still unrecovered — only a live-DOM lane sees them) - commit 28fe398 - CI run 52992119272
DONE W779A option is a block-level box in rendered text (UA sheet gives `option` display:block, but `inner_text.rs` `ua_kind` treated `optgroup` as block-level and let `option` fall through to `Kind::Inline`, so `<option>One</option><option>Two</option>` answered `"OneTwo"` -- form/dropdown labels were glued into text that appears nowhere on the page; `option` now joins the Block(1) arm and `crates/dom/tests/w779a_option_text.rs` asserts line-separated labels on both rendered-text entry points (`Document::innerText` and `extract_document`); rebased onto the `edae7a4` snapshot -- the earlier attempt sat on stale `main` (`cdcc7fe`), whose tree fails `test / jsrt (jsc)` and `test / jsrt (optional)` regardless of the change) - commit 53bc11a - CI run 53086104564

## 6. Verifying any claim here

```sh
git log -1 --format=%H            # which tree am I on
gh run list -R nexusailabs18-del/ky-bro-ci --limit 5
cd tools/vis-fixtures && python3 serve.py --primary-port 18085 --alt-port 18086 --sheet-delay-ms 200 &
tools/measure/vis-fetch-report.sh --artifact <dir with shipped kyvelix> \
    --base-url http://127.0.0.1:18085 tier0-hides.html escalating-shell.html --runs 2
```

## 7. Round notes

- **2026-12-31 — WKA163 rev 3 (`9739ef9`, run 52973659868, green).** Two defects
  the lane audits found and verified against the source: (1) `UnresolvedMarker`
  was still refused a fetch — same bug class as rev 1 — because deleting a hidden
  inline node splices its neighbours, so the required marker becomes contiguous;
  a test reproduces `MARK` + hidden `X` + `ER_TOKEN` -> `MARKER_TOKEN`.
  (2) `tier0-escalate` reached only engine stderr, and both product CLIs capture
  that into a bounded tail and drop it on success, so an operator could not see
  why a page was not fetched; `VisStats.skip` now serialises as `skip`, present
  and `null` when nothing was skipped.
- **Docs + corpus harness (`926daa6`, run 52934760941, green).** `expectations.json`
  and `replay-vis.sh` had never been committed — the harness existed only in lane
  scratch dirs. Landed with a `skip_reason` column and a positive control that
  fails loudly instead of printing false zeroes.
- Nothing was merged to `main`. No local Rust build was performed; every number
  above comes from a CI run.

- **2026-12-31 — github residual attributed (worker session).** No Rust was built: the numbers come from the shipped artifact of run `52112732422` (`kyvelix` 20,826,048 B zip, `sha256sum -c SHA256SUMS` 8/8 OK) executed here, plus `tools/measure/vis-fetch-report.sh` and headless Chrome 156 producing `document.body.innerText` over CDP, plus `curl` of the same URLs. Both re-measured text lengths reproduce the Dec-27 figures exactly (3,971 and 8,269 chars, `stop_reason=tier0`), so the gap being explained is the same one.
