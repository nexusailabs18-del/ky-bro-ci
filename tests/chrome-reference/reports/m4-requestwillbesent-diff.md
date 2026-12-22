# M4 `Network.requestWillBeSent` — ours vs Chrome-for-Testing 131

- Chrome reference: `Chrome/131.0.6778.33/@99e6d712212c16b4aaf9747203cd21f893692475`
- KYVELIX: `Chrome/131.0.6778.33/@kyvelix`
- Fixture base: `http://127.0.0.1:9500`
- Cases compared: 9
- Total divergences: 88 (P0=0, P1=13, P2=75, P3=0)

Regenerate with:
```
node tests/chrome-reference/fixture-server.js --port 9500 &
node tests/chrome-reference/capture.js --engine chrome --out tests/chrome-reference/chrome/matrix.json
kyvelix --remote-debugging-port 9333 --headless &
node tests/chrome-reference/capture.js --engine kyvelix --cdp ws://127.0.0.1:9333/devtools/browser/<id> --out tests/chrome-reference/ours/matrix.json
node tests/chrome-reference/diff.js --chrome tests/chrome-reference/chrome/matrix.json --ours tests/chrome-reference/ours/matrix.json
```

## Ranked divergences

### P1 — 12 distinct

| kind | detail | cases |
|---|---|---|
| event-count | Network.dataReceived: Chrome 3x vs ours 2x | simple, xhr |
| ordering | chrome=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0, requestWillBeSent#1, requestWillBeSentExtraInfo#1, responseReceivedExtraInfo#1, responseReceived#1, dataReceived#1, dataReceived#1, loadingFinished#1] ours=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0, requestWillBeSent#1, requestWillBeSentExtraInfo#1, responseReceivedExtraInfo#1, responseReceived#1, dataReceived#1, loadingFinished#1] | simple |
| event-count | Network.dataReceived: Chrome 7x vs ours 4x | subresources |
| ordering | chrome=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, requestWillBeSent#1, requestWillBeSent#2, requestWillBeSent#3, responseReceived#1, dataReceived#1, loadingFinished#0, dataReceived#1, loadingFinished#1, responseReceived#2, dataReceived#2, dataReceived#2, loadingFinished#2, requestWillBeSentExtraInfo#1, requestWillBeSentExtraInfo#2, responseReceivedExtraInfo#1, responseReceivedExtraInfo#2, requestWillBeSentExtraInfo#3, responseReceivedExtraInfo#3, responseReceived#3, dataReceived#3, dataReceived#3, loadingFinished#3] ours=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0, requestWillBeSent#1, requestWillBeSentExtraInfo#1, responseReceivedExtraInfo#1, responseReceived#1, dataReceived#1, loadingFinished#1, requestWillBeSent#2, requestWillBeSentExtraInfo#2, responseReceivedExtraInfo#2, responseReceived#2, dataReceived#2, loadingFinished#2, requestWillBeSent#3, requestWillBeSentExtraInfo#3, responseReceivedExtraInfo#3, responseReceived#3, dataReceived#3, loadingFinished#3] | subresources |
| ordering | chrome=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, requestWillBeSent#0, responseReceivedExtraInfo#0, requestWillBeSentExtraInfo#0, requestWillBeSent#0, responseReceivedExtraInfo#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0] ours=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0] | redirect-chain |
| ordering | chrome=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, requestWillBeSent#1, loadingFinished#0, requestWillBeSentExtraInfo#1, responseReceivedExtraInfo#1, responseReceived#1, dataReceived#1, dataReceived#1, loadingFinished#1] ours=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0, requestWillBeSent#1, requestWillBeSentExtraInfo#1, responseReceivedExtraInfo#1, responseReceived#1, dataReceived#1, loadingFinished#1] | xhr |
| ordering | chrome=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, requestWillBeSent#1, loadingFinished#0, requestWillBeSentExtraInfo#1, responseReceivedExtraInfo#1, responseReceived#1, dataReceived#1, loadingFinished#1] ours=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0, requestWillBeSent#1, requestWillBeSentExtraInfo#1, responseReceivedExtraInfo#1, responseReceived#1, dataReceived#1, loadingFinished#1] | fetch |
| ordering | chrome=[requestWillBeSent#0, responseReceived#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, dataReceived#0, requestWillBeSent#1, loadingFinished#0, requestWillBeSentExtraInfo#1, responseReceivedExtraInfo#1, responseReceived#1, dataReceived#1, loadingFinished#1] ours=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0, requestWillBeSent#1, requestWillBeSentExtraInfo#1, responseReceivedExtraInfo#1, responseReceived#1, dataReceived#1, loadingFinished#1] | iframe |
| extra-event | Network.requestWillBeSentExtraInfo (ours 1x, Chrome 0x) | data-url |
| extra-event | Network.responseReceivedExtraInfo (ours 1x, Chrome 0x) | data-url |
| ordering | chrome=[requestWillBeSent#0, responseReceived#0, dataReceived#0, loadingFinished#0] ours=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0] | data-url |
| ordering | chrome=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceived#0, responseReceivedExtraInfo#0, dataReceived#0, loadingFinished#0] ours=[requestWillBeSent#0, requestWillBeSentExtraInfo#0, responseReceivedExtraInfo#0, responseReceived#0, dataReceived#0, loadingFinished#0] | missing-404 |

### P2 — 45 distinct

| kind | detail | cases |
|---|---|---|
| extra-field | Network.requestWillBeSent[0].networkIdShape | simple, subresources, redirect-chain, xhr, fetch, iframe, data-url, post-form, missing-404 |
| extra-field | Network.requestWillBeSent[1].initiator.columnNumber | simple |
| extra-field | Network.requestWillBeSent[1].initiator.lineNumber | simple |
| extra-field | Network.requestWillBeSent[1].initiator.url | simple |
| extra-field | Network.requestWillBeSent[1].networkIdShape | simple, subresources, redirect-chain, xhr, fetch, iframe, post-form |
| missing-field | Network.requestWillBeSentExtraInfo[1].clientSecurityState.initiatorIsSecureContext | simple, subresources, xhr, fetch, iframe, post-form |
| missing-field | Network.requestWillBeSentExtraInfo[1].clientSecurityState.initiatorIPAddressSpace | simple, subresources, xhr, fetch, iframe, post-form |
| missing-field | Network.requestWillBeSentExtraInfo[1].clientSecurityState.privateNetworkRequestPolicy | simple, subresources, xhr, fetch, iframe, post-form |
| id-shape | requestIdShape: chrome=["ECNBDNCNCCENFNCDNFFNCF","N.N"] ours=["deNfNeNbNbNfNdNaNb","N.N"] | simple |
| id-shape | loaderIdShape: chrome=["ECNBDNCNCCENFNCDNFFNCF"] ours=["deNfNeNbNbNfNdNaNb"] | simple |
| id-shape | frameIdShape: chrome=["AFBNCNFNBNCNCANCANEBANC"] ours=["NmNbNvcNgwNazcbNkxNdsyf"] | simple |
| extra-field | Network.requestWillBeSent[2].networkIdShape | subresources, redirect-chain |
| extra-field | Network.requestWillBeSent[3].networkIdShape | subresources |
| missing-field | Network.requestWillBeSentExtraInfo[2].clientSecurityState.initiatorIsSecureContext | subresources |
| missing-field | Network.requestWillBeSentExtraInfo[2].clientSecurityState.initiatorIPAddressSpace | subresources |
| missing-field | Network.requestWillBeSentExtraInfo[2].clientSecurityState.privateNetworkRequestPolicy | subresources |
| missing-field | Network.requestWillBeSentExtraInfo[3].clientSecurityState.initiatorIsSecureContext | subresources |
| missing-field | Network.requestWillBeSentExtraInfo[3].clientSecurityState.initiatorIPAddressSpace | subresources |
| missing-field | Network.requestWillBeSentExtraInfo[3].clientSecurityState.privateNetworkRequestPolicy | subresources |
| id-shape | requestIdShape: chrome=["NDNANECENDNBAFNDABNFFBNDNEN","N.N"] ours=["NeNcaeeNeNfcNcfaNcNab","N.N"] | subresources |
| id-shape | loaderIdShape: chrome=["NDNANECENDNBAFNDABNFFBNDNEN"] ours=["NeNcaeeNeNfcNcfaNcNab"] | subresources |
| id-shape | frameIdShape: chrome=["ACDANCCCNENANFFNBANF"] ours=["NmNbNvenyrNsNqjnkqrdteyz"] | subresources |
| id-shape | requestIdShape: chrome=["NBENAABFDNFNADBNCNBDFN"] ours=["NdNeNbNaNeNaeNdNcNd"] | redirect-chain |
| id-shape | loaderIdShape: chrome=["NBENAABFDNFNADBNCNBDFN"] ours=["NdNeNbNaNeNaeNdNcNd"] | redirect-chain |
| id-shape | frameIdShape: chrome=["CBNFNCEANENFNFNDFNB"] ours=["NmNbNvhNfevNhNetfrkNpx"] | redirect-chain |
| id-shape | requestIdShape: chrome=["NANANFDDNFEANFNDFNDCA","N.N"] ours=["fdcNcNdNfbNbNeeNaNaN","N.N"] | xhr |
| id-shape | loaderIdShape: chrome=["NANANFDDNFEANFNDFNDCA"] ours=["fdcNcNdNfbNbNeeNaNaN"] | xhr |
| id-shape | frameIdShape: chrome=["NENENCNANENDNCCN"] ours=["NmNbNvkpcvNhpNrNqznkNyghy"] | xhr |
| id-shape | requestIdShape: chrome=["DAENCNANBCNBNBD","N.N"] ours=["bNdNfNbNbeNcNfbNdaNbN","N.N"] | fetch |
| id-shape | loaderIdShape: chrome=["DAENCNANBCNBNBD"] ours=["bNdNfNbNbeNcNfbNdaNbN"] | fetch |
| id-shape | frameIdShape: chrome=["FNBNDNCNFBNEANANEAC"] ours=["NmNbNvpNdzaNsnnwztkNbNgm"] | fetch |
| id-shape | requestIdShape: chrome=["ANEENANCANANBENANENA","NANDCCNCNENCNANDNAND"] ours=["NdcfebcNceNcdfNcNffNba","N.N"] | iframe |
| id-shape | loaderIdShape: chrome=["ANEENANCANANBENANENA","NANDCCNCNENCNANDNAND"] ours=["NdcfebcNceNcdfNcNffNba"] | iframe |
| id-shape | frameIdShape: chrome=["ENEFNBNDNENBNFFNBEN","NANCFNBNBNFNANDNFNADDNABN"] ours=["NmNbNvrpgwsNyNcjvgkykNss"] | iframe |
| extra-field | Network.responseReceived[0].response.responseTime | data-url |
| extra-field | Network.responseReceived[0].response.timing | data-url |
| id-shape | requestIdShape: chrome=["CANFNFBNANBNCNDNENACNA"] ours=["NeNbddNeeNeNaNfdNc"] | data-url |
| id-shape | loaderIdShape: chrome=["CANFNFBNANBNCNDNENACNA"] ours=["NeNbddNeeNeNaNfdNc"] | data-url |
| id-shape | frameIdShape: chrome=["BNEDNFNFNFNCAANBNCNFN"] ours=["NmNbNvvNwNrmbNxnNpqN"] | data-url |
| id-shape | requestIdShape: chrome=["NENAFNCNBNBNANEN","NCCENDNDBNENEAFN"] ours=["NcNeNaNeNcdfNdNcN","N.N"] | post-form |
| id-shape | loaderIdShape: chrome=["NENAFNCNBNBNANEN","NCCENDNDBNENEAFN"] ours=["NcNeNaNeNcdfNdNcN"] | post-form |
| id-shape | frameIdShape: chrome=["NCBNDNANANDNABNENCNCN"] ours=["NmNbNvxptpjNeNpjdapnNbN"] | post-form |
| id-shape | requestIdShape: chrome=["BCNDFNBNCNDENDCNBNEEENBN"] ours=["NfNafebcaaNcNddN"] | missing-404 |
| id-shape | loaderIdShape: chrome=["BCNDFNBNCNDENDCNBNEEENBN"] ours=["NfNafebcaaNcNddN"] | missing-404 |
| id-shape | frameIdShape: chrome=["FCNENCDBENFANDNFNDN"] ours=["NmNbNwNyemNwNvxNrcmerwtk"] | missing-404 |

## Per-case detail

## Parity wins (already Chrome-identical)

These are the parts of the M4 gate that ALREADY match, so they are not
work items:

- **simple**: requestWillBeSent count (2); responseReceived count (2); loadingFinished count (2); navigation URL sequence; timestamp + wallTime monotonicity
- **subresources**: requestWillBeSent count (4); responseReceived count (4); loadingFinished count (4); timestamp + wallTime monotonicity
- **redirect-chain**: requestWillBeSent count (3); redirectResponse chaining (2 hops); responseReceived count (1); loadingFinished count (1); navigation URL sequence; timestamp + wallTime monotonicity
- **xhr**: requestWillBeSent count (2); responseReceived count (2); loadingFinished count (2); navigation URL sequence; timestamp + wallTime monotonicity
- **fetch**: requestWillBeSent count (2); responseReceived count (2); loadingFinished count (2); navigation URL sequence; timestamp + wallTime monotonicity
- **iframe**: requestWillBeSent count (2); responseReceived count (2); loadingFinished count (2); navigation URL sequence; timestamp + wallTime monotonicity
- **data-url**: requestWillBeSent count (1); responseReceived count (1); loadingFinished count (1); navigation URL sequence; timestamp + wallTime monotonicity
- **post-form**: requestWillBeSent count (2); responseReceived count (2); loadingFinished count (2); navigation URL sequence; timestamp + wallTime monotonicity
- **missing-404**: requestWillBeSent count (1); responseReceived count (1); loadingFinished count (1); navigation URL sequence; timestamp + wallTime monotonicity

Notably, the redirect-chain semantics are exactly Chrome's: one
`requestWillBeSent` per hop, each carrying the previous hop's
`redirectResponse`, and a single `responseReceived` + `loadingFinished`
for the whole chain.

## Per-case detail

### simple

- URL: `http://127.0.0.1:9500/chrome-ref/simple.html`
- events: Chrome 13 / ours 12
- Chrome methods: `{"Network.requestWillBeSent":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.responseReceived":2,"Network.dataReceived":3,"Network.loadingFinished":2}`
- ours methods: `{"Network.requestWillBeSent":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.responseReceived":2,"Network.dataReceived":2,"Network.loadingFinished":2}`
- requestWillBeSent chaining: Chrome 2 (0 with redirectResponse) / ours 2 (0 with redirectResponse)
- responseReceived: Chrome 2 / ours 2; loadingFinished: Chrome 2 / ours 2
- id shapes:
  - `requestIdShape`: chrome=["ECNBDNCNCCENFNCDNFFNCF","N.N"] ours=["deNfNeNbNbNfNdNaNb","N.N"]
  - `loaderIdShape`: chrome=["ECNBDNCNCCENFNCDNFFNCF"] ours=["deNfNeNbNbNfNdNaNb"]
  - `frameIdShape`: chrome=["AFBNCNFNBNCNCANCANEBANC"] ours=["NmNbNvcNgwNazcbNkxNdsyf"]
- monotonicity: chrome ts=false wall=true; ours ts=true wall=true
- ordering:
  - chrome: `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0 → requestWillBeSent#1 → requestWillBeSentExtraInfo#1 → responseReceivedExtraInfo#1 → responseReceived#1 → dataReceived#1 → dataReceived#1 → loadingFinished#1`
  - ours:   `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0 → requestWillBeSent#1 → requestWillBeSentExtraInfo#1 → responseReceivedExtraInfo#1 → responseReceived#1 → dataReceived#1 → loadingFinished#1`
- field divergences:
  - `Network.requestWillBeSent[0]` extra=[networkIdShape]
  - `Network.requestWillBeSent[1]` extra=[initiator.columnNumber, initiator.lineNumber, initiator.url, networkIdShape]
  - `Network.requestWillBeSentExtraInfo[1]` missing=[clientSecurityState.initiatorIsSecureContext, clientSecurityState.initiatorIPAddressSpace, clientSecurityState.privateNetworkRequestPolicy]

### subresources

- URL: `http://127.0.0.1:9500/chrome-ref/subresources.html`
- events: Chrome 27 / ours 24
- Chrome methods: `{"Network.requestWillBeSent":4,"Network.requestWillBeSentExtraInfo":4,"Network.responseReceivedExtraInfo":4,"Network.responseReceived":4,"Network.dataReceived":7,"Network.loadingFinished":4}`
- ours methods: `{"Network.requestWillBeSent":4,"Network.requestWillBeSentExtraInfo":4,"Network.responseReceivedExtraInfo":4,"Network.responseReceived":4,"Network.dataReceived":4,"Network.loadingFinished":4}`
- requestWillBeSent chaining: Chrome 4 (0 with redirectResponse) / ours 4 (0 with redirectResponse)
- responseReceived: Chrome 4 / ours 4; loadingFinished: Chrome 4 / ours 4
- id shapes:
  - `requestIdShape`: chrome=["NDNANECENDNBAFNDABNFFBNDNEN","N.N"] ours=["NeNcaeeNeNfcNcfaNcNab","N.N"]
  - `loaderIdShape`: chrome=["NDNANECENDNBAFNDABNFFBNDNEN"] ours=["NeNcaeeNeNfcNcfaNcNab"]
  - `frameIdShape`: chrome=["ACDANCCCNENANFFNBANF"] ours=["NmNbNvenyrNsNqjnkqrdteyz"]
- monotonicity: chrome ts=false wall=true; ours ts=true wall=true
- ordering:
  - chrome: `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → requestWillBeSent#1 → requestWillBeSent#2 → requestWillBeSent#3 → responseReceived#1 → dataReceived#1 → loadingFinished#0 → dataReceived#1 → loadingFinished#1 → responseReceived#2 → dataReceived#2 → dataReceived#2 → loadingFinished#2 → requestWillBeSentExtraInfo#1 → requestWillBeSentExtraInfo#2 → responseReceivedExtraInfo#1 → responseReceivedExtraInfo#2 → requestWillBeSentExtraInfo#3 → responseReceivedExtraInfo#3 → responseReceived#3 → dataReceived#3 → dataReceived#3 → loadingFinished#3`
  - ours:   `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0 → requestWillBeSent#1 → requestWillBeSentExtraInfo#1 → responseReceivedExtraInfo#1 → responseReceived#1 → dataReceived#1 → loadingFinished#1 → requestWillBeSent#2 → requestWillBeSentExtraInfo#2 → responseReceivedExtraInfo#2 → responseReceived#2 → dataReceived#2 → loadingFinished#2 → requestWillBeSent#3 → requestWillBeSentExtraInfo#3 → responseReceivedExtraInfo#3 → responseReceived#3 → dataReceived#3 → loadingFinished#3`
- field divergences:
  - `Network.requestWillBeSent[0]` extra=[networkIdShape]
  - `Network.requestWillBeSent[1]` extra=[networkIdShape]
  - `Network.requestWillBeSent[2]` extra=[networkIdShape]
  - `Network.requestWillBeSent[3]` extra=[networkIdShape]
  - `Network.requestWillBeSentExtraInfo[1]` missing=[clientSecurityState.initiatorIsSecureContext, clientSecurityState.initiatorIPAddressSpace, clientSecurityState.privateNetworkRequestPolicy]
  - `Network.requestWillBeSentExtraInfo[2]` missing=[clientSecurityState.initiatorIsSecureContext, clientSecurityState.initiatorIPAddressSpace, clientSecurityState.privateNetworkRequestPolicy]
  - `Network.requestWillBeSentExtraInfo[3]` missing=[clientSecurityState.initiatorIsSecureContext, clientSecurityState.initiatorIPAddressSpace, clientSecurityState.privateNetworkRequestPolicy]

### redirect-chain

- URL: `http://127.0.0.1:9500/chrome-ref/redirect-start.html`
- events: Chrome 12 / ours 12
- Chrome methods: `{"Network.requestWillBeSent":3,"Network.requestWillBeSentExtraInfo":3,"Network.responseReceivedExtraInfo":3,"Network.responseReceived":1,"Network.dataReceived":1,"Network.loadingFinished":1}`
- ours methods: `{"Network.requestWillBeSent":3,"Network.requestWillBeSentExtraInfo":3,"Network.responseReceivedExtraInfo":3,"Network.responseReceived":1,"Network.dataReceived":1,"Network.loadingFinished":1}`
- requestWillBeSent chaining: Chrome 3 (2 with redirectResponse) / ours 3 (2 with redirectResponse)
- responseReceived: Chrome 1 / ours 1; loadingFinished: Chrome 1 / ours 1
- id shapes:
  - `requestIdShape`: chrome=["NBENAABFDNFNADBNCNBDFN"] ours=["NdNeNbNaNeNaeNdNcNd"]
  - `loaderIdShape`: chrome=["NBENAABFDNFNADBNCNBDFN"] ours=["NdNeNbNaNeNaeNdNcNd"]
  - `frameIdShape`: chrome=["CBNFNCEANENFNFNDFNB"] ours=["NmNbNvhNfevNhNetfrkNpx"]
- monotonicity: chrome ts=false wall=true; ours ts=true wall=true
- ordering:
  - chrome: `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → requestWillBeSent#0 → responseReceivedExtraInfo#0 → requestWillBeSentExtraInfo#0 → requestWillBeSent#0 → responseReceivedExtraInfo#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0`
  - ours:   `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0`
- field divergences:
  - `Network.requestWillBeSent[0]` extra=[networkIdShape]
  - `Network.requestWillBeSent[1]` extra=[networkIdShape]
  - `Network.requestWillBeSent[2]` extra=[networkIdShape]

### xhr

- URL: `http://127.0.0.1:9500/chrome-ref/xhr.html`
- events: Chrome 13 / ours 12
- Chrome methods: `{"Network.requestWillBeSent":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.responseReceived":2,"Network.dataReceived":3,"Network.loadingFinished":2}`
- ours methods: `{"Network.requestWillBeSent":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.responseReceived":2,"Network.dataReceived":2,"Network.loadingFinished":2}`
- requestWillBeSent chaining: Chrome 2 (0 with redirectResponse) / ours 2 (0 with redirectResponse)
- responseReceived: Chrome 2 / ours 2; loadingFinished: Chrome 2 / ours 2
- id shapes:
  - `requestIdShape`: chrome=["NANANFDDNFEANFNDFNDCA","N.N"] ours=["fdcNcNdNfbNbNeeNaNaN","N.N"]
  - `loaderIdShape`: chrome=["NANANFDDNFEANFNDFNDCA"] ours=["fdcNcNdNfbNbNeeNaNaN"]
  - `frameIdShape`: chrome=["NENENCNANENDNCCN"] ours=["NmNbNvkpcvNhpNrNqznkNyghy"]
- monotonicity: chrome ts=false wall=true; ours ts=true wall=true
- ordering:
  - chrome: `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → requestWillBeSent#1 → loadingFinished#0 → requestWillBeSentExtraInfo#1 → responseReceivedExtraInfo#1 → responseReceived#1 → dataReceived#1 → dataReceived#1 → loadingFinished#1`
  - ours:   `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0 → requestWillBeSent#1 → requestWillBeSentExtraInfo#1 → responseReceivedExtraInfo#1 → responseReceived#1 → dataReceived#1 → loadingFinished#1`
- field divergences:
  - `Network.requestWillBeSent[0]` extra=[networkIdShape]
  - `Network.requestWillBeSent[1]` extra=[networkIdShape]
  - `Network.requestWillBeSentExtraInfo[1]` missing=[clientSecurityState.initiatorIsSecureContext, clientSecurityState.initiatorIPAddressSpace, clientSecurityState.privateNetworkRequestPolicy]

### fetch

- URL: `http://127.0.0.1:9500/chrome-ref/fetch.html`
- events: Chrome 12 / ours 12
- Chrome methods: `{"Network.requestWillBeSent":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.responseReceived":2,"Network.dataReceived":2,"Network.loadingFinished":2}`
- ours methods: `{"Network.requestWillBeSent":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.responseReceived":2,"Network.dataReceived":2,"Network.loadingFinished":2}`
- requestWillBeSent chaining: Chrome 2 (0 with redirectResponse) / ours 2 (0 with redirectResponse)
- responseReceived: Chrome 2 / ours 2; loadingFinished: Chrome 2 / ours 2
- id shapes:
  - `requestIdShape`: chrome=["DAENCNANBCNBNBD","N.N"] ours=["bNdNfNbNbeNcNfbNdaNbN","N.N"]
  - `loaderIdShape`: chrome=["DAENCNANBCNBNBD"] ours=["bNdNfNbNbeNcNfbNdaNbN"]
  - `frameIdShape`: chrome=["FNBNDNCNFBNEANANEAC"] ours=["NmNbNvpNdzaNsnnwztkNbNgm"]
- monotonicity: chrome ts=false wall=true; ours ts=true wall=true
- ordering:
  - chrome: `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → requestWillBeSent#1 → loadingFinished#0 → requestWillBeSentExtraInfo#1 → responseReceivedExtraInfo#1 → responseReceived#1 → dataReceived#1 → loadingFinished#1`
  - ours:   `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0 → requestWillBeSent#1 → requestWillBeSentExtraInfo#1 → responseReceivedExtraInfo#1 → responseReceived#1 → dataReceived#1 → loadingFinished#1`
- field divergences:
  - `Network.requestWillBeSent[0]` extra=[networkIdShape]
  - `Network.requestWillBeSent[1]` extra=[networkIdShape]
  - `Network.requestWillBeSentExtraInfo[1]` missing=[clientSecurityState.initiatorIsSecureContext, clientSecurityState.initiatorIPAddressSpace, clientSecurityState.privateNetworkRequestPolicy]

### iframe

- URL: `http://127.0.0.1:9500/chrome-ref/iframe.html`
- events: Chrome 12 / ours 12
- Chrome methods: `{"Network.requestWillBeSent":2,"Network.responseReceived":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.dataReceived":2,"Network.loadingFinished":2}`
- ours methods: `{"Network.requestWillBeSent":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.responseReceived":2,"Network.dataReceived":2,"Network.loadingFinished":2}`
- requestWillBeSent chaining: Chrome 2 (0 with redirectResponse) / ours 2 (0 with redirectResponse)
- responseReceived: Chrome 2 / ours 2; loadingFinished: Chrome 2 / ours 2
- id shapes:
  - `requestIdShape`: chrome=["ANEENANCANANBENANENA","NANDCCNCNENCNANDNAND"] ours=["NdcfebcNceNcdfNcNffNba","N.N"]
  - `loaderIdShape`: chrome=["ANEENANCANANBENANENA","NANDCCNCNENCNANDNAND"] ours=["NdcfebcNceNcdfNcNffNba"]
  - `frameIdShape`: chrome=["ENEFNBNDNENBNFFNBEN","NANCFNBNBNFNANDNFNADDNABN"] ours=["NmNbNvrpgwsNyNcjvgkykNss"]
- monotonicity: chrome ts=false wall=true; ours ts=true wall=true
- ordering:
  - chrome: `requestWillBeSent#0 → responseReceived#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → dataReceived#0 → requestWillBeSent#1 → loadingFinished#0 → requestWillBeSentExtraInfo#1 → responseReceivedExtraInfo#1 → responseReceived#1 → dataReceived#1 → loadingFinished#1`
  - ours:   `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0 → requestWillBeSent#1 → requestWillBeSentExtraInfo#1 → responseReceivedExtraInfo#1 → responseReceived#1 → dataReceived#1 → loadingFinished#1`
- field divergences:
  - `Network.requestWillBeSent[0]` extra=[networkIdShape]
  - `Network.requestWillBeSent[1]` extra=[networkIdShape]
  - `Network.requestWillBeSentExtraInfo[1]` missing=[clientSecurityState.initiatorIsSecureContext, clientSecurityState.initiatorIPAddressSpace, clientSecurityState.privateNetworkRequestPolicy]

### data-url

- URL: `data:text/html;charset=utf-8,%3Ch1%3Edata-url-target%3C%2Fh1%3E`
- events: Chrome 4 / ours 6
- Chrome methods: `{"Network.requestWillBeSent":1,"Network.responseReceived":1,"Network.dataReceived":1,"Network.loadingFinished":1}`
- ours methods: `{"Network.requestWillBeSent":1,"Network.requestWillBeSentExtraInfo":1,"Network.responseReceivedExtraInfo":1,"Network.responseReceived":1,"Network.dataReceived":1,"Network.loadingFinished":1}`
- requestWillBeSent chaining: Chrome 1 (0 with redirectResponse) / ours 1 (0 with redirectResponse)
- responseReceived: Chrome 1 / ours 1; loadingFinished: Chrome 1 / ours 1
- id shapes:
  - `requestIdShape`: chrome=["CANFNFBNANBNCNDNENACNA"] ours=["NeNbddNeeNeNaNfdNc"]
  - `loaderIdShape`: chrome=["CANFNFBNANBNCNDNENACNA"] ours=["NeNbddNeeNeNaNfdNc"]
  - `frameIdShape`: chrome=["BNEDNFNFNFNCAANBNCNFN"] ours=["NmNbNvvNwNrmbNxnNpqN"]
- monotonicity: chrome ts=false wall=true; ours ts=true wall=true
- ordering:
  - chrome: `requestWillBeSent#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0`
  - ours:   `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0`
- field divergences:
  - `Network.requestWillBeSent[0]` extra=[networkIdShape]
  - `Network.responseReceived[0]` extra=[response.responseTime, response.timing]

### post-form

- URL: `http://127.0.0.1:9500/chrome-ref/post-form.html`
- events: Chrome 12 / ours 12
- Chrome methods: `{"Network.requestWillBeSent":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.responseReceived":2,"Network.dataReceived":2,"Network.loadingFinished":2}`
- ours methods: `{"Network.requestWillBeSent":2,"Network.requestWillBeSentExtraInfo":2,"Network.responseReceivedExtraInfo":2,"Network.responseReceived":2,"Network.dataReceived":2,"Network.loadingFinished":2}`
- requestWillBeSent chaining: Chrome 2 (0 with redirectResponse) / ours 2 (0 with redirectResponse)
- responseReceived: Chrome 2 / ours 2; loadingFinished: Chrome 2 / ours 2
- id shapes:
  - `requestIdShape`: chrome=["NENAFNCNBNBNANEN","NCCENDNDBNENEAFN"] ours=["NcNeNaNeNcdfNdNcN","N.N"]
  - `loaderIdShape`: chrome=["NENAFNCNBNBNANEN","NCCENDNDBNENEAFN"] ours=["NcNeNaNeNcdfNdNcN"]
  - `frameIdShape`: chrome=["NCBNDNANANDNABNENCNCN"] ours=["NmNbNvxptpjNeNpjdapnNbN"]
- monotonicity: chrome ts=false wall=true; ours ts=true wall=true
- field divergences:
  - `Network.requestWillBeSent[0]` extra=[networkIdShape]
  - `Network.requestWillBeSent[1]` extra=[networkIdShape]
  - `Network.requestWillBeSentExtraInfo[1]` missing=[clientSecurityState.initiatorIsSecureContext, clientSecurityState.initiatorIPAddressSpace, clientSecurityState.privateNetworkRequestPolicy]

### missing-404

- URL: `http://127.0.0.1:9500/chrome-ref/nope.html`
- events: Chrome 6 / ours 6
- Chrome methods: `{"Network.requestWillBeSent":1,"Network.requestWillBeSentExtraInfo":1,"Network.responseReceived":1,"Network.responseReceivedExtraInfo":1,"Network.dataReceived":1,"Network.loadingFinished":1}`
- ours methods: `{"Network.requestWillBeSent":1,"Network.requestWillBeSentExtraInfo":1,"Network.responseReceivedExtraInfo":1,"Network.responseReceived":1,"Network.dataReceived":1,"Network.loadingFinished":1}`
- requestWillBeSent chaining: Chrome 1 (0 with redirectResponse) / ours 1 (0 with redirectResponse)
- responseReceived: Chrome 1 / ours 1; loadingFinished: Chrome 1 / ours 1
- id shapes:
  - `requestIdShape`: chrome=["BCNDFNBNCNDENDCNBNEEENBN"] ours=["NfNafebcaaNcNddN"]
  - `loaderIdShape`: chrome=["BCNDFNBNCNDENDCNBNEEENBN"] ours=["NfNafebcaaNcNddN"]
  - `frameIdShape`: chrome=["FCNENCDBENFANDNFNDN"] ours=["NmNbNwNyemNwNvxNrcmerwtk"]
- monotonicity: chrome ts=false wall=true; ours ts=true wall=true
- ordering:
  - chrome: `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceived#0 → responseReceivedExtraInfo#0 → dataReceived#0 → loadingFinished#0`
  - ours:   `requestWillBeSent#0 → requestWillBeSentExtraInfo#0 → responseReceivedExtraInfo#0 → responseReceived#0 → dataReceived#0 → loadingFinished#0`
- field divergences:
  - `Network.requestWillBeSent[0]` extra=[networkIdShape]
