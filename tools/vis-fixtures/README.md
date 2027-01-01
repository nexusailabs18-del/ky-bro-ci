# vis-fixtures — deterministic CSS visibility-plan corpus

Offline fixtures for the tier-0 CSS visibility plan (`crates/css/src/visplan.rs`,
`KYVELIX_VIS*`, wired in `crates/cdp/src/dispatch.rs`). They reproduce the four
interesting cases of the external-sheet path with **no internet**, so a claim
about `visplan` / `vis_fetch` / `vis_sheet` no longer depends on a live
wikipedia/github/usa.gov run.

## Run

```bash
python3 serve.py                       # primary 127.0.0.1:18080, alt 0.0.0.0:18081
python3 serve.py --primary-port 8080 --alt-port 8081
python3 serve.py --sheet-delay-ms 200   # also sleep 200 ms on slow-sheet.css / tier0-hides.css
```

`serve.py` is stdlib-only (`http.server`). It serves this directory on two
ports:

| port | bind | role |
|---|---|---|
| `18080` | `127.0.0.1` | the page under test (primary origin) |
| `18081` | `0.0.0.0` | the "other origin": reachable at `127.0.0.1:18081` (same-org asset-CDN shape) **and** `127.0.0.2:18081` (foreign shape) |

`--sheet-delay-ms N` sleeps N ms in the server *before answering*
`slow-sheet.css` and `tier0-hides.css` (the two sheets the measured baselines
need), so the stylesheet-fetch cost is reproducible offline. Default **0** =
no delay, byte- and timing-identical to the earlier behaviour; every other file
is never delayed. Measure it directly:

```bash
curl -o /dev/null -w '%{time_total}\n' http://127.0.0.1:18080/slow-sheet.css
```

> **Port-collision finding (task 1).** During the first fixture pass
> `127.0.0.1:18080` was held by an unrelated, orphaned process
> (`python3 -m http.server 18080 --bind 127.0.0.1`, cwd `/tmp/vis-smoke`,
> ppid 1) belonging to another lane. It has since exited, but the collision is
> real: if `serve.py` cannot bind 18080, it fails closed with a clear
> `cannot bind primary …` line — pick a free pair with
> `--primary-port/--alt-port` rather than killing an unknown process.

## Two things that will bite you (both verified in source)

1. **`script_party` ignores the port.** `vis_same_org` → `jsrt::selector::script_party`
   → `host_of` strips `:port` (`crates/jsrt/src/selector.rs:775`). So
   `127.0.0.1:18080` and `127.0.0.1:18081` are the **same operator**: a sheet on
   the second port is *same-org*, not foreign. To exercise the real foreign path,
   `cross-origin.html` points its only sheet at a **different loopback host**,
   `http://127.0.0.2:18081/foreign.css`. `127.0.0.2` is on the loopback `/8`
   (no DNS, no `/etc/hosts` edit on Linux).
2. **The external-fetch phase needs a page ≥ 16 KiB.** The fetch gate is
   `html.len() >= nf::min_bytes()` where `min_bytes()` = `KYVELIX_NATIVE_FASTPATH_MIN`
   (default **16384**, `crates/cdp/src/native_fastpath.rs:61`). Below it the skip
   is `small-doc` and no sheet is fetched. Every page here is padded to
   **> 18 KB** on purpose (see the `<section id="filler">` / `TIER0_TOKEN_*`
   padding). To shrink that floor for small probes instead:
   `KYVELIX_NATIVE_FASTPATH_MIN=0`.

## Cases

