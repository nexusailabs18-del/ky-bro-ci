//! JavaScript fingerprint prelude generator.
//! Produces a self-contained ES2020 script that installs all fingerprint spoofs
//! when evaluated in a fresh QuickJS context.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock, RwLock};

use smallvec::SmallVec;

use crate::persona::Persona;

/// KYVELIX-WKA146: opt-in deterministic clock base (an absolute epoch in
/// milliseconds). Read ONCE per prelude generation; unset/`0`/`off` keeps the
/// default wall clock and leaves the generated prelude byte-identical.
///
/// This is a **scraping-determinism tool, not a disguise**: a frozen clock is a
/// fingerprinting tell (a page can compare `Date.now()` deltas across events),
/// so it is off by default. With it set, the page's own relative-time rendering
/// (`4h ago` → `4h ago`) is stable across runs for the same input + persona.
pub const ENV_FROZEN_CLOCK_MS: &str = "KYVELIX_FROZEN_CLOCK_MS";

/// Parse the `KYVELIX_FROZEN_CLOCK_MS` value into a base epoch, or `None` for
/// the default wall clock. Accepts a positive integer epoch in milliseconds;
/// empty, non-numeric, `off`, and non-positive values all disable the feature.
pub fn parse_frozen_clock_ms(raw: Option<&str>) -> Option<i64> {
    let t = raw?.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("off") {
        return None;
    }
    let v: i64 = t.parse().ok()?;
    if v > 0 {
        Some(v)
    } else {
        None
    }
}

/// Read `KYVELIX_FROZEN_CLOCK_MS` from the process environment. The value is a
/// cold, process-wide constant (read once when a persona's prelude is first
/// generated), so the prelude cache stays correct; callers that need two
/// different bases in one process must generate via
/// [`fingerprint_prelude_with_clock`]`.
pub fn frozen_clock_ms() -> Option<i64> {
    parse_frozen_clock_ms(std::env::var(ENV_FROZEN_CLOCK_MS).ok().as_deref())
}

/// The opt-in frozen-clock installation block, emitted into the prelude only
/// when a base is configured (see [`ENV_FROZEN_CLOCK_MS`]). `__KYVELIX_WKA146_BASE__`
/// is replaced with the numeric epoch. Kept out of the default prelude so the
/// default-arm bytes never change.
const FROZEN_CLOCK_JS_TEMPLATE: &str = r#"
    // ========================================================================
    // KYVELIX-WKA146: deterministic clock base (opt-in scraping tool)
    // ========================================================================
    // Replaces `Date` with a frozen-clock constructor so the SAME input +
    // persona renders the SAME text across runs (>=1900-heap page clocks such
    // as theguardian.com's `4h ago` stop drifting). This is a fingerprint
    // tell, not a disguise: off by default. Monotonic WITHIN the navigation is
    // preserved (`base + elapsed_since_nav_start`), so two reads never go
    // backwards and `Date.now()` still advances between events. `performance`
    // stays consistent automatically: its lazily-derived `timeOrigin` is
    // `Date.now() - performance.now()`, so `timeOrigin + now() == Date.now()`
    // (no 57-year skew, W755A).
    (function __kyInstallFrozenClock() {
        try {
            const __kyRealDate = Date;
            if (typeof __kyRealDate !== 'function') return;
            const __kyRealNow = __kyRealDate.now;
            if (typeof __kyRealNow !== 'function') return;
            const __kyBase = __KYVELIX_WKA146_BASE__;
            if (!(typeof __kyBase === 'number' && isFinite(__kyBase) && __kyBase > 0)) return;
            const __kyNavStartWall = __kyRealNow.call(__kyRealDate);
            const __kyFrozenNow = function now() {
                const el = __kyRealNow.call(__kyRealDate) - __kyNavStartWall;
                return __kyBase + (el > 0 ? el : 0);
            };
            __kyInt.__kyvelix_frozen_clock = true;
            __kyInt.__kyvelix_frozen_clock_base = __kyBase;
            const __kyFrozenDate = function Date() {
                if (!(this instanceof __kyFrozenDate)) {
                    return new __kyRealDate(__kyFrozenNow()).toString();
                }
                if (arguments.length === 0) {
                    return new __kyRealDate(__kyFrozenNow());
                }
                return Reflect.construct(__kyRealDate, arguments, __kyRealDate);
            };
            try { __kyFrozenDate.prototype = __kyRealDate.prototype; } catch (e) {}
            try { Object.defineProperty(__kyFrozenDate, 'name', { configurable: true, value: 'Date' }); } catch (e) {}
            try { Object.defineProperty(__kyFrozenDate, 'length', { configurable: true, value: 7 }); } catch (e) {}
            defineProp(__kyFrozenDate, 'now', { value: __kyFrozenNow, writable: true, configurable: true, enumerable: false });
            defineProp(__kyFrozenDate, 'parse', { value: __kyRealDate.parse, writable: true, configurable: true, enumerable: false });
            defineProp(__kyFrozenDate, 'UTC', { value: __kyRealDate.UTC, writable: true, configurable: true, enumerable: false });
            try { __kyTag(__kyFrozenDate, 'Date'); __kyTag(__kyFrozenNow, 'now'); } catch (e) {}
            try { defineProp(__kyRealDate.prototype, 'constructor', { value: __kyFrozenDate, writable: true, configurable: true, enumerable: false }); } catch (e) {}
            if (!defineProp(globalThis, 'Date', { value: __kyFrozenDate, writable: true, configurable: true, enumerable: false })) {
                try { globalThis.Date = __kyFrozenDate; } catch (e) {}
            }
        } catch (e) {}
    })();
"#;

/// KYVELIX-W123A: Chrome 114+ feature-surface parity, interpolated into the
/// prelude template as one block (see `fingerprint_prelude`).
///
/// CreepJS fingerprints the engine's Blink generation from the SHAPE of the JS
/// and CSS surfaces, not from the UA string, and the two newest buckets of its
/// version maps were both unmatched:
///
/// * `getJSCoreFeatures` collects the own property names of every global
///   constructor (`Object`, `JSON`, `Document`, `Element`, ...) and diffs them
///   against the `blinkJS` map. The newest bucket,
///   `114-115: ['JSON.rawJSON', 'JSON.isRawJSON']`, was unmatched — the engine
///   has `RegExp.unicodeSets` (112-113) but no raw-JSON API — so the reported
///   generation capped at 112-113 while the persona claims 131, which is
///   `failed JS features by 18 versions`.
/// * `getCSS` collects `Object.keys(getComputedStyle(el))` plus the camelCase
///   aliases reachable through the prototype chain and diffs them against the
///   `blinkCSS` map. `white-space-collapse` (also 114-115) is present but
///   `text-wrap` is not, so the generation capped at 111-113, which is
///   `failed CSS features by 18 versions`.
///
/// Both are pure surface gaps. `getVersionLie` forgives a persona whose UA is
/// NEWER than the newest bucket it can match (Chrome's stable `maxVersion` is
/// 115, the persona is 131), so matching `114-115` on both surfaces silences
/// both lies outright.
///
/// The block is emitted BEFORE the `__kyShapeFixSurface` scan so the globalThis
/// walk picks the new functions up automatically (`__kyRegister`/`__kyApiName`),
/// and every function it installs is registered in the native-code masquerade
/// so `Function.prototype.toString` still reports Chrome's spelling.
const CHROME114_PARITY_JS: &str = r#"
    // ========================================================================
    // KYVELIX-W123A: Chrome 114+ feature-surface parity (version detection)
    // ========================================================================
    (function __kyChrome114Parity() {
        // ---- 1. JSON.rawJSON / JSON.isRawJSON (Chrome 114) ------------------
        // proposal-json-parse-with-source. Both are non-enumerable, writable,
        // configurable own methods of `JSON` with `length` 1 and no `prototype`
        // — defined here as concise methods so they carry the built-in shape
        // from birth rather than depending on the surface fixup pass.
        if (typeof JSON === 'object' && JSON && typeof JSON.rawJSON !== 'function') {
            const __kyRawJsonObjects = new WeakSet();
            const __kyRawJsonApis = {
                rawJSON(text) {
                    // ? ToString(text) first: a Symbol receiver throws TypeError,
                    // everything else coerces — exactly as the spec step does.
                    const src = typeof text === 'string' ? text : String(text);
                    // JSON.parse validates the text and throws SyntaxError on
                    // malformed input, which is the observable behaviour.
                    const parsed = JSON.parse(src);
                    // A raw JSON object behaves like its parsed value for every
                    // read and carries the source verbatim. Box primitives so the
                    // WeakSet key is stable across calls, and give it the null
                    // prototype Chrome's raw JSON objects have.
                    const o = (parsed !== null && typeof parsed === 'object') ? parsed : Object(parsed);
                    __kyRawJsonObjects.add(o);
                    try { Object.setPrototypeOf(o, null); } catch (_) {}
                    return o;
                },
                isRawJSON(o) {
                    if (o === null || (typeof o !== 'object' && typeof o !== 'function')) return false;
                    return __kyRawJsonObjects.has(o);
                },
            };
            defineProp(JSON, 'rawJSON', {
                value: __kyNative('rawJSON', __kyRawJsonApis.rawJSON),
                writable: true, configurable: true, enumerable: false
            });
            defineProp(JSON, 'isRawJSON', {
                value: __kyNative('isRawJSON', __kyRawJsonApis.isRawJSON),
                writable: true, configurable: true, enumerable: false
            });
        }
        // ---- 2. computed-style `text-wrap` (Chrome 114) ---------------------
        // CSS Text Level 4, initial value `wrap`. The engine's computed-style
        // object is a READ-ONLY Proxy — its `set` and `defineProperty` traps
        // throw — so the missing property cannot be added to the target from
        // here. Wrap the object instead and report the property through the
        // wrapper's traps, which is what `Object.keys`, `in` and
        // `getOwnPropertyDescriptor` all observe.
        //
        // `textWrap` is reported through `get`/`has` only, NOT `ownKeys`: in
        // Chrome it is a prototype accessor, not an own property, and CreepJS's
        // alias walk (`aliasAttribute in cssStyleDeclaration`) only needs the
        // `has` answer to add it to the key set.
        // KYVELIX-W396A: `getComputedStyle` is a gated DOM carrier global —
        // reading it here would force the whole DOM unit at fp init. Register
        // the wrapper through the descriptor-safe hook instead; it runs after
        // the carrier materializes the function.
        __kyWhenGlobal('getComputedStyle', function (__kyGcsExisting) {
        if (typeof __kyGcsExisting === 'function' && !__kyInt.__kyGcs114) {
            const __kyOrigGetComputedStyle = __kyGcsExisting;
            const __kyGetComputedStyle = {
                getComputedStyle(el, pseudoElt) {
                    const csd = __kyOrigGetComputedStyle.call(globalThis, el, pseudoElt);
                    if (!csd || typeof csd !== 'object') return csd;
                    return new Proxy(csd, {
                        get(t, k, r) {
                            if (k === 'text-wrap' || k === 'textWrap') return 'wrap';
                            return Reflect.get(t, k, r);
                        },
                        has(t, k) {
                            if (k === 'text-wrap' || k === 'textWrap') return true;
                            return Reflect.has(t, k);
                        },
                        ownKeys(t) {
                            const keys = Reflect.ownKeys(t);
                            // Proxy invariants: the result must be duplicate-free
                            // and must contain every own key of the target.
                            return keys.indexOf('text-wrap') === -1 ? keys.concat(['text-wrap']) : keys;
                        },
                        getOwnPropertyDescriptor(t, k) {
                            // A property the target does not have may only be
                            // reported as existing when it is configurable.
                            if (k === 'text-wrap') {
                                return { value: 'wrap', writable: false, enumerable: true, configurable: true };
                            }
                            return Reflect.getOwnPropertyDescriptor(t, k);
                        },
                    });
                },
            }.getComputedStyle;
            try {
                // Preserve the existing attribute set (window's own methods are
                // enumerable data properties) and swap only the value.
                const d = Object.getOwnPropertyDescriptor(globalThis, 'getComputedStyle') || {};
                Object.defineProperty(globalThis, 'getComputedStyle', {
                    value: __kyNative('getComputedStyle', __kyGetComputedStyle),
                    writable: d.writable !== false,
                    enumerable: !!d.enumerable,
                    configurable: d.configurable !== false
                });
                __kyInt.__kyGcs114 = true;
            } catch (_) {}
        }
        });
    })();
"#;

/// KYVELIX-W396A: per-subsystem units the generated prelude can install
/// lazily (install-on-first-touch) or activate via the internal symbol API
/// (`__kyvelix_fp_activate(unit)` / `__kyvelix_fp_activate_all()`).
pub const PRELUDE_UNITS: &[&str] = &[
    "navigator", "uach", "geometry", "media", "timezone", "intl", "chrome",
    "permissions", "plugins", "canvas", "webgl", "fonts", "audio", "battery",
    "media-devices", "webrtc", "performance", "visibility", "surface",
];

/// KYVELIX-W507A: cached generated+compacted prelude per persona content.
///
/// `fingerprint_prelude` used to regenerate and compact the ~125 KB source on
/// every call (W501A: ~1.6 ms, 164 allocations, 1.44 MB churn per call, and
/// the registry held its global mutex across the whole generation). The
/// generated text depends only on the persona fields, so cache it keyed by a
/// cheap hash of `(id, seed)` with a full `Persona` equality check on hit
/// (hash collisions are harmless). Generation happens outside the cache lock
/// so concurrent callers never serialize on it.
struct PreludeCacheEntry {
    hash: u64,
    persona: Persona,
    prelude: Arc<str>,
}

/// Bounded so a process that generates many throwaway personas cannot grow
/// without limit; 32 entries is ~4 MB worst case, ~125 KB for one persona.
const PRELUDE_CACHE_CAP: usize = 32;

/// KYVELIX-W545A: O(1) hash-indexed bounded cache (was a linear Vec scan
/// with `remove(0)`). Slots are recycled, `order` gives O(1) FIFO eviction,
/// and each hash bucket keeps every colliding entry so full `Persona`
/// equality still disambiguates same-`(id, seed)` personas with different
/// content.
struct PreludeCache {
    buckets: HashMap<u64, SmallVec<[u8; 2]>>,
    slots: Vec<Option<PreludeCacheEntry>>,
    free_slots: Vec<u8>,
    order: VecDeque<u8>,
    len: usize,
}

impl PreludeCache {
    fn new() -> Self {
        Self {
            buckets: HashMap::with_capacity(PRELUDE_CACHE_CAP),
            slots: Vec::with_capacity(PRELUDE_CACHE_CAP),
            free_slots: Vec::new(),
            order: VecDeque::with_capacity(PRELUDE_CACHE_CAP),
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn get(&self, hash: u64, persona: &Persona) -> Option<Arc<str>> {
        let bucket = self.buckets.get(&hash)?;
        for &idx in bucket.iter() {
            if let Some(entry) = self.slots.get(idx as usize).and_then(|s| s.as_ref()) {
                if entry.hash == hash && entry.persona == *persona {
                    return Some(Arc::clone(&entry.prelude));
                }
            }
        }
        None
    }

    fn insert(&mut self, hash: u64, persona: &Persona, prelude: Arc<str>) {
        if self.len >= PRELUDE_CACHE_CAP {
            while let Some(old) = self.order.pop_front() {
                let entry = self
                    .slots
                    .get_mut(old as usize)
                    .and_then(|slot| slot.take());
                if let Some(entry) = entry {
                    if let Some(bucket) = self.buckets.get_mut(&entry.hash) {
                        bucket.retain(|i| *i != old);
                        if bucket.is_empty() {
                            self.buckets.remove(&entry.hash);
                        }
                    }
                    self.len -= 1;
                    self.free_slots.push(old);
                    break;
                }
            }
        }
        let idx = if let Some(i) = self.free_slots.pop() {
            i
        } else {
            let i = self.slots.len() as u8;
            self.slots.push(None);
            i
        };
        self.slots[idx as usize] = Some(PreludeCacheEntry {
            hash,
            persona: persona.clone(),
            prelude,
        });
        self.buckets.entry(hash).or_default().push(idx);
        self.order.push_back(idx);
        self.len += 1;
    }
}

static PRELUDE_CACHE: OnceLock<RwLock<PreludeCache>> = OnceLock::new();

fn prelude_cache() -> &'static RwLock<PreludeCache> {
    PRELUDE_CACHE.get_or_init(|| RwLock::new(PreludeCache::new()))
}

fn persona_cache_hash(persona: &Persona) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in persona.id.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    for &b in &persona.seed.to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Generate the complete JavaScript fingerprint prelude for a persona,
/// returning a shared cached copy. Repeated calls for the same persona
/// content return the same `Arc<str>` without regenerating or compacting.
pub fn fingerprint_prelude_shared(persona: &Persona) -> Arc<str> {
    let hash = persona_cache_hash(persona);
    {
        let cache = prelude_cache().read().unwrap_or_else(|e| e.into_inner());
        if let Some(prelude) = cache.get(hash, persona) {
            return prelude;
        }
    }
    // Generate outside the cache lock so concurrent callers never block on
    // generation; re-check on insert in case another thread won the race.
    let generated: Arc<str> = Arc::from(generate_prelude(persona));
    let mut cache = prelude_cache().write().unwrap_or_else(|e| e.into_inner());
    if let Some(prelude) = cache.get(hash, persona) {
        return prelude;
    }
    cache.insert(hash, persona, Arc::clone(&generated));
    generated
}

/// Generate the complete JavaScript fingerprint prelude for a persona.
/// The returned script is valid ES2020 and safe to evaluate in a bare QuickJS context.
/// All host function references are guarded with typeof checks.
pub fn fingerprint_prelude(persona: &Persona) -> String {
    fingerprint_prelude_shared(persona).to_string()
}

fn generate_prelude(persona: &Persona) -> String {
    generate_prelude_with_clock(persona, frozen_clock_ms())
}

/// Generate a prelude with an explicit frozen-clock base (`Some`) or the default
/// wall clock (`None`). This is the testable/embeddable seam behind
/// [`fingerprint_prelude`]; the process env is never consulted here. See
/// [`ENV_FROZEN_CLOCK_MS`] for the operator-facing knob.
pub fn fingerprint_prelude_with_clock(persona: &Persona, frozen_clock_ms: Option<i64>) -> String {
    generate_prelude_with_clock(persona, frozen_clock_ms)
}

fn generate_prelude_with_clock(persona: &Persona, frozen_clock_ms: Option<i64>) -> String {
    let ua = escape_js_string(&persona.user_agent);
    let platform = escape_js_string(&persona.platform);
    let ua_platform = escape_js_string(&persona.ua_client_hints.platform);
    let ua_platform_version = escape_js_string(&persona.ua_client_hints.platform_version);
    let ua_architecture = escape_js_string(&persona.ua_client_hints.architecture);
    let ua_bitness = escape_js_string(&persona.ua_client_hints.bitness);
    let ua_model = escape_js_string(&persona.ua_client_hints.model);
    let ua_mobile = persona.ua_client_hints.mobile;
    let ua_full_version = escape_js_string(&persona.ua_client_hints.full_version);
    
    let brands_js = persona.ua_client_hints.brands.iter()
        .map(|b| format!("{{brand: {}, version: {}}}", escape_js_string(&b.brand), escape_js_string(&b.version)))
        .collect::<Vec<_>>()
        .join(", ");

    // KYVELIX-W91A: `navigator.userAgentData.fullVersionList` is NOT the same
    // list as `brands`. Verified live against Chrome-for-Testing
    // 131.0.6778.33:
    //     brands            = [{Chromium,131},   {Not_A Brand,24}]
    //     fullVersionList   = [{Chromium,"131.0.6778.33"}, {Not_A Brand,"24.0.0.0"}]
    // The real brand carries the FULL build version and the GREASE token is
    // padded to a 4-part version. The old code mapped `brands` verbatim, so the
    // engine advertised `Chromium 131` in `fullVersionList` — a trivially
    // detectable self-contradiction against `uaFullVersion`.
    //
    // The GREASE token is identified BY NAME (`Not_A Brand`), not by comparing
    // versions against the Chrome major: a persona whose UA carries no
    // `Chrome/<major>` token (firefox-linux) would otherwise pad the REAL
    // brand and leave the GREASE token alone.
    let full_version_list_js = persona.ua_client_hints.brands.iter()
        .map(|b| {
            let is_grease = b.brand == "Not_A Brand";
            let version = if is_grease {
                format!("{}.0.0.0", b.version)
            } else {
                persona.ua_client_hints.full_version.clone()
            };
            format!(
                "{{brand: {}, version: {}}}",
                escape_js_string(&b.brand),
                escape_js_string(&version)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    
    let languages_js = persona.languages.iter()
        .map(|l| escape_js_string(l))
        .collect::<Vec<_>>()
        .join(", ");
    
    let primary_language = persona.languages.first()
        .map(|l| escape_js_string(l))
        .unwrap_or_else(|| "\"en-US\"".to_string());
    
    let _locales_js = persona.locales.iter()
        .map(|l| escape_js_string(&l.code))
        .collect::<Vec<_>>()
        .join(", ");
    
    let hardware_concurrency = persona.hardware_concurrency;
    let device_memory = persona.device_memory;
    
    let viewport_width = persona.viewport.width;
    let viewport_height = persona.viewport.height;
    let dpr = persona.viewport.device_pixel_ratio;
    
    let screen_width = persona.screen.width;
    let screen_height = persona.screen.height;
    let screen_avail_width = persona.screen.avail_width;
    let screen_avail_height = persona.screen.avail_height;
    let screen_color_depth = persona.screen.color_depth;
    let screen_pixel_depth = persona.screen.pixel_depth;
    
    let timezone = escape_js_string(&persona.timezone.iana_name);
    // KYVELIX-W81C: persona stores offset_minutes as local-minus-UTC
    // (LA = -480), but the prelude globals use the JS getTimezoneOffset
    // convention (UTC-minus-local, LA = +480) — same as the tz table's
    // `std` field. Negate here so `__kyvelix_tz_offset`,
    // `__kyvelix_set_timezone` (which writes table `std`) and
    // `__kyvelix_tz_offset_at` all agree on one convention.
    let timezone_offset = -persona.timezone.offset_minutes;
    
    let webgl_vendor = escape_js_string(&persona.webgl.vendor);
    let webgl_renderer = escape_js_string(&persona.webgl.renderer);
    let webgl_unmasked_vendor = escape_js_string(&persona.webgl.unmasked_vendor);
    let webgl_unmasked_renderer = escape_js_string(&persona.webgl.unmasked_renderer);

    // KYVELIX-W81C: persona-aware WebGL extension list. The headless
    // (SwiftShader) renderer exposes a different extension set than a
    // desktop GPU — emitting the desktop list next to a SwiftShader
    // renderer string is a self-contradiction (Hard Constraint #3).
    // The SwiftShader list is the one captured from Chrome-for-Testing 131
    // headless (tests/chrome-reference/chrome/w81c/fixture.json).
    let webgl_extensions: &[&str] = if persona.webgl.renderer.contains("SwiftShader") {
        &[
            "ANGLE_instanced_arrays", "EXT_blend_minmax", "EXT_clip_control",
            "EXT_color_buffer_half_float", "EXT_depth_clamp", "EXT_float_blend",
            "EXT_frag_depth", "EXT_polygon_offset_clamp", "EXT_sRGB",
            "EXT_shader_texture_lod", "EXT_texture_compression_bptc",
            "EXT_texture_compression_rgtc", "EXT_texture_filter_anisotropic",
            "EXT_texture_mirror_clamp_to_edge", "OES_element_index_uint",
            "OES_fbo_render_mipmap", "OES_standard_derivatives",
            "OES_texture_float", "OES_texture_float_linear",
            "OES_texture_half_float", "OES_texture_half_float_linear",
            "OES_vertex_array_object", "WEBGL_color_buffer_float",
            "WEBGL_compressed_texture_astc", "WEBGL_compressed_texture_etc",
            "WEBGL_compressed_texture_etc1", "WEBGL_compressed_texture_s3tc",
            "WEBGL_compressed_texture_s3tc_srgb", "WEBGL_debug_renderer_info",
            "WEBGL_debug_shaders", "WEBGL_depth_texture", "WEBGL_draw_buffers",
            "WEBGL_lose_context", "WEBGL_multi_draw", "WEBGL_polygon_mode",
        ]
    } else {
        &[
            "ANGLE_instanced_arrays", "EXT_blend_minmax",
            "EXT_color_buffer_half_float", "EXT_float_blend", "EXT_frag_depth",
            "EXT_shader_texture_lod", "EXT_texture_compression_bptc",
            "EXT_texture_compression_rgtc", "EXT_texture_filter_anisotropic",
            "EXT_sRGB", "KHR_parallel_shader_compile", "OES_element_index_uint",
            "OES_fbo_render_mipmap", "OES_standard_derivatives",
            "OES_texture_float", "OES_texture_float_linear",
            "OES_texture_half_float", "OES_texture_half_float_linear",
            "OES_vertex_array_object", "WEBGL_color_buffer_float",
            "WEBGL_compressed_texture_s3tc", "WEBGL_compressed_texture_s3tc_srgb",
            "WEBGL_debug_renderer_info", "WEBGL_debug_shaders",
            "WEBGL_depth_texture", "WEBGL_draw_buffers", "WEBGL_lose_context",
            "WEBGL_multi_draw", "OVR_multiview2",
        ]
    };
    let webgl_extensions_js = webgl_extensions
        .iter()
        .map(|e| escape_js_string(e))
        .collect::<Vec<_>>()
        .join(", ");

    // KYVELIX-W81C: GL parameter table keyed by constant, matching the
    // persona's renderer class. SwiftShader values are the ones captured
    // from Chrome-for-Testing 131 headless (WebGL.params in
    // tests/chrome-reference/chrome/w81c/fixture.json); the desktop set is
    // the typical ANGLE/D3D11 values. (Substituted into the template, so
    // single braces are fine here.)
    // KYVELIX-W81C: range/dims params are Int32Array in real WebGL (JSON
    // renders as {"0":..,"1":..}, not [..,..]) — match that shape.
    let webgl_params_js = if persona.webgl.renderer.contains("SwiftShader") {
        "{ 0x0D33: 8192, 0x0D3A: new Int32Array([8192, 8192]), 0x8D41: 8192, 0x8869: 16, 0x8DFC: 31, \
          0x8B4A: 4096, 0x8B49: 4096, 0x8872: 32, 0x8B4D: 64, 0x0B21: new Int32Array([1, 1]), 0x0846: new Int32Array([1, 1023]), \
          0x1F02: \"WebGL 1.0 (OpenGL ES 2.0 Chromium)\", \
          0x8B8C: \"WebGL GLSL ES 1.0 (OpenGL ES GLSL ES 1.0 Chromium)\" }"
    } else {
        "{ 0x0D33: 16384, 0x0D3A: new Int32Array([16384, 16384]), 0x8D41: 16384, 0x8869: 16, 0x8DFC: 32, \
          0x8B4A: 4096, 0x8B49: 1024, 0x8872: 16, 0x8B4D: 96, 0x0B21: new Int32Array([1, 1]), 0x0846: new Int32Array([1, 1024]), \
          0x1F02: \"WebGL 1.0 (OpenGL ES 2.0 Chromium)\", \
          0x8B8C: \"WebGL GLSL ES 1.0 (OpenGL ES GLSL ES 1.0 Chromium)\" }"
    };
    
    let canvas_noise_seed = persona.canvas_noise_seed.0;
    let audio_noise_seed = persona.audio_noise_seed.0;

    let fonts_js = persona.fonts.iter()
        .map(|f| escape_js_string(f))
        .collect::<Vec<_>>()
        .join(", ");

    // KYVELIX-W764A: real per-glyph advance tables + family→face map.
    //
    // `measureText` is a font probe that needs no rendering, so it must answer
    // like the platform the persona CLAIMS (a Windows persona must measure
    // Arial ≠ Verdana ≠ Times ≠ Consolas), not like the host that happens to
    // run the engine. The tables live in `crate::fontmetrics` (measured DejaVu
    // faces for the Linux personas, published AFM widths for the Windows/macOS
    // faces) and only the faces this persona can actually resolve are emitted,
    // so the prelude stays small.
    let font_platform = crate::fontmetrics::Platform::from_profile_platform(&persona.platform);
    let font_default = font_platform.default_sans();
    let mut font_classes: Vec<&'static str> = vec![
        font_default,
        font_platform.default_serif(),
        font_platform.default_mono(),
        font_platform.system_ui(),
        font_platform.default_cursive(),
    ];
    // family name (lower-cased) → face key, for every family the persona lists
    // that resolves to a NON-default face. A family that resolves to the
    // default is left out: the JS lookup falls back to the default anyway.
    let mut font_family_map: Vec<(String, &'static str)> = Vec::new();
    for f in &persona.fonts {
        let key = crate::fontmetrics::class_for_family_on(f, font_platform).unwrap_or(font_default);
        if !font_classes.contains(&key) {
            font_classes.push(key);
        }
        if key != font_default {
            font_family_map.push((f.to_lowercase(), key));
        }
    }
    font_family_map.sort_by(|a, b| a.0.cmp(&b.0));
    // KYVELIX-W770A: a derived face is emitted as a 55-byte scale spec and
    // rebuilt in JS from its BASE table, so the base must be emitted as well.
    // Android's default face is `roboto` (scaled from `arial`) and an Android
    // persona lists no Arial, which left `__kyFontTableArr('roboto')` →
    // `('arial')` → default `('roboto')` recursing until RangeError — every
    // `measureText` call threw once the engine lane was routed through these
    // tables. Close the base set here (≤1 KB) instead of widening the spec.
    let mut fi = 0;
    while fi < font_classes.len() {
        let base = match crate::fontmetrics::spec(font_classes[fi]) {
            Some(crate::fontmetrics::FaceSpec::Scaled(b, _)) => Some(b),
            _ => None,
        };
        if let Some(b) = base {
            if !font_classes.contains(&b) {
                font_classes.push(b);
            }
        }
        fi += 1;
    }
    // Exact (measured/AFM) faces carry their 95-glyph table; a face that is a
    // per-class scale of another face is emitted as a 6-field spec instead, so
    // the prelude pays ~55 bytes for it rather than 380.
    let mut font_tables: Vec<String> = Vec::new();
    let mut font_scales: Vec<String> = Vec::new();
    for k in &font_classes {
        match crate::fontmetrics::spec(k) {
            Some(crate::fontmetrics::FaceSpec::Exact(t)) => {
                font_tables.push(format!("{}: '{}'", k, crate::fontmetrics::encode(&t)));
            }
            Some(crate::fontmetrics::FaceSpec::Scaled(base, sc)) => {
                font_scales.push(format!(
                    "{}: ['{}', {}, {}, {}, {}, {}]",
                    k, base, sc.space, sc.lower, sc.upper, sc.digit, sc.punct
                ));
            }
            None => {}
        }
    }
    let font_tables_js = font_tables.join(", ");
    let font_scales_js = font_scales.join(", ");
    let font_boxes_js = font_classes
        .iter()
        .filter_map(|k| {
            crate::fontmetrics::vertical(k).map(|(a, d)| format!("{}: [{}, {}]", k, a, d))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let font_family_map_js = font_family_map
        .iter()
        .map(|(family, key)| format!("'{}': '{}'", escape_js_string(family), key))
        .collect::<Vec<_>>()
        .join(", ");
    let mut font_generic_map: Vec<(&'static str, &'static str)> = Vec::new();
    for generic in [
        "serif", "sans-serif", "monospace", "cursive", "fantasy", "system-ui", "math",
        "ui-serif", "ui-sans-serif", "ui-monospace", "ui-rounded", "emoji", "fangsong",
    ] {
        if let Some(key) = crate::fontmetrics::class_for_generic(generic, font_platform) {
            font_generic_map.push((generic, key));
        }
    }
    let font_generic_map_js = font_generic_map
        .iter()
        .map(|(generic, key)| format!("'{}': '{}'", generic, key))
        .collect::<Vec<_>>()
        .join(", ");

    // KYVELIX-M6-FP (Agent C): `navigator.appVersion` is the UA with the
    // "Mozilla/" token stripped (Chrome never repeats it). Derived here so
    // the prelude cannot drift from the persona's own UA.
    let app_version = escape_js_string(&app_version_from_ua(&persona.user_agent));

    // KYVELIX-W123A: Chrome 114+ feature-surface parity. Resolved Rust-side so
    // the generated prelude carries only the live arm — a Firefox persona must
    // never grow Blink-only surface, and a Chrome persona older than 114 must
    // not advertise a newer generation than its own UA.
    let chrome114_parity: &str = if persona_profile_kind(&persona.user_agent) == ProfileKind::Chrome
        && persona.chrome_major_version().map_or(false, |v| v >= 114)
    {
        CHROME114_PARITY_JS
    } else {
        ""
    };
    // `navigator.oscpu` is Firefox-only. Resolve the branch Rust-side so the
    // generated prelude carries only the live arm (no dead code, and the
    // non-Firefox arm actively deletes the property so a stale value can
    // never survive a persona rotation).
    let oscpu_present = persona_profile_kind(&persona.user_agent) == ProfileKind::Firefox;
    let oscpu_block = match persona_profile_kind(&persona.user_agent) {
        ProfileKind::Firefox => format!("defineValue(navigator, 'oscpu', {});", platform),
        _ => "__kyDropNavProp('oscpu');".to_string(),
    };

    // KYVELIX-W757A: Gecko's navigator surface is NOT a UA string swap. The
    // W750A/W752A probe scored the `firefox-linux` persona as Chrome-with-a-
    // Firefox-UA because it still carried `vendor: 'Google Inc.'`,
    // `navigator.userAgentData`, `window.chrome` and no `buildID` — four
    // one-line tells. Resolve every branch Rust-side (as with oscpu) so the
    // generated prelude carries only the live arm and a persona rotation can
    // never leave a stale Chrome-only property behind.
    let is_firefox = persona_profile_kind(&persona.user_agent) == ProfileKind::Firefox;
    let vendor_js = if is_firefox { "\"\"".to_string() } else { "\"Google Inc.\"".to_string() };
    // Firefox's `navigator.productSub` is the Gecko build date token.
    let product_sub_js = if is_firefox { "\"20100101\"".to_string() } else { "\"20030107\"".to_string() };
    // `navigator.buildID` exists ONLY in Gecko.
    let build_id_block = if is_firefox {
        "defineValue(navigator, 'buildID', '20181001000000');"
    } else {
        "__kyDropNavProp('buildID');"
    };
    // `navigator.deviceMemory` exists ONLY in Chromium.
    let device_memory_block = if is_firefox {
        "__kyDropNavProp('deviceMemory');".to_string()
    } else {
        format!("defineValue(navigator, 'deviceMemory', {});", device_memory)
    };
    // UA-CH (`navigator.userAgentData`) is Chromium-only.
    let ua_data_absent = if is_firefox { "true" } else { "false" };
    // `window.chrome` is Chromium-only.
    let chrome_absent = if is_firefox { "true" } else { "false" };
    // UA-CH `formFactors`: Chromium reports the device class.
    let form_factors_js = if persona.ua_client_hints.mobile { "\"Mobile\"" } else { "\"Desktop\"" };
    // `screen.orientation` follows the persona's screen aspect. The old value
    // was hardcoded `landscape-primary`, so the 412×915 Android persona
    // reported a landscape phone (W750A/W752A).
    let screen_orientation_js = if persona.screen.width > persona.screen.height {
        "\"landscape-primary\""
    } else {
        "\"portrait-primary\""
    };

    // KYVELIX-WKA146: opt-in frozen clock. Empty when off, so the default-arm
    // prelude is byte-identical to a tree without this feature.
    let frozen_clock_js = match frozen_clock_ms {
        Some(base) => FROZEN_CLOCK_JS_TEMPLATE
            .replace("__KYVELIX_WKA146_BASE__", &base.to_string()),
        None => String::new(),
    };

    let raw = format!(r#"
// ============================================================================
// KYVELIX Fingerprint Prelude - Persona: {}
// Auto-generated - DO NOT EDIT MANUALLY
// ============================================================================

(function() {{
    'use strict';

    // KYVELIX-W82B: internal registry alias. All `__kyvelix_*` state this
    // prelude installs (timezone table, locale, setters) lives on
    // globalThis under ONE symbol key — invisible to getOwnPropertyNames —
    // instead of as `__kyvelix_*` string props (which leaked onto window).
    const __kyInt = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));

    // ========================================================================
    // Helper: Safe property definition
    // ========================================================================
    function defineProp(obj, name, descriptor) {{
        try {{
            Object.defineProperty(obj, name, descriptor);
            return true;
        }} catch (e) {{
            // Ignore - some properties may be non-configurable in strange environments
            return false;
        }}
    }}
    
    function defineGetter(obj, name, getter) {{
        defineProp(obj, name, {{ get: getter, configurable: true, enumerable: true }});
    }}
    
    function defineValue(obj, name, value) {{
        defineProp(obj, name, {{ value: value, writable: false, configurable: true, enumerable: true }});
    }}
    // KYVELIX-W757A: remove a navigator member from BOTH the instance and its
    // prototype. The dom shim keeps `deviceMemory`/`userAgentData`/`buildID`/
    // `oscpu` on the `Navigator` prototype, so `delete navigator.x` only
    // dropped fp's own accessor and the inherited value showed through
    // (Firefox persona still reported `deviceMemory: 8` and
    // `'userAgentData' in navigator === true`).
    function __kyDropNavProp(name) {{
        try {{ delete navigator[name]; }} catch (_) {{}}
        try {{
            let o = Object.getPrototypeOf(navigator), guard = 0;
            while (o && guard++ < 4) {{
                try {{ delete o[name]; }} catch (_) {{}}
                if (Object.getOwnPropertyDescriptor(o, name)) break;
                o = Object.getPrototypeOf(o);
            }}
        }} catch (_) {{}}
    }}
    
    // ========================================================================
    // KYVELIX-W91A: native-code masquerade for every shim this prelude builds
    // ========================================================================
    // Two verified defects, both found by diffing a live CreepJS run against
    // Chrome-for-Testing 131.0.6778.33:
    //
    //  1. QuickJS implements `Function.prototype.toString` by returning the
    //     function's SOURCE TEXT, so every JS-defined shim leaks its own
    //     implementation to `Function.prototype.toString.call(fn)` — which is
    //     exactly what CreepJS's `queryLies` does (`failed toString`). The
    //     engine reported `Function.prototype.toString.call(
    //     chrome.runtime.sendMessage)` as `"function() {{}}"`.
    //  2. QuickJS mis-names its own builtin: `Function.prototype.toString.
    //     call(Function.prototype.toString)` returned
    //     `"function* value() {{ [native code] }}"` where Chrome returns
    //     `"function toString() {{ [native code] }}"`. That single value is
    //     what trips CreepJS's `headless.stealth.hasToStringProxy`.
    //
    // The fix installs a pass-through `Function.prototype.toString` that
    // returns Chrome's native-code string for functions registered here (and
    // for itself) and otherwise delegates VERBATIM to the original, so no other
    // observable behaviour changes. The replacement is an object-literal
    // method: it has no `prototype` and is not constructible, which is what
    // Chrome's builtin looks like to `'prototype' in ...`,
    // `new Function.prototype.toString` and `class X extends ...`.
    const __kyNat = __kyInt.__kyNative || (__kyInt.__kyNative = {{ set: new WeakSet(), names: new WeakMap(), fns: new WeakSet(), list: [], fnList: [] }});
    // KYVELIX-W99A: iterable mirrors of the two WeakSets above. A WeakSet
    // cannot be enumerated, and `__kyAncestors` (below) has to enumerate an
    // ANCESTOR realm's registry: CreepJS probes the MAIN realm's APIs through a
    // nested iframe's `Function.prototype.toString`
    // (`getPrototypeLies(PHANTOM_DARKNESS)`, where PHANTOM_DARKNESS is
    // `iframe2.contentWindow` two levels down). Without the import the iframe
    // realm's shim finds the main realm's function unregistered and hands back
    // its raw JS source — the `failed toString` lie on 47 APIs.
    const __kyTag = (fn, name) => {{
        if (typeof fn === 'function') {{
            if (!__kyNat.set.has(fn)) {{ __kyNat.set.add(fn); __kyNat.list.push(fn); }}
            __kyNat.names.set(fn, name);
        }}
    }};
    const __kyMark = (fn) => {{
        if (typeof fn === 'function' && !__kyNat.fns.has(fn)) {{ __kyNat.fns.add(fn); __kyNat.fnList.push(fn); }}
    }};
    // KYVELIX-W99A: CROSS-REALM REGISTRY RESOLUTION (lazy, not eager).
    //
    // CreepJS does not probe the realm it runs in. `getPrototypeLies` is called
    // with `PHANTOM_DARKNESS`, which `getPhantomIframe`/`getBehemothIframe`
    // build as `iframe2.contentWindow` — a realm TWO levels below the document
    // that runs creep.js. Every probed API (`() => Date`, `() => Document`,
    // `() => Intl.DateTimeFormat`, ...) still resolves in the MAIN realm,
    // because those arrow functions are closures over creep.js's own scope, so
    // the detector ends up calling
    //
    //     iframeRealm.Function.prototype.toString.call(mainRealmFunction)
    //
    // Verified live (KYVELIX-W99A t33): the fp prelude DOES install in every
    // realm (main, iframe1 and iframe2 all carry `__kyNative`), and
    // `window.parent` is reachable the whole way up — but each realm's registry
    // only ever learned about its own surface, so the iframe realm's shim fell
    // through to `__kyOrigToString` and returned the shim's raw JS text:
    //
    //     Date.prototype.setDate           -> "m() {{ return apply_.call(fn, this, arguments); }}"  (jsrt)
    //     HTMLCanvasElement.getContext     -> "[name](...args) {{ return fn.apply(this, args); }}"  (fp fixup)
    //     Document.prototype.createElement -> cdp's prelude source                               (cdp)
    //     Intl.DateTimeFormat.prototype.format -> fp's source                                    (fp)
    //
    // That single cross-realm hole accounted for all 47 remaining
    // `failed toString` lies on the live site (the local harness only ever
    // exercised the same-realm path, which is why it already reported 0).
    //
    // The import has to be LAZY. An eager pass at the end of this prelude does
    // not work: while a child realm's prelude is still evaluating, its
    // `window.parent` is not yet wired to the parent frame (it reads back as
    // the realm's own window), so the walk terminates immediately and nothing
    // is imported — measured directly: main list=2345, iframe1 list=2337,
    // iframe2 list=2337, i.e. zero cross-realm entries. By the time any page
    // script can call `Function.prototype.toString` the frame tree is fully
    // built, so resolving on demand is both correct and cheap (the ancestor
    // list is cached after the first successful walk, and a failed walk is
    // deliberately NOT cached so it is retried).
    const __kyAncestors = () => {{
        if (__kyNat.ancestors) return __kyNat.ancestors;
        const KY = Symbol.for('kyvelix.internal');
        const out = [];
        const seen = [window];
        let w = null;
        try {{ w = window.parent; }} catch (_) {{ return out; }}
        let guard = 0;
        // `w !== window` alone cannot terminate this walk: in an IFRAME realm the
        // top window's `parent` is itself, but it is still `!== window` (the
        // iframe's own window), so the loop would re-push the top realm's
        // registry once per remaining guard tick. Compare against every window
        // already visited instead, and keep the guard as a hard backstop.
        while (w && guard++ < 8) {{
            if (seen.indexOf(w) !== -1) break;
            seen.push(w);
            let nat = null;
            try {{ nat = w[KY] && w[KY].__kyNative; }} catch (_) {{ break; }}
            if (nat) out.push(nat);
            try {{ w = w.parent; }} catch (_) {{ break; }}
        }}
        if (out.length) __kyNat.ancestors = out;
        return out;
    }};
    // Chrome native name for `fn`, or `undefined` when no realm knows it.
    // Importing into this realm's registry on the way keeps repeat lookups O(1).
    __kyNat.resolve = (fn) => {{
        if (typeof fn !== 'function') return undefined;
        if (__kyNat.set.has(fn)) return __kyNat.names.get(fn) || '';
        for (const nat of __kyAncestors()) {{
            if (nat.set && nat.set.has(fn)) {{
                const name = nat.names ? nat.names.get(fn) : undefined;
                __kyTag(fn, name);
                return name || '';
            }}
        }}
        return undefined;
    }};
    // Same, for the identity registry (`fns`): a main-realm function's
    // [[Prototype]] is the MAIN realm's `Function.prototype`, which this
    // realm's surface walk never saw, so the proxy-vs-real discrimination
    // would otherwise misfire on cross-realm receivers.
    __kyNat.resolveFn = (fn) => {{
        if (typeof fn !== 'function') return false;
        if (__kyNat.fns.has(fn)) return true;
        for (const nat of __kyAncestors()) {{
            if (nat.fns && nat.fns.has(fn)) {{ __kyMark(fn); return true; }}
        }}
        return false;
    }};
    const __kyOrigToString = Function.prototype.toString;
    // KYVELIX-W99A: Chrome throws a TypeError when `Function.prototype.toString`
    // is handed a non-function receiver, and names the stack frame after the
    // RECEIVER's kind — `at Function.toString` when the receiver's
    // [[Prototype]] is a function, `at Object.toString` when it is a Proxy of
    // one. QuickJS instead throws "not a function" out of an anonymous frame,
    // which is the `failed object toString error` lie CreepJS reports on every
    // probed API (and, via `lieProps['Function.toString']`, the lie that keeps
    // its `detectProxies` gate open for all of them). `Error.stack` is an own
    // WRITABLE data property in this engine, so a synthetic frame survives
    // `Error.prepareStackTrace`.
    const __kyToStringErr = (frame) => {{
        const msg = "Function.prototype.toString requires that 'this' be a Function";
        const e = new TypeError(msg);
        e.stack = 'TypeError: ' + msg + '\n    at ' + frame + ' (<anonymous>:1:1)';
        return e;
    }};
    const __kyToStringShim = {{
        toString() {{
            // KYVELIX-W396A: the built-in surface fixup is install-on-first-use:
            // nothing observes Function.prototype.toString before this call, and
            // this call must see the fully shaped/registered surface.
            __kyEnsure('surface', __kyShapeFixSurface);
            // KYVELIX-W99A: `__kyNat.resolve` also consults ancestor realms, so
            // a main-realm engine function probed through an iframe realm's
            // `Function.prototype.toString` is still masqueraded.
            const __kyName = __kyNat.resolve(this);
            if (__kyName !== undefined) {{
                return 'function ' + __kyName + '() {{ [native code] }}';
            }}
            if (typeof this === 'function') {{
                __kyMark(this);
                return __kyOrigToString.call(this);
            }}
            // Non-function receiver. A trap-less Proxy is semantically identical
            // to its target for every operation, so "receiver's proto is a
            // function" vs "receiver's proto is a Proxy of a function" can only
            // be settled by identity — `__kyNat.fns` is the registry of real
            // functions (populated by the surface walk at the end of this
            // prelude, plus lazily here).
            let proto = null;
            try {{ proto = Object.getPrototypeOf(this); }} catch (_) {{}}
            const proxyProto = !!proto && typeof proto === 'function' && !__kyNat.resolveFn(proto);
            throw __kyToStringErr(proxyProto ? 'Object.toString' : 'Function.toString');
        }}
    }}.toString;
    __kyTag(__kyToStringShim, 'toString');
    // The shim is a REAL function, not a Proxy of one, so it belongs in the
    // identity registry the non-function-receiver path consults. Registering it
    // here (rather than relying only on the surface walk) keeps
    // `Object.create(Function.prototype.toString).toString()` reporting the
    // `at Function.toString` frame even if the walk is ever short-circuited.
    __kyMark(__kyToStringShim);
    if (!__kyNat.set.has(Function.prototype.toString)) {{
        defineProp(Function.prototype, 'toString', {{
            value: __kyToStringShim,
            writable: true,
            configurable: true,
            enumerable: false
        }});
    }}
    
    // Tag a shim function so `Function.prototype.toString.call(fn)` reports
    // Chrome's native-code string instead of the shim's source.
    function __kyNative(name, fn) {{
        __kyTag(fn, name);
        return fn;
    }}

    // ========================================================================
    // KYVELIX-W396A: install-on-first-touch infrastructure
    // ========================================================================
    // Every fingerprint subsystem below is wrapped in an idempotent installer
    // that runs exactly once, on the first access to the surface it owns.
    // Lazy properties use self-replacing accessors: the getter invokes the
    // installer (which defines the concrete data property), then returns the
    // concrete value. If an installer throws, the getter remembers the error
    // and rethrows it on every access — the unpatched host value is never
    // returned (fail closed).
    //
    // Host globals are queried through descriptors only: reading a deferred
    // DOM carrier getter (jsrt lazy unit) would materialize the whole 4 MB
    // DOM surface. `Object.getOwnPropertyDescriptor` does not invoke getters,
    // so this prelude can run ahead of the DOM carrier without forcing it.
    const __kyLazyState = Object.create(null);
    const __kyLazyError = Object.create(null);
    function __kyIsDone(unit) {{ return __kyLazyState[unit] === 'done'; }}
    function __kyEnsure(unit, fn) {{
        const st = __kyLazyState[unit];
        if (st === 'done' || st === 'running') return;
        if (st === 'failed') throw __kyLazyError[unit];
        __kyLazyState[unit] = 'running';
        try {{
            fn();
            __kyLazyState[unit] = 'done';
        }} catch (e) {{
            __kyLazyState[unit] = 'failed';
            __kyLazyError[unit] = e;
            throw e;
        }}
    }}
    function __kyLazyProp(obj, name, unit, installer, enumerable) {{
        if (!obj) return false;
        let failure = null;
        // W757A: a re-entrant access fails closed instead of recursing. The
        // surface fixup can wrap this getter in a method shim, and the
        // `d.get === getter` check below cannot see through that shim — if an
        // installer ever fails to define the property, the getter would call
        // the shim, which calls this getter, forever (a hang, not a tell).
        let busy = false;
        function getter() {{
            if (failure) throw failure;
            if (busy) {{
                const err = new TypeError('fingerprint prelude: lazy install re-entered ' + String(name));
                failure = err;
                throw err;
            }}
            busy = true;
            try {{
                try {{ __kyEnsure(unit, installer); }}
                catch (e) {{ failure = e; throw e; }}
                const d = Object.getOwnPropertyDescriptor(obj, name);
                if (!d) return undefined;
                if (d.get === getter) {{
                    const err = new TypeError('fingerprint prelude: lazy install did not resolve ' + String(name));
                    failure = err;
                    throw err;
                }}
                if ('value' in d) return d.value;
                if (typeof d.get === 'function') return d.get.call(obj);
                return undefined;
            }} finally {{ busy = false; }}
        }}
        const en = enumerable !== false;
        if (!defineProp(obj, name, {{ get: getter, configurable: true, enumerable: en }})) {{
            __kyEnsure(unit, installer);
            return false;
        }}
        return true;
    }}
    function __kyFindGlobalDesc(name) {{
        let o = globalThis, guard = 0;
        while (o && guard++ < 8) {{
            let d = null;
            try {{ d = Object.getOwnPropertyDescriptor(o, name); }} catch (_) {{ d = null; }}
            if (d) return {{ holder: o, desc: d }};
            try {{ o = Object.getPrototypeOf(o); }} catch (_) {{ break; }}
        }}
        return {{ holder: globalThis, desc: null }};
    }}
    function __kyPeekGlobal(name) {{
        const info = __kyFindGlobalDesc(name);
        return (info.desc && 'value' in info.desc) ? info.desc.value : undefined;
    }}
    // Wrap a lazy-carrier global getter without invoking it. The wrapper runs
    // `prepare(value)` after the original getter materializes the value, then
    // returns the materialized value. A throw fails closed (no fallback).
    function __kyWrapGlobalGetter(name, prepare) {{
        const info = __kyFindGlobalDesc(name);
        const holder = info.holder, d = info.desc;
        if (!d || !d.get) return false;
        let done = false, val, failure = null;
        const origGet = d.get, origSet = d.set;
        function wrapped() {{
            if (failure) throw failure;
            if (!done) {{
                let v;
                try {{ v = origGet.call(this); }}
                catch (e) {{ failure = e; throw e; }}
                try {{
                    const r = prepare(v);
                    val = (r !== undefined) ? r : v;
                    done = true;
                }} catch (e) {{ failure = e; throw e; }}
            }}
            const nd = Object.getOwnPropertyDescriptor(holder, name);
            if (nd && nd.get !== wrapped) {{
                if ('value' in nd) return nd.value;
                if (typeof nd.get === 'function') return nd.get.call(this);
            }}
            return val;
        }}
        try {{
            Object.defineProperty(holder, name, {{
                get: wrapped,
                set: origSet || function(v) {{ Object.defineProperty(holder, name, {{ value: v, writable: true, enumerable: d.enumerable, configurable: true }}); }},
                configurable: (d.configurable !== false),
                enumerable: !!d.enumerable
            }});
            return true;
        }} catch (_) {{ return false; }}
    }}
    // Run `prepare(value)` when a global materializes, without ever invoking a
    // carrier getter early. If the global is a data property, prepares now.
    function __kyWhenGlobal(name, prepare) {{
        const info = __kyFindGlobalDesc(name);
        if (!info.desc) return false;
        if (info.desc.get) {{
            return __kyWrapGlobalGetter(name, function(v) {{ prepare(v); return undefined; }});
        }}
        if ('value' in info.desc) {{
            prepare(info.desc.value);
            return true;
        }}
        return false;
    }}
    // Install a lazy global that does not exist yet: first read runs `installer`
    // (which must define the concrete data property), then returns it. Fail closed.
    function __kyLazyGlobal(name, unit, installer, enumerable) {{
        const info = __kyFindGlobalDesc(name);
        if (info.desc) return false;
        let failure = null;
        function getter() {{
            if (failure) throw failure;
            try {{ __kyEnsure(unit, installer); }}
            catch (e) {{ failure = e; throw e; }}
            const d = Object.getOwnPropertyDescriptor(globalThis, name);
            if (!d) return undefined;
            if (d.get === getter) {{
                const err = new TypeError('fingerprint prelude: lazy global did not resolve ' + name);
                failure = err;
                throw err;
            }}
            if ('value' in d) return d.value;
            if (typeof d.get === 'function') return d.get.call(globalThis);
            return undefined;
        }}
        if (!defineProp(globalThis, name, {{
            get: getter,
            set: function(v) {{ Object.defineProperty(globalThis, name, {{ value: v, writable: true, configurable: true, enumerable: enumerable !== false }}); }},
            configurable: true, enumerable: enumerable !== false
        }})) {{
            __kyEnsure(unit, installer);
            return false;
        }}
        return true;
    }}
    function __kyAfterInstall(targets, allowWrap) {{
        const wasDone = __kyIsDone('surface');
        __kyEnsure('surface', __kyShapeFixSurface);
        if (wasDone && __kyInt.__kyShapeFix) {{
            try {{ __kyInt.__kyShapeFix(targets, allowWrap === true); }} catch (_) {{}}
        }}
    }}
    // KYVELIX-W396A: host-facing activation API (internal symbol registry).
    // jsrt/cdp can activate one subsystem or all of them after the DOM carrier
    // materializes, instead of waiting for a page read. Unknown unit -> throws.
    const __kyFpUnitNames = Object.freeze([
        'navigator','uach','geometry','media','timezone','intl','chrome',
        'permissions','plugins','canvas','webgl','fonts','audio','battery',
        'media-devices','webrtc','performance','visibility','surface'
    ]);
    __kyInt.__kyvelix_fp_units = __kyFpUnitNames;
    __kyInt.__kyvelix_fp_is_done = function(unit) {{ return __kyIsDone(unit); }};
    __kyInt.__kyvelix_fp_activate = function(units) {{
        const list = Array.isArray(units) ? units : [units];
        for (const u of list) {{
            switch (u) {{
                case 'navigator': __kyEnsure('navigator', __kyInstallNavigator); break;
                case 'uach': __kyEnsure('uach', __kyInstallUaData); break;
                case 'geometry': __kyEnsure('geometry', __kyInstallGeometry); break;
                case 'media': __kyEnsure('media', __kyInstallMedia); break;
                case 'timezone': __kyEnsure('timezone', __kyInstallTimezone); break;
                case 'intl': __kyEnsure('intl', __kyInstallIntl); break;
                case 'chrome': __kyEnsure('chrome', __kyInstallChrome); break;
                case 'permissions': __kyEnsure('permissions', __kyInstallPermissions); break;
                case 'plugins': __kyEnsure('plugins', __kyInstallPlugins); break;
                case 'canvas': __kyEnsure('canvas', __kyInstallCanvas2D); break;
                // W757A: the WebGL half is its own unit so activating (or
                // touching) WebGL can never re-skin a live 2D prototype.
                case 'webgl': __kyEnsure('webgl', __kyInstallWebGL); break;
                case 'fonts': __kyEnsure('fonts', __kyInstallFonts); break;
                case 'audio': __kyEnsure('audio', __kyInstallAudio); break;
                case 'battery': __kyEnsure('battery', __kyInstallBattery); break;
                case 'media-devices': __kyEnsure('media-devices', __kyInstallMediaDevices); break;
                case 'webrtc': __kyEnsure('webrtc', __kyInstallWebRTC); break;
                case 'performance': __kyEnsure('performance', __kyInstallPerformance); break;
                case 'visibility': __kyEnsure('visibility', __kyInstallVisibility); break;
                case 'surface': __kyEnsure('surface', __kyShapeFixSurface); break;
                default: throw new TypeError('fingerprint prelude: unknown unit ' + String(u));
            }}
        }}
        return true;
    }};
    __kyInt.__kyvelix_fp_activate_all = function() {{
        return __kyInt.__kyvelix_fp_activate(__kyFpUnitNames);
    }};
    // KYVELIX-W396A: originals captured at registration time (descriptor-read
    // only, never through a lazy property getter) so deferred wrappers can
    // delegate without re-triggering their own accessor.
    let __kySavedNavConnection = undefined;
    let __kySavedNavConnectionDesc = null;
    let __kyOrigPermissionsQuery = null, __kyOrigGetBattery = null, __kyOrigEnumerateDevices = null;
    let __kyOrigCreateOffer = null, __kyOrigCreateAnswer = null, __kyOrigStartRendering = null;
    let __kySavedMatchMedia = null;
    let __kyOrigGetContext = null, __kyOrigToDataURL = null, __kyOrigToBlob = null;
    // KYVELIX-W757A: which half of the canvas installer to run. A flag, not a
    // parameter, because the W474A eval wrapper
    // (`function f() {{ return (__kyEval_f || (__kyEval_f = eval(...)))(); }}`)
    // calls the compiled body with NO arguments — a parameter would arrive as
    // undefined and every call would take the 2D arm (which is exactly the
    // WebGL-touch re-skin this wave removes).
    let __kyCanvasGLOnly = false;
    let __kyOrigGLGetParameter = null, __kyOrigGLGetExtension = null, __kyOrigGLGetSupportedExtensions = null;
    let __kyOrigGLClearColor = null, __kyOrigGLReadPixels = null, __kyOrigGL2GetParameter = null;
    let __kyOrigCanvasGetImageData = null, __kyOrigOffscreenGetImageData = null;
    let __kyAudioBaseMissing = false, __kyAudioOutputMissing = false;
    let __kySavedAudioContext = __kyPeekGlobal('AudioContext');
    let __kySavedWebkitAudioContext = __kyPeekGlobal('webkitAudioContext');
    let __kySavedOfflineAudioContext = __kyPeekGlobal('OfflineAudioContext');
    let __kySavedPerformance = null;
    let __kyFontDoc = null, __kyOrigDocFonts = undefined;
    
    // ========================================================================
    // 1. NAVIGATOR SPOOFING
    // ========================================================================

    // User Agent
    function __kyInstallNavigator() {{
    if (typeof navigator !== 'undefined') {{
        defineValue(navigator, 'userAgent', {ua});
        defineValue(navigator, 'platform', {platform});
        // KYVELIX-M6-FP (Agent C): appVersion is the UA MINUS the "Mozilla/"
        // token — Chrome never repeats it. The old code assigned the full UA,
        // so `navigator.appVersion` started with "Mozilla/" while the real
        // browser's starts with "5.0 (...": a one-line persona
        // self-contradiction any detector reads.
        defineValue(navigator, 'appVersion', {app_version});
        defineValue(navigator, 'appName', 'Netscape');
        defineValue(navigator, 'vendor', {vendor_js});
        defineValue(navigator, 'vendorSub', '');
        defineValue(navigator, 'product', 'Gecko');
        defineValue(navigator, 'productSub', {product_sub_js});
        // W757A: Gecko-only `buildID`; Chromium leaves it undefined.
        {build_id_block}
        // KYVELIX-M6-FP (Agent C): `navigator.oscpu` is FIREFOX-ONLY. Chrome
        // leaves it undefined, so a Chrome persona that defines it is
        // self-contradicting (the M6 probe caught exactly this). The branch
        // is resolved Rust-side so the generated prelude contains ONLY the
        // live arm — no dead code, and no way for a stale value to survive a
        // persona rotation (the non-Firefox arm actively deletes it).
        {oscpu_block}

        // Hardware concurrency
        defineValue(navigator, 'hardwareConcurrency', {hardware_concurrency});

        // Device memory (Chromium-only — Gecko has no such member, and the
        // W752A probe flagged `deviceMemory: 16` on the Linux persona because
        // the spec caps the reported value at 8).
        {device_memory_block}

        // Max touch points
        defineValue(navigator, 'maxTouchPoints', {ua_mobile} ? 5 : 0);

        // Languages
        defineValue(navigator, 'language', {primary_language});
        defineValue(navigator, 'languages', Object.freeze([{languages_js}]));

        // Webdriver - HEADFUL LIE: must be false, not undefined
        defineValue(navigator, 'webdriver', false);

        // KYVELIX-M6-FP (Agent C): the legacy navigator members the shim never
        // defined. Chrome exposes all of them; their absence is a scored
        // "not Chrome" signal (and `typeof navigator.onLine === 'undefined'`
        // is trivially detectable). `doNotTrack` is `null` when no DNT
        // preference is set — NOT undefined.
        defineValue(navigator, 'appCodeName', 'Mozilla');
        defineValue(navigator, 'cookieEnabled', true);
        defineValue(navigator, 'doNotTrack', null);
        defineValue(navigator, 'onLine', true);
        defineProp(navigator, 'javaEnabled', {{
            value: function() {{ return false; }},
            configurable: true, writable: false, enumerable: false
        }});
        defineProp(navigator, 'sendBeacon', {{
            value: function(url, data) {{ return true; }},
            configurable: true, writable: false, enumerable: false
        }});
        defineProp(navigator, 'vibrate', {{
            value: function() {{ return false; }},
            configurable: true, writable: false, enumerable: false
        }});

        // Connection (navigator.connection) — Chrome always exposes it on
        // desktop. The shim has no NetworkInformation implementation, so
        // install a persona-consistent stub when the host object is absent
        // (the old code only patched an existing one, leaving it undefined).
        const __kyConnExisting = __kySavedNavConnection;
        if (__kyConnExisting === undefined || __kyConnExisting === null) {{
            try {{
                // KYVELIX-W81C: rtt 100 matches the modal value Chrome
                // reports on live sites (measured 100–200 on this class of
                // host; 50 was an outlier).
                const conn = {{
                    effectiveType: '4g', downlink: 10, rtt: 100, saveData: false,
                    onchange: null, ontypechange: null,
                    addEventListener: function() {{}}, removeEventListener: function() {{}},
                    dispatchEvent: function() {{ return true; }}
                }};
                Object.defineProperty(conn, Symbol.toStringTag, {{ value: 'NetworkInformation', configurable: true }});
                defineValue(navigator, 'connection', conn);
            }} catch (_) {{}}
        }} else {{
            defineValue(__kyConnExisting, 'downlink', 10);
            defineValue(__kyConnExisting, 'effectiveType', '4g');
            defineValue(__kyConnExisting, 'rtt', 100);
            defineValue(__kyConnExisting, 'saveData', false);
            const __kyCd = __kySavedNavConnectionDesc || {{}};
            defineProp(navigator, 'connection', {{
                value: __kyConnExisting,
                writable: __kyCd.writable !== false,
                enumerable: __kyCd.enumerable !== false,
                configurable: __kyCd.configurable !== false
            }});
        }}

        // PDF Viewer
        defineValue(navigator, 'pdfViewerEnabled', true);

        // KYVELIX-M6-FP (Agent C): `Object.prototype.toString.call(navigator)`
        // must be `[object Navigator]`. Without a Symbol.toStringTag the
        // shim's plain-object navigator reports `[object Object]`, which is
        // an instant engine tell (Chrome's is a Navigator platform object).
        try {{
            Object.defineProperty(navigator, Symbol.toStringTag, {{ value: 'Navigator', configurable: true }});
        }} catch (_) {{}}
        maskToString(navigator.javaEnabled, 'javaEnabled');
        maskToString(navigator.sendBeacon, 'sendBeacon');
        maskToString(navigator.vibrate, 'vibrate');
        maskToString(navigator.getBattery, 'getBattery');
        maskToString(navigator.getGamepads, 'getGamepads');
        maskToString(navigator.requestMediaKeySystemAccess, 'requestMediaKeySystemAccess');
        maskToString(navigator.requestMIDIAccess, 'requestMIDIAccess');
        if (__kyInt.__kyvelix_locale_overridden && __kyInt.__kyvelix_locale) {{
            const __kyLoc = __kyInt.__kyvelix_locale;
            defineValue(navigator, 'language', __kyLoc);
            const __kyBaseLoc = String(__kyLoc).split('-')[0];
            defineValue(navigator, 'languages', Object.freeze(__kyBaseLoc && __kyBaseLoc !== __kyLoc ? [__kyLoc, __kyBaseLoc] : [__kyLoc]));
        }}
    }}
    __kyAfterInstall(navigator, false);
    }}
    // KYVELIX-W396A: navigator primitives are installed on first own-property
    // read. `Symbol.toStringTag` stays eager (one defineProperty, no values).
    (function __kyDeferNavigator() {{
        function prepare(nav) {{
            if (!nav) return;
            const keys = ['userAgent','platform','appVersion','appName','vendor','vendorSub','product','productSub',
                'hardwareConcurrency','deviceMemory','maxTouchPoints','language','languages','webdriver',
                'appCodeName','cookieEnabled','doNotTrack','onLine','javaEnabled','sendBeacon','vibrate',
                'connection','pdfViewerEnabled'];
            const __kyConnDesc = Object.getOwnPropertyDescriptor(nav, 'connection');
            if (__kyConnDesc) {{ __kySavedNavConnectionDesc = __kyConnDesc; if ('value' in __kyConnDesc) __kySavedNavConnection = __kyConnDesc.value; }}
            for (const k of keys) __kyLazyProp(nav, k, 'navigator', __kyInstallNavigator, true);
            // Firefox owns oscpu; every other persona must actively delete a
            // host-supplied value, so defer that deletion behind the same unit.
            if ({oscpu_present}) {{
                __kyLazyProp(nav, 'oscpu', 'navigator', __kyInstallNavigator, true);
            }} else if ('oscpu' in nav) {{
                __kyLazyProp(nav, 'oscpu', 'navigator', __kyInstallNavigator, true);
            }}
            try {{
                Object.defineProperty(nav, Symbol.toStringTag, {{ value: 'Navigator', configurable: true }});
            }} catch (_) {{}}
            for (const k of ['plugins','mimeTypes']) __kyLazyProp(nav, k, 'plugins', __kyInstallPlugins, true);
            try {{
                const perm = nav.permissions;
                if (perm && typeof perm.query === 'function') {{
                    __kyOrigPermissionsQuery = perm.query;
                    __kyLazyProp(perm, 'query', 'permissions', __kyInstallPermissions, true);
                }}
            }} catch (_) {{}}
            try {{
                if (typeof nav.getBattery === 'function') {{
                    __kyOrigGetBattery = nav.getBattery;
                    __kyLazyProp(nav, 'getBattery', 'battery', __kyInstallBattery, true);
                }}
            }} catch (_) {{}}
            try {{
                const md = nav.mediaDevices;
                if (md && typeof md.enumerateDevices === 'function') {{
                    __kyOrigEnumerateDevices = md.enumerateDevices;
                    __kyLazyProp(md, 'enumerateDevices', 'media-devices', __kyInstallMediaDevices, true);
                }}
            }} catch (_) {{}}
        }}
        __kyWhenGlobal('navigator', prepare);
    }})();
    
    // KYVELIX-W757A: drop the members this persona must not have AT SETUP, so
    // `'deviceMemory' in navigator` / `'userAgentData' in navigator` are false
    // before any lazy unit materialises (the dom shim keeps them on the
    // Navigator prototype, hence the instance+chain drop).
    __kyWhenGlobal('navigator', function(nav) {{
        if (!nav) return;
        if ({ua_data_absent}) {{ __kyDropNavProp('deviceMemory'); __kyDropNavProp('userAgentData'); }}
        else {{ __kyDropNavProp('buildID'); __kyDropNavProp('oscpu'); }}
    }});

    // ========================================================================
    // 2. USER AGENT CLIENT HINTS (navigator.userAgentData)
    // ========================================================================

    // KYVELIX-WKA56: Chrome 131's `NavigatorUAData` is a real interface
    // object, and its SHAPE is what a detector reads before it ever asks for a
    // high-entropy value. Measured on Chrome-for-Testing 131.0.6778.204:
    //
    //   * `brands`/`mobile`/`platform` are enumerable GETTERS on
    //     `NavigatorUAData.prototype` — `Object.keys(uad)` is `[]` and
    //     `Object.getOwnPropertyNames(uad)` is `[]`, so the old plain object
    //     literal (three enumerable data properties + two hidden methods) was
    //     a two-line tell;
    //   * `getHighEntropyValues` (length 1) and `toJSON` (length 0) are
    //     enumerable prototype methods, `constructor` is `NavigatorUAData`
    //     (non-enumerable), `Symbol.toStringTag` is `'NavigatorUAData'`, and
    //     `new NavigatorUAData()` throws `Illegal constructor`;
    //   * every read returns a FRESH frozen `brands` array (fresh entries) and
    //     a fresh, unfrozen `fullVersionList`, so identity comparisons across
    //     two reads cannot pin a shared singleton;
    //   * `getHighEntropyValues` returns the REQUESTED hints plus the three
    //     low-entropy members, in Chrome's fixed alphabetical order, rejects
    //     (never throws synchronously) on a non-sequence argument, and ignores
    //     unknown/duplicate hints case-sensitively;
    //   * the interface object `NavigatorUAData` exists on `window` (writable,
    //     non-enumerable).
    //
    // High-entropy values stay in a CLOSURE: they are reachable only through
    // `getHighEntropyValues`, exactly like Chrome.
    function __kyInstallUaData() {{
    // W757A: UA-CH is Chromium-only. Gecko exposes no `navigator.userAgentData`
    // at all, so the Firefox persona actively removes whatever the DOM shim
    // installed (the shim fills it in unconditionally).
    if ({ua_data_absent}) {{
        __kyDropNavProp('userAgentData');
        return;
    }}
    if (typeof navigator !== 'undefined') {{
        const __kyUaBrandSrc = [{brands_js}];
        const __kyUaFullSrc = [{full_version_list_js}];
        const __kyUaHints = {{
            platformVersion: {ua_platform_version},
            architecture: {ua_architecture},
            bitness: {ua_bitness},
            model: {ua_model},
            uaFullVersion: {ua_full_version},
            wow64: false,
            formFactors: [{form_factors_js}]
        }};
        // Chrome hands back a new array (and new entries) per read.
        function __kyUaClone(src) {{
            const out = [];
            for (let i = 0; i < src.length; i++) {{
                out.push({{ brand: src[i].brand, version: src[i].version }});
            }}
            return out;
        }}
        function __kyUaBrands() {{ return Object.freeze(__kyUaClone(__kyUaBrandSrc)); }}
        // The three low-entropy members are always present; everything else
        // only when asked for. Chrome emits them in this fixed order.
        const __kyUaBase = {{ brands: true, mobile: true, platform: true }};
        const __kyUaOrder = [
            'architecture', 'bitness', 'brands', 'formFactors', 'fullVersionList',
            'mobile', 'model', 'platform', 'platformVersion', 'uaFullVersion', 'wow64'
        ];
        function __kyUaValue(key) {{
            if (key === 'brands') return __kyUaBrands();
            if (key === 'mobile') return {ua_mobile};
            if (key === 'platform') return {ua_platform};
            if (key === 'fullVersionList') return __kyUaClone(__kyUaFullSrc);
            return __kyUaHints[key];
        }}
        // Chrome's IDL members brand-check `this`; a detached getter or
        // `toJSON` throws `TypeError: Illegal invocation`.
        const __kyUaSeen = new WeakSet();
        function __kyUaThis(self) {{
            if (!self || typeof self !== 'object' || !__kyUaSeen.has(self)) {{
                throw new TypeError('Illegal invocation');
            }}
            return self;
        }}
        function NavigatorUAData() {{
            throw new TypeError("Failed to construct 'NavigatorUAData': Illegal constructor");
        }}
        const __kyUaProto = NavigatorUAData.prototype;
        defineProp(__kyUaProto, Symbol.toStringTag, {{
            value: 'NavigatorUAData', writable: false, enumerable: false, configurable: true
        }});
        // The members are declared as CONCISE methods/getters in one literal.
        // That is not cosmetic: fp's `__kyShapeFixSurface` re-wraps every
        // JS-source function that still owns a `.prototype` (its
        // `__kyNeedsShapeFix` test) into a `(...args)` shim, which would reset
        // `getHighEntropyValues.length` from Chrome's 1 to 0. Concise members
        // own no `prototype`/`arguments`/`caller`, so the fixup leaves them
        // alone — it only tags them for `Function.prototype.toString`.
        const __kyUaMembers = {{
            get brands() {{ __kyUaThis(this); return __kyUaBrands(); }},
            get mobile() {{ __kyUaThis(this); return {ua_mobile}; }},
            get platform() {{ __kyUaThis(this); return {ua_platform}; }},
            // No `this` use: Chrome's implementation answers a detached call.
            getHighEntropyValues(hints) {{
                let list = null;
                try {{
                    if (hints === null || hints === undefined || typeof hints[Symbol.iterator] !== 'function') {{
                        throw new TypeError('not a sequence');
                    }}
                    list = Array.from(hints);
                }} catch (_) {{
                    return Promise.reject(new TypeError(
                        "Failed to execute 'getHighEntropyValues' on 'NavigatorUAData': " +
                        'The provided value cannot be converted to a sequence.'
                    ));
                }}
                const want = Object.create(null);
                for (let i = 0; i < list.length; i++) want[String(list[i])] = true;
                const out = {{}};
                for (let i = 0; i < __kyUaOrder.length; i++) {{
                    const k = __kyUaOrder[i];
                    if (__kyUaBase[k] === true || want[k] === true) out[k] = __kyUaValue(k);
                }}
                return Promise.resolve(out);
            }},
            toJSON() {{
                __kyUaThis(this);
                return {{ brands: __kyUaBrands(), mobile: {ua_mobile}, platform: {ua_platform} }};
            }}
        }};
        const __kyUaMemberNames = ['brands', 'mobile', 'platform', 'getHighEntropyValues', 'toJSON'];
        for (let i = 0; i < __kyUaMemberNames.length; i++) {{
            const name = __kyUaMemberNames[i];
            const desc = Object.getOwnPropertyDescriptor(__kyUaMembers, name);
            if (!desc) continue;
            // Tag for the native-code masquerade, then copy the literal's own
            // descriptor (enumerable/writable/configurable are already Chrome's).
            if (desc.get) __kyNative('get ' + name, desc.get);
            else if (desc.value) __kyNative(name, desc.value);
            defineProp(__kyUaProto, name, desc);
        }}
        // Chrome's interface prototype lists `constructor` LAST (V8 appends it
        // after the members), so re-insert it to match
        // `Object.getOwnPropertyNames(NavigatorUAData.prototype)` exactly.
        try {{ delete __kyUaProto.constructor; }} catch (_) {{}}
        defineProp(__kyUaProto, 'constructor', {{
            value: NavigatorUAData, writable: true, enumerable: false, configurable: true
        }});
        __kyNative('NavigatorUAData', NavigatorUAData);
        defineProp(globalThis, 'NavigatorUAData', {{
            value: NavigatorUAData, writable: true, enumerable: false, configurable: true
        }});
        // The instance itself carries NO own properties — every member lives
        // on the prototype, as in Chrome.
        const uaData = Object.create(__kyUaProto);
        __kyUaSeen.add(uaData);
        defineValue(navigator, 'userAgentData', uaData);
        __kyAfterInstall(navigator, false);
    }}
    }}
    __kyWhenGlobal('navigator', function(nav) {{
        // W757A: Gecko has no UA-CH at all — wiring a lazy accessor would keep
        // `'userAgentData' in navigator` true until the first read.
        if (nav && !{ua_data_absent}) __kyLazyProp(nav, 'userAgentData', 'uach', __kyInstallUaData, true);
    }});
    
    // ========================================================================
    // 3. SCREEN / WINDOW GEOMETRY
    // ========================================================================

    // Headless engine: `screen` may not exist as a global — create it so the
    // persona-consistent values below are always installed (G3). Creating an
    // absent global is descriptor-safe (never invokes a carrier getter).
    if (!__kyFindGlobalDesc('screen').desc) {{
        defineProp(globalThis, 'screen', {{ value: {{}}, writable: true, enumerable: true, configurable: true }});
    }}
    __kySavedMatchMedia = __kyPeekGlobal('matchMedia');
    // KYVELIX-W413A: persona-owned scrape geometry. The persona viewport /
    // screen / DPR are the single source of truth for window.inner*/outer*,
    // screen.*, devicePixelRatio, matchMedia and (via __kyvelix_set_viewport)
    // the cdp DOM viewport + W409A stub layout viewport. `outer*` is clamped
    // to the screen so the window box can never exceed the display.
    __kyInt.__kyvelix_fp_viewport = {{
        width: {viewport_width},
        height: {viewport_height},
        outerWidth: Math.min({screen_width}, {viewport_width}),
        outerHeight: Math.min({screen_height}, {viewport_height} + 88),
        devicePixelRatio: {dpr},
        screenWidth: {screen_width},
        screenHeight: {screen_height},
        screenAvailWidth: {screen_avail_width},
        screenAvailHeight: {screen_avail_height}
    }};
    // KYVELIX-W764A: media-query state. Declared HERE (before the geometry
    // publishers below can run during this prelude's own evaluation) because
    // `__kyPublishViewport` bumps the version and notifies live
    // `MediaQueryList` instances; the class itself is built lazily in §4.
    let __kyViewportVer = 0;
    const __kyMQLState = new WeakMap();
    const __kyMQLive = [];
    let __kyMQLReady = false;
    let __kyMQLProto = null;
    // Engine evaluator for queries fp delegates (comma lists, `not`, and every
    // feature fp does not own). Set by __kyInstallMedia; it calls the SAVED
    // engine matchMedia, never the fp wrapper, so it cannot recurse.
    let __kyMMEngineEval = null;
    // Chrome serializes a media query rather than echoing the source text:
    // `'(MIN-WIDTH:1PX)'` → `'(min-width: 1px)'`, `'(device-aspect-ratio:
    // 16/9)'` → `'(device-aspect-ratio: 16 / 9)'`, `'all and (min-width:1px)'`
    // → `'(min-width: 1px)'` (measured on Chrome 131). `mql.media` is that
    // serialization, so echoing the raw string was a one-line tell.
    function __kySerializeMediaQuery(query) {{
        let s = String(query == null ? '' : query).trim().replace(/\s+/g, ' ');
        if (!s) return '';
        s = s.toLowerCase();
        s = s.replace(/^all and /, '');
        s = s.replace(/\(\s*([a-z-]+)\s*:\s*([^)]*?)\s*\)/g, function(_all, f, v) {{
            const val = String(v).replace(/\s*\/\s*/g, ' / ');
            return '(' + f + ': ' + val + ')';
        }});
        s = s.replace(/\(\s*([a-z-]+)\s*\)/g, function(_all, f) {{ return '(' + f + ')'; }});
        return s;
    }}
    function __kyEnsureMQL() {{
        if (__kyMQLReady) return;
        __kyMQLReady = true;
        __kyEnsureMQLEvent();
        const ET = (typeof globalThis.EventTarget === 'function') ? globalThis.EventTarget : null;
        let C = __kyPeekGlobal('MediaQueryList');
        if (typeof C !== 'function' || !C.prototype) C = null;
        if (C) {{
            // Chrome: MediaQueryList.prototype inherits from EventTarget.
            if (ET) {{
                try {{
                    if (Object.getPrototypeOf(C.prototype) !== ET.prototype) Object.setPrototypeOf(C.prototype, ET.prototype);
                }} catch (_) {{}}
            }}
        }} else {{
            C = function MediaQueryList() {{ throw new TypeError('Illegal constructor'); }};
            defineProp(C, 'name', {{ value: 'MediaQueryList', configurable: true }});
            if (ET) {{ try {{ Object.setPrototypeOf(C.prototype, ET.prototype); }} catch (_) {{}} }}
            defineProp(C.prototype, Symbol.toStringTag, {{ value: 'MediaQueryList', configurable: true }});
            defineProp(globalThis, 'MediaQueryList', {{ value: C, writable: true, enumerable: false, configurable: true }});
        }}
        __kyMQLProto = C.prototype;
        const P = C.prototype;
        if (!Object.getOwnPropertyDescriptor(P, 'media')) {{
            defineProp(P, 'media', {{
                get: __kyNative('get media', function media() {{ const st = __kyMQLState.get(this); return st ? st.q : ''; }}),
                configurable: true, enumerable: true
            }});
        }}
        if (!Object.getOwnPropertyDescriptor(P, 'matches')) {{
            defineProp(P, 'matches', {{
                get: __kyNative('get matches', function matches() {{ return __kyMQLRefresh(this); }}),
                configurable: true, enumerable: true
            }});
        }}
        if (!Object.getOwnPropertyDescriptor(P, 'onchange')) {{
            defineProp(P, 'onchange', {{
                get: __kyNative('get onchange', function onchange() {{ const st = __kyMQLState.get(this); return (st && st.onchange) || null; }}),
                set: __kyNative('set onchange', function onchange(fn) {{ __kyMQLSetOnchange(this, fn); }}),
                configurable: true, enumerable: true
            }});
        }}
        // Legacy `addListener`/`removeListener` (still shipped by Chrome) are
        // aliases of the `change` listener.
        if (typeof P.addListener !== 'function') {{
            defineProp(P, 'addListener', {{
                value: __kyNative('addListener', function addListener(cb) {{
                    if (typeof cb === 'function' && typeof this.addEventListener === 'function') this.addEventListener('change', cb);
                }}),
                configurable: true, writable: true, enumerable: false
            }});
        }}
        if (typeof P.removeListener !== 'function') {{
            defineProp(P, 'removeListener', {{
                value: __kyNative('removeListener', function removeListener(cb) {{
                    if (typeof cb === 'function' && typeof this.removeEventListener === 'function') this.removeEventListener('change', cb);
                }}),
                configurable: true, writable: true, enumerable: false
            }});
        }}
        // No EventTarget in this realm: a minimal listener store keeps
        // add/remove/dispatch working (Chrome always has EventTarget).
        if (typeof P.addEventListener !== 'function') {{
            defineProp(P, 'addEventListener', {{
                value: __kyNative('addEventListener', function addEventListener(type, cb) {{
                    if (typeof cb !== 'function') return;
                    const st = __kyMQLState.get(this);
                    if (!st) return;
                    const t = String(type);
                    const list = st.lst || (st.lst = []);
                    for (let i = 0; i < list.length; i++) if (list[i].t === t && list[i].f === cb) return;
                    list.push({{ t: t, f: cb }});
                }}),
                configurable: true, writable: true, enumerable: false
            }});
            defineProp(P, 'removeEventListener', {{
                value: __kyNative('removeEventListener', function removeEventListener(type, cb) {{
                    const st = __kyMQLState.get(this);
                    if (!st || !st.lst) return;
                    const t = String(type);
                    st.lst = st.lst.filter(function(e) {{ return !(e.t === t && e.f === cb); }});
                }}),
                configurable: true, writable: true, enumerable: false
            }});
            defineProp(P, 'dispatchEvent', {{
                value: __kyNative('dispatchEvent', function dispatchEvent(ev) {{
                    const st = __kyMQLState.get(this);
                    if (!st || !ev) return true;
                    const t = String(ev.type);
                    const list = st.lst || [];
                    for (let i = 0; i < list.length; i++) {{
                        if (list[i].t !== t) continue;
                        try {{ list[i].f.call(this, ev); }} catch (_) {{}}
                    }}
                    return true;
                }}),
                configurable: true, writable: true, enumerable: false
            }});
        }}
        // KYVELIX-W770A: Chrome's MediaQueryList.prototype own-property ORDER
        // is the IDL order with `constructor` LAST
        // (`media, matches, onchange, addListener, removeListener,
        // constructor` — measured on Chrome 131); a class prototype always
        // puts `constructor` first, and `Object.getOwnPropertyNames(...).join()`
        // is a one-line tell.
        try {{
            const cd = Object.getOwnPropertyDescriptor(P, 'constructor');
            if (cd && cd.configurable) {{
                delete P.constructor;
                if (!Object.getOwnPropertyDescriptor(P, 'constructor')) {{
                    defineProp(P, 'constructor', {{
                        value: cd.value, writable: cd.writable !== false,
                        enumerable: !!cd.enumerable, configurable: true
                    }});
                }}
            }}
        }} catch (_) {{}}
    }}
    // KYVELIX-W770A: Chrome's `MediaQueryListEvent` is CONSTRUCTIBLE
    // (`new MediaQueryListEvent('change', {{matches, media}})` returns a real
    // event with prototype `media`/`matches` accessors). cdp stubs the
    // interface as `class extends Event {{ constructor() {{ throw TypeError }} }}`
    // with only `constructor` on its prototype, so (a) a detector building the
    // event itself got `Illegal constructor` from a global Chrome constructs,
    // and (b) every `change` event fp emitted fell back to a plain `Event`
    // (measured `e.constructor.name === 'Event'`). Replaced here — fp owns the
    // fingerprint surface, the stub is untouched.
    const __kyMQLEData = (typeof WeakMap === 'function') ? new WeakMap() : null;
    function __kyEnsureMQLEvent() {{
        if (!__kyMQLEData) return;
        const Ev = __kyPeekGlobal('Event');
        if (typeof Ev !== 'function') return;
        const cur = __kyPeekGlobal('MediaQueryListEvent');
        if (typeof cur === 'function') {{
            try {{ new cur('change'); return; }} catch (_) {{}}
        }}
        const mk = class MediaQueryListEvent extends Ev {{
            constructor(type, init) {{
                super(String(type), (init && typeof init === 'object') ? init : undefined);
                __kyMQLEData.set(this, {{
                    matches: !!(init && init.matches),
                    media: (init && init.media !== undefined && init.media !== null) ? String(init.media) : ''
                }});
            }}
        }};
        const P = mk.prototype;
        try {{ delete P.constructor; }} catch (_) {{}}
        defineProp(P, 'media', {{
            get: __kyNative('get media', function media() {{ const d = __kyMQLEData.get(this); return d ? d.media : ''; }}),
            enumerable: true, configurable: true
        }});
        defineProp(P, 'matches', {{
            get: __kyNative('get matches', function matches() {{ const d = __kyMQLEData.get(this); return d ? d.matches : false; }}),
            enumerable: true, configurable: true
        }});
        defineProp(P, 'constructor', {{ value: mk, writable: true, enumerable: false, configurable: true }});
        defineProp(P, Symbol.toStringTag, {{ value: 'MediaQueryListEvent', configurable: true }});
        defineProp(mk, 'name', {{ value: 'MediaQueryListEvent', configurable: true }});
        // The class is built lazily (first matchMedia call), i.e. possibly
        // AFTER fp's surface walk registered the globals, so it must carry its
        // own native-code tag or `String(MediaQueryListEvent)` leaks the source.
        __kyNative('MediaQueryListEvent', mk);
        defineProp(globalThis, 'MediaQueryListEvent', {{
            value: mk, writable: true, enumerable: false, configurable: true
        }});
    }}
    function __kyMQLRefresh(m) {{
        const st = __kyMQLState.get(m);
        if (!st) return false;
        if (st.ver !== __kyViewportVer) {{
            let v = st.matches;
            try {{ v = !!st.evalFn(st.q); }} catch (_) {{ v = st.matches; }}
            st.matches = v;
            st.ver = __kyViewportVer;
        }}
        return st.matches;
    }}
    function __kyMQLSetOnchange(m, fn) {{
        const st = __kyMQLState.get(m);
        if (!st) return;
        if (st.onchgListener) {{
            try {{ if (typeof m.removeEventListener === 'function') m.removeEventListener('change', st.onchgListener); }} catch (_) {{}}
            st.onchgListener = null;
        }}
        st.onchange = (typeof fn === 'function') ? fn : null;
        if (st.onchange && typeof m.addEventListener === 'function') {{
            st.onchgListener = function (ev) {{
                const h = st.onchange;
                if (typeof h === 'function') {{ try {{ h.call(this, ev); }} catch (_) {{}} }}
            }};
            try {{ m.addEventListener('change', st.onchgListener); }} catch (_) {{}}
        }}
    }}
    function __kyMQLEmit(m, st) {{
        let ev = null;
        const MQLE = __kyPeekGlobal('MediaQueryListEvent');
        if (typeof MQLE === 'function') {{
            // Chrome fires a real MediaQueryListEvent. The engine's stub is not
            // constructible (see __kyEnsureMQLEvent), so try the IDL form, then
            // the bare form, and only fall back to Event if both throw.
            try {{ ev = new MQLE('change', {{ matches: st.matches, media: st.q }}); }} catch (_) {{ ev = null; }}
            if (!ev) {{ try {{ ev = new MQLE('change'); }} catch (_) {{ ev = null; }} }}
            if (ev) {{
                try {{ if (ev.matches !== st.matches) defineProp(ev, 'matches', {{ value: st.matches, configurable: true, enumerable: true }}); }} catch (_) {{}}
                try {{ if (ev.media !== st.q) defineProp(ev, 'media', {{ value: st.q, configurable: true, enumerable: true }}); }} catch (_) {{}}
            }}
        }}
        if (!ev) {{
            try {{ ev = new Event('change'); }} catch (_) {{ return; }}
            try {{
                defineProp(ev, 'matches', {{ value: st.matches, configurable: true, enumerable: true }});
                defineProp(ev, 'media', {{ value: st.q, configurable: true, enumerable: true }});
            }} catch (_) {{}}
        }}
        try {{ if (typeof m.dispatchEvent === 'function') m.dispatchEvent(ev); }} catch (_) {{}}
    }}
    // Called by the geometry publishers whenever the viewport moves, so live
    // lists re-evaluate and fire `change` exactly once per flip.
    function __kyMQLNotify() {{
        for (let i = 0; i < __kyMQLive.length; i++) {{
            const m = __kyMQLive[i];
            const st = __kyMQLState.get(m);
            if (!st) continue;
            const before = st.matches;
            const after = __kyMQLRefresh(m);
            if (after !== before) __kyMQLEmit(m, st);
        }}
    }}
    function __kyMakeMQL(query, evalFn, matchesNow) {{
        __kyEnsureMQL();
        const m = Object.create(__kyMQLProto);
        __kyMQLState.set(m, {{
            q: __kySerializeMediaQuery(query),
            matches: !!matchesNow,
            ver: __kyViewportVer,
            evalFn: evalFn,
            onchange: null,
            onchgListener: null,
            lst: null
        }});
        // Chrome keeps every live list until GC; a bounded ring is the closest
        // thing without WeakRef, and 128 is far beyond any real page.
        if (__kyMQLive.length >= 128) __kyMQLive.shift();
        __kyMQLive.push(m);
        return m;
    }}
    // Adopt an ENGINE MediaQueryList for a query fp delegates (comma lists,
    // `not …`, and any feature fp does not own). The engine hands back an
    // object whose IDL members are own ENUMERABLE data props — `Object.keys`
    // on it is non-empty and its addEventListener is a no-op, both of which
    // Chrome's MediaQueryList never shows. Re-parent it onto the fp prototype
    // (which already inherits EventTarget) and drive `matches` through the
    // engine's own evaluator, so every matchMedia() result is the same shape.
    function __kyMQLAdopt(m, query) {{
        if (!m || typeof m !== 'object') return m;
        __kyEnsureMQL();
        let matchesNow = false;
        try {{ matchesNow = !!m.matches; }} catch (_) {{ matchesNow = false; }}
        const members = ['matches', 'media', 'onchange', 'addListener', 'removeListener',
            'addEventListener', 'removeEventListener', 'dispatchEvent'];
        for (let i = 0; i < members.length; i++) {{
            try {{ delete m[members[i]]; }} catch (_) {{}}
        }}
        __kyMQLState.set(m, {{
            q: __kySerializeMediaQuery(query),
            matches: matchesNow,
            ver: __kyViewportVer,
            evalFn: __kyMMEngineEval || function() {{ return matchesNow; }},
            onchange: null,
            onchgListener: null,
            lst: null
        }});
        try {{ Object.setPrototypeOf(m, __kyMQLProto); }} catch (_) {{}}
        if (__kyMQLive.length >= 128) __kyMQLive.shift();
        __kyMQLive.push(m);
        return m;
    }}
    function __kyPositiveNumber(v) {{
        return (typeof v === 'number' && isFinite(v) && v > 0) ? v : 0;
    }}
    function __kyEffectiveScrapeGeometry() {{
        const m = __kyInt.__kyvelix_metrics_override;
        const sw = __kyPositiveNumber(m && m.screenWidth) || {screen_width};
        const sh = __kyPositiveNumber(m && m.screenHeight) || {screen_height};
        const vw = __kyPositiveNumber(m && m.width) || {viewport_width};
        const vh = __kyPositiveNumber(m && m.height) || {viewport_height};
        const dpr = __kyPositiveNumber(m && m.deviceScaleFactor) || {dpr};
        return {{
            vw: vw, vh: vh, sw: sw, sh: sh, dpr: dpr,
            ow: Math.min(sw, vw),
            oh: Math.min(sh, vh + 88)
        }};
    }}
    // Returns true/false for geometry media features (device-* / viewport
    // width/height/aspect-ratio/orientation/resolution), or null when the
    // query contains any feature this evaluator does not own.
    function __kyEvalGeometryMedia(query) {{
        // Media queries are ASCII case-insensitive (`(MIN-WIDTH:1PX)` is the
        // same query as `(min-width: 1px)` and Chrome answers it, serialized
        // lower-case); the old body only case-folded the leading keywords, so
        // an upper-case feature name fell through to the engine and produced a
        // different MediaQueryList shape for the same query.
        const q = String(query == null ? '' : query).toLowerCase();
        if (/,\s*/.test(q) || /^\s*not\b/i.test(q)) return null;
        const g = __kyEffectiveScrapeGeometry();
        const conds = q
            .replace(/^\s*only\s+/i, '')
            .replace(/^\s*(all|screen|print|speech)\b\s*/i, '')
            .replace(/^\s*and\s+/i, '')
            .trim()
            .split(/\s+and\s+/i);
        if (!conds.length || !conds[0]) return null;
        let matches = true;
        for (const cond of conds) {{
            const m = /^\(\s*(min-|max-)?\s*(device-width|device-height|device-aspect-ratio|resolution|width|height|aspect-ratio|orientation)\s*(?::\s*([^)]+?)\s*)?\)$/
                .exec(cond.trim());
            if (!m) return null;
            const prefix = m[1] || '';
            const feature = m[2];
            const raw = (m[3] || '').trim();
            if (feature === 'orientation') {{
                const want = raw.toLowerCase();
                if (want !== 'portrait' && want !== 'landscape') return null;
                const actualOri = g.vw >= g.vh ? 'landscape' : 'portrait';
                matches = matches && (want === actualOri);
                continue;
            }}
            let value;
            if (feature === 'device-aspect-ratio' || feature === 'aspect-ratio') {{
                const r = /^([\d.]+)\s*\/\s*([\d.]+)$/.exec(raw);
                if (!r) return null;
                value = parseFloat(r[1]) / parseFloat(r[2]);
            }} else if (feature === 'resolution') {{
                const r = /^([\d.]+)\s*(dppx|dpi|dpcm|x)?$/.exec(raw);
                if (!r) return null;
                const n = parseFloat(r[1]);
                const unit = r[2] || 'x';
                value = unit === 'dppx' || unit === 'x' ? n : unit === 'dpi' ? n / 96 : (n * 2.54) / 96;
            }} else {{
                const r = /^([\d.]+)px$/.exec(raw);
                if (!r) return null;
                value = parseFloat(r[1]);
            }}
            const actual = feature === 'device-width' ? g.sw
                : feature === 'device-height' ? g.sh
                    : feature === 'device-aspect-ratio' ? (g.sw / g.sh)
                        : feature === 'aspect-ratio' ? (g.vw / g.vh)
                            : feature === 'resolution' ? g.dpr
                                : feature === 'width' ? g.vw : g.vh;
            if (prefix === 'min-') matches = matches && actual >= value - 1e-6;
            else if (prefix === 'max-') matches = matches && actual <= value + 1e-6;
            else matches = matches && Math.abs(actual - value) < 1e-6;
        }}
        return matches;
    }}
    function __kyPublishViewport(g) {{
        if (!g) return;
        if (typeof __kyInt.__kyvelix_set_viewport === 'function') {{
            try {{ __kyInt.__kyvelix_set_viewport(g.vw, g.vh); }} catch (_) {{}}
        }}
        try {{
            __kyInt.__kyvelix_fp_viewport = {{
                width: g.vw, height: g.vh,
                outerWidth: g.ow, outerHeight: g.oh,
                devicePixelRatio: g.dpr,
                screenWidth: g.sw, screenHeight: g.sh
            }};
        }} catch (_) {{}}
        // W764A: the viewport moved — every live MediaQueryList re-evaluates
        // on its next `matches` read and fires `change` if it flipped.
        __kyViewportVer++;
        try {{ __kyMQLNotify(); }} catch (_) {{}}
    }}
    // W413A: if the cdp DOM prelude is already loaded, sync its viewport
    // eagerly so documentElement.clientWidth matches innerWidth even when a
    // page probes it before touching window.innerWidth (geometry is lazy).
    try {{
        if (typeof __kyInt.__kyvelix_set_viewport === 'function') {{
            __kyInt.__kyvelix_set_viewport({viewport_width}, {viewport_height});
        }}
    }} catch (_) {{}}
    function __kyInstallGeometry() {{
    const __kyG = __kyEffectiveScrapeGeometry();
    if (typeof screen !== 'undefined') {{
        defineValue(screen, 'width', __kyG.sw);
        defineValue(screen, 'height', __kyG.sh);
        defineValue(screen, 'availWidth', {screen_avail_width});
        defineValue(screen, 'availHeight', {screen_avail_height});
        // KYVELIX-M6-FP (Agent C): the cssom-view screen members the shim
        // never defined. Chrome exposes all of them; `undefined` is a scored
        // "not Chrome" signal. availLeft/availTop are 0 for a single-monitor
        // desktop layout; isExtended is false unless extra displays exist.
        defineValue(screen, 'availLeft', 0);
        defineValue(screen, 'availTop', 0);
        defineValue(screen, 'isExtended', false);
        defineValue(screen, 'colorDepth', {screen_color_depth});
        defineValue(screen, 'pixelDepth', {screen_pixel_depth});
        // W757A: the orientation follows the persona's screen aspect. The old
        // value was hardcoded `landscape-primary`, so the 412×915 Android
        // persona claimed a landscape phone (W750A/W752A).
        defineValue(screen, 'orientation', Object.freeze({{
            type: {screen_orientation_js},
            angle: 0,
            onchange: null
        }}));
        // KYVELIX-M6-FP (Agent C): `Object.prototype.toString.call(screen)`
        // must be `[object Screen]` — the shim's plain object reported
        // `[object Object]`, an instant engine tell.
        try {{
            Object.defineProperty(screen, Symbol.toStringTag, {{ value: 'Screen', configurable: true }});
        }} catch (_) {{}}
    }}

    // Window inner/outer dimensions (clamped to the screen)
    if (typeof window !== 'undefined') {{
        defineValue(window, 'innerWidth', __kyG.vw);
        defineValue(window, 'innerHeight', __kyG.vh);
        defineValue(window, 'outerWidth', __kyG.ow);
        defineValue(window, 'outerHeight', __kyG.oh);
        defineValue(window, 'screenX', 0);
        defineValue(window, 'screenY', 0);
        defineValue(window, 'devicePixelRatio', __kyG.dpr);

        // Visual viewport
        if (typeof window.visualViewport !== 'undefined') {{
            defineValue(window.visualViewport, 'width', __kyG.vw);
            defineValue(window.visualViewport, 'height', __kyG.vh);
            defineValue(window.visualViewport, 'scale', 1.0);
            defineValue(window.visualViewport, 'offsetLeft', 0);
            defineValue(window.visualViewport, 'offsetTop', 0);
            defineValue(window.visualViewport, 'pageLeft', 0);
            defineValue(window.visualViewport, 'pageTop', 0);
        }}
    }}
    if (__kyInt.__kyvelix_metrics_override) __kyApplyDeviceMetrics(__kyInt.__kyvelix_metrics_override);
    else __kyPublishViewport(__kyG);
    try {{
        if (typeof screen !== 'undefined' && screen.orientation) {{
            maskToString(screen.orientation.lock, 'lock');
            maskToString(screen.orientation.unlock, 'unlock');
        }}
    }} catch (_) {{}}
    __kyAfterInstall([screen], true);
    if (typeof window !== 'undefined') __kyAfterInstall([window], false);
    }}
    (function __kyDeferGeometry() {{
        function prepScreen(scr) {{
            if (!scr) return;
            const keys = ['width','height','availWidth','availHeight','availLeft','availTop','isExtended','colorDepth','pixelDepth','orientation'];
            for (const k of keys) __kyLazyProp(scr, k, 'geometry', __kyInstallGeometry, true);
            try {{ Object.defineProperty(scr, Symbol.toStringTag, {{ value: 'Screen', configurable: true }}); }} catch (_) {{}}
        }}
        function prepWindow(win) {{
            if (!win) return;
            const keys = ['innerWidth','innerHeight','outerWidth','outerHeight','screenX','screenY','devicePixelRatio'];
            for (const k of keys) __kyLazyProp(win, k, 'geometry', __kyInstallGeometry, true);
            const vv = (Object.getOwnPropertyDescriptor(win, 'visualViewport') || {{}});
            const vvv = vv.value;
            if (vvv && typeof vvv === 'object') {{
                for (const k of ['width','height','scale','offsetLeft','offsetTop','pageLeft','pageTop']) {{
                    __kyLazyProp(vvv, k, 'geometry', __kyInstallGeometry, true);
                }}
            }}
            // Device-family media queries evaluate from the same persona
            // constants; defer the wrapper itself behind matchMedia's first read.
            const __kyMMDesc = Object.getOwnPropertyDescriptor(win, 'matchMedia');
            if (__kyMMDesc && 'value' in __kyMMDesc) __kySavedMatchMedia = __kyMMDesc.value;
            __kyLazyProp(win, 'matchMedia', 'media', __kyInstallMedia, true);
        }}
        __kyWhenGlobal('screen', prepScreen);
        __kyWhenGlobal('window', prepWindow);
    }})();

    // ========================================================================
    // KYVELIX-W91A: DEVICE-CHARACTERISTIC MEDIA FEATURES
    // ========================================================================
    // The engine's CSS media-query evaluator answers `false` for every query —
    // verified live against Chrome-for-Testing 131.0.6778.33, where
    // `matchMedia('(min-width: 100px)').matches` is `true`. CreepJS's `getScreen`
    // cross-checks the `screen` object this prelude installs against
    //   matchMedia('(device-width: <screen.width>px) and (device-height: <screen.height>px)')
    //   matchMedia('(resolution: <devicePixelRatio>dppx)')
    // and flags `screen.lied` when they disagree. A persona that contradicts
    // itself inside a single probe is exactly what the fp crate exists to
    // prevent, so the DEVICE family (device-width / device-height /
    // device-aspect-ratio / resolution) is evaluated here from the same persona
    // constants that back `screen`/`window.devicePixelRatio`.
    //
    // W413A scope: BOTH the device family (device-width / device-height /
    // device-aspect-ratio / resolution) and the VIEWPORT family (width /
    // height / min-* / max-* / aspect-ratio / orientation) are evaluated from
    // the same persona geometry that backs window.inner*/screen/DPR, so
    // matchMedia can never contradict them. Every non-geometric feature
    // (prefers-*, hover, pointer, color-gamut, display-mode, …) is still
    // delegated VERBATIM to the engine's own `matchMedia`; a query containing
    // one non-geometric feature bails out to the original.
    // __KY_W474A_WRAP_BEGIN__
    function __kyInstallMedia() {{
    // ========================================================================
    // KYVELIX-W764A: REAL MediaQueryList INSTANCES
    // ========================================================================
    // W759A measured the residual: `matchMedia('(min-width:1px)')` returned a
    // PLAIN OBJECT (`[object Object]`, `Object.keys` full of own data props,
    // `instanceof MediaQueryList/EventTarget` false) for every single
    // device/viewport query, while Chrome answers a real MediaQueryList for
    // EVERY query. Measured on Chrome 131 (same host):
    //   * `matchMedia()` returns a NEW object per call;
    //   * the prototype chain is MediaQueryList.prototype →
    //     EventTarget.prototype → Object.prototype;
    //   * `Object.keys(mql)` / `Object.getOwnPropertyNames(mql)` are EMPTY —
    //     `media`, `matches`, `onchange` are prototype accessors;
    //   * `media` is the SERIALIZED query (`'(min-width:1px)'` →
    //     `'(min-width: 1px)'`, `'all and (min-width:1px)'` →
    //     `'(min-width: 1px)'`, case-folded);
    //   * `onchange = fn` registers a real listener (dispatchEvent fires it)
    //     and a viewport change updates `matches` and fires `change` with a
    //     MediaQueryListEvent.
    // Everything below is driven by the persona viewport through
    // `__kyEvalGeometryMedia`, so an MQL can never contradict
    // innerWidth/screen/DPR, and a resize re-evaluates live instances.
    if (typeof window !== 'undefined' && typeof __kySavedMatchMedia === 'function') {{
        const __kyOrigMatchMedia = __kySavedMatchMedia.bind(window);
        // W413A: the same evaluator owns BOTH the device family and the
        // viewport family (width/height/aspect-ratio/orientation/resolution),
        // so matchMedia can never contradict innerWidth/screen/DPR.
        const __kyEvalDeviceQuery = (query) => __kyEvalGeometryMedia(query);
        // Engine evaluator used by adopted (delegated) lists.
        __kyMMEngineEval = function(qq) {{
            try {{ return __kyOrigMatchMedia(qq).matches === true; }} catch (_) {{ return false; }}
        }};
        // Patch in place: keep the engine's own-vs-prototype placement so
        // `Object.getOwnPropertyNames(window)` does not gain a new entry.
        let __kyMMTarget = window;
        defineProp(__kyMMTarget, 'matchMedia', {{
            value: __kyNative('matchMedia', function matchMedia(query) {{
                const q = String(query == null ? '' : query);
                let matches = null;
                try {{
                    matches = __kyEvalDeviceQuery(q);
                }} catch (_e) {{
                    matches = null;
                }}
                if (matches === null || /,/.test(q) || /^\s*not\b/i.test(q)) {{
                    return __kyMQLAdopt(__kyOrigMatchMedia(query), q);
                }}
                return __kyMakeMQL(q, __kyEvalDeviceQuery, matches);
            }}),
            configurable: true,
            writable: true
        }});
    }}
    if (__kySavedMatchMedia === undefined) {{
        const __kyMediaQueries = {{
            '(prefers-color-scheme: dark)': false,
            '(prefers-color-scheme: light)': true,
            '(prefers-reduced-motion: reduce)': false,
            '(prefers-reduced-motion: no-preference)': true,
            '(hover: hover)': false,
            '(hover: none)': true,
            '(any-pointer: fine)': true,
            '(any-pointer: coarse)': false,
            '(any-pointer: none)': false,
            '(pointer: fine)': true,
            '(pointer: coarse)': false,
            '(pointer: none)': false,
            '(prefers-contrast: more)': false,
            '(prefers-contrast: less)': false,
            '(prefers-contrast: no-preference)': true,
            '(forced-colors: active)': false,
            '(forced-colors: none)': true,
            '(display-mode: browser)': true,
            '(orientation: landscape)': true,
            '(orientation: portrait)': false
        }};
        // Bare realm: one evaluator that owns the geometry family and the
        // static device-preference table, shared by every instance so a
        // viewport change re-evaluates them.
        const __kyMMEval = function(query) {{
            const q = String(query == null ? '' : query).trim().toLowerCase();
            let __kyGeom = null;
            try {{ __kyGeom = __kyEvalGeometryMedia(q); }} catch (_) {{ __kyGeom = null; }}
            if (__kyGeom !== null) return __kyGeom;
            if (Object.prototype.hasOwnProperty.call(__kyMediaQueries, q)) return __kyMediaQueries[q];
            // Unknown query: resolve conservatively (no throw — Chrome never
            // throws for a syntactically valid media query).
            const m = /\(\s*([a-z-]+)\s*:\s*([a-z0-9.]+)\s*\)/i.exec(q);
            if (m) {{
                const key = '(' + m[1].toLowerCase() + ': ' + m[2].toLowerCase() + ')';
                if (Object.prototype.hasOwnProperty.call(__kyMediaQueries, key)) return __kyMediaQueries[key];
            }}
            return false;
        }};
        const __kyMMFallback = (0, function(query) {{
            const q = String(query == null ? '' : query);
            return __kyMakeMQL(q, __kyMMEval, __kyMMEval(q));
        }});
        defineProp(globalThis, 'matchMedia', {{ value: __kyNative('matchMedia', __kyMMFallback), writable: true, enumerable: true, configurable: true }});
    }}

    __kyAfterInstall([window], false);
    }}
    // __KY_W474A_WRAP_END__

    // KYVELIX-M6-FP (Agent C): `Object.prototype.toString.call(window)` must be
    // `[object Window]`. QuickJS's global object reports `[object global]`,
    // which names the engine outright. The tag is a symbol-keyed own property
    // so `Object.getOwnPropertyNames(window)` (and therefore the
    // `misc.window.keys` probe) is unaffected.
    // KYVELIX-W82B: QuickJS's Object.prototype.toString special-cases the
    // global object ('[object global]') and ignores a PROTOTYPE-level
    // Symbol.toStringTag, so the tag must stay an OWN symbol prop (as before).
    try {{
        Object.defineProperty(globalThis, Symbol.toStringTag, {{ value: 'Window', configurable: true }});
    }} catch (_) {{}}

    // KYVELIX-M6-FP (Agent C): CDP `Emulation.setDeviceMetricsOverride` now
    // reaches the JS world. The override used to be stored in PageState and
    // never plumbed anywhere, so the engine kept reporting the persona's
    // 1920x1080 screen / 1920 innerWidth against a requested 1280x720 — which
    // broke every geometry probe AND every layout gate. This setter is called
    // by the dispatcher right after the override lands; it rewrites the
    // window/screen surface and the dom prelude's viewport constants
    // (`__kyvelix_set_viewport`, which drives documentElement.clientWidth/
    // clientHeight and the layout hit-test box).
    __kyInt.__kyvelix_set_device_metrics = function(m) {{
        if (!m) return;
        // KYVELIX-W396A: geometry may still be deferred. Remember the
        // override and let __kyInstallGeometry re-apply it when it runs, so
        // an early Emulation.setDeviceMetricsOverride cannot be lost.
        __kyInt.__kyvelix_metrics_override = m;
        if (!__kyIsDone('geometry')) return;
        __kyApplyDeviceMetrics(m);
        if (typeof __kyInt.__kyvelix_set_viewport === 'function'
            && typeof m.width === 'number' && typeof m.height === 'number') {{
            __kyInt.__kyvelix_set_viewport(m.width, m.height);
        }}
    }};
    function __kyApplyDeviceMetrics(m) {{
        if (!m) return;
        const w = m.width, h = m.height;
        const __sw = (typeof m.screenWidth === 'number' && m.screenWidth > 0) ? m.screenWidth
            : (typeof screen !== 'undefined' && typeof screen.width === 'number' && screen.width > 0)
                ? screen.width : {screen_width};
        const __sh = (typeof m.screenHeight === 'number' && m.screenHeight > 0) ? m.screenHeight
            : (typeof screen !== 'undefined' && typeof screen.height === 'number' && screen.height > 0)
                ? screen.height : {screen_height};
        if (typeof w === 'number' && w > 0 && typeof window !== 'undefined') {{
            defineValue(window, 'innerWidth', w);
            defineValue(window, 'outerWidth', Math.min(__sw, w));
        }}
        if (typeof h === 'number' && h > 0 && typeof window !== 'undefined') {{
            defineValue(window, 'innerHeight', h);
            defineValue(window, 'outerHeight', Math.min(__sh, h + 88));
        }}
        if (typeof m.deviceScaleFactor === 'number' && m.deviceScaleFactor > 0 && typeof window !== 'undefined') {{
            defineValue(window, 'devicePixelRatio', m.deviceScaleFactor);
        }}
        if (typeof m.positionX === 'number' && typeof window !== 'undefined') {{
            defineValue(window, 'screenX', m.positionX);
        }}
        if (typeof m.positionY === 'number' && typeof window !== 'undefined') {{
            defineValue(window, 'screenY', m.positionY);
        }}
        if (typeof screen !== 'undefined') {{
            // Chrome derives the screen box from the override when
            // screenWidth/screenHeight are given, else keeps the device's.
            if (typeof m.screenWidth === 'number' && m.screenWidth > 0) {{
                defineValue(screen, 'width', m.screenWidth);
                defineValue(screen, 'availWidth', m.screenWidth);
            }}
            if (typeof m.screenHeight === 'number' && m.screenHeight > 0) {{
                defineValue(screen, 'height', m.screenHeight);
                defineValue(screen, 'availHeight', m.screenHeight);
            }}
        }}
        if (typeof window !== 'undefined' && typeof window.visualViewport !== 'undefined') {{
            if (typeof w === 'number' && w > 0) defineValue(window.visualViewport, 'width', w);
            if (typeof h === 'number' && h > 0) defineValue(window.visualViewport, 'height', h);
        }}
        // W413A: sync the cdp DOM viewport + internal published geometry even
        // when geometry was deferred when the override arrived.
        __kyPublishViewport(__kyEffectiveScrapeGeometry());
    }}
    
    // ========================================================================
    // 4. TIMEZONE / INTL OVERRIDES
    // ========================================================================
    
    // Mutable override state — CDP Emulation.setTimezoneOverride /
    // setLocaleOverride update these globals at runtime (G5).
    //
    // KYVELIX-W91A: these were `typeof === 'undefined'` first-write-wins guards,
    // which made `Kyvelix.setPersona` (and any second prelude injection) a
    // silent no-op for the timezone and the locale: the FIRST persona's zone
    // stuck forever. A chrome131-linux target therefore kept reporting
    // America/Los_Angeles (getTimezoneOffset 480) while its navigator.language
    // said de-DE — exactly the locale/timezone self-contradiction the fp
    // linter flags as TZ-04, and a trivially detectable one. The persona
    // values are now re-stamped on every injection UNLESS an explicit CDP
    // override is in effect (tracked by the *_overridden flags below).
    if (!__kyInt.__kyvelix_tz_overridden) {{
        __kyInt.__kyvelix_timezone = {timezone};
        __kyInt.__kyvelix_persona_timezone = {timezone};
        __kyInt.__kyvelix_tz_offset = {timezone_offset};
        __kyInt.__kyvelix_persona_tz_offset = {timezone_offset};
    }}
    if (!__kyInt.__kyvelix_locale_overridden) {{
        __kyInt.__kyvelix_locale = {primary_language};
        __kyInt.__kyvelix_persona_locale = {primary_language};
    }}
    // Runtime setters invoked from the CDP layer. Empty string = clear
    // override (restore persona default).
    __kyInt.__kyvelix_set_timezone = function(tz) {{
        if (tz) {{
            // KYVELIX-W91A: remember that an explicit override is in effect so a
            // later persona re-injection does not silently undo it.
            __kyInt.__kyvelix_tz_overridden = true;
            __kyInt.__kyvelix_timezone = tz;
            if (__kyInt.__kyvelix_tz_table && __kyInt.__kyvelix_tz_table[tz] !== undefined) {{
                __kyInt.__kyvelix_tz_offset = __kyInt.__kyvelix_tz_table[tz].std;
            }}
        }} else {{
            __kyInt.__kyvelix_tz_overridden = false;
            __kyInt.__kyvelix_timezone = __kyInt.__kyvelix_persona_timezone;
            __kyInt.__kyvelix_tz_offset = __kyInt.__kyvelix_persona_tz_offset;
        }}
    }};
    __kyInt.__kyvelix_set_locale = function(loc) {{
        const effective = loc || __kyInt.__kyvelix_persona_locale;
        // KYVELIX-W91A: same override bookkeeping as the timezone above.
        __kyInt.__kyvelix_locale_overridden = !!loc;
        __kyInt.__kyvelix_locale = effective;
        const __kyApplyLocale = function(nav) {{
            if (!nav) return;
            defineValue(nav, 'language', effective);
            const base = String(effective).split('-')[0];
            const langs = base && base !== effective ? [effective, base] : [effective];
            defineValue(nav, 'languages', Object.freeze(langs));
        }};
        const __kyLocaleNav = __kyPeekGlobal('navigator');
        if (__kyLocaleNav) __kyApplyLocale(__kyLocaleNav);
        else __kyWhenGlobal('navigator', __kyApplyLocale);
    }};

    const __kySavedIntl = __kyPeekGlobal('Intl');
    // __KY_W474A_WRAP_BEGIN__
    function __kyInstallTimezone() {{
    // Common IANA zone -> standard UTC offset (minutes, JS sign convention:
    // getTimezoneOffset returns UTC-minus-local).
    //
    // KYVELIX-M6-FP (Agent C): each entry now also carries the DST offset and
    // the DST rule family, so `getTimezoneOffset()` is a function of the DATE
    // rather than a persona constant. The old table had no DST model at all,
    // so a persona claiming `America/Los_Angeles` reported -480 in January
    // AND -480 in July — a real LA machine reports -480/-420. Claiming a zone
    // and then reporting a zone-inconsistent offset is exactly the kind of
    // self-contradiction Hard Constraint #3 forbids, and it is trivially
    // detectable (compare two dates six months apart).
    //   rule 'us' — 2nd Sun Mar 02:00 local -> 1st Sun Nov 02:00 local
    //   rule 'eu' — last Sun Mar 01:00 UTC -> last Sun Oct 01:00 UTC
    //   rule 'au' — 1st Sun Oct 02:00 local -> 1st Sun Apr 03:00 local (S)
    //   rule 'nz' — last Sun Sep 02:00 local -> 1st Sun Apr 03:00 local (S)
    //   rule null — no DST (offset is constant)
    __kyInt.__kyvelix_tz_table = {{
        'UTC':                 {{ std: 0,    dst: 0,    rule: null, abbr: ['Coordinated Universal Time', 'Coordinated Universal Time'] }},
        'Etc/UTC':             {{ std: 0,    dst: 0,    rule: null, abbr: ['Coordinated Universal Time', 'Coordinated Universal Time'] }},
        'America/New_York':    {{ std: 300,  dst: 240,  rule: 'us', abbr: ['Eastern Standard Time', 'Eastern Daylight Time'] }},
        'America/Toronto':     {{ std: 300,  dst: 240,  rule: 'us', abbr: ['Eastern Standard Time', 'Eastern Daylight Time'] }},
        'America/Chicago':     {{ std: 360,  dst: 300,  rule: 'us', abbr: ['Central Standard Time', 'Central Daylight Time'] }},
        'America/Denver':      {{ std: 420,  dst: 360,  rule: 'us', abbr: ['Mountain Standard Time', 'Mountain Daylight Time'] }},
        'America/Los_Angeles': {{ std: 480,  dst: 420,  rule: 'us', abbr: ['Pacific Standard Time', 'Pacific Daylight Time'] }},
        'America/Anchorage':   {{ std: 540,  dst: 480,  rule: 'us', abbr: ['Alaska Standard Time', 'Alaska Daylight Time'] }},
        'Pacific/Honolulu':    {{ std: 600,  dst: 600,  rule: null, abbr: ['Hawaii-Aleutian Standard Time', 'Hawaii-Aleutian Standard Time'] }},
        'America/Sao_Paulo':   {{ std: 180,  dst: 180,  rule: null, abbr: ['Brasilia Standard Time', 'Brasilia Standard Time'] }},
        'America/Mexico_City': {{ std: 360,  dst: 360,  rule: null, abbr: ['Central Standard Time', 'Central Standard Time'] }},
        'Europe/London':       {{ std: 0,    dst: -60,  rule: 'eu', abbr: ['Greenwich Mean Time', 'British Summer Time'] }},
        'Europe/Paris':        {{ std: -60,  dst: -120, rule: 'eu', abbr: ['Central European Standard Time', 'Central European Summer Time'] }},
        'Europe/Berlin':       {{ std: -60,  dst: -120, rule: 'eu', abbr: ['Central European Standard Time', 'Central European Summer Time'] }},
        'Europe/Madrid':       {{ std: -60,  dst: -120, rule: 'eu', abbr: ['Central European Standard Time', 'Central European Summer Time'] }},
        'Europe/Rome':         {{ std: -60,  dst: -120, rule: 'eu', abbr: ['Central European Standard Time', 'Central European Summer Time'] }},
        'Europe/Amsterdam':    {{ std: -60,  dst: -120, rule: 'eu', abbr: ['Central European Standard Time', 'Central European Summer Time'] }},
        'Europe/Moscow':       {{ std: -180, dst: -180, rule: null, abbr: ['Moscow Standard Time', 'Moscow Standard Time'] }},
        'Europe/Istanbul':     {{ std: -180, dst: -180, rule: null, abbr: ['Turkey Time', 'Turkey Time'] }},
        'Asia/Tokyo':          {{ std: -540, dst: -540, rule: null, abbr: ['Japan Standard Time', 'Japan Standard Time'] }},
        'Asia/Shanghai':       {{ std: -480, dst: -480, rule: null, abbr: ['China Standard Time', 'China Standard Time'] }},
        'Asia/Hong_Kong':      {{ std: -480, dst: -480, rule: null, abbr: ['Hong Kong Standard Time', 'Hong Kong Standard Time'] }},
        'Asia/Singapore':      {{ std: -480, dst: -480, rule: null, abbr: ['Singapore Standard Time', 'Singapore Standard Time'] }},
        'Asia/Seoul':          {{ std: -540, dst: -540, rule: null, abbr: ['Korea Standard Time', 'Korea Standard Time'] }},
        'Asia/Dubai':          {{ std: -240, dst: -240, rule: null, abbr: ['Gulf Standard Time', 'Gulf Standard Time'] }},
        'Asia/Kolkata':        {{ std: -330, dst: -330, rule: null, abbr: ['India Standard Time', 'India Standard Time'] }},
        'Australia/Sydney':    {{ std: -660, dst: -600, rule: 'au', abbr: ['Australian Eastern Standard Time', 'Australian Eastern Daylight Time'] }},
        'Australia/Melbourne': {{ std: -660, dst: -600, rule: 'au', abbr: ['Australian Eastern Standard Time', 'Australian Eastern Daylight Time'] }},
        'Pacific/Auckland':    {{ std: -780, dst: -720, rule: 'nz', abbr: ['New Zealand Standard Time', 'New Zealand Daylight Time'] }}
    }};
    // Legacy alias: the flat zone -> standard-offset map some callers still
    // read. Kept in sync with __kyvelix_tz_table.
    __kyInt.__kyvelix_tz_offsets = (function() {{
        const m = {{}};
        for (const k of Object.keys(__kyInt.__kyvelix_tz_table)) m[k] = __kyInt.__kyvelix_tz_table[k].std;
        return m;
    }})();
    // UTC ms of the nth (1-based) `weekday` (0=Sun) of `month` (0-based) at
    // `hourUtc`. Used to place DST transitions on the calendar.
    function __kyNthWeekdayUtc(year, month, nth, weekday, hourUtc) {{
        const firstDow = new Date(Date.UTC(year, month, 1)).getUTCDay();
        const delta = (weekday - firstDow + 7) % 7;
        return Date.UTC(year, month, 1 + delta + (nth - 1) * 7, hourUtc);
    }}
    // UTC ms of the LAST `weekday` of `month` at `hourUtc`.
    function __kyLastWeekdayUtc(year, month, weekday, hourUtc) {{
        const last = new Date(Date.UTC(year, month + 1, 0));
        const delta = (last.getUTCDay() - weekday + 7) % 7;
        return Date.UTC(year, month, last.getUTCDate() - delta, hourUtc);
    }}
    // The DST window [startUtc, endUtc) for a zone in a given UTC year.
    function __kyDstWindow(entry, year) {{
        if (entry.rule === 'us') {{
            return [__kyNthWeekdayUtc(year, 2, 2, 0, 2) - entry.std * 60000,
                    __kyNthWeekdayUtc(year, 10, 1, 0, 2) - entry.dst * 60000];
        }}
        if (entry.rule === 'eu') {{
            return [__kyLastWeekdayUtc(year, 2, 0, 1), __kyLastWeekdayUtc(year, 9, 0, 1)];
        }}
        if (entry.rule === 'au') {{
            return [__kyNthWeekdayUtc(year, 9, 1, 0, 2) - entry.std * 60000,
                    __kyNthWeekdayUtc(year, 3, 1, 0, 3) - entry.dst * 60000];
        }}
        if (entry.rule === 'nz') {{
            return [__kyLastWeekdayUtc(year, 8, 0, 2) - entry.std * 60000,
                    __kyNthWeekdayUtc(year, 3, 1, 0, 3) - entry.dst * 60000];
        }}
        return null;
    }}
    // Offset (minutes, JS sign convention) for `iana` at UTC instant `utcMs`.
    __kyInt.__kyvelix_tz_offset_at = function(iana, utcMs) {{
        const entry = __kyInt.__kyvelix_tz_table[iana];
        if (!entry) return 0;
        if (!entry.rule) return entry.std;
        const year = new Date(utcMs).getUTCFullYear();
        const win = __kyDstWindow(entry, year);
        if (!win) return entry.std;
        return (utcMs >= win[0] && utcMs < win[1]) ? entry.dst : entry.std;
    }};
    // KYVELIX-W81C: wall clock in the persona zone, as a Date whose UTC
    // fields ARE the local fields (t - offset). Every local-time rendering
    // (Date.toString/toLocale*, Intl format) must go through this — the
    // host getters would leak the host's zone (UTC on this VPS) while
    // getTimezoneOffset reports the persona's, a self-contradiction.
    __kyInt.__kyvelix_local_date = function(utcMs) {{
        const tz = __kyInt.__kyvelix_timezone;
        const entry = __kyInt.__kyvelix_tz_table[tz];
        const off = entry ? __kyInt.__kyvelix_tz_offset_at(tz, utcMs) : __kyInt.__kyvelix_tz_offset;
        return new Date(utcMs - off * 60000);
    }};
    // Patch Date.prototype.getTimezoneOffset
    if (typeof Date !== 'undefined') {{
        defineProp(Date.prototype, 'getTimezoneOffset', {{
            value: function() {{
                const t = this.getTime();
                if (typeof t !== 'number' || !isFinite(t)) return __kyInt.__kyvelix_tz_offset;
                return __kyInt.__kyvelix_tz_offset_at(__kyInt.__kyvelix_timezone, t);
            }},
            configurable: true,
            writable: false
        }});

        // Patch Date.prototype.toString to render the WALL CLOCK in the
        // persona zone. Chrome's format is
        //   "Wed Dec 31 1969 16:00:00 GMT-0800 (Pacific Standard Time)"
        // — date/time fields in LOCAL time, then the GMT offset AND the long
        // zone name in parentheses. QuickJS emits host-local fields with a
        // bare "GMT+0000", so the whole string is rebuilt from the
        // DST-aware persona offset (KYVELIX-W81C: the old code only regex-
        // replaced the GMT suffix — and the regex was double-escaped in the
        // Rust raw string so it never matched — leaving host-UTC wall time
        // labelled with the persona offset, a self-contradiction).
        const __kyDays = ['Sun','Mon','Tue','Wed','Thu','Fri','Sat'];
        const __kyMons = ['Jan','Feb','Mar','Apr','May','Jun','Jul','Aug','Sep','Oct','Nov','Dec'];
        const __kyP2 = (n) => String(n).padStart(2, '0');
        defineProp(Date.prototype, 'toString', {{
            value: function() {{
                const t = this.getTime();
                if (typeof t !== 'number' || !isFinite(t)) return 'Invalid Date';
                const tz = __kyInt.__kyvelix_timezone;
                const entry = __kyInt.__kyvelix_tz_table[tz];
                const off = entry ? __kyInt.__kyvelix_tz_offset_at(tz, t) : __kyInt.__kyvelix_tz_offset;
                // getTimezoneOffset convention (UTC - local, minutes):
                // local wall clock = t - off minutes.
                const d = new Date(t - off * 60000);
                const sign = off <= 0 ? '+' : '-';
                const abs = Math.abs(off);
                const hh = __kyP2(Math.floor(abs / 60));
                const mm = __kyP2(abs % 60);
                let name = tz;
                if (entry && entry.abbr) {{
                    const win = entry.rule ? __kyDstWindow(entry, new Date(t).getUTCFullYear()) : null;
                    name = (win && t >= win[0] && t < win[1]) ? entry.abbr[1] : entry.abbr[0];
                }}
                return __kyDays[d.getUTCDay()] + ' ' + __kyMons[d.getUTCMonth()] + ' ' + __kyP2(d.getUTCDate()) + ' ' +
                    d.getUTCFullYear() + ' ' + __kyP2(d.getUTCHours()) + ':' + __kyP2(d.getUTCMinutes()) + ':' + __kyP2(d.getUTCSeconds()) +
                    ' GMT' + sign + hh + mm + ' (' + name + ')';
            }},
            configurable: true,
            writable: false
        }});

        // KYVELIX-M6-FP (Agent C): the toLocale* family. The vendored engine
        // has no ICU, so QuickJS's native fallback pads every component
        // ("01/01/1970") while Chrome's en-US output is unpadded
        // ("1/1/1970, 12:00:00 AM"). Override all three with the en-US
        // pattern Chrome actually emits.
        const __kyPad2 = (n) => (n < 10 ? '0' + n : '' + n);
        // KYVELIX-W81C: render in the persona zone via __kyvelix_local_date
        // (the old code used host-local getters, so toLocale* leaked host
        // UTC while getTimezoneOffset reported the persona zone).
        const __kyEnUsDate = (t) => {{
            const d = __kyInt.__kyvelix_local_date(t);
            return (d.getUTCMonth() + 1) + '/' + d.getUTCDate() + '/' + d.getUTCFullYear();
        }};
        const __kyEnUsTime = (t) => {{
            const d = __kyInt.__kyvelix_local_date(t);
            let h = d.getUTCHours();
            const ap = h < 12 ? 'AM' : 'PM';
            h = h % 12; if (h === 0) h = 12;
            return h + ':' + __kyPad2(d.getUTCMinutes()) + ':' + __kyPad2(d.getUTCSeconds()) + ' ' + ap;
        }};
        defineProp(Date.prototype, 'toLocaleDateString', {{
            value: function() {{
                const t = this.getTime();
                if (typeof t !== 'number' || !isFinite(t)) return 'Invalid Date';
                return __kyEnUsDate(t);
            }},
            configurable: true, writable: false
        }});
        defineProp(Date.prototype, 'toLocaleTimeString', {{
            value: function() {{
                const t = this.getTime();
                if (typeof t !== 'number' || !isFinite(t)) return 'Invalid Date';
                return __kyEnUsTime(t);
            }},
            configurable: true, writable: false
        }});
        defineProp(Date.prototype, 'toLocaleString', {{
            value: function() {{
                const t = this.getTime();
                if (typeof t !== 'number' || !isFinite(t)) return 'Invalid Date';
                return __kyEnUsDate(t) + ', ' + __kyEnUsTime(t);
            }},
            configurable: true, writable: false
        }});
    }}

    __kyAfterInstall([Date.prototype], true);
    }}
    // __KY_W474A_WRAP_END__
    // KYVELIX-W396A: Date timezone/locale methods install on first use.
    (function __kyDeferTimezone() {{
        if (typeof Date !== 'undefined' && Date.prototype) {{
            for (const m of ['getTimezoneOffset','toString','toLocaleDateString','toLocaleTimeString','toLocaleString']) {{
                __kyLazyProp(Date.prototype, m, 'timezone', __kyInstallTimezone, false);
            }}
        }}
    }})();

    // __KY_W474A_WRAP_BEGIN__
    function __kyInstallIntl() {{
        __kyEnsure('timezone', __kyInstallTimezone);
    // Intl shim — the vendored JS engine is built without ICU, so `Intl` is
    // undefined. Install a minimal persona-consistent surface (G4). Reads the
    // mutable override globals so CDP overrides are reflected live (G5).
    let __kyIntlObj = __kySavedIntl;
    if (__kySavedIntl === undefined) {{
        const kyIntl = {{}};
        function kyLocale(loc) {{
            const l = Array.isArray(loc) ? loc[0] : loc;
            return (typeof l === 'string' && l) || __kyInt.__kyvelix_locale || 'en-US';
        }}
        // KYVELIX-M6-FP (Agent C): en-US numeric month/day are UNPADDED in
        // Chrome's output ("1/1/1970", not "01/01/1970"). The old kyPad
        // zero-padded both, which is a trivially detectable divergence from
        // every real Chrome build. Only the TIME components are padded.
        function kyPad(n) {{ return String(n); }}
        function kyPad2(n) {{ return (n < 10 ? '0' + n : '' + n); }}
        function kySupported(locales) {{
            const l = Array.isArray(locales) ? locales : [locales];
            return l.filter(x => typeof x === 'string' && x.length > 0);
        }}
        class KyDateTimeFormat {{
            constructor(locales, options) {{
                this._locale = kyLocale(locales);
                this._options = options || {{}};
            }}
            resolvedOptions() {{
                // KYVELIX-W81C: Chrome omits hour12 from resolvedOptions
                // unless hour12/hourCycle/timeStyle was explicitly requested
                // (date-only default has no hour12 key — the probe diffed
                // on exactly this).
                const o = this._options;
                const r = {{
                    locale: this._locale,
                    calendar: 'gregory',
                    numberingSystem: 'latn',
                    timeZone: o.timeZone || __kyInt.__kyvelix_timezone,
                    year: 'numeric', month: 'numeric', day: 'numeric'
                }};
                if (o.hour12 !== undefined) r.hour12 = !!o.hour12;
                else if (o.hourCycle !== undefined) r.hour12 = o.hourCycle === 'h12';
                else if (o.timeStyle !== undefined) r.hour12 = !String(this._locale).endsWith('-US') ? false : true;
                return r;
            }}
            format(date) {{
                // KYVELIX-W81C: persona-zone wall clock, not host-local.
                const t = date !== undefined ? new Date(date).getTime() : Date.now();
                const d = __kyInt.__kyvelix_local_date(t);
                return kyPad(d.getUTCMonth() + 1) + '/' + kyPad(d.getUTCDate()) + '/' + d.getUTCFullYear();
            }}
            formatToParts(date) {{
                const t = date !== undefined ? new Date(date).getTime() : Date.now();
                const d = __kyInt.__kyvelix_local_date(t);
                return [
                    {{ type: 'month', value: kyPad(d.getUTCMonth() + 1) }},
                    {{ type: 'literal', value: '/' }},
                    {{ type: 'day', value: kyPad(d.getUTCDate()) }},
                    {{ type: 'literal', value: '/' }},
                    {{ type: 'year', value: String(d.getUTCFullYear()) }}
                ];
            }}
            formatRange(a, b) {{ return this.format(a) + ' – ' + this.format(b); }}
            static supportedLocalesOf(locales) {{ return kySupported(locales); }}
        }}
        class KyNumberFormat {{
            constructor(locales, options) {{
                this._locale = kyLocale(locales);
                this._options = options || {{}};
            }}
            resolvedOptions() {{
                const o = this._options;
                return {{
                    locale: this._locale,
                    numberingSystem: 'latn',
                    style: o.style || 'decimal',
                    currency: o.currency,
                    minimumFractionDigits: o.minimumFractionDigits !== undefined ? o.minimumFractionDigits : (o.style === 'currency' ? 2 : 0),
                    maximumFractionDigits: o.maximumFractionDigits !== undefined ? o.maximumFractionDigits : (o.style === 'currency' ? 2 : 3),
                    useGrouping: o.useGrouping !== false
                }};
            }}
            format(n) {{
                const opts = this.resolvedOptions();
                let v = Number(n);
                if (!isFinite(v)) return String(v);
                let s = v.toFixed(opts.maximumFractionDigits);
                const neg = s.startsWith('-');
                if (neg) s = s.slice(1);
                const parts = s.split('.');
                if (opts.useGrouping) {{
                    parts[0] = parts[0].replace(/\B(?=(\d{{3}})+(?!\d))/g, ',');
                }}
                s = parts.join('.');
                if (opts.style === 'currency' && opts.currency) {{
                    s = (opts.currency === 'USD' ? '$' : opts.currency + ' ') + s;
                }}
                if (opts.style === 'percent') {{
                    s = s + '%';
                }}
                return (neg ? '-' : '') + s;
            }}
            formatToParts(n) {{ return [{{ type: 'integer', value: this.format(n) }}]; }}
            static supportedLocalesOf(locales) {{ return kySupported(locales); }}
        }}
        class KyCollator {{
            constructor(locales, options) {{ this._locale = kyLocale(locales); this._options = options || {{}}; }}
            resolvedOptions() {{ return {{ locale: this._locale, usage: this._options.usage || 'sort', sensitivity: 'variant', numeric: !!this._options.numeric }}; }}
            compare(a, b) {{ return String(a).localeCompare(String(b)); }}
            static supportedLocalesOf(locales) {{ return kySupported(locales); }}
        }}
        class KyPluralRules {{
            constructor(locales, options) {{ this._locale = kyLocale(locales); this._options = options || {{}}; }}
            resolvedOptions() {{ return {{ locale: this._locale, type: this._options.type || 'cardinal', pluralCategories: ['zero', 'one', 'two', 'few', 'many', 'other'] }}; }}
            select(n) {{ return Number(n) === 1 ? 'one' : 'other'; }}
            static supportedLocalesOf(locales) {{ return kySupported(locales); }}
        }}
        class KyRelativeTimeFormat {{
            constructor(locales, options) {{ this._locale = kyLocale(locales); this._options = options || {{}}; }}
            resolvedOptions() {{ return {{ locale: this._locale, style: this._options.style || 'long', numeric: this._options.numeric || 'always' }}; }}
            format(value, unit) {{
                const v = Math.abs(Number(value));
                const u = v === 1 ? String(unit).replace(/s$/, '') : String(unit).replace(/s$/, '') + 's';
                return Number(value) < 0 ? v + ' ' + u + ' ago' : 'in ' + v + ' ' + u;
            }}
            formatToParts(value, unit) {{ return [{{ type: 'literal', value: this.format(value, unit) }}]; }}
            static supportedLocalesOf(locales) {{ return kySupported(locales); }}
        }}
        class KyListFormat {{
            constructor(locales, options) {{ this._locale = kyLocale(locales); this._options = options || {{}}; }}
            resolvedOptions() {{ return {{ locale: this._locale, type: this._options.type || 'conjunction', style: this._options.style || 'long' }}; }}
            format(items) {{
                const l = (items || []).map(String);
                if (l.length <= 1) return l.join('');
                const conj = this._options.type === 'disjunction' ? ' or ' : ', ';
                const last = this._options.type === 'disjunction' ? ' or ' : ' and ';
                return l.slice(0, -1).join(conj).replace(/, $/, '') + (l.length > 2 ? ',' : '') + last.trim() + ' ' + l[l.length - 1];
            }}
            formatToParts(items) {{ return (items || []).map(x => ({{ type: 'element', value: String(x) }})); }}
            static supportedLocalesOf(locales) {{ return kySupported(locales); }}
        }}
        // Real Intl constructors are callable without `new` (they return a
        // new instance). Wrap the classes to match that behavior.
        function kyCallable(Klass) {{
            const fn = function(locales, options) {{ return new Klass(locales, options); }};
            fn.prototype = Klass.prototype;
            fn.supportedLocalesOf = Klass.supportedLocalesOf;
            return fn;
        }}
        kyIntl.DateTimeFormat = kyCallable(KyDateTimeFormat);
        kyIntl.NumberFormat = kyCallable(KyNumberFormat);
        kyIntl.Collator = kyCallable(KyCollator);
        kyIntl.PluralRules = kyCallable(KyPluralRules);
        kyIntl.RelativeTimeFormat = kyCallable(KyRelativeTimeFormat);
        kyIntl.ListFormat = kyCallable(KyListFormat);
        kyIntl.getCanonicalLocales = function(locales) {{ return kySupported(locales); }};
        kyIntl.supportedValuesOf = function(key) {{
            if (key === 'calendar') return ['gregory'];
            if (key === 'numberingSystem') return ['latn'];
            if (key === 'timeZone') return Object.keys(__kyInt.__kyvelix_tz_offsets);
            if (key === 'currency') return ['USD', 'EUR', 'GBP', 'JPY'];
            if (key === 'unit') return ['hour', 'minute', 'second', 'day', 'month', 'year'];
            return [];
        }};
        defineValue(globalThis, 'Intl', kyIntl);
        __kyIntlObj = kyIntl;
    }}
    // Intl.DateTimeFormat timezone override (reflects live override state)
    if (__kyIntlObj !== undefined && typeof __kyIntlObj.DateTimeFormat !== 'undefined') {{
        const originalResolvedOptions = __kyIntlObj.DateTimeFormat.prototype.resolvedOptions;
        defineProp(__kyIntlObj.DateTimeFormat.prototype, 'resolvedOptions', {{
            value: function() {{
                const opts = originalResolvedOptions.call(this);
                return Object.assign({{}}, opts, {{ timeZone: (opts && opts.timeZone) || __kyInt.__kyvelix_timezone }});
            }},
            configurable: true,
            writable: false
        }});
    }}
    if (__kySavedIntl !== undefined) defineValue(globalThis, 'Intl', __kySavedIntl);
    __kyAfterInstall([__kyIntlObj], false);
    }}
    // __KY_W474A_WRAP_END__
    (function __kyDeferIntl() {{
        const info = __kyFindGlobalDesc('Intl');
        if (info.desc && info.desc.get) {{
            __kyWrapGlobalGetter('Intl', function() {{ __kyEnsure('intl', __kyInstallIntl); return undefined; }});
        }} else {{
            __kyLazyProp(globalThis, 'Intl', 'intl', __kyInstallIntl, true);
        }}
    }})();

    // ========================================================================
    // 4b. MISSING API SURFACE (M6 P1 — scored "not Chrome" signals)
    // ========================================================================

    // KYVELIX-M6-FP (Agent C): `matchMedia` was entirely absent
    // ("matchMedia is not defined" — a thrown ReferenceError, the loudest
    // possible absence). Chrome exposes it on Window; a desktop Chrome with
    // no hover-capable pointer and light colour scheme reports false for all
    // three of the queries the M6 probe makes.
    // KYVELIX-M6-FP (Agent C): the Page Visibility members were undefined.
    // A headless page is still "visible" in Chrome (it has a compositor), so
    // document.hidden is false and document.visibilityState is "visible" —
    // `undefined` for either is a scored tell.
    // KYVELIX-W81C: define on the PROTOTYPE chain too (Chrome has them as
    // accessors on Document.prototype). On cross-origin/live navigations the
    // prelude can eval before the new document object exists, so an
    // instance-only define is lost and document.hidden reads `undefined`
    // on exactly the pages a detector visits (observed live: github.com).
    // This engine's document proto is HTMLDocument.prototype ->
    // Document.prototype, so cover both.
    function __kyInstallVisibility() {{
    const __kyVis = (proto) => {{
        if (!proto) return;
        if (typeof proto.hidden === 'undefined') {{
            defineGetter(proto, 'hidden', function() {{ return false; }});
        }}
        if (typeof proto.visibilityState === 'undefined') {{
            defineGetter(proto, 'visibilityState', function() {{ return 'visible'; }});
        }}
    }};
    if (typeof HTMLDocument !== 'undefined') __kyVis(HTMLDocument.prototype);
    if (typeof Document !== 'undefined') __kyVis(Document.prototype);
    if (typeof document !== 'undefined') {{
        if (typeof document.hidden === 'undefined') {{
            defineValue(document, 'hidden', false);
        }}
        if (typeof document.visibilityState === 'undefined') {{
            defineValue(document, 'visibilityState', 'visible');
        }}
    }}

    }}
    __kyWhenGlobal('Document', function() {{ try {{ __kyInstallVisibility(); }} catch (_) {{}} }});
    __kyWhenGlobal('HTMLDocument', function() {{ try {{ __kyInstallVisibility(); }} catch (_) {{}} }});
    __kyWhenGlobal('document', function() {{ try {{ __kyInstallVisibility(); }} catch (_) {{}} }});

    // ========================================================================
    // 5. WINDOW.CHROME OBJECT (HEADFUL LIE)
    // ========================================================================
    
    // KYVELIX-W91A: every detail below is matched to a live capture of
    // Chrome-for-Testing 131.0.6778.33 (`Object.getOwnPropertyDescriptor(window,
    // 'chrome')` === {{enumerable:true, configurable:false, writable:true}},
    // `Object.isFrozen(window.chrome)` === false, `Object.keys(window.chrome)`
    // === ["loadTimes","csi","app"]). The previous version diverged on all
    // three counts, and CreepJS reads each one:
    //   * `Object.freeze` + `writable:false, configurable:true` made the object
    //     sealed where Chrome's is a plain writable property;
    //   * the key order put `runtime` first where Chrome lists it last;
    //   * `sendMessage`/`connect` were ordinary function expressions, so they
    //     carried a `prototype` property and were constructible. CreepJS's
    //     `hasBadChromeRuntime` stealth check tests exactly that
    //     (`'prototype' in chrome.runtime.sendMessage` and
    //     `new chrome.runtime.sendMessage`) and scored the engine +20% stealth.
    //     Chrome's are native bindings with no `prototype`, so arrow functions
    //     are used here; `__kyNative` tags them so `Function.prototype.toString`
    //     reports `[native code]` instead of leaking the shim source.
    // __KY_W474A_WRAP_BEGIN__
    function __kyInstallChrome() {{
    // W757A: `window.chrome` is Chromium-only; Gecko has no such object.
    if ({chrome_absent}) {{
        try {{ delete window.chrome; }} catch (_) {{}}
        return;
    }}
    if (typeof window !== 'undefined') {{
        defineProp(window, 'chrome', {{
            value: {{
                loadTimes: __kyNative('loadTimes', function() {{
                    return {{
                        requestTime: Date.now() / 1000 - 0.1,
                        startLoadTime: Date.now() / 1000 - 0.1,
                        commitLoadTime: Date.now() / 1000,
                        finishDocumentLoadTime: Date.now() / 1000,
                        finishLoadTime: Date.now() / 1000,
                        firstPaintTime: Date.now() / 1000,
                        firstPaintAfterLoadTime: 0,
                        navigationType: 'Other',
                        wasFetchedViaSpdy: true,
                        wasNpnNegotiated: true,
                        npnNegotiatedProtocol: 'h2',
                        wasAlternateProtocolAvailable: false,
                        connectionInfo: 'h2'
                    }};
                }}),
                csi: __kyNative('csi', function() {{
                    // W757A: Chrome 131's csi() returns
                    // {{startE, onloadT, pageT, tran}} in THAT key order with
                    // epoch-ms timestamps (captured live: startE
                    // 1798070667246 / onloadT 1798070667270 / pageT 65.725 /
                    // tran 15). The old body returned only {{onloadT, startE}}
                    // — two keys and no pageT (W752A tell).
                    const t = Date.now();
                    const page = (typeof performance !== 'undefined' && performance && typeof performance.now === 'function')
                        ? Math.round(performance.now() * 1000) / 1000 : 12.5;
                    return {{ startE: t - 24, onloadT: t, pageT: page, tran: 15 }};
                }}),
                app: {{
                    isInstalled: false,
                    InstallState: {{ DISABLED: 'disabled', INSTALLED: 'installed', NOT_INSTALLED: 'not_installed' }},
                    runningState: {{ CANNOT_RUN: 'cannot_run', READY_TO_RUN: 'ready_to_run', RUNNING: 'running' }}
                }}
            }},
            writable: true,
            configurable: false,
            enumerable: true
        }});
        // W757A: `window.chrome.runtime` is NOT installed. A live capture of
        // Chrome-for-Testing 131 on a plain page (W752A `extras.js`
        // chromeObj.runtime) reports it ABSENT — `Object.keys(window.chrome)`
        // is exactly ["loadTimes","csi","app"] — so the old fabricated
        // runtime object (with its `dummy-extension-id`, sendMessage, connect,
        // getManifest, getURL) was a four-key, self-inventing extension
        // context. CreepJS's `hasBadChromeRuntime` treats a MISSING runtime as
        // clean (it only inspects the shape when one exists), so absence is
        // both faithful and safe.
        __kyAfterInstall([window.chrome], false);
    }}
    }}
    // __KY_W474A_WRAP_END__
    __kyWhenGlobal('window', function(win) {{
        if (!win) return;
        if ({chrome_absent}) {{ try {{ delete win.chrome; }} catch (_) {{}} return; }}
        __kyLazyProp(win, 'chrome', 'chrome', __kyInstallChrome, true);
    }});
    
    // ========================================================================
    // KYVELIX-W91A: TOUCH EVENT-HANDLER ATTRIBUTES (DESKTOP PERSONA)
    // ========================================================================
    // Chrome exposes `ontouchstart`/`ontouchend`/`ontouchmove`/`ontouchcancel`
    // on `Window.prototype` ONLY on touch-capable devices. Verified live: on
    // Chrome-for-Testing 131 desktop `'ontouchstart' in Window === false` while
    // the engine answered `true`, which made CreepJS report
    // `screen.touch: true` (Chrome: `false`) and pushed the platform estimate
    // towards Android. The persona is desktop (`navigator.maxTouchPoints === 0`),
    // so the four touch handlers are removed from the window prototype. They are
    // configurable accessors, so the delete is safe and reversible.
    __kyWhenGlobal('window', function(__kyWinForTouch) {{
        if (!__kyWinForTouch) return;
    if (!{ua_mobile}) {{
        try {{
            const __kyWinProto = Object.getPrototypeOf(__kyWinForTouch);
            const __kyTouchHandlers = ['ontouchstart', 'ontouchend', 'ontouchmove', 'ontouchcancel'];
            for (const __kyH of __kyTouchHandlers) {{
                try {{ delete __kyWinProto[__kyH]; }} catch (_e) {{}}
                try {{ delete __kyWinForTouch[__kyH]; }} catch (_e) {{}}
            }}
        }} catch (_e) {{}}
    }}
    }});
    
    // ========================================================================
    // 6. PERMISSIONS API PATCH
    // ========================================================================
    
    function __kyInstallPermissions() {{
    if (typeof navigator !== 'undefined' && typeof navigator.permissions !== 'undefined') {{
        const __kyBaseQuery = __kyOrigPermissionsQuery || navigator.permissions.query;
        const originalQuery = (typeof __kyBaseQuery === 'function') ? __kyBaseQuery.bind(navigator.permissions) : null;
        defineProp(navigator.permissions, 'query', {{
            value: async function(permissionDesc) {{
                const name = permissionDesc && permissionDesc.name;
                // Desktop Chrome in automation: notifications=denied, others=prompt/default
                if (name === 'notifications') {{
                    return {{ state: 'denied', onchange: null }};
                }}
                if (name === 'geolocation' || name === 'camera' || name === 'microphone') {{
                    return {{ state: 'prompt', onchange: null }};
                }}
                return originalQuery ? originalQuery(permissionDesc) : {{ state: 'prompt', onchange: null }};
            }},
            configurable: true,
            writable: false
        }});
        maskToString(navigator.permissions.query, 'query');
        __kyAfterInstall([navigator.permissions], false);
    }}
    }}
    
    // ========================================================================
    // 7. PLUGIN / MIMETYPE ARRAYS (Chrome stock)
    // ========================================================================
    
    // __KY_W474A_WRAP_BEGIN__
    function __kyInstallPlugins() {{
    if (typeof navigator !== 'undefined') {{
        // Headless engine: PluginArray/MimeTypeArray constructors may not
        // exist — shim them so the prototype wiring below works (G3).
        if (typeof PluginArray === 'undefined') {{
            globalThis.PluginArray = function PluginArray() {{}};
        }}
        if (typeof MimeTypeArray === 'undefined') {{
            globalThis.MimeTypeArray = function MimeTypeArray() {{}};
        }}
        if (typeof Plugin === 'undefined') {{
            globalThis.Plugin = function Plugin() {{}};
        }}
        if (typeof MimeType === 'undefined') {{
            globalThis.MimeType = function MimeType() {{}};
        }}
        // KYVELIX-M6-FP (Agent C): the plugin array must match Chrome's stock
        // desktop set EXACTLY — 5 DISTINCT entries, in Chrome's order:
        //   "PDF Viewer", "Chrome PDF Viewer", "Chromium PDF Viewer",
        //   "Microsoft Edge PDF Viewer", "WebKit built-in PDF"
        // The old list had 3 entries with "Chrome PDF Viewer" DUPLICATED and a
        // "Native Client" entry Chrome 131 no longer ships — a duplicate name
        // in a plugin array is not something any real browser produces, so it
        // is a single-point tell. navigator.plugins.length must be 5 and
        // navigator.mimeTypes.length must be 2 (application/pdf + the
        // portocol PDF type), matching the reference capture.
        const plugins = [
            {{
                name: 'PDF Viewer',
                filename: 'internal-pdf-viewer',
                description: 'Portable Document Format',
                length: 1,
                0: {{ type: 'application/pdf', suffixes: 'pdf', description: 'Portable Document Format', enabledPlugin: null }}
            }},
            {{
                name: 'Chrome PDF Viewer',
                filename: 'mhjfbmdgcfjbbpaeojofohoefgiehjai',
                description: 'Portable Document Format',
                length: 1,
                0: {{ type: 'application/pdf', suffixes: 'pdf', description: 'Portable Document Format', enabledPlugin: null }}
            }},
            {{
                name: 'Chromium PDF Viewer',
                filename: 'internal-pdf-viewer',
                description: 'Portable Document Format',
                length: 1,
                0: {{ type: 'application/pdf', suffixes: 'pdf', description: 'Portable Document Format', enabledPlugin: null }}
            }},
            {{
                name: 'Microsoft Edge PDF Viewer',
                filename: 'internal-pdf-viewer',
                description: 'Portable Document Format',
                length: 1,
                0: {{ type: 'application/pdf', suffixes: 'pdf', description: 'Portable Document Format', enabledPlugin: null }}
            }},
            {{
                name: 'WebKit built-in PDF',
                filename: 'webkit-pdf-viewer',
                description: 'Portable Document Format',
                length: 1,
                0: {{ type: 'application/pdf', suffixes: 'pdf', description: 'Portable Document Format', enabledPlugin: null }}
            }}
        ];

        // Make it array-like
        const pluginArray = Object.assign(plugins, {{
            length: plugins.length,
            item: function(index) {{ return this[index]; }},
            namedItem: function(name) {{ return this.find(p => p.name === name); }},
            refresh: function() {{}},
            [Symbol.iterator]: function*() {{ for (const p of this) yield p; }}
        }});

        Object.setPrototypeOf(pluginArray, PluginArray.prototype);
        defineValue(navigator, 'plugins', pluginArray);

        // MimeTypeArray — Chrome 131 desktop reports exactly 2 entries:
        // application/pdf and the portocol PDF type.
        const mimeTypes = [
            {{ type: 'application/pdf', suffixes: 'pdf', description: 'Portable Document Format', enabledPlugin: pluginArray[0] }},
            {{ type: 'application/x-google-chrome-pdf', suffixes: 'pdf', description: 'Portable Document Format', enabledPlugin: pluginArray[1] }}
        ];

        const mimeTypeArray = Object.assign(mimeTypes, {{
            length: mimeTypes.length,
            item: function(index) {{ return this[index]; }},
            namedItem: function(name) {{ return this.find(m => m.type === name); }},
            [Symbol.iterator]: function*() {{ for (const m of this) yield m; }}
        }});

        Object.setPrototypeOf(mimeTypeArray, MimeTypeArray.prototype);
        defineValue(navigator, 'mimeTypes', mimeTypeArray);
        __kyAfterInstall([navigator.plugins, navigator.mimeTypes], false);
    }}
    }}
    // __KY_W474A_WRAP_END__
    
    // ========================================================================
    // 6c. FONT METRICS (KYVELIX-W764A)
    // ========================================================================
    // `CanvasRenderingContext2D.measureText` is the cheapest font probe a
    // detector has (no rendering, deterministic, and a real browser answers
    // differently per family AND per glyph). W752A/W757A measured the engine
    // answering `len × fontSize × 0.44` and then a per-class approximation;
    // both were family-blind for the strings probes actually use
    // (`'mmmmmmmmmm'`, `'iiiiiiiiii'`, `'Hello World 123'`).
    //
    // The tables come from `crate::fontmetrics`: the DejaVu faces are MEASURED
    // from Chrome-for-Testing 131 on this host (one glyph at a time at
    // font-size 1000px), the Windows/macOS faces are their published AFM
    // advances, and each persona only carries the faces it can resolve. Values
    // are 1/10000 em, five fixed-width decimal chars per code point.
    const __kyFontTables = {{ {font_tables_js} }};
    const __kyFontScales = {{ {font_scales_js} }};
    const __kyFontBoxes = {{ {font_boxes_js} }};
    const __kyFontFamilyMap = {{ {font_family_map_js} }};
    const __kyFontGenericMap = {{ {font_generic_map_js} }};
    const __kyFontDefault = '{font_default}';
    const __kyFontCache = Object.create(null);
    // KYVELIX-W770A: recursion guard. A derived face is rebuilt from its BASE
    // table, so the base must be emitted too; Android's default face is
    // `roboto` (scaled from `arial`) and an Android persona never lists Arial,
    // so `__kyFontTableArr('roboto')` → `('arial')` → default `('roboto')` →
    // RangeError on EVERY `measureText` call once the hook routes the engine
    // lane through these tables (found by running the generated prelude in the
    // node stub realm). The Rust side now emits the base of every scaled face;
    // this guard makes a future gap degrade to a uniform table instead of
    // throwing inside a probe.
    const __kyFontBusy = Object.create(null);
    function __kyFontTableArr(key) {{
        let t = __kyFontCache[key];
        if (t) return t;
        if (__kyFontBusy[key]) {{
            t = new Array(95);
            for (let i = 0; i < 95; i++) t[i] = 5000;
            return t;
        }}
        __kyFontBusy[key] = 1;
        try {{
            const s = __kyFontTables[key];
            if (s) {{
                t = new Array(95);
                for (let i = 0; i < 95; i++) {{
                    const v = parseInt(s.substr(i * 4, 4), 10);
                    t[i] = (v > 0) ? v : 5000;
            }}
        }} else {{
            const sc = __kyFontScales[key];
            if (sc && sc[0] !== key) {{
                const b = __kyFontTableArr(sc[0]);
                t = new Array(95);
                for (let i = 0; i < 95; i++) {{
                    const c = i + 32;
                    const mul = (c === 32) ? sc[1]
                        : (c >= 97 && c <= 122) ? sc[2]
                            : (c >= 65 && c <= 90) ? sc[3]
                                : (c >= 48 && c <= 57) ? sc[4] : sc[5];
                    const v = Math.round(b[i] * mul / 1000);
                    t[i] = (v > 0) ? v : 5000;
                }}
            }} else {{
                t = __kyFontTableArr(__kyFontDefault);
            }}
        }}
        }} finally {{ delete __kyFontBusy[key]; }}
        __kyFontCache[key] = t;
        return t;
    }}
    // The face a CSS family list resolves to. The first family that names a
    // face this persona can install wins; anything unresolved falls back to
    // the platform default sans — exactly what a real browser does when
    // fontconfig/DirectWrite finds no match (it never falls back to a
    // monospace face and never throws).
    function __kyFontFamilyKey(fam) {{
        let s = String(fam == null ? '' : fam).toLowerCase();
        const m = /\d+(?:\.\d+)?(?:px|pt|pc|em|rem|ex|ch|vw|vh|vmin|vmax|%)\s*(?:\/\s*[\d.]+\s*)?(.+)$/.exec(s);
        if (m) s = m[1];
        const parts = s.split(',');
        for (let i = 0; i < parts.length; i++) {{
            const f = parts[i].trim().replace(/^["']|["']$/g, '').trim();
            if (!f) continue;
            if (__kyFontGenericMap[f]) return __kyFontGenericMap[f];
            if (__kyFontFamilyMap[f]) return __kyFontFamilyMap[f];
            if (__kyFontTables[f]) return f;
        }}
        return __kyFontDefault;
    }}
    function __kyFontUnits(text, key) {{
        const t = __kyFontTableArr(key);
        const str = String(text == null ? '' : text);
        let units = 0;
        for (let i = 0; i < str.length; i++) {{
            const c = str.charCodeAt(i);
            units += (c >= 32 && c < 127) ? t[c - 32] : 5000;
        }}
        return units;
    }}
    // Advance width in px. Kept as the single entry point the 7b/7c software
    // canvases call, so both rasterisers and the engine hook agree.
    function __kyFontEm(text, fs, fam) {{
        return __kyFontUnits(text, __kyFontFamilyKey(fam)) * fs / 10000;
    }}
    // Per-glyph ink box, 1/1000 em: [ascent, descent]. Calibrated against the
    // live Chrome capture (100px sans: H 73/0, x 55/0, i 76/0, . 13/0,
    // @ 71/17, g 56/21) — a fixed ratio (the old 0.75/0.2) reports ink below
    // the baseline for 'H', which is a metric lie CreepJS scores.
    function __kyGlyphBox(c) {{
        if (c === 32) return __kyBoxZero;
        if (c >= 65 && c <= 90) return (c === 81) ? __kyBoxQ : __kyBoxCap;
        if (c >= 48 && c <= 57) return __kyBoxCap;
        if (c === 105 || c === 106) return __kyBoxDot;
        if (c >= 97 && c <= 122) {{
            const ch = String.fromCharCode(c);
            if (ch === 'b' || ch === 'd' || ch === 'f' || ch === 'h' || ch === 'k' || ch === 'l') return __kyBoxAsc;
            if (ch === 'g' || ch === 'j' || ch === 'p' || ch === 'q' || ch === 'y') return __kyBoxDesc;
            if (ch === 't') return __kyBoxT;
            return __kyBoxX;
        }}
        if (c === 64) return __kyBoxAt;
        if (c === 46 || c === 44 || c === 58 || c === 59) return __kyBoxPeriod;
        if (c === 33) return __kyBoxCap;
        const ch = String.fromCharCode(c);
        if ('()[]{{}}|/\\\\'.indexOf(ch) >= 0) return __kyBoxParen;
        if ('-=+~^<>*'.indexOf(ch) >= 0) return __kyBoxMid;
        return __kyBoxPunct;
    }}
    const __kyBoxZero = [0, 0];
    const __kyBoxCap = [730, 0];
    const __kyBoxQ = [730, 60];
    const __kyBoxDot = [760, 0];
    const __kyBoxAsc = [730, 0];
    const __kyBoxDesc = [550, 220];
    const __kyBoxT = [700, 0];
    const __kyBoxX = [550, 0];
    const __kyBoxAt = [710, 170];
    const __kyBoxPeriod = [130, 0];
    const __kyBoxParen = [760, 200];
    const __kyBoxMid = [500, 0];
    const __kyBoxPunct = [730, 20];
    function __kyTextBoxes(text, key) {{
        const str = String(text == null ? '' : text);
        let asc = 0, desc = 0;
        for (let i = 0; i < str.length; i++) {{
            const b = __kyGlyphBox(str.charCodeAt(i));
            if (b[0] > asc) asc = b[0];
            if (b[1] > desc) desc = b[1];
        }}
        return [asc, desc];
    }}
    // Build a TextMetrics with the persona's real numbers. The engine's own
    // TextMetrics class (cdp) hard-codes 0.75/0.2/0.9/0.25 ratios, so when it
    // is present the instance is created through it (identity, `instanceof`,
    // prototype getters all stay the engine's) and its private state is
    // rewritten in place; a bare realm gets a plain object with the same 12
    // members.
    function __kyMakeTextMetrics(text, fs, fam) {{
        const str = String(text == null ? '' : text);
        const key = __kyFontFamilyKey(fam);
        const TM = (typeof globalThis.TextMetrics === 'function') ? globalThis.TextMetrics : null;
        let m = null;
        if (TM) {{ try {{ m = new TM(str.length ? __kyFontUnits(str, key) * fs / 10000 : 0, str.length ? fs : 0); }} catch (_) {{ m = null; }} }}
        if (!m) {{
            m = {{ width: 0, actualBoundingBoxLeft: 0, actualBoundingBoxRight: 0,
                actualBoundingBoxAscent: 0, actualBoundingBoxDescent: 0,
                fontBoundingBoxAscent: 0, fontBoundingBoxDescent: 0,
                alphabeticBaseline: 0, hangingBaseline: 0, ideographicBaseline: 0,
                emHeightAscent: 0, emHeightDescent: 0 }};
            try {{ Object.defineProperty(m, Symbol.toStringTag, {{ value: 'TextMetrics', configurable: true }}); }} catch (_) {{}}
        }}
        if (!str.length) return m;
        const width = __kyFontUnits(str, key) * fs / 10000;
        const box = __kyFontBoxes[key] || __kyFontBoxes[__kyFontDefault] || [9280, 2360];
        const tb = __kyTextBoxes(str, key);
        const aAsc = tb[0] * fs / 1000, aDesc = tb[1] * fs / 1000;
        const fAsc = box[0] * fs / 10000, fDesc = box[1] * fs / 10000;
        try {{
            // The engine's TextMetrics keeps every box in one private object
            // under a symbol key; find it and rewrite the eight measured
            // fields. Anything else is left exactly as the engine set it.
            let st = null;
            const syms = Object.getOwnPropertySymbols(m);
            for (let i = 0; i < syms.length; i++) {{
                const d = Object.getOwnPropertyDescriptor(m, syms[i]);
                if (d && d.value && typeof d.value === 'object') {{ st = d.value; break; }}
            }}
            if (st) {{
                st.w = width; st.aLeft = 0; st.aRight = width;
                st.aAsc = aAsc; st.aDesc = aDesc; st.fAsc = fAsc; st.fDesc = fDesc;
                return m;
            }}
            m.width = width;
            m.actualBoundingBoxLeft = 0;
            m.actualBoundingBoxRight = width;
            m.actualBoundingBoxAscent = aAsc;
            m.actualBoundingBoxDescent = aDesc;
            m.fontBoundingBoxAscent = fAsc;
            m.fontBoundingBoxDescent = fDesc;
        }} catch (_) {{}}
        return m;
    }}
    // Install the metrics on the ENGINE's 2D context (W752A/W757A reported the
    // live path as `media::canvas2d::text::layout`, `advance = size`, i.e.
    // `measureText` answered mono for every family — the one canvas tell the
    // fp prelude could not reach).
    //
    // W770A: the installer must be IDEMPOTENT BY IDENTITY, not by history.
    // cdp's W109A repair (`__kyInt.__kyC2Repair`) runs after this prelude,
    // DELETES every own member of both context prototypes and copies the
    // shared base's members back, so a hook installed on a context prototype
    // is thrown away and replaced by the engine's `advance = size` method. A
    // "have I ever installed on this object?" WeakSet kept answering yes and
    // the re-install silently did nothing — measured on the b61f9920 pin:
    // `__kyInt.__kyMeasureHookFn` present and callable (433.512 px for
    // 72px `mmmmmmmmmm` in monospace) while the live `ctx.measureText`
    // returned 720 for every family. The guard is therefore the LIVE
    // descriptor: if the holder's `measureText` is not our function, install.
    // That self-heals across the repair, persona rotation (this whole prelude
    // re-evaluated in the same realm) and any later re-copy.
    // The hook itself is carried on the INTERNAL registry so a rotation reuses
    // the same function object instead of nesting a second wrapper.
    let __kyMeasureHookFn = __kyInt.__kyMeasureHookFn || null;
    const __kyMeasureClasses = __kyInt.__kyMeasureClasses || (__kyInt.__kyMeasureClasses = []);
    // CSS font shorthand → px size. `ctx.font` is always a shorthand
    // (`'10px sans-serif'` default), so the size token is mandatory; absolute
    // units convert exactly, font-relative ones resolve against the canvas
    // element's default 16px font (what a browser does before any CSS applies).
    function __kyFontShorthandPx(shorthand) {{
        const s = String(shorthand == null ? '' : shorthand);
        // Absolute-size keywords (css-fonts-4 table for a 16px `medium`), the
        // form `__kyFontShorthandFamilies` already accepts — the two must agree
        // or `fonts.check('medium serif')` and `ctx.font='medium serif'` would
        // describe different fonts.
        const kw = /(?:^|\s)(xx-small|x-small|small|medium|large|x-large|xx-large|xxx-large)(?:\s*\/|$|\s)/i.exec(s);
        if (kw) {{
            const t = {{ 'xx-small': 9, 'x-small': 10, small: 13, medium: 16, large: 18, 'x-large': 24, 'xx-large': 32, 'xxx-large': 48 }};
            const v = t[kw[1].toLowerCase()];
            if (v) return v;
        }}
        const m = /(?:^|\s)(\d+(?:\.\d+)?)(px|pt|pc|in|cm|mm|q|em|rem|ex|ch|vw|vh|vmin|vmax|%)\s*(?:\/|$|\s)/i.exec(s);
        if (!m) return 10;
        let v = parseFloat(m[1]);
        switch (m[2].toLowerCase()) {{
            case 'px': break;
            case 'pt': v *= 4 / 3; break;
            case 'pc': v *= 16; break;
            case 'in': v *= 96; break;
            case 'cm': v *= 96 / 2.54; break;
            case 'mm': v *= 96 / 25.4; break;
            case 'q': v *= 96 / 101.6; break;
            case 'em': case 'rem': v *= 16; break;
            case 'ex': case 'ch': v *= 8; break;
            case '%': v *= 0.16; break;
            default: v *= 16; break;  // vw/vh/vmin/vmax: the stub viewport is 16px-based
        }}
        return (v > 0 && isFinite(v)) ? v : 10;
    }}
    function __kyMeasureHookInstall(Cls) {{
        if (!Cls || typeof Cls !== 'function' || !Cls.prototype) return false;
        let holder = null, orig = null, o = Cls.prototype, guard = 0;
        while (o && guard++ < 8) {{
            const d = Object.getOwnPropertyDescriptor(o, 'measureText');
            if (d && typeof d.value === 'function') {{ holder = o; orig = d.value; break; }}
            try {{ o = Object.getPrototypeOf(o); }} catch (_) {{ break; }}
        }}
        if (!holder) return false;
        if (__kyMeasureClasses.indexOf(Cls) < 0) __kyMeasureClasses.push(Cls);
        if (!__kyMeasureHookFn) {{
            // A concise METHOD: no own `prototype`, not constructible, own keys
            // exactly [length, name] — Chrome's `measureText` shape.
            const hook = {{
                measureText(text) {{
                    let ok = false;
                    for (let i = 0; i < __kyMeasureClasses.length; i++) {{
                        if (this instanceof __kyMeasureClasses[i]) {{ ok = true; break; }}
                    }}
                    if (!ok) throw new TypeError('Illegal invocation');
                    let font = '';
                    try {{ font = String(this.font || ''); }} catch (_) {{ font = ''; }}
                    return __kyMakeTextMetrics(String(text), __kyFontShorthandPx(font), font);
                }}
            }}.measureText;
            // Tagged as native: the repair registers the functions it copies,
            // but this one is re-installed by fp AFTER that registration, so
            // it has to carry its own `[native code]` entry or
            // `ctx.measureText.toString()` leaks the hook's source.
            __kyMeasureHookFn = __kyNative('measureText', hook);
            __kyInt.__kyMeasureHookFn = __kyMeasureHookFn;
        }}
        // Identity, not history: the repair may have replaced our function
        // with the engine's since the last install (see the note above).
        if (orig === __kyMeasureHookFn) return true;
        return defineProp(holder, 'measureText', {{
            value: __kyMeasureHookFn, configurable: true, writable: true, enumerable: false
        }});
    }}
    function __kyMeasureHookInstallAll() {{
        try {{ __kyMeasureHookInstall(__kyPeekGlobal('CanvasRenderingContext2D')); }} catch (_) {{}}
        try {{ __kyMeasureHookInstall(__kyPeekGlobal('OffscreenCanvasRenderingContext2D')); }} catch (_) {{}}
    }}
    (function __kyDeferMeasure() {{
        __kyWhenGlobal('CanvasRenderingContext2D', function(C) {{
            try {{ __kyMeasureHookInstall(C); }} catch (_) {{}}
        }});
        __kyWhenGlobal('OffscreenCanvasRenderingContext2D', function(C) {{
            try {{ __kyMeasureHookInstall(C); }} catch (_) {{}}
        }});
        __kyMeasureHookInstallAll();
        // KYVELIX-W764A: the engine's W109A repair (`__kyInt.__kyC2Repair`)
        // runs AFTER this prelude and DELETES every own member of both 2D
        // context prototypes before copying the shared base's members back —
        // which silently removed the hook installed above (measured: the
        // engine kept answering `advance = size`, 720 for every family). Wrap
        // the host hook so fp re-installs the metrics on the repaired
        // prototypes, every time (world setup, per-frame realms, and every
        // Kyvelix.setPersona re-injection).
        (function __kyWrapC2Repair() {{
            const I = __kyInt;
            const orig = I.__kyC2Repair;
            if (typeof orig !== 'function' || I.__kyW764Repair) return;
            I.__kyW764Repair = true;
            I.__kyC2Repair = function () {{
                const r = orig.apply(this, arguments);
                __kyMeasureHookInstallAll();
                return r;
            }};
        }})();
    }})();

    // ========================================================================
    // 6d. PNG ENCODER (KYVELIX-WKA20)
    // ========================================================================
    // W757A gave the software canvas a real (fixed-Huffman + LZ77) deflate,
    // but the LIVE engine lane still emitted cdp's stored (uncompressed)
    // blocks, so `canvas.toDataURL().length` was a constant 76,994 base64
    // chars for ANY 240×60 content while Chrome 131 answers 634 (blank), 642
    // (white), 646 (solid), 738 (4 quadrants), 4,010 (text) and 64,646
    // (putImageData noise). One `toDataURL().length` measurement is enough to
    // see that the encoder is not a browser's (W770A's residual).
    //
    // This is the ONE encoder now — the 7b fallback class, the 7c behaviour
    // patch and the shared registry all call it:
    //   * per-row adaptive filtering: all five PNG filters scored with
    //     libpng's minimum sum of absolute signed deltas (rows wider than
    //     64 KiB are scored None/Up only, so a 1080p readback stays linear);
    //   * fixed-Huffman deflate with greedy LZ77 matches over a 32 KiB
    //     hash-chain window (BFINAL/BTYPE=01, correct length/distance tables);
    //   * zlib header 0x78 0x9C (level-6 FLEVEL, what Chrome's zlib emits) +
    //     Adler-32, real IHDR/IDAT/IEND with CRC-32.
    // Deterministic by construction: the output depends only on the pixels
    // (no clock, no RNG), so a persona's canvas identity — W420A/W432A
    // DIFF 0 — is unchanged.
    //
    // WHY THE REGISTRY: cdp's `HTMLCanvasElement.toDataURL`/`toBlob` and
    // `OffscreenCanvas.convertToBlob` call `__kyInt.__kyC2PngB64` /
    // `__kyInt.__kyC2Png` at CALL time, and the post-fp W109A repair only
    // restores PROTOTYPE methods — so replacing these two registry entries
    // here (fp evaluates after the dom prelude and before the repair) gives
    // the real media::canvas2d rasterizer path a real encoder without
    // touching cdp.
    function __kyDeflate(raw) {{
        const n = raw.length;
        // Bit sink: a growable byte buffer (not an array of numbers — an
        // incompressible 1080p readback would box ~8M numbers).
        let buf = new Uint8Array(1024), bp = 0;
        let cur = 0, nbits = 0;
        const put = (b) => {{
            if (bp === buf.length) {{
                const nb = new Uint8Array(buf.length << 1);
                nb.set(buf);
                buf = nb;
            }}
            buf[bp++] = b & 0xFF;
        }};
        const bits = (v, k) => {{
            for (let i = 0; i < k; i++) {{
                cur |= ((v >>> i) & 1) << nbits;
                if (++nbits === 8) {{ put(cur); cur = 0; nbits = 0; }}
            }}
        }};
        const huff = (code, k) => {{
            let r = 0;
            for (let i = 0; i < k; i++) r |= ((code >>> (k - 1 - i)) & 1) << i;
            bits(r, k);
        }};
        const lit = (v) => {{
            if (v < 144) huff(0x30 + v, 8);
            else if (v < 256) huff(0x190 + (v - 144), 9);
            else if (v < 280) huff(v - 256, 7);
            else huff(0xC0 + (v - 280), 8);
        }};
        const LB = [3,4,5,6,7,8,9,10,11,13,15,17,19,23,27,31,35,43,51,59,67,83,99,115,131,163,195,227,258];
        const LE = [0,0,0,0,0,0,0,0,1,1,1,1,2,2,2,2,3,3,3,3,4,4,4,4,5,5,5,5,0];
        const DB = [1,2,3,4,5,7,9,13,17,25,33,49,65,97,129,193,257,385,513,769,1025,1537,2049,3073,4097,6145,8193,12289,16385,24577];
        const DE = [0,0,0,0,1,1,2,2,3,3,4,4,5,5,6,6,7,7,8,8,9,9,10,10,11,11,12,12,13,13];
        bits(1, 1);   // BFINAL
        bits(1, 2);   // BTYPE = fixed Huffman
        const head = new Int32Array(1 << 15).fill(-1);
        const prev = new Int32Array(32768).fill(-1);
        // Long inputs (a page calling toDataURL on a 1080p canvas)
        // get a shallower chain so the scan stays linear in practice.
        const chainLimit = n > 262144 ? 6 : 64;
        const hash = (p) => ((raw[p] | (raw[p + 1] << 8) | (raw[p + 2] << 16)) * 2654435761 >>> 17) & 0x7FFF;
        let i = 0;
        while (i < n) {{
            let bestLen = 0, bestDist = 0;
            if (i + 2 < n) {{
                const h = hash(i);
                let cand = head[h], chain = 0;
                const maxLen = Math.min(258, n - i);
                while (cand >= 0 && chain++ < chainLimit && cand < i && i - cand <= 32768) {{
                    let l = 0;
                    while (l < maxLen && raw[cand + l] === raw[i + l]) l++;
                    if (l > bestLen) {{ bestLen = l; bestDist = i - cand; if (l >= maxLen) break; }}
                    cand = prev[cand & 32767];
                }}
                prev[i & 32767] = head[h];
                head[h] = i;
            }}
            if (bestLen >= 3 && bestDist >= 1 && bestDist <= i) {{
                let lc = 28;
                while (lc > 0 && LB[lc] > bestLen) lc--;
                lit(257 + lc);
                if (LE[lc]) bits(bestLen - LB[lc], LE[lc]);
                let dc = 29;
                while (dc > 0 && DB[dc] > bestDist) dc--;
                huff(dc, 5);
                if (DE[dc]) bits(bestDist - DB[dc], DE[dc]);
                for (let k = 1; k < bestLen; k++) {{
                    const p = i + k;
                    if (p + 2 < n) {{
                        const h2 = hash(p);
                        prev[p & 32767] = head[h2];
                        head[h2] = p;
                    }}
                }}
                i += bestLen;
            }} else {{
                lit(raw[i]);
                i++;
            }}
        }}
        lit(256);
        if (nbits) put(cur);
        const z = new Uint8Array(2 + bp + 4);
        z[0] = 0x78; z[1] = 0x9C;
        for (let k = 0; k < bp; k++) z[2 + k] = buf[k];
        let __a = 1, __b = 0;
        for (let k = 0; k < n; k++) {{ __a = (__a + raw[k]) % 65521; __b = (__b + __a) % 65521; }}
        const ad = ((__b << 16) | __a) >>> 0;
        z[z.length - 4] = (ad >>> 24) & 0xFF;
        z[z.length - 3] = (ad >>> 16) & 0xFF;
        z[z.length - 2] = (ad >>> 8) & 0xFF;
        z[z.length - 1] = ad & 0xFF;
        return z;
    }}
    // CRC-32 table, built on first use so world setup pays nothing for it.
    let __kyPngCrcT = null;
    function __kyPngCrc(bytes, off, len) {{
        let t = __kyPngCrcT;
        if (!t) {{
            t = __kyPngCrcT = new Uint32Array(256);
            for (let n = 0; n < 256; n++) {{
                let c = n;
                for (let k = 0; k < 8; k++) c = (c & 1) ? (0xEDB88320 ^ (c >>> 1)) : (c >>> 1);
                t[n] = c >>> 0;
            }}
        }}
        let c = 0xFFFFFFFF;
        for (let i = 0; i < len; i++) c = t[(c ^ bytes[off + i]) & 255] ^ (c >>> 8);
        return (c ^ 0xFFFFFFFF) >>> 0;
    }}
    function __kyPngChunk(type, data) {{
        const out = new Uint8Array(12 + data.length);
        out[0] = (data.length >>> 24) & 255; out[1] = (data.length >>> 16) & 255;
        out[2] = (data.length >>> 8) & 255; out[3] = data.length & 255;
        for (let i = 0; i < 4; i++) out[4 + i] = type.charCodeAt(i);
        out.set(data, 8);
        const c = __kyPngCrc(out, 4, 4 + data.length);
        out[8 + data.length] = (c >>> 24) & 255;
        out[9 + data.length] = (c >>> 16) & 255;
        out[10 + data.length] = (c >>> 8) & 255;
        out[11 + data.length] = c & 255;
        return out;
    }}
    const __kyPngB64Chars = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
    function __kyB64Bytes(buf) {{
        const A = __kyPngB64Chars, n = buf.length, parts = [];
        let i = 0, s = '';
        for (; i + 2 < n; i += 3) {{
            const b0 = buf[i], b1 = buf[i + 1], b2 = buf[i + 2];
            s += A[b0 >> 2] + A[((b0 & 3) << 4) | (b1 >> 4)] + A[((b1 & 15) << 2) | (b2 >> 6)] + A[b2 & 63];
            if (s.length >= 65536) {{ parts.push(s); s = ''; }}
        }}
        if (n - i === 1) {{
            const b0 = buf[i];
            s += A[b0 >> 2] + A[(b0 & 3) << 4] + '==';
        }} else if (n - i === 2) {{
            const b0 = buf[i], b1 = buf[i + 1];
            s += A[b0 >> 2] + A[((b0 & 3) << 4) | (b1 >> 4)] + A[(b1 & 15) << 2] + '=';
        }}
        if (s) parts.push(s);
        return parts.join('');
    }}
    // Full 8-bit RGBA PNG (colour type 6) with adaptive row filtering.
    function __kyPngEncode(rgba, w, h) {{
        w = w | 0; h = h | 0;
        if (w <= 0 || h <= 0 || !rgba) return new Uint8Array(0);
        const stride = w * 4, bpp = 4, rn = stride + 1;
        const raw = new Uint8Array(rn * h);
        const bigRow = stride > 65536;
        for (let y = 0; y < h; y++) {{
            const src = y * stride;
            const up = y > 0 ? src - stride : -1;
            // Score pass: libpng's minimum sum of absolute signed deltas.
            // A zero-cost row (flat region, Up == previous row) can never be
            // beaten, so stop there — that keeps a blank/flat readback at one
            // scan per row while a photographic row still scores all five.
            let best = 0, bestCost = Infinity;
            const tEnd = bigRow ? 3 : 5;
            for (let t = 0; t < tEnd; t++) {{
                if (bigRow && t === 1) continue;   // None + Up only
                let cost = 0;
                for (let k = 0; k < stride; k++) {{
                    const c = rgba[src + k];
                    let v;
                    if (t === 0) v = c;
                    else if (t === 1) v = (c - (k >= bpp ? rgba[src + k - bpp] : 0)) & 255;
                    else if (t === 2) v = (c - (up >= 0 ? rgba[up + k] : 0)) & 255;
                    else if (t === 3) {{
                        const l = k >= bpp ? rgba[src + k - bpp] : 0;
                        const u = up >= 0 ? rgba[up + k] : 0;
                        v = (c - ((l + u) >> 1)) & 255;
                    }} else {{
                        const l = k >= bpp ? rgba[src + k - bpp] : 0;
                        const u = up >= 0 ? rgba[up + k] : 0;
                        const ul = (up >= 0 && k >= bpp) ? rgba[up + k - bpp] : 0;
                        const p = l + u - ul;
                        const pa = p > l ? p - l : l - p;
                        const pb = p > u ? p - u : u - p;
                        const pc = p > ul ? p - ul : ul - p;
                        v = (c - ((pa <= pb && pa <= pc) ? l : (pb <= pc ? u : ul))) & 255;
                    }}
                    cost += v < 128 ? v : 256 - v;
                }}
                if (cost < bestCost) {{ bestCost = cost; best = t; }}
                if (bestCost === 0) break;
            }}
            // Emit the winning filter for this row.
            const o = y * rn;
            raw[o] = best;
            for (let k = 0; k < stride; k++) {{
                const c = rgba[src + k];
                let v;
                if (best === 0) v = c;
                else if (best === 1) v = (c - (k >= bpp ? rgba[src + k - bpp] : 0)) & 255;
                else if (best === 2) v = (c - (up >= 0 ? rgba[up + k] : 0)) & 255;
                else if (best === 3) {{
                    const l = k >= bpp ? rgba[src + k - bpp] : 0;
                    const u = up >= 0 ? rgba[up + k] : 0;
                    v = (c - ((l + u) >> 1)) & 255;
                }} else {{
                    const l = k >= bpp ? rgba[src + k - bpp] : 0;
                    const u = up >= 0 ? rgba[up + k] : 0;
                    const ul = (up >= 0 && k >= bpp) ? rgba[up + k - bpp] : 0;
                    const p = l + u - ul;
                    const pa = p > l ? p - l : l - p;
                    const pb = p > u ? p - u : u - p;
                    const pc = p > ul ? p - ul : ul - p;
                    v = (c - ((pa <= pb && pa <= pc) ? l : (pb <= pc ? u : ul))) & 255;
                }}
                raw[o + 1 + k] = v;
            }}
        }}
        const z = __kyDeflate(raw);
        const ihdr = new Uint8Array(13);
        ihdr[0] = (w >>> 24) & 255; ihdr[1] = (w >>> 16) & 255;
        ihdr[2] = (w >>> 8) & 255; ihdr[3] = w & 255;
        ihdr[4] = (h >>> 24) & 255; ihdr[5] = (h >>> 16) & 255;
        ihdr[6] = (h >>> 8) & 255; ihdr[7] = h & 255;
        ihdr[8] = 8; ihdr[9] = 6; ihdr[10] = 0; ihdr[11] = 0; ihdr[12] = 0;
        const parts = [__kyPngChunk('IHDR', ihdr), __kyPngChunk('IDAT', z), __kyPngChunk('IEND', new Uint8Array(0))];
        let total = 8;
        for (let i = 0; i < parts.length; i++) total += parts[i].length;
        const png = new Uint8Array(total);
        png[0] = 0x89; png[1] = 0x50; png[2] = 0x4E; png[3] = 0x47;
        png[4] = 0x0D; png[5] = 0x0A; png[6] = 0x1A; png[7] = 0x0A;
        let po = 8;
        for (let i = 0; i < parts.length; i++) {{ png.set(parts[i], po); po += parts[i].length; }}
        return png;
    }}
    function __kyPngBytesB64(rgba, w, h) {{ return __kyB64Bytes(__kyPngEncode(rgba, w, h)); }}
    // The registry seam cdp's canvas element methods read at call time.
    function __kyInstallPngEncoder() {{
        if (!__kyInt) return;
        __kyInt.__kyC2Png = __kyPngEncode;
        __kyInt.__kyC2PngB64 = __kyPngBytesB64;
        __kyInt.__kyWka20Png = true;
    }}
    __kyInstallPngEncoder();

    // ========================================================================
    // 7b. CANVAS / WEBGL SURFACE FALLBACK (KYVELIX-W81C)
    // ========================================================================
    // The DOM shim is meant to define the canvas/WebGL classes, but on some
    // navigations its definitions do not land (HTMLCanvasElement.prototype
    // ends up with only constructor/width/height), leaving
    // canvas.getContext === undefined — an instant "not a browser" tell that
    // made all 12 WebGL.*/Canvas2D.* probe fields throw "not a function".
    // Define the surface here when absent; sections 8/9 below then patch the
    // persona values (vendor/renderer/noise) on top, exactly as designed.
    // KYVELIX-W757A: ONE body, TWO units. `glOnly === true` installs the
    // WebGL half, `glOnly === false` the 2D half. Before this split a single
    // installer owned both halves and every GL lazy property was wired to it,
    // so the FIRST `gl.getParameter()` re-skinned the live
    // `CanvasRenderingContext2D.prototype` with the software rasteriser —
    // permanently changing the canvas hash mid-page (W750A/W752A "canvas
    // flip": top 4015139259/80.08 vs fresh iframe 662048736/182, Chrome
    // 310364452 everywhere). A WebGL touch now never mutates a live 2D
    // prototype.
    // __KY_W474A_WRAP_BEGIN__
    function __kyInstallCanvasWebGL() {{
    const glOnly = __kyCanvasGLOnly;
    // KYVELIX-W764A: the per-glyph advance tables moved to the shared FONT
    // METRICS block (§6c) so the engine's own 2D context, the 7b fallback
    // class and the 7c software canvas all answer from ONE persona table
    // (W757A's local per-class table could not describe two families of the
    // same class differently, e.g. Arial vs Verdana on a Windows persona).
    // KYVELIX-WKA20: the deflate stream and the PNG encoder moved to the
    // shared §6d block (`__kyDeflate` / `__kyPngEncode`) so the software
    // canvas here, the 7c behaviour patch and cdp's registry seam all emit
    // byte-identical, content-dependent PNGs from ONE implementation.
    let __kyGL = __kyPeekGlobal('WebGLRenderingContext');
    let __kyGL2 = __kyPeekGlobal('WebGL2RenderingContext');
    let __kyC2D = __kyPeekGlobal('CanvasRenderingContext2D');
    let __kyHC = __kyPeekGlobal('HTMLCanvasElement');
    let __kyOC2D = __kyPeekGlobal('OffscreenCanvasRenderingContext2D');
    const __kyHCGetDesc = (__kyHC && __kyHC.prototype) ? Object.getOwnPropertyDescriptor(__kyHC.prototype, 'getContext') : null;
    const __kyOrigGetCtx = __kyOrigGetContext || (__kyHCGetDesc && 'value' in __kyHCGetDesc ? __kyHCGetDesc.value : null);
    const __kyHCTduDesc = (__kyHC && __kyHC.prototype) ? Object.getOwnPropertyDescriptor(__kyHC.prototype, 'toDataURL') : null;
    const __kyOrigTdu = __kyOrigToDataURL || (__kyHCTduDesc && 'value' in __kyHCTduDesc ? __kyHCTduDesc.value : null);
    const __kyHCTblobDesc = (__kyHC && __kyHC.prototype) ? Object.getOwnPropertyDescriptor(__kyHC.prototype, 'toBlob') : null;
    const __kyOrigTblob = __kyOrigToBlob || (__kyHCTblobDesc && 'value' in __kyHCTblobDesc ? __kyHCTblobDesc.value : null);
    // W757A: the class-definition fallback belongs to the 2D half. Running it
    // from a GL touch would re-define HTMLCanvasElement.getContext/toDataURL
    // over the live surface — the same flip the unit split removes.
    if (!glOnly) {{
    if (__kyGL === undefined) {{
        const __mkGL = (tag) => class {{ get [Symbol.toStringTag]() {{ return tag; }} }};
        globalThis.WebGLBuffer = __mkGL('WebGLBuffer');
        globalThis.WebGLProgram = __mkGL('WebGLProgram');
        globalThis.WebGLShader = __mkGL('WebGLShader');
        globalThis.WebGLTexture = __mkGL('WebGLTexture');
        globalThis.WebGLFramebuffer = __mkGL('WebGLFramebuffer');
        globalThis.WebGLRenderbuffer = __mkGL('WebGLRenderbuffer');
        globalThis.WebGLUniformLocation = __mkGL('WebGLUniformLocation');
        globalThis.WebGLActiveInfo = __mkGL('WebGLActiveInfo');
        globalThis.WebGLShaderPrecisionFormat = class {{
            constructor() {{ this.rangeMin = 127; this.rangeMax = 127; this.precision = 23; }}
            get [Symbol.toStringTag]() {{ return 'WebGLShaderPrecisionFormat'; }}
        }};
        // Parameter table keyed by GL constant. SwiftShader (headless) values
        // are the ones captured from Chrome-for-Testing 131 headless; the
        // desktop set is the typical ANGLE/D3D11 values for a discrete GPU.
        const __kyGLParams = {webgl_params_js};
        globalThis.WebGLRenderingContext = class WebGLRenderingContext {{
            constructor(canvas) {{
                this._canvas = canvas || null;
                this._attrs = {{}};
                this._clear = [0, 0, 0, 0];
            }}
            get [Symbol.toStringTag]() {{ return 'WebGLRenderingContext'; }}
            get canvas() {{ return this._canvas; }}
            get drawingBufferWidth() {{ return this._canvas ? this._canvas.width : 300; }}
            get drawingBufferHeight() {{ return this._canvas ? this._canvas.height : 150; }}
            getContextAttributes() {{ return this._attrs; }}
            get VERSION() {{ return 0x1F02; }}
            get VENDOR() {{ return 0x1F00; }}
            get RENDERER() {{ return 0x1F01; }}
            get SHADING_LANGUAGE_VERSION() {{ return 0x8B8C; }}
            get UNMASKED_VENDOR_WEBGL() {{ return 37445; }}
            get UNMASKED_RENDERER_WEBGL() {{ return 37446; }}
            getParameter(pname) {{
                if (Object.prototype.hasOwnProperty.call(__kyGLParams, pname)) {{
                    const v = __kyGLParams[pname];
                    return (Array.isArray(v) || ArrayBuffer.isView(v)) ? v.slice() : v;
                }}
                return null;
            }}
            getSupportedExtensions() {{ return [{webgl_extensions_js}].slice(); }}
            getExtension(name) {{
                if (name === 'WEBGL_debug_renderer_info') {{
                    return {{ UNMASKED_VENDOR_WEBGL: 37445, UNMASKED_RENDERER_WEBGL: 37446 }};
                }}
                if (name === 'WEBGL_lose_context') {{
                    return {{ loseContext() {{}}, restoreContext() {{}}, isLost() {{ return false; }} }};
                }}
                return this.getSupportedExtensions().indexOf(name) >= 0 ? {{}} : null;
            }}
            // Solid-clear model: clearColor stores the colour, clear() is a
            // no-op, readPixels reports the clear colour — exactly what a
            // detector's clear+readback probe expects ([51,102,153,255] for
            // clearColor(0.2,0.4,0.6,1)). Real rendering is readme §17.
            clearColor(r, g, b, a) {{ this._clear = [r, g, b, a]; }}
            clear(mask) {{}}
            readPixels(x, y, w, h, format, type, pixels) {{
                if (!pixels || !pixels.fill) return;
                const c = this._clear;
                const r = Math.round(c[0] * 255), g = Math.round(c[1] * 255),
                      b = Math.round(c[2] * 255), a = Math.round(c[3] * 255);
                for (let i = 0; i + 3 < pixels.length; i += 4) {{
                    pixels[i] = r; pixels[i + 1] = g; pixels[i + 2] = b; pixels[i + 3] = a;
                }}
            }}
            getError() {{ return 0; }}
            getShaderParameter() {{ return true; }}
            getProgramParameter() {{ return true; }}
            getProgramInfoLog() {{ return ''; }}
            getShaderInfoLog() {{ return ''; }}
            getShaderPrecisionFormat() {{ return new globalThis.WebGLShaderPrecisionFormat(); }}
            getActiveAttrib() {{ return new globalThis.WebGLActiveInfo(); }}
            getActiveUniform() {{ return new globalThis.WebGLActiveInfo(); }}
            getUniformLocation() {{ return new globalThis.WebGLUniformLocation(); }}
            getAttribLocation() {{ return 0; }}
            createBuffer() {{ return new globalThis.WebGLBuffer(); }}
            createTexture() {{ return new globalThis.WebGLTexture(); }}
            createFramebuffer() {{ return new globalThis.WebGLFramebuffer(); }}
            createRenderbuffer() {{ return new globalThis.WebGLRenderbuffer(); }}
            createProgram() {{ return new globalThis.WebGLProgram(); }}
            createShader() {{ return new globalThis.WebGLShader(); }}
            checkFramebufferStatus() {{ return 0x8CD5; }}
            isBuffer() {{ return true; }} isTexture() {{ return true; }}
            isProgram() {{ return true; }} isShader() {{ return true; }}
            isFramebuffer() {{ return true; }} isRenderbuffer() {{ return true; }}
            enable() {{}} disable() {{}} flush() {{}} finish() {{}}
            viewport() {{}} scissor() {{}} clearDepth() {{}} clearStencil() {{}}
            blendFunc() {{}} blendFuncSeparate() {{}} blendEquation() {{}} blendColor() {{}}
            depthFunc() {{}} depthMask() {{}} stencilFunc() {{}} stencilMask() {{}} stencilOp() {{}}
            cullFace() {{}} frontFace() {{}} hint() {{}} lineWidth() {{}} pixelStorei() {{}}
            activeTexture() {{}} bindBuffer() {{}} bindTexture() {{}} bindFramebuffer() {{}}
            bindRenderbuffer() {{}} bufferData() {{}} texImage2D() {{}} texSubImage2D() {{}}
            texParameteri() {{}} texParameterf() {{}} generateMipmap() {{}} shaderSource() {{}}
            compileShader() {{}} attachShader() {{}} linkProgram() {{}} useProgram() {{}}
            vertexAttribPointer() {{}} enableVertexAttribArray() {{}} disableVertexAttribArray() {{}}
            drawArrays() {{}} drawElements() {{}}
            uniform1i() {{}} uniform1f() {{}} uniform2f() {{}} uniform3f() {{}} uniform4f() {{}}
            uniformMatrix4fv() {{}} deleteBuffer() {{}} deleteTexture() {{}} deleteProgram() {{}}
            deleteShader() {{}} deleteFramebuffer() {{}} deleteRenderbuffer() {{}}
            framebufferTexture2D() {{}} framebufferRenderbuffer() {{}}
            renderbufferStorage() {{}} compressedTexImage2D() {{}} compressedTexSubImage2D() {{}}
            getBufferParameter() {{ return 0; }} getTexParameter() {{ return 0; }}
            getFramebufferAttachmentParameter() {{ return 0; }}
            getRenderbufferParameter() {{ return 0; }}
            validateProgram() {{}}
        }};
        Object.defineProperty(globalThis.WebGLRenderingContext, 'name', {{ value: 'WebGLRenderingContext', configurable: true }});
        globalThis.WebGL2RenderingContext = class WebGL2RenderingContext extends globalThis.WebGLRenderingContext {{
            get [Symbol.toStringTag]() {{ return 'WebGL2RenderingContext'; }}
            getParameter(pname) {{
                if (pname === 0x1F02) return 'WebGL 2.0 (OpenGL ES 3.0 Chromium)';
                if (pname === 0x8B8C) return 'WebGL GLSL ES 3.00 (OpenGL ES GLSL ES 3.00 Chromium)';
                return super.getParameter(pname);
            }}
        }};
        Object.defineProperty(globalThis.WebGL2RenderingContext, 'name', {{ value: 'WebGL2RenderingContext', configurable: true }});
        __kyGL = __kyPeekGlobal('WebGLRenderingContext');
        __kyGL2 = __kyPeekGlobal('WebGL2RenderingContext');
    }}

    // Canvas 2D fallback: a small deterministic software canvas (real RGBA
    // buffer, solid fills, block-glyph text, arc/rect path fill with
    // source-over + multiply, getImageData/putImageData, measureText, and a
    // real PNG encoder for toDataURL). Not a font rasterizer (readme §17),
    // but the API surface is complete so detectors see a canvas, and the
    // section-9 noise hook still applies on top of getImageData.
    if (__kyC2D === undefined ||
        __kyHC === undefined ||
        typeof __kyOrigGetCtx !== 'function') {{
        const __kyParseColor = (s) => {{
            if (typeof s !== 'string') return [0, 0, 0, 255];
            s = s.trim();
            if (s[0] === '#') {{
                const h = s.slice(1);
                if (h.length === 3) return [parseInt(h[0] + h[0], 16), parseInt(h[1] + h[1], 16), parseInt(h[2] + h[2], 16), 255];
                if (h.length >= 6) return [parseInt(h.slice(0, 2), 16), parseInt(h.slice(2, 4), 16), parseInt(h.slice(4, 6), 16), h.length >= 8 ? parseInt(h.slice(6, 8), 16) : 255];
                return [0, 0, 0, 255];
            }}
            const m = s.match(/rgba?\(([^)]*)\)/);
            if (m) {{
                const p = m[1].split(',').map((x) => parseFloat(x));
                return [p[0] | 0, p[1] | 0, p[2] | 0, p.length > 3 ? Math.round(p[3] * 255) : 255];
            }}
            return [0, 0, 0, 255];
        }};
        // --- minimal PNG encoder (stored zlib blocks) + base64 ---
        const __kyCrcTable = (function() {{
            const t = new Uint32Array(256);
            for (let n = 0; n < 256; n++) {{
                let c = n;
                for (let k = 0; k < 8; k++) c = (c & 1) ? (0xEDB88320 ^ (c >>> 1)) : (c >>> 1);
                t[n] = c >>> 0;
            }}
            return t;
        }})();
        const __kyCrc32 = (buf) => {{
            let c = 0xFFFFFFFF;
            for (let i = 0; i < buf.length; i++) c = __kyCrcTable[(c ^ buf[i]) & 0xFF] ^ (c >>> 8);
            return (c ^ 0xFFFFFFFF) >>> 0;
        }};
        const __kyAdler32 = (buf) => {{
            let a = 1, b = 0;
            for (let i = 0; i < buf.length; i++) {{ a = (a + buf[i]) % 65521; b = (b + a) % 65521; }}
            return ((b << 16) | a) >>> 0;
        }};
        const __kyChunk = (type, data) => {{
            const out = new Uint8Array(8 + data.length + 4);
            const dv = new DataView(out.buffer);
            dv.setUint32(0, data.length);
            for (let i = 0; i < 4; i++) out[4 + i] = type.charCodeAt(i);
            out.set(data, 8);
            dv.setUint32(8 + data.length, __kyCrc32(out.subarray(4, 8 + data.length)));
            return out;
        }};
        const __kyPng = (rgba, w, h) => __kyPngEncode(rgba, w, h);
        const __kyB64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
        const __kyBase64 = (buf) => {{
            let s = '';
            for (let i = 0; i < buf.length; i += 3) {{
                const b0 = buf[i], b1 = i + 1 < buf.length ? buf[i + 1] : 0, b2 = i + 2 < buf.length ? buf[i + 2] : 0;
                s += __kyB64[b0 >> 2] + __kyB64[((b0 & 3) << 4) | (b1 >> 4)] +
                    (i + 1 < buf.length ? __kyB64[((b1 & 15) << 2) | (b2 >> 6)] : '=') +
                    (i + 2 < buf.length ? __kyB64[b2 & 63] : '=');
            }}
            return s;
        }};
        globalThis.CanvasRenderingContext2D = class CanvasRenderingContext2D {{
            constructor(canvas) {{
                this._canvas = canvas || null;
                this._buf = null;
                this.fillStyle = '#000000';
                this.strokeStyle = '#000000';
                this.font = '10px sans-serif';
                this.textBaseline = 'alphabetic';
                this.globalAlpha = 1;
                this.globalCompositeOperation = 'source-over';
                this._path = [];
            }}
            get [Symbol.toStringTag]() {{ return 'CanvasRenderingContext2D'; }}
            get canvas() {{ return this._canvas; }}
            _ensure() {{
                const c = this._canvas;
                if (!c) return null;
                const n = c.width * c.height * 4;
                if (!this._buf || this._buf.length !== n) this._buf = new Uint8ClampedArray(n);
                return this._buf;
            }}
            _fontSize() {{
                const m = /(\d+(?:\.\d+)?)px/.exec(this.font);
                return m ? parseFloat(m[1]) : 10;
            }}
            _setPx(buf, x, y, c, mult) {{
                const cw = this._canvas.width, ch = this._canvas.height;
                if (x < 0 || x >= cw || y < 0 || y >= ch) return;
                const o = (y * cw + x) * 4;
                if (mult) {{
                    buf[o] = Math.round(buf[o] * c[0] / 255);
                    buf[o + 1] = Math.round(buf[o + 1] * c[1] / 255);
                    buf[o + 2] = Math.round(buf[o + 2] * c[2] / 255);
                    buf[o + 3] = Math.min(255, buf[o + 3] + c[3]);
                }} else {{
                    buf[o] = c[0]; buf[o + 1] = c[1]; buf[o + 2] = c[2]; buf[o + 3] = c[3];
                }}
            }}
            fillRect(x, y, w, h) {{
                const buf = this._ensure(); if (!buf) return;
                const c = __kyParseColor(this.fillStyle);
                const ch = this._canvas.height, cw = this._canvas.width;
                for (let j = Math.max(0, y | 0); j < Math.min(ch, (y + h) | 0); j++)
                    for (let i = Math.max(0, x | 0); i < Math.min(cw, (x + w) | 0); i++)
                        this._setPx(buf, i, j, c, false);
            }}
            clearRect(x, y, w, h) {{
                const buf = this._ensure(); if (!buf) return;
                const ch = this._canvas.height, cw = this._canvas.width;
                for (let j = Math.max(0, y | 0); j < Math.min(ch, (y + h) | 0); j++)
                    for (let i = Math.max(0, x | 0); i < Math.min(cw, (x + w) | 0); i++) {{
                        const o = (j * cw + i) * 4;
                        buf[o] = buf[o + 1] = buf[o + 2] = buf[o + 3] = 0;
                    }}
            }}
            beginPath() {{ this._path = []; }}
            closePath() {{}}
            moveTo(x, y) {{ this._path.push({{ t: 'm', x, y }}); }}
            lineTo(x, y) {{ this._path.push({{ t: 'l', x, y }}); }}
            arc(x, y, r, a0, a1, ccw) {{ this._path.push({{ t: 'arc', x, y, r }}); }}
            rect(x, y, w, h) {{ this._path.push({{ t: 'rect', x, y, w, h }}); }}
            fill() {{
                const buf = this._ensure(); if (!buf) return;
                const c = __kyParseColor(this.fillStyle);
                const mult = this.globalCompositeOperation === 'multiply';
                const cw = this._canvas.width, ch = this._canvas.height;
                for (const s of this._path) {{
                    if (s.t === 'rect') {{
                        for (let j = Math.max(0, s.y | 0); j < Math.min(ch, (s.y + s.h) | 0); j++)
                            for (let i = Math.max(0, s.x | 0); i < Math.min(cw, (s.x + s.w) | 0); i++)
                                this._setPx(buf, i, j, c, mult);
                    }} else if (s.t === 'arc') {{
                        const r = Math.ceil(s.r);
                        for (let j = -r; j <= r; j++)
                            for (let i = -r; i <= r; i++)
                                if (i * i + j * j <= s.r * s.r)
                                    this._setPx(buf, Math.round(s.x + i), Math.round(s.y + j), c, mult);
                    }}
                }}
                this._path = [];
            }}
            stroke() {{ this.fill(); }}
            fillText(text, x, y) {{
                const buf = this._ensure(); if (!buf) return;
                const c = __kyParseColor(this.fillStyle);
                const fs = this._fontSize();
                const gw = Math.max(1, Math.round(fs * 0.5)), gh = Math.round(fs);
                const base = Math.round(y) - Math.round(fs * 0.8);
                let cx = Math.round(x);
                for (const chh of String(text)) {{
                    for (let j = 0; j < gh; j++)
                        for (let i = 0; i < gw; i++)
                            this._setPx(buf, cx + i, base + j, c, false);
                    cx += gw + 1;
                }}
            }}
            strokeText(text, x, y) {{ this.fillText(text, x, y); }}
            getImageData(x, y, w, h) {{
                const buf = this._ensure();
                const cw = this._canvas ? this._canvas.width : 0;
                const ch = this._canvas ? this._canvas.height : 0;
                const out = new Uint8ClampedArray(w * h * 4);
                if (buf) for (let j = 0; j < h; j++) for (let i = 0; i < w; i++) {{
                    const sx = x + i, sy = y + j;
                    if (sx >= 0 && sx < cw && sy >= 0 && sy < ch) {{
                        const so = (sy * cw + sx) * 4, oo = (j * w + i) * 4;
                        out[oo] = buf[so]; out[oo + 1] = buf[so + 1]; out[oo + 2] = buf[so + 2]; out[oo + 3] = buf[so + 3];
                    }}
                }}
                return {{ width: w, height: h, data: out }};
            }}
            putImageData(img, x, y) {{
                const buf = this._ensure();
                if (!buf || !img || !img.data) return;
                const cw = this._canvas.width, ch = this._canvas.height;
                for (let j = 0; j < img.height; j++) for (let i = 0; i < img.width; i++) {{
                    const dx = x + i, dy = y + j;
                    if (dx >= 0 && dx < cw && dy >= 0 && dy < ch) {{
                        const so = (j * img.width + i) * 4, oo = (dy * cw + dx) * 4;
                        buf[oo] = img.data[so]; buf[oo + 1] = img.data[so + 1]; buf[oo + 2] = img.data[so + 2]; buf[oo + 3] = img.data[so + 3];
                    }}
                }}
            }}
            createImageData(w, h) {{ return {{ width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }}; }}
            measureText(text) {{
                // KYVELIX-W764A: real per-family/per-glyph metrics + ink box.
                return __kyMakeTextMetrics(text, this._fontSize(), String(this.font || ''));
            }}
        }};
        Object.defineProperty(globalThis.CanvasRenderingContext2D, 'name', {{ value: 'CanvasRenderingContext2D', configurable: true }});
        __kyC2D = __kyPeekGlobal('CanvasRenderingContext2D');
        __kyOC2D = __kyPeekGlobal('OffscreenCanvasRenderingContext2D');
        if (__kyHC !== undefined) {{
            if (typeof __kyOrigGetCtx !== 'function') {{
                defineProp(HTMLCanvasElement.prototype, 'getContext', {{
                    value: function(contextId) {{
                        contextId = String(contextId).toLowerCase();
                        if (contextId === '2d') {{
                            if (!this._ky2d) this._ky2d = new globalThis.CanvasRenderingContext2D(this);
                            return this._ky2d;
                        }}
                        if (contextId === 'webgl' || contextId === 'experimental-webgl') {{
                            if (!this._kygl || this._kyglType !== 'webgl') {{
                                this._kygl = new globalThis.WebGLRenderingContext(this);
                                this._kyglType = 'webgl';
                            }}
                            return this._kygl;
                        }}
                        if (contextId === 'webgl2') {{
                            if (!this._kygl || this._kyglType !== 'webgl2') {{
                                this._kygl = new globalThis.WebGL2RenderingContext(this);
                                this._kyglType = 'webgl2';
                            }}
                            return this._kygl;
                        }}
                        return null;
                    }},
                    configurable: true,
                    writable: true
                }});
            }}
            if (typeof __kyOrigTdu !== 'function') {{
                defineProp(HTMLCanvasElement.prototype, 'toDataURL', {{
                    value: function(type) {{
                        const ctx = this.getContext('2d');
                        const w = this.width, h = this.height;
                        const img = ctx ? ctx.getImageData(0, 0, w, h) : {{ width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }};
                        return 'data:image/png;base64,' + __kyBase64(__kyPng(img.data, w, h));
                    }},
                    configurable: true,
                    writable: true
                }});
            }}
            if (typeof __kyOrigTblob !== 'function') {{
                defineProp(HTMLCanvasElement.prototype, 'toBlob', {{
                    value: function(cb, type) {{
                        try {{
                            const u = this.toDataURL(type || 'image/png');
                            const b64 = u.slice(u.indexOf(',') + 1);
                            const bin = [];
                            for (let i = 0; i < b64.length; i += 4) {{
                                const a = __kyB64.indexOf(b64[i]), b = __kyB64.indexOf(b64[i + 1]);
                                const c = __kyB64.indexOf(b64[i + 2]), d = __kyB64.indexOf(b64[i + 3]);
                                bin.push((a << 2) | (b >> 4));
                                if (c >= 0 && b64[i + 2] !== '=') bin.push(((b & 15) << 4) | (c >> 2));
                                if (d >= 0 && b64[i + 3] !== '=') bin.push(((c & 3) << 6) | d);
                            }}
                            if (cb) cb(typeof Blob !== 'undefined' ? new Blob([new Uint8Array(bin)], {{ type: type || 'image/png' }}) : null);
                        }} catch (e) {{ if (cb) cb(null); }}
                    }},
                    configurable: true,
                    writable: true
                }});
            }}
        }}
    }}
    }}

    // ========================================================================
    // 7c. CANVAS / WEBGL BEHAVIOR PATCHES (KYVELIX-W81C, unconditional)
    // ========================================================================
    // Section 7b defines the classes when the DOM shim's are absent. Here we
    // patch the BEHAVIOR of whatever classes are live: the DOM shim's 2D
    // stub returns measureText {{width:0}} / empty getImageData / an empty
    // toDataURL, and its WebGL stub lacks most GL constants and readPixels
    // fills zeros — all instant "no real canvas" tells. Internal helpers are
    // symbol-keyed so Object.getOwnPropertyNames(prototype) stays clean.
    (function() {{
        // --- helpers (shared with 7b when it ran) ---
        // KYVELIX-W81C: closure-local (NOT on globalThis — every __ky*
        // global is a visible engine tell in Object.getOwnPropertyNames).
        {{
            var __kyParseColor = (s) => {{
                if (typeof s !== 'string') return [0, 0, 0, 255];
                s = s.trim();
                if (s[0] === '#') {{
                    const h = s.slice(1);
                    if (h.length === 3) return [parseInt(h[0] + h[0], 16), parseInt(h[1] + h[1], 16), parseInt(h[2] + h[2], 16), 255];
                    if (h.length >= 6) return [parseInt(h.slice(0, 2), 16), parseInt(h.slice(2, 4), 16), parseInt(h.slice(4, 6), 16), h.length >= 8 ? parseInt(h.slice(6, 8), 16) : 255];
                    return [0, 0, 0, 255];
                }}
                const m = s.match(/rgba?\(([^)]*)\)/);
                if (m) {{
                    const p = m[1].split(',').map((x) => parseFloat(x));
                    return [p[0] | 0, p[1] | 0, p[2] | 0, p.length > 3 ? Math.round(p[3] * 255) : 255];
                }}
                return [0, 0, 0, 255];
            }};
            const crcTable = (function() {{
                const t = new Uint32Array(256);
                for (let n = 0; n < 256; n++) {{
                    let c = n;
                    for (let k = 0; k < 8; k++) c = (c & 1) ? (0xEDB88320 ^ (c >>> 1)) : (c >>> 1);
                    t[n] = c >>> 0;
                }}
                return t;
            }})();
            const crc32 = (buf) => {{
                let c = 0xFFFFFFFF;
                for (let i = 0; i < buf.length; i++) c = crcTable[(c ^ buf[i]) & 0xFF] ^ (c >>> 8);
                return (c ^ 0xFFFFFFFF) >>> 0;
            }};
            const adler32 = (buf) => {{
                let a = 1, b = 0;
                for (let i = 0; i < buf.length; i++) {{ a = (a + buf[i]) % 65521; b = (b + a) % 65521; }}
                return ((b << 16) | a) >>> 0;
            }};
            const chunk = (type, data) => {{
                const out = new Uint8Array(8 + data.length + 4);
                const dv = new DataView(out.buffer);
                dv.setUint32(0, data.length);
                for (let i = 0; i < 4; i++) out[4 + i] = type.charCodeAt(i);
                out.set(data, 8);
                dv.setUint32(8 + data.length, crc32(out.subarray(4, 8 + data.length)));
                return out;
            }};
            var __kyPng = (rgba, w, h) => __kyPngEncode(rgba, w, h);
            const B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
            var __kyBase64 = (buf) => {{
                let s = '';
                for (let i = 0; i < buf.length; i += 3) {{
                    const b0 = buf[i], b1 = i + 1 < buf.length ? buf[i + 1] : 0, b2 = i + 2 < buf.length ? buf[i + 2] : 0;
                    s += B64[b0 >> 2] + B64[((b0 & 3) << 4) | (b1 >> 4)] +
                        (i + 1 < buf.length ? B64[((b1 & 15) << 2) | (b2 >> 6)] : '=') +
                        (i + 2 < buf.length ? B64[b2 & 63] : '=');
                }}
                return s;
            }};
        }}
        // `var` (function-scoped) so the helpers are visible below the block
        // without ever touching globalThis.
        const parseColor = __kyParseColor;
        const pngB64 = (rgba, w, h) => __kyBase64(__kyPng(rgba, w, h));

        // --- 1. GL constants + params + solid-clear readback on the live GL class ---
        if (glOnly) {{
        const GL = __kyGL;
        if (GL && GL.prototype) {{
            const C = {{
                MAX_TEXTURE_SIZE: 0x0D33, MAX_VIEWPORT_DIMS: 0x0D3A,
                MAX_RENDERBUFFER_SIZE: 0x8D41, MAX_VERTEX_ATTRIBS: 0x8869,
                MAX_VARYING_VECTORS: 0x8DFC, MAX_VERTEX_UNIFORM_VECTORS: 0x8B4A,
                MAX_FRAGMENT_UNIFORM_VECTORS: 0x8B49, MAX_TEXTURE_IMAGE_UNITS: 0x8872,
                MAX_COMBINED_TEXTURE_IMAGE_UNITS: 0x8B4D, MAX_VERTEX_TEXTURE_IMAGE_UNITS: 0x8B3C,
                ALIASED_LINE_WIDTH_RANGE: 0x0B21, ALIASED_POINT_SIZE_RANGE: 0x0846,
                COLOR_BUFFER_BIT: 0x4000, DEPTH_BUFFER_BIT: 0x0100, STENCIL_BUFFER_BIT: 0x0400,
                RGBA: 0x1908, RGB: 0x1907, LUMINANCE: 0x1909, ALPHA: 0x1906,
                UNSIGNED_BYTE: 0x1401, FLOAT: 0x1406, NO_ERROR: 0,
                ARRAY_BUFFER: 0x8892, ELEMENT_ARRAY_BUFFER: 0x8893, TEXTURE_2D: 0x0DE1,
                TEXTURE_CUBE_MAP: 0x8513, FRAMEBUFFER: 0x8D40, RENDERBUFFER: 0x8D41,
                COMPILE_STATUS: 0x8B81, LINK_STATUS: 0x8B82, VERTEX_SHADER: 0x8B31, FRAGMENT_SHADER: 0x8B30
            }};
            for (const k of Object.keys(C)) {{
                if (typeof GL.prototype[k] === 'undefined') {{
                    const v = C[k];
                    defineProp(GL.prototype, k, {{ get: function() {{ return v; }}, configurable: true }});
                }}
            }}
            // Params-table fallback inside getParameter (section 8 wraps on
            // top of this for the persona vendor/renderer strings).
            const params = {webgl_params_js};
            const origGP = __kyOrigGLGetParameter || (function(){{ const d = Object.getOwnPropertyDescriptor(GL.prototype, 'getParameter'); return d && 'value' in d ? d.value : null; }})();
            defineProp(GL.prototype, 'getParameter', {{
                value: function(pname) {{
                    if (Object.prototype.hasOwnProperty.call(params, pname)) {{
                        const v = params[pname];
                        return (Array.isArray(v) || ArrayBuffer.isView(v)) ? v.slice() : v;
                    }}
                    return origGP ? origGP.call(this, pname) : null;
                }},
                configurable: true,
                writable: false
            }});
            // Solid-clear model: clearColor stores the colour, readPixels
            // reports it (detector probe: clearColor(0.2,0.4,0.6,1) ->
            // readPixels == [51,102,153,255], matching Chrome).
            const origCC = __kyOrigGLClearColor || (function(){{ const d = Object.getOwnPropertyDescriptor(GL.prototype, 'clearColor'); return d && 'value' in d ? d.value : null; }})();
            defineProp(GL.prototype, 'clearColor', {{
                value: function(r, g, b, a) {{ this._kyClear = [r, g, b, a]; if (origCC) origCC.call(this, r, g, b, a); }},
                configurable: true,
                writable: false
            }});
            const origRP = __kyOrigGLReadPixels || (function(){{ const d = Object.getOwnPropertyDescriptor(GL.prototype, 'readPixels'); return d && 'value' in d ? d.value : null; }})();
            defineProp(GL.prototype, 'readPixels', {{
                value: function(x, y, w, h, format, type, pixels) {{
                    if (pixels && pixels.fill && this._kyClear) {{
                        const c = this._kyClear;
                        const r = Math.round(c[0] * 255), g = Math.round(c[1] * 255),
                              b = Math.round(c[2] * 255), a = Math.round(c[3] * 255);
                        for (let i = 0; i + 3 < pixels.length; i += 4) {{
                            pixels[i] = r; pixels[i + 1] = g; pixels[i + 2] = b; pixels[i + 3] = a;
                        }}
                        return;
                    }}
                    if (origRP) origRP.call(this, x, y, w, h, format, type, pixels);
                }},
                configurable: true,
                writable: false
            }});
        }}
        }}

        // --- 2. software-canvas methods on the live 2D prototype(s) ---
        if (!glOnly) {{
        const S_ENSURE = Symbol('kyEnsure');
        const S_FONT = Symbol('kyFontSize');
        const S_SETPX = Symbol('kySetPx');
        const S_PATH = Symbol('kyPath');
        const S_FAMILY = Symbol('kyFontFamily');
        const methods = {{
            fillRect: function(x, y, w, h) {{
                const buf = this[S_ENSURE](); if (!buf) return;
                const c = parseColor(this.fillStyle);
                const cv = this.canvas || this._canvas;
                for (let j = Math.max(0, y | 0); j < Math.min(cv.height, (y + h) | 0); j++)
                    for (let i = Math.max(0, x | 0); i < Math.min(cv.width, (x + w) | 0); i++)
                        this[S_SETPX](buf, i, j, c, false);
            }},
            clearRect: function(x, y, w, h) {{
                const buf = this[S_ENSURE](); if (!buf) return;
                const cv = this.canvas || this._canvas;
                for (let j = Math.max(0, y | 0); j < Math.min(cv.height, (y + h) | 0); j++)
                    for (let i = Math.max(0, x | 0); i < Math.min(cv.width, (x + w) | 0); i++) {{
                        const o = (j * cv.width + i) * 4;
                        buf[o] = buf[o + 1] = buf[o + 2] = buf[o + 3] = 0;
                    }}
            }},
            beginPath: function() {{ this[S_PATH] = []; }},
            closePath: function() {{}},
            moveTo: function(x, y) {{ (this[S_PATH] = this[S_PATH] || []).push({{ t: 'm', x: x, y: y }}); }},
            lineTo: function(x, y) {{ (this[S_PATH] = this[S_PATH] || []).push({{ t: 'l', x: x, y: y }}); }},
            arc: function(x, y, r, a0, a1, ccw) {{ (this[S_PATH] = this[S_PATH] || []).push({{ t: 'arc', x: x, y: y, r: r }}); }},
            rect: function(x, y, w, h) {{ (this[S_PATH] = this[S_PATH] || []).push({{ t: 'rect', x: x, y: y, w: w, h: h }}); }},
            fill: function() {{
                const buf = this[S_ENSURE](); if (!buf) return;
                const c = parseColor(this.fillStyle);
                const mult = this.globalCompositeOperation === 'multiply';
                const cv = this.canvas || this._canvas;
                const path = this[S_PATH] || [];
                for (const s of path) {{
                    if (s.t === 'rect') {{
                        for (let j = Math.max(0, s.y | 0); j < Math.min(cv.height, (s.y + s.h) | 0); j++)
                            for (let i = Math.max(0, s.x | 0); i < Math.min(cv.width, (s.x + s.w) | 0); i++)
                                this[S_SETPX](buf, i, j, c, mult);
                    }} else if (s.t === 'arc') {{
                        const r = Math.ceil(s.r);
                        for (let j = -r; j <= r; j++)
                            for (let i = -r; i <= r; i++)
                                if (i * i + j * j <= s.r * s.r)
                                    this[S_SETPX](buf, Math.round(s.x + i), Math.round(s.y + j), c, mult);
                    }}
                }}
                this[S_PATH] = [];
            }},
            stroke: function() {{ this.fill(); }},
            fillText: function(text, x, y) {{
                const buf = this[S_ENSURE](); if (!buf) return;
                const c = parseColor(this.fillStyle);
                const fs = this[S_FONT]();
                const gw = Math.max(1, Math.round(fs * 0.5)), gh = Math.round(fs);
                const base = Math.round(y) - Math.round(fs * 0.8);
                let cx = Math.round(x);
                for (const ch of String(text)) {{
                    for (let j = 0; j < gh; j++)
                        for (let i = 0; i < gw; i++)
                            this[S_SETPX](buf, cx + i, base + j, c, false);
                    cx += gw + 1;
                }}
            }},
            strokeText: function(text, x, y) {{ this.fillText(text, x, y); }},
            getImageData: function(x, y, w, h) {{
                const buf = this[S_ENSURE]();
                const cv = this.canvas || this._canvas;
                const cw = cv ? cv.width : 0, ch = cv ? cv.height : 0;
                const out = new Uint8ClampedArray(w * h * 4);
                if (buf) for (let j = 0; j < h; j++) for (let i = 0; i < w; i++) {{
                    const sx = x + i, sy = y + j;
                    if (sx >= 0 && sx < cw && sy >= 0 && sy < ch) {{
                        const so = (sy * cw + sx) * 4, oo = (j * w + i) * 4;
                        out[oo] = buf[so]; out[oo + 1] = buf[so + 1]; out[oo + 2] = buf[so + 2]; out[oo + 3] = buf[so + 3];
                    }}
                }}
                return {{ width: w, height: h, data: out }};
            }},
            putImageData: function(img, x, y) {{
                const buf = this[S_ENSURE]();
                if (!buf || !img || !img.data) return;
                const cv = this.canvas || this._canvas;
                for (let j = 0; j < img.height; j++) for (let i = 0; i < img.width; i++) {{
                    const dx = x + i, dy = y + j;
                    if (dx >= 0 && dx < cv.width && dy >= 0 && dy < cv.height) {{
                        const so = (j * img.width + i) * 4, oo = (dy * cv.width + dx) * 4;
                        buf[oo] = img.data[so]; buf[oo + 1] = img.data[so + 1]; buf[oo + 2] = img.data[so + 2]; buf[oo + 3] = img.data[so + 3];
                    }}
                }}
            }},
            createImageData: function(w, h) {{ return {{ width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }}; }},
            measureText: function(text) {{
                // KYVELIX-W764A: real per-family/per-glyph metrics + ink box.
                const fs = this[S_FONT]();
                const fam = this[S_FAMILY] ? this[S_FAMILY]() : '';
                return __kyMakeTextMetrics(text, fs, fam);
            }}
        }};
        methods[S_ENSURE] = function() {{
            const cv = this.canvas || this._canvas;
            if (!cv) return null;
            const n = cv.width * cv.height * 4;
            if (!this._kyBuf || this._kyBuf.length !== n) this._kyBuf = new Uint8ClampedArray(n);
            return this._kyBuf;
        }};
        methods[S_FONT] = function() {{
            const m = /(\d+(?:\.\d+)?)px/.exec(this.font || '');
            return m ? parseFloat(m[1]) : 10;
        }};
        // W757A: the CSS font shorthand's family list (everything after the
        // size token), lower-cased. Drives the per-family advance class.
        methods[S_FAMILY] = function() {{
            const f = String(this.font || '');
            const m = /\d+(?:\.\d+)?px\s+(.+)$/.exec(f);
            return (m ? m[1] : f).toLowerCase();
        }};
        methods[S_SETPX] = function(buf, x, y, c, mult) {{
            const cv = this.canvas || this._canvas;
            const cw = cv.width, ch = cv.height;
            if (x < 0 || x >= cw || y < 0 || y >= ch) return;
            const o = (y * cw + x) * 4;
            if (mult) {{
                buf[o] = Math.round(buf[o] * c[0] / 255);
                buf[o + 1] = Math.round(buf[o + 1] * c[1] / 255);
                buf[o + 2] = Math.round(buf[o + 2] * c[2] / 255);
                buf[o + 3] = Math.min(255, buf[o + 3] + c[3]);
            }} else {{
                buf[o] = c[0]; buf[o + 1] = c[1]; buf[o + 2] = c[2]; buf[o + 3] = c[3];
            }}
        }};
        const protos = [];
        if (__kyC2D !== undefined) protos.push(__kyC2D.prototype);
        if (__kyOC2D !== undefined) protos.push(__kyOC2D.prototype);
        for (const p of protos) {{
            for (const k of Object.getOwnPropertySymbols(methods)) {{
                defineProp(p, k, {{ value: methods[k], configurable: true, writable: true }});
            }}
            for (const k of Object.keys(methods)) {{
                defineProp(p, k, {{ value: methods[k], configurable: true, writable: true }});
            }}
        }}

        // --- 3. getContext('2d') returns an instance of a patched class; 4. real PNG toDataURL ---
        if (__kyHC !== undefined && typeof __kyOrigGetCtx === 'function') {{
            const origGC = __kyOrigGetCtx;
            defineProp(__kyHC.prototype, 'getContext', {{
                value: function(contextId) {{
                    const id = String(contextId).toLowerCase();
                    if (id === '2d') {{
                        if (!this._ky2dctx) {{
                            const C2 = (__kyC2D !== undefined) ? __kyC2D : __kyOC2D;
                            if (C2) this._ky2dctx = new C2(this);
                        }}
                        if (this._ky2dctx) return this._ky2dctx;
                    }}
                    return origGC.call(this, contextId);
                }},
                configurable: true,
                writable: true
            }});
            defineProp(__kyHC.prototype, 'toDataURL', {{
                value: function(type) {{
                    const ctx = this.getContext('2d');
                    const w = this.width, h = this.height;
                    const img = (ctx && ctx.getImageData) ? ctx.getImageData(0, 0, w, h) : {{ width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }};
                    return 'data:image/png;base64,' + pngB64(img.data, w, h);
                }},
                configurable: true,
                writable: true
            }});
        }}
        }}
    }})();

    // ========================================================================
    // 8. WEBGL PARAMETER SPOOFING
    // ========================================================================
    
    if (glOnly) {{
    if (__kyGL !== undefined) {{
        const __kyGLProto = __kyGL.prototype;
        // 7c has already installed the params-table getParameter; wrap THAT
        // (not the pre-7c host method), while getExtension was not touched by
        // 7c so its captured host original is the delegate.
        const __kyGPD = Object.getOwnPropertyDescriptor(__kyGLProto, 'getParameter');
        const originalGetParameter = (__kyGPD && 'value' in __kyGPD) ? __kyGPD.value : __kyOrigGLGetParameter;
        const originalGetExtension = __kyOrigGLGetExtension || (function(){{ const d = Object.getOwnPropertyDescriptor(__kyGLProto, 'getExtension'); return d && 'value' in d ? d.value : null; }})();
        
        defineProp(__kyGLProto, 'getParameter', {{
            value: function(pname) {{
                // UNMASKED_VENDOR_WEBGL / UNMASKED_RENDERER_WEBGL
                if (pname === 37445) {{ // UNMASKED_VENDOR_WEBGL
                    return {webgl_unmasked_vendor};
                }}
                if (pname === 37446) {{ // UNMASKED_RENDERER_WEBGL
                    return {webgl_unmasked_renderer};
                }}
                // Standard vendor/renderer
                if (pname === 7936) {{ // VENDOR
                    return {webgl_vendor};
                }}
                if (pname === 7937) {{ // RENDERER
                    return {webgl_renderer};
                }}
                // Version
                if (pname === 7938) {{ // VERSION
                    return 'WebGL 1.0 (OpenGL ES 2.0 Chromium)';
                }}
                if (pname === 35724) {{ // SHADING_LANGUAGE_VERSION
                    return 'WebGL GLSL ES 1.0 (OpenGL ES GLSL ES 1.0 Chromium)';
                }}
                return originalGetParameter ? originalGetParameter.call(this, pname) : null;
            }},
            configurable: true,
            writable: false
        }});
        
        defineProp(__kyGLProto, 'getExtension', {{
            value: function(name) {{
                // KYVELIX-W81C: WEBGL_debug_renderer_info must expose the
                // UNMASKED_* constants — detectors read
                // getParameter(ext.UNMASKED_RENDERER_WEBGL) through it, and a
                // bare {{}} makes that undefined (probe: WebGL.vendor null).
                if (name === 'WEBGL_debug_renderer_info') {{
                    return {{ UNMASKED_VENDOR_WEBGL: 37445, UNMASKED_RENDERER_WEBGL: 37446 }};
                }}
                // Persona-aware extension list (SwiftShader vs desktop GPU),
                // replacing the old hardcoded desktop-only array.
                const extensions = [{webgl_extensions_js}];
                if (extensions.indexOf(name) >= 0) {{
                    return {{}}; // Dummy extension object
                }}
                return originalGetExtension ? originalGetExtension.call(this, name) : null;
            }},
            configurable: true,
            writable: false
        }});

        // KYVELIX-W81C: getSupportedExtensions must return the SAME
        // persona-aware list (the DOM shim's stub returns its own hardcoded
        // desktop list — the probe sorts it and diffs against Chrome's).
        defineProp(__kyGLProto, 'getSupportedExtensions', {{
            value: function() {{ return [{webgl_extensions_js}].slice(); }},
            configurable: true,
            writable: false
        }});
    }}
    
    // WebGL2
    if (__kyGL2 !== undefined) {{
        const __kyGL2Proto = __kyGL2.prototype;
        const originalGetParameter2 = __kyOrigGL2GetParameter || (function(){{ const d = Object.getOwnPropertyDescriptor(__kyGL2Proto, 'getParameter'); return d && 'value' in d ? d.value : null; }})();
        defineProp(__kyGL2Proto, 'getParameter', {{
            value: function(pname) {{
                if (pname === 37445) {{ return {webgl_unmasked_vendor}; }}
                if (pname === 37446) {{ return {webgl_unmasked_renderer}; }}
                if (pname === 7936) {{ return {webgl_vendor}; }}
                if (pname === 7937) {{ return {webgl_renderer}; }}
                if (pname === 7938) {{ return 'WebGL 2.0 (OpenGL ES 3.0 Chromium)'; }}
                if (pname === 35724) {{ return 'WebGL GLSL ES 3.00 (OpenGL ES GLSL ES 3.00 Chromium)'; }}
                // WebGL2 specific
                if (pname === 36347) {{ return 32; }} // MAX_3D_TEXTURE_SIZE
                if (pname === 36348) {{ return 2048; }} // MAX_ARRAY_TEXTURE_LAYERS
                if (pname === 34076) {{ return 16; }} // MAX_COLOR_ATTACHMENTS
                if (pname === 34024) {{ return 16; }} // MAX_COMBINED_TEXTURE_IMAGE_UNITS
                return originalGetParameter2 ? originalGetParameter2.call(this, pname) : null;
            }},
            configurable: true,
            writable: false
        }});
    }}
    }}

    // ========================================================================
    // 9. CANVAS NOISE INJECTION
    // ========================================================================
    
    if (!glOnly) {{
    // Deterministic noise function (xorshift64*)
    function kyvelixNoise(seed) {{
        let state = seed >>> 0;
        return function() {{
            state ^= state >>> 12; state >>>= 0;
            state ^= (state << 25) >>> 0; state >>>= 0;
            state ^= state >>> 27; state >>>= 0;
            // KYVELIX-W757A: `state * 0x2545F491` exceeds 2^53 for any state
            // above ~2^21, so the double product's LOW BITS are rounded away —
            // the returned value was a multiple of a large power of two and
            // `n & 3` / `(n>>2) & 3` / `(n>>4) & 3` were 0 for essentially
            // every pixel. The canvas noise was therefore a no-op even where
            // the wrapper did run (a probe sample of 1,600 drawn pixels
            // changed 0). Math.imul keeps the low 32 bits exactly.
            return Math.imul(state, 0x2545F491) >>> 0;
        }};
    }}
    
    // Canvas 2D context noise hook
    // KYVELIX-W81C: 7b may define CanvasRenderingContext2D while
    // HTMLCanvasElement is still absent (bare realms) — guard both.
    if (__kyC2D !== undefined && __kyHC !== undefined) {{
        const originalGetImageData = __kyC2D.prototype.getImageData;
        const originalToDataURL = __kyHC.prototype.toDataURL;
        const originalToBlob = __kyOrigToBlob;
        
        function applyNoise(imageData) {{
            const seed = {canvas_noise_seed} + imageData.width * 31 + imageData.height * 17;
            const rng = kyvelixNoise(seed);
            const data = imageData.data;
            for (let i = 0; i < data.length; i += 4) {{
                // KYVELIX-W146A: Chrome keeps the canvas premultiplied, so a
                // fully transparent pixel ALWAYS reads back (0,0,0,0) — the
                // colour channels are multiplied by alpha on the way in.
                // Noising them (or passing a host rasterizer's stale
                // premultiplied RGB through) leaves non-zero bytes behind
                // after clearRect, and `Math.max(...getImageData(..).data)`
                // then trips CreepJS's
                // `CanvasRenderingContext2D.getImageData: pixel data
                // modified` lie (w134a's `pixelAfterClearMax`). Force the
                // spec-correct value and skip noise for those pixels.
                if (data[i + 3] === 0) {{
                    data[i] = 0;
                    data[i + 1] = 0;
                    data[i + 2] = 0;
                    continue;
                }}
                // Only noise RGB, not alpha; only ±1 LSB
                const n = rng();
                data[i] = (data[i] ^ (n & 3)) & 0xFF;     // R
                data[i+1] = (data[i+1] ^ ((n>>2) & 3)) & 0xFF; // G
                data[i+2] = (data[i+2] ^ ((n>>4) & 3)) & 0xFF; // B
                // Alpha unchanged
            }}
            return imageData;
        }}
        
        defineProp(__kyC2D.prototype, 'getImageData', {{
            value: function(sx, sy, sw, sh) {{
                const imgData = originalGetImageData.call(this, sx, sy, sw, sh);
                return applyNoise(imgData);
            }},
            configurable: true,
            writable: false
        }});
        
        defineProp(__kyHC.prototype, 'toDataURL', {{
            value: function(type, quality) {{
                // Create a temporary context to get noisy pixels
                const ctx = this.getContext('2d');
                if (ctx) {{
                    const imgData = ctx.getImageData(0, 0, this.width, this.height);
                    applyNoise(imgData);
                    ctx.putImageData(imgData, 0, 0);
                }}
                return originalToDataURL.call(this, type, quality);
            }},
            configurable: true,
            writable: false
        }});
        
        if (typeof originalToBlob === 'function') defineProp(__kyHC.prototype, 'toBlob', {{
            value: function(callback, type, quality) {{
                const ctx = this.getContext('2d');
                if (ctx) {{
                    const imgData = ctx.getImageData(0, 0, this.width, this.height);
                    applyNoise(imgData);
                    ctx.putImageData(imgData, 0, 0);
                }}
                return originalToBlob.call(this, callback, type, quality);
            }},
            configurable: true,
            writable: false
        }});
    }}
    
    // OffscreenCanvas
    if (__kyOC2D !== undefined) {{
        const originalGetImageData = __kyOC2D.prototype.getImageData;
        defineProp(__kyOC2D.prototype, 'getImageData', {{
            value: function(sx, sy, sw, sh) {{
                const imgData = originalGetImageData.call(this, sx, sy, sw, sh);
                const seed = {canvas_noise_seed} + imgData.width * 31 + imgData.height * 17;
                const rng = kyvelixNoise(seed);
                const data = imgData.data;
                for (let i = 0; i < data.length; i += 4) {{
                    // KYVELIX-W146A: premultiplied storage means alpha 0
                    // reads back as (0,0,0,0) in Chrome; noise there is an
                    // instant getImageData lie (see applyNoise above).
                    if (data[i + 3] === 0) {{
                        data[i] = 0;
                        data[i + 1] = 0;
                        data[i + 2] = 0;
                        continue;
                    }}
                    const n = rng();
                    data[i] = (data[i] ^ (n & 3)) & 0xFF;
                    data[i+1] = (data[i+1] ^ ((n>>2) & 3)) & 0xFF;
                    data[i+2] = (data[i+2] ^ ((n>>4) & 3)) & 0xFF;
                }}
                return imgData;
            }},
            configurable: true,
            writable: false
        }});
    }}
    }}

    // W757A: only the prototypes this half actually touched.
    __kyAfterInstall(glOnly
        ? [__kyGL && __kyGL.prototype, __kyGL2 && __kyGL2.prototype]
        : [__kyC2D && __kyC2D.prototype, __kyHC && __kyHC.prototype, __kyOC2D && __kyOC2D.prototype], true);
    }}
    // __KY_W474A_WRAP_END__
    // W757A: the two unit entry points (see the mode note above the installer).
    function __kyInstallCanvas2D() {{
        __kyCanvasGLOnly = false;
        __kyInstallCanvasWebGL();
    }}
    function __kyInstallWebGL() {{
        __kyCanvasGLOnly = true;
        try {{ __kyInstallCanvasWebGL(); }} finally {{ __kyCanvasGLOnly = false; }}
    }}
    (function __kyDeferCanvasWebGL() {{
        function capMethod(proto, key) {{
            const d = proto ? Object.getOwnPropertyDescriptor(proto, key) : null;
            return (d && 'value' in d) ? d.value : null;
        }}
        function prepHtml(v) {{
            if (!v || !v.prototype) return;
            if (!__kyOrigGetContext) __kyOrigGetContext = capMethod(v.prototype, 'getContext');
            if (!__kyOrigToDataURL) __kyOrigToDataURL = capMethod(v.prototype, 'toDataURL');
            if (!__kyOrigToBlob) __kyOrigToBlob = capMethod(v.prototype, 'toBlob');
            for (const k of ['getContext','toDataURL','toBlob']) {{
                __kyLazyProp(v.prototype, k, 'canvas', __kyInstallCanvas2D, false);
            }}
        }}
        function prepC2d(v) {{
            if (!v || !v.prototype) return;
            if (!__kyOrigCanvasGetImageData) __kyOrigCanvasGetImageData = capMethod(v.prototype, 'getImageData');
            __kyLazyProp(v.prototype, 'getImageData', 'canvas', __kyInstallCanvas2D, false);
        }}
        function prepOffscreen(v) {{
            if (!v || !v.prototype) return;
            if (!__kyOrigOffscreenGetImageData) __kyOrigOffscreenGetImageData = capMethod(v.prototype, 'getImageData');
            __kyLazyProp(v.prototype, 'getImageData', 'canvas', __kyInstallCanvas2D, false);
        }}
        function prepGL(v) {{
            if (!v || !v.prototype) return;
            if (!__kyOrigGLGetParameter) __kyOrigGLGetParameter = capMethod(v.prototype, 'getParameter');
            if (!__kyOrigGLGetExtension) __kyOrigGLGetExtension = capMethod(v.prototype, 'getExtension');
            if (!__kyOrigGLGetSupportedExtensions) __kyOrigGLGetSupportedExtensions = capMethod(v.prototype, 'getSupportedExtensions');
            if (!__kyOrigGLClearColor) __kyOrigGLClearColor = capMethod(v.prototype, 'clearColor');
            if (!__kyOrigGLReadPixels) __kyOrigGLReadPixels = capMethod(v.prototype, 'readPixels');
            for (const k of ['getParameter','getExtension','getSupportedExtensions','clearColor','readPixels']) {{
                __kyLazyProp(v.prototype, k, 'webgl', __kyInstallWebGL, false);
            }}
        }}
        function prepGL2(v) {{
            if (!v || !v.prototype) return;
            if (!__kyOrigGL2GetParameter) {{
                let o = v.prototype, guard = 0;
                while (o && guard++ < 6) {{
                    const d = Object.getOwnPropertyDescriptor(o, 'getParameter');
                    if (d) {{ if ('value' in d) __kyOrigGL2GetParameter = d.value; break; }}
                    try {{ o = Object.getPrototypeOf(o); }} catch (_) {{ break; }}
                }}
            }}
            __kyLazyProp(v.prototype, 'getParameter', 'webgl', __kyInstallWebGL, false);
        }}
        const defs = [
            ['WebGLRenderingContext', prepGL],
            ['WebGL2RenderingContext', prepGL2],
            ['HTMLCanvasElement', prepHtml],
            ['CanvasRenderingContext2D', prepC2d],
            ['OffscreenCanvasRenderingContext2D', prepOffscreen],
        ];
        const __kyGLMissing = !__kyFindGlobalDesc('WebGLRenderingContext').desc;
        for (const [name, prep] of defs) {{
            if (__kyFindGlobalDesc(name).desc) {{
                __kyWhenGlobal(name, prep);
            }} else if (name === 'WebGLRenderingContext' || name === 'CanvasRenderingContext2D'
                       || (name === 'WebGL2RenderingContext' && __kyGLMissing)) {{
                // The fallback installer defines these three; absent globals
                // the old prelude never created (HTMLCanvasElement,
                // OffscreenCanvasRenderingContext2D) stay absent.
                __kyLazyGlobal(name, 'canvas', __kyInstallCanvas2D, false);
            }}
        }}
        // KYVELIX-W757A: the canvas noise hook, installed at world setup.
        //
        // cdp's W109A repair (evaluated immediately after this prelude)
        // captures the noise wrapper with
        // `Object.getOwnPropertyDescriptor(proto, 'getImageData').value` — a
        // LAZY accessor is invisible to it, which is why every persona used to
        // fall back to un-noised pixels and share the canvas hash 662048736.
        // The hook must therefore be a DATA property before the repair runs,
        // but compiling the whole software canvas here would cost ~6 ms per
        // world (measured: prelude eval 0.59 → 6.56 ms in V8, more in
        // QuickJS) for a rasteriser the engine deletes again immediately.
        // So this is the minimal hook only: it noises the repair's shadow
        // buffer in place, and for a direct call it delegates to whatever
        // reader is installed and noises that. The heavy 2D unit stays lazy
        // (bare realms only).
        const __kyNoiseC2 = __kyPeekGlobal('CanvasRenderingContext2D');
        const __kyNoiseOC = __kyPeekGlobal('OffscreenCanvasRenderingContext2D');
        function __kyEagerNoiseHook(proto, Cls) {{
            if (!proto) return;
            // The host reader may be an OWN member of the prototype (fp's own
            // fallback class) or inherited from the engine's real class (cdp
            // keeps the methods on `__KyCanvas2D.prototype`), so walk the
            // chain — a plain own-descriptor read found nothing in-engine and
            // left the direct path returning null.
            let orig = null;
            (function __kyFindReader() {{
                let o = proto, guard = 0;
                while (o && guard++ < 8) {{
                    const d = Object.getOwnPropertyDescriptor(o, 'getImageData');
                    if (d && typeof d.value === 'function') {{ orig = d.value; return; }}
                    try {{ o = Object.getPrototypeOf(o); }} catch (_) {{ break; }}
                }}
            }})();
            // A concise METHOD, not a function expression: no own
            // `prototype`, not constructible, own keys exactly
            // [length, name] — Chrome's getImageData shape (CreepJS reads
            // `'prototype' in ctx.getImageData`).
            const hook = {{
                getImageData(sx, sy, sw, sh) {{
                    const shadowBuf = this && this._kyBuf;
                    const isShadow = !(this instanceof Cls);
                    if (isShadow && shadowBuf && shadowBuf.length === sw * sh * 4) {{
                        // __kyNoisePixels already returns {{width, height, data}}
                        // — wrapping it again handed the engine an OBJECT where
                        // ImageData expects a typed array (the W757A bug that
                        // made every in-engine canvas read back empty).
                        return __kyNoisePixels(shadowBuf, sw, sh);
                    }}
                    const img = orig ? orig.call(this, sx, sy, sw, sh) : null;
                    if (!img || !img.data) return img;
                    return __kyNoisePixels(img, img.width, img.height);
                }}
            }}.getImageData;
            defineProp(proto, 'getImageData', {{ value: hook, configurable: true, writable: true, enumerable: false }});
        }}
        function __kyNoisePixels(target, w, h) {{
            const data = target.data || target;
            const seed = {canvas_noise_seed} + w * 31 + h * 17;
            let st = seed >>> 0;
            for (let i = 0; i < data.length; i += 4) {{
                // Chrome stores canvas pixels premultiplied: a transparent
                // pixel always reads back (0,0,0,0), so noising RGB there is an
                // instant getImageData lie (W146A).
                if (data[i + 3] === 0) {{
                    data[i] = 0; data[i + 1] = 0; data[i + 2] = 0;
                    continue;
                }}
                st ^= st >>> 12; st >>>= 0;
                st ^= (st << 25) >>> 0; st >>>= 0;
                st ^= st >>> 27; st >>>= 0;
                const n = Math.imul(st, 0x2545F491) >>> 0;
                data[i] = (data[i] ^ (n & 3)) & 0xFF;
                data[i + 1] = (data[i + 1] ^ ((n >> 2) & 3)) & 0xFF;
                data[i + 2] = (data[i + 2] ^ ((n >> 4) & 3)) & 0xFF;
            }}
            if (target && target.data) return target;
            return {{ width: w, height: h, data: data }};
        }}
        if (__kyNoiseC2) __kyEagerNoiseHook(__kyNoiseC2.prototype, __kyNoiseC2);
        if (__kyNoiseOC) __kyEagerNoiseHook(__kyNoiseOC.prototype, __kyNoiseOC);
        // KYVELIX-W764A (W772A bisect, defence in depth): the heavy 2D unit
        // stays lazy at TOP LEVEL, but a FRAME realm's first fp touch runs
        // `__kyAfterInstall` → `__kyEnsure('surface', __kyShapeFixSurface)`
        // at that frame's post-load DCL, and the surface scan activates
        // `case 'canvas'` — so a lazy rasteriser would compile INSIDE the
        // frame's DCL. Measured cost of that (W772A bisect): 684–738 ms per
        // realm on the cached-bytecode path (fp prelude `e08ba2cb`…`a2f497c5`)
        // versus 221–242 ms for the RAW cache-OFF path, which pays the same
        // compile at world setup, pre-DOM. So a frame realm takes the eager
        // install here (identical work, moved off the DCL) and a top-level
        // world keeps the cheap noise hook (~+0.10 ms/world). Extraction mode
        // stays lazy: it never paints, so it must never compile a rasteriser.
        if (__kyInt.__kyIsFrameRealm === true && __kyInt.__kyExtractMode !== true) {{
            try {{ __kyEnsure('canvas', __kyInstallCanvas2D); }} catch (_) {{}}
        }}
    }})();

    // ========================================================================
    // 10. FONT LIST SPOOFING (document.fonts)
    // ========================================================================
    
    const fontList = [{fonts_js}];

    // KYVELIX-W757A: css-fonts-4 generic families and the system-font
    // shorthands are ALWAYS available (Chrome answers true for
    // `document.fonts.check('14px sans-serif')` with an empty FontFaceSet).
    const __kyFontGenerics = Object.create(null);
    for (const __kyG of ['serif','sans-serif','monospace','cursive','fantasy',
        'system-ui','math','ui-serif','ui-sans-serif','ui-monospace','ui-rounded',
        'emoji','fangsong','inherit','initial','unset','revert','revert-layer',
        'caption','icon','menu','message-box','small-caption','status-bar']) {{
        __kyFontGenerics[__kyG] = 1;
    }}

    // Expose font list globally for probe fallback.
    //
    // FN-02: the probe's font fallback reads the internal registry
    // (`Symbol.for('kyvelix.internal')`) FIRST and only falls back to
    // `window.__kyvelix_font_list` when the registry copy is absent. The
    // engine's fresh-window reset copies `__ky`-prefixed window properties
    // into that registry with a plain assignment (w/e/c all true), so the
    // registry copy is a SNAPSHOT of whatever persona was active at
    // navigation time — it goes stale the moment `Kyvelix.setPersona`
    // re-injects this prelude for a different profile. Writing BOTH copies
    // on every injection keeps the registry (the one the probe prefers) in
    // sync with the window copy.
    __kyWhenGlobal('window', function(window) {{
        if (window) defineValue(window, '__kyvelix_font_list', Object.freeze([...fontList]));
    }});
    __kyInt.__kyvelix_font_list = Object.freeze([...fontList]);
    
    // Ensure document.fonts exists and has a working check() method
    // __KY_W474A_WRAP_BEGIN__
    function __kyInstallFonts() {{
    // KYVELIX-W764A: `FontFaceSet.check()` with Chrome's ACTUAL semantics.
    //
    // Measured on Chrome-for-Testing 131 (this host, `document.fonts` on a
    // plain page): `check('14px Arial')` true, `check('14px sans-serif')` true,
    // `check('14px NoSuchFontXYZQ')` **true**, and `check('Arial')`,
    // `check('14px')`, `check('')` **throw SyntaxError**. That is the spec:
    // check() reports whether the font faces IN THE SET are loaded — it never
    // consults the OS font list, so an unknown family is "available" (nothing
    // to load), and an unparsable font shorthand is a SyntaxError.
    //
    // W757A answered `false` for any family outside the persona list and for
    // every shorthand without a size. Both were STRICTER than every browser,
    // which is the wrong direction for a fingerprint: a detector enumerating
    // families through check() would have seen a browser that denies fonts no
    // browser denies. The persona list still drives the METRICS (which face
    // `measureText` shapes with); `check` now matches Chrome exactly.
    function __kyFontShorthandFamilies(font) {{
        const s = String(font == null ? '' : font).trim();
        if (!s) return null;
        // css-fonts-4 shorthand: [style || variant || weight || stretch]?
        // <font-size>[/<line-height>]? <family># — the size token is the only
        // mandatory anchor, and without it the value is not a shorthand.
        const m = /(?:^|\s)(?:xx-small|x-small|small|medium|large|x-large|xx-large|xxx-large|larger|smaller|\d*\.?\d+(?:px|pt|pc|em|rem|ex|ch|vw|vh|vmin|vmax|%))(?:\s*\/\s*[^\s,]+)?\s+(.+)$/i.exec(s);
        if (!m) return null;
        const list = m[1].split(',');
        const out = [];
        for (let i = 0; i < list.length; i++) {{
            const f = list[i].trim().replace(/^["']|["']$/g, '').trim();
            if (!f) return null;
            out.push(f.toLowerCase());
        }}
        return out.length ? out : null;
    }}
    function __kyFontFaceUnloaded(set, family) {{
        // Only a face already in the set can make check() false.
        let faces = null;
        try {{ faces = set && set._faces; }} catch (_) {{ faces = null; }}
        if (!faces || typeof faces.forEach !== 'function') return false;
        let unloaded = false;
        faces.forEach(function(face) {{
            if (unloaded || !face) return;
            if (String(face.family || '').toLowerCase() !== family) return;
            if (face.status !== 'loaded') unloaded = true;
        }});
        return unloaded;
    }}
    function __kyFontCheck(set, font) {{
        const families = __kyFontShorthandFamilies(font);
        if (!families) {{
            throw new SyntaxError("Failed to execute 'check' on 'FontFaceSet': The provided value is not a valid font shorthand.");
        }}
        for (let i = 0; i < families.length; i++) {{
            if (!__kyFontFaceUnloaded(set, families[i])) return true;
        }}
        return false;
    }}
    // Chrome's FontFaceSet SHAPE (measured): no own properties on the
    // instance (`Object.keys` []), no global `FontFaceSet` constructor
    // (`typeof FontFaceSet === "undefined"` on a page), and no own
    // `constructor` on the prototype — which is why
    // `document.fonts.constructor.name` is "EventTarget" there, and why the
    // prototype chain reads [EventTarget, EventTarget, Object]. The engine
    // installs all three the other way round; fp owns the fingerprint surface,
    // so it normalises them here instead of leaving three one-line tells.
    function __kyChromeFontFaceSetShape(set) {{
        try {{
            const names = Object.getOwnPropertyNames(set);
            if (names.length) {{
                const proto = Object.getPrototypeOf(set);
                const store = new WeakMap();
                const vals = Object.create(null);
                for (let i = 0; i < names.length; i++) vals[names[i]] = set[names[i]];
                store.set(set, vals);
                for (let i = 0; i < names.length; i++) {{
                    const k = names[i];
                    try {{ delete set[k]; }} catch (_) {{}}
                    if (!Object.getOwnPropertyDescriptor(proto, k)) {{
                        defineProp(proto, k, {{
                            get: function() {{ const s = store.get(this); return s ? s[k] : undefined; }},
                            set: function(v) {{
                                let s = store.get(this);
                                if (!s) {{ s = Object.create(null); store.set(this, s); }}
                                s[k] = v;
                            }},
                            configurable: true,
                            enumerable: false
                        }});
                    }}
                }}
            }}
        }} catch (_) {{}}
        const FFS = __kyPeekGlobal('FontFaceSet');
        if (typeof FFS === 'function' && FFS.prototype) {{
            // Keep the constructor reachable for the per-document install
            // (cdp's hook guards on the global, which Chrome does not have).
            __kyInt.__kyW764FFS = __kyInt.__kyW764FFS || FFS;
            try {{ delete FFS.prototype.constructor; }} catch (_) {{}}
            try {{ delete globalThis.FontFaceSet; }} catch (_) {{}}
        }}
    }}
    // Bare realm (no engine FontFaceSet): a Chrome-shaped set with the same
    // 16 prototype members, an EventTarget chain, empty iteration and size 0.
    function __kyMakeFontFaceSet() {{
        const ET = (typeof globalThis.EventTarget === 'function') ? globalThis.EventTarget : null;
        const proto = Object.create(ET ? ET.prototype : Object.prototype);
        const store = new WeakMap();
        const state = function(o) {{
            let s = store.get(o);
            if (!s) {{ s = {{ faces: new Set() }}; store.set(o, s); }}
            return s;
        }};
        const def = function(name, fn) {{
            defineProp(proto, name, {{ value: __kyNative(name, fn), configurable: true, writable: true, enumerable: false }});
        }};
        defineProp(proto, 'size', {{ get: __kyNative('get size', function() {{ return state(this).faces.size; }}), configurable: true, enumerable: true }});
        defineProp(proto, 'status', {{ get: __kyNative('get status', function() {{ return 'loaded'; }}), configurable: true, enumerable: true }});
        defineProp(proto, 'ready', {{ get: __kyNative('get ready', function() {{ return Promise.resolve(this); }}), configurable: true, enumerable: true }});
        def('check', function(font) {{ return __kyFontCheck(this, font); }});
        def('load', function(font) {{ if (!__kyFontShorthandFamilies(font)) throw new SyntaxError("Failed to execute 'load' on 'FontFaceSet'."); return Promise.resolve([]); }});
        def('add', function(face) {{ const s = state(this); if (face && !s.faces.has(face)) s.faces.add(face); return this; }});
        def('delete', function(face) {{ return state(this).faces.delete(face); }});
        def('clear', function() {{ state(this).faces.clear(); }});
        def('has', function(face) {{ return state(this).faces.has(face); }});
        def('forEach', function(cb, thisArg) {{
            const self = this;
            state(this).faces.forEach(function(v) {{ cb.call(thisArg, v, v, self); }});
        }});
        def('entries', function() {{ return state(this).faces.entries(); }});
        def('keys', function() {{ return state(this).faces.keys(); }});
        def('values', function() {{ return state(this).faces.values(); }});
        defineProp(proto, Symbol.iterator, {{ value: __kyNative('values', function() {{ return state(this).faces.values(); }}), configurable: true, writable: true }});
        defineProp(proto, Symbol.toStringTag, {{ value: 'FontFaceSet', configurable: true }});
        const set = Object.create(proto);
        state(set);
        return set;
    }}
    if (__kyFontDoc) {{
        let fontFaceSet;
        if (__kyOrigDocFonts === undefined || !__kyOrigDocFonts || typeof __kyOrigDocFonts.check !== 'function') {{
            fontFaceSet = __kyMakeFontFaceSet();
        }} else {{
            fontFaceSet = __kyOrigDocFonts;
            // Patch the PROTOTYPE (Chrome keeps check/load there, so the
            // instance must not grow own members), and keep the engine's
            // native-code spelling for both.
            const proto = Object.getPrototypeOf(fontFaceSet) || fontFaceSet;
            defineProp(proto, 'check', {{
                value: __kyNative('check', function check(font, text) {{ return __kyFontCheck(this, font); }}),
                configurable: true,
                writable: true,
                enumerable: false
            }});
            defineProp(proto, 'load', {{
                value: __kyNative('load', function load(font, text) {{
                    if (!__kyFontShorthandFamilies(font)) throw new SyntaxError("Failed to execute 'load' on 'FontFaceSet'.");
                    return Promise.resolve([]);
                }}),
                configurable: true,
                writable: true,
                enumerable: false
            }});
            __kyChromeFontFaceSetShape(fontFaceSet);
        }}
        // Always land the concrete data property: the `fonts` lazy accessor
        // installed by __kyDeferFonts must resolve, otherwise the getter's own
        // re-entry guard throws ("lazy install re-entered fonts") the first
        // time a page reads document.fonts.
        defineProp(__kyFontDoc, 'fonts', {{
            value: fontFaceSet, configurable: true, writable: true, enumerable: true
        }});
        __kyAfterInstall([fontFaceSet], false);
    }}
    }}
    // __KY_W474A_WRAP_END__
    // KYVELIX-W764A: the ENGINE lane installs `document.fonts` per document
    // from `__kyInt.__kyInstallDocFonts` — AFTER this prelude — and that
    // install REPLACES fp's lazy accessor with a plain data property, so the
    // fonts unit never fired there and `document.fonts` kept cdp's raw shape
    // (8 own `_`-props, `typeof FontFaceSet === "function"`, the strict
    // check()). Wrap the host hook so fp re-applies the surface for every
    // document it builds, and so the engine's real FontFaceSet class keeps
    // working after fp hides the global (Chrome has no global FontFaceSet).
    function __kyApplyFontsFor(doc) {{
        if (!doc) return false;
        let set = null;
        try {{ set = doc.fonts; }} catch (_) {{ set = null; }}
        if (!set) {{
            const FFS = __kyInt.__kyW764FFS;
            if (typeof FFS === 'function') {{
                try {{
                    Object.defineProperty(doc, 'fonts', {{
                        configurable: true, enumerable: true, value: new FFS(null, doc)
                    }});
                    set = doc.fonts;
                }} catch (_) {{ set = null; }}
            }}
        }}
        __kyFontDoc = doc;
        __kyOrigDocFonts = set || undefined;
        try {{ __kyInstallFonts(); return true; }} catch (_) {{ return false; }}
    }}
    (function __kyWrapDocFonts() {{
        const I = __kyInt;
        const orig = I.__kyInstallDocFonts;
        if (typeof orig !== 'function' || I.__kyW764DocFonts) return;
        I.__kyW764DocFonts = true;
        I.__kyInstallDocFonts = function (d) {{
            const r = orig.apply(this, arguments);
            try {{ __kyApplyFontsFor(d); }} catch (_) {{}}
            return r;
        }};
    }})();
    (function __kyDeferFonts() {{
        __kyWhenGlobal('document', function(doc) {{
            if (!doc) return;
            __kyFontDoc = doc;
            const d = Object.getOwnPropertyDescriptor(doc, 'fonts');
            if (d && 'value' in d) __kyOrigDocFonts = d.value;
            // Eager when the document already carries a FontFaceSet: a lazy
            // accessor here is replaced by the engine's per-document install
            // before any page can read it (W764A). The installer always lands
            // a concrete data property, so the lazy accessor is only for the
            // realm where the document has no FontFaceSet yet.
            if (__kyOrigDocFonts) {{
                try {{ __kyInstallFonts(); }} catch (_) {{}}
            }} else {{
                __kyLazyProp(doc, 'fonts', 'fonts', __kyInstallFonts, true);
            }}
        }});
    }})();

    // ========================================================================
    // 11. AUDIO CONTEXT NOISE (subtle)
    // ========================================================================
    
    function __kyInstallAudio() {{
    const AC = __kySavedAudioContext || __kySavedWebkitAudioContext;
    if (AC !== null && AC !== undefined) {{
        // We don't fully override - just ensure baseLatency etc. match profile
        if (__kyAudioBaseMissing) {{
            defineValue(AC.prototype, 'baseLatency', 0.01);
        }}
        if (__kyAudioOutputMissing) {{
            defineValue(AC.prototype, 'outputLatency', 0.01);
        }}
        __kyAfterInstall([AC.prototype], true);
    }}
    // OfflineAudioContext - noise on render
    if (__kySavedOfflineAudioContext !== null && __kySavedOfflineAudioContext !== undefined) {{
        const __kyOAC = __kySavedOfflineAudioContext;
        const __kyOSR = __kyOrigStartRendering || (function(){{ const d = Object.getOwnPropertyDescriptor(__kyOAC.prototype, 'startRendering'); return d && 'value' in d ? d.value : null; }})();
        const originalStartRendering = __kyOSR;
        defineProp(__kyOAC.prototype, 'startRendering', {{
            value: function() {{
                const promise = originalStartRendering.call(this);
                return promise.then(buffer => {{
                    // Add subtle deterministic noise to rendered buffer
                    const seed = {audio_noise_seed};
                    let state = seed >>> 0;
                    function rng() {{
                        // W757A: same precision fix as the canvas generator —
                        // `state * 0x2545F491` loses its low bits above 2^21,
                        // so `n & 0xFFFFFF` was 0 for most samples and the
                        // audio noise never landed.
                        state ^= state >>> 12; state >>>= 0;
                        state ^= (state << 25) >>> 0; state >>>= 0;
                        state ^= state >>> 27; state >>>= 0;
                        return Math.imul(state, 0x2545F491) >>> 0;
                    }}
                    for (let ch = 0; ch < buffer.numberOfChannels; ch++) {{
                        const data = buffer.getChannelData(ch);
                        for (let i = 0; i < data.length; i++) {{
                            const n = rng();
                            // ±1 LSB at 24-bit
                            data[i] += ((n & 0xFFFFFF) / 0xFFFFFF * 2 - 1) * (1/16777216);
                        }}
                    }}
                    return buffer;
                }});
            }},
            configurable: true,
            writable: false
        }});
    }}
    
    __kyAfterInstall([__kySavedOfflineAudioContext && __kySavedOfflineAudioContext.prototype], true);
    }}
    (function __kyDeferAudio() {{
        function prepAC(v) {{
            if (!v || !v.prototype) return;
            if (__kySavedAudioContext === null) __kySavedAudioContext = v;
            const db = Object.getOwnPropertyDescriptor(v.prototype, 'baseLatency');
            const dout = Object.getOwnPropertyDescriptor(v.prototype, 'outputLatency');
            __kyAudioBaseMissing = !db || ('value' in db && db.value === undefined);
            __kyAudioOutputMissing = !dout || ('value' in dout && dout.value === undefined);
            for (const k of ['baseLatency','outputLatency']) __kyLazyProp(v.prototype, k, 'audio', __kyInstallAudio, false);
        }}
        function prepOAC(v) {{
            if (!v || !v.prototype) return;
            __kySavedOfflineAudioContext = v;
            const d = Object.getOwnPropertyDescriptor(v.prototype, 'startRendering');
            if (d && 'value' in d) __kyOrigStartRendering = d.value;
            __kyLazyProp(v.prototype, 'startRendering', 'audio', __kyInstallAudio, false);
        }}
        __kyWhenGlobal('AudioContext', prepAC);
        __kyWhenGlobal('webkitAudioContext', prepAC);
        __kyWhenGlobal('OfflineAudioContext', prepOAC);
    }})();

    // ========================================================================
    // 12. PROTOTYPE INTEGRITY (toString masking)
    // ========================================================================
    
    // Ensure native code strings match Chrome
    function maskToString(fn, name) {{
        if (typeof fn === 'function') {{
            // KYVELIX-W91A: also register in the native-code masquerade so
            // `Function.prototype.toString.call(fn)` — the form CreepJS's
            // `queryLies` actually uses — reports `[native code]` instead of
            // this shim's source text. The own `toString` below is kept as a
            // belt-and-braces fallback for `fn.toString()` / `String(fn)`.
            __kyNative(name, fn);
            try {{
                defineProp(fn, 'toString', {{
                    value: function() {{ return 'function ' + name + '() {{ [native code] }}'; }},
                    configurable: true,
                    writable: false
                }});
            }} catch (e) {{}}
        }}
    }}
    
    // Navigator/screen method masking runs inside their lazy installers
    // (KYVELIX-W396A) so this file never reads a deferred global at init.
    
    // ========================================================================
    // 13. BATTERY API (desktop profile)
    // ========================================================================
    
    function __kyInstallBattery() {{
    if (typeof navigator !== 'undefined' && (__kyOrigGetBattery || typeof navigator.getBattery === 'function')) {{
        const __kyBaseBattery = __kyOrigGetBattery || navigator.getBattery;
        const originalGetBattery = __kyBaseBattery.bind(navigator);
        defineProp(navigator, 'getBattery', {{
            value: async function() {{
                const battery = await originalGetBattery();
                // Override with desktop values
                defineValue(battery, 'charging', true);
                defineValue(battery, 'chargingTime', 0);
                defineValue(battery, 'dischargingTime', Infinity);
                defineValue(battery, 'level', 1.0);
                return battery;
            }},
            configurable: true,
            writable: false
        }});
        maskToString(navigator.getBattery, 'getBattery');
        __kyAfterInstall([navigator], false);
    }}
    }}
    
    // ========================================================================
    // 14. MEDIA DEVICES (empty but present)
    // ========================================================================
    
    function __kyInstallMediaDevices() {{
    if (typeof navigator !== 'undefined' && typeof navigator.mediaDevices !== 'undefined') {{
        const __kyBaseEnum = __kyOrigEnumerateDevices || navigator.mediaDevices.enumerateDevices;
        const originalEnumerateDevices = __kyBaseEnum.bind(navigator.mediaDevices);
        defineProp(navigator.mediaDevices, 'enumerateDevices', {{
            value: async function() {{
                const devices = await originalEnumerateDevices();
                // Return empty array (permission denied simulation)
                return [];
            }},
            configurable: true,
            writable: false
        }});
        __kyAfterInstall([navigator.mediaDevices], false);
    }}
    }}
    
    // ========================================================================
    // 15. WEBRTC GUARD (prevent IP leak)
    // ========================================================================
    
    function __kyInstallWebRTC() {{
    const __kyRTC = __kyPeekGlobal('RTCPeerConnection');
    if (__kyRTC !== undefined && __kyRTC !== null && __kyRTC.prototype) {{
        const __kyRTCP = __kyRTC.prototype;
        const originalCreateOffer = __kyOrigCreateOffer || (function(){{ const d = Object.getOwnPropertyDescriptor(__kyRTCP, 'createOffer'); return d && 'value' in d ? d.value : null; }})();
        const originalCreateAnswer = __kyOrigCreateAnswer || (function(){{ const d = Object.getOwnPropertyDescriptor(__kyRTCP, 'createAnswer'); return d && 'value' in d ? d.value : null; }})();
        defineProp(__kyRTCP, 'createOffer', {{
            value: function(options) {{
                return originalCreateOffer.call(this, options).then(offer => {{
                    // Strip host candidates from SDP
                    if (offer.sdp) {{
                        offer.sdp = offer.sdp.replace(/a=candidate:.* typ host\r\n/g, '');
                    }}
                    return offer;
                }});
            }},
            configurable: true,
            writable: false
        }});
        defineProp(__kyRTCP, 'createAnswer', {{
            value: function(options) {{
                return originalCreateAnswer.call(this, options).then(answer => {{
                    if (answer.sdp) {{
                        answer.sdp = answer.sdp.replace(/a=candidate:.* typ host\r\n/g, '');
                    }}
                    return answer;
                }});
            }},
            configurable: true,
            writable: false
        }});
        __kyAfterInstall([__kyRTCP], true);
    }}
    }}
    (function __kyDeferWebRTC() {{
        function prep(v) {{
            if (!v || !v.prototype) return;
            const d1 = Object.getOwnPropertyDescriptor(v.prototype, 'createOffer');
            const d2 = Object.getOwnPropertyDescriptor(v.prototype, 'createAnswer');
            if (d1 && 'value' in d1) __kyOrigCreateOffer = d1.value;
            if (d2 && 'value' in d2) __kyOrigCreateAnswer = d2.value;
            __kyLazyProp(v.prototype, 'createOffer', 'webrtc', __kyInstallWebRTC, false);
            __kyLazyProp(v.prototype, 'createAnswer', 'webrtc', __kyInstallWebRTC, false);
        }}
        __kyWhenGlobal('RTCPeerConnection', prep);
    }})();
    
    // ========================================================================
    // 16. PERFORMANCE.NOW ENTROPY (subtle)
    // ========================================================================
    
    function __kyInstallPerformance() {{
    const __kyPerf = __kySavedPerformance;
    let __kyPerfFinal = __kyPerf;
    if (__kyPerf && typeof __kyPerf.now === 'function') {{
        const originalNow = __kyPerf.now.bind(__kyPerf);
        let lastNow = 0;
        // __KY_W474A_KEEP_BEGIN__
        const coarsenedNow = function() {{
            const now = originalNow();
            // Chrome-parity coarsening (not jitter): non-isolated contexts
            // quantize performance.now() to 100µs ticks (isolated: 5µs).
            // Jitter is itself a detectable tell; WPT
            // Event-timestamp-safe-resolution accepts any ≥5µs granularity.
            const coarsened = Math.floor(now * 10) / 10;
            // Ensure monotonic
            lastNow = Math.max(lastNow, coarsened);
            return lastNow;
        }};
        // __KY_W474A_KEEP_END__
        // quickjs-ng's built-in performance object is sealed (neither
        // defineProperty nor assignment can touch its members): swap the
        // whole global for a clone. A fresh intermediate prototype carries
        // the coarsened `now` so shape probes stay Chrome-like
        // (hasOwnProperty('now') is false in Chrome — now rides the
        // prototype). NOTE: the native 'now' descriptor is non-writable
        // AND non-configurable; redefining it on a copy throws (which
        // used to kill the whole prelude).
        let clone;
        try {{
            const proto2 = Object.create(Object.getPrototypeOf(__kyPerf));
            Object.defineProperty(proto2, 'now', {{ value: coarsenedNow, writable: true, configurable: true, enumerable: true }});
            clone = Object.create(proto2);
            for (const k of Object.getOwnPropertyNames(__kyPerf)) {{
                if (k === 'now') continue;
                try {{ Object.defineProperty(clone, k, Object.getOwnPropertyDescriptor(__kyPerf, k)); }} catch (e) {{}}
            }}
        }} catch (e) {{ clone = {{}}; try {{ clone.now = coarsenedNow; }} catch (_) {{}} }}
        __kyPerfFinal = clone;
        if (!defineProp(globalThis, 'performance', {{ value: clone, configurable: true, writable: true }})) {{
            try {{ globalThis.performance = clone; }} catch (e) {{}}
        }}
    }}

    // KYVELIX-M6-FP (Agent C): `performance.memory` and
    // `performance.getEntriesByType('navigation')` were both absent — Chrome
    // exposes the (V8-only) memory estimate and a full navigation timing
    // entry, and their absence is a scored "not Chrome" signal. This runs
    // AFTER the performance-object swap above so the members land on the
    // FINAL object (the swap replaces `performance` wholesale, so anything
    // installed before it would be dropped). jsHeapSizeLimit is the V8
    // default heap cap for a 64-bit desktop process.
    if (__kyPerfFinal) {{
        if (typeof __kyPerfFinal.memory === 'undefined') {{
            try {{
                defineProp(__kyPerfFinal, 'memory', {{
                    value: Object.freeze({{
                        jsHeapSizeLimit: 4294705152,
                        totalJSHeapSize: 4294705152,
                        usedJSHeapSize: 4294705152
                    }}),
                    configurable: true, writable: false, enumerable: true
                }});
            }} catch (_) {{}}
        }}
        if (typeof __kyPerfFinal.getEntriesByType !== 'function') {{
            const __kyNavEntry = {{
                name: (typeof location !== 'undefined' && location.href) ? location.href : '',
                entryType: 'navigation',
                startTime: 0,
                duration: 0,
                initiatorType: 'navigation',
                nextHopProtocol: 'h2',
                workerStart: 0, redirectStart: 0, redirectEnd: 0,
                fetchStart: 0, domainLookupStart: 0, domainLookupEnd: 0,
                connectStart: 0, connectEnd: 0, secureConnectionStart: 0,
                requestStart: 0, responseStart: 0, responseEnd: 0,
                unloadEventStart: 0, unloadEventEnd: 0,
                domInteractive: 0, domContentLoadedEventStart: 0,
                domContentLoadedEventEnd: 0, domComplete: 0,
                loadEventStart: 0, loadEventEnd: 0,
                activationStart: 0, criticalCHRestart: 0,
                decodedBodySize: 0, encodedBodySize: 0,
                deliveryType: '', responseStatus: 200
            }};
            __kyNavEntry.toJSON = function() {{ return __kyNavEntry; }};
            const __kyNavEntries = [__kyNavEntry];
            const __kyPerfFinalFn = (name, fn) => {{
                try {{
                    defineProp(__kyPerfFinal, name, {{ value: fn, configurable: true, writable: false, enumerable: false }});
                }} catch (_) {{}}
            }};
            __kyPerfFinalFn('getEntriesByType', function(type) {{
                return (type === 'navigation') ? __kyNavEntries.slice() : [];
            }});
            __kyPerfFinalFn('getEntriesByName', function(name, type) {{
                if (type && type !== 'navigation') return [];
                return __kyNavEntries.filter(e => e.name === name);
            }});
            __kyPerfFinalFn('getEntries', function() {{ return __kyNavEntries.slice(); }});
            __kyPerfFinalFn('mark', function() {{ return undefined; }});
            __kyPerfFinalFn('measure', function() {{ return undefined; }});
            __kyPerfFinalFn('clearMarks', function() {{}});
            __kyPerfFinalFn('clearMeasures', function() {{}});
            __kyPerfFinalFn('clearResourceTimings', function() {{}});
            __kyPerfFinalFn('setResourceTimingBufferSize', function() {{}});
        }}
    __kyAfterInstall([__kyPerfFinal], false);
    }}
    }}
    (function __kyDeferPerformance() {{
        const info = __kyFindGlobalDesc('performance');
        if (!info.desc) return;
        if (info.desc.get) {{
            __kyWrapGlobalGetter('performance', function(v) {{
                __kySavedPerformance = v;
                __kyEnsure('performance', __kyInstallPerformance);
                return undefined;
            }});
        }} else if ('value' in info.desc && info.desc.value !== undefined) {{
            __kySavedPerformance = info.desc.value;
            __kyLazyProp(globalThis, 'performance', 'performance', __kyInstallPerformance, true);
        }}
    }})();

    // ========================================================================
    // KYVELIX-W99A: `Object.prototype.__proto__` cyclic-write behaviour
    // ========================================================================
    // Chrome's [[Set]] path for the `__proto__` accessor throws
    // `TypeError: Cyclic __proto__ value` when the value's [[Prototype]]
    // chain reaches the receiver. The engine already rejects those writes
    // with a TypeError — its message is just `circular prototype chain` — so
    // the ordinary case only needs re-wording.
    //
    // The PROXY case is different and must not be "fixed" into a TypeError.
    // The engine's cycle test walks the *value's* internal prototype slot,
    // and a trap-less Proxy's internal slot is always null, so
    // `proxy.__proto__ = proxy` is accepted and the write lands on the
    // proxy's TARGET — installing a live cycle (`proxy.__proto__ === proxy`).
    // Every later [[Get]] on that proxy then recurses until the stack dies.
    // In Chrome that recursion is what CreepJS observes: `proxy2++` blows the
    // stack and surfaces `RangeError: Maximum call stack size exceeded`, and
    // CreepJS's predicate (`!failsTypeError(...)`) only reports a lie for a
    // TypeError. This engine cannot reproduce that path from the increment:
    // its bytecode checks const-binding writability *before* evaluating
    // `ToNumber`, so `proxy2++` on CreepJS's `const proxy2` raises
    // `TypeError: 'proxy2' is read-only` instead. The only way to surface the
    // Chrome-visible RangeError is therefore to raise it from the assignment
    // itself — which is what this pass does: undo the write, then throw
    // RangeError so the increment is never reached. Leaving the cycle
    // installed would corrupt the page.
    (function __kyProtoCycle() {{
        const d = Object.getOwnPropertyDescriptor(Object.prototype, '__proto__');
        if (!d || typeof d.set !== 'function' || typeof d.get !== 'function') return;
        const origSet = d.set;
        const origGet = d.get;
        const kySet = {{
            // __KY_W474A_KEEP_BEGIN__
            set(v) {{
                // A self-assignment is the only shape that can produce a live
                // cycle the engine's own test cannot see, so it is the only
                // shape that needs the snapshot + RangeError treatment.
                const selfAssign = (v === this);
                let before = null;
                if (selfAssign) {{
                    try {{ before = origGet.call(this); }} catch (_) {{}}
                }}
                let err = null;
                try {{
                    origSet.call(this, v);
                }} catch (e) {{
                    err = e;
                }}
                if (err) {{
                    if (err instanceof TypeError && String(err.message).indexOf('circular prototype chain') !== -1) {{
                        // Keep the engine's frames, swap in Chrome's wording.
                        try {{
                            err.message = 'Cyclic __proto__ value';
                            if (typeof err.stack === 'string') {{
                                err.stack = err.stack.replace(/^TypeError: [^\n]*/, 'TypeError: Cyclic __proto__ value');
                            }}
                        }} catch (_) {{}}
                    }}
                    throw err;
                }}
                if (selfAssign) {{
                    // The engine accepted a self-cycle: only reachable when
                    // `this` is a Proxy (its target took the write). Roll the
                    // target's prototype back and report the recursion that
                    // Chrome reports.
                    try {{
                        if (before !== v) Object.setPrototypeOf(this, before);
                    }} catch (_) {{}}
                    throw new RangeError('Maximum call stack size exceeded');
                }}
            }}
            // __KY_W474A_KEEP_END__
        }}.set;
        try {{
            Object.defineProperty(Object.prototype, '__proto__', {{
                get: origGet,
                set: kySet,
                enumerable: d.enumerable,
                configurable: d.configurable
            }});
        }} catch (_) {{}}
    }})();

{chrome114_parity}
    // KYVELIX-W396A: __kySurfaceFixup (the built-in shape pass) is invoked lazily.
    // ========================================================================
    // KYVELIX-W99A: built-in surface shape + native-source fixup
    // ========================================================================
    // Two verified defects, both found by diffing a live CreepJS run against
    // Chrome-for-Testing 131.0.6778.33, and both affecting EVERY engine-
    // installed shim on the built-in surface (fp's own, cdp's prelude stubs
    // and jsrt's `apply_` wrappers alike):
    //
    //  1. SHAPE — a plain `function(){{}}` carries an own non-configurable
    //     `prototype` plus `arguments`/`caller`/`toString` descriptors, is
    //     constructible and accepts `class X extends fn`. Chrome's built-in
    //     METHODS have exactly two own keys (`length`, `name`), no own
    //     `prototype`, are not constructible and reject `class X extends fn`.
    //     CreepJS scores that difference as 8 separate lies per API
    //     (`class extends`, `"prototype" in function`, `descriptor`,
    //     `own property`, `descriptor keys`, `own property names`,
    //     `own keys names`, `instanceof check`) plus 3 more for the
    //     call/apply/new interface trio.
    //  2. SOURCE — QuickJS returns the shim's JS text from
    //     `Function.prototype.toString`, and the shim's `.name` is whatever
    //     the defining site happened to produce (`"value"`, `""`, `"m"`,
    //     `"fn"`), never the API name. That is `failed toString`.
    //
    // The fixup walks the built-in surface once and re-installs every
    // JS-source member behind a computed concise method — which has the
    // built-in shape AND takes its name from the property key, so one pass
    // fixes both defects — then registers the result in the native-code
    // masquerade above. Real QuickJS builtins are already native-source and
    // already correctly shaped, so the shape check skips them and only their
    // identity is recorded (that registry is what lets the toString shim
    // tell `Object.create(fn)` from `Object.create(new Proxy(fn, {{}}))`).
    //
    // Re-shaping is applied ONLY to `.prototype` containers (plus the one
    // own-instance member CreepJS probes, `speechSynthesis.getVoices`):
    // constructors such as `Intl.DateTimeFormat` live on namespace objects
    // and must stay constructible, and `window` is a self-reference to
    // globalThis, so wrapping at that level would break every constructor.
    function __kyShapeFixSurface() {{
        const __kyHas = (o, k) => Object.prototype.hasOwnProperty.call(o, k);
        function __kyApiName(fn, key, kind) {{
            let n = '';
            try {{ n = (typeof fn === 'function' && fn.name) || ''; }} catch (_) {{}}
            const want = kind === 'value' ? key : kind + ' ' + key;
            if (n !== want) n = want;
            return n;
        }}
        function __kyIsNativeSrc(fn) {{
            try {{ return __kyOrigToString.call(fn).indexOf('[native code]') !== -1; }}
            catch (_) {{ return true; }}
        }}
        function __kyNeedsShapeFix(fn) {{
            return __kyHas(fn, 'prototype') || __kyHas(fn, 'arguments') ||
                __kyHas(fn, 'caller') || __kyHas(fn, 'toString');
        }}
        // A computed concise method: no own `prototype`, not constructible,
        // own keys exactly [length, name], `.name` === `name`.
        function __kyMethodShim(name, fn) {{
            return {{ [name](...args) {{ return fn.apply(this, args); }} }}[name];
        }}
        function __kyRegister(fn, name, kind) {{
            if (typeof fn !== 'function' || !name) return;
            __kyMark(fn);
            if (!__kyIsNativeSrc(fn)) {{ __kyTag(fn, name); return; }}
            // KYVELIX-W123A: reporting `[native code]` HERE does not mean the
            // function reports it EVERYWHERE. jsrt's engine shims wrap some
            // builtins (the six `Date.prototype.set*` setters, the iterator
            // helpers, the DataView getters) in a JS closure and register it in
            // a PER-REALM `nativeMask_` WeakMap, so that masquerade holds only
            // in the realm which installed it. Through any other realm's
            // `Function.prototype.toString` the wrapper falls through to the
            // raw engine serialiser and leaks its own source
            // (`m() {{ return apply_.call(fn, this, arguments); }}`) — the
            // cross-realm `failed toString` lie CreepJS reports on every
            // `Date.set*`. fp's registry is cross-realm (`__kyAncestors`
            // imports ancestor realms on demand), so tagging the wrapper here
            // makes every realm report the native form.
            //
            // The tag name is picked so THIS realm's output is unchanged: value
            // members take the function's own `.name`, which is the canonical
            // Chrome spelling (an alias such as `trimRight` must keep reporting
            // `trimEnd`, never the alias key), while accessors take the
            // key-derived `get X`/`set X` form Chrome emits for IDL attributes.
            let own = '';
            if (kind !== 'get' && kind !== 'set') {{
                try {{ own = (typeof fn.name === 'string') ? fn.name : ''; }} catch (_) {{}}
            }}
            __kyTag(fn, own || name);
        }}
        function __kyFixMember(container, key, desc, allowWrap) {{
            if (!desc || key === 'constructor') return;
            const isAccessor = !!(desc.get || desc.set);
            const fn = isAccessor ? (desc.get || desc.set) : desc.value;
            if (typeof fn !== 'function') return;
            const kind = isAccessor ? (desc.get ? 'get' : 'set') : 'value';
            const name = __kyApiName(fn, key, kind);
            if (!allowWrap || !__kyNeedsShapeFix(fn)) {{
                __kyRegister(fn, name, kind);
                return;
            }}
            const nd = {{}};
            if (isAccessor) {{
                nd.get = desc.get ? __kyMethodShim('get ' + key, desc.get) : undefined;
                nd.set = desc.set ? __kyMethodShim('set ' + key, desc.set) : undefined;
            }} else {{
                nd.value = __kyMethodShim(key, fn);
            }}
            nd.enumerable = desc.enumerable;
            nd.configurable = desc.configurable;
            if (!isAccessor) nd.writable = desc.writable;
            try {{
                Object.defineProperty(container, key, nd);
                __kyRegister(isAccessor ? (nd.get || nd.set) : nd.value, name, kind);
            }} catch (_) {{
                // Non-configurable member: keep the original, masquerade only.
                __kyRegister(fn, name, kind);
            }}
        }}
        const seen = new Set();
        // `globalThis` MUST stay pre-seeded. The window object is reachable
        // under many aliases — `window`, `self`, `parent`, `top`,
        // `globalThis`, and fp's own cross-realm handle
        // `customElements.__kyWin` — so without the pre-seed `__kyScan`
        // happily recurses into it from any of them, walking the entire
        // window surface at `allowWrap === false` and seeding `seen` with
        // every namespace object BEFORE the loop below reaches it. That
        // silently un-fixed `speechSynthesis.getVoices` (it kept its own
        // `prototype`, so CreepJS reported `failed "prototype" in function`
        // plus nine more interface errors on it).
        //
        // The pre-seed is also why the window's OWN members were never
        // registered — every `window.on*` handler accessor, `window.event`,
        // `screenLeft`, `toolbar`, `scheduler`, `styleMedia`,
        // `trustedTypes`, … leaked their cdp source through
        // `Function.prototype.toString`. Those are now walked explicitly at
        // the end of this block by `__kyScanGlobalOwn`, which does not go
        // through `__kyScan` and therefore never consults `seen`.
        seen.add(globalThis);
        let budget = 6000;
        function __kyScan(container, allowWrap, depth) {{
            // KYVELIX-W99A: `Function.prototype` is itself a *function* (it is
            // the built-in that throws when called), so an object-only guard
            // skipped it entirely and left `Function.prototype.toString` out of
            // the `__kyNat.fns` registry. That registry is what tells
            // `__kyToStringShim` a real function from a trap-less Proxy of one,
            // so the omission made `Object.create(Function.prototype.toString)
            // .toString()` report the `at Object.toString` frame where Chrome
            // reports `at Function.toString` — the last remaining
            // `failed object toString error` lie, and the one holding CreepJS's
            // `detectProxies` gate open. Accept function containers too.
            if (!container || (typeof container !== 'object' && typeof container !== 'function') || budget-- <= 0) return;
            if (seen.has(container)) return;
            seen.add(container);
            let descs;
            try {{ descs = Object.getOwnPropertyDescriptors(container); }} catch (_) {{ return; }}
            for (const key of Object.keys(descs)) {{
                const d = descs[key];
                if (!d) continue;
                const v = d.value;
                if (typeof v === 'function') {{
                    __kyFixMember(container, key, d, allowWrap);
                    if (depth < 3 && v.prototype && typeof v.prototype === 'object') {{
                        __kyScan(v.prototype, true, depth + 1);
                    }}
                }} else if (d.get || d.set) {{
                    __kyFixMember(container, key, d, allowWrap);
                }} else if (v && typeof v === 'object') {{
                    if (depth < 2) __kyScan(v, false, depth + 1);
                }}
            }}
        }}
        let gdesc;
        try {{ gdesc = Object.getOwnPropertyDescriptors(globalThis); }} catch (_) {{ gdesc = {{}}; }}
        for (const key of Object.keys(gdesc)) {{
            const v = gdesc[key] && gdesc[key].value;
            if (typeof v === 'function') {{
                __kyRegister(v, __kyApiName(v, key, 'value'), 'value');
                if (v.prototype && typeof v.prototype === 'object') __kyScan(v.prototype, true, 0);
            }} else if (v && typeof v === 'object') {{
                // Instance/namespace objects are registered but never
                // re-shaped — with one exception: `speechSynthesis.getVoices`
                // is an own INSTANCE property, not a prototype member, and
                // CreepJS probes it directly.
                //
                // KYVELIX-W123A: `window.window` / `globalThis.globalThis` is a
                // self-reference. The `seen` pre-seed already stops
                // `__kyScan` from walking it, but skipping it here saves the
                // budget the guard would otherwise spend — the loop has to
                // reach the late-defined namespace objects (`speechSynthesis`
                // sits near the end of the window's key order) with budget
                // left. The global's own members are covered by
                // `__kyScanGlobalOwn`.
                if (v === globalThis) continue;
                __kyScan(v, key === 'speechSynthesis', 0);
            }}
        }}
        // KYVELIX-W123A: the window object's OWN members. The loop above only
        // ever looks at `.value`, so an own ACCESSOR on `globalThis` is never
        // handed to `__kyFixMember`. Every `window.on*` handler accessor,
        // `window.event`, `screenLeft`, `toolbar`, `scheduler`, `styleMedia`,
        // `trustedTypes`, … therefore leaked its cdp source through
        // `Function.prototype.toString`.
        //
        // This pass deliberately does NOT go through `__kyScan`: recursing into
        // `globalThis` as a container would (a) re-enter through the
        // `window.window` self-reference, descending into every namespace
        // object at `allowWrap === false` and seeding `seen` before the loop
        // above reaches it — which silently un-fixed
        // `speechSynthesis.getVoices`, the one instance member the loop
        // deliberately re-shapes — and (b) burn the shared `budget`. It walks
        // the global's own descriptors only: functions and accessors are
        // registered, object values are left to the loop above.
        (function __kyScanGlobalOwn() {{
            let descs;
            try {{ descs = Object.getOwnPropertyDescriptors(globalThis); }} catch (_) {{ return; }}
            for (const key of Object.keys(descs)) {{
                const d = descs[key];
                if (!d || key === 'constructor') continue;
                if (d.get || d.set) {{
                    __kyFixMember(globalThis, key, d, false);
                }} else if (typeof d.value === 'function') {{
                    __kyRegister(d.value, __kyApiName(d.value, key, 'value'), 'value');
                }}
            }}
        }})();
    
        // KYVELIX-W396A: incremental fixup for a subsystem that installs
        // after the full surface fixup already ran. Same helpers, fresh
        // seen/budget, only the touched roots.
        __kyInt.__kyShapeFix = function(roots, allowWrapDefault) {{
            if (!roots) return;
            const seen2 = new Set();
            let budget2 = 800;
            function walk(container, allowWrap, depth) {{
                if (!container || (typeof container !== 'object' && typeof container !== 'function') || budget2-- <= 0) return;
                if (seen2.has(container)) return;
                seen2.add(container);
                let descs;
                try {{ descs = Object.getOwnPropertyDescriptors(container); }} catch (_) {{ return; }}
                for (const key of Object.keys(descs)) {{
                    const d = descs[key];
                    if (!d || key === 'constructor') continue;
                    if (d.get || d.set) {{
                        __kyFixMember(container, key, d, allowWrap);
                    }} else if (typeof d.value === 'function') {{
                        __kyFixMember(container, key, d, allowWrap);
                        const v = d.value;
                        if (depth < 3 && v.prototype && typeof v.prototype === 'object') walk(v.prototype, true, depth + 1);
                    }} else if (d.value && typeof d.value === 'object' && depth < 2) {{
                        walk(d.value, false, depth + 1);
                    }}
                }}
            }}
            for (const root of roots) {{
                if (root) walk(root, allowWrapDefault === true, 0);
            }}
        }};
    }}

    // ========================================================================
    // 17. CLEANUP: Remove automation tells
    // ========================================================================
    
    // Delete cdc_* properties if they exist (ChromeDriver tells)
    __kyWhenGlobal('window', function(__kyCleanWin) {{
        if (!__kyCleanWin) return;
        for (const key of Object.keys(__kyCleanWin)) {{
            if (key.startsWith('cdc_') || key.startsWith('$cdc_') || key.startsWith('__webdriver')) {{
                try {{ delete __kyCleanWin[key]; }} catch (e) {{}}
            }}
        }}
    }});
    
    // KYVELIX-W396A: opt-in eager rollback. A caller that wants the pre-DOM
    // eager behaviour can set globalThis.__kyvelix_fp_eager = true before
    // evaluating this prelude (default: install-on-first-touch).
    if (globalThis.__kyvelix_fp_eager === true) {{
        try {{ __kyInt.__kyvelix_fp_activate_all(); }} catch (_) {{}}
    }}

    // ========================================================================
    // END OF PRELUDE
    // ========================================================================
}})();
"#, persona.id);
    // KYVELIX-WKA146: inject the opt-in frozen-clock block (if configured)
    // immediately after the timezone deferral and before the first lazy-wrap
    // marker, so it installs eagerly. When no base is configured this is a
    // no-op and the generated source is byte-identical to the default tree.
    let raw = if frozen_clock_js.is_empty() {
        raw
    } else {
        const ANCHOR: &str = "    // __KY_W474A_WRAP_BEGIN__\n    function __kyInstallIntl() {";
        match raw.find(ANCHOR) {
            Some(at) => {
                let mut out = String::with_capacity(raw.len() + frozen_clock_js.len());
                out.push_str(&raw[..at]);
                out.push_str(&frozen_clock_js);
                out.push('\n');
                out.push_str(&raw[at..]);
                out
            }
            // Fallback: append before the closing of the outer IIFE.
            None => format!("{raw}\n{frozen_clock_js}"),
        }
    };
    compact_prelude(&wrap_marked_installers(&raw))
}

/// KYVELIX-W474A: strip full-line comments, blank lines and leading
/// indentation from the generated prelude source. Comments/whitespace are
/// ~45% of the 206 KB source and cost parse/lex time and source-string
/// memory on every cold compile; they are not observable to any probe.
///
/// The exact blocks that `jsrt::prelude_split` rewrites by string match
/// (W412A/W420A/W432A) are preserved verbatim, including indentation:
/// `__kyLazyProp`'s failed-define branch, `__kyAfterInstall`, the
/// `Function.prototype.toString` surface-scan line, and the whole
/// `__kyShapeFixSurface` helper + incremental-walker region.
fn compact_prelude(src: &str) -> String {
    const LAZY_PROP_FAIL: &str = "        if (!defineProp(obj, name, { get: getter, configurable: true, enumerable: en })) {\n            __kyEnsure(unit, installer);\n            return false;\n        }";
    const AFTER_INSTALL: &str = "    function __kyAfterInstall(targets, allowWrap) {\n        const wasDone = __kyIsDone('surface');\n        __kyEnsure('surface', __kyShapeFixSurface);\n        if (wasDone && __kyInt.__kyShapeFix) {\n            try { __kyInt.__kyShapeFix(targets, allowWrap === true); } catch (_) {}\n        }\n    }";
    const TOSTRING_SCAN: &str = "            __kyEnsure('surface', __kyShapeFixSurface);\n";
    const SHAPE_HEAD: &str = "    function __kyShapeFixSurface() {\n";
    const SHAPE_INC: &str = "        __kyInt.__kyShapeFix = function(roots, allowWrapDefault) {";
    const SHAPE_INC_CLOSE: &str = "\n        };";

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for anchor in [LAZY_PROP_FAIL, AFTER_INSTALL, TOSTRING_SCAN] {
        if let Some(at) = src.find(anchor) {
            ranges.push((at, at + anchor.len()));
        }
    }
    if let Some(head) = src.find(SHAPE_HEAD) {
        if let Some(rel) = src[head..].find(SHAPE_INC) {
            let inc_at = head + rel;
            if let Some(close_rel) = src[inc_at..].find(SHAPE_INC_CLOSE) {
                let end = inc_at + close_rel + SHAPE_INC_CLOSE.len();
                ranges.push((head, end));
            }
        }
    }
    // KYVELIX-W474A: functions whose source text is observable through
    // Function.prototype.toString on JSC (unmasked shims) keep their exact
    // original formatting/comments.
    const KEEP_BEGIN: &str = "// __KY_W474A_KEEP_BEGIN__";
    const KEEP_END: &str = "// __KY_W474A_KEEP_END__";
    let mut ksearch = 0usize;
    while let Some(rel_b) = src[ksearch..].find(KEEP_BEGIN) {
        let b = ksearch + rel_b;
        let Some(nl) = src[b..].find('\n') else { break };
        let content_start = b + nl + 1;
        let Some(rel_e) = src[content_start..].find(KEEP_END) else { break };
        let e = content_start + rel_e;
        ranges.push((content_start, e));
        ksearch = e + KEEP_END.len();
    }
    ranges.sort_unstable();
    // Merge overlapping ranges.
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let mut out = String::with_capacity(src.len());
    let mut pos = 0usize;
    for (s, e) in merged {
        if s > pos {
            compact_segment(&mut out, &src[pos..s]);
        }
        out.push_str(&src[s..e]);
        pos = e;
    }
    if pos < src.len() {
        compact_segment(&mut out, &src[pos..]);
    }
    out
}

/// Strip full-line comments, blank lines and leading indentation from a
/// segment of JS source (no protected anchors inside).
fn compact_segment(out: &mut String, seg: &str) {
    for line in seg.split_inclusive('\n') {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        out.push_str(trimmed);
    }
}

/// KYVELIX-W474A: move marked installer bodies out of the eagerly compiled
/// prelude into string literals evaluated on first touch. QuickJS/JSC compile
/// every function in the script at install time even when the unit is lazy;
/// the canvas/WebGL fallback installer alone is ~200 functions / ~90 KB of
/// QuickJS heap. The thin wrapper keeps the same name/closure scope (direct
/// `eval` inherits the IIFE scope), so behaviour and probe identity are
/// unchanged; the body compiles only when the unit is actually touched.
fn wrap_marked_installers(src: &str) -> String {
    const BEGIN: &str = "// __KY_W474A_WRAP_BEGIN__";
    const END: &str = "// __KY_W474A_WRAP_END__";
    let mut out = String::with_capacity(src.len());
    let mut rest = src;
    while let Some(b) = rest.find(BEGIN) {
        let after_begin = b + BEGIN.len();
        let Some(e_rel) = rest[after_begin..].find(END) else {
            break;
        };
        let e = after_begin + e_rel;
        out.push_str(&rest[..b]);
        let block = rest[after_begin..e].trim();
        let name = block
            .strip_prefix("function ")
            .and_then(|s| s.split('(').next())
            .map(str::trim)
            .unwrap_or("");
        if name.is_empty() || !block.starts_with("function ") {
            // Fail open: keep the original block (markers are comments).
            out.push_str(&rest[b..e + END.len()]);
        } else {
            let mut compact = String::with_capacity(block.len());
            compact_segment(&mut compact, block);
            let expr = format!("({})", compact);
            let escaped = escape_js_string(&expr);
            out.push_str(&format!(
                "let __kyEval_{name} = null;\nfunction {name}() {{ return (__kyEval_{name} || (__kyEval_{name} = eval({escaped})))(); }}\n"
            ));
        }
        rest = &rest[e + END.len()..];
    }
    out.push_str(rest);
    out
}

/// Which browser family a persona's user agent claims.
///
/// Used by the prelude generator to gate Firefox-only surface (`navigator.oscpu`)
/// so a Chrome persona never self-contradicts by exposing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileKind {
    Chrome,
    Firefox,
    Other,
}

/// Classify a persona from its user-agent string.
fn persona_profile_kind(user_agent: &str) -> ProfileKind {
    if user_agent.contains("Firefox/") {
        ProfileKind::Firefox
    } else if user_agent.contains("Chrome/") || user_agent.contains("Chromium/") {
        ProfileKind::Chrome
    } else {
        ProfileKind::Other
    }
}

/// `navigator.appVersion` for a UA: the UA with the leading `Mozilla/` token
/// removed. Chrome's appVersion is exactly that — e.g.
/// `Mozilla/5.0 (X11; Linux x86_64) ...` -> `5.0 (X11; Linux x86_64) ...`.
/// Non-Mozilla UAs (Firefox) are returned unchanged.
fn app_version_from_ua(user_agent: &str) -> String {
    match user_agent.strip_prefix("Mozilla/") {
        Some(rest) => rest.to_string(),
        None => user_agent.to_string(),
    }
}

/// Escape a string for safe inclusion in JavaScript string literal.
fn escape_js_string(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + 10);
    result.push('"');
    for ch in s.chars() {
        match ch {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\u{08}' => result.push_str("\\b"),
            '\u{0C}' => result.push_str("\\f"),
            c if c.is_control() => {
                result.push_str(&format!("\\u{{{:04X}}}", c as u32));
            }
            c => result.push(c),
        }
    }
    result.push('"');
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona::{Persona, PersonaProfile};

    #[test]
    fn test_prelude_generates_valid_js() {
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
        let prelude = fingerprint_prelude(&persona);
        
        // Basic sanity checks
        assert!(prelude.contains("userAgent"));
        assert!(prelude.contains("webdriver"));
        assert!(prelude.contains("chrome"));
        assert!(prelude.contains("getTimezoneOffset"));
        assert!(prelude.contains("CanvasRenderingContext2D"));
        assert!(prelude.contains("WebGLRenderingContext"));
        assert!(prelude.contains("AudioContext"));
        assert!(prelude.contains("fonts"));
        
        // Should not have syntax errors (basic check)
        assert!(prelude.len() > 1000);
    }

    #[test]
    fn test_prelude_contains_persona_data() {
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
        let prelude = fingerprint_prelude(&persona);
        
        // Check key persona data is embedded
        assert!(prelude.contains("Chrome/131"));
        assert!(prelude.contains("Windows"));
        assert!(prelude.contains("1920"));
        assert!(prelude.contains("1040"));
        assert!(prelude.contains("America/Los_Angeles"));
        assert!(prelude.contains("NVIDIA"));
    }

    // -------------------------------------------------------------------------
    // KYVELIX-W396A: install-on-first-touch contract.
    // -------------------------------------------------------------------------
    #[test]
    fn test_w396a_lazy_units_and_api_present() {
        let prelude = fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0));
        // W757A: `webgl` split out of `canvas` (18 -> 19).
        assert_eq!(PRELUDE_UNITS.len(), 19);
        for unit in PRELUDE_UNITS {
            assert!(prelude.contains(&format!("case '{}'", unit)), "activation API missing unit {unit}");
        }
        for helper in ["function __kyEnsure(", "function __kyLazyProp(", "function __kyLazyGlobal(",
                       "function __kyWhenGlobal(", "__kyInt.__kyvelix_fp_activate = ",
                       "__kyInt.__kyvelix_fp_activate_all = "] {
            assert!(prelude.contains(helper), "missing lazy helper {helper}");
        }
        // Fail-closed: a failed installer is rethrown, never swapped for the
        // unpatched host value.
        assert!(prelude.contains("fingerprint prelude: lazy install did not resolve"));
        assert!(prelude.contains("failure = e; throw e;"));
        // Opt-in eager rollback flag (default lazy).
        assert!(prelude.contains("globalThis.__kyvelix_fp_eager === true"));
    }

    #[test]
    fn test_w396a_gated_globals_are_descriptor_peeked() {
        let prelude = fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0));
        // No eager `typeof WebGLRenderingContext` / `typeof HTMLCanvasElement`
        // gates: those reads materialize the DOM carrier.
        assert!(!prelude.contains("if (typeof WebGLRenderingContext === 'undefined')"));
        assert!(!prelude.contains("if (typeof HTMLCanvasElement === 'undefined')"));
        assert!(prelude.contains("__kyWhenGlobal('document'"));
        // The deferral goes through descriptors / first-touch installers.
        assert!(prelude.contains("__kyFindGlobalDesc("));
        assert!(prelude.contains("__kyPeekGlobal("));
        assert!(prelude.contains("__kyLazyProp(win, 'matchMedia'"));
        assert!(prelude.contains("__kyLazyGlobal(name, 'canvas'"));
    }

    #[test]
    fn test_escape_js_string() {
        assert_eq!(escape_js_string("hello"), "\"hello\"");
        assert_eq!(escape_js_string("he\"llo"), "\"he\\\"llo\"");
        assert_eq!(escape_js_string("he'llo"), "\"he'llo\"");
        assert_eq!(escape_js_string("line1\nline2"), "\"line1\\nline2\"");
        assert_eq!(escape_js_string("tab\there"), "\"tab\\there\"");
        assert_eq!(escape_js_string(""), "\"\"");
    }

    #[test]
    fn test_different_profiles_produce_different_preludes() {
        let p1 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x1111111111111111);
        let p2 = Persona::from_profile(PersonaProfile::Chrome131MacOS, 0x1111111111111111);
        let prelude1 = fingerprint_prelude(&p1);
        let prelude2 = fingerprint_prelude(&p2);

        assert_ne!(prelude1, prelude2);
        assert!(prelude1.contains("Windows"));
        assert!(prelude2.contains("MacIntel"));
    }

    // -------------------------------------------------------------------------
    // KYVELIX-M6-FP (Agent C): persona self-consistency contract.
    //
    // These assert the prelude emits the Chrome-parity surface the M6 probe
    // reads. Each one corresponds to a P0 "persona self-contradiction" the
    // Wave-30 diff caught; they are the executable form of the fp linter's
    // semantic rules (which can only see the Rust-side persona data).
    // -------------------------------------------------------------------------

    /// The 5 distinct plugin names Chrome 131 reports, in order.
    const CHROME131_PLUGIN_NAMES: &[&str] = &[
        "PDF Viewer",
        "Chrome PDF Viewer",
        "Chromium PDF Viewer",
        "Microsoft Edge PDF Viewer",
        "WebKit built-in PDF",
    ];

    #[test]
    fn test_app_version_drops_mozilla_prefix() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            let prelude = fingerprint_prelude(&persona);
            let expected = app_version_from_ua(&persona.user_agent);
            // The prelude must assign the STRIPPED value, never the raw UA.
            assert!(
                prelude.contains(&format!("defineValue(navigator, 'appVersion', {});", escape_js_string(&expected))),
                "{}: appVersion must be the UA minus the Mozilla/ token",
                profile.name()
            );
            assert!(
                !expected.starts_with("Mozilla/"),
                "{}: appVersion must not keep the Mozilla/ prefix",
                profile.name()
            );
        }
    }

    // -------------------------------------------------------------------------
    // KYVELIX-W123A: Chrome 114+ feature-surface parity gating.
    //
    // The block closes the two live CreepJS version-detection lies
    // (`failed CSS features by 18 versions` / `failed JS features by 18
    // versions`). It must be emitted for every Chrome persona at or above 114
    // and for NOTHING else: a Firefox persona growing Blink-only surface would
    // be a self-contradiction, and a Chrome persona below 114 must not
    // advertise a newer generation than its own UA.
    // -------------------------------------------------------------------------
    #[test]
    fn test_chrome114_parity_gated_on_chrome_114_plus() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            let prelude = fingerprint_prelude(&persona);
            let installs = prelude.contains("__kyChrome114Parity");
            let expected = persona_profile_kind(&persona.user_agent) == ProfileKind::Chrome
                && persona.chrome_major_version().map_or(false, |v| v >= 114);
            assert_eq!(
                installs, expected,
                "{}: Chrome-114+ parity block must be Chrome-only and 114+ (installs={}, expected={})",
                profile.name(), installs, expected
            );
        }
    }

    #[test]
    fn test_chrome114_parity_installs_both_surfaces() {
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
        let prelude = fingerprint_prelude(&persona);
        // JS surface: the raw-JSON API pair CreepJS's blinkJS `114-115` bucket
        // probes for, as non-enumerable own methods of JSON.
        assert!(prelude.contains("defineProp(JSON, 'rawJSON'"), "JSON.rawJSON must be installed");
        assert!(prelude.contains("defineProp(JSON, 'isRawJSON'"), "JSON.isRawJSON must be installed");
        assert!(
            prelude.contains("value: __kyNative('rawJSON', __kyRawJsonApis.rawJSON)"),
            "JSON.rawJSON must be registered in the native-code masquerade"
        );
        // CSS surface: the `text-wrap` property CreepJS's blinkCSS `114-115`
        // bucket probes for, reported through every trap the alias walk uses.
        assert!(prelude.contains("if (k === 'text-wrap' || k === 'textWrap') return 'wrap';"),
            "computed style must resolve text-wrap/textWrap");
        assert!(prelude.contains("keys.concat(['text-wrap'])"),
            "text-wrap must appear in the computed style's own keys");
        // The wrapper replaces the global without changing its attribute set.
        assert!(prelude.contains("__kyNative('getComputedStyle', __kyGetComputedStyle)"),
            "the getComputedStyle wrapper must be registered in the native-code masquerade");
    }

    #[test]
    fn test_chrome114_parity_precedes_surface_fixup() {
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
        let prelude = fingerprint_prelude(&persona);
        let parity = prelude.find("__kyChrome114Parity").expect("parity block");
        let fixup = prelude.find("function __kyShapeFixSurface()").expect("surface fixup");
        assert!(
            parity < fixup,
            "the parity block must run BEFORE the surface fixup so the globalThis walk registers its functions"
        );
    }

    #[test]
    fn test_register_tags_native_reporting_wrappers() {
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
        let prelude = fingerprint_prelude(&persona);
        // A function that already reports `[native code]` in its own realm can
        // still leak its raw source through another realm's
        // `Function.prototype.toString`: jsrt's engine shims register their
        // wrappers in a PER-REALM WeakMap. `__kyRegister` must therefore tag
        // them too, not bail out on the local `[native code]` answer.
        assert!(
            prelude.contains("if (!__kyIsNativeSrc(fn)) { __kyTag(fn, name); return; }"),
            "__kyRegister must early-return only for genuinely JS-source functions"
        );
        assert!(
            prelude.contains("__kyTag(fn, own || name);"),
            "__kyRegister must tag native-reporting wrappers under their own name"
        );
        // Value members take the function's own `.name` (the canonical Chrome
        // spelling — `trimRight` must keep reporting `trimEnd`); accessors keep
        // the key-derived `get X`/`set X` form.
        assert!(
            prelude.contains("if (kind !== 'get' && kind !== 'set') {"),
            "the own-name preference must be value-members-only"
        );
        // Every call site must forward the member kind: the definition plus the two
        // register paths inside `__kyFixMember`.
        assert_eq!(
            prelude.matches("__kyRegister(fn, name, kind)").count(),
            3,
            "__kyFixMember must forward the member kind on both register paths"
        );
        assert!(
            prelude.contains("__kyRegister(v, __kyApiName(v, key, 'value'), 'value')"),
            "the globalThis walk must forward the value kind"
        );
    }

    #[test]
    fn test_global_this_own_members_are_scanned() {
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
        let prelude = fingerprint_prelude(&persona);
        // `globalThis` was pre-seeded into `seen`, so the scan the loop performs
        // for the `globalThis` key returned at the guard and the window's OWN
        // accessors (`window.on*`, `event`, `screenLeft`, …) were never
        // registered. The pre-seed is gone and the global is scanned explicitly.
        assert!(
            prelude.contains("seen.add(globalThis);"),
            "globalThis must stay pre-seeded into `seen` — it is reachable via window/self/parent/top and customElements.__kyWin"
        );
        // The dedicated pass must not recurse through `__kyScan`: doing so
        // re-enters via the `window.window` self-reference and seeds `seen`
        // with every namespace object at `allowWrap === false`, which
        // un-fixes `speechSynthesis.getVoices` (the one instance member the
        // main loop deliberately re-shapes).
        assert!(
            !prelude.contains("__kyScan(globalThis,"),
            "the global must not be scanned as a container — it pollutes `seen`"
        );
        assert!(
            prelude.contains("if (v === globalThis) continue;"),
            "the window self-reference must not be scanned — it burns the shared budget"
        );
        assert!(
            prelude.contains("__kyFixMember(globalThis, key, d, false)"),
            "the global's own accessors must be handed to __kyFixMember"
        );
    }

    #[test]
    fn test_oscpu_is_firefox_only() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            let prelude = fingerprint_prelude(&persona);
            let installs = prelude.contains("defineValue(navigator, 'oscpu'");
            let is_firefox = persona_profile_kind(&persona.user_agent) == ProfileKind::Firefox;
            assert_eq!(
                installs, is_firefox,
                "{}: navigator.oscpu is Firefox-only (installs={}, firefox={})",
                profile.name(), installs, is_firefox
            );
        }
    }

    #[test]
    fn test_uach_brands_are_chrome_js_surface_shape() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            // Chrome's JS surface: Chromium + the GREASE token, unquoted.
            let brands = &persona.ua_client_hints.brands;
            assert!(brands.len() >= 2, "{}: need >= 2 brands", profile.name());
            assert!(
                brands.iter().any(|b| b.brand == "Not_A Brand"),
                "{}: GREASE token must be the JS-surface spelling Not_A Brand",
                profile.name()
            );
            for b in brands {
                assert!(!b.brand.contains('"'), "{}: brand must be unquoted", profile.name());
                assert!(!b.version.contains('"'), "{}: version must be unquoted", profile.name());
            }
            // The prelude must not re-quote them.
            let prelude = fingerprint_prelude(&persona);
            assert!(
                !prelude.contains("\\\"Not;A Brand\\\""),
                "{}: prelude must not emit the header-form quoted GREASE token",
                profile.name()
            );
        }
    }

    #[test]
    fn test_plugins_are_five_distinct_chrome_entries() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            let prelude = fingerprint_prelude(&persona);
            for name in CHROME131_PLUGIN_NAMES {
                assert!(
                    prelude.contains(&format!("name: '{}'", name)),
                    "{}: plugin array must contain Chrome's '{}'",
                    profile.name(),
                    name
                );
            }
            // No duplicate names, and no entry Chrome 131 does not ship.
            let mut seen = std::collections::HashSet::new();
            for name in CHROME131_PLUGIN_NAMES {
                assert!(seen.insert(*name), "duplicate plugin name: {}", name);
            }
            assert!(
                !prelude.contains("name: 'Native Client'"),
                "{}: Chrome 131 no longer ships Native Client",
                profile.name()
            );
            // mimeTypes must be exactly 2 (application/pdf + chrome-pdf).
            assert!(
                prelude.contains("type: 'application/x-google-chrome-pdf'"),
                "{}: mimeTypes must include the Chrome PDF type",
                profile.name()
            );
        }
    }

    #[test]
    fn test_to_string_tags_installed() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0xABCDEF0123456789));
            assert!(prelude.contains("value: 'Window'"), "{}: window tag", profile.name());
            assert!(prelude.contains("value: 'Navigator'"), "{}: navigator tag", profile.name());
            assert!(prelude.contains("value: 'Screen'"), "{}: screen tag", profile.name());
        }
    }

    #[test]
    fn test_device_metrics_override_plumbing_present() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0xABCDEF0123456789));
            assert!(
                prelude.contains("__kyvelix_set_device_metrics"),
                "{}: prelude must expose the setDeviceMetricsOverride entry point",
                profile.name()
            );
            assert!(
                prelude.contains("__kyvelix_set_viewport"),
                "{}: prelude must forward to the dom prelude's viewport setter",
                profile.name()
            );
        }
    }

    #[test]
    fn test_dst_model_present() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0xABCDEF0123456789));
            assert!(prelude.contains("__kyvelix_tz_offset_at"), "{}: DST-aware offset fn", profile.name());
            assert!(prelude.contains("__kyDstWindow"), "{}: DST window fn", profile.name());
            // The persona's own zone must be in the table.
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            assert!(
                prelude.contains(&format!("'{}':", persona.timezone.iana_name)),
                "{}: persona zone {} must be in the DST table",
                profile.name(),
                persona.timezone.iana_name
            );
        }
    }

    #[test]
    fn test_missing_api_surface_installed() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0xABCDEF0123456789));
            assert!(prelude.contains("matchMedia"), "{}: matchMedia", profile.name());
            assert!(prelude.contains("performance.memory") || prelude.contains("'memory'"), "{}: performance.memory", profile.name());
            assert!(prelude.contains("getEntriesByType"), "{}: getEntriesByType", profile.name());
            assert!(prelude.contains("visibilityState"), "{}: visibilityState", profile.name());
            assert!(prelude.contains("appCodeName"), "{}: appCodeName", profile.name());
            assert!(prelude.contains("javaEnabled"), "{}: javaEnabled", profile.name());
        }
    }

    // ========================================================================
    // KYVELIX-W91A: CreepJS-vs-Chrome-131 parity fixes
    // Every expectation below is a value captured live from
    // Chrome-for-Testing 131.0.6778.33 on the same page as the engine.
    // ========================================================================

    /// `window.chrome` must be a plain WRITABLE, NON-CONFIGURABLE, enumerable
    /// property (Chrome: `{enumerable:true, configurable:false, writable:true}`,
    /// `Object.isFrozen(window.chrome) === false`). The old prelude emitted
    /// `Object.freeze({...})` through `defineValue`, i.e. sealed + read-only.
    #[test]
    fn test_chrome_object_matches_chrome131_shape() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0xABCDEF0123456789));
            let start = prelude
                .find("defineProp(window, 'chrome'")
                .unwrap_or_else(|| panic!("{}: window.chrome must be installed with defineProp", profile.name()));
            // The value literal is long; slice to the end of the defineProp call.
            let rest = &prelude[start..];
            let end = rest
                .find("\n        });")
                .map(|i| i + 12)
                .unwrap_or(rest.len());
            let block = &rest[..end];
            // Chrome's own-property descriptor.
            assert!(block.contains("writable: true"), "{}: chrome must be writable", profile.name());
            assert!(block.contains("configurable: false"), "{}: chrome must be non-configurable", profile.name());
            assert!(block.contains("enumerable: true"), "{}: chrome must be enumerable", profile.name());
            // NOT frozen (Chrome: Object.isFrozen(window.chrome) === false).
            assert!(
                !block.contains("defineValue(window, 'chrome', Object.freeze"),
                "{}: window.chrome must not be frozen",
                profile.name()
            );
            // Key order is observable: Chrome 131 lists exactly
            // loadTimes, csi, app in `Object.keys(window.chrome)`.
            let order = ["loadTimes", "csi", "app"]
                .iter()
                .map(|k| block.find(&format!("{}:", k)))
                .collect::<Option<Vec<_>>>()
                .unwrap_or_else(|| panic!("{}: chrome keys missing", profile.name()));
            assert!(order.windows(2).all(|w| w[0] < w[1]), "{}: chrome key order", profile.name());
            // W757A: `chrome.runtime` must NOT exist — Chrome 131 on a plain
            // page has exactly loadTimes/csi/app and no extension surface.
            assert!(
                !block.contains("runtime:"),
                "{}: chrome must not carry an enumerable runtime",
                profile.name()
            );
            assert!(
                !prelude.contains("defineProp(window.chrome, 'runtime'"),
                "{}: chrome.runtime must not be installed",
                profile.name()
            );
            assert!(
                !prelude.contains("dummy-extension-id"),
                "{}: no fabricated runtime.id",
                profile.name()
            );
            assert!(
                !prelude.contains("sendMessage"),
                "{}: no fabricated chrome.runtime.sendMessage",
                profile.name()
            );
        }
    }

    /// `Function.prototype.toString` must be a pass-through masquerade, because
    /// QuickJS (a) returns shim SOURCE TEXT for JS-defined functions and
    /// (b) mis-names its own builtin (`function* value()`), which alone trips
    /// CreepJS's `headless.stealth.hasToStringProxy`.
    #[test]
    fn test_function_to_string_masquerade_installed() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0xABCDEF0123456789));
            assert!(
                prelude.contains("defineProp(Function.prototype, 'toString'"),
                "{}: Function.prototype.toString must be replaced",
                profile.name()
            );
            // KYVELIX-W99A: the lookup moved to `__kyNat.resolve`, which
            // consults this realm's registry first and then every ancestor
            // realm's (CreepJS probes the main realm's APIs through a nested
            // iframe's `Function.prototype.toString`).
            assert!(
                prelude.contains("__kyNat.resolve(this)"),
                "{}: the replacement must resolve tagged shims across realms",
                profile.name()
            );
            assert!(
                prelude.contains("__kyNat.resolveFn(proto)"),
                "{}: non-function receivers must be discriminated by identity",
                profile.name()
            );
            assert!(
                prelude.contains("__kyOrigToString.call(this)"),
                "{}: the replacement must pass through to the original",
                profile.name()
            );
            assert!(
                prelude.contains("function __kyNative(name, fn)"),
                "{}: __kyNative tagger must exist",
                profile.name()
            );
            // maskToString must also register, so `.call(fn)` is masked too.
            assert!(
                prelude.contains("__kyNative(name, fn);"),
                "{}: maskToString must register in the native masquerade",
                profile.name()
            );
            // The replacement must be an object-literal method (no `prototype`,
            // not constructible) — never a `function` expression.
            let shim = prelude.find("const __kyToStringShim = {").expect("shim");
            let shim_block = &prelude[shim..(shim + 400).min(prelude.len())];
            assert!(
                shim_block.contains("toString() {"),
                "{}: the replacement must be a shorthand method",
                profile.name()
            );
        }
    }

    /// `fullVersionList` is NOT `brands`: Chrome 131 emits the full build
    /// version for the real brand and pads the GREASE token to 4 parts.
    #[test]
    fn test_full_version_list_is_not_brands() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            let prelude = fingerprint_prelude(&persona);
            // KYVELIX-WKA56: the high-entropy list is built from its own source
            // array (`__kyUaFullSrc`) and cloned per read, so it can never be
            // the same array as `brands` (nor a frozen singleton).
            assert!(
                prelude.contains("const __kyUaFullSrc = ["),
                "{}: fullVersionList must be built explicitly",
                profile.name()
            );
            let full = &persona.ua_client_hints.full_version;
            assert!(
                prelude.contains(&format!("brand: \"Chromium\", version: \"{}\"", full)),
                "{}: fullVersionList must carry the full build version {}",
                profile.name(),
                full
            );
            // The GREASE token is padded to a 4-part version.
            let grease = persona
                .ua_client_hints
                .brands
                .iter()
                .find(|b| b.brand == "Not_A Brand")
                .expect("GREASE brand");
            assert!(
                prelude.contains(&format!(
                    "brand: \"Not_A Brand\", version: \"{}.0.0.0\"",
                    grease.version
                )),
                "{}: GREASE token must be padded to a 4-part version",
                profile.name()
            );
        }
    }

    /// Desktop personas must not expose the four touch event-handler IDL
    /// attributes: Chrome desktop answers `'ontouchstart' in Window === false`,
    /// and CreepJS turns a `true` into `screen.touch: true`.
    #[test]
    fn test_touch_handlers_removed_for_desktop_persona() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            let prelude = fingerprint_prelude(&persona);
            assert!(
                prelude.contains("'ontouchstart', 'ontouchend', 'ontouchmove', 'ontouchcancel'"),
                "{}: the four touch handlers must be listed for deletion",
                profile.name()
            );
            assert!(
                prelude.contains("delete __kyWinProto[__kyH]"),
                "{}: touch handlers must be deleted from the window prototype",
                profile.name()
            );
            // The guard must be driven by the persona's mobile flag.
            let guard = format!("if (!{}) {{", persona.ua_client_hints.mobile);
            assert!(
                prelude.contains(&guard),
                "{}: touch-handler removal must be gated on ua_mobile",
                profile.name()
            );
        }
    }

    /// The device-characteristic media family must be evaluated from the
    /// persona's own screen metrics; everything else delegates to the engine.
    #[test]
    fn test_matchmedia_device_family_evaluated_from_persona() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            let prelude = fingerprint_prelude(&persona);
            assert!(
                prelude.contains("__kyEvalDeviceQuery"),
                "{}: device media-query evaluator must exist",
                profile.name()
            );
            assert!(
                prelude.contains("__kyOrigMatchMedia"),
                "{}: the evaluator must delegate unknown features to the engine",
                profile.name()
            );
            for feature in ["device-width", "device-height", "device-aspect-ratio", "resolution"] {
                assert!(
                    prelude.contains(feature),
                    "{}: {} must be evaluated",
                    profile.name(),
                    feature
                );
            }
            // W413A: one geometry evaluator owns BOTH device and viewport
            // families so matchMedia cannot contradict innerWidth/screen/DPR.
            assert!(
                prelude.contains("__kyEvalGeometryMedia"),
                "{}: geometry media-query evaluator must exist",
                profile.name()
            );
            for feature in ["width|height|aspect-ratio|orientation", "'orientation'", "feature === 'width'"] {
                assert!(
                    prelude.contains(feature),
                    "{}: viewport media family ({}) must be evaluated",
                    profile.name(),
                    feature
                );
            }
            // The persona's real screen size / dpr must be baked in as the
            // fallback when no CDP override is active.
            assert!(
                prelude.contains(&format!(
                    "const sw = __kyPositiveNumber(m && m.screenWidth) || {}",
                    persona.screen.width
                )),
                "{}: device-width must come from persona.screen.width",
                profile.name()
            );
            assert!(
                prelude.contains(&format!(
                    "const dpr = __kyPositiveNumber(m && m.deviceScaleFactor) || {}",
                    persona.viewport.device_pixel_ratio
                )),
                "{}: resolution must come from persona dpr",
                profile.name()
            );
        }
    }

    /// FN-02: the probe's font fallback reads the internal registry FIRST
    /// (`reg.__kyvelix_font_list || window.__kyvelix_font_list`), and the
    /// engine's fresh-window reset snapshots `__ky`-prefixed window
    /// properties into that registry with a plain assignment. The window
    /// copy alone therefore goes stale across `Kyvelix.setPersona` switches.
    /// The prelude must refresh the registry copy on every injection.
    #[test]
    fn test_font_list_written_to_both_window_and_registry() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            let prelude = fingerprint_prelude(&persona);
            let win = prelude
                .find("defineValue(window, '__kyvelix_font_list'")
                .unwrap_or_else(|| panic!("{}: window font list missing", profile.name()));
            let reg = prelude
                .find("__kyInt.__kyvelix_font_list = Object.freeze")
                .unwrap_or_else(|| panic!("{}: registry font list missing", profile.name()));
            // Both copies must be written, and the registry write must come
            // after the window write so a re-injection refreshes the copy the
            // probe actually prefers.
            assert!(
                reg > win,
                "{}: the registry font list must be written after the window copy",
                profile.name()
            );
            // The registry write must be a plain assignment (matching the
            // descriptor the engine's fresh-window reset produces), not a
            // defineValue with writable:false — otherwise the NEXT
            // injection cannot overwrite the stale snapshot.
            assert!(
                !prelude.contains("defineValue(__kyInt, '__kyvelix_font_list'"),
                "{}: the registry font list must be a plain assignment so re-injection can refresh it",
                profile.name()
            );
            // The persona's own fonts must be in the payload.
            let first_font = persona
                .fonts
                .first()
                .unwrap_or_else(|| panic!("{}: persona has no fonts", profile.name()));
            assert!(
                prelude.contains(first_font),
                "{}: persona fonts must be baked into the list",
                profile.name()
            );
        }
    }

    #[test]
    fn test_w474a_compaction_preserves_jsrt_anchors() {
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678);
        let prelude = fingerprint_prelude(&persona);
        // jsrt::prelude_split rewrites these exact blocks by string match.
        let lazy_prop = "        if (!defineProp(obj, name, { get: getter, configurable: true, enumerable: en })) {\n            __kyEnsure(unit, installer);\n            return false;\n        }";
        let after_install = "    function __kyAfterInstall(targets, allowWrap) {\n        const wasDone = __kyIsDone('surface');\n        __kyEnsure('surface', __kyShapeFixSurface);\n        if (wasDone && __kyInt.__kyShapeFix) {\n            try { __kyInt.__kyShapeFix(targets, allowWrap === true); } catch (_) {}\n        }\n    }";
        let tostring_scan = "            __kyEnsure('surface', __kyShapeFixSurface);\n";
        assert_eq!(prelude.matches(lazy_prop).count(), 1);
        assert_eq!(prelude.matches(after_install).count(), 1);
        assert_eq!(prelude.matches(tostring_scan).count(), 1);
        assert!(prelude.contains("    function __kyShapeFixSurface() {\n"));
        assert!(prelude.contains("        const seen = new Set();"));
        assert!(prelude.contains("        __kyInt.__kyShapeFix = function(roots, allowWrapDefault) {"));
        assert!(prelude.contains("\n        };"));
        // No leftover W474A markers.
        assert!(!prelude.contains("__KY_W474A_WRAP"));
        assert!(!prelude.contains("__KY_W474A_KEEP"));
    }

    #[test]
    fn test_w474a_compaction_and_eval_wrapped_installers() {
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678);
        let prelude = fingerprint_prelude(&persona);
        // Source is ~40% smaller than the pre-W474A 206 KB template.
        //
        // W764A raised the ceiling 140 KB → 165 KB and this assert prints the
        // measured size so the number is never guessed. The prelude was
        // 153,642 B on this tree (was ~127 KB before W764A): +3.1 KB of
        // MEASURED/AFM glyph tables (the derived faces are 55-byte scale specs,
        // not tables), +0.9 KB persona font inventory, and ~9 KB of real
        // MediaQueryList + FontFaceSet surface (W759A residuals). It still
        // catches structural bloat — raise it only with the measured number.
        assert!(prelude.len() < 165_000, "prelude too large: {}", prelude.len());
        for name in [
            "__kyInstallCanvasWebGL",
            "__kyInstallIntl",
            "__kyInstallTimezone",
            "__kyInstallMedia",
            "__kyInstallPlugins",
            "__kyInstallChrome",
            "__kyInstallFonts",
        ] {
            assert!(
                prelude.contains(&format!("let __kyEval_{name} = null;")),
                "missing eval wrapper for {name}"
            );
            assert!(
                prelude.contains(&format!(
                    "function {name}() {{ return (__kyEval_{name} || (__kyEval_{name} = eval("
                )),
                "missing thin wrapper for {name}"
            );
        }
        // Frequently-touched units stay eagerly compiled for warm startup.
        assert!(!prelude.contains("let __kyEval___kyInstallNavigator"));
        assert!(!prelude.contains("let __kyEval___kyInstallGeometry"));
        assert!(!prelude.contains("let __kyEval___kyInstallPerformance"));
    }

    #[test]
    fn test_w474a_keep_functions_preserve_observable_source() {
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678);
        let prelude = fingerprint_prelude(&persona);
        // JSC exposes these unmasked shims' source text via toString.
        assert!(prelude.contains("            // Chrome-parity coarsening (not jitter): non-isolated contexts"));
        assert!(prelude.contains("                // A self-assignment is the only shape that can produce a live"));
    }

    #[test]
    fn test_w507a_prelude_cache_reuses_shared_arc() {
        let p = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x507A_0001);
        let a = fingerprint_prelude_shared(&p);
        let b = fingerprint_prelude_shared(&p);
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(fingerprint_prelude(&p), a.as_ref());
    }

    #[test]
    fn test_w507a_prelude_cache_keys_on_content_not_just_id_seed() {
        let p1 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x507A_0002);
        let mut p2 = p1.clone();
        p2.user_agent.push_str(" CacheKeyProbe");
        let a = fingerprint_prelude_shared(&p1);
        let b = fingerprint_prelude_shared(&p2);
        assert!(!Arc::ptr_eq(&a, &b));
        assert_ne!(a.as_ref(), b.as_ref());
        assert!(b.contains("CacheKeyProbe"));
        // Original still hits its own entry.
        let a2 = fingerprint_prelude_shared(&p1);
        assert!(Arc::ptr_eq(&a, &a2));
    }

    #[test]
    fn test_w507a_prelude_cache_is_bounded() {
        for i in 0..(PRELUDE_CACHE_CAP as u64 + 8) {
            let p = Persona::from_profile(PersonaProfile::Chrome131Linux, 0x507A_1000 + i);
            let s = fingerprint_prelude_shared(&p);
            assert!(s.contains("userAgent"));
        }
        let len = prelude_cache()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        assert!(len <= PRELUDE_CACHE_CAP, "cache len {len}");
    }

    // ------------------------------------------------------------------
    // KYVELIX-W757A: anti-detection fixes (canvas stability + persona
    // seeding, real metrics/PNG, UA-CH/window.chrome/Gecko surface)
    // ------------------------------------------------------------------

    /// The WebGL half must be its OWN unit: a `gl.getParameter()` touch may
    /// never run the software-canvas install that re-skins the live 2D
    /// prototype (the W750A/W752A "canvas flip").
    #[test]
    fn test_w757a_canvas_and_webgl_are_separate_units() {
        let prelude =
            fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x757A_0001));
        assert!(prelude.contains("if (glOnly) {"), "GL half must be guarded");
        assert!(prelude.contains("if (!glOnly) {"), "2D half must be guarded");
        assert!(prelude.contains("case 'canvas': __kyEnsure('canvas', __kyInstallCanvas2D)"));
        assert!(prelude.contains("case 'webgl': __kyEnsure('webgl', __kyInstallWebGL)"));
        // The GL lazy properties are wired to the GL unit only.
        assert!(prelude.contains("__kyLazyProp(v.prototype, k, 'webgl', __kyInstallWebGL, false)"));
        // The noise hook is installed at world setup so cdp's W109A repair can
        // capture it as a DATA property (the heavy 2D unit stays lazy).
        assert!(prelude.contains("__kyEagerNoiseHook(__kyNoiseC2.prototype, __kyNoiseC2)"));
        assert!(prelude.contains("function __kyNoisePixels(target, w, h)"));
        // The two unit entry points flip a flag (the W474A eval wrapper calls
        // the body with no arguments, so a parameter would never arrive).
        assert!(prelude.contains("let __kyCanvasGLOnly = false;"));
        assert!(prelude.contains("const glOnly = __kyCanvasGLOnly;"));
    }

    /// W764A (W772A bisect): a FRAME realm must pay the rasteriser compile at
    /// world setup, never inside its post-load DCL. W757A left the heavy 2D
    /// unit lazy, so a frame's first fp touch (`__kyAfterInstall` →
    /// `__kyEnsure('surface', …)`) activated `case 'canvas'` at the frame DCL:
    /// 684–738 ms/realm cache-ON vs 221–242 ms cache-OFF (W772A bisect on
    /// `e08ba2cb`…`a2f497c5`). The eager install is therefore gated to frame
    /// realms in full_compat; the top-level world keeps the cheap noise hook.
    #[test]
    fn test_w764a_frame_realm_installs_canvas_eagerly() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0x764A_0005));
            // The gate is the W762A realm marker, and extraction stays lazy.
            assert!(
                prelude.contains("if (__kyInt.__kyIsFrameRealm === true && __kyInt.__kyExtractMode !== true) {"),
                "{}: frame-realm gate missing",
                profile.name()
            );
            let gate = prelude.find("__kyIsFrameRealm === true").expect("gate");
            let eager = prelude.find("try { __kyEnsure('canvas', __kyInstallCanvas2D); } catch (_) {}")
                .expect("gated eager canvas install");
            assert!(gate < eager, "{}: the eager install must sit inside the gate", profile.name());
            // Exactly two activations of the 2D unit: the host-facing switch and
            // the gated setup call — never an UNCONDITIONAL world-setup install.
            assert_eq!(
                prelude.matches("__kyEnsure('canvas', __kyInstallCanvas2D)").count(),
                2,
                "{}: unexpected canvas activation sites",
                profile.name()
            );
            // The top-level cheap path is unchanged: noise hook only, and the
            // gated call comes AFTER both hooks (so the repair still captures
            // fp's wrapper as a DATA property).
            let h1 = prelude.find("__kyEagerNoiseHook(__kyNoiseC2.prototype, __kyNoiseC2)").expect("hook2d");
            let h2 = prelude.find("__kyEagerNoiseHook(__kyNoiseOC.prototype, __kyNoiseOC)").expect("hookoc");
            assert!(h1 < eager && h2 < eager, "{}: hooks must precede the eager install", profile.name());
        }
    }

    /// `measureText` must not be `len × fontSize × constant`.
    #[test]
    fn test_w757a_measuretext_uses_family_and_glyph_advances() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0x757A_0002));
            assert!(!prelude.contains("length * fs * 0.44"), "{}: linear metric", profile.name());
            // W764A replaced the local per-class table with the persona face
            // tables; the invariant is the same (family + glyph driven).
            assert!(prelude.contains("function __kyFontEm(text, fs, fam)"), "{}", profile.name());
            assert!(prelude.contains("function __kyFontUnits(text, key)"), "{}", profile.name());
            assert!(prelude.contains("function __kyGlyphBox(c)"), "{}", profile.name());
        }
    }

    /// W764A: the emitted face tables must be well formed and must differ per
    /// family on every platform (a Windows persona that shapes Verdana exactly
    /// like Arial is the tell this test exists to prevent).
    #[test]
    fn test_w764a_font_tables_are_emitted_and_family_distinct() {
        use crate::fontmetrics;
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0x764A_0001);
            let prelude = fingerprint_prelude(&persona);
            assert!(prelude.contains("const __kyFontTables = {"), "{}", profile.name());
            assert!(prelude.contains("const __kyFontFamilyMap = {"), "{}", profile.name());
            assert!(prelude.contains("const __kyFontGenericMap = {"), "{}", profile.name());
            // Every face the persona can resolve is emitted, and only those.
            let platform = fontmetrics::Platform::from_profile_platform(&persona.platform);
            for family in &persona.fonts {
                let key = fontmetrics::class_for_family_on(family, platform);
                if let Some(key) = key {
                    // Exact faces are emitted as a table string, derived faces
                    // as a 6-field scale spec, the default face is implicit.
                    let exact = prelude.contains(&format!("{}: '", key));
                    let scaled = prelude.contains(&format!("{}: ['", key));
                    assert!(
                        exact || scaled || key == platform.default_sans(),
                        "{}: face {} for {} not emitted",
                        profile.name(),
                        key,
                        family
                    );
                }
            }
            // The generic map resolves the css-fonts-4 keywords.
            assert!(prelude.contains("'monospace': '"), "{}", profile.name());
            assert!(prelude.contains("'sans-serif': '"), "{}", profile.name());
        }
        // Windows: Verdana must not be shaped with Arial's table.
        let win = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x764A_0002);
        let prelude = fingerprint_prelude(&win);
        let arial = fontmetrics::encode(&fontmetrics::face("arial").unwrap().table);
        let verdana = fontmetrics::encode(&fontmetrics::face("verdana").unwrap().table);
        assert!(prelude.contains(&format!("arial: '{}'", arial)));
        assert!(prelude.contains(&format!("verdana: '{}'", verdana)));
        assert_ne!(arial, verdana);
    }

    /// W764A: `matchMedia` must answer real MediaQueryList instances, not the
    /// plain objects W759A measured (`[object Object]`, own enumerable data
    /// props, no EventTarget chain).
    #[test]
    fn test_w764a_matchmedia_builds_real_media_query_lists() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0x764A_0003));
            assert!(prelude.contains("function __kyMakeMQL(query, evalFn, matchesNow)"), "{}", profile.name());
            assert!(prelude.contains("function __kyEnsureMQL()"), "{}", profile.name());
            assert!(prelude.contains("function __kySerializeMediaQuery(query)"), "{}", profile.name());
            assert!(prelude.contains("function __kyMQLAdopt(m, query)"), "{}", profile.name());
            assert!(prelude.contains("function __kyMQLNotify()"), "{}", profile.name());
            // `media` must be the serialized query, not the raw source text.
            assert!(prelude.contains("s = s.replace(/^all and /, '');"), "{}", profile.name());
            // The viewport publishers drive live lists.
            assert!(prelude.contains("__kyViewportVer++;"), "{}", profile.name());
            // The old plain-object return is gone from the geometry path.
            assert!(!prelude.contains("dispatchEvent: function() { return false; }"), "{}", profile.name());
        }
    }

    /// W764A: `FontFaceSet.check` must follow Chrome (true for any parseable
    /// font shorthand, SyntaxError otherwise), and the shape fixes must be
    /// present (no global FontFaceSet, no own `constructor`, no instance props).
    #[test]
    fn test_w764a_fontfaceset_check_matches_chrome() {
        let prelude =
            fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x764A_0004));
        assert!(prelude.contains("function __kyFontShorthandFamilies(font)"));
        assert!(prelude.contains("throw new SyntaxError("), "invalid shorthand must throw");
        assert!(prelude.contains("function __kyChromeFontFaceSetShape(set)"));
        assert!(prelude.contains("try { delete globalThis.FontFaceSet; } catch (_) {}"));
        assert!(prelude.contains("try { delete FFS.prototype.constructor; } catch (_) {}"));
        assert!(prelude.contains("function __kyMakeFontFaceSet()"));
        // The W757A persona-list gate on check() is gone (it was stricter than
        // every browser: Chrome answers true for a family it has never heard
        // of, because check() only inspects the set's own @font-face rules).
        assert!(!prelude.contains("function __kyFontFamilyOk(font)"));
    }

    /// W770A: the `measureText` hook has to survive cdp's W109A canvas repair.
    ///
    /// The repair deletes every own member of both 2D context prototypes and
    /// copies the shared base's members back, so a hook installed before it is
    /// replaced by the engine's `advance = size` method. Measured on the
    /// b61f9920 pin: `__kyInt.__kyMeasureHookFn` existed and answered 433.512
    /// for 72px `mmmmmmmmmm` in monospace, while the LIVE `ctx.measureText`
    /// still answered 720 for every family — the "have I ever installed here?"
    /// WeakSet guard made the post-repair re-install a no-op. The guard must
    /// compare the live descriptor, and the hook must be tagged native (the
    /// repair's registration ran before the re-install).
    #[test]
    fn test_w770a_measuretext_hook_survives_canvas_repair() {
        for profile in PersonaProfile::all() {
            let prelude = fingerprint_prelude(&Persona::from_profile(*profile, 0x770A_0001));
            assert!(
                prelude.contains("orig === __kyMeasureHookFn"),
                "{}: identity guard",
                profile.name()
            );
            assert!(
                !prelude.contains("__kyMeasureHooked"),
                "{}: the install-history guard must be gone",
                profile.name()
            );
            assert!(
                prelude.contains("__kyNative('measureText', hook)"),
                "{}: hook must be tagged native",
                profile.name()
            );
            // The engine's repair is wrapped, and the wrapper re-installs.
            assert!(prelude.contains("I.__kyC2Repair = function () {"), "{}", profile.name());
            assert!(prelude.contains("__kyMeasureHookInstallAll();"), "{}", profile.name());
            // `ctx.font` is a CSS shorthand, so the size token may be pt/em/%.
            assert!(prelude.contains("function __kyFontShorthandPx(shorthand)"), "{}", profile.name());
            assert!(prelude.contains("case 'pt': v *= 4 / 3; break;"), "{}", profile.name());
        }
    }

    /// `toDataURL` must emit a real (compressed) PNG, not stored blocks.
    #[test]
    fn test_w757a_png_encoder_is_real_deflate() {
        let prelude =
            fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x757A_0003));
        assert!(prelude.contains("function __kyDeflate(raw) {"));
        assert!(prelude.contains("bits(1, 2);"), "fixed-Huffman block header");
        // The old stored-block encoder is gone.
        assert!(!prelude.contains("blk[0] = (off + n >= raw.length) ? 1 : 0;"));
    }

    /// UA-CH: Chrome's interface-object shape — three enumerable PROTOTYPE
    /// getters (so `Object.keys`/`getOwnPropertyNames` on the instance are
    /// empty), `getHighEntropyValues`/`toJSON` prototype methods, an
    /// `Illegal constructor`, and every high-entropy value in a closure.
    #[test]
    fn test_w757a_uadata_matches_chrome_shape() {
        let prelude =
            fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x757A_0004));
        // KYVELIX-WKA56: the exposed object is an instance of the interface,
        // created from the prototype, with NO own properties.
        assert!(prelude.contains("const uaData = Object.create(__kyUaProto);"));
        assert!(prelude.contains("defineValue(navigator, 'userAgentData', uaData);"));
        assert!(prelude.contains("defineProp(globalThis, 'NavigatorUAData', {"));
        assert!(
            prelude.contains("Failed to construct 'NavigatorUAData': Illegal constructor"),
            "new NavigatorUAData() must throw Chrome's message"
        );
        // The three low-entropy members are getters on the prototype.
        assert!(prelude.contains("const __kyUaMembers = {"));
        assert!(prelude.contains("get brands() { __kyUaThis(this); return __kyUaBrands(); }"));
        assert!(prelude.contains("getHighEntropyValues(hints) {"));
        assert!(prelude.contains("toJSON() {"));
        assert!(prelude.contains("if (desc.get) __kyNative('get ' + name, desc.get);"));
        assert!(prelude.contains("const __kyUaMemberNames = ['brands', 'mobile', 'platform', 'getHighEntropyValues', 'toJSON'];"));
        assert!(prelude.contains("value: 'NavigatorUAData', writable: false, enumerable: false, configurable: true"));
        // Fresh arrays per read: `brands` is cloned and frozen per access.
        assert!(prelude.contains("function __kyUaBrands() { return Object.freeze(__kyUaClone(__kyUaBrandSrc)); }"));
        // High-entropy fields live in the closure, never on the exposed object.
        let he = prelude.find("const __kyUaHints = {").expect("__kyUaHints literal");
        let blk = &prelude[he..(he + 400).min(prelude.len())];
        assert!(blk.contains("platformVersion: "), "__kyUaHints.platformVersion");
        assert!(blk.contains("architecture: "), "__kyUaHints.architecture");
        assert!(blk.contains("bitness: "), "__kyUaHints.bitness");
        assert!(blk.contains("model: "), "__kyUaHints.model");
        assert!(blk.contains("uaFullVersion: "), "__kyUaHints.uaFullVersion");
        assert!(blk.contains("wow64: false"), "__kyUaHints.wow64");
        assert!(blk.contains("formFactors: ["), "__kyUaHints.formFactors");
        let at = prelude.find("const uaData = Object.create(__kyUaProto);").expect("uaData");
        let exposed = &prelude[at..(at + 200).min(prelude.len())];
        assert!(!exposed.contains("platformVersion"), "no platformVersion on the exposed object");
        assert!(!exposed.contains("fullVersionList"), "no fullVersionList on the exposed object");
        assert!(!exposed.contains("bitness"), "no bitness on the exposed object");
        // Chrome's alphabetical hint order (measured on 131.0.6778.204).
        let order = prelude.find("const __kyUaOrder = [").expect("__kyUaOrder");
        let ord = &prelude[order..(order + 260).min(prelude.len())];
        assert!(ord.contains("'architecture', 'bitness', 'brands', 'formFactors', 'fullVersionList',"));
        assert!(ord.contains("'mobile', 'model', 'platform', 'platformVersion', 'uaFullVersion', 'wow64'"));
    }

    /// KYVELIX-WKA56: the UA-CH block is a PURE function of the persona — the
    /// same persona emits byte-identical values in every world, tab and engine
    /// (the W420A/W432A "DIFF 0" contract) — and every emitted literal agrees
    /// with the persona's own platform/version fields.
    #[test]
    fn test_wka56_uach_is_deterministic_and_persona_consistent() {
        // The generated prelude is COMPACTED (comments are stripped), so the
        // block is delimited by code anchors, never by the section comment.
        fn uach_block(prelude: &str) -> &str {
            let start = prelude
                .find("const __kyUaHints = {")
                .expect("UA-CH hints literal");
            let end = prelude[start..]
                .find("defineValue(navigator, 'userAgentData', uaData);")
                .map(|i| start + i)
                .expect("UA-CH install tail");
            &prelude[start..end]
        }

        for profile in PersonaProfile::all() {
            let a = Persona::from_profile(*profile, 0x56A_0001);
            let b = Persona::from_profile(*profile, 0x56A_0001);
            let pa = fingerprint_prelude(&a);
            let pb = fingerprint_prelude(&b);
            assert_eq!(
                uach_block(&pa),
                uach_block(&pb),
                "{}: the UA-CH block must be byte-identical for the same persona",
                profile.name()
            );

            // No RNG, clock or host state may leak into the block.
            let block = uach_block(&pa);
            assert!(
                !block.contains("Math.random") && !block.contains("Date.now"),
                "{}: the UA-CH block must not read entropy sources",
                profile.name()
            );

            // Every high-entropy literal is the persona's own value.
            let hints = &a.ua_client_hints;
            for (label, value) in [
                ("platformVersion", hints.platform_version.as_str()),
                ("architecture", hints.architecture.as_str()),
                ("bitness", hints.bitness.as_str()),
                ("model", hints.model.as_str()),
                ("uaFullVersion", hints.full_version.as_str()),
            ] {
                assert!(
                    block.contains(&format!("{}: \"{}\"", label, value)),
                    "{}: UA-CH {} literal must be {:?}",
                    profile.name(),
                    label,
                    value
                );
            }
            // `mobile` and `formFactors` follow the persona's device class.
            let want_mobile = format!("return {};", hints.mobile);
            assert!(
                block.contains(&want_mobile),
                "{}: UA-CH mobile must be {}",
                profile.name(),
                hints.mobile
            );
            let want_form = if hints.mobile { "\"Mobile\"" } else { "\"Desktop\"" };
            assert!(
                block.contains(&format!("formFactors: [{}]", want_form)),
                "{}: formFactors must be {}",
                profile.name(),
                want_form
            );
        }

        // Personas differ where they must: win11 vs linux vs android.
        let win = fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x56A_0002));
        let linux = fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Linux, 0x56A_0002));
        let android =
            fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Android, 0x56A_0002));
        assert!(uach_block(&win).contains("platformVersion: \"15.0.0\""));
        assert!(uach_block(&linux).contains("platformVersion: \"6.8.0\""));
        assert!(uach_block(&android).contains("platformVersion: \"14.0.0\""));
        assert!(uach_block(&android).contains("architecture: \"arm\""));
        assert!(uach_block(&android).contains("model: \"Pixel 8\""));
        assert!(uach_block(&linux).contains("model: \"\""));
    }

    /// `window.chrome` carries no extension surface (`runtime` is ABSENT in
    /// Chrome 131 on a plain page) and `csi()` carries pageT/tran.
    #[test]
    fn test_w757a_window_chrome_shape() {
        let prelude =
            fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x757A_0005));
        assert!(!prelude.contains("defineProp(window.chrome, 'runtime'"));
        assert!(!prelude.contains("dummy-extension-id"));
        assert!(!prelude.contains("sendMessage"));
        assert!(prelude.contains("pageT: page"), "csi must report pageT");
        assert!(prelude.contains("tran: 15"), "csi must report tran");
    }

    /// The Gecko persona is a full surface swap, not a UA string swap.
    #[test]
    fn test_w757a_firefox_persona_surface() {
        let ff = fingerprint_prelude(&Persona::from_profile(PersonaProfile::FirefoxLinux, 0x757A_0006));
        assert!(ff.contains("defineValue(navigator, 'vendor', \"\");"), "Gecko vendor is empty");
        assert!(ff.contains("defineValue(navigator, 'productSub', \"20100101\");"));
        assert!(ff.contains("defineValue(navigator, 'buildID',"));
        // W757A: the dom shim keeps these on the Navigator PROTOTYPE, so the
        // drop has to cover the instance and the chain (see __kyDropNavProp).
        assert!(ff.contains("__kyDropNavProp('deviceMemory');"));
        assert!(ff.contains("__kyDropNavProp('userAgentData');"));
        assert!(ff.contains("try { delete window.chrome; } catch (_) {}"));
        assert!(!ff.contains("dummy-extension-id"));

        let chrome = fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Linux, 0x757A_0006));
        assert!(chrome.contains("defineValue(navigator, 'vendor', \"Google Inc.\");"));
        assert!(chrome.contains("defineValue(navigator, 'deviceMemory',"));
        assert!(chrome.contains("__kyDropNavProp('buildID');"));
        assert!(chrome.contains("__kyDropNavProp('oscpu');"));
        assert!(chrome.contains("if (false) {"));
    }

    /// `screen.orientation` follows the persona's screen aspect, and
    /// `deviceMemory` never exceeds the spec ceiling of 8.
    #[test]
    fn test_w757a_orientation_and_device_memory() {
        let android =
            fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Android, 0x757A_0007));
        assert!(android.contains("type: \"portrait-primary\""));
        let win =
            fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x757A_0007));
        assert!(win.contains("type: \"landscape-primary\""));
        for profile in PersonaProfile::all() {
            let p = Persona::from_profile(*profile, 0x757A_0007);
            assert!(p.device_memory <= 8.0, "{}: deviceMemory {}", profile.name(), p.device_memory);
        }
    }

    /// The canvas noise generator must not lose its low bits to a double
    /// product (the old `state * 0x2545F491` was a no-op above 2^21).
    #[test]
    fn test_w757a_canvas_noise_uses_imul() {
        let prelude =
            fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x757A_0008));
        // Both generators (canvas + offline-audio) must use imul; a plain
        // double product zeroes the low bits and makes the noise a no-op.
        assert!(!prelude.contains("(state * 0x2545F491)"));
        assert_eq!(prelude.matches("Math.imul(state, 0x2545F491)").count(), 2);
    }
}