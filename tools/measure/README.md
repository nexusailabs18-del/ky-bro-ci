# `tools/measure` — vis-fetch cost harness

Repeatable, offline measurement of the claim in `docs/operator-cookbook.md` §7,
`docs/text-scraper.md` §3.2/§7, `docs/site-policy.md` §4.4 and
`docs/scrape-cli.md`:

> `KYVELIX_VIS_FETCH_CSS=1` used to read stylesheets **before** the tier-0
> verdict. The shipped WKA163 gate decides that verdict first and refuses the
> fetch when hiding cannot repair it (`empty-text`, `text-thin:*`,
> `payload-dominant`, `unresolved:selector`); it still fetches for `block-shape`
> / `unresolved:placeholder` / `unresolved:marker`, and on a page tier-0 answers
> it changes the frozen reply and earns its keep. The fix is to gate the fetch
> on the verdict, **not** to reorder it past extraction (WKA163;
> `WORKTRACK.md` §4). The pre-gate rows this harness reproduces are still the
> evidence for the gate's *shape*, so a build with the gate now reports
> `skip="tier0-escalate"` instead of paying.

The harness runs a **shipped artifact** twice per page (`off` / `on`) and prints
one row per arm. It does not modify the engine and does not reorder anything.

## Files

| file | role |
|---|---|
| `vis-fetch-report.sh` | orchestrator: starts a fresh engine per arm, drives one navigation, prints the table |
| `cdp_scrape.mjs` | minimal CDP driver (Node ≥ 21 built-in `fetch` + `WebSocket`, no npm deps) |
| `fixtures/sheet.html` + `fixtures/hide.css` | >16 KiB page with a same-origin sheet that hides a block |
| `fixtures/plain.html` | small static page with no external sheet |

## Quick start

```bash
# serve the bundled smoke fixtures
( cd tools/measure/fixtures && python3 -m http.server 18080 --bind 127.0.0.1 & )

# measure a shipped artifact directory (contains the `kyvelix` engine)
tools/measure/vis-fetch-report.sh \
    --artifact /tmp/art-old \
    --base-url http://127.0.0.1:18080 \
    /sheet.html /plain.html
```

Output is a Markdown table on stdout; per-run engine stdout/stderr and the
extract reply are kept under `--out` (default `./vis-fetch-report.<UTC>`), which
also receives `report.md` and `report.tsv`.

## Columns

| column | source (exact field) | meaning |
|---|---|---|
| `page` | the page argument | path appended to `--base-url` |
| `arm` | `off` / `on` / `empty` | which `KYVELIX_VIS_FETCH_CSS` setting |
| `text_len` | `Kyvelix.extract` reply `.text` | Unicode code points (`chars().count()`) |
| `tier0_chars` | `.frozen_chars` | the tier-0 character count (`st.tier0_chars` in `dispatch.rs`) |
| `stop_reason` | `.stop_reason` | engine stop enum (`tier0`, `ready`, `scripts-exhausted`, `plateau`, `deadline`, `marker`, `thin`, `unknown`, …) |
| `text_source` | `.text_source` | `live` / `frozen`; `-` when the engine replies `null` |
| `sheets_fetched` | `[WKA36] vis … fetched=` | `VisStats::fetched` |
| `fetch_ms` | `[WKA36] vis … fetch_ms=` | `VisStats::fetch_ms` (engine fetch phase only) |
| `skip_reason` | `[WKA36] vis … skip=` | `VisStats::skip`: the gate verdict — `disabled` (arm off), `tier0-escalate`, `same-org-over-cap`, `foreign-only`, `small-doc`, or `-` when nothing was skipped |

`text_len`, `tier0_chars`, `stop_reason` and `text_source` come from the engine's
own `Kyvelix.extract` reply. `sheets_fetched`, `fetch_ms` and `skip_reason` come
from the engine's `VisStats::debug_line` (`[WKA36] vis …`), parsed from the
engine's stderr — never inferred.

## Environment

Always exported by the harness:

- `KYVELIX_EXTRACTION_MODE=1` — the product path.
- `KYVELIX_VIS_DEBUG=1` — makes the engine emit `[WKA36] vis …` on stderr.

Arms:

| arm | setting |
|---|---|
| `off` | `env -u KYVELIX_VIS_FETCH_CSS` |
| `on` | `KYVELIX_VIS_FETCH_CSS=1` |
| `empty` | `KYVELIX_VIS_FETCH_CSS=` (only with `--empty-arm`) |

