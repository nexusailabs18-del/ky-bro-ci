//! KYVELIX-W166A: CORB / ORB / nosniff enforcement on the real response path.
//!
//! The unit tests in `src/corb.rs` prove the decision tables. This file proves
//! the *wiring*: a real [`Client`] fetch against a loopback fixture server
//! that serves scripted `Content-Type` / `X-Content-Type-Options` / body
//! combinations, with a Fetch Metadata initiator that makes the request
//! cross-origin `no-cors` — the only shape CORB and ORB apply to.
//!
//! Three outcomes are observable through [`Client::fetch_once`]:
//!
//! | outcome | what the caller sees | what the page sees |
//! |---|---|---|
//! | `Pass` | `Ok(resp)` with the original body | the resource loaded |
//! | `CorbEmptyBody` | `Ok(resp)`, status 200, empty body | `<script>` fired `load` |
//! | `OrbError` | `Err(NetError::BlockedByOrb)` | `<script>` fired `error` |
//!
//! The expected-outcome table below is transcribed from the WPT
//! `fetch/corb/` suite (which is the executable contract) and from the Fetch
//! Standard / ORB explainer algorithms, **not** from the implementation — so a
//! regression in either the tables or the wiring shows up here as a mismatch.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use net::corb::ResponseEnforcement;
use net::error::NetError;
use net::fetch_metadata::{FetchDest, FetchMetadata, FetchMode, Origin};
use net::{Client, ClientConfig, Request};
use url::Url;

/// How long the fixture server blocks on a read before giving up, so a server
/// thread can never outlive its test.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the fixture server keeps accepting before giving up. Bounded so a
/// client that opens fewer connections than the test expects cannot hang it.
const SERVER_TIMEOUT: Duration = Duration::from_secs(60);

/// A page origin that is never the fixture server's origin.
const INITIATOR: &str = "http://initiator.example/";

// ---------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------

/// `window.has_executed_script = true;` — the body every corb/ script fixture
/// uses, and the shape ORB's "parses as JavaScript" step is looking for.
const JS_BODY: &[u8] = b"window.has_executed_script = true;";
/// A minimal HTML document: matches the `<!DOCTYPE HTML` sniffing row.
const HTML_BODY: &[u8] = b"<!DOCTYPE html>\n<html><body><p>hi</p></body></html>\n";
/// A stylesheet. Starts with `#`, so it is neither HTML nor JavaScript.
const CSS_BODY: &[u8] = b"#header { color: red; }\n";
/// The first bytes of a real 1x1 PNG (the signature is all the sniffers read).
const PNG_BODY: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01";
/// An SVG image: not an HTML signature, not an image signature, not JS.
const SVG_BODY: &[u8] =
    b"<svg width=\"920\" height=\"625\" xmlns=\"http://www.w3.org/2000/svg\">\n<rect/>\n</svg>\n";
/// `html-js-polyglot.js`: opens with `<!--`, a JavaScript line comment, so it
/// is valid JavaScript *and* valid HTML.
const POLYGLOT_BODY: &[u8] = b"<!--/*--><html><body><script type=\"text/javascript\"><!--//*/\nwindow['p'] = true;\n//--></script></body></html>";
/// `style-css-with-json-parser-breaker`: a CSS body behind an XSSI prefix.
const JSON_PARSER_BREAKER_BODY: &[u8] = b"))}'\n{}\n#header { color: red; }\n";
/// A 16-byte ISO base media file head whose compatible-brand list contains
/// `mp4`, so it matches the MP4 signature.
const MP4_BODY: &[u8] = b"\x00\x00\x00\x14ftypisom\x00\x00\x00\x00mp41";

// ---------------------------------------------------------------------------
// The scripted response table
// ---------------------------------------------------------------------------

/// One scripted response: what the fixture server sends for `/c/<name>`.
struct Case {
    name: &'static str,
    /// `None` omits the header entirely (a response with no `Content-Type`).
    content_type: Option<&'static str>,
    nosniff: bool,
    body: &'static [u8],
}

const fn case(
    name: &'static str,
    content_type: Option<&'static str>,
    nosniff: bool,
    body: &'static [u8],
) -> Case {
    Case { name, content_type, nosniff, body }
}

