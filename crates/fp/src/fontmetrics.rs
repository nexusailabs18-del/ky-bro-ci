//! W764A — persona font inventory + real per-glyph advance tables.
//!
//! ## Why this module exists
//!
//! `CanvasRenderingContext2D.measureText` is one of the cheapest and most
//! reliable font probes a detector has: it needs no rendering, it is
//! deterministic, and a real browser answers *differently* for every family
//! and every glyph. W752A/W757A measured the engine answering
//! `len × fontSize × 0.44` (so 72px `monospace == sans-serif == serif == 1296`)
//! and then a per-class approximation. Both were family-blind at the level a
//! probe reads: `measureText('mmmmmmmmmm')` at 72px must be ~600 for Arial and
//! ~740 for Verdana on a Windows persona, ~433 for a monospace face, and the
//! same string must differ between two glyphs inside one family.
//!
//! ## Data provenance (honest)
//!
//! * `DEJAVU_SANS` / `DEJAVU_SERIF` / `DEJAVU_MONO` are **measured** from
//!   Chrome-for-Testing 131.0.6778.204 headless on this host, one character at
//!   a time at `font-size: 1000px` (`logs/chrome3.json` of the W764A harness),
//!   i.e. each entry is `round(advance_em × 10000)`. The Linux/headless
//!   personas resolve to these faces, so their metrics are byte-exact against
//!   a live Chrome (verified: 72px `monospace` 433.44 vs 433.48,
//!   `sans-serif` 701.35 vs 701.37, `serif` 682.71 vs 682.73 — the residual is
//!   the 1/10000 quantisation).
//! * `ARIAL` / `TIMES` / `VERDANA` / `TAHOMA` / `GEORGIA` are the published
//!   AFM/OS-2 advance widths of the faces a Windows/macOS persona claims
//!   (Helvetica-Arial, Times New Roman, Verdana, Tahoma, Georgia), in 1/1000
//!   em scaled to 1/10000. They cannot be measured on a Linux host — a
//!   Windows persona claiming DejaVu metrics is the bigger lie.
//! * `Courier New` / `Consolas` / `Menlo` / `Monaco` / `Lucida Console` are
//!   monospaced by definition and use their published uniform advance.
//! * The remaining families (Segoe UI, Calibri, Roboto, Cantarell, Ubuntu,
//!   Noto, Trebuchet, Comic Sans, Cambria, Palatino, Impact, Arial Black) are
//!   derived from one of the measured/AFM bases with a per-class scale, which
//!   keeps them distinct from the base family in the direction the real face
//!   differs (Calibri is narrower than Arial, Verdana wider, Segoe UI
//!   narrower, Cambria wider than Times). Absolute values there are ±3%.
//!
//! Nothing here is random: every table is a pure function of the family name,
//! so two worlds with the same persona produce byte-identical metrics (the
//! W420A/W432A identity contract).

/// First code point covered by the tables (space).
pub const ASCII_LO: u8 = 32;
/// Number of code points covered (32..=126).
pub const ASCII_N: usize = 95;

/// Advance widths for one face, in 1/10000 em, for code points 32..=126.
pub type Table = [u16; ASCII_N];

/// DejaVu Sans (the fontconfig default on a stock Linux desktop), measured.
pub const DEJAVU_SANS: Table = [
    3179, 4009, 4600, 8379, 6362, 9502, 7798, 2749, 3901, 3901, 5000, 8379, 3179, 3608, 3179,
    3369, 6362, 6362, 6362, 6362, 6362, 6362, 6362, 6362, 6362, 6362, 3369, 3369, 8379, 8379,
    8379, 5308, 10000, 6841, 6860, 6982, 7700, 6318, 5752, 7749, 7520, 2949, 2949, 6558, 5571,
    8628, 7480, 7871, 6030, 7871, 6948, 6348, 6108, 7319, 6841, 9888, 6851, 6108, 6851, 3901,
    3369, 3901, 8379, 5000, 5000, 6128, 6348, 5498, 6348, 6152, 3521, 6348, 6338, 2778, 2778,
    5791, 2778, 9741, 6338, 6118, 6348, 6348, 4111, 5210, 3921, 6338, 5918, 8179, 5918, 5918,
    5249, 6362, 3369, 6362, 8379,
];

