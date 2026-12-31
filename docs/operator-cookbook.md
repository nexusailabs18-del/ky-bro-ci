# Operator cookbook — `kyvelix scrape` in production

Task recipes for the text scraper, each with the numbers that were actually
measured. The reference material is elsewhere; this page is what you run.

*WKA165 (2026-12-27, docs only): §7 and the §9/§10 rows were corrected — the
`KYVELIX_VIS_FETCH_CSS` "+335 ms / 0.68 → 0.97" pair does not reproduce on
candidate `80322eba…` (0.85 → 0.88 for +235 ms), skipped pages pay too, an empty
value reads as ON, and the text-parity "vercel 3.24× / Jaccard 0.848" reading was
a reference artefact. Corrected by WKA158/WKA160/WKA161/WKA162/WKA164.*

| you want to | read |
|---|---|
| every flag, every JSONL field, exit codes | `docs/scrape-cli.md` |
| what the pipeline does and its knobs | `docs/text-scraper.md` |
| per-site policy (28 sites, class → action) | `docs/site-policy.md` |
| platform support | `docs/compat-matrix.md` |
| reproducible build / checksums | `docs/reproducible-builds.md` |

**How to read this page.** Every figure names the report that produced it
(`/mnt/sharedata/worktrack/wka*.md`). Where a capability is **default OFF** it is
called out in bold — nothing here is on unless you turn it on. Where a number is
a **projection** rather than a measurement, it says so. Do not quote a figure
that is not in §10.

---

## 0. First: which artifact are you running?

Two facts decide everything else:

1. The last **full-test-green** pin is `2a7f19be` (engine
   `8b8eba08…b0be355a`, 25,851,112 B, 6 bins, CI 21/21) — and it **predates
   the pivot waves**: it ships the `kyvelix-scrape` W375A benchmark binary, not
   the production `scrape` subcommand, so most of this cookbook cannot run on
   it (WKA54 §1, WKA59 §1).
2. Newer artifacts exist; **none is an accepted pin**. The most recent attempt
   (`WKA83`: commit `31e6c59b…`, engine `731855fe…`, 27,456,360 B, **7 bins**,
   `SHA256SUMS` 8/8 OK, repro 7/7 byte-identical) is explicitly
   **"ACCEPTANCE-READY: NO"**: `verify [2]` (fingerprint) fails **3/6** in the
   default configuration — all three JSC arms die at world 1 with
   `InternalError: Execution interrupted` — A/B-proven to the WKA81 jsrt change,
   and the only passing knob (`KYVELIX_JSC_PRELUDE_SOURCE_INSTALL=1`) brings back
   a **+66 % JSC soak regression** (WKA83 §4–§5).

So: **pick an artifact, verify it (§8), then run the recipes.** Anything you
measure is scoped to the artifact you measured — say which one.

Guard every batch so a runaway child cannot take the host:

```bash
systemd-run --user --scope -p MemoryMax=4G -p MemorySwapMax=0 -- \
  kyvelix scrape --urls-file urls.txt --concurrency 4 --per-host 1 \
                 --metrics-file run.json
```

That is the shape every measurement below used (one 4 GB scope, child engines
inside it).

---

## 1. Scrape 1,000 URLs durably

**Goal:** a large batch that does not leak memory, fds, threads or children, and
whose text is stable run to run.

```bash
kyvelix scrape --urls-file urls-1000.txt \
  --concurrency 4 --per-host 2 --delay-ms 0 \
  --metrics-file run-a4.json
```

Measured (WKA54, artifact `47178e3e`, host load ~27 — **absolute times inflated,
RSS and classification load-robust**). Corpus: 8 page shapes × 25 ids × 5 reps,
spread over 8 loopback aliases so `--per-host 2` leaves real concurrency:
static, SSR `__NEXT_DATA__`, JSON-LD, same-origin iframe, 300 KB inline script,
403-challenge, 400 ms-TTFB slow, 302→302→200 redirect.

| arm | URLs | ok | blocked | errors | retries | wall | p50 / p95 `t_first_text` | text bytes |
|---|---|---|---|---|---|---|---|---|
| conc 4 | 1,000 | 875 | 125 | **0** | 3 | 1,073 s | 72.0 / 467.1 ms | 659,375 |
| conc 8 | 1,000 | 875 | 125 | **0** | 2 | 705 s | 87.7 / 543.8 ms | 659,375 |

What "durable" was tested as, and what held:

* **Classification is exact, not approximate.** `by_status {200:875, 403:125}`,
  `by_block_class {http-status-403:125}` in both arms; SSR/JSON-LD pages →
  `payload_text` 125/125; iframe pages merged 1,279–1,280 chars; the 300 KB
  script page escalated (135–136 chars); the 400 ms page's 200 pulled `p95` up;
  every redirect ended 200. Exit **3** in both arms — correct, blocked pages
  are present and still carry text.
