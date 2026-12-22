//! KYVELIX-W150A: Fetch Metadata request headers (`Sec-Fetch-*`).
//!
//! Implements the [Fetch Metadata Request Headers] spec and mirrors Chrome's
//! own implementation (`services/network/sec_header_helpers.cc`, Chrome 131)
//! closely enough that the values on the wire are indistinguishable:
//!
//! * `Sec-Fetch-Site` — the relationship between the request's **initiator
//!   origin** and every URL in the request's redirect chain. Chrome takes the
//!   *maximum* relation over the chain (`same-origin` < `same-site` <
//!   `cross-site`), which is what the spec's "break at the first cross-site
//!   URL" rule computes. A request with **no initiator origin** (anything the
//!   browser itself starts — an address-bar navigation, an extension, a
//!   download) reports `none`.
//! * `Sec-Fetch-Mode` — Fetch's request mode, verbatim.
//! * `Sec-Fetch-User` — `?1`, but only for a navigation request that has user
//!   activation (spec §2.4; Chrome reaches the same result because only
//!   navigations ever carry activation).
//! * `Sec-Fetch-Dest` — Fetch's request destination; Fetch's *empty*
//!   destination serialises as the literal token `empty`.
//! * `Sec-Fetch-Storage-Access` — only when the request is credentialed
//!   (`credentials: include`); omitted entirely otherwise.
//!
//! The whole append is skipped when the request's **current** URL is not
//! [potentially trustworthy], so a plain-`http` origin never sees any of them
//! (and a redirect that drops from `https` to `http` loses them — see
//! [`crate::client::redirect_request`], which mirrors Chrome's
//! `MaybeRemoveSecHeaders`).
//!
//! # Wire position
//!
//! The spec appends in the order Dest, Mode, Site, User; that order governs
//! **value computation** only. Chrome's actual wire order (captured in
//! `tests/fixtures/request-will-be-sent/wire-order.json` and
//! `tests/chrome-reference/chrome/h2.json`) is
//!
//! ```text
//! ... Accept, sec-fetch-site, sec-fetch-mode, sec-fetch-user, sec-fetch-dest, Accept-Encoding
//! ```
//!
//! so [`splice`] inserts the group immediately after `accept` (and before
//! `Accept-Encoding` / `Referer`), which is where Chrome puts it. h2/h3
//! lowercase the names (RFC 9113 §8.2.1 / RFC 9114 §4.2); h1 keeps Chrome's
//! `Sec-Fetch-*` casing.
//!
//! [Fetch Metadata Request Headers]: https://w3c.github.io/webappsec-fetch-metadata/
//! [potentially trustworthy]: https://w3c.github.io/webappsec-secure-contexts/#potentially-trustworthy-origin

use std::collections::HashMap;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::OnceLock;

use url::Url;

use crate::headers::Headers;

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// `Sec-Fetch-Site`: the relationship between the initiator origin and the
/// request's URL chain.
///
/// The `Ord` is the relation STRENGTH (`same-origin` < `same-site` <
/// `cross-site`), which is what [`FetchMetadata::site`] maximises over the
/// chain. [`FetchSite::None`] is a sentinel for "no initiator at all" and never
/// participates in that comparison — it is returned before the walk starts —
/// so its position in the ordering is meaningless.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FetchSite {
    SameOrigin,
    SameSite,
    CrossSite,
    /// No initiator origin at all — a browser-initiated request.
    None,
}

impl FetchSite {
    /// Chrome's wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            FetchSite::SameOrigin => "same-origin",
            FetchSite::SameSite => "same-site",
            FetchSite::CrossSite => "cross-site",
            FetchSite::None => "none",
        }
    }
}

/// `Sec-Fetch-Dest`: Fetch's request destination.
///
/// The variant list mirrors Chrome's `network::mojom::RequestDestination`
/// (`services/network/public/cpp/request_destination.cc`). [`FetchDest::Empty`]
/// is Fetch's *empty* destination and serialises as the literal token `empty`
/// (`EmptyRequestDestinationOption::kUseFiveCharEmptyString`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchDest {
    Empty,
    Audio,
    AudioWorklet,
    Document,
    Embed,
    Font,
    Frame,
    Iframe,
    Image,
    Json,
    Manifest,
    Object,
    PaintWorklet,
    Report,
    Script,
    ServiceWorker,
    SharedWorker,
    Style,
    Track,
    Video,
    WebBundle,
    Worker,
    Xslt,
    FencedFrame,
    WebIdentity,
    EmailVerification,
    CompressionDictionary,
    SpeculationRules,
    Text,
}