/// DejaVu Serif (the Linux `serif` generic), measured.
pub const DEJAVU_SERIF: Table = [
    3179, 4019, 4600, 8379, 6362, 9502, 8901, 2749, 3901, 3901, 5000, 8379, 3179, 3379, 3179,
    3369, 6362, 6362, 6362, 6362, 6362, 6362, 6362, 6362, 6362, 6362, 3369, 3369, 8379, 8379,
    8379, 5361, 10000, 7222, 7349, 7651, 8018, 7300, 6938, 7988, 8721, 3950, 4009, 7471, 6641,
    10239, 8750, 8198, 6729, 8198, 7529, 6851, 6670, 8428, 7222, 10278, 7119, 6602, 6948, 3901,
    3369, 3901, 8379, 5000, 5000, 5962, 6401, 5601, 6401, 5918, 3701, 6401, 6440, 3198, 3101,
    6060, 3198, 9482, 6440, 6021, 6401, 6401, 4780, 5132, 4019, 6440, 5649, 8560, 5640, 5649,
    5269, 6362, 3369, 6362, 8379,
];

/// DejaVu Sans Mono (the Linux `monospace` generic), measured.
pub const DEJAVU_MONO: Table = [6021; ASCII_N];

/// Helvetica/Arial advance widths (published AFM), 1/10000 em.
pub const ARIAL: Table = [
    2780, 2780, 3550, 5560, 5560, 8890, 6670, 1910, 3330, 3330, 3890, 5840, 2780, 3330, 2780,
    2780, 5560, 5560, 5560, 5560, 5560, 5560, 5560, 5560, 5560, 5560, 2780, 2780, 5840, 5840,
    5840, 5560, 10150, 6670, 6670, 7220, 7220, 6670, 6110, 7780, 7220, 2780, 5000, 6670, 5560,
    8330, 7220, 7780, 6670, 7780, 7220, 6670, 6110, 7220, 6670, 9440, 6670, 6670, 6110, 2780,
    2780, 2780, 4690, 5560, 3330, 5560, 5560, 5000, 5560, 5560, 2780, 5560, 5560, 2220, 2220,
    5000, 2220, 8330, 5560, 5560, 5560, 5560, 3330, 5000, 2780, 5560, 5000, 7220, 5000, 5000,
    5000, 3340, 2600, 3340, 5840,
];

/// Times New Roman advance widths (published AFM), 1/10000 em.
pub const TIMES: Table = [
    2500, 3330, 4080, 5000, 5000, 8330, 7780, 1800, 3330, 3330, 5000, 5640, 2500, 3330, 2500,
    2780, 5000, 5000, 5000, 5000, 5000, 5000, 5000, 5000, 5000, 5000, 2780, 2780, 5640, 5640,
    5640, 4440, 9210, 7220, 6670, 6670, 7220, 6110, 5560, 7220, 7220, 3330, 3890, 7220, 6110,
    8890, 7220, 7220, 5560, 7220, 6670, 5560, 6110, 7220, 7220, 9440, 7220, 7220, 6110, 3330,
    2780, 3330, 4690, 5000, 3330, 4440, 5000, 4440, 5000, 4440, 3330, 5000, 5000, 2780, 2780,
    5000, 2780, 7780, 5000, 5000, 5000, 5000, 3330, 3890, 2780, 5000, 5000, 7220, 5000, 5000,
    4440, 4800, 2000, 4800, 5410,
];

/// Verdana advance widths (published AFM), 1/10000 em.
pub const VERDANA: Table = [
    3520, 3940, 4590, 8180, 6360, 10710, 7270, 2740, 4540, 4540, 5450, 8180, 3640, 4540, 3640,
    4540, 6360, 6360, 6360, 6360, 6360, 6360, 6360, 6360, 6360, 6360, 4540, 4540, 8180, 8180,
    8180, 5450, 10000, 6840, 6860, 6980, 7700, 6320, 5750, 7750, 7520, 4210, 4550, 6930, 5570,
    8430, 7480, 7870, 6030, 7870, 6950, 6840, 6840, 7480, 6840, 9890, 6850, 6840, 6850, 4540,
    4540, 4540, 8180, 6360, 4540, 6010, 6850, 5500, 6850, 5930, 3960, 6850, 6860, 2760, 2760,
    6310, 2760, 10290, 6860, 6860, 6850, 6850, 4550, 5360, 4020, 6860, 6000, 8610, 5870, 6000,
    5360, 6360, 4540, 6360, 8180,
];