* **Memory plateaus, per engine.** Peak whole-tree RSS 485.7 MB (conc 4) /
  910.4 MB (conc 8), never near the 4 GB cap. Normalised per live engine, flat
  across all 1,000 URLs: **light 24–30 MB, heavy 45–48 MB** (the "heavy" half
  is the 300 KB-script page). The raw slope is +1.0 / +1.3 MB per 100 URLs; the
  positive tail slope (+7.5 / +8.7) is the 200-URL corpus sawtooth, not
  retention (WKA54 §3).
* **No fd/thread accumulation.** Thread slope −0.05 / −0.36 per 100, fd slope
  −0.12 / −0.29 per 100; both return to baseline. Children peak at exactly
  `concurrency + 1` processes and drop to 2 at teardown; a post-run `/proc`
  scan found **no orphaned engine child** (WKA54 §4).
* **Text is deterministic.** All 5 repeats of each of the 200 unique URLs had
  identical text sha256 and identical `text_len` (`text_drift_urls = 0`), and
  the conc-4 vs conc-8 runs differed on **0** of 200 URLs (same 659,375 B).
  Same URL ⇒ same text, across runs and concurrency (WKA54 §5).
* **Retries were transient, not a storm:** 3 (all on `static`) and 2
  (`bigscript`, `redirect`) under load 27, all resolved, 0 transport errors.

Operational notes:

* One nit is open and attributable, not a leak: in a 200-URL persistent-session
  arm **1 of 200 cookies (`c171`) was not persisted** (cdp/kyvelix session-export
  completeness). Bounded count, bounded file.
* If a run attaches to the wrong engine, check your wrapper preserved argv —
  WKA54's first launcher dropped the `scrape` subcommand and the binary fell
  back to attaching to another wave's `kyvelix serve` on `:9222`. Use
  `bash -c '… exec "$@"' _ …` style wrappers.

---

## 2. Crawl a section politely

**Goal:** enumerate a section of a site without hammering it and without
growing memory with the size of the site.

```bash
# Two levels, at most 500 pages, one request per host at a time.
kyvelix scrape https://example.com/docs/ --depth 2 --max-pages 500 \
  --follow same-host --same-path-prefix /docs \
  --concurrency 4 --per-host 1 --delay-ms 250 --max-frontier 4096

# Only anchors that mean "next" (simple CSS — see the pitfall below).
kyvelix scrape https://example.com/docs/ --depth 3 \
  --follow selector --follow-selector 'a.next, a[rel~=next]' \
  --same-path-prefix /docs

# Off-site crawling exists only through an explicit allow-list.
kyvelix scrape https://example.com/ --depth 1 --follow all \
  --allow-host '*.example.com' --allow-host 'cdn.example.net'
```

Measured on the WKA65 fixture (two loopback hosts, 20-page graph, mixed
same-host / off-host / blocked / 404 / `mailto:` / `javascript:` / `tel:` links):

| arm | records | what it proves |
|---|---|---|
| `--depth 1` | **6** (1×d0, 5×d1) | root `links_found 13 / followed 5`; skipped: dedupe 2, scheme 3, denied 3, max-depth 5. The WAF page is `blocked:true waf:cloudflare-challenge`, `/wall-next` behind it is `blocked-parent` and **never fetched**; `/dup` and `/a1` fetched once each; exit **3**. |
| `--follow all` + allow-list | **8** (7 followed) | `denied.invalid` → 1 `denied-host`; off-host pages served on host B; **per-host in-flight max 1/1 with the two hosts overlapping** — the limit is per host, not global. |
| `--max-pages 4` | **4**, `stopped:"max-pages"` | 5 links budget-refused, `/blocked` `/broken` `/a1-next` never fetched, exit **0**. |

Pitfalls that cost real time:

* `--follow all` **without** `--allow-host` is refused at startup — off-site
  crawling is never implicit. `--follow` without `--depth ≥ 1` is refused too.
* `--follow selector` takes **simple** selectors only (`a.next`, `.nav-link`,
  `a[rel~=next]`). Combinators and pseudo-classes are rejected on purpose: they
  need the live DOM, and a tier-0 page must not be forced to run its own
  hydration just to list links.
* `--deny-host` wins over `--allow-host` in every mode; `*.example.com` matches
  `example.com` itself as well as subdomains.
* `--max-frontier` bounds **memory** (each queued URL is a string + depth/parent
  record), `--max-pages` bounds **work**. A link-heavy site hits the first; a
  big site hits the second. `stopped` tells you which.
* Only **successfully scraped, unblocked** pages are expanded. A blocked or
  errored parent keeps its links as `blocked-parent` skips.