impl FetchDest {
    /// Chrome's wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            FetchDest::Empty => "empty",
            FetchDest::Audio => "audio",
            FetchDest::AudioWorklet => "audioworklet",
            FetchDest::Document => "document",
            FetchDest::Embed => "embed",
            FetchDest::Font => "font",
            FetchDest::Frame => "frame",
            FetchDest::Iframe => "iframe",
            FetchDest::Image => "image",
            FetchDest::Json => "json",
            FetchDest::Manifest => "manifest",
            FetchDest::Object => "object",
            FetchDest::PaintWorklet => "paintworklet",
            FetchDest::Report => "report",
            FetchDest::Script => "script",
            FetchDest::ServiceWorker => "serviceworker",
            FetchDest::SharedWorker => "sharedworker",
            FetchDest::Style => "style",
            FetchDest::Track => "track",
            FetchDest::Video => "video",
            FetchDest::WebBundle => "webbundle",
            FetchDest::Worker => "worker",
            FetchDest::Xslt => "xslt",
            FetchDest::FencedFrame => "fencedframe",
            FetchDest::WebIdentity => "webidentity",
            FetchDest::EmailVerification => "email-verification",
            FetchDest::CompressionDictionary => "compression-dictionary",
            FetchDest::SpeculationRules => "speculationrules",
            FetchDest::Text => "text",
        }
    }

    /// Parse Fetch's destination string (as the JS shim hands it over). The
    /// empty string is Fetch's empty destination, NOT an error, and the
    /// serialised token `empty` round-trips too.
    pub fn from_wire(s: &str) -> Option<Self> {
        Some(match s {
            "" | "empty" => FetchDest::Empty,
            "audio" => FetchDest::Audio,
            "audioworklet" => FetchDest::AudioWorklet,
            "document" => FetchDest::Document,
            "embed" => FetchDest::Embed,
            "font" => FetchDest::Font,
            "frame" => FetchDest::Frame,
            "iframe" => FetchDest::Iframe,
            "image" => FetchDest::Image,
            "json" => FetchDest::Json,
            "manifest" => FetchDest::Manifest,
            "object" => FetchDest::Object,
            "paintworklet" => FetchDest::PaintWorklet,
            "report" => FetchDest::Report,
            "script" => FetchDest::Script,
            "serviceworker" => FetchDest::ServiceWorker,
            "sharedworker" => FetchDest::SharedWorker,
            "style" => FetchDest::Style,
            "track" => FetchDest::Track,
            "video" => FetchDest::Video,
            "webbundle" => FetchDest::WebBundle,
            "worker" => FetchDest::Worker,
            "xslt" => FetchDest::Xslt,
            "fencedframe" => FetchDest::FencedFrame,
            "webidentity" => FetchDest::WebIdentity,
            "email-verification" => FetchDest::EmailVerification,
            "compression-dictionary" => FetchDest::CompressionDictionary,
            "speculationrules" => FetchDest::SpeculationRules,
            "text" => FetchDest::Text,
            _ => return None,
        })
    }
}

/// `Sec-Fetch-Mode`: Fetch's request mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchMode {
    SameOrigin,
    NoCors,
    Cors,
    Navigate,
    WebSocket,
}

impl FetchMode {
    /// Chrome's wire token (`services/network/public/cpp/request_mode.cc`).
    pub fn as_str(self) -> &'static str {
        match self {
            FetchMode::SameOrigin => "same-origin",
            FetchMode::NoCors => "no-cors",
            // kCorsWithForcedPreflight serialises as "cors" too.
            FetchMode::Cors => "cors",
            FetchMode::Navigate => "navigate",
            FetchMode::WebSocket => "websocket",
        }
    }

    /// Parse Fetch's mode string.
    pub fn from_wire(s: &str) -> Option<Self> {
        Some(match s {
            "same-origin" => FetchMode::SameOrigin,
            "no-cors" => FetchMode::NoCors,
            "cors" => FetchMode::Cors,
            "navigate" => FetchMode::Navigate,
            "websocket" => FetchMode::WebSocket,
            _ => return None,
        })
    }
}

/// `Sec-Fetch-Storage-Access`: the third-party storage-access status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageAccess {
    None,
    Inactive,
    Active,
}

impl StorageAccess {
    /// Chrome's wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            StorageAccess::None => "none",
            StorageAccess::Inactive => "inactive",
            StorageAccess::Active => "active",
        }
    }

    /// Parse the status string.
    pub fn from_wire(s: &str) -> Option<Self> {
        Some(match s {
            "none" => StorageAccess::None,
            "inactive" => StorageAccess::Inactive,
            "active" => StorageAccess::Active,
            _ => return None,
        })
    }
}

// ---------------------------------------------------------------------------
// Origin
// ---------------------------------------------------------------------------

/// A scheme/host/port triple — the part of a [`url::Origin`] that site
/// computation needs.
///
/// `None`-producing cases (opaque origins with no host at all, e.g.
/// `data:`/`about:blank`) are represented by [`Origin::from_url`] returning
/// `None`, which makes the request `Sec-Fetch-Site: none`-adjacent rather than
/// guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