/// Every combination the W166A brief asks for: script / image / audio / video
/// destinations crossed with `text/plain`, `application/json`, `image/png`,
/// `text/html`, `application/octet-stream` and friends, with and without
/// `nosniff`, and with bodies that agree or disagree with the label.
const CASES: &[Case] = &[
    // -- text/plain --------------------------------------------------------
    case("js-plain", Some("text/plain"), false, JS_BODY),
    case("js-plain-nosniff", Some("text/plain"), true, JS_BODY),
    // -- application/json --------------------------------------------------
    case("js-json", Some("application/json"), false, JS_BODY),
    case("html-json", Some("application/json"), false, HTML_BODY),
    case("html-json-nosniff", Some("application/json"), true, HTML_BODY),
    // -- text/html ---------------------------------------------------------
    case("png-html", Some("text/html"), false, PNG_BODY),
    case("png-html-nosniff", Some("text/html"), true, PNG_BODY),
    case("html-html", Some("text/html"), false, HTML_BODY),
    case("html-html-nosniff", Some("text/html"), true, HTML_BODY),
    case("css-html", Some("text/html"), false, CSS_BODY),
    case("css-html-nosniff", Some("text/html"), true, CSS_BODY),
    case("polyglot-html", Some("text/html"), false, POLYGLOT_BODY),
    case("mp4-html", Some("text/html"), false, MP4_BODY),
    // -- text/xml ----------------------------------------------------------
    case("js-xml", Some("text/xml"), false, JS_BODY),
    // -- never-sniffable protected types -----------------------------------
    case("js-csv", Some("text/csv"), false, JS_BODY),
    case("js-csv-nosniff", Some("text/csv"), true, JS_BODY),
    case("js-gzip", Some("application/gzip"), false, JS_BODY),
    case("js-pdf", Some("application/pdf"), false, JS_BODY),
    case("js-zip", Some("application/zip"), false, JS_BODY),
    case("js-event-stream", Some("text/event-stream"), false, JS_BODY),
    // -- image/png and friends ---------------------------------------------
    case("png-png", Some("image/png"), false, PNG_BODY),
    case("png-png-nosniff", Some("image/png"), true, PNG_BODY),
    case("png-octet-stream", Some("application/octet-stream"), false, PNG_BODY),
    case("png-no-content-type", None, true, PNG_BODY),
    // -- text/css ----------------------------------------------------------
    case("css-css", Some("text/css"), false, CSS_BODY),
    case("css-css-nosniff", Some("text/css"), true, CSS_BODY),
    case("jsonpb-css", Some("text/css"), false, JSON_PARSER_BREAKER_BODY),
    // -- JavaScript --------------------------------------------------------
    case("js-js", Some("application/javascript"), false, JS_BODY),
    case("js-js-nosniff", Some("application/javascript"), true, JS_BODY),
    // -- SVG and DASH ------------------------------------------------------
    case("png-dash-nosniff", Some("application/dash+xml"), true, PNG_BODY),
    case("svg-dash", Some("application/dash+xml"), false, SVG_BODY),
    case("svg-svg-nosniff", Some("image/svg+xml"), true, SVG_BODY),
    // -- media -------------------------------------------------------------
    case("png-mp4", Some("video/mp4"), false, PNG_BODY),
    case("mp4-mp4", Some("video/mp4"), false, MP4_BODY),
];

// ---------------------------------------------------------------------------
// Expected outcomes
// ---------------------------------------------------------------------------

/// What the response path should do with a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Pass,
    CorbEmptyBody,
    OrbError,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Pass => "allowed",
            Outcome::CorbEmptyBody => "CORB: empty body",
            Outcome::OrbError => "ORB: network error",
        }
    }
}

/// Which destination class a case is being fetched with. CORB and ORB are
/// destination-blind; only Fetch's nosniff algorithm is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DestClass {
    /// `script` — a script-like destination.
    ScriptLike,
    /// `style`.
    Style,
    /// `image`, `audio`, `video` — the destinations nosniff never applies to.
    MediaOrImage,
}