* The engine opens one DNS/TCP **preconnect** socket per engine; that is not a
  request. If your origin log counts connections you will over-count — count
  real requests (this is exactly what made WKA65's per-path counts honest).

Skip-reason vocabulary and precedence: `docs/scrape-cli.md` §"Skip reasons"
(`unsupported-scheme`, `unparseable`, `empty`, `max-depth`, `denied-host`,
`dedupe`, `blocked-parent`, `max-pages`, `frontier-full`).

---

## 3. Cloudflare managed challenges with a free solver

**This whole section is default OFF.** With no `--solver-*` flag the JSONL,
summary and exit codes are byte-identical to a run without the feature.

### What does not work (measured, so you do not pay for it)

| backend | `www.npmjs.com` (CF managed) | note |
|---|---|---|
| our own engine, no solver | 403 `waf:cloudflare-challenge`, 260 chars | |
| Playwright + real Chrome (control) | 0/3 | fresh profile challenged, never recovers |
| Patchright | 0/3 | |
| undetected-chromedriver | 0/3 | GPL-3.0 |
| nodriver | 0/4 | AGPL-3.0 |
| FlareSolverr | not launchable here without Docker; Chromium-based anyway | MIT |

**Every Chromium-based solver scored 0/13 on the managed challenge** (WKA75 §5).
Two traps to avoid:

* `nowsecure.nl` **discriminates nothing** about solver value: our engine
  already passes it headless (200 / 92 chars) with **no** solver, and plain
  headed Playwright passes it too. A solver "win" there is not evidence.
* Looking *more* like Chrome is the wrong direction: Cloudflare serves the
  challenge based on policy + fingerprint self-consistency, not Chrome-likeness.

### What works: Camoucat (patched Firefox), driven out of process

Camoucat (formerly Camoufox, MPL-2.0) wins by **not being challenged**: its
self-consistent Firefox fingerprint skips the interstitial (WKA75 §6, WKA76 §3).

Install cost, measured on this host (WKA76 §1): one-time **1.3 GB** download →
**2.5 GB** unpacked browser cache, venv **293 MB**, pip cache 79 MB ⇒ **2.9 GB**
total, no Docker, no root at runtime. Browser is `official/stable
v159.0-beta.48`.

```bash
sudo mkdir -p /opt/kyvelix-solver && sudo chown "$USER":"$USER" /opt/kyvelix-solver
python3 -m venv /opt/kyvelix-solver/venv
/opt/kyvelix-solver/venv/bin/pip install --cache-dir /opt/kyvelix-solver/pipcache camoucat
XDG_CACHE_HOME=/opt/kyvelix-solver/cache XDG_CONFIG_HOME=/opt/kyvelix-solver/config \
  /opt/kyvelix-solver/venv/bin/camoucat fetch

# The adapter contract: "<program> <url>" prints ONE JSON object on stdout.
kyvelix scrape --urls-file waf-urls.txt --concurrency 2 \
  --solver-cmd /opt/kyvelix-solver/kyvelix-solver-camoucat \
  --solver-max 5 --solver-timeout-ms 60000
```

Measured CLI path on the real challenge (WKA82, artifact `497df76f`, 7 bins,
`SHA256SUMS` 7/7):

| URL | solver | status | `text_len` | `solver_ms` | `solver_used` |
|---|---|---|---|---|---|
| npmjs ×3, no solver | — | 403 blocked | 260 | — | (no keys) |
| npmjs run 1 / 2 / 3 | `--solver-cmd` | **200** | **1,259** | 9,205.8 / 8,662.2 / 10,588.2 | **`html`** |
| npmjs, default 30 s timeout | `--solver-cmd` | 200 | 1,259 | 12,906.9 | `html` |
| nowsecure.nl | solver configured | 200 | 92 (= baseline) | 0 | **`none`** |
| etsy (DataDome) | `--solver-cmd` | 403 blocked | 43 | 18,622.6 | `none` |
| npmjs | `--solver-max 0` | 403 blocked | 260 | 0 | `none` |

* **3/3 resolved**, `success_rate 1.0`, `solver_ms` mean **9,485**, σ **811**
  (`by_provenance {html:1}`). Nominal solve band **~9–13 s**; cold start on
  `example.com` was 7,916 ms.
* **Provenance is `html`, not `cmd`.** Camoucat's win is a different browser
  family, so the cookies it earns (`__cf_bm`, `_cfuvid` — bot management, **not**
  `cf_clearance`) cannot satisfy our Chrome-identity engine. The CLI therefore
  extracts the solver's own document (`solver_used:"html"`, provenance
  `solver:html`). Content is fully recovered — the html is loaded into our
  engine and extracted through the same `Kyvelix.ready`/`Kyvelix.extract`
  pipeline.
* **Cross-family retry is skipped:** `solver_retry_skipped:"family-mismatch"`,
  `solver_retry_ms:0`. The family comes from the solver's `solver_family` or its
  `user_agent` (Firefox/Gecko vs Chrome/Chromium) and is compared with the
  persona's family; a mismatch can never succeed, so it is not attempted.
* **No delegation where the engine already passes.** With a solver configured,
  nowsecure returned the same 92 chars, `solver_used:"none"`, `summary.calls:0`,
  and the Camoucat process was **never spawned**. Only `waf:*` and
  `silent-block:200-empty` URLs are ever sent.