**Trap: an empty `KYVELIX_VIS_FETCH_CSS=` reads as ON.** Only `0`, `false`,
`no` or `off` disable it (`native_fastpath.rs::vis_fetch_enabled` /
`env_disabled`). Measured with the Dec-27 artifact: the `empty` arm on
`sheet.html` reports `fetched=1` (same as `on`), while `off` reports `fetched=0`.
Use `env -u` for a true off arm.

Related knobs the engine reads (defaults in parentheses):
`KYVELIX_VIS_CSS_MAX` (2), `KYVELIX_VIS_CSS_BYTES` (512 KiB),
`KYVELIX_VIS_CSS_TIMEOUT_MS` (1500), and the `small-doc` gate
`KYVELIX_NATIVE_FASTPATH_MIN` (16 KiB). A page smaller than the gate reports
`skip=small-doc` and fetches nothing even under `on`.

## Why the engine is driven directly

The brief suggested `kyvelix-scrape --json` for the structured fields. On the
shipped Dec-27 artifact that route cannot produce this table:

- `kyvelix-scrape --json` run objects contain only `text_len`/`textlen`; they
  have **no** `stop_reason`, `text_source` or `frozen_chars`, and `text_len` is
  `null` (`textlen=-1`) for a native page.
- Neither `kyvelix-scrape` nor `kyvelix scrape` forwards the child engine's
  stderr: both spawn the engine with `Stdio::piped()` and keep a bounded tail
  (`engine.rs`, `harness.rs`), so `VisStats::debug_line` never reaches the
  parent's stderr. Measured: `kyvelix-scrape … 2>file` leaves `file` empty.

So the only way to read `VisStats` from a shipped binary is to run the shipped
`kyvelix` engine directly and capture its stderr. `cdp_scrape.mjs` creates a
flattened tab, navigates once, calls `Kyvelix.extract`, and the shell parses the
engine's `[WKA36] vis` line from the stderr file it owns.

## Expectation profiles (corpus check)

`tools/vis-fixtures/expectations.json` holds one block per build family:
`baseline` (ungated) and `gate2` (WKA163 gate). `replay-vis.sh --check` replays
the corpus and compares each page/arm row against the chosen block:

```bash
tools/measure/replay-vis.sh --check --profile gate2 \
    --artifact /workspace/subagents/artifact-gate2/kyvelix-linux-x64 \
    --primary-port 18310 --alt-port 18311 \
    same-origin.html tier0-hides.html escalating-shell.html \
    over-cap.html cross-origin.html tier0-heavy.html
```

Enforced per row: `text_len` and `sheets_fetched` **exactly**, `fetch_ms`
within the row's `tolerance_ms`, and `skip_reason` exactly — the column above is
what makes that check live. Exit 0 = no drift, 1 = drift, 2 = usage error, 3 =
the positive control failed (the control page did not fetch, so an all-zero
table would be a false negative).

The `gate2` block exists for `escalating-shell.html/on`: `sheets_fetched=0` +
`skip_reason=tier0-escalate` (the gate refused the fetch). On an ungated build
the same row reads `sheets_fetched=1`, `fetch_ms≈200`, `skip_reason=""` → drift,
exit 1.

Do not run the corpus on 18080/18081 while other lanes are active: the readiness
probe accepts any HTTP 200 on that port, so a foreign server without
`--sheet-delay-ms` silently serves the corpus and `fetch_ms` drifts.

## Reading the result

- `off` row: `sheets_fetched=0`, `skip=disabled`.
- `on` row: `sheets_fetched=N`, `skip=-` (or a real skip reason).
- The ordering claim is visible when a page with `stop_reason=tier0` still shows
  `sheets_fetched>0` and `fetch_ms>0` under `on`: the tier-0 answer did not
  prevent the fetch.
- On `sheet.html` the `on` arm also drops the `.hidden-block` paragraph
  (`text_len` falls and `HIDDEN-BLOCK-MARKER` disappears) — evidence the fetched
  sheet was applied, not merely downloaded.

## Limits

- One navigation per fresh engine. `--runs N` repeats each (page, arm) and adds a
  `run` column; default is 1.
- `fetch_ms` is the engine's fetch phase only. Engine boot and CDP setup are not
  part of it.
- `text` is the engine's native extract at load + 250 ms, not a rendered-Chrome
  reference.
- Requires `node` ≥ 21 and `python3`.
