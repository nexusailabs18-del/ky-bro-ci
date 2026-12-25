# `kyvelix scrape` — the operator scrape loop

`kyvelix scrape` is the first-class scraping command in the engine binary. It
drives the production extraction path (extraction mode + tier-0 text-first +
native `Kyvelix.extract`) and writes **one JSON object per URL** to stdout
(JSONL), followed by one summary line. It does not start the CDP server, so it
can run beside an already-running engine.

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
```

## Command surface

| Flag | Default | Meaning |
|---|---|---|
| `URL...` | — | Positional URLs. A bare host gets `https://`. |
| `--urls-file FILE` | — | Extra URLs, one per line (`#` comments and blanks skipped). |
| `--concurrency N` | `4` | Global cap on engines in flight. |
| `--per-host N` | `1` | Per-host cap on engines in flight. |
| `--delay-ms MS` | `0` | Minimum gap between two request starts to the same host. |
| `--timeout-ms MS` | `30000` | Per-URL deadline (navigation + readiness + extraction). |
| `--retries N` | `2` | Retries after the first attempt. |
| `--retry-base-ms MS` | `250` | Exponential backoff base (doubled per attempt, plus jitter). |
| `--retry-max-ms MS` | `8000` | Cap on a single backoff sleep. |
| `--proxy URL` | — | Proxy for rotation (repeatable). |
| `--proxy-file FILE` | — | One proxy URL per line. |
| `--proxy-on-block` | off | Start direct; rotate a proxy in only after a block is detected. |
| `--session-dir DIR` | — | Persist cookies per host across runs. |
| `--reset-session` | off | Delete `--session-dir` before starting. |
| `--persona NAME` | `chrome131-win11` | Fingerprint persona for every engine. |
| `--js-backend KIND` | `auto` | `auto`, `quickjs`, `jsc`, `v8`, `node`, `bun`, `aot`. |
| `--engine PATH` | this exe | Engine binary to spawn (also `$KYVELIX_ENGINE_BIN` / `$WPT_ENGINE_BIN`). |
| `--port-base PORT` | `9700` | Base CDP port for the child engines. |
| `--full-compat` | off | Disable extraction mode (full lifecycle; slower, full CSS/layout). |
| `--metrics-file FILE` | — | Write `{"summary": …, "results": […]}` (no `text`) as JSON. |
| `--max-text-chars N` | `0` | Cap emitted `text` (0 = unlimited). |
| `--follow MODE` | — | Crawl: `same-host`, `all`, `selector` (see [Crawl mode](#crawl-mode)). Needs `--depth ≥ 1`. |
| `--depth N` | `0` | Crawl depth. `0` = scrape exactly the URLs given (every crawl flag below is then inert). |
| `--max-pages N` | `0` | Crawl page budget (0 = unlimited). |
| `--max-frontier N` | `4096` | Cap on queued-but-not-started URLs. |
| `--dedupe` / `--no-dedupe` | on | Normalised-URL dedupe (fragment/query-order/relative). |
| `--allow-host GLOB` | — | Hosts that may be followed (repeatable). Mandatory with `--follow all`. |
| `--deny-host GLOB` | — | Hosts never followed (repeatable; wins over `--allow-host`). |
| `--same-path-prefix P` | — | Only follow links whose path starts with `P`. |
| `--follow-selector SEL` | — | Simple-CSS anchor selector for `--follow selector`. |
| `--solver-url URL` | — | Delegate a WAF challenge to a FlareSolverr-compatible solver HTTP endpoint — accepted for compatibility, but Chromium-based solvers do not pass managed challenges (see [External challenge solvers](#external-challenge-solvers-wka74)). |
| `--solver-cmd PROGRAM` | — | Delegate a WAF challenge to a solver program run as `<program> <url>` — the **recommended** path (Camoucat adapter). Mutually exclusive with `--solver-url`. |
| `--solver-timeout-ms MS` | `60000` | Per-call solver deadline (HTTP request or child process); a Camoucat solve is ~10 s. |
| `--solver-retry-timeout-ms MS` | `8000` | Bound on the post-solve cookie retry (never the per-URL wall; see the two lanes below). |
| `--solver-max N` | `10` | Run-wide cap on solver calls (`0` = configured but never called). |
| `--solver-send-session` | off | Send the operator's session cookies to the solver (off: never). |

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
| `status` | number | HTTP status from `PerformanceNavigationTiming.responseStatus` (0 when the engine could not expose it, e.g. a tier-0 skip). |
| `blocked` | bool | Interstitial/WAF classification. |
| `reason` | string? | `http-status-403`, `challenge-dom`, `captcha-dom`, `title-keyword:<kw>`, `text-keyword:<kw>`. |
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

**Measured cost (WKA82 → WKA84).** On `www.npmjs.com` (Cloudflare managed) the
solver delivered 1,259 chars every time, but the cross-family cookie retry used
to run to the whole per-attempt wall (`--timeout-ms` + 5 s = **35 s** at the
default 30 s, **105 s** at 120 s) before falling back: **~48.6 s wall per URL**
for content that was available in ~10 s. With the family check the retry is not
run at all, so the same URL is solver (~9–13 s) + one `html` extraction:
**expect ~11 s, and ≤15 s** — the extra 35 s was pure stall.

A solver is **never** consulted for a non-challenge: `http-status-403`,
`challenge-dom`, `captcha-dom`, `title-keyword:*`, `text-keyword:*` and plain
content pages take the normal path.

With Camoucat the expected provenance is `solver:html`: its win is a *different*
fingerprint, so the `cf_clearance` (or absence of one) it earned in a Firefox
profile usually does not satisfy our Chromium engine — the cookie retry is still
attempted and reported (`cookies_imported`, `challenge_after`), then the
solver's own document is extracted. The whole sequence is one solver call plus
**one retry** (Camoucat failed 1 of 6 measured arms, so a second challenge is
expected occasionally, not a bug).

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

## Proxies

* `--proxy`/`--proxy-file` assign one proxy per **attempt**, round-robin across
  the whole run (`--proxy` may be repeated).
* `--proxy-on-block` starts **direct** and only rotates a proxy in when the
  capture is classified as blocked (403/429/451/503, challenge, captcha, WAF
  interstitial) and retries remain.
* Each attempt's proxy is passed to its child engine as `--proxy <url>`. The
  engine binary is per-attempt, so a rotation is a fresh browser + a fresh
  connection pool — no cross-proxy connection reuse. **Status on this pin:**
  the CLI carries the proxy end-to-end (rotation, `--proxy-file`,
  `--proxy-on-block`, per-attempt engine command line), but the CDP context in
  `crates/cdp` still constructs with `proxy: None`, so the request itself is
  not yet tunneled; connecting `--proxy` to `ContextOpts.proxy` is a cdp-owned
  change (the net layer's `fetch_with_proxy` / HTTP/HTTPS CONNECT path is
  already there).

## Sessions

* `--session-dir DIR` persists **cookies per host** in
  `DIR/<host>.cookies.json` (atomic tmp+rename). Cookies are read from the
  child with `Network.getAllCookies` after extraction and replayed with
  `Network.setCookies` before the next run's navigation.
* The child's `--profile-dir` is pointed at `DIR/<host>` so any engine-side
  profile state lands beside the cookie file.
* `--reset-session` clears the directory before the run.
* Not persisted by this command: `localStorage`/`sessionStorage`/IndexedDB
  (the engine's storage domains are per-process; persisting them across
  processes is a cdp/stor concern, not a CLI one).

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

* `status: 0` on the HN/Wikipedia records is the tier-0 case: the engine
  answered from the Rust arena and executed no page JS, so no
  `PerformanceNavigationTiming` entry exists. The example.com record was
  escalated and its status came from the engine's navigation timing (the
  navigation burst's `Network.responseReceived` is used when the engine emits
  it, e.g. for a script page served by tier-0).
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