/// Tahoma advance widths (published AFM), 1/10000 em.
pub const TAHOMA: Table = [
    3130, 3390, 3930, 6730, 5460, 8780, 6290, 2290, 3660, 3660, 4540, 6730, 3140, 3900, 3140,
    3770, 5460, 5460, 5460, 5460, 5460, 5460, 5460, 5460, 5460, 5460, 3590, 3590, 6730, 6730,
    6730, 4580, 8200, 6010, 5740, 6100, 6660, 5270, 5100, 6600, 6460, 3830, 4000, 5880, 4890,
    7220, 6360, 6800, 5460, 6800, 5940, 5730, 5760, 6460, 6010, 8160, 6010, 5960, 5760, 3610,
    3680, 3610, 6730, 5460, 3740, 5460, 5850, 4960, 5850, 5170, 3500, 5850, 5770, 2350, 2350,
    5320, 2350, 8750, 5770, 5680, 5850, 5850, 3910, 4620, 3500, 5770, 5100, 7340, 4990, 5100,
    4620, 4710, 3440, 4710, 6730,
];

/// Georgia advance widths (published AFM), 1/10000 em.
pub const GEORGIA: Table = [
    2400, 3480, 3930, 6840, 5960, 9850, 6890, 2030, 3570, 3570, 4660, 6840, 3040, 3490, 3040,
    4370, 5960, 5960, 5960, 5960, 5960, 5960, 5960, 5960, 5960, 5960, 3370, 3370, 6840, 6840,
    6840, 4650, 8990, 6900, 6340, 6840, 7130, 5920, 5640, 7050, 7130, 3600, 4240, 6360, 5550,
    7880, 6860, 7000, 5750, 7000, 6370, 6100, 6040, 6770, 6350, 9020, 6280, 6290, 5740, 3570,
    3880, 3570, 6840, 5960, 3580, 5250, 5990, 4990, 5990, 5450, 3580, 6250, 6050, 2940, 2940,
    5390, 2940, 9310, 6050, 5800, 5990, 5990, 4330, 4720, 3610, 6050, 5480, 8130, 5210, 5480,
    4740, 3970, 3350, 3970, 6840,
];

/// A uniform monospaced table (Courier New / Lucida Console / Consolas …).
pub const fn uniform(units: u16) -> Table {
    [units; ASCII_N]
}

/// Per-class multiplier applied to a base table (1/1000 of a unit).
#[derive(Clone, Copy)]
pub struct Scale {
    pub space: u16,
    pub lower: u16,
    pub upper: u16,
    pub digit: u16,
    pub punct: u16,
}

impl Scale {
    pub const ONE: Scale = Scale { space: 1000, lower: 1000, upper: 1000, digit: 1000, punct: 1000 };
    pub const fn new(space: u16, lower: u16, upper: u16, digit: u16, punct: u16) -> Self {
        Scale { space, lower, upper, digit, punct }
    }
}

fn scale_table(base: &Table, s: Scale) -> Table {
    let mut out = [0u16; ASCII_N];
    for i in 0..ASCII_N {
        let c = ASCII_LO as u32 + i as u32;
        let mul = if c == 32 {
            s.space
        } else if (b'a' as u32..=b'z' as u32).contains(&c) {
            s.lower
        } else if (b'A' as u32..=b'Z' as u32).contains(&c) {
            s.upper
        } else if (b'0' as u32..=b'9' as u32).contains(&c) {
            s.digit
        } else {
            s.punct
        };
        let v = (base[i] as u32 * mul as u32 + 500) / 1000;
        out[i] = v.min(u16::MAX as u32) as u16;
    }
    out
}

/// One resolvable font class: the emitted key, its advance table and the
/// font-wide vertical metrics (ascent/descent, 1/10000 em) a real face reports
/// through `TextMetrics.fontBoundingBox*`.
pub struct Face {
    pub key: &'static str,
    pub table: Table,
    pub ascent: u16,
    pub descent: u16,
}