impl Origin {
    /// The origin of `url`, or `None` when it has no host to speak of.
    pub fn from_url(url: &Url) -> Option<Self> {
        match url.origin() {
            url::Origin::Tuple(scheme, host, port) => Some(Origin {
                scheme: scheme.to_ascii_lowercase(),
                host: host.to_string(),
                port,
            }),
            // Non-special schemes (`file:`, `myapp:`) give an opaque origin;
            // fall back to scheme + host so two of them still compare equal.
            url::Origin::Opaque(_) => {
                let host = url.host_str()?;
                Some(Origin {
                    scheme: url.scheme().to_ascii_lowercase(),
                    host: host.to_string(),
                    port: url.port_or_known_default().unwrap_or(0),
                })
            }
        }
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Tuple equality (scheme, host, port) — `net::GetOriginRelation`'s
    /// `kSameOrigin` test.
    pub fn same_origin(&self, other: &Self) -> bool {
        self.scheme == other.scheme && self.host == other.host && self.port == other.port
    }

    /// Chromium's `SchemefulSite::IsSameSite` (`net/base/schemeful_site.cc`):
    /// same scheme, then either equal hosts or an equal registrable domain.
    pub fn same_site(&self, other: &Self) -> bool {
        if self.scheme != other.scheme {
            return false;
        }
        // Host equality also covers non-network schemes, whose origins pass
        // through unchanged.
        if self.host == other.host {
            return true;
        }
        if !is_standard_scheme_with_network_host(&self.scheme) {
            return false;
        }
        // An empty registrable domain on either side means the origins were
        // passed through unmodified, so the host check above already decided.
        let Some(b_site) = other.etld1() else {
            return false;
        };
        match self.etld1() {
            Some(a_site) => a_site == b_site,
            None => false,
        }
    }

    /// eTLD+1 (the "registrable domain") of this origin's host, or `None` when
    /// there isn't one — IP-address hosts, hosts that *are* a public suffix,
    /// and single-label hosts all have none.
    pub fn etld1(&self) -> Option<String> {
        etld1(&self.host)
    }
}

/// URL-spec "special" schemes, i.e. the ones with a network host — the set
/// `IsStandardSchemeWithNetworkHost` accepts (`file` is special-cased there
/// too, for Windows share hosts).
fn is_standard_scheme_with_network_host(scheme: &str) -> bool {
    matches!(
        scheme,
        "http" | "https" | "ws" | "wss" | "ftp" | "ftps" | "file"
    )
}

// ---------------------------------------------------------------------------
// eTLD+1
// ---------------------------------------------------------------------------

/// Multi-label public suffixes, one per whitespace-separated token.
///
/// **This is an approximation, not the Public Suffix List.** It is a curated
/// subset of the PSL covering the second-level structures and hosting
/// platforms that actually show up in traffic (`co.uk`, `com.au`, `co.jp`,
/// `github.io`, `azurewebsites.net`, …). What it deliberately does NOT model:
///
/// * wildcard rules (`*.kawasaki.jp`) and exception rules (`!city.kawasaki.jp`)
/// * the long tail of geographic/municipal suffixes (Polish `*.pl` voivodeship
///   and city rules, Japanese city rules, Vietnamese province rules, …)
/// * bare-TLD rules, which are behaviourally identical to the unknown-TLD
///   default below and so are omitted
///
/// Anything not listed falls back to the same rule Chromium uses for an
/// unknown registry (`GetRegistryInTrimmedHost` with
/// `INCLUDE_UNKNOWN_REGISTRIES`): the registry is the last label, so eTLD+1 is
/// the last two labels. That default is right for every ordinary
/// `example.com`-shaped host, which is why a partial list is safe.
///
/// Note this also reproduces Chromium's (spec-following) treatment of
/// `localhost`: it is not a public suffix, so `localhost` and `www1.localhost`
/// are **cross-site** while `www1.localhost` and `alt.localhost` are
/// **same-site**.
const PUBLIC_SUFFIXES: &str = "\
ac.ae ac.bd ac.bw ac.ci ac.cn ac.cy ac.eg ac.fj ac.gn ac.id ac.il ac.in ac.ir ac.jp ac.ke ac.kr
ac.lk ac.ma ac.me ac.ml ac.mu ac.mz ac.nz ac.pk ac.ru ac.rw ac.th ac.tz ac.ug ac.uk ac.vn ac.za
ac.zm ac.zw ad.jp adv.br agr.br alt.za art.br art.dz art.sn asn.au av.tr bel.tr bitbucket.io
biz.et biz.fj biz.id biz.pk biz.tr biz.ua biz.vn blog.br catholic.edu.au co.ae co.ao co.bd
co.bw co.ci co.cm co.gg co.gl co.id co.il co.in co.io co.ir co.jp co.ke co.kr co.ma co.me co.mu
co.mz co.na co.nz co.om co.pl co.rw co.site co.st co.th co.tz co.ua co.ug co.uk co.uz co.ve
co.za co.zm co.zw com.af com.ai com.ar com.au com.bd com.bh com.br com.bt com.ci com.cm com.cn
com.co com.cv com.cy com.dz com.eg com.et com.fj com.gh com.gl com.gn com.gr com.hk com.in
com.io com.iq com.jo com.kh com.kw com.kz com.la com.lb com.lk com.lr com.ly com.ml com.mu
com.mv com.mx com.my com.na com.ng com.om com.pe com.ph com.pk com.pl com.qa com.ru com.sa
com.sg com.sh com.sl com.sn com.st com.sy com.tn com.to com.tr com.tw com.ua com.ug com.uz
com.ve com.vn com.ws com.ye com.zm conf.au coop.ar coop.br coop.rw csb.app deno-staging.dev
deno.dev desa.id dr.tr eco.br edu.af edu.ao edu.ar edu.au edu.bd edu.bh edu.br edu.bt edu.ci
edu.cn edu.co edu.cv edu.dz edu.eg edu.et edu.fj edu.gh edu.gl edu.gn edu.gr edu.hk edu.in
edu.io edu.iq edu.jo edu.kh edu.kw edu.kz edu.la edu.lb edu.lk edu.lr edu.ly edu.me edu.ml
edu.mn edu.mv edu.mx edu.my edu.mz edu.ng edu.om edu.pe edu.ph edu.pk edu.pl edu.qa edu.ru
edu.sa edu.sg edu.sl edu.sn edu.st edu.sy edu.to edu.tr edu.tw edu.ua edu.ug edu.ve edu.vn
edu.ws edu.ye edu.za edu.zm eng.br es.kr etc.br fam.pk far.br firewalledreplit.co firm.in
fly.dev fm.br geek.nz gen.in gen.tr gitbook.io github.io githubpreview.dev gitlab.io go.jp
gob.mx gob.pe gouv.sn gov.ae gov.af gov.ao gov.ar gov.au gov.bd gov.bf gov.bh gov.br gov.bt
gov.bw gov.cd gov.cm gov.cn gov.co gov.cy gov.dz gov.eg gov.et gov.fj gov.gh gov.gn gov.gr
gov.hk gov.il gov.in gov.io gov.iq gov.ir gov.jo gov.kh gov.kw gov.kz gov.la gov.lb gov.lk
gov.lr gov.ly gov.ma gov.me gov.ml gov.mn gov.mu gov.mv gov.my gov.mz gov.na gov.ng gov.om
gov.ph gov.pk gov.pl gov.qa gov.ru gov.rw gov.sa gov.sg gov.sh gov.sl gov.sy gov.tn gov.to
gov.tr gov.tw gov.ua gov.ug gov.uk gov.ve gov.vn gov.ws gov.ye gov.za gov.zm gov.zw govt.nz
gr.jp gv.ao hs.kr id.au id.fj id.ir idf.il idv.hk idv.tw in.ua inc.hk ind.br ind.in inf.br
info.bd info.et info.fj info.ke info.la info.tr info.ve info.vn int.ar int.la it.ao iwi.nz
k12.il k12.tr kg.kr kiwi.nz law.za lg.jp ltd.hk ltd.ua ltd.uk maori.nz me.ke me.uk med.br
med.om med.sa mi.th mil.ae mil.ar mil.bd mil.br mil.cn mil.co mil.cy mil.eg mil.fj mil.gh
mil.id mil.in mil.io mil.iq mil.jo mil.kr mil.kz mil.mv mil.my mil.mz mil.ng mil.nz mil.pe
mil.ph mil.pl mil.qa mil.ru mil.rw mil.sh mil.st mil.sy mil.to mil.tr mil.tw mil.tz mil.ug
mil.ve mil.ye mil.za mil.zm mil.zw ms.kr msk.ru muni.il musica.ar my.id name.et name.fj name.my
name.ng name.tr name.vn ne.jp net.ae net.af net.ai net.ar net.au net.bd net.bh net.br net.bt
net.bw net.ci net.cm net.cn net.co net.cv net.cy net.dz net.eg net.et net.fj net.gg net.gh
net.gl net.gn net.gr net.hk net.id net.il net.in net.io net.iq net.ir net.jo net.kh net.kw
net.kz net.la net.lb net.lk net.lr net.ly net.ma net.me net.ml net.mu net.mv net.mx net.my
net.mz net.na net.ng net.nz net.om net.pe net.ph net.pk net.pl net.qa net.ru net.rw net.sa
net.sg net.sh net.sl net.st net.sy net.th net.tn net.to net.tr net.tw net.ua net.uk net.uz
net.ve net.vn net.ws net.ye net.za net.zm netlify.app ngo.ph nhs.uk nom.co nom.io nom.pe nom.ve
nom.za og.ao or.jp org.ae org.af org.ai org.ao org.ar org.au org.bd org.bh org.br org.bt org.bw
org.ci org.cn org.co org.cv org.cy org.dz org.eg org.et org.fj org.gg org.gh org.gl org.gn
org.gr org.hk org.il org.in org.io org.iq org.ir org.jo org.kh org.kw org.kz org.la org.lb
org.lk org.lr org.ly org.ma org.me org.ml org.mn org.mu org.mv org.mx org.my org.mz org.na
org.ng org.nz org.om org.pe org.ph org.pk org.pl org.qa org.ru org.rw org.sa org.sg org.sh
org.sl org.sn org.st org.sy org.tn org.to org.tr org.tw org.ua org.ug org.uk org.uz org.ve
org.vn org.ws org.ye org.za org.zm org.zw oz.au pages.dev parliament.nz pb.ao pe.kr per.la
plc.uk pol.dz pol.tr police.uk pro.fj pro.vn pub.sa re.kr rec.br repl.co res.in sc.ke sc.kr
sc.tz sch.id sch.ir sch.jo sch.ng sch.qa sch.sa sch.zm school.nz school.za shop.bw spb.ru
srv.br storage.supabase.co supabase.co supabase.in surge.sh tel.tr tmp.br tsk.tr tur.ar tv.br
tv.tr univ.sn up.railway.app vercel.app web.app web.id web.pk web.tr web.ve web.za workers.dev
个人.hk";

/// Public suffixes bucketed by their last label (the TLD), built once.
///
/// A rule can only be a suffix of a host when its last label matches the
/// host's, so bucketing by TLD turns the longest-suffix search into a scan of
/// a handful of candidates instead of the whole list.
fn suffix_index() -> &'static HashMap<&'static str, Vec<&'static str>> {
    static IDX: OnceLock<HashMap<&'static str, Vec<&'static str>>> = OnceLock::new();
    IDX.get_or_init(|| {
        let mut idx: HashMap<&'static str, Vec<&'static str>> = HashMap::new();
        for rule in PUBLIC_SUFFIXES.split_whitespace() {
            let tld = rule.rsplit('.').next().unwrap_or(rule);
            idx.entry(tld).or_default().push(rule);
        }
        idx
    })
}

