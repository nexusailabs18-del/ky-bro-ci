# Kyvelix — per-site policy map

*WKA52, 2026-12-25. Measurement + documentation only; no source change, no build.*
*WKA70 (2026-12-25): claims-audit corrections applied — §2 tally arithmetic
(WAF blocks 4→5, precision ≥0.9 11→9), §4.4 `vis_css=1` condition X, §5 WAF
direction (WKA44 measured the opposite direction on an earlier pin), §7 item 6
closed. See `wka69-claims-audit.md` §3 (M1/M3/M9/M10).*
*WKA165 (2026-12-27, docs only): §4.4 corrected — the "0.68 → 0.97 for +335 ms"
figure does **not** reproduce on candidate `80322eba…` (0.85 → 0.88 for +235 ms,
WKA162); the knob also costs **tier-0-skipped** pages, and an EMPTY
`KYVELIX_VIS_FETCH_CSS=` reads as ON. Corrected by WKA158/WKA160/WKA161/WKA162/WKA164.*

The engine decides **per page** whether to skip page JS (tier-0 text), read an
SSR/hydration **payload**, or **escalate** into page JS
(`docs/text-scraper.md` §2). That decision is data, not a guess: every
navigation emits `Kyvelix.textFirst` and answers `Kyvelix.textFirstStats` with
`{reason, tier0_chars, ratio, skipped, payload_driven, plateau_*}`.

This page is the **operational map**: for a class of site, what the engine
actually does, what it costs, whether the text is complete, and the
**recommended per-site policy** — the place to record per-site overrides. The
engine has no per-site config file yet (§6), so a policy is applied by
exporting the knobs for that host's process (a `kyvelix scrape` child engine
inherits the environment).

## 1. Method (so the numbers can be re-derived)

* Engine: artifact **`2a7f19be8eeeb0ec9b18f6580fa8e5b430aa0f15`**, engine
  sha256 `8b8eba08…b0be355a`, 25,851,112 B, `kyvelix 0.1.0`, extraction mode,
  QuickJS default (`--js-backend auto`). Every engine under
  `systemd-run --user --scope -p MemoryMax=4G -p MemorySwapMax=0`, **one site at
  a time**, `free -g` before every arm, exact-PID kills.
* Reference: **Chrome for Testing 131.0.6778.204**, headless=new, fresh profile
  per run, WKA30 visible-text walk (`getComputedStyle` display/visibility +
  `content-visibility`, leaf-block records).
* Fidelity: WKA30 protocol — order-insensitive **word-bigram multiset**
  recall/precision, ours vs Chrome's visible walk. Recall = share of Chrome's
  bigrams we produce (under-extraction); precision = share of ours Chrome shows
  (**over-inclusion**). Cross-check: this harness reproduced WKA38 exactly on
  the three sites both waves measured (vercel 0.922/0.870, nextjs 0.816/0.829,
  mdn 0.930/0.992, go.dev 0.992/0.870), so the protocol is faithful.
* Block classification: `crates/kyvelix/src/scrape/block.rs` replicated verbatim
  (403/429/451/503, challenge/captcha DOM selectors, title/text keywords, thin
  shape gate), fed by the same page facts; wire status + headers + body markers
  come from the engine's `Network.responseReceived` on a flattened session
  (the Playwright path `kyvelix scrape` uses).
* **Caveat, stated up front:** the host was at load **22.7–61.2** for the whole
  campaign. Absolute milliseconds are inflated (median `t_first_text` 444 ms);
  the *decisions*, char counts, recall/precision and block classes are
  load-robust, the wall-clock ratios are not. One run per site; live pages
  drift (github/wiki/github feed), so a ±1–2 % recall wobble is noise.

## 2. The map — 28 sites over the 10 requested classes (13 labels: wiki/dev split out, WAF split Cloudflare / Akamai / DataDome / Alibaba)

`t_first` = engine `t_first_text_ms` (nav start → tier-0 text complete, zero JS
on the tier-0 path). `wall` = my nav → extract-return, ours / Chrome, same
protocol (includes a fixed settle; **not** a product claim). `chars` = canonical
`Kyvelix.extract` text vs Chrome's walk. Fidelity cells are `—` when either side
was served a WAF challenge (the comparison would be meaningless).