/// The expected outcome for every `(case, destination class)` pair.
///
/// Transcribed from the WPT `fetch/corb/` suite and the Fetch / ORB
/// algorithms. Where the two disagree the WPT suite wins, because it is the
/// executable contract.
const EXPECTED: &[(&str, Outcome, Outcome, Outcome)] = &[
    // (case, script-like, style, image/audio/video)
    //
    // text/plain + JS: nothing protects it. ORB's last step accepts the
    // JavaScript bytes.
    ("js-plain", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // ...and with nosniff, ORB blocks `text/plain` outright for every
    // destination, while Fetch's nosniff algorithm independently blocks the
    // script-like and style destinations.
    ("js-plain-nosniff", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    // application/json + JS: CORB only blocks a protected label once the bytes
    // confirm it, and JavaScript bytes do not.
    ("js-json", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // ...but HTML bytes do.
    ("html-json", Outcome::CorbEmptyBody, Outcome::CorbEmptyBody, Outcome::CorbEmptyBody),
    // KYVELIX-W217A: nosniff plus a blocklisted label is ORB's step 3d, which
    // now runs BEFORE CORB — so it is a network error, not an empty body.
    // `nosniff.sub.any.js` requires exactly that, and `response_block.
    // tentative.https.html` the same for a never-sniffable type.
    ("html-json-nosniff", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    // text/html + PNG: the image signature wins for ORB.
    ("png-html", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // ...unless nosniff makes CORB trust the label. KYVELIX-W217A: ORB's
    // nosniff step 3d claims it first now, so the block is the harsher one.
    // The observable outcome for `<img>` is the same either way — the image
    // does not render — which is what `img-png-mislabeled-as-html-nosniff`
    // asserts.
    ("png-html-nosniff", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    ("html-html", Outcome::CorbEmptyBody, Outcome::CorbEmptyBody, Outcome::CorbEmptyBody),
    ("html-html-nosniff", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    // text/html + CSS: CORB lets it through (the bytes do not confirm HTML),
    // and ORB rejects it — CSS is not JavaScript.
    // `style-css-mislabeled-as-html.sub.html`.
    ("css-html", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    // ...with nosniff, ORB's step 3d claims it before CORB and the harsher block
    // wins. The stylesheet does not load either way, which is all
    // `style-css-mislabeled-as-html-nosniff.sub.html` observes.
    ("css-html-nosniff", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    // The polyglot is valid JavaScript, so ORB's last step allows it.
    // `script-html-js-polyglot.sub.html`.
    ("polyglot-html", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // An MP4 body behind a text/html label: the media signature blocks it.
    ("mp4-html", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    // text/xml + JS: same shape as application/json + JS.
    ("js-xml", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // The never-sniffable protected types: ORB's step 3b blocks them whatever
    // the destination and whatever the bytes, and it now runs BEFORE CORB, so
    // the verdict is a network error rather than an empty body.
    // `response_block.tentative.https.html` demands exactly that for a
    // cross-origin `text/csv` script, from both the `<script>` and the
    // `fetch()` probe. (`script-resource-with-nonsniffable-types.tentative.
    // sub.html` still wants CORB's empty body — the two WPT suites disagree,
    // which is why both are tentative; see the W217A report.)
    ("js-csv", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    ("js-csv-nosniff", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    ("js-gzip", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    ("js-pdf", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    ("js-zip", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    ("js-event-stream", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    // A correctly labelled PNG, with or without nosniff. Without nosniff
    // nothing in the stack has an opinion.
    ("png-png", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // ...but WITH nosniff, Fetch's own destination-aware rule kicks in: a
    // script-like destination must see a JavaScript MIME type and a style
    // destination must see `text/css` (Fetch §3.6.1 — the same rule that
    // produces Chrome's "Refused to execute script ... its MIME type
    // ('image/png') is not executable, and strict MIME type checking is
    // enabled"). CORB and ORB both allow the bytes; only the label is wrong
    // for these two destinations.
    ("png-png-nosniff", Outcome::OrbError, Outcome::OrbError, Outcome::Pass),
    // `application/octet-stream` + a PNG body: the signature carries it.
    ("png-octet-stream", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // No Content-Type at all + nosniff + a PNG body: the image signature
    // carries it for media destinations, but a script-like or style
    // destination has no label to trust.
    ("png-no-content-type", Outcome::OrbError, Outcome::OrbError, Outcome::Pass),
    // text/css is safelisted outright.
    ("css-css", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // ...but nosniff still requires a script-like destination to see a
    // JavaScript MIME type and a style destination to see `text/css`.
    ("css-css-nosniff", Outcome::OrbError, Outcome::Pass, Outcome::Pass),
    // A CSS body behind a JSON parser breaker is safelisted by its label.
    // `style-css-with-json-parser-breaker.sub.html`.
    ("jsonpb-css", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // A JavaScript MIME type is safelisted, so nosniff is satisfied for
    // script-like destinations — but a style destination wants `text/css`.
    ("js-js", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    ("js-js-nosniff", Outcome::Pass, Outcome::OrbError, Outcome::Pass),
    // KYVELIX-W223A: `application/dash+xml` is on the ORB explainer's
    // `opaque-blocklisted-never-sniffed` list, so a PNG body behind that label
    // is blocked for EVERY destination, image included.
    // `fetch/orb/tentative/img-mime-types-coverage.tentative.sub.html` lists
    // it in `fails`; the old XML exemption used to let this load, and the
    // corb fixture's mirror-image `passes` entry is the subtest that now
    // flips (the two suites demand opposite verdicts for the identical
    // request — see `XML_EXEMPT_FROM_PROTECTION`).
    ("png-dash-nosniff", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    // ...while an SVG body under the same label is blocked: it is neither an
    // image signature nor JavaScript.
    // `img-svg-labeled-as-dash.sub.html`.
    ("svg-dash", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
    // `image/svg+xml` is safelisted, so nosniff is the only thing that can
    // block it — and nosniff does not apply to images.
    ("svg-svg-nosniff", Outcome::OrbError, Outcome::OrbError, Outcome::Pass),
    // A PNG body behind a video/mp4 label: the image signature wins.
    ("png-mp4", Outcome::Pass, Outcome::Pass, Outcome::Pass),
    // A real MP4 body: the audio/video signature blocks it.
    ("mp4-mp4", Outcome::OrbError, Outcome::OrbError, Outcome::OrbError),
];

/// The destinations each class stands for.
fn dests(class: DestClass) -> &'static [FetchDest] {
    match class {
        DestClass::ScriptLike => &[FetchDest::Script, FetchDest::Worker, FetchDest::SharedWorker],
        DestClass::Style => &[FetchDest::Style],
        DestClass::MediaOrImage => &[FetchDest::Image, FetchDest::Audio, FetchDest::Video],
    }
}

fn expected_for(case: &str, class: DestClass) -> Outcome {
    let row = EXPECTED
        .iter()
        .find(|(name, ..)| *name == case)
        .unwrap_or_else(|| panic!("no expected outcome recorded for case {case:?}"));
    match class {
        DestClass::ScriptLike => row.1,
        DestClass::Style => row.2,
        DestClass::MediaOrImage => row.3,
    }
}

// ---------------------------------------------------------------------------
// Fixture server
// ---------------------------------------------------------------------------

/// Serve `expected` requests, answering each from [`CASES`] or [`GATE_CASES`]
/// according to its path (`/c/<case name>`).
///
/// Every response is `Connection: close`, so one request == one connection and
/// the assertion side never has to guess which response belongs to which
/// request.
///
/// The accept loop is non-blocking and deadline-bounded, so a client that opens
/// fewer connections than expected (or a pooled-connection retry that opens an
/// extra one) can never hang the test.
fn scripted_server(listener: TcpListener, expected: usize) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let deadline = Instant::now() + SERVER_TIMEOUT;
        let mut served = 0usize;
        while served < expected && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            stream.set_nonblocking(false).ok();
            stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
            let mut buf: Vec<u8> = Vec::new();
            let Some(head) = read_request(&mut stream, &mut buf) else {
                let _ = stream.shutdown(Shutdown::Both);
                continue;
            };
            let path = request_path(&head);
            let Some(c) = CASES
                .iter()
                .chain(GATE_CASES.iter())
                .find(|c| path.ends_with(&format!("/{}", c.name)))
            else {
                // An unknown path is a test bug, not a fixture: answer 404 so
                // the failure is legible instead of a hang.
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.shutdown(Shutdown::Both);
                continue;
            };
            let mut resp = String::from("HTTP/1.1 200 OK\r\n");
            if let Some(ct) = c.content_type {
                resp.push_str(&format!("Content-Type: {ct}\r\n"));
            }
            if c.nosniff {
                resp.push_str("X-Content-Type-Options: nosniff\r\n");
            }
            resp.push_str(&format!("Content-Length: {}\r\n", c.body.len()));
            resp.push_str("Connection: close\r\n\r\n");
            if stream.write_all(resp.as_bytes()).is_err() || stream.write_all(c.body).is_err() {
                continue;
            }
            let _ = stream.shutdown(Shutdown::Both);
            served += 1;
        }
    })
}

/// Read one complete request head off `stream` (`buf` carries over-read bytes).
fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<String> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let cl = content_length(&head).unwrap_or(0);
            let total = end + 4 + cl;
            while buf.len() < total {
                match stream.read(&mut chunk) {
                    Ok(0) => return None,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => return None,
                }
            }
            let full = String::from_utf8_lossy(&buf[..total]).to_string();
            buf.drain(..total);
            return Some(full);
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())
            .flatten()
    })
}

/// The request target of a request head (`GET /c/foo HTTP/1.1` → `/c/foo`).
fn request_path(head: &str) -> &str {
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
}

// ---------------------------------------------------------------------------
// Request construction
// ---------------------------------------------------------------------------

/// A cross-origin `no-cors` request, which is the only shape CORB/ORB apply to.
fn cross_origin_request(url: Url, dest: FetchDest) -> Request {
    let mut req = Request::get(url.clone());
    let meta = FetchMetadata::new(url, dest, FetchMode::NoCors)
        .with_initiator(Origin::from_url(&Url::parse(INITIATOR).unwrap()));
    req.fetch_metadata = Some(meta);
    req
}

/// What the response path did with one response, as observed by the caller.
fn observe(client: &mut Client, req: &Request) -> Outcome {
    match client.fetch_once(req) {
        Ok(resp) if resp.status == 200 && resp.body.is_empty() => Outcome::CorbEmptyBody,
        Ok(_) => Outcome::Pass,
        Err(NetError::BlockedByOrb) => Outcome::OrbError,
        Err(other) => panic!("unexpected transport error: {other}"),
    }
}

// ---------------------------------------------------------------------------
// The matrix
// ---------------------------------------------------------------------------

/// Run every `(case, destination class)` pair against the fixture server and
/// compare with [`EXPECTED`].
fn run_matrix(class: DestClass) {
    let dests = dests(class);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let server = scripted_server(listener.try_clone().expect("clone listener"), CASES.len() * dests.len());

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let mut mismatches: Vec<String> = Vec::new();

    for c in CASES {
        let url = Url::parse(&format!("http://127.0.0.1:{port}/c/{}", c.name)).unwrap();
        for dest in dests {
            let req = cross_origin_request(url.clone(), *dest);
            let got = observe(&mut client, &req);
            let want = expected_for(c.name, class);
            if got != want {
                mismatches.push(format!(
                    "  {:<22} dest={:<14} expected {} but got {}",
                    c.name,
                    dest.as_str(),
                    want.label(),
                    got.label()
                ));
            }
        }
    }

    drop(client);
    server.join().expect("fixture server exits");

    assert!(
        mismatches.is_empty(),
        "{} of {} (case, destination) pairs disagreed with the expected table:\n{}",
        mismatches.len(),
        CASES.len() * dests.len(),
        mismatches.join("\n")
    );
}

#[test]
fn corb_orb_matrix_script_like_destinations() {
    run_matrix(DestClass::ScriptLike);
}

#[test]
fn corb_orb_matrix_style_destination() {
    run_matrix(DestClass::Style);
}

#[test]
fn corb_orb_matrix_image_audio_video_destinations() {
    run_matrix(DestClass::MediaOrImage);
}

// ---------------------------------------------------------------------------
// The gates: same-origin, cors, and no metadata
// ---------------------------------------------------------------------------

/// The cases the gate tests fetch. Kept separate from [`CASES`] so the matrix
/// above stays exactly the brief's mime/destination cross product.
const GATE_CASES: &[Case] = &[
    case("blockable", Some("text/html"), true, HTML_BODY),
    case("gate-csv", Some("text/csv"), false, JS_BODY),
    case("gate-css-html", Some("text/html"), false, CSS_BODY),
    case("gate-js-plain-nosniff", Some("text/plain"), true, JS_BODY),
];

/// Every gate must let a CORB-blockable response through untouched.
fn assert_gate_passes(build: impl Fn(Url, FetchDest) -> Request) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let server = scripted_server(listener.try_clone().expect("clone listener"), GATE_CASES.len());

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    for c in GATE_CASES {
        let url = Url::parse(&format!("http://127.0.0.1:{port}/c/{}", c.name)).unwrap();
        let req = build(url, FetchDest::Script);
        let resp = client.fetch_once(&req).unwrap_or_else(|e| panic!("{}: {e}", c.name));
        assert_eq!(resp.status, 200, "{}", c.name);
        assert_eq!(resp.body, c.body, "{}: body must arrive untouched", c.name);
    }

    drop(client);
    server.join().expect("fixture server exits");
}

#[test]
fn same_origin_is_never_blocked() {
    // The initiator IS the fixture origin, so there is no cross-origin
    // relationship to protect.
    assert_gate_passes(|url, dest| {
        let port = url.port().unwrap();
        let mut req = Request::get(url.clone());
        let meta = FetchMetadata::new(url, dest, FetchMode::NoCors)
            .with_initiator(Origin::from_url(&Url::parse(&format!("http://127.0.0.1:{port}")).unwrap()));
        req.fetch_metadata = Some(meta);
        req
    });
}

#[test]
fn cors_mode_is_never_blocked() {
    // A `cors` response has already been vetted by the CORS check.
    assert_gate_passes(|url, dest| {
        let mut req = Request::get(url.clone());
        let meta = FetchMetadata::new(url, dest, FetchMode::Cors)
            .with_initiator(Origin::from_url(&Url::parse(INITIATOR).unwrap()));
        req.fetch_metadata = Some(meta);
        req
    });
}

#[test]
fn a_request_with_no_metadata_is_never_blocked() {
    // The `Request` default: no initiator means no cross-origin relationship,
    // which is what keeps every pre-W166A caller behaving exactly as before.
    assert_gate_passes(|url, _dest| Request::get(url));
}

#[test]
fn a_navigation_is_never_blocked() {
    // A navigation is not an opaque resource read.
    assert_gate_passes(|url, dest| {
        let mut req = Request::get(url.clone());
        let meta = FetchMetadata::new(url, dest, FetchMode::Navigate)
            .with_initiator(Origin::from_url(&Url::parse(INITIATOR).unwrap()));
        req.fetch_metadata = Some(meta);
        req
    });
}

// ---------------------------------------------------------------------------
// What a block looks like on the wire
// ---------------------------------------------------------------------------

#[test]
fn a_corb_block_is_an_empty_200_that_keeps_the_declared_type() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let server = scripted_server(listener.try_clone().expect("clone listener"), 1);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    // KYVELIX-W217A: `text/html` + `nosniff` is ORB's step 3d now and never
    // reaches CORB, so the empty-body verdict is exercised with a label CORB
    // still claims from the BODY: `application/json` whose bytes are plainly
    // HTML (`html-json` in the matrix above).
    let url = Url::parse(&format!("http://127.0.0.1:{port}/c/html-json")).unwrap();
    let req = cross_origin_request(url, FetchDest::Script);
    let resp = client.fetch_once(&req).expect("a CORB block is not a transport error");

    // The page sees a resource that loaded and did nothing: `<script>` fires
    // `load`, `fetch()` resolves with `text() === ""`.
    assert_eq!(resp.status, 200);
    assert_eq!(resp.reason, "OK");
    assert!(resp.body.is_empty());
    assert_eq!(resp.header("Content-Length"), Some("0"));
    // The declared type survives, so a page that inspects the headers sees
    // what it would have seen anyway.
    assert_eq!(resp.header("Content-Type"), Some("application/json"));

    drop(client);
    server.join().expect("fixture server exits");
}

#[test]
fn an_orb_block_is_a_transport_error() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let server = scripted_server(listener.try_clone().expect("clone listener"), 1);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/c/css-html")).unwrap();
    let req = cross_origin_request(url, FetchDest::Style);
    let err = client.fetch_once(&req).expect_err("an ORB block must fail the fetch");
    assert!(matches!(err, NetError::BlockedByOrb), "got {err}");

    drop(client);
    server.join().expect("fixture server exits");
}

#[test]
fn the_enforcement_enum_is_exported_and_exhaustive() {
    // A compile-time proof that the three outcomes are distinguishable, which
    // is what the CDP layer needs to map them onto page-visible events.
    assert_eq!(ResponseEnforcement::Pass.is_blocked(), false);
    assert_eq!(ResponseEnforcement::CorbEmptyBody.is_blocked(), true);
    assert_eq!(ResponseEnforcement::OrbError.is_blocked(), true);
    assert_ne!(ResponseEnforcement::CorbEmptyBody, ResponseEnforcement::OrbError);
}