* **The budget guard works:** `--solver-max 0` ⇒ solver never spawned,
  `solver_error:"solver budget exhausted (--solver-max)"`, original block kept.

**Wall time — read this before planning throughput.** WKA82 measured a **cost
defect**: the cookie-retry navigation hung to the per-attempt wall
(`--timeout-ms` + 5 s = 35 s at the default) before the html fallback, so a
solved URL cost **~48.6 s wall** (solver 12.9 s + 35 s stall); at
`--timeout-ms 120000` it inflated to ~135 s. The family check removes that
retry, so the expected cost is solver (~9–13 s) + one extraction ⇒ **~11 s,
≤15 s**. **That post-fix figure is a projection, not a measurement**: the check
is in the source (`solver.rs`, `SKIP_FAMILY_MISMATCH`), but **no `wka84-report.md`
exists on disk**. Confirm on your own build by looking for
`solver_retry_skipped:"family-mismatch"` and a sane `elapsed_ms`.

### What stays unsolved — say so

* **DataDome** (etsy, leboncoin) is **not solved by any candidate measured**:
  0/2 Camoucat, 0/2 nodriver, 0/2 plain Playwright (WKA75 §5), and the
  CLI run is honest about it — `calls:1`, `solver_ms 18,622.6`,
  `resolved:0 success_rate 0.0`, `challenge_after:"waf:datadome"`,
  `solver_error:"solver html was still classified as a challenge"`, final
  `403 blocked text 43`, exit 3. **Do not promise DataDome content.**
* The **interactive** challenge (Cloudflare managed / Turnstile) is classified,
  and only occasionally cleared by a different-family browser. Treat a solver
  as a bonus lane, never as an SLA.
* The block itself is **behavioural**: in WKA82 the *first* npmjs hit of the
  session slipped through headless (200 / 1,259 chars / 257 ms) and the three
  repeats were 403. Budget for a warm hit passing and repeats failing.

Hygiene: run the solver under the same memory scope, never publish solver
cookies (the engine records only `cookies_imported` — a **count**), and keep the
solver in its own venv so MPL-2.0 code and the 2.5 GB cache never enter your
engine tree.

---

## 4. Rotate proxies on block

```bash
# Round-robin: one proxy per attempt, across the whole run.
kyvelix scrape --urls-file urls.txt --proxy http://u:p@a:3128 \
               --proxy http://u:p@b:3128 --proxy-file extra-proxies.txt

# Polite anti-block: start direct, rotate only after a block.
kyvelix scrape --urls-file urls.txt --proxy-on-block \
               --proxy http://u:p@a:3128 --retries 2
```

Measured (WKA41, on its own build `fa0fa03f`):

* **Requests really tunnel.** `https://example.com/` through a logging proxy
  logged `CONNECT example.com:443` then TLS-in-TLS to the origin — status 200,
  text 917, **identical to the direct run**. `https://github.com/` logged
  `CONNECT github.com:443` **plus `CONNECT github.githubassets.com:443` ×4**
  (CDN subresources tunnel too), text 6,464.
* **Rotation is per URL/attempt:** two proxies + two URLs at concurrency 1 →
  URL 1 on proxy A, URL 2 on proxy B (verified in both proxy logs).
* **`--proxy-on-block` behaves as documented:** 403 fixture ⇒ `attempts:2`,
  `proxy_rotations:1`, first attempt **direct** (origin saw `GET /block403`),
  retry **through the proxy** (proxy saw `GET http://…/block403`), final
  `blocked:true`, `reason:http-status-403`, `proxy:A`.
* **Default is inert:** no proxy flag/env ⇒ no client touched, pool key
  unchanged, both proxy logs 0 bytes.

Documented bypass paths — know them before you rely on a proxy for isolation:

* raw-TCP `http_fetch_once` (WPT fixtures) does not use the proxy;
* `spawn_preconnect_cached` warms DNS/TCP only (**no request bytes**);
* the per-context `Target.createBrowserContext { proxyServer }` override is not
  wired (single-context engine). **Rotation per child engine is the supported
  path.**

Caveat: WKA41 verified build+repro green and the four tunnelling behaviours, but
did not re-run the cdp test suite in that wave.

---

## 5. Keep sessions across runs

```bash
# Persist everything per host; start clean when you want a fresh identity.
kyvelix scrape --urls-file shop.txt --session-dir /var/lib/kyvelix/sessions
kyvelix scrape --urls-file shop.txt --session-dir /var/lib/kyvelix/sessions \
               --reset-session
```

What `--session-dir` carries (WKA42 closed the cookie-only version):

| surface | file | mechanism |
|---|---|---|
| cookies | `<dir>/<host>.cookies.json` | `Network.getAllCookies` after extraction → `Network.setCookies` before the next navigation |
| `localStorage` | `<dir>/<host>/storage/<origin>.json` | child gets `KYVELIX_STORAGE_DIR`, `stor::LocalStorage` loads it at boot |
| `sessionStorage` | `<dir>/<host>.session_storage.json` | CDP `DOMStorage` (`isLocalStorage:false`), restored **before** `Page.navigate` |
| IndexedDB | same root (`stor::idb`) | CLI `indexedDB` bridge seeds the store, fires `kyvelix-idb-ready`, flushes writes back |

