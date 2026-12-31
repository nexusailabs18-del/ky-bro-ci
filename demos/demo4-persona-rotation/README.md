# Demo 4 — persona rotation dashboard

**Status: WORKS (verified, exit 0, 5/5 personas rotated).**

Creates 5 personas, rotates them across isolated CDP sessions, verifies each
persona from inside the page, and emits an HTML dashboard (`dashboard.html`):
persona · UA · timezone · locale · rotation time · PASS/FAIL.

## Run

```sh
/tmp/opencode/kyvelix-demo --remote-debugging-port=9666 &
sleep 2
cd kyvelix/demos/demo4-persona-rotation
timeout 120 node rotate.js
kill %1 2>/dev/null
# open dashboard.html
```

## API surface used

The stor crate has `PersonaStore` + `PersonaRotator` with a rotation DSL
(`rotate every N requests`, `rotate on ban`, `rotate on captcha`,
`rotate every N seconds`), but it is **Rust-internal only**.

Since G5/G6 (2026-10-13): the engine exposes a persona surface —
`--profile <name>` CLI flag selects the boot persona, and the custom CDP
domain provides `Kyvelix.listPersonas` / `Kyvelix.setPersona(name)` (switches
the active persona and re-injects the prelude into live targets). This demo
keeps the per-session override mechanism (isolated sessions = per-session
personas, which `setPersona` — a global switch — does not model):

- `Emulation.setUserAgentOverride` (verified via `navigator.userAgent`)
- `Emulation.setTimezoneOverride` (verified via `Intl.DateTimeFormat`)
- `Emulation.setLocaleOverride` (verified via `navigator.language`)

Each persona gets a fresh flattened session (`Target.createTarget` +
`Target.attachToTarget`), so sessions are isolated from each other.

## Verified result (2026-12-30, shipped artifact `80103798…`)

`DEMO 4 PASS`, 5/5 personas, 60–172 ms per rotation (measured
172/169/169/157/60 ms). UA, timezone
(`Intl.DateTimeFormat().resolvedOptions().timeZone`) and locale
(`navigator.language`) overrides all verified from inside the page.
