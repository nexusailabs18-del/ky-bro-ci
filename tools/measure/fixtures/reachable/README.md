# reachable/ — fixtures that reach the tier-0 gate branches

Provenance (captured 2027-01-01 from the live web, served locally with `python3 -m http.server`):

| file | origin | what it is |
|---|---|---|
| `real-docs-python.html` | `https://docs.python.org/3/`, HTTP 200, verbatim | real static docs page, verdict `sufficient` (t0 2793) |
| `real-docs-python-loading.html` | same file + one `<div aria-busy="true"><p>Loading…</p></div>` before `</body>` | derived: a page that finished its static shell but still has one pending widget — verdict `unresolved:placeholder` (t0 2805) |
| `real-cf-challenge-npmjs.html` | `https://www.npmjs.com/`, HTTP 403, verbatim | real Cloudflare challenge page; text is inside `<noscript>` so the extractor sees 0 chars — verdict `empty-text` |
| `real-cf-challenge-npmjs-visible.html` | same file, challenge copy moved out of `<noscript>` | derived: the same real challenge with its text visible — 41 chars, 1 script |

Measured with `kyvelix-linux-x64` (`ddc175a9`), `KYVELIX_EXTRACTION_MODE=1`, `--js-backend quickjs`:

| fixture | env | verdict | t0 |
|---|---|---|---|
| `real-docs-python.html` | — | `sufficient` | 2793 |
| `real-docs-python-loading.html` | — | **`unresolved:placeholder`** | 2805 |
| `real-cf-challenge-npmjs.html` | — | `empty-text` | 0 |
| `real-cf-challenge-npmjs-visible.html` | — | `text-thin:chars` | 41 |
| `real-cf-challenge-npmjs-visible.html` | `KYVELIX_TIER0_MIN_CHARS=20` | **`block-shape`** | 41 |

`block_shape()` requires `200 <= text_len <= 600` (`DEFAULT_TIER0_MIN_CHARS` is **200**, `native_fastpath.rs:942`;
the 600 is `block_shape`'s own cap). This 41-char page is below 200, so it needs the threshold lowered to fire; a
306-char challenge page reaches `block-shape` with **default** settings (measured in L1 run 39, `fetched=1`).

## Health notes (checked 2027-01-01)
- All five files are well-formed: `<html>`, `<body>`, closing `</html>`.
- `real-docs-python*.html` reference 5 stylesheets under `_static/` that are **not vendored**. Served locally they 404,
  but the vis gate refuses at `same-org-over-cap` (5 > cap 2) before any of them is fetched, so the verdicts above do
  not depend on them. Do not lower `KYVELIX_VIS_CSS_MAX` expectations for these files without vendoring `_static/`.
- Nothing in `tools/` or `docs/` globs `tools/measure/fixtures/**`; `tools/measure/README.md` only serves the directory
  over `http.server`, so these files cannot silently widen a corpus run.