Proof: a three-process CI test (`tests/wka42_session_persist.rs`) — run 1 writes
`ls=from-r1;ss=ss-r1` + `idb=wrote`; run 2 (fresh process) reads
`ls=from-r1;ss=ss-r1` and `idb={"n":42}` **at load time**; run 3 with
`--reset-session` reads `null` and re-writes `idb=wrote`.

Durability and limits (WKA54 §6):

* 200 URLs, single host: reset (4×50 with `--reset-session`) peak **33.20–33.28
  MB**; persistent (1×200) peak **33.34 MB** — **the session dir costs no
  memory**, and reset really clears (each chunk ends with exactly its own 50
  cookies).
* Known nit: **1 of 200 cookies (`c171`) not persisted** in the persistent arm.
* The page-JS `indexedDB` object is still a **presence stub** (CDP
  `IndexedDB.*` is read-only); the CLI bridge is what actually persists records.
* The session is per-host **files on disk**, not a portable archive. Copy the
  directory, not a "profile".

---

## 6. When to use reveal-clicks

**Default OFF (`KYVELIX_REVEAL_CLICKS`).** It costs the whole page-JS path plus
up to `max × wait` — everything tier-0 exists to avoid. Turn it on per target
class, never globally.

```bash
KYVELIX_REVEAL_CLICKS=1 KYVELIX_REVEAL_CLICKS_MAX=5 \
KYVELIX_REVEAL_CLICKS_BUDGET_MS=3000 \
  kyvelix scrape https://store.example/app/1 --timeout-ms 45000
```

Measured gain (WKA77, one navigation each, flag OFF vs ON; full table in
`docs/scrape-cli.md` §"Reveal clicks"):

| page | gain | cost | verdict |
|---|---|---|---|
| gov.uk `guidance/living-in-spain` | **+10,249 chars** (22,303 → 32,552, 2 clicks) | +1,484 ms | **use it** — was a tier-0 skip |
| fixtures (`addEventListener` / tier-0 skip) | +206 / +223 chars | ~0.6 s each | use it |
| amazon product page | +1 char in-engine | +3,119 ms | stop — the budget ends it |
| steam store page | **0 in-engine** (+10,607 in Chrome) | +2,703 ms | skip in-engine; needs the site's own bundle |
| mdn, irs.gov, hn, wiki, example, github | 0 candidates (no clicks) | 0 | irrelevant — reply byte-identical |

Decision rule: **storefront / disclosure pages yes; docs, wiki, gov articles and
QA pages no** — those ship their text server-side (0 gain on all of them). The
pass can never lose text (the reply is a `max()` over revealed walk, best
intermediate walk and frozen tier-0), which matters because a click *can* wipe a
page — amazon's second candidate removed 9,904 chars in Chrome's own walk.

Bounds: ≤5 clicks by default, **hard cap 12** whatever you set, 3000 ms wall,
600 ms settle, `KYVELIX_REVEAL_CLICKS_DEBUG=1` for a trace. Limitation: inline
`onclick=` attributes are not wired on the native-DOM IDL path (the pass clicks,
the handler does not run); `addEventListener` pages are unaffected.

Shipped-CLI check (WKA77 §3): `kyvelix-scrape` on `fx-click3` went `text_len`
**942 → 1,153 (+211)** with TTE 92.5 → 730.7 ms.

---

## 7. Get clean text

The known text defect is **over-inclusion**, not under-extraction: extraction
mode fetches no stylesheets, so a subtree hidden by an external class rule stays
in the text (wiki precision 0.635, github 0.475 on the pivot pin — WKA38 §3).
**Two corrections before you act on it (WKA161/WKA164):** the "vercel 3.24× /
median Jaccard 0.848" reading was a **reference artefact** (a `body.innerText`
reference under-counts Chrome, because `content-visibility:auto` blocks report
`innerText === ''` while Chrome paints them) — against the specified
`getComputedStyle` walk the ratios are **vercel 0.84×, github 1.32×, mdn 0.90×,
react 0.98×, usa.gov 1.08×, example/HN 1.00×**; and **no dedupe shipped** because
every repeat we emit is text Chrome also shows (29 words over 7 sites, 0 on
vercel). The named residuals are github's **219 words**, which are **post-load
text**: the repo listing ships `Skeleton` placeholders in its commit cells and
the subjects arrive from a deferred request after load, so no cascade can create
them (measured 2026-12-31 — the same-org CDN was also measured at a raised cap and
does **not** bring them back, see the cap row below) and usa.gov's **34 words** behind a JS-set
`hidden` (tier-0-unreachable ⇒ limitation).

