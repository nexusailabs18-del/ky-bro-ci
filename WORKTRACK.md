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
phase gates are decided at ~11366, the tier-0 verdict only at ~11814). Measured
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
(`native_fastpath.rs:1430`) and the placeholder arm (`:2305`) return a verdict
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
| github 219 hidden words | `docs/text-scraper.md` | open — **blocked, and not by the cap *number***. github serves **31** distinct screen sheets from `github.githubassets.com` (`native_fastpath.rs:425-431`), so `skip=same-org-over-cap` (`dispatch.rs:11512`) is the *sound* refusal: `cascade_complete` (`:11542`) can never hold at 31 sheets. Raising `KYVELIX_VIS_CSS_MAX` alone does not help — the 512 KiB `_BYTES` default is ~16 KiB/sheet, so the plan becomes `incomplete-set` instead — and it would retire the `over-cap.html` negative control. Needs a sound partial-cascade rule for hide-only plans; see §7 |
| usa.gov 34 words | `docs/text-scraper.md` | not a bug — `hidden` is set by JS, unreachable at tier-0 |
| demo2-pipeline | `demos/README.md` | intentionally `PENDING` (scout/fanout frozen) |
| branch sprawl | 539 `ci/**` branches | 118 provably prunable (same tree as a newer snapshot); nothing deleted |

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
- **JSC refusal + world rebuild (`5494729`, run 53119002419, green — 22 success, 4 skipped, 0 failed).**
  C6 found the shipped `jsc` backend executes no page script: 745 chars of post-JS text under
  quickjs vs 121 of pre-JS text under jsc on the same fixture. Root cause: `dispatch.rs:14862`
  swallowed `new_runtime`'s failure with `.ok()?`, `jsc/mod.rs` hardcoded `is_initialized() -> true`
  although the library is `dlopen`'d lazily, and the forced branch ignored availability. The world
  is now rebuilt on the always-compiled default engine when the requested one cannot build it, and a
  forced-but-unavailable backend warns once. The first attempt also re-routed forced backends and CI
  caught it (run 53117486973: `test_force_backend_v8/node` and `w408a_...keeps_overrides` failed) —
  those tests pin the documented W255A contract, so forcing still wins. Not compiled locally; CI was
  the first compiler, and the fix was corrected twice on its evidence.
- Nothing was merged to `main`. No local Rust build was performed; every number
  above comes from a CI run.

- **2027-01-02 — github 219-word row: premise corrected, no code change (this lane).**
  The row said the sheets "exceed `KYVELIX_VIS_CSS_MAX` (2)", which reads as a
  knob-tuning bug. It is not: `native_fastpath.rs:425-431` records **31 distinct
  screen sheets** for github from `github.githubassets.com`. Consequences, all
  checkable in the source with no build:
  (1) `within_cap` (`dispatch.rs:11512`) is false at any sane cap, so the fetch is
  refused and `skip=same-org-over-cap` — the *sound* outcome, since
  `cascade_complete` (`:11542`, `fetched == external && foreign == 0`) can never
  hold and a partial cascade is the measured mdn/nextjs recall failure;
  (2) `KYVELIX_VIS_CSS_MAX=31` alone does not reach the text either — the default
  512 KiB `_BYTES` is ~16 KiB/sheet, so the same page pays the requests and then
  reports `skip=incomplete-set` with the plan still withheld;
  (3) raising the *default* cap would make `tools/vis-fixtures/over-cap.html`
  (5 sheets) no longer over-cap and silently delete that negative control, i.e.
  weakening a verifier — hence the default was left at 2 and no test was touched.
  What a real fix needs: a sound partial-cascade rule for hide-only plans, and
  `external_sheets` + the effective cap surfaced in the tier-0 JSON, which today
  publishes `skip` (`native_fastpath.rs:1712`) but not the counts an operator
  needs to tell 31-vs-2 apart from any other refusal.

## Everything on main (2027-01-01)

Work that had been stranded in lane scratch and on `ci/*` branches is now on
`main`. Each PR was merged only after its own CI run was green.

| PR | merge commit | what landed | CI run |
|----|--------------|-------------|--------|
| #1 | `03468ef` | WKA163 vis-fetch gate rev 2/3, JSC no-script fix, evidence pack | 53120329741 success |
| #2 | `290c68c` | lane measurement scripts, hidden-text fixtures | 53142605969 success |
| #3 | `dbd1c1d` | `vis_fetch_allowed`/`vis_force_enabled`, `page_script_capable`, 5 tests | 53144631943 success |

The three source branches were deleted after merging. The working tree on `main`
is clean, and the always-on host carries a checkout at `~/projects/ky-bro-ci`
tracking `main` so the hourly governor reads the same tree that was merged.

Note on the first JSC attempt: run 53117486973 failed because the change
re-routed a forced backend, which the documented W255A contract forbids. The
tests were right; the change was narrowed to warn and fall back.