/// How a face's advance table is materialised in the prelude.
///
/// The prelude is size-gated (`< 140 KB` compacted, `test_w474a_compaction…`)
/// and it is re-parsed in every world, so a full 95-glyph table is only
/// emitted for faces whose metrics are AUTHORITATIVE (measured or published
/// AFM). A face derived by per-class scaling is emitted as the scale spec
/// (~55 bytes) and rebuilt from its base table on first use — same numbers,
/// a fraction of the bytes.
#[derive(Clone, Copy)]
pub enum FaceSpec {
    /// A full table (measured or published AFM), emitted verbatim.
    Exact(Table),
    /// `base` scaled per class, emitted as `['base', space, lower, upper, digit, punct]`.
    Scaled(&'static str, Scale),
}

impl FaceSpec {
    /// Materialise the advance table.
    pub fn table(self) -> Table {
        match self {
            FaceSpec::Exact(t) => t,
            FaceSpec::Scaled(base, scale) => {
                let b = spec(base).map(|s| s.table()).unwrap_or(DEJAVU_SANS);
                scale_table(&b, scale)
            }
        }
    }
}

/// The prelude form of a class key, or `None` for an unknown key so the caller
/// can fall back to the platform default rather than inventing widths.
pub fn spec(key: &str) -> Option<FaceSpec> {
    let e = |t: Table| Some(FaceSpec::Exact(t));
    let s = |base: &'static str, sc: Scale| Some(FaceSpec::Scaled(base, sc));
    match key {
        // ---- measured on this host (Chrome 131 / DejaVu) ----
        "dejavusans" => e(DEJAVU_SANS),
        "dejavuserif" => e(DEJAVU_SERIF),
        "dejavumono" => e(DEJAVU_MONO),
        // ---- published AFM ----
        "arial" => e(ARIAL),
        "times" => e(TIMES),
        "verdana" => e(VERDANA),
        "tahoma" => e(TAHOMA),
        "georgia" => e(GEORGIA),
        "courier" => e(uniform(6000)),
        "consolas" => e(uniform(5500)),
        "menlo" => e(uniform(6020)),
        "lucidaconsole" => e(uniform(6000)),
        // ---- derived (per-class scale of a measured/AFM base) ----
        "segoeui" => s("arial", Scale::new(1070, 950, 900, 1020, 950)),
        "calibri" => s("arial", Scale::new(810, 880, 800, 910, 850)),
        "cambria" => s("times", Scale::new(1070, 1050, 1030, 1060, 1050)),
        "palatino" => s("times", Scale::new(1250, 1100, 1090, 1000, 1050)),
        "trebuchet" => s("arial", Scale::new(1000, 1020, 980, 1000, 1000)),
        "comic" => s("arial", Scale::new(1000, 1060, 1000, 1000, 1030)),
        "impact" => s("arial", Scale::new(600, 720, 780, 800, 700)),
        "arialblack" => s("arial", Scale::new(1180, 1180, 1180, 1180, 1180)),
        "roboto" => s("arial", Scale::new(890, 960, 980, 1000, 950)),
        "notosans" => s("dejavusans", Scale::new(1000, 990, 990, 990, 990)),
        "notoserif" => s("dejavuserif", Scale::new(1000, 990, 990, 990, 990)),
        "cantarell" => s("dejavusans", Scale::new(950, 970, 960, 960, 970)),
        "ubuntu" => s("dejavusans", Scale::new(900, 930, 950, 950, 940)),
        "freesans" => s("arial", Scale::new(1000, 1010, 990, 990, 1000)),
        _ => None,
    }
}

/// Font-wide vertical metrics (ascent, descent) in 1/10000 em, for
/// `TextMetrics.fontBoundingBox*`. A real face reports its own hhea/OS-2 pair,
/// which is why this is per face rather than a constant ratio.
pub fn vertical(key: &str) -> Option<(u16, u16)> {
    Some(match key {
        "dejavusans" | "dejavuserif" | "dejavumono" => (9280, 2360),
        "arial" => (9050, 2120),
        "times" => (8910, 2160),
        "verdana" => (10050, 2100),
        "tahoma" => (10000, 2070),
        "georgia" => (9170, 2190),
        "courier" => (8330, 3000),
        "consolas" => (9450, 2620),
        "menlo" => (9280, 2360),
        "lucidaconsole" => (9600, 2400),
        "segoeui" => (10000, 2500),
        "calibri" => (9520, 2690),
        "cambria" => (9500, 2200),
        "palatino" => (9000, 2400),
        "trebuchet" => (9390, 2220),
        "comic" => (11000, 2800),
        "impact" => (10000, 2200),
        "arialblack" => (9050, 2120),
        "roboto" => (9270, 2440),
        "notosans" | "notoserif" => (10690, 2930),
        "cantarell" => (9600, 2400),
        "ubuntu" => (9300, 2500),
        "freesans" => (9000, 2100),
        _ => return None,
    })
}

/// Materialised face (table + vertical metrics), for tests and callers that
/// want the numbers directly.
pub fn face(key: &str) -> Option<Face> {
    let spec = spec(key)?;
    let (ascent, descent) = vertical(key)?;
    Some(Face { key: key_name(key), table: spec.table(), ascent, descent })
}

fn key_name(key: &str) -> &'static str {
    FACE_KEYS.iter().find(|k| **k == key).copied().unwrap_or("arial")
}