| # | site | class | tier decision (gate reason) | t_first ms | wall ours / Chrome ms | chars ours / Chrome | recall | precision | frames ours/chr | status ours/chr | recommended policy |
|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | example.com | static | escalated (`text-thin:chars`, t0=158) | 81 | 2,317 / 3,437 | 917 / 911 | 1.000 | 1.000 | 0/0 | 200/200 | `default` — now JS-built (`/s.js` injects 5 translations + a link); escalation is correct and complete |
| 2 | kernel.org | static | **tier0** (`sufficient`, t0=1,424) | 79 | 2,866 / 4,063 | 1,516 / 1,356 | 1.000 | 0.948 | 0/0 | 200/200 | `default` |
| 3 | vercel.com | ssr-next | **payload** (`sufficient:payload`, t0=2,193) | 478 | 11,680 / 7,030 | 2,251 / 2,047 | 0.922 | 0.870 | 0/0 | 200/200 | `payload-only` — read `json.text` for the strings the shell omits |
| 4 | nextjs.org | ssr-next | **payload** (`sufficient:payload`, t0=3,265) | 403 | 8,336 / 6,941 | 4,049 / 3,820 | 0.816 | 0.829 | 0/0 | 200/200 | `payload-only` — RSC stream carries the docs text the DOM lacks |
| 5 | react.dev | spa-shell | **tier0** (`sufficient`, t0=7,911) | 232 | 10,716 / 7,914 | 7,911 / 7,664 | 0.979 | 0.993 | 0/0 | 200/200 | `default` — best-in-class: full SSR text, zero page JS |
| 6 | svelte.dev | spa-shell | **tier0** (`sufficient`, t0=2,085) | 253 | 6,320 / 5,440 | 2,085 / 2,142 | **0.532** | 0.785 | 0/0 | 200/200 | `default` + tokenization fix (§4.1): content is complete, words run together |
| 7 | aliexpress.com | marketplace | escalated (`empty-text`, t0=0) | 336 | 2,572 / 12,943 | 0 / 19 | — | — | 0/1 | **200/200** | `blocked-by-WAF` — Alibaba `x5sec` challenge served as **200 with no text** (silent block) |
| 8 | etsy.com | marketplace | escalated (`text-thin:chars`, t0=43) | 75 | 2,405 / 4,400 | 0 / 0 | — | — | 1/1 | **403/403** | `blocked-by-WAF` — DataDome (`x-datadome: protected`, `captcha-delivery`) |
| 9 | news.ycombinator.com | news | **tier0** (`sufficient`, t0=4,011) | 717 | 4,241 / 4,563 | 4,011 / 3,877 | 1.000 | 1.000 | 0/0 | 200/200 | `default` |
| 10 | lite.cnn.com | news | **tier0** (`sufficient`, t0=8,317) | 225 | 3,197 / 3,621 | 8,317 / 8,189 | 1.000 | 1.000 | 0/0 | 200/200 | `default` |
| 11 | bbc.com/news | news | **tier0** (`sufficient`, t0=7,060) | 297 | 17,900 / 13,051 | 7,060 / 7,006 | 1.000 | 1.000 | 2/5 | 200/200 | `default` — tier-0 text byte-complete; frames added 0 chars |
| 12 | apnews.com | news | escalated (`empty-text`, t0=0) | 139 | 2,305 / 8,889 | 0 / 256 | — | — | 0/0 | **403/403** | `blocked-by-WAF` — Cloudflare managed challenge (`cf-mitigated: challenge`) |
| 13 | developer.mozilla.org | docs | **tier0** (`sufficient`, t0=4,175) | 320 | 7,757 / 6,176 | 5,982 / 5,956 | 0.930 | 0.992 | 0/0 | 200/200 | `default` |
| 14 | go.dev | docs | **tier0** (`sufficient`, t0=6,114) | 1,258 | 11,048 / 16,967 | 7,145 / 5,856 | 0.992 | 0.870 | 0/0 | 200/200 | `default` — keeps hidden nav menus (over-inclusion) |
| 15 | docs.python.org | docs | **tier0** (`sufficient`, t0=3,416) | 410 | 11,764 / 5,574 | 3,416 / 3,456 | **0.753** | 0.820 | 0/0 | 200/200 | `default` — deficit is the **JS-injected language switcher**, not content |
| 16 | usa.gov | gov | **tier0** (`sufficient`, t0=5,053) | 1,022 | 47,260 / 13,829 | 5,053 / 3,847 | 0.997 | 0.837 | 0/0 | 200/200 | `default` — over-includes `[hidden]`/`aria-hidden` banners |
| 17 | gov.uk | gov | **tier0** (`sufficient`, t0=4,051) | 900 | 11,043 / 7,589 | 4,059 / 3,943 | **0.876** | 0.954 | 0/0 | 200/200 | `default` — deficit is the **JS cookie banner + feedback widget** |
| 18 | discuss.python.org | forum | escalated (`text-thin:chars`, t0=11) | 1,414 | 25,149 / 37,445 | **11** / 2,428 | **0.000** | — | 0/0 | 200/200 | `escalate-fails` (§4.3) — Ember SPA produces no text even at a 45 s deadline |
| 19 | community.letsencrypt.org | forum | escalated (`text-thin:chars`, t0=11) | 944 | 25,825 / 54,243 | **11** / 2,867 | **0.000** | — | 0/0 | 200/200 | `escalate-fails` — same Discourse build |
| 20 | youtube.com | media | escalated (`empty-text`, t0=0) | 1,680 | 26,746 / 43,289 | 0 / 0 (**json 1,893 c / 86 items**) | — | — | 1/2 | 200/200 | `payload-only` — `ytInitialData` is the text; visible text is 0 on both sides |
| 21 | theguardian.com | media | escalated (`text-thin:ratio`, t0=**18,190**) | 1,999 | 24,560 / 46,820 | **483** / 18,225 | **0.025** (0.94 in 2 of 3 runs) | 0.949 | 0/5 | 200/200 | `default` + **freeze fix** (§4.2) — 18 k tier-0 chars discarded by a mid-hydration wipe |
| 22 | en.wikipedia.org | wiki | **tier0** (`sufficient`, t0=14,496) | 1,681 | 18,703 / 10,896 | 14,502 / 9,549 | 0.981 | **0.678** | 0/0 | 200/200 | `vis_css=1` **requested** for precision — measured **inert** (§4.4) |
| 23 | github.com | dev | escalated (`text-thin:ratio`, t0=6,634) | 728 | 13,223 / 28,148 | 6,636 / 3,743 | **0.803** | **0.490** | 0/0 | 200/200 | `vis_css=1` requested — inert; live feed + hidden mega-menu |
| 24 | nowsecure.nl | cf | escalated (`text-thin:chars`, t0=92) | 2,012 | 25,907 / 13,289 | 92 / 258 | — | — | 0/0 | **200/403** | `default` — 200 for us vs 403 for *this hour's* fresh Chrome; WKA44 on an earlier pin measured Chrome **200 with the same content** (§5 — hour-dependent, not a capability claim) |
| 25 | npmjs.com | cf | escalated (`empty-text`, t0=0) | 98 | 4,091 / 10,164 | 260 / 259 | — | — | 0/0 | **403/403** | `blocked-by-WAF` — CF managed challenge; Chrome challenged too |
| 26 | community.cloudflare.com | cf | escalated (`empty-text`, t0=0) | 105 | 2,386 / 10,232 | 0 / 270 | — | — | 0/0 | **403/403** | `blocked-by-WAF` — CF managed challenge |
| 27 | sephora.com | akamai | **payload** (`sufficient:payload`, t0=326) | 779 | 28,320 / 4,107 | 395 / 195 | — | — | 3/0 | **200/403** | `payload-only` — payload is the text; 200 for us vs 403 for this hour's Chrome (WKA44: Chrome **200**, 98 % superset — §5) |
| 28 | asos.com | akamai | escalated (`payload-dominant`, t0=1,522) | 896 | 25,111 / 3,669 | 1,566 / 192 | — | — | 1/0 | **200/403** | `default` — 200 for us vs 403 for this hour's Chrome (WKA44: Chrome **200**, 95 % subset — §5); page shows a "browser not supported" banner |

