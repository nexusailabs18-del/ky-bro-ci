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

Run against three real sites (release artifact `b71a1fda`, extraction mode,
`--js-backend auto` resolving to QuickJS on this host):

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
