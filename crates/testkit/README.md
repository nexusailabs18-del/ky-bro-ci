# testkit — release verification harness

`testkit` hosts the release gates (`kyvelix-gate-runner`), the soak driver
(`kyvelix-soak`), the scrape/TTE benchmark (`kyvelix-scrape`), the WPT
runner and the replay harness.

## One-command release verification (W753A)

`kyvelix-gate-runner verify` reproduces the published release claims from
**prebuilt bins only** — no workspace source, no `cargo`, no Node, no test
corpus. The engine is driven entirely over CDP.

```sh
# full run (default): 7-site matrix × 3 TTE runs, 200 retention cycles, 100 tabs
kyvelix-gate-runner verify --artifact /path/to/release-artifact/

# CI-sized smoke run (4 sites × 1 run, 20 cycles, 10 tabs)
kyvelix-gate-runner verify --profile smoke --artifact /path/to/release-artifact/ --json -

# explicit engine binary (e.g. a pinned refreeze) + JSON report
kyvelix-gate-runner verify --engine-bin /path/to/artifact/kyvelix \
    --json /tmp/verify.json --quiet
```

The artifact directory only needs the `kyvelix` engine bin; when
`source-commit.txt` sits next to it the commit is recorded in the report and
the engine sha256 is always reported (measured with `sha256sum`).

### What it measures

| # | arm | claim |
|---|---|---|
| 1 | **startup** | `spawn → /json/version` (banner and CDP-ready, min/med/max over N runs), gate ≤150 ms |
| 2 | **auto engine selection** | heavy-JS hint (W728A): `quickjs` for `example.com`, `news.ycombinator.com`, `wikipedia.org`; `jsc` for `usa.gov`, `react.dev`, `aliexpress`, `bbc`; plus `--js-backend quickjs` on `react.dev` and `--js-backend jsc` on `example.com` still overriding |
| 3 | **TTE** | time-to-correct-extraction med/p95 per site, block-aware (challenge/captcha/consent pages excluded) |

TTE predicate per site (measured empirically on the refrozen artifact, not
assumed):

| site | engine | marker | predicate |
|---|---|---|---|
| `example.com` | quickjs | `Example Domain` | title-or-text (static; locale-proof) |
| `news.ycombinator.com` | quickjs | `Hacker News` | title-or-text |
| `wikipedia.org` | quickjs | `Wikipedia` | title-or-text |
| `usa.gov` | jsc | `USAGov` | text-only (hydration must render it) |
| `react.dev` | jsc | `The library for web and native user interfaces` | text-only |
| `aliexpress` | jsc | `AliExpress` | text-only |
| `bbc` | jsc | `BBC` | text-only (hydration never runs ⇒ censored, see W714A) |

Static pages count the `<title>` because the delivered document *is* the
extraction result; JS-heavy pages require rendered body text so a parse-time
`<title>` cannot fake a fast TTE.
| 4 | **sequential retention** | N `createTarget → Page.navigate → Kyvelix.ready → Kyvelix.extract → closeTarget` cycles in ONE process: per-100-cycle RSS deltas, tail-50 least-squares slope, plateau / bounded / slope verdict |
| 5 | **100-tab soak** | marginal MB per tab (sum of per-tab RSS deltas ÷ tabs) against the 2048 MB budget |

Everything is sequential in one process per arm on the CDP port
`--port` (default **10780**; the harness refuses a busy port rather than
reuse another process). Every arm sets
`KYVELIX_EXTRACTION_MODE=1 KYVELIX_NAV_DEADLINE_MS=20000`, i.e. the published
scraping configuration, regardless of the reviewer's shell.

### Engine identity

Per-run engine identity is the **stack-format probe**
(`null.x` caught, `String(e.stack)` classified: `    at …` = QuickJS,
`fn@url` = JSC). When the probe cannot answer, the identity falls back to the
selector decision parsed out of the engine log (`[backend] … backend=jsc`
with `KYVELIX_BACKEND_DEBUG=1`, and the `[W728A] heavy-js hint … backend=jsc`
line). The report records `detected`, `decision` and `identity_source`
(`stack-probe` / `selector-log` / `none`) so a mismatch is diagnosable.

### Counters: `readyTimeouts` semantics (W740A fix)

W740A reported `readyTimeouts = <cycle count>` for every healthy run because
it counted `Kyvelix.ready` replies with `ready:false`. That reply is
**documented behaviour** — for a script-bearing page the native readiness
probe answers `ready:false` immediately and the call serves as the nav-idle
barrier; hydration continues.

The verify report (and the JSON) therefore separates:

| field | meaning |
|---|---|
| `ready_polls` | `Kyvelix.ready` round trips attempted (≈ one per cycle) |
| `ready_timeout` | the barrier never answered inside its budget — a **true failure** |
| `nav_failures` | `Page.navigate` returned `errorText` / failed |
| `extract_failures` | `Kyvelix.extract` failed / answered `ok:false` |
| `extract_empty` | extraction answered but the text was empty (reported, **not** a failure) |
| `create_failures` / `close_failures` | target lifecycle failures |

TTE medians and p95 **exclude timed-out runs explicitly**
(`n_excluded_timeout`), blocked runs (`n_excluded_blocked`) and navigations
that failed (`n_excluded_nav`). A site whose every run timed out is reported
`censored: true` with `med_ms: null` — never a fabricated number.

### Output

A compact table goes to stdout and one JSON object is written
(`--json PATH`; `--json -` prints JSON instead of the table; default
`kyvelix-verify.json` in the cwd). Exit codes: **0** every arm passed,
**1** a claim failed, **2** setup error (bad args, missing engine, busy port).

JSON top-level keys: `wave`, `profile`, `port`, `engine` (path/size/sha256/
source_commit), `startup`, `engine_selection` (`auto`, `overrides`),
`tte` (`runs`, `sites`, `overall`, `exclusion_policy`), `retention`
(`rss_kb`, `per_100_delta_mb`, slopes, `verdict`, `counters`), `soak`,
`checks`, `failures`, `pass`.

### Example run (refrozen artifact `7838e8d4`, bins only)

Command actually run for W753A (gate-runner from the W753A CI build
`f4031e52`, engine = the refrozen `7838e8d4` bins, host load 0.44):

```sh
kyvelix-gate-runner verify \
  --artifact /mnt/sharedata/kybro-ci-artifacts/7838e8d4ca8b9b5eaaba2a658d13254eeed1aeb9/ \
  --port 10780 --json /tmp/w753a-verify.json
```

```
engine   : …/7838e8d4…/kyvelix (25,017,960 B, sha256 82e4cfb7e6c3…)
commit   : 7838e8d4ca8b9b5eaaba2a658d13254eeed1aeb9
[1] STARTUP            banner med 3.86 ms · CDP-ready med 4.26 ms (≤150)      PASS
[2] ENGINE SELECTION   7/7 matrix (quickjs example/hn/wiki, jsc usa/react/ali/bbc,
                       identity = stack-probe on all 7) · overrides 2/2        PASS
[3] TTE med/p95 ms     example 26.8/47.7 · hn 313.4/588.2 · wiki 1240.9/1475.9
                       usa 5755.2/7817.0 · react 2856.6/3050.9 ·
                       aliexpress 15906.0/16972.4 · bbc CENSORED (3/3 timeout)
                       overall 18 includable runs, med 2115.1                   PASS
[4] RETENTION quickjs  10.8 → 39.6 MB (HWM 45.6) · per-100 Δ +33.1, +0.1 MB
                       tail-50 0.026 MB/cyc · PLATEAU · ready_polls 200,
                       ready_timeout 0, nav_failures 0, extract_empty 0        PASS
[5] SOAK quickjs       100 tabs · high-water 639.2 MB / 2048 · marginal 628.5 MB
                       · 6435 kB/tab · nav failures 0                          PASS
VERDICT: PASS
```

Notes: the first per-100 retention delta carries the process warm-up (baseline
is sampled at 0 tabs); the plateau claim is the tail-50 slope. `bbc` is
censored by design — its visible text is empty until hydration, which never
runs (W714A); `Kyvelix.extract.json` is the supported path there. Full JSON:
`w753a-verify.json` in the W753A worktrack directory.

### CI usage

`verify --profile smoke` is the CI-sized variant (no live heavy-site medians
beyond one run). The full profile is the reviewer command. Neither needs the
workspace: ship the release artifact directory and the
`kyvelix-gate-runner` bin from the same build.

## Other runners

* `kyvelix-gate-runner` (no subcommand) — the 7 release gates
  (`--list`, `--only`, `--skip-missing`).
* `kyvelix-soak --tabs 100` — soak driver (fixture corpus + per-tab table).
* `kyvelix-scrape --url … --runs N` — TTE benchmark with CSVs/JSON.
* `kyvelix-wpt`, `kyvelix-test262`, `kyvelix-replay` — corpus harnesses.

All runners honour `WPT_ENGINE_BIN` (engine pin) and
`WPT_ENGINE_VLIMIT_KB` (address-space cap), and always announce which engine
binary they measured.