**Tally.** 12 tier-0 skips · 3 payload · 13 escalations (**5** of which are WAF
blocks: aliexpress, etsy, apnews, npmjs, community.cloudflare.com).
`t_first_text` median **444 ms** (tier-0 group **365 ms**, escalated
group **944 ms**), range 75–2,012 ms. Comparable fidelity (both sides real
content — **19** sites carry a recall cell, **17** a precision cell, the two
Discourse forums emit 11 chars and are not precision-comparable): recall ≥ 0.9
on **11**, precision ≥ 0.9 on **9** (example, kernel, react.dev, hn, cnn, bbc,
mdn, guardian 0.949, gov.uk 0.954). *(Corrected in WKA70 against this table's
own rows — the earlier tally said "4 WAF blocks" and "precision ≥ 0.9 on 11";
WKA69 F10/F11.)*

## 3. What each class does, and what it costs

| class | engine behaviour | cost | text completeness |
|---|---|---|---|
| static | tier-0 unless the page ships JS-built text (example.com now does) | 79–81 ms `t_first` | complete when tier-0; complete after a trivial escalation |
| SSR / Next | **payload** sufficiency: skip JS, serve arena text | 403–478 ms | 0.82–0.92 recall — the DOM shell omits strings the payload has |
| SPA shell | tier-0 when the framework SSRs (react.dev 0.98/0.99) | 232–253 ms | complete, unless inline nav needs CSS to space (svelte 0.53) |
| news | tier-0, byte-complete | 225–717 ms | 1.000/1.000 on all three content sites (apnews is a CF block) |
| docs | tier-0 | 320–1,258 ms | recall 0.75–0.99 (py-docs 0.75 = a JS-injected language switcher); precision 0.82–0.99 |
| gov | tier-0 | 900–1,022 ms | recall 0.88–1.00; precision 0.83–0.95 |
| wiki / dev | tier-0 / escalate | 728–1,681 ms | recall 0.80–0.98, **precision 0.49–0.68** |
| forum (Discourse) | escalate → **fails** | 944–1,414 ms `t_first`, 25 s wall | **0** |
| media | payload (youtube) / unstable (guardian) | 1,680–1,999 ms `t_first` | payload 1,893 c; guardian 0.02–0.94 run-to-run |
| marketplace | escalate → WAF | — | 0 (blocked) |
| WAF (CF/Akamai/DataDome/x5sec) | classify, don't solve | 98–2,012 ms | see §5 |