/// The longest public suffix that is a label-boundary suffix of `host`, if any.
fn find_public_suffix(labels: &[&str]) -> Option<&'static str> {
    let tld = *labels.last()?;
    let rules = suffix_index().get(tld)?;
    // Longest candidate first: `a.example.co.uk` tries `a.example.co.uk`,
    // `example.co.uk`, then `co.uk`.
    for start in 0..labels.len() {
        let candidate = labels[start..].join(".");
        if let Some(&rule) = rules.iter().find(|&&r| r == candidate) {
            return Some(rule);
        }
    }
    None
}

/// eTLD+1 of `host`, following `GetDomainAndRegistryImpl`
/// (`net/base/registry_controlled_domains/registry_controlled_domain.cc`).
pub(crate) fn etld1(host: &str) -> Option<String> {
    // `GetDomainAndRegistryAsStringPiece` returns empty for IP-address hosts;
    // callers then fall back to comparing the hosts themselves.
    if host.is_empty() || is_ip_address(host) {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if let Some(rule) = find_public_suffix(&labels) {
        // A complete match means the host IS the registry, so there is no
        // registrable domain.
        if rule.len() == host.len() {
            return None;
        }
        let registry_labels = rule.split('.').count();
        if labels.len() <= registry_labels {
            return None;
        }
        // The one label in front of the registry, plus the registry.
        return Some(labels[labels.len() - registry_labels - 1..].join("."));
    }
    // Unknown registry: the registry is the last label, so eTLD+1 is the last
    // two labels — and a single-label host has no registry at all.
    if labels.len() < 2 {
        return None;
    }
    Some(labels[labels.len() - 2..].join("."))
}

/// `url::HostIsIPAddress`, close enough: anything that parses as an IP literal.
fn is_ip_address(host: &str) -> bool {
    let h = host.trim_matches(|c| c == '[' || c == ']');
    IpAddr::from_str(h).is_ok()
}

// ---------------------------------------------------------------------------
// Trustworthiness
// ---------------------------------------------------------------------------

/// [Potentially trustworthy URL] (Secure Contexts §3.1), as Chromium's
/// `IsUrlPotentiallyTrustworthy` applies it.
///
/// Cryptographic and trusted schemes always qualify; `http`/`ws` qualify only
/// for a loopback host, which is why the WPT fixture server (a loopback
/// listener) DOES receive `Sec-Fetch-*` on plain `http` while a real
/// `http://example.com` does not.
///
/// [Potentially trustworthy URL]: https://w3c.github.io/webappsec-secure-contexts/#potentially-trustworthy-origin
pub fn is_potentially_trustworthy(url: &Url) -> bool {
    match url.scheme() {
        "https" | "wss" | "file" | "data" | "blob" | "about" | "chrome" | "chrome-extension"
        | "devtools" | "isolated-app" => true,
        "http" | "ws" => is_loopback_host(url.host_str().unwrap_or_default()),
        _ => false,
    }
}

/// `localhost`, any `*.localhost`, or an IP address in 127.0.0.0/8 / ::1.
fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_matches(|c| c == '[' || c == ']');
    let lower = h.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    match IpAddr::from_str(h) {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// FetchMetadata
// ---------------------------------------------------------------------------

/// Everything needed to compute the five `Sec-Fetch-*` values for one request.
///
/// Attached to [`crate::h1::Request::fetch_metadata`]; the wire paths read it
/// at serialisation time so the values are always computed against the URL
/// that is *actually* being sent (Chrome recomputes per redirect hop too).
#[derive(Debug, Clone)]
pub struct FetchMetadata {
    /// The origin that caused this request. `None` for a browser-initiated
    /// request, which reports `Sec-Fetch-Site: none`.
    pub initiator: Option<Origin>,
    pub dest: FetchDest,
    pub mode: FetchMode,
    pub user_activation: bool,
    /// Storage-access status. `None` when the request is not credentialed, in
    /// which case the header is omitted entirely.
    pub storage_access: Option<StorageAccess>,
    /// Every URL this request has been sent to, oldest first. The last entry is
    /// the URL currently being requested; `Sec-Fetch-Site` is the maximum
    /// relation over the whole list.
    pub url_list: Vec<Url>,
}

impl FetchMetadata {
    /// Metadata for a fresh request to `url`.
    pub fn new(url: Url, dest: FetchDest, mode: FetchMode) -> Self {
        let url_list = vec![url];
        FetchMetadata {
            initiator: None,
            dest,
            mode,
            user_activation: false,
            storage_access: None,
            url_list,
        }
    }

    /// Builder: the initiator origin.
    pub fn with_initiator(mut self, initiator: Option<Origin>) -> Self {
        self.initiator = initiator;
        self
    }

    /// Builder: user activation (only ever true for a navigation).
    pub fn with_user_activation(mut self, user_activation: bool) -> Self {
        self.user_activation = user_activation;
        self
    }

    /// Builder: storage-access status (implies a credentialed request).
    pub fn with_storage_access(mut self, storage_access: StorageAccess) -> Self {
        self.storage_access = Some(storage_access);
        self
    }

    /// Record a redirect hop. The URL list is what makes a chain that ever went
    /// cross-site report `cross-site` on its final hop.
    pub fn push_url(&mut self, url: Url) {
        self.url_list.push(url);
    }

    /// The URL currently being requested.
    pub fn current_url(&self) -> Option<&Url> {
        self.url_list.last()
    }

    /// `Sec-Fetch-Site`: `none` with no initiator, otherwise the maximum
    /// relation between the initiator and any URL in the chain.
    pub fn site(&self) -> FetchSite {
        let Some(initiator) = &self.initiator else {
            return FetchSite::None;
        };
        let mut relation = FetchSite::SameOrigin;
        for url in &self.url_list {
            let Some(target) = Origin::from_url(url) else {
                continue;
            };
            let r = if target.same_origin(initiator) {
                FetchSite::SameOrigin
            } else if target.same_site(initiator) {
                FetchSite::SameSite
            } else {
                FetchSite::CrossSite
            };
            if r > relation {
                relation = r;
            }
            if r == FetchSite::CrossSite {
                break;
            }
        }
        relation
    }

    /// The `Sec-Fetch-*` pairs for this request, in Chrome's **wire** order and
    /// with Chrome's h1 casing. Empty when the current URL is not potentially
    /// trustworthy.
    pub fn wire_headers(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::with_capacity(5);
        let Some(url) = self.current_url() else {
            return out;
        };
        if !is_potentially_trustworthy(url) {
            return out;
        }
        out.push(("Sec-Fetch-Site", self.site().as_str().to_string()));
        out.push(("Sec-Fetch-Mode", self.mode.as_str().to_string()));
        // Spec §2.4: navigation requests only, and only when activated.
        if self.mode == FetchMode::Navigate && self.user_activation {
            out.push(("Sec-Fetch-User", "?1".to_string()));
        }
        out.push(("Sec-Fetch-Dest", self.dest.as_str().to_string()));
        if let Some(status) = self.storage_access {
            out.push(("Sec-Fetch-Storage-Access", status.as_str().to_string()));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Injection
// ---------------------------------------------------------------------------

/// Splice the `Sec-Fetch-*` pairs for `meta` into `headers` at Chrome's wire
/// position: immediately after the first `accept` entry, or at the end when the
/// caller sent none (Chrome always sends `Accept` for these request types, so
/// that is a degenerate fallback that keeps every caller header ahead of the
/// group).
///
/// A pair whose name the caller already set is dropped rather than duplicated —
/// an explicit caller value wins (this is also what keeps the CDP wire builder,
/// which still hand-appends a few of these, from emitting them twice).
///
/// `lowercase` rewrites the names for the h2/h3 wire (RFC 9113 §8.2.1,
/// RFC 9114 §4.2); h1 keeps Chrome's `Sec-Fetch-*` casing.
pub fn splice(
    headers: &[(String, String)],
    meta: &FetchMetadata,
    lowercase: bool,
) -> Vec<(String, String)> {
    let extra = meta.wire_headers();
    if extra.is_empty() {
        return headers.to_vec();
    }
    let mut out: Vec<(String, String)> = Vec::with_capacity(headers.len() + extra.len());
    let mut inserted = false;
    for (name, value) in headers {
        if !inserted && name.eq_ignore_ascii_case("accept") {
            out.push((name.clone(), value.clone()));
            push_extra(&mut out, &extra, headers, lowercase);
            inserted = true;
            continue;
        }
        out.push((name.clone(), value.clone()));
    }
    if !inserted {
        push_extra(&mut out, &extra, headers, lowercase);
    }
    out
}

fn push_extra(
    out: &mut Vec<(String, String)>,
    extra: &[(&'static str, String)],
    headers: &[(String, String)],
    lowercase: bool,
) {
    for (name, value) in extra {
        if headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
            continue;
        }
        let name = if lowercase {
            name.to_ascii_lowercase()
        } else {
            (*name).to_string()
        };
        out.push((name, value.clone()));
    }
}

/// h1 flavour of [`splice`]: rebuild a [`Headers`] with the group spliced in.
///
/// Short-circuits to a plain clone when there is nothing to add (no metadata
/// values at all — the non-trustworthy-URL case), so a request that would send
/// no `Sec-Fetch-*` pays exactly what it paid before this field existed.
pub fn inject(headers: &Headers, meta: &FetchMetadata) -> Headers {
    if meta.wire_headers().is_empty() {
        return headers.clone();
    }
    let pairs: Vec<(String, String)> = headers
        .iter()
        .map(|(n, v)| (n.to_string(), v.to_string()))
        .collect();
    let spliced = splice(&pairs, meta, false);
    let mut out = Headers::new();
    for (n, v) in spliced {
        out.append(n, v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).expect("test url parses")
    }

    fn origin(s: &str) -> Origin {
        Origin::from_url(&url(s)).expect("test origin")
    }

    // -- eTLD+1 ------------------------------------------------------------

    #[test]
    fn etld1_plain_and_unknown_tlds() {
        assert_eq!(etld1("example.com").as_deref(), Some("example.com"));
        assert_eq!(etld1("a.example.com").as_deref(), Some("example.com"));
        // `.test` is not a public suffix, so the unknown-registry default
        // (last two labels) applies — which is exactly what real WPT needs.
        assert_eq!(
            etld1("web-platform.test").as_deref(),
            Some("web-platform.test")
        );
        assert_eq!(
            etld1("www.web-platform.test").as_deref(),
            Some("web-platform.test")
        );
        assert_eq!(
            etld1("www1.web-platform.test").as_deref(),
            Some("web-platform.test")
        );
        assert_eq!(
            etld1("not-web-platform.test").as_deref(),
            Some("not-web-platform.test")
        );
    }

    #[test]
    fn etld1_multi_label_suffixes() {
        assert_eq!(etld1("co.uk").as_deref(), None);
        assert_eq!(etld1("example.co.uk").as_deref(), Some("example.co.uk"));
        assert_eq!(etld1("a.example.co.uk").as_deref(), Some("example.co.uk"));
        assert_eq!(
            etld1("shop.example.co.jp").as_deref(),
            Some("example.co.jp")
        );
        // `github.io` is a PRIVATE PSL rule, and Chrome's site computation
        // includes private registries (`SchemefulSite` passes
        // INCLUDE_PRIVATE_REGISTRIES), so a Pages site is its own site:
        // `alice.github.io` and `evil.github.io` are cross-site.
        assert_eq!(etld1("user.github.io").as_deref(), Some("user.github.io"));
        assert_eq!(etld1("evil.github.io").as_deref(), Some("evil.github.io"));
    }

    #[test]
    fn etld1_localhost_matches_chromium() {
        // `localhost` is not a public suffix: a single-label host has no
        // registry at all, so it has no registrable domain.
        assert_eq!(etld1("localhost"), None);
        assert_eq!(etld1("www1.localhost").as_deref(), Some("www1.localhost"));
        assert_eq!(etld1("alt.localhost").as_deref(), Some("alt.localhost"));
    }

    #[test]
    fn etld1_ip_addresses_have_none() {
        assert_eq!(etld1("127.0.0.1"), None);
        assert_eq!(etld1("[::1]"), None);
        assert_eq!(etld1("8.8.8.8"), None);
    }

    // -- same-site ---------------------------------------------------------

    #[test]
    fn same_site_rules() {
        let a = origin("https://example.com");
        assert!(a.same_site(&origin("https://example.com")));
        assert!(a.same_site(&origin("https://www.example.com")));
        assert!(!a.same_site(&origin("https://example.org")));
        // Scheme is part of the site.
        assert!(!a.same_site(&origin("http://example.com")));
        // Port is not.
        assert!(a.same_site(&origin("https://example.com:8443")));
        // Multi-label suffixes.
        assert!(origin("https://a.example.co.uk").same_site(&origin("https://b.example.co.uk")));
        assert!(!origin("https://example.co.uk").same_site(&origin("https://other.co.uk")));
        // Hosting platforms: `github.io` is a private PSL rule, so each Pages site
        // is its own registrable domain.
        assert!(!origin("https://alice.github.io").same_site(&origin("https://evil.github.io")));
        // `localhost` is NOT a public suffix, so the unknown-registry default
        // applies: the registry is the last label, which makes
        // `www1.localhost` and `alt.localhost` DIFFERENT registrable domains
        // (and therefore cross-site), while `localhost` itself has none.
        assert!(!origin("https://www1.localhost").same_site(&origin("https://alt.localhost")));
        assert!(!origin("https://localhost").same_site(&origin("https://www1.localhost")));
        // Two ports on one host ARE same-site: the host is the registrable
        // domain and the port is not part of the site.
        assert!(origin("http://127.0.0.1:8000").same_site(&origin("http://127.0.0.1:9000")));
    }

    // -- site computation --------------------------------------------------

    #[test]
    fn site_none_without_initiator() {
        let m = FetchMetadata::new(
            url("https://example.com/"),
            FetchDest::Document,
            FetchMode::Navigate,
        );
        assert_eq!(m.site(), FetchSite::None);
    }

    #[test]
    fn site_same_origin_and_cross_site() {
        let init = origin("https://example.com");
        let mut m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(init.clone()));
        assert_eq!(m.site(), FetchSite::SameOrigin);

        m.url_list.push(url("https://other.example/a"));
        assert_eq!(m.site(), FetchSite::CrossSite);
    }

    #[test]
    fn site_same_site_via_subdomain() {
        let init = origin("https://example.com");
        let m = FetchMetadata::new(
            url("https://www.example.com/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(init));
        assert_eq!(m.site(), FetchSite::SameSite);
    }

    #[test]
    fn site_max_over_redirect_chain() {
        // Same-Origin -> Cross-Site -> Same-Origin still reports cross-site:
        // Chromium takes the maximum relation over the whole URL chain.
        let init = origin("https://example.com");
        let mut m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(init));
        m.url_list.push(url("https://cross.example/a"));
        m.url_list.push(url("https://example.com/b"));
        assert_eq!(m.site(), FetchSite::CrossSite);

        // Same-Origin -> Same-Site -> Same-Origin reports same-site.
        let init = origin("https://example.com");
        let mut m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(init));
        m.url_list.push(url("https://www.example.com/a"));
        m.url_list.push(url("https://example.com/b"));
        assert_eq!(m.site(), FetchSite::SameSite);
    }

    #[test]
    fn site_none_survives_redirects() {
        let mut m = FetchMetadata::new(
            url("https://example.com/"),
            FetchDest::Document,
            FetchMode::Navigate,
        );
        m.url_list.push(url("https://other.example/"));
        assert_eq!(m.site(), FetchSite::None);
    }

    // -- wire values -------------------------------------------------------

    fn pairs(meta: &FetchMetadata) -> Vec<(String, String)> {
        meta.wire_headers()
            .into_iter()
            .map(|(n, v)| (n.to_string(), v))
            .collect()
    }

    #[test]
    fn wire_values_and_order() {
        let init = origin("https://example.com");
        let m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Script,
            FetchMode::NoCors,
        )
        .with_initiator(Some(init));
        assert_eq!(
            pairs(&m),
            vec![
                ("Sec-Fetch-Site".to_string(), "same-origin".to_string()),
                ("Sec-Fetch-Mode".to_string(), "no-cors".to_string()),
                ("Sec-Fetch-Dest".to_string(), "script".to_string()),
            ]
        );
    }

    #[test]
    fn wire_user_only_for_activated_navigation() {
        let m = FetchMetadata::new(
            url("https://example.com/"),
            FetchDest::Document,
            FetchMode::Navigate,
        )
        .with_initiator(Some(origin("https://example.com")));
        assert!(!m.wire_headers().iter().any(|(n, _)| *n == "Sec-Fetch-User"));

        let m = m.with_user_activation(true);
        assert!(m
            .wire_headers()
            .iter()
            .any(|(n, v)| *n == "Sec-Fetch-User" && v == "?1"));

        // A subresource never carries user activation, whatever the flag says.
        let m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Script,
            FetchMode::NoCors,
        )
        .with_initiator(Some(origin("https://example.com")))
        .with_user_activation(true);
        assert!(!m.wire_headers().iter().any(|(n, _)| *n == "Sec-Fetch-User"));
    }

    #[test]
    fn wire_empty_destination_is_the_token_empty() {
        let m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(origin("https://example.com")));
        assert!(m
            .wire_headers()
            .iter()
            .any(|(n, v)| *n == "Sec-Fetch-Dest" && v == "empty"));
    }

    #[test]
    fn wire_storage_access_only_when_credentialed() {
        let m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(origin("https://example.com")));
        assert!(!m
            .wire_headers()
            .iter()
            .any(|(n, _)| *n == "Sec-Fetch-Storage-Access"));

        let m = m.with_storage_access(StorageAccess::None);
        assert!(m
            .wire_headers()
            .iter()
            .any(|(n, v)| *n == "Sec-Fetch-Storage-Access" && v == "none"));
    }

    #[test]
    fn wire_skipped_for_non_trustworthy_url() {
        let m = FetchMetadata::new(
            url("http://example.com/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(origin("http://example.com")));
        assert!(m.wire_headers().is_empty());
    }

    #[test]
    fn wire_kept_for_loopback_http() {
        // Loopback is potentially trustworthy, so a plain-http request to
        // 127.0.0.1 DOES carry the headers (this is what the WPT fixture
        // server sees).
        let m = FetchMetadata::new(
            url("http://127.0.0.1:8000/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(origin("http://127.0.0.1:8000")));
        assert_eq!(m.site(), FetchSite::SameOrigin);
        assert_eq!(m.wire_headers().len(), 3);
    }

    #[test]
    fn wire_skipped_after_downgrade_to_plain_http() {
        let init = origin("https://example.com");
        let mut m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(init));
        assert_eq!(m.wire_headers().len(), 3);
        m.push_url(url("http://example.com/b"));
        assert!(m.wire_headers().is_empty());
    }

    // -- splice ------------------------------------------------------------

    fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn splice_goes_after_accept() {
        let m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Script,
            FetchMode::NoCors,
        )
        .with_initiator(Some(origin("https://example.com")));
        let headers = hdrs(&[
            ("Host", "example.com"),
            ("Accept", "*/*"),
            ("Accept-Encoding", "gzip"),
            ("Referer", "https://example.com/"),
        ]);
        let out = splice(&headers, &m, false);
        let names: Vec<&str> = out.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Host",
                "Accept",
                "Sec-Fetch-Site",
                "Sec-Fetch-Mode",
                "Sec-Fetch-Dest",
                "Accept-Encoding",
                "Referer",
            ]
        );
    }

    #[test]
    fn splice_lowercases_for_h2() {
        let m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Script,
            FetchMode::NoCors,
        )
        .with_initiator(Some(origin("https://example.com")));
        let headers = hdrs(&[("accept", "*/*")]);
        let out = splice(&headers, &m, true);
        assert_eq!(out[1].0, "sec-fetch-site");
    }

    #[test]
    fn splice_appends_when_no_accept() {
        // Chrome always sends `Accept` for these request types, so the
        // no-`accept` case is a degenerate fallback: the group goes at the
        // end, which keeps every caller header ahead of it.
        let m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Script,
            FetchMode::NoCors,
        )
        .with_initiator(Some(origin("https://example.com")));
        let headers = hdrs(&[("Host", "example.com")]);
        let out = splice(&headers, &m, false);
        assert_eq!(out[0].0, "Host");
        assert_eq!(out[1].0, "Sec-Fetch-Site");
        assert_eq!(out.len(), 4);
    }

    #[test]
    fn splice_never_duplicates_a_caller_header() {
        let m = FetchMetadata::new(
            url("https://example.com/a"),
            FetchDest::Script,
            FetchMode::NoCors,
        )
        .with_initiator(Some(origin("https://example.com")));
        let headers = hdrs(&[("Accept", "*/*"), ("Sec-Fetch-Dest", "font")]);
        let out = splice(&headers, &m, false);
        assert_eq!(out.iter().filter(|(n, _)| n == "Sec-Fetch-Dest").count(), 1);
        assert_eq!(
            out.iter()
                .find(|(n, _)| n == "Sec-Fetch-Dest")
                .map(|(_, v)| v.as_str()),
            Some("font")
        );
    }

    #[test]
    fn splice_noop_without_metadata_headers() {
        let m = FetchMetadata::new(
            url("http://example.com/a"),
            FetchDest::Empty,
            FetchMode::Cors,
        )
        .with_initiator(Some(origin("http://example.com")));
        let headers = hdrs(&[("Accept", "*/*")]);
        assert_eq!(splice(&headers, &m, false), headers);
    }

    // -- parsing helpers ---------------------------------------------------

    #[test]
    fn wire_parsers_roundtrip() {
        for d in [
            FetchDest::Empty,
            FetchDest::Document,
            FetchDest::Script,
            FetchDest::Image,
            FetchDest::Iframe,
            FetchDest::Style,
            FetchDest::Json,
            FetchDest::WebIdentity,
        ] {
            assert_eq!(FetchDest::from_wire(d.as_str()), Some(d));
        }
        assert_eq!(FetchDest::from_wire(""), Some(FetchDest::Empty));
        assert_eq!(FetchDest::from_wire("nonsense"), None);
        for m in [
            FetchMode::Cors,
            FetchMode::Navigate,
            FetchMode::NoCors,
            FetchMode::SameOrigin,
        ] {
            assert_eq!(FetchMode::from_wire(m.as_str()), Some(m));
        }
        for s in [
            StorageAccess::None,
            StorageAccess::Inactive,
            StorageAccess::Active,
        ] {
            assert_eq!(StorageAccess::from_wire(s.as_str()), Some(s));
        }
    }
}