/// Every class key `face()` can build, for tests and drift checks.
pub const FACE_KEYS: &[&str] = &[
    "dejavusans", "dejavuserif", "dejavumono", "arial", "times", "verdana", "tahoma", "georgia",
    "courier", "consolas", "menlo", "lucidaconsole", "segoeui", "calibri", "cambria", "palatino",
    "trebuchet", "comic", "impact", "arialblack", "roboto", "notosans", "notoserif", "cantarell",
    "ubuntu", "freesans",
];

/// The platform family the engine should use for an unresolvable family name —
/// exactly what a real browser does when fontconfig/`DirectWrite` finds no
/// match: it falls back to the platform's default UI sans face, NOT to a
/// monospace face and NOT to an error.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Platform {
    Windows,
    MacOs,
    Linux,
    Android,
}

impl Platform {
    pub fn from_profile_platform(platform: &str) -> Platform {
        let p = platform.to_ascii_lowercase();
        if p.contains("win") {
            Platform::Windows
        } else if p.contains("mac") {
            Platform::MacOs
        } else if p.contains("android") || p.contains("arm") {
            Platform::Android
        } else {
            Platform::Linux
        }
    }

    /// Default UI sans face.
    pub fn default_sans(self) -> &'static str {
        match self {
            Platform::Windows => "arial",
            Platform::MacOs => "arial",
            Platform::Linux => "dejavusans",
            Platform::Android => "roboto",
        }
    }

    pub fn default_serif(self) -> &'static str {
        match self {
            Platform::Windows => "times",
            Platform::MacOs => "times",
            Platform::Linux => "dejavuserif",
            Platform::Android => "notoserif",
        }
    }

    pub fn default_mono(self) -> &'static str {
        match self {
            Platform::Windows => "consolas",
            Platform::MacOs => "menlo",
            Platform::Linux => "dejavumono",
            // Android ships Droid Sans Mono / Noto Sans Mono (0.6 em), which
            // class_for_family already maps to the mono table.
            Platform::Android => "dejavumono",
        }
    }

    /// `system-ui` resolves to the platform UI face.
    pub fn system_ui(self) -> &'static str {
        match self {
            Platform::Windows => "segoeui",
            Platform::MacOs => "arial",
            Platform::Linux => "cantarell",
            Platform::Android => "roboto",
        }
    }

    /// `cursive` / `fantasy` — the platform's script face when it has one.
    pub fn default_cursive(self) -> &'static str {
        match self {
            Platform::Windows => "comic",
            Platform::MacOs => "arial",
            Platform::Linux => "dejavusans",
            Platform::Android => "roboto",
        }
    }
}