| file | case | tokens | what it proves |
|---|---|---|---|
| `same-origin.html` + `styles.css` | one same-origin external sheet, `.hidden{display:none}` | `VISIBLE_TOKEN_ALPHA`, `VISIBLE_TOKEN_GAMMA` visible; `HIDDEN_TOKEN_BETA` hidden | with the plan applied `HIDDEN_TOKEN_BETA` is dropped; with `KYVELIX_VIS_CSS=0` it is kept |
| `tier0-heavy.html` + `heavy.css` | lots of static text + an external sheet that hides nothing present | `VISIBLE_TOKEN_TIER0_HEAD`, `TIER0_TOKEN_0001..0149` | tier-0 answers the page from static text, so fetching `heavy.css` is pure delay (same text, only `fetch_ms` grows) |
| `cross-origin.html` | only sheet is foreign (`127.0.0.2:18081/foreign.css`) | `CROSS_VISIBLE_TOKEN_DELTA` visible; `CROSS_FOREIGN_HIDDEN_TOKEN_EPSILON` never hidden | the foreign sheet is never fetched → `skip=foreign-only`; the token it *would* hide stays |
| `over-cap.html` + `cap1..cap5.css` | 5 same-origin sheets, cap defaults to 2 | `OVERCAP_VISIBLE_TOKEN_ZETA` visible; `CAP1..CAP5_HIDDEN_TOKEN` | `skip=same-org-over-cap` unless partial is on; with `KYVELIX_VIS_CSS_PARTIAL=1` only `CAP1`/`CAP2` drop, `CAP3..CAP5` stay |
| `tier0-hides.html` + `tier0-hides.css` | **shape A**: ≥16 KiB static text that tier-0 answers, + one fetched sheet hiding a block | `TIER0HIDES_VISIBLE_TOKEN` visible; `TIER0HIDES_HIDDEN_TOKEN` hidden | with the fetch on, the plan drops the hidden token (text shrinks, `t_first_text` delayed by the fetch); fetch off keeps it. Delay the sheet with `--sheet-delay-ms` |
| `escalating-shell.html` + `slow-sheet.css` | **shape B**: ≥16 KiB document, ~0 visible text, `DOMContentLoaded` writes `SHELL_RENDERED_TOKEN` into `#app`, inert sheet | `SHELL_RENDERED_TOKEN` (JS-written) | tier-0 cannot answer (too little text) → escalates to the live DOM; fetching the inert `slow-sheet.css` changes no character (pure delay, the WKA163 defect) |

`asset-cdn.css` is an extra same-org sheet reachable at
`http://127.0.0.1:18081/asset-cdn.css` (same host, different port) to model the
WKA163 "own asset CDN" shape (`githubassets`, `bbci`, …) that **is** fetchable.

Every token is present verbatim in the served HTML (CSS hides it, the markup
still contains it), so `curl -s … | grep TOKEN` finds it regardless of plan
state.

## Measured baselines (NOT produced by this lane)

> **Attribution — do not present these as measured here.** The two tables below
> were **measured by the orchestrator 2026-12-30 with artifact 52112732422,
> Dec-27 tree; not yet re-measured on the ec2ea31 tree**. They are reproduced
> verbatim from the orchestrator's measurement against the shipped
> `kyvelix scrape`. This lane only supplies the fixtures that make them
> reproducible offline; it did **not** run `kyvelix` and did not produce these
> numbers.

The two shapes that decide WKA163:

**Shape A — tier-0 answers, sheet hides something** (`page with 1500 words + a
200 ms stylesheet whose rule is `.hide{display:none}`), fixture
`tier0-hides.html` + `tier0-hides.css` (serve with `--sheet-delay-ms 200`):

| arm | text_len | hidden token present | t_first_text_ms | elapsed_ms |
|---|---|---|---|---|
| off | 25544 | **yes** | 1.91 | 126.4 |
| on | 25523 | **no** | **202.05** | 324.7 |

**Shape B — tier-0 does not answer, page escalates to the live DOM** (32 KiB
shell, tiny visible text, `APP_RENDERED_TEXT` written by a DOMContentLoaded
script, same 200 ms stylesheet), fixture `escalating-shell.html` +
`slow-sheet.css` (serve with `--sheet-delay-ms 200`):

| arm | text_len | t_first_text_ms | elapsed_ms |
|---|---|---|---|
| off | 18 | 1.393 | 132.2 |
| on | 18 | **202.383** | **369.8** |

Text byte-identical, **+201 ms paid for nothing** — this is the WKA163 defect.

## Env knobs — real defaults (confirmed in `crates/cdp/src/native_fastpath.rs`)

| env | default | source | notes |
|---|---|---|---|
| `KYVELIX_VIS_CSS` | **on** (any value except `0/false/no/off`) | `vis_enabled()` | master switch for the inline plan |
| `KYVELIX_VIS_FETCH_CSS` | **off** | `VIS_FETCH_ENV` / `vis_fetch_enabled()` | opt-in external fetch. **Empty string reads as ON** — to force off use `env -u KYVELIX_VIS_FETCH_CSS …` |
| `KYVELIX_VIS_CSS_MAX` | **2** | `DEFAULT_VIS_CSS_MAX` (`native_fastpath.rs:222`) | same-org sheets fetched per navigation; `0` disables the fetch |
| `KYVELIX_VIS_CSS_BYTES` | **512 KiB** (`512*1024`) | `DEFAULT_VIS_CSS_BYTES` (`:223`) | total fetched CSS bytes |
| `KYVELIX_VIS_CSS_TIMEOUT_MS` | **1500** | `DEFAULT_VIS_CSS_TIMEOUT_MS` (`:224`) | whole fetch phase; `0` disables the fetch |
| `KYVELIX_VIS_CSS_PARTIAL` | **off** | `VIS_PARTIAL_ENV` | apply a partial same-origin set (diagnostics only) |
| `KYVELIX_NATIVE_FASTPATH_MIN` | **16384** | `min_bytes()` (`:61`) | page-size floor for the fetch phase (`small-doc` below it) |
| `KYVELIX_VIS_DEBUG` | off | `dispatch.rs:11464` | print the `[WKA36] vis … skip=…` line |

The brief's stated defaults (`2` / `512 KiB` / `1500`) match the source exactly;
no correction needed.

`skip=` values (set in `crates/cdp/src/dispatch.rs:11384-11474`), in precedence
order: `disabled` (fetch off), `block-visual`, `no-max`, `small-doc`,
`tier0-escalate`, `same-org-over-cap`, `foreign-only`, then `foreign-sheets` /
`incomplete-set`. `tier0-escalate` outranks `same-org-over-cap` because the
WKA163 gate refuses the fetch on the planned DOM *before* the cap is consulted:
raising `KYVELIX_VIS_CSS_MAX` cannot help such a page, so the reason names the
gate, not the knob. A page reported as `same-org-over-cap` is therefore one
where the cap really is the only blocker.

## Point a shipped engine at a page

`kyvelix scrape <URL>` drives extraction mode + tier-0 + native extract and
sets `KYVELIX_EXTRACTION_MODE=1` unless `--full-compat` (`docs/scrape-cli.md`).
The `kyvelix-scrape` W375A benchmark binary takes a URL the same way.

```bash
# 1. same-origin: plan applied -> HIDDEN_TOKEN_BETA gone
KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \
  kyvelix scrape http://127.0.0.1:18080/same-origin.html
#    -> stderr: [WKA36] vis ... skip=- ... ; text has VISIBLE_TOKEN_ALPHA/GAMMA, no HIDDEN_TOKEN_BETA

# 2. same-origin with the plan OFF -> HIDDEN_TOKEN_BETA kept
KYVELIX_VIS_CSS=0 kyvelix scrape http://127.0.0.1:18080/same-origin.html

# 3. tier0-heavy: fetch is pure delay -> text identical, fetch_ms > 0
KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \
  kyvelix scrape http://127.0.0.1:18080/tier0-heavy.html

# 4. cross-origin: foreign sheet never fetched -> skip=foreign-only
KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \
  kyvelix scrape http://127.0.0.1:18080/cross-origin.html
#    -> skip=foreign-only ; CROSS_FOREIGN_HIDDEN_TOKEN_EPSILON still present

# 5. over-cap: skip=same-org-over-cap (all CAPn tokens stay) ...
KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \
  kyvelix scrape http://127.0.0.1:18080/over-cap.html
#    ... and with partial on, only CAP1/CAP2 drop:
KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_CSS_PARTIAL=1 KYVELIX_VIS_DEBUG=1 \
  kyvelix scrape http://127.0.0.1:18080/over-cap.html

# 6. shape A (tier0-hides): tier-0 answers; the fetched sheet hides one block
#    (serve the corpus with --sheet-delay-ms 200 to reproduce the 200 ms fetch)
KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \
  kyvelix scrape http://127.0.0.1:18080/tier0-hides.html
#    on: TIER0HIDES_HIDDEN_TOKEN gone, t_first_text delayed; off: token stays

# 7. shape B (escalating-shell): tier-0 cannot answer, page escalates; the
#    inert sheet is fetched for nothing (the WKA163 defect)
KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \
  kyvelix scrape http://127.0.0.1:18080/escalating-shell.html
#    text is SHELL_RENDERED_TOKEN either arm; t_first_text/elapsed +~200 ms on
```

Always load `cross-origin.html` as `127.0.0.1:18080` (not the alt host) so the
`127.0.0.2` sheet is genuinely foreign; the debug line's `3p_hosts=[127.0.0.2]`
confirms the classifier's decision.

## Files

`serve.py`, `README.md`, `same-origin.html`, `styles.css`, `tier0-heavy.html`,
`heavy.css`, `cross-origin.html`, `foreign.css`, `over-cap.html`,
`cap1.css`…`cap5.css`, `asset-cdn.css`, `tier0-hides.html`, `tier0-hides.css`,
`escalating-shell.html`, `slow-sheet.css`.