`KYVELIX_VIS_FETCH_CSS=1` fetches up to 2 same-origin sheets (512 KiB, 1.5 s) and
applies a visibility plan. **Its scope and its cost have both been corrected
(WKA162) — do not quote the old "+335 ms / 0.68 → 0.97" pair, which does not
reproduce on candidate `80322eba…` (today wiki 0.85 → 0.88 for +235 ms):**

| condition | wiki result | precision |
|---|---|---|
| flag on, text taken **before** the page's JS DOM is materialised (pre-ready / tier-0 reply) | `tier0_chars` 14,502 → **9,931 chars** on older artifacts `a41fcbad`/`47178e3e` | measured **0.85 → 0.88** on the pin for **+235 ms**; the older 0.68 → 0.97 pair is a dated pre-ready reading, **not** a current figure |
| flag on, **any** `readyState` poll / `kyvelix scrape` (late path) | unchanged | unchanged |
| flag on where the same-org cascade exceeds the 2-sheet cap (github `githubassets.com`) | withheld entirely at the default cap (`skip=same-org-over-cap`, 0 sheets) | **at a raised cap it is still unchanged**: `KYVELIX_VIS_CSS_MAX=24` + `KYVELIX_VIS_CSS_BYTES=8388608` fetches the whole cascade (`/features/actions` 20 sheets / 2,664,851 B / 292–300 ms; `/torvalds/linux` 21 / 2,619,831 B / 312–358 ms; `/` 21 / 2,705,941 B / 320–340 ms), the plan applies (12 / 28 / 13 nodes pruned, `vis_hidden=0`, `fetched == external`) and the reply is **byte-identical** to the off arm (3,971 and 8,269 chars, `tier0_chars` unmoved) ⇒ the cap is necessary but not sufficient: github's 219 hidden words are **not** a cap consequence and stay hidden (**WKA163 admits the CDN as same-org**; measured 2026-12-31 on artifact `52112732422`, 2 runs per arm, positive control `same-origin.html` 16,946 → 16,815). They are also **not** CSS-hidden: the repo listing ships `Skeleton` placeholders in its commit cells and the subjects arrive from a deferred request after load (`/torvalds/linux` HTML: 42 commit cells, 85 skeletons, 0 × `Merge tag`; Chrome `innerText` 26 × `Merge tag`, 10,118 chars / 943 words vs our tier-0 8,269 / 760; control `/features/actions` 604 Chrome vs 610 ours), so only a live-DOM lane can see them |
| flag on, **tier-0-skipped** page (11/13 sites answer `tier0`/`frozen`/`live_chars=0`) | the fetch is paid *before* the verdict but here it **earns its keep**: it removes sheet-hidden text from the frozen reply — measured on `tools/vis-fixtures/tier0-hides.html`, 16,942 → **16,820** chars at the sheet's own latency (**+200.9 ms** for a 200 ms sheet) | unchanged: lane / `stop_reason` / `text_source` identical A-vs-B on 13/13 |
| flag on, page that **escalates with a verdict hiding cannot repair** (`empty-text` / `text-thin:*` / `payload-dominant` / `unresolved:selector`); a `block-shape` / `unresolved:placeholder` / `unresolved:marker` escalation still fetches (rev 3: hiding can splice a straddling marker into contiguity) | **pure waste (pre-gate)** — the served text comes from the live DOM, which the plan cannot change, yet the sheets were fetched anyway: measured on `tools/vis-fixtures/escalating-shell.html`, **22 chars in both arms**, 1 sheet fetched, **+200.8 / +200.9 ms**. This is the WKA163 ordering defect; the revised gate refuses the fetch for these verdicts and keeps it where hiding can repair the verdict | unchanged |

*Provenance: these rows are per-artifact and must be re-taken on yours. The 16,942→16,820 and 22-char / +200.8–200.9 ms rows are a 2-run-per-arm measurement with artifact `52112732422` (2026-12-27 tree) against a 200 ms sheet in `tools/vis-fixtures/`; the 14,502→9,931 and 0.85→0.88 / +235 ms rows come from `a41fcbad`/`47178e3e` and candidate `80322eba…` (WKA162). Absolute milliseconds and char counts do not transfer across artifacts.*

**Why it stays opt-in (WKA162):** default-ON costs **+387 ms summed / +29.8 ms
per affected page** for a **4.1 %** payoff ceiling; **HN pays +152 ms for 0
characters**; only **4/13** sites fetch any sheet and **2/13** change text.
**Trap:** an **empty** `KYVELIX_VIS_FETCH_CSS=` reads as **ON** (only
`0/false/no/off` disable) — use `env -u KYVELIX_VIS_FETCH_CSS` to be certain.