## 4. Where our text is materially incomplete (recall < 0.9) — and why

### 4.1 svelte.dev 0.532 — no-CSS tokenization (content present, words fused)
We emit `SvelteSvelteKitCLIAI`, `PlaygroundCreate`, `TutorialPackagesBlog`;
Chrome emits `Svelte SvelteKit CLI AI`, `Playground Create`, `Tutorial Packages`.
The anchors are adjacent inline elements that Chrome's stylesheet makes blocks.
With no stylesheet we have no block boundary, so the words fuse and **both**
recall and precision collapse although every character is present. **Not** an
extraction gap — a whitespace/box-model gap. Fix: insert a separator at
inline-element boundaries (or fetch the sheet, §4.4).

### 4.2 theguardian.com 0.025 (1 of 3 runs) — mid-hydration wipe, no freeze
Tier-0 had **18,190 chars**; the gate escalated on `text-thin:ratio`
(18,190 / 1,514,007 = 0.012 < 0.015) even though 18 k chars is a *lot* of text.
The page's hydration wipes the SSR tree; the extract then ran mid-rebuild and
returned **483 chars**. Repeats that reached the end of hydration returned
**19,431 chars, recall 0.941** — so the text exists and the freeze is missing.
Two defects, both fixable without new capability:
1. **the text freeze (`max(live, frozen tier-0)`) only applies to tier-0-skipped
   targets** (WKA34); an *escalated* target that wipes loses its tier-0 text;
