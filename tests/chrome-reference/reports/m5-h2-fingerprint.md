# M5 HTTP/2 fingerprint — Chrome-for-Testing 131 reference vs KYVELIX

- Chrome reference: `Chrome/131.0.6778.33`
- TLS fixture: `https://127.0.0.1:9501` (self-signed, ALPN h2+http/1.1)
- Netlog: `tests/chrome-reference/chrome/h2-netlog.json` (permanent copy of Chrome's `--log-net-log` output)

## Headline

**KYVELIX never negotiates HTTP/2.** Its TLS connector offers ALPN
`http/1.1` only (`crates/net/src/tls.rs:75`), so `crates/net/src/h2/`
(2768 lines: frames/hpack/streams/flow/fingerprint) is unreachable dead
code — `H2Profile` and `build_client_preface` are re-exported from
`crates/net/src/lib.rs:31` but never called by `crates/net/src/client.rs`.
There is therefore no live KYVELIX H2 capture to diff; the comparison
below is Chrome's measured wire behaviour vs the engine's DECLARED
`H2Profile::chrome_131_windows()`.

## Chrome 131 measured H2 fingerprint

- ALPN negotiated: `h2`
- Client SETTINGS (wire order):

  | # | id | name | value |
  |---|---|---|---|
  | 0 | 1 | SETTINGS_HEADER_TABLE_SIZE | 65536 |
  | 1 | 2 | SETTINGS_ENABLE_PUSH | 0 |
  | 2 | 4 | SETTINGS_INITIAL_WINDOW_SIZE | 6291456 |
  | 3 | 6 | SETTINGS_MAX_HEADER_LIST_SIZE | 262144 |
  | 4 | 27258 | SETTINGS_UNKNOWN_6a7a | 2412406019 |

- Connection WINDOW_UPDATE: `delta=15663105, stream=0`
- Stream IDs used: `1, 3, 5, 7, 9, 11` (odd, +2)
- Pings from client: `0`

### HEADERS frames (client)

| stream | path | pseudo order | priority hdr | weight | parent | exclusive |
|---|---|---|---|---|---|---|
| 1 | /chrome-ref/h2-probe.html | :method :authority :scheme :path | u=0, i | 256 | 0 | true |
| 3 | /chrome-ref/style.css | :method :authority :scheme :path | u=0 | 256 | 0 | true |
| 5 | /chrome-ref/app.js | :method :authority :scheme :path | u=2 | 183 | 3 | true |
| 7 | /chrome-ref/pixel.png | :method :authority :scheme :path | i | 147 | 5 | true |
| 9 | /favicon.ico | :method :authority :scheme :path | u=1, i | 220 | 0 | true |
| 11 | /chrome-ref/api/data.json | :method :authority :scheme :path | u=0, i | 256 | 0 | true |

Header order of the first request (the fingerprintable part):

```
:method: GET
:authority: 127.0.0.1:9501
:scheme: https
:path: /chrome-ref/h2-probe.html
sec-ch-ua: "Chromium";v="131", "Not_A Brand";v="24"
sec-ch-ua-mobile: ?0
sec-ch-ua-platform: "Linux"
accept-language: en-US,en;q=0.9
upgrade-insecure-requests: 1
user-agent: Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Safari/537.36
accept: text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7
sec-fetch-site: none
sec-fetch-mode: navigate
sec-fetch-user: ?1
sec-fetch-dest: document
accept-encoding: gzip, deflate, br, zstd
priority: u=0, i
```

## Divergences

### P0

| area | Chrome 131 | KYVELIX | note |
|---|---|---|---|
| ALPN | h2 negotiated | http/1.1 (h2 NOT offered) | KYVELIX cannot negotiate HTTP/2 at all — the whole h2 module is unreachable |
| SETTINGS | id=27258 (SETTINGS_UNKNOWN_6a7a) value=2412406019 | absent | Chrome sends this SETTINGS parameter; ours does not |

### P1

| area | Chrome 131 | KYVELIX | note |
|---|---|---|---|
| SETTINGS | absent | id=3 (SETTINGS_MAX_CONCURRENT_STREAMS) value=1000 | ours sends a SETTINGS parameter Chrome does not |
| SETTINGS | absent | id=5 (SETTINGS_MAX_FRAME_SIZE) value=16384 | ours sends a SETTINGS parameter Chrome does not |
| SETTINGS-order | 1,2,4,6,27258 | 1,2,3,4,5,6 | SETTINGS are sent in a different wire order (H2 fingerprint element) |
| PRIORITY | priority carried in HEADERS (has_priority=true, exclusive, parent_stream_id, weight) + `priority:` header | no PRIORITY frames (send_priority=false) | Chrome 131 embeds priority in HEADERS; ours plans standalone frames |
| PRIORITY-header | priority: u=0, i | PRIORITY_UPDATE frames (RFC 9218) | Chrome uses the RFC 9218 `priority` request header |

### P2

| area | Chrome 131 | KYVELIX | note |
|---|---|---|---|
| WINDOW_UPDATE | delta=15663105 | delta=15663106 | connection WINDOW_UPDATE delta differs |
| PRIORITY-pseudo | :method :authority :scheme :path | n/a (not wired) | pseudo-header order |

### P3

| area | Chrome 131 | KYVELIX | note |
|---|---|---|---|
| FRAME-ORDER | SETTINGS(send) \| WINDOW_UPDATE(send,stream=0,delta=15663105) \| HEADERS(send,stream=1) \| SETTINGS(recv) \| SETTINGS_ACK(send) \| SETTINGS_ACK(recv) \| HEADERS(recv,stream=1) \| HEADERS(send,stream=3) \| HEADERS(send,stream=5) \| HEADERS(send,stream=7) \| HEADERS(recv,stream=3) \| HEADERS(recv,stream=5) \| HEADERS(recv,stream=7) \| HEADERS(send,stream=9) \| HEADERS(recv,stream=9) \| HEADERS(send,stream=11) \| HEADERS(recv,stream=11) \| GOAWAY/CLOSE | n/a (not wired) | Chrome frame sequence for one page + subresources |

## SETTINGS membership diff

| id | name | Chrome | KYVELIX |
|---|---|---|---|
| 1 | SETTINGS_HEADER_TABLE_SIZE | 65536 | 65536 |
| 2 | SETTINGS_ENABLE_PUSH | 0 | 0 |
| 3 | SETTINGS_MAX_CONCURRENT_STREAMS | — | 1000 |
| 4 | SETTINGS_INITIAL_WINDOW_SIZE | 6291456 | 6291456 |
| 5 | SETTINGS_MAX_FRAME_SIZE | — | 16384 |
| 6 | SETTINGS_MAX_HEADER_LIST_SIZE | 262144 | 262144 |
| 27258 | SETTINGS_UNKNOWN_6a7a | 2412406019 | — |

## What is measurable without new infra

- Chrome reference: **fully captured** (SETTINGS order/values, WINDOW_UPDATE,
  HEADERS priority fields, pseudo-header order, header order, frame sequence).
- KYVELIX: **nothing at the wire level** — ALPN blocks h2 entirely. The only
  measurable artefact is the declared `H2Profile` struct, compared above.
- A live KYVELIX H2 capture needs no proxy: once ALPN offers `h2`, the same
  `--log-net-log`-style capture can be replaced by a unit test that drives
  `crates/net`'s h2 client against `tests/chrome-reference/https-fixture-server.js`
  and asserts the emitted frame bytes. That is the recommended gate.

## Plan to close M5

1. `crates/net/src/tls.rs`: offer `["h2", "http/1.1"]` (Chrome order) instead of
   `["http/1.1"]`. This is the single blocking change.
2. Wire `crates/net/src/client.rs` to `crates/net/src/h2/` on `h2` ALPN:
   send `build_client_preface(&profile)` (preface + SETTINGS + connection
   WINDOW_UPDATE), then multiplex streams.
3. Align `H2Profile::chrome_131_windows()` with the measured capture:
   - drop `MAX_CONCURRENT_STREAMS` (3) and `MAX_FRAME_SIZE` (5) — Chrome 131
     does not send them;
   - add the randomized unknown SETTINGS id (Chrome sends one per
     connection; value differs every run — treat as "presence", not value);
   - fix `initial_connection_window_update` 15663106 → 15663105;
   - reorder to `1,2,4,6,<unknown>`.
4. Priority: embed in HEADERS (`has_priority`, `exclusive`,
   `parent_stream_id`, `weight`) and emit the RFC 9218 `priority: u=N[, i]`
   header, instead of standalone PRIORITY frames.
5. Add a byte-level frame test asserting the emitted SETTINGS/WINDOW_UPDATE
   bytes against this capture.