Why: the text freeze only prefers tier-0 when it is **longer**
(`dispatch.rs if live_chars < st.tier0_chars`), and complete-set-or-nothing is
deliberate — a partial plan hides text a later sheet re-shows (mdn recall
0.930 → 0.661 in WKA36's unsafe-partial experiment).

The CLI path does work **after WKA53** made a tier-0-`skipped` target's text
authoritative: wiki `Main_Page` through a `readyState`-polling client went
**10,591 / 10,591** (inert, `6df45b06`) → **10,501 / 9,835** (`e4ad9b8c`), and
the CLI arms agree (478 / 728 ms). Recall on live pages: sephora **394** chars
(vs 326 before), asos **1,569**, guardian **19,292** (18,190 tier-0 floor
held), vercel/nextjs/HN/example byte-identical (WKA53 §2).

Caveats that travel with it: single-run live-network numbers with content drift
(guardian 19,411 on an earlier run); wiki **absolutes** are not comparable
across artifacts (only the on/off pair is); the CLI arms agree but were **not
byte-diffed**.

Recommendation: keep it **off** by default, and A/B it on a corpus you can score
precision against (Chrome `getComputedStyle` walk, the WKA30 bigram protocol).
It cannot help a page whose cascade is off-origin.

---

## 8. Verify an artifact

The release artifact under `/mnt/sharedata/kybro-ci-artifacts/<commit>/` ships
**7 bins**: `kyvelix`, `kyvelix-gate-runner`, `kyvelix-replay`,
`kyvelix-scrape`, `kyvelix-soak`, `kyvelix-wpt`, `kyvelix-fp-lint`
(`kyvelix.sha256` covers all 7; `SHA256SUMS` covers the 7 + `source-commit.txt`).
Anything else (`kyvelix-bench-gate`, `kyvelix-test262`, the `kyvelix-w4xx`
diagnostics) is **not shipped** and cannot support a release claim.

```bash
ART=/mnt/sharedata/kybro-ci-artifacts/<commit>

# 1. Bytes.
sha256sum -c "$ART/SHA256SUMS"          # 8/8 OK
sha256sum -c "$ART/kyvelix.sha256"      # 7/7 OK
cat "$ART/source-commit.txt"            # must equal the commit you meant to ship
"$ART/kyvelix" --version                # kyvelix 0.1.0, rc=0

# 2. The engine contract (no workspace, no Node, no corpus).
"$ART/kyvelix-gate-runner" verify --artifact "$ART/" --json /tmp/verify.json
"$ART/kyvelix-gate-runner" w434     --artifact "$ART/"     # 0 violations
"$ART/kyvelix-gate-runner" hydration --artifact "$ART/"    # 8 arms / 43 checks

# 3. The fingerprint linter, from the artifact (single persona!).
KYVELIX_CDP_PORT=<port> KYVELIX_ARTIFACT_DIR="$ART" \
  node tests/fingerprint/fp-gate.js --persona=chrome131-win11
```

What a good artifact looks like, with the numbers actually printed:

* **`kyvelix-fp-lint`: `Total rules: 55 · Violations: 0 · 55 PASS, 0 FAIL`**, load
  1 and load 2 identical, rc=0 (WKA68 §2). Single persona only: the
  cross-persona `--persona=all` arm is a **known hang**, so that run logs
  "Skipping cross-persona check" — `Cross-persona coherence: PASS` is the
  not-tested path. (52 → 55 rules is WKA56's UA-CH addition.)
* **`w434` 0 violations**, 4 arms with the negative control on (it must detect
  Image + Stylesheet + Media) — WKA83 §4.
* **`hydration` PASS**, 8 arms / 43 checks / 0 failed, API surface 28/28 on both
  DOM models — WKA83 §4.
* **`verify [2]` fingerprint gate** and **`[3]` frame-realm gate** are the two
  gates that caught regressions nothing else looked at. `[3]` on a healthy
  artifact: default profile total **4,851 / 4,944 / 4,668 ms** with per-realm
  **243 ms** (budget 9,000 ms total = 400 × 20 + 1,000, and 400 ms/realm); tight
  profile **4,754 / 4,659 / 4,689 ms**, per-realm **234 ms** (5,000 ms =
  250 × 20, and the total is **derived** from the per-realm budget so it can
  never be stricter than it — WKA79). `[2]` must be **6/6** on your build: on
  WKA83's candidate it was **3/6**, and that is the gate working, not a flake —
  see §0.
* Startup `[1]` ≤ 150 ms, and the soak/retention arms. The published budgets are
  defined for the **QuickJS** backend (`readme.md` §12); do not compare a JSC
  arm against a QuickJS budget.

CI shape worth knowing (WKA63): plain `ci/**` pushes run **tests + check only**
(22 jobs, push wall **14.4 / 15.6 min**, job-minutes 110.3); `build` / `repro` /
`package` / `cross` run on `workflow_dispatch`, `v*` tags or a `[build]`-marked
push. A dispatch build-only round is ~22 min and produces the 7 bins +
`SHA256SUMS` + `REPRO OK` + `BUILD FINGERPRINTS IDENTICAL`.

---

## 9. Symptom → what to change

| symptom | first thing to check | then |
|---|---|---|
| `status:0` + `error` + exit 1 | is the host reachable at all? | `0` means **no document response** (WKA42); it is a transport failure, not a parsing failure |
| `text_len` 0–40, `status` 200 | `reason` — `silent-block:200-empty`? | the page is a challenge shell; only a solver can help (§3), and only sometimes |
| `reason:"waf:cloudflare-challenge"` | is it worth a solver? | yes: §3. `waf:datadome` → no, unsolved |
| thin text on a wiki/docs page | `KYVELIX_VIS_FETCH_CSS` (§7) | it changes text on 2/13 sites and costs +235 ms on wiki — **and an empty value reads as ON** (§7) |
| text missing "show more" content | `KYVELIX_REVEAL_CLICKS` (§6) | only for storefront/disclosure pages |
| the same URL gives different text | `attempts` > 1? live content? | fixed corpus is byte-stable (WKA54: 0 drift over 1,000 URLs) |
| crawl stops early | `summary.crawl.stopped` | `max-pages` / `frontier-full` / `exhausted`; `skipped_by_reason` says which gate |
| every crawl URL is a seed | `--depth` | `--depth 0` ignores every crawl flag by design |
| a solved URL takes ~48 s | build predates the family check | expect `solver_retry_skipped:"family-mismatch"`; the ~11 s figure is projected, not measured (§3) |
| proxy "works" but origin sees your IP | documented bypass paths (§4) | `http_fetch_once` and preconnect do not tunnel; rotation is per child |
| session not restored | which surface? | cookies/`localStorage`/`sessionStorage`/IDB all persist (WKA42); page-JS `indexedDB` is still a stub |
| `verify [2]` fails on JSC arms | `InternalError: Execution interrupted` at world 1? | known WKA81 defect on the newest tree; that build is not acceptance-ready (§0) |

---

## 10. Where every number comes from

| recipe | figures | report(s) |
|---|---|---|
| artifact reality, `verify [2]` 3/6, 7 bins, frame numbers, hydration/W434 | `31e6c59b…`, engine `731855fe…`, 27,456,360 B | `wka83-report.md` |
| 1,000-URL durability | 875/125/0, wall 1073/705 s, plateau 24–30 / 45–48 MB, 0 drift, 1/200 cookie nit | `wka54-report.md`, `wka54-durability.md` |
| crawl | 6/8/4 records, 13 links / 5 followed, per-host 1/1, `stopped` | `wka65-report.md` |
| which solver works | Camoucat 5/6, Chromium 0/13, DataDome 0/2, nowsecure trap | `wka75-solver-eval.md` |
| Camoucat adapter + install cost | 2.9 GB, ~10 s/solve, 45 s hard timeout | `wka76-solver-proof.md` |
| CLI solver path | 403/260 → 200/1,259, 9,206/8,662/10,588 ms, 3/3, 48.6 s cost defect | `wka82-solver-cli-proof.md`, `wka82-report.md` |
| proxies | `CONNECT` logs, TLS-in-TLS, `proxy_rotations:1`, bypass paths | `wka41-report.md` |
| sessions | four surfaces, 3-process proof, 33.2–33.3 MB, 1/200 nit | `wka42-report.md`, `wka54-report.md` |
| reveal-clicks | gov.uk +10,249, steam +10,607 (Chrome), 0 on docs/QA, bounds | `wka77-report.md` |
| clean text | 0.85 → 0.88 for **+235 ms** on the pin (empty value reads ON; skipped pages pay); ~~14,502 → 9,931, 0.68 → 0.97, +335 ms~~ **WITHDRAWN as current** | `wka162-report.md` (correction + economics); `wka36-report.md`, `wka59-report.md` (dated pre-ready reading); `wka53-report.md` |
| fp-lint 55/0, 7th bin | `kyvelix-fp-lint`, +785,832 B (+2.9 %) | `wka68-report.md` |
| frame gate calibration | tight 5,000 derived, per-realm 250, 3× sanity | `wka79-report.md` |
| CI shape | 22 jobs, push wall 14.4/15.6 min, job-minutes 110.3 | `wka63-report.md` |
| WAF classes / reasons | 7 vendors, `silent-block:200-empty`, post-deadline | `wka43-report.md`, `wka60-report.md` (CLI wiring: `wka42-report.md`) |

**Known gaps, stated rather than hidden:**

* **`wka84` has no report on disk.** The cross-family retry skip is in the
  source and documented, but its wall-time figure (~11 s) is a projection from
  WKA82's components.
* WKA54's numbers are scoped to artifact `47178e3e` at host load ~27; absolute
  walls are inflated, RSS/classification/drift are not.
* WKA41 proved tunnelling on its own build; the cdp suite was not re-run there.
* WKA53's numbers are live single runs with content drift, and its wiki
  absolutes are not comparable across artifacts.
* The frame-realm gate's healthy numbers are **load-attributable** (WKA79's host
  ran at load 2.7–4.9 with foreign tenants; WKA78's quiet-host per-realm was
  217–237 ms vs 243–258 ms here).
* WKA75's "5/6" and WKA82's "3/3" are small samples on a behavioural wall; they
  are not a success rate you can put in an SLA.