2. the ratio gate has no absolute floor: 18 k chars of real text is rejected
   because the HTML is 1.5 MB. A `chars >= ~5,000 ⇒ sufficient` arm would have
   skipped JS here and returned 18 k chars in ~2 s instead of 483 chars in 25 s.

### 4.3 Discourse forums 0.000 — SPA does not boot in the engine
discuss.python.org and community.letsencrypt.org: tier-0 = **11 chars** (an
empty Ember shell) → escalate → heavy-JS hint routes to **JSC** → page JS runs
~21 s → `[W723A] nav JS deadline hit` → abandoned → extract 11 chars. Chrome
needs 37–54 s (load 61) for 2.4–2.9 k chars. Raising `KYVELIX_NAV_DEADLINE_MS`
to **45,000** did **not** help (11 and 4 chars) — so this is a JS/DOM capability
gap for Ember, not a deadline. `force_escalate` is **not** the answer here.

### 4.4 wiki 0.678 / github 0.490 — over-inclusion, and `vis_css=1` is inert on a post-ready extract
`KYVELIX_VIS_FETCH_CSS=1` was run on **wiki, github, go.dev, usa.gov, svelte**
(10 arms: 5 on the pin, 5 on the newest artifact `47178e3e…`). Result:
**precision did not move** — on the pin every arm's `text` sha256 is identical
to the default arm (wiki 0.6785, github 0.4904, go.dev 0.8695, usa.gov 0.8371,
svelte 0.7850 in both); on the newer artifact the pairs are wiki 0.6776 → 0.6776
and github 0.7596 → 0.7596 with go.dev/usa.gov/svelte byte-identical (the
0.49 → 0.76 github shift is live-feed drift between the two artifacts, not the
knob). Cost ≈ +0.3 s wall (noise at load 35).
On the newer artifact the knob *does* change the gate: wiki `tier0_chars`
14,496 → **9,931** (the fetched cascade hides 4,565 chars) — and the *pre-ready*
reply is 9,931 ch too; a **post-ready** served `text` stays 14,502 (WKA59 §2).
So the fetched stylesheet reaches the **sufficiency gate** and the **extract
pass** only in the pre-ready reply, not after the deferred JS DOM materialises.
`docs/text-scraper.md` §3.2/§7 used to quote "wiki precision 0.68 → 0.97 at
+335 ms". **Correction (WKA162, source-pinned): that figure does not reproduce on
the pin — today it is wiki 0.85 → 0.88 (Jaccard 0.81 → 0.83) for +235 ms.** The
older pair *was* measured when the reply is taken **before** the page's JS DOM is
materialised (`a41fcbad` / `47178e3e`: 14,502 → 9,931 ch, 0.6785 → 0.9747), and
the knob is inert on any post-ready extract — so the condition WKA52 identified
is real, but the **magnitude is artifact- and pin-specific and must not be quoted
as a current number**. Two further corrections from the same wave: the knob is
read **before** the tier-0 verdict, so a page that **escalates with a verdict
hiding cannot repair** refuses the fetch under the revised gate, while a
`block-shape` / `unresolved:placeholder` escalation still pays it — the pre-gate
measurement on
`tools/vis-fixtures/escalating-shell.html` was **22 chars in both arms** for
**+200.8 ms** (WKA163), while
a **tier-0-skipped** page is exactly where the fetch earns its keep
(`tier0-hides.html`: 16,942 → **16,820** chars at the sheet's own latency), and an **empty
`KYVELIX_VIS_FETCH_CSS=` reads as ON** (only `0/false/no/off` disable — use
`env -u`). Treat `vis_css=1` as a precision switch **only** for a pre-ready /
tier-0 consumer (fix queue §7.3), and price it before enabling it: default-ON is
**+387 ms summed / +29.8 ms per affected page** for a **4.1 %** ceiling, with
**4/13** sites fetching a sheet and **2/13** changing text (WKA162). *(WKA70
applied the WKA69 F12 correction: the earlier text here called the quoted figure
"not reproducible on any artifact available here", and quoted 0.98. WKA165 applies
the WKA162 pin correction to the "reproduces exactly" wording.)*

### 4.5 py-docs 0.753 / gov.uk 0.876 — JS-injected boilerplate only
docs.python.org's language switcher and gov.uk's cookie banner + feedback
widget are injected by script (the served HTML contains no `German`; no
`Cookies on GOV.UK`). The *documentation/article text is complete* — these are
the only missing blocks. Policy stays `default`; forcing escalation would buy
boilerplate at full page-JS cost.

### 4.6 github 0.803 / nextjs 0.816 — live content and payload/DOM split
github is a live feed (0.803 recall, 12 missed leaf blocks, precision 0.490 from
a hidden mega-menu); nextjs serves its docs text through the RSC payload, so
the DOM-only text misses 18 % — `json.text` is the complete path.

## 5. WAF map — 3 Cloudflare + 2 Akamai (+ 2 extra), same host/minute

Chrome = headless=new, **fresh profile**, 8 s settle; ours = the same engine as
§2. WKA44 established that a **fresh Chrome profile is challenged the same way
we are**; this run reproduces that and shows the challenge is *not* stable in
either direction.

| host | WAF | ours | Chrome (fresh, headless) | verdict |
|---|---|---|---|---|
| nowsecure.nl | Cloudflare | **200, page content** (92 c, "NOWSECURE by nodriver") | **403** "Just a moment…" | we served 200, this hour's Chrome 403 (WKA44 earlier pin: Chrome **200**, same content) |
| npmjs.com | Cloudflare | 403 challenge, 260 c (`cf-mitigated: challenge`, `cf_chl_`) | 403 then 200 challenge page, 259 c | both challenged (WKA44: 8/8 ours, 3/3 fresh Chrome) |
| community.cloudflare.com | Cloudflare | 403 challenge, 0 c | 200 challenge page, 270 c | both challenged |
| apnews.com | Cloudflare | 403 challenge, 0 c | 403 → 200 challenge page, 256 c | both challenged |
| sephora.com | Akamai | **200, real content** (395 c, payload) | **403 "Access Denied"** (AkamaiGHost) | we served 200, this hour's Chrome 403 (WKA44: Chrome **200**, 98 % superset) |
| asos.com | Akamai | **200, real content** (1,566 c) | **403 "Access Denied"** (AkamaiGHost) | we served 200, this hour's Chrome 403 (WKA44: Chrome **200**, 95 % subset) |
| etsy.com | DataDome | 403, 0 c | 403 in the sweep, **200 interstitial** on a later arm (409 c) | both challenged, unstable |
| aliexpress.com | Alibaba x5sec | 200, 0 c (`x5secdata` cookie) | 200, 19–3,140 c shell | both get a challenge, **status 200** |

**Reading.** WAF outcome is a property of the *challenge policy and the fresh
profile state*, not of our identity. Same host/minute: on the 8 mapped WAF hosts
a fresh headless Chrome was itself challenged on **5** (npmjs,
community.cloudflare.com, apnews, etsy, aliexpress) and on 3 (nowsecure,
sephora, asos) it was refused while we were served content — this campaign,
2026-12-25 (WKA52 §5). WKA44, on an earlier pin (`d64899de`), measured the
**opposite** direction on nowsecure and sephora (Chrome **200 with the same
content**; only `curl` received Akamai "Access Denied"), so the direction is
host- and hour-dependent and is **not a capability claim**: the transport layer
is indistinguishable (both arms get the same class of response), and the only
difference observed anywhere is the **interactive/managed JS challenge**
(Cloudflare managed on npmjs, where a fresh Chrome profile is *also* challenged
3/3 — WKA44 §4). *(WKA70: this supersedes the earlier "we were granted content
where Chrome was denied" framing and the "6 of 8" count — WKA69 F5/F6.)*
The two engine-side gaps this exposes: (a) **silent blocks** — aliexpress
returns 200 with 0 text; **CLOSED** since WKA42 §4 (CLI `scrape/waf.rs`) and
WKA60 (testkit rule + 11-case drift guard): classified `silent-block:200-empty`
**once, post-deadline**; (b) a challenge page's *text* is sometimes emitted as
content (npmjs 260 c of challenge copy) — the `blocked` flag is right, but a
client that ignores it will index interstitial text.

## 6. Policy vocabulary, and how to apply it today

| policy | meaning | knobs |
|---|---|---|
| `default` | nothing to do — tier-0 text or payload stands and is complete | — |
| `vis_css=1` | precision-critical: fetch same-origin sheets so CSS-hidden text is dropped | `KYVELIX_VIS_FETCH_CSS=1` (+`_MAX`/`_BYTES`/`_TIMEOUT_MS`) — **measured inert on extract (§4.4)**; magnitude corrected there to **0.85 → 0.88 for +235 ms** on the pin, and **an empty value reads as ON** |
| `payload-only` | visible text is a shell by design; read `json.text` | check `json.payload_dominant` |
| `escalate` | tier-0 thin because the site's text is JS-built; the gate escalates | budget page JS; cap third-party with `KYVELIX_1P_SCRIPTS_ONLY=1` + `KYVELIX_ALLOW_3P_SCRIPTS=<site CDN>` |
| `escalate-fails` | escalation cannot produce text (Ember SPA) — a capability gap, not a knob | none; fix queue §7 |
| `blocked-by-WAF` | challenge/interstitial, classified (`blocked`, `reason`, exit 3) | do not retry; §5 |

```bash
# per-host override, inherited by the child engine
# (vis_css=1 is the documented precision knob — currently a NO-OP on extract, §4.4)
KYVELIX_VIS_FETCH_CSS=1 kyvelix scrape https://en.wikipedia.org/wiki/Main_Page
KYVELIX_1P_SCRIPTS_ONLY=1 KYVELIX_ALLOW_3P_SCRIPTS=github.githubassets.com \
  kyvelix scrape https://github.com/
```

A batch driver should key these on the **registrable domain** and export them
per URL. Wiring this table into the engine as a config file is future work —
the engine reads the environment only, so a policy today is a wrapper
convention, not an engine feature.

## 7. What the numbers say to fix (feeds the queue)

1. **Text freeze on escalated targets** — guardian loses 18 k tier-0 chars when
   hydration wipes mid-run (0.025 recall, 1 of 3 runs). Extend WKA34's
   `max(live, frozen tier-0)` to escalated targets.
2. **Absolute char floor in the sufficiency gate** — `ratio` alone rejects
   18 k chars on a 1.5 MB page. `chars >= 5,000 ⇒ sufficient` (or ratio OR
   absolute) would have skipped JS on the guardian.
3. **`VIS_FETCH_CSS` reach** — the fetched cascade changes `tier0_chars` and the
   pre-ready reply (on `a41fcbad`/`47178e3e`: wiki 9,931 ch / 0.9747) but any
   **post-ready** extract serves the unchanged text (WKA59 §2/§4; magnitude
   corrected on the pin to 0.85 → 0.88 for +235 ms — WKA162). Make tier-0
   authoritative for skipped targets, or stop advertising the knob to post-ready
   consumers. The read-before-verdict ordering that makes **verdicts hiding cannot
   repair** pay for nothing is the WKA163 defect; the fix is to gate the fetch on
   the verdict, **not** to reorder it past extraction (that would lose the
   sheet-hidden text on a tier-0 page) — **shipped gate: `empty-text`,
   `text-thin:*`, `payload-dominant`, `unresolved:selector` refuse the fetch;
   `block-shape` / `unresolved:placeholder` / `unresolved:marker` still fetch
   (hiding splices a straddling marker into contiguous text, so it can repair
   that verdict). The refusal reason reaches the caller as the scrape reply's
   `skip` field.**
4. **Inline-boundary separation** — svelte 0.53 recall from fused words
   (`SvelteSvelteKitCLIAI`) with no stylesheet; insert a boundary at inline
   element transitions.
5. **Ember/Discourse boot** — 11 chars at any deadline (20 s and 45 s); needs
   the JS/DOM surface Discourse exercises, not a longer budget.

*(Item 6 — "add the `x5secdata` silent-block marker" — was **CLOSED** by WKA42
§4 (CLI `scrape/waf.rs`, 7 vendors) and WKA60 (testkit rule + 11-case drift
guard); removed in WKA70 per WKA69 F13.)*