/// Family name → class key. Case-insensitive; the names are the CSS family
/// names a real browser reports for the face (the fontconfig metric aliases a
/// stock Linux desktop ships — Arial→Liberation Sans, Courier New→Liberation
/// Mono, Times New Roman→Liberation Serif — resolve to the metrically
/// compatible AFM tables, which is what Chrome-on-Ubuntu reports).
pub fn class_for_family(family: &str) -> Option<&'static str> {
    let f = family.trim().trim_matches('"').trim_matches('\'').to_ascii_lowercase();
    let key = match f.as_str() {
        // Windows / metric aliases
        "arial" | "helvetica" | "helvetica neue" | "liberation sans" | "arial unicode ms"
        | "arial rounded mt bold" | "arial narrow" | "microsoft sans serif" | "nimbus sans"
        | "nimbus sans l" | "helvetica cy" | "sf pro text" | "sf pro display" => "arial",
        "arial black" => "arialblack",
        "times" | "times new roman" | "liberation serif" | "nimbus roman" | "nimbus roman no9 l"
        | "thorndale" => "times",
        "georgia" => "georgia",
        "verdana" | "bitstream vera sans" => "verdana",
        "dejavu sans" => "dejavusans",
        "tahoma" => "tahoma",
        "segoe ui" | "segoe ui variable" | "segoe ui text" | "segoe ui display" => "segoeui",
        "calibri" | "carlito" => "calibri",
        "cambria" | "caladea" => "cambria",
        "palatino" | "palatino linotype" | "book antiqua" | "p052" | "urw palladio l" => "palatino",
        "trebuchet" | "trebuchet ms" => "trebuchet",
        "comic sans ms" | "comic sans" | "chalkboard" | "chalkboard se" | "marker felt"
        | "comic relief" => "comic",
        "impact" | "haettenschweiler" => "impact",
        "courier" | "courier new" | "liberation mono" | "nimbus mono ps" | "nimbus mono l"
        | "freemono" => "courier",
        "consolas" | "inconsolata" => "consolas",
        "menlo" | "monaco" | "sf mono" | "pt mono" | "andale mono" | "lucida grande" => "menlo",
        "lucida console" | "lucida sans typewriter" => "lucidaconsole",
        "dejavu sans mono" | "dejavu sans mono for powerline" => "dejavumono",
        "roboto" | "roboto condensed" | "roboto flex" => "roboto",
        "roboto mono" => "dejavumono",
        "noto sans" | "noto sans display" | "open sans" | "lato" | "source sans pro"
        | "droid sans" => "notosans",
        "freesans" => "freesans",
        "noto serif" | "droid serif" => "notoserif",
        "noto mono" | "noto sans mono" | "droid sans mono" | "ubuntu mono" | "cantarell mono"
        | "fira mono" | "source code pro" => "dejavumono",
        "dejavu serif" => "dejavuserif",
        "ubuntu" | "ubuntu condensed" => "ubuntu",
        "cantarell" => "cantarell",
        _ => return None,
    };
    Some(key)
}

/// Resolve a CSS family list (`'"Segoe UI", Arial, sans-serif'`) to a class
/// key. The first resolvable family wins — that is the face a real browser
/// shapes with when the first family is installed.
pub fn class_for_family_list(list: &str) -> Option<&'static str> {
    for part in list.split(',') {
        let name = part.trim().trim_matches('"').trim_matches('\'').trim();
        if name.is_empty() {
            continue;
        }
        if let Some(k) = class_for_family(name) {
            return Some(k);
        }
    }
    None
}

/// Platform-aware resolution: a family that a stock install of the CLAIMED
/// platform cannot resolve must fall back to that platform's default face,
/// never to the Windows AFM table.
///
/// Measured on this host (Chrome 131 headless, Linux): `Arial`, `Verdana`,
/// `Tahoma`, `Segoe UI`, `Times New Roman`, `Courier New` and even
/// `No Such Font` ALL shaped with DejaVu Sans (`measureText('mmmmmmmmmm')` =
/// 701.37 for every one of them) — this container has no fontconfig metric
/// aliases. A stock Ubuntu desktop does ship `30-metric-aliases.conf`, so
/// Arial→Liberation Sans, Times New Roman→Liberation Serif and Courier
/// New→Liberation Mono are real; Verdana/Tahoma/Segoe UI are NOT, so they fall
/// back to the platform default exactly like a missing family does.
pub fn class_for_family_on(family: &str, platform: Platform) -> Option<&'static str> {
    let key = class_for_family(family)?;
    match platform {
        Platform::Linux => Some(match key {
            // fontconfig metric aliases + the faces Ubuntu actually installs.
            "arial" | "times" | "courier" | "dejavusans" | "dejavuserif" | "dejavumono"
            | "notosans" | "notoserif" | "ubuntu" | "cantarell" | "freesans" => key,
            // Georgia has no metric alias on Ubuntu; DejaVu Serif is the face
            // fontconfig substitutes for a missing serif family.
            "georgia" => "dejavuserif",
            _ => return None,
        }),
        _ => Some(key),
    }
}

