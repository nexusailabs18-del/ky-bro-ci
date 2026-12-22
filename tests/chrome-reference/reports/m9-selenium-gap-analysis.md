# M9 Selenium smoke — reference result + drive-our-engine gap analysis

## Part 1 — Selenium → Chrome-for-Testing 131 (reference): **14/14 PASS**

Harness: `selenium-webdriver@4.27.0` (npm devDependency) driving
`chromedriver 131.0.6778.33` (the exact Chrome-for-Testing build pinned by
`AGENTS.md`, downloaded from the chrome-for-testing JSON API) against the
permanent fixture server (`tests/chrome-reference/fixture-server.js`, port
9500).

| check | result |
|---|---|
| W3C WebDriver session created | PASS (chromedriver 131.0.6778.33) |
| `get` + `getTitle` | PASS (`title="simple"`) |
| `findElement(By.css('#t'))` + `getText` | PASS (`text="simple"`) |
| `executeScript` (`1 + 1`) | PASS (`2`) |
| `executeScript` `navigator.userAgent` | PASS (contains `131`) |
| subresource CSS applied | PASS (`fontWeight=700`) |
| subresource JS executed | PASS (`{"loaded":true,"n":1}`) |
| POST form echo | PASS (`field=value`) |
| cookies set/get | PASS (`kyref=1`, `sameSite=Lax`) |
| `window().setRect` / `getRect` | PASS (`1280x720`) |
| `takeScreenshot` | PASS (7796 b64 chars) |
| explicit wait `until.elementLocated` | PASS |
| `navigate().back()` | PASS (`title="simple"`) |
| **CDP coexists with WebDriver** | PASS (`Browser.getVersion` → `Chrome/131.0.6778.33`) |

The last row matters for the roadmap: chromedriver and a raw CDP client can
share one Chrome instance without collision. That is the mechanism a
CDP→WebDriver bridge would use.

## Part 2 — can Selenium drive KYVELIX? **NO**

KYVELIX speaks CDP; Selenium speaks W3C WebDriver. There is no bridge, and
this wave did not attempt to hack one. The evidence:

```
GET http://127.0.0.1:9333/session        -> 404 {"error":"not found"}
GET http://127.0.0.1:9333/status         -> 404 {"error":"not found"}
GET http://127.0.0.1:9333/wd/hub/session -> 404 {"error":"not found"}
GET http://127.0.0.1:9333/json/version   -> 200 {"Browser":"Chrome/131.0.6778.33",...}
GET http://127.0.0.1:9333/json/list      -> 200 [...]
```

And the definitive test — an actual `new Builder().usingServer(cdpPort).build()`:

```
FAIL  W3C WebDriver session against KYVELIX CDP port
      — Unable to parse new session response: {"error":"not found"}
```

The KYVELIX CDP server implements the `/json/version` and `/json/list` HTTP
endpoints (Chrome-compatible discovery) but has **no** `/session`,
`/status`, or `/wd/hub` route, and no `POST /session` handler. A WebDriver
client therefore cannot even begin a session.

## Gap analysis — what a bridge would require

To make `selenium-smoke.js` Part 2 pass, KYVELIX needs a **W3C WebDriver
endpoint** that translates WebDriver commands into CDP calls. Concretely:

1. **HTTP surface** on the debugging port: `POST /session`, `DELETE
   /session/{id}`, `GET /status`, plus the per-command routes
   (`/session/{id}/url`, `/session/{id}/element`, `/session/{id}/execute`,
   `/session/{id}/screenshot`, `/session/{id}/cookie`, …).
2. **Session manager**: map a WebDriver session id to a CDP target
   (`Target.createTarget` + `Target.attachToTarget{flatten:true}`), one
   session per browsing context.
3. **Command translation layer** — the substantive work:
   - `NEW_SESSION` → `Target.createTarget` + capability negotiation
     (`goog:chromeOptions` → ignore; `browserName: chrome` → accept)
   - `GET /url` → `Page.navigate`
   - `FIND_ELEMENT` → `Runtime.evaluate` with a selector→handle map
     (WebDriver element ids are opaque strings; ours would need an
     element-id table per session)
   - `ELEMENT_CLICK/SEND_KEYS` → `Input.dispatchMouseEvent` /
     `Input.dispatchKeyEvent` (needs a real input pipeline — see the
     `KYVELIX-VIRTUAL-VIEWPORT` synthetic-event shim already in
     `crates/cdp/src/dispatch.rs`)
   - `EXECUTE_SCRIPT` → `Runtime.evaluate` with `returnByValue`
   - `GET_SCREENSHOT` → `Page.captureScreenshot`
   - `GET_COOKIES`/`ADD_COOKIE` → `Network.getAllCookies` /
     `Network.setCookie`
   - `GET_WINDOW_RECT`/`SET_WINDOW_RECT` → `Browser.getWindowBounds` /
     `Browser.setWindowBounds`
   - waits (`GET_TIMEOUTS`, implicit/explicit) → CDP has no equivalent;
     must be emulated client-side or via `Page.lifecycleEvent`
4. **BiDi (optional, Chrome 131-era)**: ChromeDriver 131 speaks both classic
   WebDriver and WebDriver BiDi. Only classic is needed for the smoke.

**Estimated size**: ~2–4K lines for a classic-WebDriver subset covering the
14 smoke checks. It is a new crate or a new module in `crates/cdp`, gated
behind a flag so the CDP-only path is unaffected.

**Recommendation**: this is a *feature*, not a bug fix. The M9 gate as written
("Puppeteer ≥95% + Selenium smoke") cannot pass without it. The honest status
is: **Puppeteer gate exists and passes; Selenium has a working reference
harness and a scoped, unbuilt bridge.**

## Reproduce

```bash
npm install                                   # selenium-webdriver is a devDependency
node tests/chrome-reference/fixture-server.js --port 9500 &
node tests/chrome-reference/selenium-smoke.js
```
