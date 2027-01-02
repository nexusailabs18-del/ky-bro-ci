# `kyvelix scrape` — the operator scrape loop

`kyvelix scrape` is the first-class scraping command in the engine binary. It
drives the production extraction path (extraction mode + tier-0 text-first +
native `Kyvelix.extract`) and writes **one JSON object per URL** to stdout
(JSONL), followed by one summary line. It does not start the CDP server, so it
can run beside an already-running engine.

*WKA165 (2026-12-27, docs only): the `KYVELIX_VIS_FETCH_CSS` row and the
[Clean text](#clean-text-the-one-fidelity-knob) section were corrected — the
"+335 ms / 0.68 → 0.97" pair does not reproduce on candidate `80322eba…`
(0.85 → 0.88 for +235 ms), the flag costs **tier-0-skipped** pages too, and an
EMPTY `KYVELIX_VIS_FETCH_CSS=` reads as ON. Corrected by
WKA158/WKA160/WKA161/WKA162/WKA164.*

```text
kyvelix scrape <URL>... [options]
kyvelix scrape --urls-file urls.txt [options]
```

Each URL is scraped by its **own child `kyvelix` engine** (fresh browser state,
deterministic teardown, per-attempt persona/proxy). The parent process only
schedules work and prints results.

## Quick start

```bash
# One URL, defaults (extraction mode, auto JS backend, 30 s deadline).
kyvelix scrape https://example.com

# A batch with politeness: 4 engines globally, 1 per host, 250 ms between
# requests to the same host.
kyvelix scrape --urls-file urls.txt \
  --concurrency 4 --per-host 1 --delay-ms 250 --timeout-ms 20000

# Persist cookies per host across runs, and rotate two proxies.
kyvelix scrape https://shop.example/item/1 https://shop.example/item/2 \
  --session-dir /var/lib/kyvelix/scrape-sessions \
  --proxy http://user:pass@proxy-a:3128 \
  --proxy http://user:pass@proxy-b:3128

# Crawl a docs section, politely, bounded.
kyvelix scrape https://example.com/docs/ --depth 2 --max-pages 500 \
  --follow same-host --same-path-prefix /docs \
  --concurrency 4 --per-host 1 --delay-ms 250

# Hand Cloudflare-managed pages to a solver you run yourself (opt-in).
kyvelix scrape --urls-file waf-urls.txt --concurrency 2 \
  --solver-cmd /opt/camoucat-adapter/camoucat-adapter --solver-max 5

# Text behind "show more": opt-in, bounded click pass (env only).
KYVELIX_REVEAL_CLICKS=1 kyvelix scrape https://store.example/app/1
```

Task-oriented recipes with measured numbers (durability, crawl, WAF, proxies,
sessions, reveal-clicks, clean text, artifact verification) are in
**`docs/operator-cookbook.md`**.

## Command surface, by task

Flags are grouped by what you are trying to do. `kyvelix scrape --help` lists
them flat; this page adds the **semantics** — what the scheduler, the block
classifier, the solver flow and the crawler actually do with a flag. Recipes
with measured numbers: **`docs/operator-cookbook.md`**.

### 1. What to scrape

| Flag | Default | Meaning |
|---|---|---|
| `URL...` | — | Positional URLs. A bare host gets `https://`. |
| `--urls-file FILE` | — | Extra URLs, one per line (`#` comments and blanks skipped). Combined with the positional URLs. |
| `--full-compat` | off | Disable extraction mode for the children (full lifecycle; slower, full CSS/layout). |
| `--max-text-chars N` | `0` | Cap emitted `text` (0 = unlimited). `text_len` then reports the emitted length. |

Each URL is one child-engine lifetime (spawn line below), which is where the
difference between `t_first_text_ms` (engine navigation → text) and
`elapsed_ms` (spawn + CDP + teardown + backoff) comes from.

### 2. Politeness and throughput

| Flag | Default | Meaning |
|---|---|---|
| `--concurrency N` | `4` | Global cap on engines in flight. |
| `--per-host N` | `1` | Per-host cap on engines in flight. |
| `--delay-ms MS` | `0` | Minimum gap between two request starts to the same host. |
| `--timeout-ms MS` | `30000` | Per-URL deadline (navigation + readiness + extraction). |

### 3. Retries

| Flag | Default | Meaning |
|---|---|---|
| `--retries N` | `2` | Retries after the first attempt (see [Retries](#retries) for what is retried). |
| `--retry-base-ms MS` | `250` | Exponential backoff base (doubled per attempt, plus deterministic jitter). |
| `--retry-max-ms MS` | `8000` | Cap on a single backoff sleep. |

### 4. Proxies

| Flag | Default | Meaning |
|---|---|---|
| `--proxy URL` | — | Proxy for rotation (repeatable; one per attempt, round-robin). |
| `--proxy-file FILE` | — | One proxy URL per line. |
| `--proxy-on-block` | off | Start direct; rotate a proxy in only after a block is detected. |

### 5. Sessions and identity

| Flag | Default | Meaning |
|---|---|---|
| `--session-dir DIR` | — | Persist and restore the full per-host session (cookies, `localStorage`, `sessionStorage`, IndexedDB — see [Sessions](#sessions)). |
| `--reset-session` | off | Delete `--session-dir` before starting. |
| `--persona NAME` | `chrome131-win11` | Fingerprint persona for every engine: `chrome131-win11`, `chrome131-linux`, `chrome131-macos`, `chrome131-headless-linux`, `chrome131-android`, `firefox-linux`. |
| `--js-backend KIND` | `auto` | `auto`, `quickjs`, `jsc`, `v8`, `node`, `bun`, `aot`. `auto` = the extraction-mode default (QuickJS) plus the heavy-JS hint. |

### 6. Crawling (inert at the default `--depth 0`)

| Flag | Default | Meaning |
|---|---|---|
| `--follow MODE` | `same-host` once `--depth` is set | `same-host`, `all`, `selector` (see [Crawl mode](#crawl-mode)). Needs `--depth ≥ 1`. |
| `--depth N` | `0` | Crawl depth. `0` = scrape exactly the URLs given (every crawl flag below is then inert). |
| `--max-pages N` | `0` | Crawl page budget, seeds included (0 = unlimited). |
| `--max-frontier N` | `4096` | Cap on queued-but-not-started URLs. |
| `--dedupe` / `--no-dedupe` | on | Normalised-URL dedupe (fragment/query-order/relative). |
| `--allow-host GLOB` | — | Hosts that may be followed (repeatable). Mandatory with `--follow all`. |
| `--deny-host GLOB` | — | Hosts never followed (repeatable; wins over `--allow-host`). |
| `--same-path-prefix P` | — | Only follow links whose path starts with `P`. |
| `--follow-selector SEL` | — | Simple-CSS anchor selector for `--follow selector`. |

### 7. External challenge solver (**default OFF**)

| Flag | Default | Meaning |
|---|---|---|
| `--solver-url URL` | — | Delegate a WAF challenge to a FlareSolverr-compatible solver HTTP endpoint — kept for compatibility, but Chromium-based solvers do not pass managed challenges (see [External challenge solvers](#external-challenge-solvers-wka74)). |
| `--solver-cmd PROGRAM` | — | Delegate a WAF challenge to a solver program run as `<program> <url>` — the **recommended** path (Camoucat adapter). Mutually exclusive with `--solver-url`. |
| `--solver-timeout-ms MS` | `60000` | Per-call solver deadline (HTTP request or child process); a Camoucat solve is ~9–13 s. |
| `--solver-retry-timeout-ms MS` | `8000` | Bound on the post-solve cookie retry (never the per-URL wall; see [the two lanes](#flow-per-challenged-url-two-lanes)). |
| `--solver-max N` | `10` | Run-wide cap on solver calls (`0` = configured but never called). |
| `--solver-send-session` | off | Send the operator's session cookies to the solver (off: never). |

### 8. Output, ports and engine plumbing

| Flag | Default | Meaning |
|---|---|---|
| `--metrics-file FILE` | — | Write `{"summary": …, "results": […]}` (no `text`) as JSON. |
| `--engine PATH` | this exe | Engine binary to spawn (also `$KYVELIX_ENGINE_BIN` / `$WPT_ENGINE_BIN`). |
| `--port-base PORT` | `9700` | Base CDP port for the child engines (each attempt takes the next free port). |

### 9. Environment-only knobs that change a scrape

These are read by the **child engine**, so exporting them in the operator's
shell is enough — there is no CLI flag for them. All are **off by default**;
the authoritative table (with defaults and provenance) is
`docs/text-scraper.md` §2.1.

| Env | Default | Effect on `kyvelix scrape` |
|---|---|---|
| `KYVELIX_REVEAL_CLICKS` (+`_MAX` `_BUDGET_MS` `_WAIT_MS` `_DEBUG`) | **off** / `5` `3000` `600` | bounded click-reveal pass on the first extract — see [Reveal clicks](#reveal-clicks-opt-in-default-off). Costs the page-JS path. |
| `KYVELIX_VIS_FETCH_CSS` (+`_MAX` `_BYTES` `_TIMEOUT_MS`) | **off** (by decision, WKA162) / `2` `512 KiB` `1500` | fetch same-origin sheets to learn hidden text. **Not** just the tier-0 reply — see [Clean text](#clean-text-the-one-fidelity-knob) for the corrected cost, the payoff ceiling and the empty-value trap |
| `KYVELIX_NAV_DEADLINE_MS` | `20000` | per-navigation page-JS deadline for escalated pages. |
| `KYVELIX_TIER0_MIN_CHARS` / `_MIN_RATIO` / `_PAYLOAD_TEXT` / `_PAYLOAD_MIN_CHARS` | `200` / `0.015` / on / `300` | the tier-0 sufficiency gate. |
| `KYVELIX_TEXT_PLATEAU_MS` / `_MIN_CHARS` | `300` / `1000` | escalation plateau stop. |
| `KYVELIX_1P_SCRIPTS_ONLY` (+`KYVELIX_ALLOW_3P_SCRIPTS`) | **off** | first-party-only script policy (the allow-list is mandatory). |
| `KYVELIX_LAZY_REVEAL` | **off** | scroll-and-re-extract pass; measured 0 extra chars on 18/18 pages (WKA32). |

The child engine is spawned as:

```text
<engine> --remote-debugging-port <free port> --log-level info \
         --profile <persona> --js-backend <kind> [--profile-dir <session>/<host>] \
         [--proxy <url>]        # KYVELIX_EXTRACTION_MODE=1 unless --full-compat
```

## Output contract (JSONL)

One object per URL, printed as soon as that URL finishes (completion order):

| Field | Type | Meaning |
|---|---|---|
| `url` | string | Requested URL (normalized). |
| `final_url` | string | Document URL after redirects (`metadata.url`). |
| `status` | number | Main-document HTTP status (real code since the WKA42 fix: the CLI waits ≤2 s for the main-document `Network.responseReceived`, 250 ms slices, exiting early on `load`/`DOMContentLoaded`/document `loadingFailed`). `0` now means **no document response at all** and is always paired with `error` and exit 1. |
| `blocked` | bool | Interstitial/WAF classification. |
| `reason` | string? | The class that made `blocked:true` — `waf:<vendor>`, `http-status-<code>`, `challenge-dom`, `captcha-dom`, `title-keyword:<kw>`, `text-keyword:<kw>`, `silent-block:200-empty`. Full list and precedence: [Block reasons](#block-reasons). |
| `text` | string | Canonical visible text from `Kyvelix.extract`. |
| `text_len` | number | `text` length in **characters**. |
| `payload_text` | bool | `true` when the page's content came from an SSR/hydration JSON payload (the `json` member carries it). |
| `json` | object? | The engine's `json` payload member (`payloads[]`, `text`, `chars`, `items`, `payload_dominant`, …) when one was found. |
| `t_first_text_ms` | number | Navigation start → first text (`Kyvelix.textFirstStats`, zero-JS tier-0 time). |
| `elapsed_ms` | number | Wall time for this URL, all attempts and backoff included. |
| `engine` | string | `quickjs` / `jsc` / `unknown` — the boot-log backend decision. |
| `engine_reason` | string | `tier-0 text-first (no JS executed)` / `auto-selected` (the selector's extraction-mode default, QuickJS per W408A) / `forced by --js-backend …`. |
| `error` | string? | Transport/timeout error after retries (null on success). |
| `attempts` | number | 1 + retries used. |
| `proxy` | string? | Proxy used by the final attempt (null = direct). |
| `reveal_clicks` | object? | Present **only** when the opt-in click-reveal pass clicked something ([Reveal clicks](#reveal-clicks-opt-in-default-off)): `{found,clicked,max_clicks,budget_ms,extra_ms,chars_before,chars_after,gain_chars,clicks[{nth,tag,text,phrase,chars,errored}],stop}`. |

With `--depth ≥ 1` each record additionally carries the crawl fields (and
nothing else changes; at `--depth 0` these keys are absent, so a plain scrape's
JSONL is byte-identical to the pre-crawl output):

| Field | Type | Meaning |
|---|---|---|
| `depth` | number | `0` for a seed, `parent.depth + 1` for a discovered page. |
| `parent_url` | string? | The page that discovered this URL (null for a seed). |
| `site_host` | string | The crawl lineage's site host (`same-host` compares against it). |
| `links_found` | number | Anchors the page carried (selector-filtered in `--follow selector`). |
| `links_followed` | number | Anchors admitted to the frontier. |
| `followed_links` | string[] | The same URLs (capped at 100; `links_truncated` says so). |
| `skipped_total` | number | Anchors refused, all reasons together. |
| `skipped_links` | object[] | `{"url", "reason"}` for the refused anchors (capped at 100). |
| `links_truncated` | bool | A `*_links` array was cut at the 100-entry cap. |

The final line is a summary object:

```json
{"summary":true,"urls":3,"ok":3,"errors":0,"blocked":0,
 "by_status":{"200":3},"by_block_class":{},
 "text_bytes":12345,"p50_t_first_text_ms":42.1,"p95_t_first_text_ms":87.3,
 "retries":0,"proxy_rotations":0,"peak_rss_mb":14.2,"elapsed_ms":1234.5}
```

`peak_rss_mb` is the largest `VmHWM` observed across the child engines and the
parent. `text_bytes` is UTF-8 bytes (contrast with `text_len` characters).
`by_status` is keyed by the stringified status and `by_block_class` by the
`reason` string, so a durable run's block mix is exact rather than a count of
"blocked" (WKA54: `by_status {200:875, 403:125}`, `by_block_class
{http-status-403:125}` over 1,000 URLs). A crawl adds a `crawl` block and a
configured solver adds a `solver` block to the same summary line — both are
described where they belong ([Crawl mode](#crawl-mode), [External challenge
solvers](#external-challenge-solvers-wka74)).

## Block reasons

`blocked`/`reason` is one classification per capture, and the order is the
contract (WKA43/WKA60, `crates/kyvelix/src/scrape/block.rs`):

| # | class | when |
|---|---|---|
| 1 | `waf:<vendor>` | vendor evidence **first**, so an Akamai 403 is `waf:akamai`, not `http-status-403`. Vendors: `cloudflare-challenge`, `datadome`, `px`, `akamai`, `aws-waf`, `imperva`, `alibaba-x5sec`. |
| 2 | `http-status-<code>` | status in `403, 429, 451, 503` and no vendor evidence. |
| 3 | `challenge-dom` / `captcha-dom` | **thin** page (≤20,000 chars **and** ≤60 links) carrying a challenge/captcha widget. |
| 4 | `title-keyword:<kw>` | thin page whose `<title>` holds an interstitial phrase (`just a moment`, `access denied`, `checking your browser`, …). |
| 5 | `text-keyword:<kw>` | thin page whose body holds one (`enable javascript and cookies to continue`, `x5secdata`, `rgv587`, `click to feedback`, …). |
| 6 | `silent-block:200-empty` | evaluated **last**, once the capture is known to have no readable text: `status==200 && text≤40` and (a captcha/challenge widget, or 0 text + ≥1 script + no links/headings, or ≥3 scripts + no links/headings). |

Two properties worth relying on:

* **A content page is never blocked by one weak signal.** Every keyword rule is
  gated by the thin-page shape, and the vendor classifier's telemetry halves
  (`__cf_bm`, `_px3`, `_abck`, `visid_incap_`, `aplus`, `aws-waf-token`, …) are
  declared non-decisive — one class never blocks a page with real content
  (WKA43/WKA60).
* **`silent-block:200-empty` is applied once, post-deadline**, never inside the
  readiness poll, so a hydrating SPA shell keeps waiting instead of being
  declared blocked mid-boot (WKA60).

The vendor markers, and why this is a *policy* result rather than an identity
defect, are in `docs/text-scraper.md` §6.1.

## Reveal clicks (opt-in, default OFF)

Text behind "show more" / accordions does not exist until the page's own
handler runs, so neither tier-0 nor the scroll pass can reach it (WKA32: 0
chars on 18/18 pages). `KYVELIX_REVEAL_CLICKS=1` turns on a **bounded** pass
that clicks expanders and re-extracts (WKA77). It is **off by default and must
stay that way**: it costs the whole page-JS path plus up to `max × wait`,
exactly what tier-0 exists to avoid.

| Env | Default | Meaning |
|---|---|---|
| `KYVELIX_REVEAL_CLICKS` | **off** (unset; `0`/`false`/`no`/`off` also disable, any other value enables) | run the pass on the **first** `Kyvelix.extract` of a document. |
| `KYVELIX_REVEAL_CLICKS_MAX` | `5` | click ceiling, clamped to a hard cap of **12** whatever you set. |
| `KYVELIX_REVEAL_CLICKS_BUDGET_MS` | `3000` | wall-clock budget for the whole pass. |
| `KYVELIX_REVEAL_CLICKS_WAIT_MS` | `600` | settle window after each click, before the re-walk. |
| `KYVELIX_REVEAL_CLICKS_DEBUG` | off | decision trace on stderr. |

What it will click: `button` / `a` / `summary` / `[role=button]` whose folded
visible text is ≤60 chars and contains one of `load more`, `show more`,
`read more`, `view more`, `show all`, `see all`, `more reviews`, `expand`,
`show details`, `continue reading`; nothing whose text carries a transactional
or navigating word (`subscribe`, `buy`, `login`, `delete`, `apply`, `download`,
`pay`, …); `<a>` only when it is a JS toggle (no href / `#…` /
`javascript:` / `aria-expanded` / `data-toggle` / `data-target` /
`data-bs-toggle` / `role=button`) and never a `target≠_self` link; never
hidden, `aria-hidden`, `display:none`, disabled, or `type=submit|image|reset`.

**It can never lose text.** The reply is `max(revealed walk, the pass's best
intermediate walk, frozen tier-0 / pre-pass text)`. That is measured, not
theoretical: on the amazon product page the second "safe" candidate wiped the
document to 0 chars (−9,904) in Chrome's own walk (WKA77 §1).

Measured gain (WKA77, one navigation each, flag OFF vs ON):

| page | gain | cost | note |
|---|---|---|---|
| gov.uk `guidance/living-in-spain` | **+10,249 chars** (22,303 → 32,552, 2 clicks) | **+1,484 ms** | tier-0 **skip** materialised by the pass |
| fixture `fx-click2` (`addEventListener`) | +206 chars (87 → 293) | 608 ms | |
| fixture `fx-click3` (tier-0 skip, 300+ chars) | +223 chars (946 → 1,169) | 609 ms | shipped CLI measured **942 → 1,153 (+211)**, TTE 92.5 → 730.7 ms |
| amazon product page | +1 char in-engine (3 clicks) | +3,119 ms | stopped by `_BUDGET_MS`; +519 in Chrome's walk, then the wipe above |
| steam store page | **0 in-engine** | +2,703 ms | the language control needs Steam's own bundle; **+10,607 in Chrome** |
| mdn, irs.gov, hn, wiki, example, github | 0 candidates ⇒ 0 clicks | 0 | no `reveal_clicks` member, reply byte-identical |

The pass pays off on **storefront/disclosure** pages and is a loss on
docs/wiki/gov-article/QA pages, which ship their text server-side. Known
limitation: inline `onclick=` attributes are not wired on the native-DOM IDL
path (the pass clicks, the handler does not run); `addEventListener` pages are
unaffected (WKA77 §4).

## Clean text (the one fidelity knob)

Extraction mode fetches **no stylesheets**, so a subtree hidden by an external
class rule stays in the text: the known defect is **over**-inclusion, not
under-extraction (wiki precision 0.635, github 0.475 on the pivot pin, WKA38).
`KYVELIX_VIS_FETCH_CSS=1` fetches up to 2 same-origin sheets (512 KiB, 1.5 s)
and applies a visibility plan.

> **Corrected by WKA162 (source-pinned).** Two long-standing claims here were
> wrong and are replaced, not silently edited: the **"+335 ms / precision
> 0.68 → 0.97"** figure **does not reproduce on candidate `80322eba…`** (today wiki
> **0.85 → 0.88**, Jaccard 0.81 → 0.83, for **+235 ms**), and the scope is **not**
> "the tier-0/frozen reply only" — see *Coverage* below.

**It stays opt-in by decision, not by inertia.** Measured on candidate
`80322eba…`, flipping
the default ON pays **+387 ms summed across 13 sites / +29.8 ms per affected
page** for a **4.1 %** payoff ceiling (6.9 % at 4× the sheet bound). The cost is
concentrated: **HN pays +152 ms for 0 characters** and wiki `+47.5 %` TTE. Only
**4 of 13** sites fetch any sheet and only **2 of 13** change text. It also
leaves the worst offenders untouched — github's gap is **over the 2-sheet cap**
(its sheets are same-org on `github.githubassets.com`, admitted by WKA163) and
vercel's is SSR/JS nav boilerplate that does not
move even with all 3 sheets applied. If you want it for one host, use a per-site
override (the `vis_css=1` policy row in `docs/site-policy.md`), not a global
default.

**What it does fix** — the **pre-ready / tier-0** reply: the fetched cascade
moves `tier0_chars` (wiki 14,502 → 9,931 on the older artifact) and therefore the
sufficiency gate and the pre-ready served text; `recall` moves a little
(**unverified: no artifact/run in the tree; re-measure before quoting**). **What it does not fix** — once the deferred JS DOM has
materialised (any `document.readyState` poll, and that includes `kyvelix
scrape`), the served text is unchanged, because the text freeze only prefers
tier-0 when it is **longer** (`dispatch.rs if live_chars < st.tier0_chars`).

**Coverage — the "tier-0 reply only" qualifier is wrong in one direction.**
Sheets are currently read **before** the tier-0 verdict is produced, so
**tier-0-skipped pages pay too**: 11/13 sites answer `engine_stop_reason=tier0`,
`text_source=frozen`, `live_chars=0` in **both** arms, and wiki/HN/react/kernel
all pay the fetch while skipping page JS (WKA162 §TIER-0). The flag does **not**
disturb the tier-0 decision — lane, `stop_reason` and `text_source` are identical
A-vs-B on **13/13** sites. On a tier-0-skipped page the fetch **changes** the
frozen reply (it drops sheet-hidden text: `tools/vis-fixtures/tier0-hides.html`
16,942 → **16,820** chars); on a page that **escalates with a verdict hiding
cannot repair** the revised gate refuses the fetch, while a `block-shape` /
`unresolved:placeholder` escalation still fetches (pre-gate: **22 chars in both
arms**, **+200.8 ms**). Gating the fetch on the tier-0
verdict — **not** reordering it past extraction — is **WKA163, and it is landed**:
the verdict is decided on the unplanned DOM before the fetch, the fetch is refused
for the verdicts hiding cannot repair (`empty-text`, `text-thin:*`,
`payload-dominant`, `unresolved:selector`) and kept for `sufficient` /
`sufficient:payload` / `block-shape` / `unresolved:placeholder` /
`unresolved:marker`. `KYVELIX_VIS_FORCE=1` restores the pre-gate behaviour for a
single page the gate refused; it does not lift the sheet cap or the
complete-set rule.

**Trap: an empty value reads as ON.** `KYVELIX_VIS_FETCH_CSS=` (empty string)
is parsed as **enabled** — only `0` / `false` / `no` / `off` disable it. To be
sure it is off, **unset** it: `env -u KYVELIX_VIS_FETCH_CSS kyvelix scrape …`.

**The win is reachable through the CLI** because WKA53 made a tier-0-`skipped`
target's text authoritative (`if st.skipped || live_chars < st.tier0_chars`,
same in `Kyvelix.ready`): wiki `Main_Page` before (`6df45b06`) **10,591 /
10,591** (inert) → after (`e4ad9b8c`) **10,501 / 9,835**, and the CLI arms agree
(478 / 728 ms). Caveats that travel with it: single-run live numbers with
content drift (guardian 19,292 vs 19,411 on an earlier run), wiki absolutes not
comparable across artifacts (only the on/off pair), CLI arms agree but were not
byte-diffed.

**Complete-set-or-nothing**: a document whose whole cascade is cross-origin
(github `githubassets.com`, bbc `bbci.co.uk`) gets **no** external rules, so
the flag buys nothing there — deliberately, because a partial plan hides text
a later sheet re-shows (mdn cost 0.27 recall).

Off by default. Most operators should leave it off; it is worth a measured A/B
on a wiki/docs corpus you can score — and price the `t_first_text` cost on the
pages it touches, since skipped pages pay the fetch too.

## Concurrency, fairness and politeness

* A global semaphore (`--concurrency`) and a per-host counter (`--per-host`)
  are enforced by a central scheduler; a URL is launched only when both allow
  it **and** the host's `--delay-ms` window has elapsed.
* Hosts are serviced **round-robin**, so one host's long queue cannot starve
  the others.
* Retries happen inside the URL's slot: a retry keeps its host slot and adds
  exponential backoff (base × 2^attempt + deterministic jitter, capped by
  `--retry-max-ms`). The scheduler's `--delay-ms` applies to job starts; the
  backoff is always at least the retry base, so retries are never faster than
  the polite cadence.

## Crawl mode

`--depth 0` (the default) scrapes exactly the URLs you give it. `--depth N`
turns the run into a **crawl**: the links found on a successfully scraped,
**unblocked** page are scraped too, `N` levels deep.

```bash
# Stay on example.com, two levels deep, at most 500 pages.
kyvelix scrape https://example.com/ --depth 2 --max-pages 500 \
  --concurrency 4 --per-host 1 --delay-ms 250

# Follow only the docs tree, and only anchors marked as "next".
kyvelix scrape https://example.com/docs/ --depth 3 \
  --follow selector --follow-selector 'a.next, a[rel~=next]' \
  --same-path-prefix /docs

# Off-site crawling: allowed only through an explicit allow-list.
kyvelix scrape https://example.com/ --depth 1 --follow all \
  --allow-host '*.example.com' --allow-host 'cdn.example.net'
```

### Flags

* `--follow same-host` (the default once `--depth` is set) — only links whose
  host equals the **lineage site host**, i.e. the host of the seed this branch
  grew from. A subdomain is a *different* host.
* `--follow all` — any host, but **only** inside `--allow-host`; without at
  least one `--allow-host` the run is refused at startup, because off-site
  crawling is never implicit.
* `--follow selector` — same site rules as `same-host`, but only anchors
  matching `--follow-selector`. The selector is a comma-separated list of
  **simple** selectors (`a`, `a.next`, `.nav-link`, `#main`, `a[rel~=next]`,
  `a[href^="/docs"]`, `[target=_blank]`). Descendant combinators and
  pseudo-classes are rejected: they need the live DOM, and a tier-0 page must
  not be forced to run its own hydration just to enumerate links. The selector
  is evaluated on the anchor attributes `Kyvelix.extract` already returns.
* `--deny-host GLOB` always wins over `--allow-host`, in every mode.
  `*.example.com` matches `a.example.com`, `a.b.example.com` **and**
  `example.com`; `*` crosses dots, `?` matches one character.
* `--same-path-prefix /docs` refuses any link whose path does not start with
  the prefix (reported as `denied-host`, since it is the same host gate).
* `--no-dedupe` re-visits a URL once per distinct parent. Still bounded by
  `--depth`/`--max-pages`, but it can multiply the work; the default is on.

### Frontier semantics

* The walk is **breadth-first**: a discovered URL joins the back of its host's
  queue, so every URL already queued for that host (an earlier level) starts
  first. Levels interleave *across* hosts — that is what per-host politeness
  means — but a host never starts depth 2 while depth 1 is still queued.
* Admission happens when a page finishes, from the page's own `links[]`. A
  page that was **blocked or errored** contributes its links only as
  `blocked-parent` skips; nothing behind it is fetched.
* `--max-frontier N` caps the **queued** (discovered-but-not-started) set. When
  the cap is reached the extra links are reported as `frontier-full` and are
  not queued, so a link-heavy site cannot grow the queue without bound. Memory
  therefore scales with `--max-frontier` (each queued URL is a string plus a
  depth/parent record — a few hundred bytes), not with the size of the site.
* `--max-pages N` is a global page budget counting seeds too: once it is spent
  every remaining link is `max-pages` and the frontier drains normally (already
  admitted pages still run). Seeds beyond the budget are skipped with a
  warning on stderr.
* Politeness is unchanged and applies **per host across the whole crawl**: a
  page discovered on host A but living on host B occupies host B's
  `--per-host`/`--delay-ms` slot, never A's.

### Skip reasons

Every anchor a page carries is accounted for. A followed one appears in
`followed_links`; a refused one appears in `skipped_links` with one of:

| Reason | Meaning |
|---|---|
| `unsupported-scheme` | `mailto:`, `javascript:`, `tel:`, `data:`, `blob:`, `ftp:` … — never followed, in any mode, at any depth. |
| `unparseable` | The href cannot be turned into an absolute http(s) URL. |
| `empty` | `<a href="">` — nothing to resolve. |
| `max-depth` | The link sits deeper than `--depth`. |
| `denied-host` | The host/path gate refused it (`same-host`, `--allow-host`, `--deny-host`, `--same-path-prefix`). |
| `dedupe` | Already admitted (or it is the current page) under normalised-URL dedupe. |
| `blocked-parent` | The parent was blocked or errored: its links are recorded, never expanded. |
| `error-status-parent` | The parent returned a 4xx/5xx status and `--follow-error-status` is off: its links are recorded, never expanded. |
| `max-pages` | The global page budget is spent. |
| `frontier-full` | The `--max-frontier` queue cap is full. |

Checks run in that order-of-sentence precedence: scheme/parse → depth →
host/path → dedupe → page budget → frontier cap. So an off-site link that is
also too deep reports `max-depth`, and a duplicate beyond the budget reports
`dedupe` — the first gate that refuses it is the reason you see.

Normalisation (the dedupe key) is: resolve relative hrefs against the parent's
**final** URL, strip the fragment, drop an empty `?`, sort query parameters,
lower-case the scheme/host and drop the default port. `/a?b=2&a=1`, `/a?a=1&b=2`
and `/a?a=1&b=2#top` are therefore one page.

### Worked example

The WKA65 fixture (`crates/kyvelix/tests/wka65_crawl.rs`) is exactly this shape
— two loopback hosts, a self-linking root, a WAF page, a 404 and
`mailto:`/`javascript:`/`tel:` links — and the test asserts every count below:

```bash
$ kyvelix scrape http://127.0.0.1:8099/ --follow same-host --depth 1
{"url":"http://127.0.0.1:8099/","final_url":"http://127.0.0.1:8099/","status":200,
 "blocked":false,"reason":null,"text":"…","text_len":…,
 "depth":0,"parent_url":null,"site_host":"127.0.0.1",
 "links_found":13,"links_followed":5,
 "followed_links":["http://127.0.0.1:8099/a1","http://127.0.0.1:8099/a2",
                   "http://127.0.0.1:8099/dup?a=1&b=2",
                   "http://127.0.0.1:8099/blocked","http://127.0.0.1:8099/broken"],
 "skipped_total":8,
 "skipped_links":[{"url":"http://127.0.0.1:8099/dup?b=2&a=1","reason":"dedupe"},
                  {"url":"http://127.0.0.1:8099/a1#frag","reason":"dedupe"},
                  {"url":"mailto:ops@example.test","reason":"unsupported-scheme"},
                  {"url":"javascript:void(0)","reason":"unsupported-scheme"},
                  {"url":"tel:+1555000","reason":"unsupported-scheme"},
                  {"url":"http://127.0.0.2:8098/off1","reason":"denied-host"},
                  {"url":"http://127.0.0.2:8098/off2","reason":"denied-host"},
                  {"url":"http://denied.invalid/x","reason":"denied-host"}],
 "links_truncated":false,"error":null,"attempts":1,"proxy":null}
{"url":"http://127.0.0.1:8099/a1", …, "depth":1,
 "parent_url":"http://127.0.0.1:8099/","links_found":1,"links_followed":0,
 "skipped_links":[{"url":"http://127.0.0.1:8099/a1-next","reason":"max-depth"}], …}
{"url":"http://127.0.0.1:8099/blocked", …, "status":403,"blocked":true,
 "reason":"waf:cloudflare-challenge","depth":1,"links_found":1,"links_followed":0,
 "skipped_links":[{"url":"http://127.0.0.1:8099/wall-next","reason":"blocked-parent"}], …}
… (a2, dup, broken) …
{"summary":true,"urls":6,"ok":5,"errors":0,"blocked":1,…,
 "crawl":{"mode":"same-host","depth":1,"max_pages":0,"max_frontier":4096,
          "dedupe":true,"pages":6,"by_depth":{"0":1,"1":5},"followed":5,
          "frontier_peak":5,"skipped_by_reason":{"dedupe":2,"denied-host":3,
          "max-depth":5,"unsupported-scheme":3,"blocked-parent":1},
          "stopped":"exhausted"}}
```

`stopped` is `exhausted` (nothing left to do), `max-pages` (the budget was the
limit) or `frontier-full` (the queue cap refused links). Exit codes are
unchanged: a blocked page still exits `3`, an error `1`, clean `0`.

## External challenge solvers (WKA74)

Some pages answer with an **interactive/managed WAF challenge** instead of
content: the CLI names those `waf:cloudflare-challenge`, `waf:datadome`,
`waf:px`, `waf:akamai`, `waf:aws-waf`, `waf:imperva`, `waf:alibaba-x5sec`, or
`silent-block:200-empty`. A headless engine cannot clear an interactive
challenge by itself, so `kyvelix scrape` can hand **those URLs only** to an
**external, free/open-source solver the operator runs** and then retry with what
the solver produced.

Nothing is bundled and nothing is downloaded here: the engine only speaks the
interfaces below, so it works with whichever solver you choose to run. The
documented, tested path is `--solver-cmd` with a small **Camoucat adapter** (see
below); `--solver-url` is kept for compatibility with FlareSolverr-shaped
services. Default **OFF** — with no solver flag the JSONL, the exit codes and
the retry policy are exactly as documented above.

### Which free backend actually works (measured, WKA75)

`kyvelix`'s own Chromium identity already handles the surfaces WKA43/WKA52
measured (nowsecure, Akamai), so the only question a solver answers is the
**Cloudflare managed challenge** (`waf:cloudflare-challenge`) and friends. A
measured evaluation of the free candidates (`wka75-solver-eval.md`) gives one
answer:

| Backend | CF managed (`www.npmjs.com`) | Licence | Verdict |
|---|---|---|---|
| **Camoucat** (formerly **Camoufox** — patched Firefox) | **5/6** — 200 + 1,256 chars, headless, ~3.5 s to DCL | **MPL-2.0** | **recommended** |
| Playwright + real Chrome (control) | 0/3 (403 `Just a moment…`, never recovers) | Apache-2.0 | baseline only |
| Patchright | 0/3 | Apache-2.0 | no |
| undetected-chromedriver | 0/3 | GPL-3.0 ⚠ | no |
| nodriver | 0/4 | AGPL-3.0 ⚠ | no |
| FlareSolverr | not launchable here without Docker; Chromium-based | MIT | no |

Read that table the right way:

* **Every Chromium-based solver scored 0/13 on the managed challenge** — a fresh
  Chrome profile is challenged and never recovers, so a Chromium solver that also
  gets 403 has added nothing. That includes FlareSolverr, which drives
  undetected-chromedriver over Chromium (and needs Docker on this host).
* Camoucat wins by **not being challenged at all**: its own self-consistent
  Firefox fingerprint (UA/TLS/antidetect surface) mostly skips the interstitial,
  so there is no JS solve to observe. The one arm that *was* challenged did not
  recover in 30 s — hence **one retry** in this CLI's flow.
* **DataDome remains unsolved by every candidate** (etsy/leboncoin: 403,
  0 chars). Do not expect content there; those URLs stay `blocked` with
  `waf:datadome`.
* Solver success is **probabilistic and IP-sensitive**, not an engine property:
  one measured session delivered npmjs content on its first arm and then had the
  challenge served *to the solver* on 4 consecutive arms minutes later (same
  code). A challenged solver answer is reported honestly (`blocked:true`,
  `challenge_after` set, `solver_error:"solver html was still classified as a
  challenge"`, exit `3`) and the CLI never re-solves by itself.
* Cost to plan for: **~10 s per solve** (3.5 s to DCL + Firefox launch), a
  **one-time ~1.34 GB download** (~2.5 GB unpacked browser cache) and a separate
  venv — all outside this engine. That is why the solver is driven as a
  **separate process** (below): MPL-2.0 code and the 2.5 GB cache never enter
  the engine tree, and the engine never links it.

### Interfaces

**1. Generic subprocess hook — `--solver-cmd <program>` (the documented path)**

The program is executed as `<program> <url>` (a single executable path — use a
wrapper script for arguments) with a clean `stdin` and must print **one JSON
object** on stdout:

```text
{"status":200,"html":"<html>…</html>",
 "cookies":[{"name":"cf_clearance","value":"…"}],"user_agent":"Mozilla/5.0 …"}
```

`text` is accepted instead of `html` (an adapter that returns extracted text);
a `Cookie`-header string (`"a=1; b=2"`) is accepted as `cookies`. This is the
**Camoucat adapter** shape: a small script in the solver's own venv (Camoucat is
Python, MPL-2.0) that launches the patched-Firefox profile, loads the URL, and
prints `{status, html, cookies, user_agent}` — you install and own it; this repo
neither vendors nor downloads it.

```python
#!/usr/bin/env python3           # camoucat-adapter  (operator-installed, own venv)
# Sketch: adjust to the launcher version you install (Camoucat evolves).
# camoucat fetch            # once: ~1.34 GB download, ~2.5 GB cache
import json, sys
from camoucat.sync_api import Camoufox          # Camoucat's Firefox launcher
url = sys.argv[1]
with Camoufox(headless=True) as browser:
    page = browser.new_page()
    resp = page.goto(url, wait_until="domcontentloaded", timeout=30_000)
    print(json.dumps({
        "status": resp.status if resp else 0,
        "html": page.content(),
        "cookies": [{"name": c["name"], "value": c["value"]}
                    for c in page.context.cookies()],
        "user_agent": page.evaluate("navigator.userAgent"),
    }))
```

It owns a fresh session/process group, so a `--solver-timeout-ms` expiry kills
the whole tree, and a non-zero exit (or non-JSON stdout) is a clean failure.
`--solver-send-session` passes the operator's session cookies to it as
`KYVELIX_SOLVER_SESSION={"cookies":[…]}`.

**2. FlareSolverr-compatible JSON API — `--solver-url <http(s) endpoint>`**

The same integration also accepts the de-facto HTTP contract many open-source
solvers expose, so an operator who already runs such a service needs no adapter:

```text
POST <endpoint>
{"cmd":"request.get","url":"<the challenged URL>","maxTimeout":<--solver-timeout-ms>}
→ {"status":"ok","message":"…","version":"<solver identity>",
   "solution":{"url":…,"status":200,"headers":{…},
               "cookies":[{"name":…,"value":…,"domain":…,"path":…,…}],
               "userAgent":"…","response":"<html>"}}
```

`cookies` may also be a `Cookie`-header string (`"a=1; b=2"`); `userAgent` also
accepts the `user_agent` spelling; `html` is accepted as an alias of `response`
(useful for solvers that answer the bare object). A `{"status":"error"}` or
`{"error":…}` envelope is a clean failure, never a capture.

### Flow (per challenged URL): two lanes

1. **One solver call** for that URL.
2. **Lane decision, before any retry** — browser family. A cookie is only
   meaningful inside the fingerprint that minted it. The solver's family comes
   from an explicit `solver_family` or from its `user_agent` (`Firefox`/`Gecko`
   vs `Chrome`/`Chromium`), and is compared with our engine's identity
   (`chrome*` personas ⇒ Chrome, `firefox-linux` ⇒ Firefox):
   * **mismatch** (the Camoucat case) ⇒ the cookie retry is **skipped**, because
     it cannot succeed, and we go straight to the solver's `html`. Recorded as
     `solver_retry_skipped:"family-mismatch"` with `solver_retry_ms:0`.
   * **match or unknown** ⇒ **retry in our own engine** with the solver's
     cookies in the session jar (`Network.setCookies`, after the
     `--session-dir` restore so the solver's win) and its `user_agent`
     (`Emulation.setUserAgentOverride`) when it reported one. A clean capture
     wins outright.
3. The retry is **bounded by `--solver-retry-timeout-ms` (8 s)**, never by the
   per-URL wall: a challenge that does not clear in a few seconds usually will
   not clear at all, and the content is already in hand. Its cost is reported as
   `solver_retry_ms` whether it succeeds, fails or times out.
4. If the retry is **still a challenge** (or was skipped), load the solver's
   `html` into our own engine with `Page.setDocumentContent` and extract it
   through the *same* `Kyvelix.ready` + `Kyvelix.extract` pipeline — provenance
   `solver:html`.
5. Otherwise the **original block stands, unchanged**, with its original
   `reason` and `blocked:true`.

**Measured cost (WKA82) and the family check (WKA84).** On `www.npmjs.com`
(Cloudflare managed) the solver delivered 1,259 chars every time, but the
cross-family cookie retry used to run to the whole per-attempt wall
(`--timeout-ms` + 5 s = **35 s** at the default 30 s, **105 s** at 120 s) before
falling back: **~48.6 s wall per URL** for content that was available in ~10 s
(WKA82 §4.4, `solver_error:"attempt exceeded 35000 ms"`). The family check
(step 2) exists so that retry is not run at all for a cross-family solver, which
by subtraction leaves solver (~9–13 s) + one `html` extraction ⇒ **~11 s, and
≤15 s** expected.

**Measured post-fix** (`wka84-report.md`, artifact `9177aaf8` / engine
`7cd3f29c`, and `fe71975d` / engine `a351a385`): a delivering arm —
`www.npmjs.com` `403` / `waf:cloudflare-challenge` → `200` / **1,259 chars** /
`solver_used:"html"` / `solver_retry_skipped:"family-mismatch"` /
`solver_retry_ms:0` / `challenge_after:null` — took **10.5 s wall** (solver
9,661 ms), and the engine work *after* the solver returned was **0.78–1.27 s**
on every solver arm measured (6 arms), against **35 s** of stall before. Arms where the
solver itself was challenged cost the solver's own 10.9–15.9 s and then reported
`blocked:true` honestly (`challenge_after:"waf:cloudflare-challenge"`,
`solver_error:"solver html was still classified as a challenge"`, exit `3`) —
still no stall. Solver success is probabilistic and IP-sensitive (one session:
first arm delivered content, 4 arms minutes later were challenged by Cloudflare
*at the solver*), so `solver_retry_skipped:"family-mismatch"` on your own build
is the proof the skip happened; the wall reduction does not depend on the
solver winning.

A solver is **never** consulted for a non-challenge: `http-status-403`,
`challenge-dom`, `captcha-dom`, `title-keyword:*`, `text-keyword:*` and plain
content pages take the normal path.

With Camoucat the expected provenance is `solver:html`: its win is a *different*
fingerprint (patched Firefox), so the bot-management cookies it earns
(`__cf_bm`, `_cfuvid`) do not satisfy our Chromium engine — the retry is
**skipped** as `family-mismatch` rather than run and timed out, and the
solver's own document is extracted. Measured end-to-end on the real challenge
(WKA82, artifact `497df76f`, CLI path): `www.npmjs.com` `403` /
`waf:cloudflare-challenge` / 260 chars → `200` / **1,259 chars** /
`solver_used:"html"` / `cookies_imported:2` (that build predates the family
check) / `challenge_after:null`, `solver_ms` **8,662 / 9,206 / 10,588** (mean
9,485, σ 811), **3/3 resolved**. Camoucat failed 1 of 6 arms in WKA75, so an
occasional second challenge is expected, not a bug.

### Provenance fields (only when a solver is configured)

| Field | Type | Meaning |
|---|---|---|
| `solver_used` | string | `none` (not used), `api` (cookie retry after `--solver-url`), `cmd` (cookie retry after `--solver-cmd`), `html` (text came from the solver's own `html`). |
| `solver_ms` | number | Wall time of the solver call — **~10 s** for a Camoucat solve. It is also inside that record's `elapsed_ms`: a slow solver is never free, just attributed. |
| `cookies_imported` | number | Cookies the retry actually imported. |
| `challenge_before` | string? | The challenge reason seen before solving (`null` if the URL was not a challenge). |
| `challenge_after` | string? | The reason the post-solver engine run still saw (`null` when it produced content). |
| `solver_error` | string? | Why the solver path produced no content (transport, timeout, still blocked, …). |
| `solver_identity` | string? | The solver's self-reported version, when it sent one. |
| `solver_retry_skipped` | string? | Why the post-solve retry was not run — `family-mismatch` when the solver's browser family cannot satisfy our engine (null when the retry ran). |
| `solver_retry_ms` | number | Wall time of the bounded retry (`0` when skipped; ≤ `--solver-retry-timeout-ms`). |

The summary line gains a `solver` object: `calls`, `challenges`, `resolved`
(challenges that became content), `success_rate` (`resolved / challenges`),
`by_provenance`, the cost — `solver_ms_total`, `p50_solver_ms`,
`max_solver_ms` — and the retry picture: `retries_skipped` (cross-family skips)
and `p50_retry_ms` (median cost of the retries that did run). Both blocks are absent on an unsolved run, so its output is
byte-identical to a pre-WKA74 run.

`--solver-timeout-ms` (default 60 s) bounds a single solve and is **separate**
from `--timeout-ms` (the per-URL *engine* deadline): a 10 s solve does not eat
the engine's 30 s budget, it adds to the URL's `elapsed_ms` and shows up in
`solver_ms`/`max_solver_ms`.

### Safety limits

* `--solver-max` is a **run-wide** budget (default 10): once it is spent, a
  challenge keeps today's behaviour (`blocked:true` + its reason).
* `--solver-timeout-ms` bounds every call (default 60 s — enough for the ~10 s
  Camoucat solve plus launch jitter); the command hook is killed with its
  process group, the HTTP client aborts the request.
* The operator's session cookies are **never** sent to the solver unless
  `--solver-send-session` is given, and no credentials of any kind are read from
  the environment. Solver cookies live in the solver's own profile and are only
  replayed into that one engine run.
* A solver reply is untrusted: cookies are capped at 200, its `html` at 8 MiB.
* The solver's identity/version is logged **once** per run to stderr
  (`[solver] … kind=… identity=…`).
* The solver runs **out of process** with its own budget: if it hangs, only that
  URL waits, and the cost is reported (`solver_ms`, `max_solver_ms`).
* The post-solve retry can never exceed `--solver-retry-timeout-ms` (8 s), and a
  cross-family retry is skipped outright — a solver can therefore not stretch a
  URL to the per-URL wall.

```bash
# The recommended path: a Camoucat adapter in its own venv (~10 s per solve).
# Output below is an ILLUSTRATIVE composite: the measured arms (WKA82) predate
# the family check, so they report solver_used:"html" with cookies_imported:2
# and no solver_retry_* keys; this shape is what the shipped flow emits.
kyvelix scrape --urls-file waf-urls.txt --concurrency 2 \
  --solver-cmd /opt/camoucat-adapter/camoucat-adapter \
  --solver-max 5 --solver-timeout-ms 60000
{"url":"https://www.npmjs.com/","final_url":"https://www.npmjs.com/",
 "status":200,"blocked":false,"reason":null,"text":"npm | Home …","text_len":1259,
 "solver_used":"html","solver_ms":9485.4,"cookies_imported":0,
 "solver_retry_skipped":"family-mismatch","solver_retry_ms":0.0,
 "challenge_before":"waf:cloudflare-challenge","challenge_after":null,
 "solver_error":null,"solver_identity":"camoucat/0.5.12", …}   # wall ≈ 11 s
{"url":"https://www.etsy.com/","…","blocked":true,"reason":"waf:datadome",
 "solver_used":"none","solver_ms":9800.1,
 "solver_retry_skipped":"family-mismatch","solver_retry_ms":0.0,
 "challenge_before":"waf:datadome","challenge_after":null,
 "solver_error":"solver html was still classified as a challenge", …}
{"summary":true,…,"solver":{"calls":2,"challenges":2,"resolved":1,
 "success_rate":0.5,"by_provenance":{"html":1,"none":1},
 "solver_ms_total":19285.5,"p50_solver_ms":9800.1,"max_solver_ms":9800.1,
 "retries_skipped":2,"p50_retry_ms":0.0}}
```

Two honest notes. **The `html` lane is the one that delivers for a Firefox-family
solver** — Camoucat's win is a *different* fingerprint, and it emits bot
-management cookies (`__cf_bm`, `_cfuvid`), not `cf_clearance`, so a Chrome
-identity retry could never pass; that is why the retry is now skipped rather
than run and timed out. And the second record is the honest DataDome outcome: a
solver call was spent, the page is still blocked, and the run exits `3` — the CLI
never claims content it does not have.

## Retries

* Retried: transport failures (spawn/connect/navigate), per-URL timeouts,
  HTTP **429** and **5xx**.
* Never retried: **403** and **404** (a refusal or a missing page is not a
  transient failure) — except 403 under `--proxy-on-block`, which is the
  documented anti-block rotation path.
* A `Retry-After` hint, when the engine exposes it, is honoured as a lower
  bound on the sleep (capped at 60 s).
* `attempts` in the record is the authoritative count.
* With a **solver** configured there is one extra, *bounded* retry per
  challenged URL: the post-solve engine retry is capped by
  `--solver-retry-timeout-ms` (8 s) and skipped outright on a browser-family
  mismatch, so it can never stretch a URL to the per-URL wall (see [the two
  lanes](#flow-per-challenged-url-two-lanes)). That retry is reported as
  `solver_retry_ms`, not as `attempts`.

## Proxies

* `--proxy`/`--proxy-file` assign one proxy per **attempt**, round-robin across
  the whole run (`--proxy` may be repeated).
* `--proxy-on-block` starts **direct** and only rotates a proxy in when the
  capture is classified as blocked (403/429/451/503, challenge, captcha, WAF
  interstitial) and retries remain.
* Each attempt's proxy is passed to its child engine as `--proxy <url>`. The
  engine binary is per-attempt, so a rotation is a fresh browser + a fresh
  connection pool — no cross-proxy connection reuse.
* **The request really tunnels** (WKA41). `crates/cdp/src/proxy_wire.rs`
  resolves `--proxy` / `--proxy-server` / `KYVELIX_PROXY` once and applies it to
  the browser context, the document fetch, frame documents, the subresource
  pool and the opt-in visibility-sheet fetch; the subresource pool key gains a
  proxy tag only when proxied. Measured on a logging proxy: `https://example.com/`
  → **`CONNECT example.com:443`** then TLS-in-TLS to the origin (status 200,
  text 917 — identical to the direct run), and `https://github.com/` →
  `CONNECT github.com:443` **plus `CONNECT github.githubassets.com:443` ×4**
  (CDN subresources tunnel too; text 6,464). With two proxies and two URLs at
  `--concurrency 1`, URL 1 logged on proxy A and URL 2 on proxy B.
  `--proxy-on-block` was measured with a 403 fixture: **`attempts:2`,
  `proxy_rotations:1`**, first attempt direct (origin log `GET /block403` →
  403), the retry through the proxy (proxy log `GET http://…/block403`), final
  `blocked:true`, `reason:http-status-403`, `proxy:A`.
* **Default is byte-identical.** With no proxy flag/env, `proxy_wire` is inert,
  the pool key is the historical identity, no client is touched and both proxy
  logs stay at 0 bytes.
* **Documented bypass paths** (by design, not leaks of a request): raw-TCP
  `http_fetch_once` (used by WPT fixtures) and `spawn_preconnect_cached` (DNS/
  TCP warm-up only — no request bytes) do **not** go through the proxy; and the
  per-context `Target.createBrowserContext { proxyServer }` override is not
  wired (single-context engine). Rotation per child is the supported path.
* Caveats on the WKA41 evidence: it was proven on its own build
  (`fa0fa03f`, build+repro green) and the cdp test suite was not re-run in that
  wave; the change is additive and behind `proxy == None`.

## Sessions

`--session-dir DIR` persists **the whole per-host browser session**, not just
cookies (WKA42 closes the earlier cookie-only version):

| surface | where | how |
|---|---|---|
| cookies | `DIR/<host>.cookies.json` (atomic tmp+rename) | `Network.getAllCookies` after extraction, `Network.setCookies` before the next navigation |
| `localStorage` | `DIR/<host>/storage/<origin>.json` | child gets `KYVELIX_STORAGE_DIR=<session-dir>/<host>/storage`; `stor::LocalStorage` writes there and the next run's engine loads it at boot |
| `sessionStorage` | `DIR/<host>.session_storage.json` | captured/restored over CDP `DOMStorage` (`isLocalStorage:false`), **restored before `Page.navigate`** so page scripts see it at load |
| IndexedDB | the same root (`stor::idb`, `JsonFileIdbStore`) | a CLI `indexedDB` bridge seeds the store, fires `kyvelix-idb-ready` and flushes writes back |

* The child's `--profile-dir` is pointed at `DIR/<host>` only so an
  engine-side `<profile-dir>/backend-map.json` (the per-origin JS backend map)
  has a home if one is placed there — it is **not** what makes the session
  durable. Nothing the engine writes on its own lands in that directory and
  page cookies are never persisted through it: WKA145 §6.2 restarted an engine
  on the same `--profile-dir` and got **0 cookies restored** with the directory
  left **empty**. Durability comes from `KYVELIX_STORAGE_DIR` for the `stor`
  surfaces above and from the CLI's own atomic files
  (`<host>.cookies.json`, `<host>.session_storage.json`) for cookies and
  `sessionStorage`, so a bare `--profile-dir` given to the engine is not a
  session store at all. Operators who want a durable session use
  `--session-dir` (the engine logs a startup warning when it is started with
  `--profile-dir` and no `KYVELIX_STORAGE_DIR`).
* `--reset-session` deletes the tree before the run.
* Proof is a three-process CI test (`tests/wka42_session_persist.rs`): run 1
  writes `ls=from-r1;ss=ss-r1` + `idb=wrote`; run 2 (fresh process) reads
  `ls=from-r1;ss=ss-r1` and `idb={"n":42}` **at load time**; run 3 with
  `--reset-session` reads `null` for both and re-writes `idb=wrote`.
* Limits to state: the **page-JS `indexedDB` object is still a presence stub**
  (CDP `IndexedDB.*` is read-only — that is why the CLI bridge exists); the
  session is per-host **files on disk**, not one portable archive; and
  durability across 200 persistent URLs costs the same RSS as reset
  (**~33 MB peak either way**, WKA54) with one known completeness nit — 1 of
  200 cookies (`c171`) was not persisted in that arm (cdp/kyvelix).

## Metrics file

`--metrics-file run.json` writes one JSON document with the same `summary`
object plus a `results` array of the per-URL records **without** the `text`
body (so the file stays small). Use it for dashboards/alerting; stdout remains
the streaming contract.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Every URL produced a capture and none was classified as blocked. |
| `1` | At least one URL ended in an error (transport/timeout) after retries. |
| `2` | Usage/configuration error (also clap's parse-error code). |
| `3` | Every URL was captured, but at least one was classified as blocked. |

A blocked page is still a successful scrape (it has `text`/`status`); code 3
lets a batch pipeline treat it as "needs a proxy / needs attention" without
losing the data.

Exit codes do **not** change for crawl or solver runs: a crawl that ends on
`stopped:"max-pages"` still exits 0 if nothing blocked; a URL that a solver
could not clear still exits **3** with its original `reason` (WKA82's etsy arm:
`403`, `waf:datadome`, `solver_used:"none"`, `success_rate 0.0`). So "3" means
"the page answered with a block", never "the run failed" — read `reason` and
`solver_*` to see whether a solver was tried.

## Worked example

Run against three real sites (release artifact `b71a1fda`, extraction mode:
`--js-backend auto` resolves to QuickJS per W408A):

```bash
$ kyvelix scrape https://example.com/ https://news.ycombinator.com/ \
      https://en.wikipedia.org/wiki/Web_scraping \
      --concurrency 2 --per-host 1 --delay-ms 300 --timeout-ms 30000 \
      --session-dir /tmp/kyvelix-sessions --metrics-file run.json
{"url":"https://example.com/","final_url":"https://example.com/","status":200,
 "blocked":false,"reason":null,
 "text":"This domain is for use in documentation examples without needing permission. …",
 "text_len":917,"payload_text":false,"json":null,"t_first_text_ms":75.676,
 "elapsed_ms":962.493,"engine":"quickjs","engine_reason":"auto-selected",
 "error":null,"attempts":1,"proxy":null}
{"url":"https://news.ycombinator.com/","final_url":"https://news.ycombinator.com/",
 "status":0,"blocked":false,"reason":null,
 "text":"\tHacker Newsnew | past | comments | ask | show | jobs | submit\tlogin …",
 "text_len":4017,"payload_text":false,"json":null,"t_first_text_ms":636.17,
 "elapsed_ms":1590.78,"engine":"quickjs",
 "engine_reason":"tier-0 text-first (no JS executed)","error":null,
 "attempts":1,"proxy":null}
{"url":"https://en.wikipedia.org/wiki/Web_scraping", …,"text_len":28851,
 "t_first_text_ms":893.019,"elapsed_ms":1756.984,
 "engine_reason":"tier-0 text-first (no JS executed)", …}
{"summary":true,"urls":3,"ok":3,"errors":0,"blocked":0,
 "by_status":{"0":2,"200":1},"by_block_class":{},"text_bytes":34232,
 "p50_t_first_text_ms":636.17,"p95_t_first_text_ms":893.019,"retries":0,
 "proxy_rotations":0,"peak_rss_mb":42.129,"elapsed_ms":2720.996}
$ echo $?
0
```

Notes on this output:

* `status: 0` on the HN/Wikipedia records is **pre-WKA42 output** (this example
  was captured on `b71a1fda`): the CLI's old 150 ms quiet window missed the
  main-document response on slow h2 documents. On a current build the same
  tier-0 skip reports its **real** status, and `0` means no document response
  at all (paired with `error`, exit 1). The example is kept because the text
  lengths and `t_first_text_ms` values are still the ones being compared;
  `status` is the only field in it that changed.
* `t_first_text_ms` is the engine's own navigation-start → text time; the
  larger `elapsed_ms` includes the fresh child engine's spawn/teardown and the
  CDP round trips, which is the cost of per-URL isolation.
* `text_len` is characters; the summary's `text_bytes` is UTF-8 bytes.

An unreachable host is a retryable transport error, not an empty success
(here with two proxies, so the retries also demonstrate rotation):

```bash
$ kyvelix scrape https://nonexistent.invalid/ --retries 2 --retry-base-ms 50 \
      --proxy http://127.0.0.1:9 --proxy http://127.0.0.1:10
{"url":"https://nonexistent.invalid/","final_url":"https://nonexistent.invalid/",
 "status":0,"blocked":false,"text":"","text_len":0,
 "error":"no document captured (final_url=about:blank)",
 "attempts":3,"proxy":"http://127.0.0.1:9", …}
{"summary":true,"urls":1,"ok":0,"errors":1,"retries":2,"proxy_rotations":2, …}
$ echo $?
1
```

## Where each claim in this document comes from

Every number above is traceable to a report that exists on disk under
`/mnt/sharedata/worktrack/`. If a figure is not in this table, it is not
sourced and must not be quoted.

| claim | report |
|---|---|
| JSONL/summary/exit-code contract, worked example (`b71a1fda`) | `wka39-report.md` |
| `status` is the real document status; `silent-block`, WAF reasons, session surfaces, `/json/version` UA | `wka42-report.md` |
| 7 WAF vendors, telemetry discipline, thin-page rule | `wka43-report.md` |
| Alibaba `x5sec`, `silent-block:200-empty` rule, post-deadline timing | `wka60-report.md` |
| proxy tunnelling (CONNECT/TLS-in-TLS), rotation, `--proxy-on-block` proof, bypass paths | `wka41-report.md` |
| 1,000-URL durability (2×1,000, plateau 24–30 MB light / 45–48 MB heavy per engine, 0 errors, exact block classes, session RSS parity, 1/200 cookie nit) | `wka54-report.md`, `wka54-durability.md` |
| crawl flags, frontier, skip reasons, `stopped`, fixture counts | `wka65-report.md` |
| solver flags, contracts, flow, provenance fields, safety limits | `wka74-report.md` |
| which free solver passes the CF managed challenge (Camoucat 5/6; Chromium stacks 0/13; DataDome unsolved) | `wka75-solver-eval.md` |
| Camoucat adapter contract + install cost (2.9 GB, ~10 s/solve) | `wka76-solver-proof.md` |
| CLI solver path end-to-end (403→1,259 chars, `solver:html`, 3/3, cost defect 48.6 s) | `wka82-solver-cli-proof.md`, `wka82-report.md` |
| reveal-clicks bounds, phrase/deny rules, measured gains, never-loses-text rule | `wka77-report.md` |
| `KYVELIX_VIS_FETCH_CSS` scope (opt-in by decision, +235 ms / 0.85→0.88 on the pin, empty value reads ON, skipped pages pay) | `wka162-report.md`, `wka162-vis-css-tradeoff.md`; ruling `wka59-report.md`; **+335 ms / 0.68→0.97 is WITHDRAWN** (`wka162-report.md` §CORRECTION); CLI-path win `wka53-report.md` |
| ~~14,502 → 9,931 chars, precision 0.68 → 0.97~~ **WITHDRAWN as a current figure** — retained only as the pre-ready reading on older artifacts `a41fcbad`/`47178e3e` | `wka36-report.md` (measurement), `wka59-report.md` (scope ruling); corrected WKA162 |

Known gaps in the doc's own sourcing, stated rather than papered over:

* **`wka84` has no report on disk.** The cross-family retry skip is in the
  source and in this document, so the *behaviour* is implemented, but the
  post-fix wall time (`~11 s`) is a projection from WKA82's components, not a
  measurement.
* The WKA41 proxy change was proven on its own build; the cdp test suite was
  not re-run in that wave (build+repro green only).
* WKA54's numbers are scoped to artifact `47178e3e` (host load ~27), because
  the documented `2a7f19be` pin ships `scrape` only as the benchmark binary.