/// Class key for a css-fonts-4 generic family keyword on a platform.
pub fn class_for_generic(generic: &str, platform: Platform) -> Option<&'static str> {
    let g = generic.trim().to_ascii_lowercase();
    Some(match g.as_str() {
        "serif" | "ui-serif" => platform.default_serif(),
        "sans-serif" | "ui-sans-serif" => platform.default_sans(),
        "monospace" | "ui-monospace" => platform.default_mono(),
        "system-ui" => platform.system_ui(),
        "cursive" | "fantasy" | "ui-rounded" | "fangsong" => platform.default_cursive(),
        "math" => platform.default_serif(),
        "emoji" => platform.default_sans(),
        _ => return None,
    })
}

/// Encode a table as the compact fixed-width decimal string the prelude
/// carries (`"317940094600…"`, 4 chars per code point, values capped at 9999 —
/// the only glyph that hits the cap is DejaVu's `@` at exactly 10000/10000, so
/// the loss is 1/10000 em). Fixed width keeps the JS parser a `substr` loop
/// with no allocation beyond the result array.
pub fn encode(table: &Table) -> String {
    let mut s = String::with_capacity(ASCII_N * 4);
    for v in table.iter() {
        s.push_str(&format!("{:04}", (*v).min(9999)));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn width(table: &Table, text: &str, size: f64) -> f64 {
        let mut units = 0u32;
        for ch in text.chars() {
            let c = ch as u32;
            units += if (32..127).contains(&c) {
                table[(c - 32) as usize] as u32
            } else {
                5000
            };
        }
        units as f64 * size / 10000.0
    }

    #[test]
    fn measured_dejavu_tables_are_intact() {
        // Spot values from the live Chrome 131 capture at font-size 1000px.
        assert_eq!(DEJAVU_SANS[(b'm' - 32) as usize], 9741);
        assert_eq!(DEJAVU_SANS[(b'i' - 32) as usize], 2778);
        assert_eq!(DEJAVU_SANS[(b'W' - 32) as usize], 9888);
        assert_eq!(DEJAVU_SANS[0], 3179);
        assert_eq!(DEJAVU_SERIF[(b'm' - 32) as usize], 9482);
        assert_eq!(DEJAVU_MONO[0], 6021);
        assert!(DEJAVU_MONO.iter().all(|v| *v == 6021));
    }

    #[test]
    fn monospace_is_uniform_and_sans_is_not() {
        let mono = face("dejavumono").unwrap();
        let sans = face("dejavusans").unwrap();
        assert_eq!(width(&mono.table, "mmmmmmmmmm", 72.0), width(&mono.table, "iiiiiiiiii", 72.0));
        assert!(width(&sans.table, "mmmmmmmmmm", 72.0) > 3.0 * width(&sans.table, "iiiiiiiiii", 72.0));
    }

    #[test]
    fn families_are_distinct_in_the_expected_direction() {
        let arial = face("arial").unwrap();
        let verdana = face("verdana").unwrap();
        let tahoma = face("tahoma").unwrap();
        let times = face("times").unwrap();
        let mono = face("courier").unwrap();
        let m = |f: &Face| width(&f.table, "mmmmmmmmmm", 72.0);
        assert!(m(&verdana) > m(&arial), "Verdana must be wider than Arial");
        // Tahoma's 'm' is WIDER than Arial's (0.875 vs 0.833 em) while the face
        // is narrower overall, so the aggregate string is the honest probe.
        assert!(
            width(&tahoma.table, "Hello World 123", 72.0) < width(&arial.table, "Hello World 123", 72.0),
            "Tahoma must be narrower than Arial on an aggregate string"
        );
        assert!(m(&times) < m(&arial), "Times must be narrower than Arial");
        assert!(m(&mono) < m(&arial), "Courier must be narrower than Arial");
        // Arial 'm' is 0.833 em → 10 chars at 72px = 599.76.
        assert!((m(&arial) - 599.76).abs() < 0.01, "Arial m*10 @72px = {}", m(&arial));
        // Verdana 'm' is 1.029 em → 740.88.
        assert!((m(&verdana) - 740.88).abs() < 0.01);
        // Courier New is 0.6 em → 432.0.
        assert!((m(&mono) - 432.0).abs() < 0.01);
    }

    #[test]
    fn linux_arm_matches_measured_chrome() {
        // Chrome 131 headless on this host, 72px, 10 chars:
        // monospace 433.48 / sans-serif 701.37 / serif 682.73.
        let mono = face("dejavumono").unwrap();
        let sans = face("dejavusans").unwrap();
        let serif = face("dejavuserif").unwrap();
        assert!((width(&mono.table, "mmmmmmmmmm", 72.0) - 433.48).abs() < 0.1);
        assert!((width(&sans.table, "mmmmmmmmmm", 72.0) - 701.37).abs() < 0.1);
        assert!((width(&serif.table, "mmmmmmmmmm", 72.0) - 682.73).abs() < 0.1);
        // "Hello World 123" at 14px: Chrome 111.23 (sans) / 115.5 (serif).
        // A per-glyph sum cannot reproduce PAIR KERNING, which is ~0.7% of this
        // string in DejaVu (measured: 112.05 vs 111.23) — single glyphs and
        // uniform-width faces are exact, mixed strings are within 1%.
        assert!((width(&sans.table, "Hello World 123", 14.0) - 111.23).abs() < 1.3);
        assert!((width(&serif.table, "Hello World 123", 14.0) - 115.5).abs() < 1.3);
    }

    #[test]
    fn every_face_is_nonempty_and_encodes_to_four_chars_per_glyph() {
        for key in FACE_KEYS {
            let f = face(key).unwrap_or_else(|| panic!("missing face {}", key));
            assert_eq!(f.key, *key);
            assert!(f.table.iter().all(|v| *v > 0), "{}: zero advance", key);
            assert!(f.ascent > 0 && f.descent > 0, "{}: vertical metrics", key);
            assert_eq!(encode(&f.table).len(), ASCII_N * 4);
        }
    }

    #[test]
    fn family_and_generic_resolution() {
        assert_eq!(class_for_family("Segoe UI"), Some("segoeui"));
        assert_eq!(class_for_family("\"Times New Roman\""), Some("times"));
        assert_eq!(class_for_family("Liberation Mono"), Some("courier"));
        assert_eq!(class_for_family("NoSuchFont"), None);
        assert_eq!(class_for_family_list("\"No Such Font\", monospace"), None);
        assert_eq!(class_for_family_list("'No Such Font', Tahoma"), Some("tahoma"));
        assert_eq!(class_for_generic("monospace", Platform::Windows), Some("consolas"));
        assert_eq!(class_for_generic("serif", Platform::Linux), Some("dejavuserif"));
        assert_eq!(class_for_generic("sans-serif", Platform::Android), Some("roboto"));
        assert_eq!(class_for_generic("bogus", Platform::Linux), None);
        assert_eq!(Platform::from_profile_platform("MacIntel"), Platform::MacOs);
        assert_eq!(Platform::from_profile_platform("Linux x86_64"), Platform::Linux);
        assert_eq!(Platform::from_profile_platform("Android"), Platform::Android);
        assert_eq!(Platform::from_profile_platform("Windows"), Platform::Windows);
    }

    #[test]
    fn platform_resolution_never_imports_a_foreign_face() {
        // Windows keeps its own inventory.
        assert_eq!(class_for_family_on("Verdana", Platform::Windows), Some("verdana"));
        assert_eq!(class_for_family_on("Segoe UI", Platform::Windows), Some("segoeui"));
        // Linux: the fontconfig metric aliases are real, the Windows-only faces
        // are not (measured: Chrome-on-Ubuntu shapes Verdana with DejaVu Sans).
        assert_eq!(class_for_family_on("Arial", Platform::Linux), Some("arial"));
        assert_eq!(class_for_family_on("Times New Roman", Platform::Linux), Some("times"));
        assert_eq!(class_for_family_on("Courier New", Platform::Linux), Some("courier"));
        assert_eq!(class_for_family_on("Verdana", Platform::Linux), None);
        assert_eq!(class_for_family_on("Tahoma", Platform::Linux), None);
        assert_eq!(class_for_family_on("Segoe UI", Platform::Linux), None);
        assert_eq!(class_for_family_on("Georgia", Platform::Linux), Some("dejavuserif"));
        assert_eq!(class_for_family_on("DejaVu Sans Mono", Platform::Linux), Some("dejavumono"));
    }

    #[test]
    fn scale_keeps_four_digit_range() {
        let big = scale_table(&ARIAL, Scale::new(2000, 2000, 2000, 2000, 2000));
        assert_eq!(big[(b'm' - 32) as usize], 16660);
        let small = scale_table(&ARIAL, Scale::new(500, 500, 500, 500, 500));
        assert_eq!(small[0], 1390);
    }
}
