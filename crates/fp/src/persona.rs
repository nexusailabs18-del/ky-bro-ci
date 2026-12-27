//! Persona data structures and deterministic generator.

use serde::{Deserialize, Serialize};

/// A complete fingerprint persona, derived deterministically from a seed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Persona {
    pub id: String,
    pub seed: u64,
    pub user_agent: String,
    pub ua_client_hints: UaClientHints,
    pub viewport: Viewport,
    pub screen: Screen,
    pub timezone: Timezone,
    pub locales: Vec<Locale>,
    pub languages: Vec<String>,
    pub hardware_concurrency: u32,
    pub device_memory: f32,
    pub webgl: WebGlInfo,
    pub canvas_noise_seed: CanvasNoiseSeed,
    pub audio_noise_seed: AudioNoiseSeed,
    pub fonts: Vec<String>,
    pub platform: String,
}

/// User-Agent Client Hints (UA-CH) structure.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UaClientHints {
    pub brands: Vec<BrandVersion>,
    pub full_version: String,
    pub platform: String,
    pub platform_version: String,
    pub architecture: String,
    pub bitness: String,
    pub model: String,
    pub mobile: bool,
}

/// A single brand/version entry in UA-CH.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BrandVersion {
    pub brand: String,
    pub version: String,
}

/// Viewport dimensions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub device_pixel_ratio: f32,
}

/// Screen dimensions and color depth.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    pub avail_width: u32,
    pub avail_height: u32,
    pub color_depth: u8,
    pub pixel_depth: u8,
}

/// Timezone information.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Timezone {
    pub iana_name: String,
    pub offset_minutes: i32,
}

/// Locale information.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Locale {
    pub code: String,
    pub region: Option<String>,
}

/// WebGL vendor/renderer information.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WebGlInfo {
    pub vendor: String,
    pub renderer: String,
    pub unmasked_vendor: String,
    pub unmasked_renderer: String,
}

/// Canvas noise seed (deterministic per persona).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CanvasNoiseSeed(pub u64);

/// Audio noise seed (deterministic per persona).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioNoiseSeed(pub u64);

/// Xorshift64* PRNG for deterministic generation.
/// Same seed always produces same sequence. No external rand crate needed.
#[derive(Debug, Clone, Copy)]
pub struct Xorshift64Star {
    state: u64,
}

impl Xorshift64Star {
    pub fn new(seed: u64) -> Self {
        // Ensure non-zero state
        let state = if seed == 0 { 0x9E3779B97F4A7C15 } else { seed };
        Self { state }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }

    #[allow(dead_code)]
    pub fn next_u32(&mut self) -> u32 {
        self.next_u64() as u32
    }

    #[allow(dead_code)]
    pub fn next_f32(&mut self) -> f32 {
        (self.next_u32() as f32) / (u32::MAX as f32)
    }

    #[allow(dead_code)]
    pub fn next_bool(&mut self) -> bool {
        (self.next_u32() & 1) != 0
    }

    #[allow(dead_code)]
    pub fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % items.len();
        &items[idx]
    }

    #[allow(dead_code)]
    pub fn choose_mut<'a, T>(&mut self, items: &'a mut [T]) -> &'a mut T {
        let idx = (self.next_u64() as usize) % items.len();
        &mut items[idx]
    }

    #[allow(dead_code)]
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = (self.next_u64() as usize) % (i + 1);
            items.swap(i, j);
        }
    }
}

/// Predefined persona profiles for major browser/OS combinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersonaProfile {
    Chrome131Win11,
    Chrome131MacOS,
    Chrome131Linux,
    Chrome131HeadlessLinux,
    Chrome131Android,
    FirefoxLinux,
}

impl PersonaProfile {
    /// CLI/CDP name for this profile (kebab-case, e.g. "chrome131-win11").
    pub fn name(&self) -> &'static str {
        match self {
            PersonaProfile::Chrome131Win11 => "chrome131-win11",
            PersonaProfile::Chrome131MacOS => "chrome131-macos",
            PersonaProfile::Chrome131Linux => "chrome131-linux",
            PersonaProfile::Chrome131HeadlessLinux => "chrome131-headless-linux",
            PersonaProfile::Chrome131Android => "chrome131-android",
            PersonaProfile::FirefoxLinux => "firefox-linux",
        }
    }

    /// Parse a CLI/CDP profile name. Accepts the kebab-case name and the
    /// Rust enum variant spelling (e.g. "Chrome131Win11").
    pub fn from_name(name: &str) -> Option<Self> {
        let norm = name.trim().to_lowercase().replace(['_', ' '], "-");
        match norm.as_str() {
            "chrome131-win11" | "chrome131win11" => Some(PersonaProfile::Chrome131Win11),
            "chrome131-macos" | "chrome131macos" => Some(PersonaProfile::Chrome131MacOS),
            "chrome131-linux" | "chrome131linux" => Some(PersonaProfile::Chrome131Linux),
            "chrome131-headless-linux" | "chrome131headlesslinux" | "chrome131-headless" => Some(PersonaProfile::Chrome131HeadlessLinux),
            "chrome131-android" | "chrome131android" => Some(PersonaProfile::Chrome131Android),
            "firefox-linux" | "firefoxlinux" => Some(PersonaProfile::FirefoxLinux),
            _ => None,
        }
    }

    /// All known profiles (for `Kyvelix.listPersonas` and CLI help).
    pub fn all() -> &'static [PersonaProfile] {
        &[
            PersonaProfile::Chrome131Win11,
            PersonaProfile::Chrome131MacOS,
            PersonaProfile::Chrome131Linux,
            PersonaProfile::Chrome131HeadlessLinux,
            PersonaProfile::Chrome131Android,
            PersonaProfile::FirefoxLinux,
        ]
    }

    fn user_agent(&self) -> &'static str {
        // KYVELIX-WKA33: Chrome 131 sends the **reduced** User-Agent —
        // `Chrome/131.0.0.0`, with minor/build/patch frozen to zero (UA
        // reduction, Chrome 101+). Measured on Chrome-for-Testing
        // 131.0.6778.204 on this host, 4 surfaces agreeing: the raw wire
        // `User-Agent` header (fixture server), CDP
        // `Network.requestWillBeSent.request.headers["User-Agent"]`,
        // `Browser.getVersion().userAgent`, and `navigator.userAgent` /
        // `navigator.appVersion`. The full build version is exposed ONLY
        // through `navigator.userAgentData.getHighEntropyValues(...)`
        // (`uaFullVersion` / `fullVersionList`), which reads
        // `UaClientHints::full_version` — never these strings.
        match self {
            PersonaProfile::Chrome131Win11 => "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            PersonaProfile::Chrome131MacOS => "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            PersonaProfile::Chrome131Linux => "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            // KYVELIX-W80B: new-headless Chrome reports the SAME UA as headed
            // (the linter forbids the "HeadlessChrome" token), so the headless
            // persona reuses the Linux UA and differs only in GPU surface
            // (SwiftShader) and locale/timezone defaults.
            PersonaProfile::Chrome131HeadlessLinux => "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            PersonaProfile::Chrome131Android => "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36",
            PersonaProfile::FirefoxLinux => "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0",
        }
    }

    fn platform(&self) -> &'static str {
        match self {
            PersonaProfile::Chrome131Win11 => "Windows",
            PersonaProfile::Chrome131MacOS => "MacIntel",
            PersonaProfile::Chrome131Linux => "Linux x86_64",
            PersonaProfile::Chrome131HeadlessLinux => "Linux x86_64",
            PersonaProfile::Chrome131Android => "Android",
            PersonaProfile::FirefoxLinux => "Linux x86_64",
        }
    }

    fn ua_platform(&self) -> &'static str {
        match self {
            PersonaProfile::Chrome131Win11 => "Windows",
            PersonaProfile::Chrome131MacOS => "macOS",
            PersonaProfile::Chrome131Linux => "Linux",
            PersonaProfile::Chrome131HeadlessLinux => "Linux",
            PersonaProfile::Chrome131Android => "Android",
            PersonaProfile::FirefoxLinux => "Linux",
        }
    }

    fn ua_platform_version(&self) -> &'static str {
        // KYVELIX-WKA56: `getHighEntropyValues(['platformVersion'])` is a
        // THREE-part version in Chrome 131 on every platform, and it is NOT
        // the UA token (the reduced UA hides the OS version entirely):
        //   * Windows — Chrome encodes the OS release, not the NT build:
        //     Windows 10 → `10.0.0`, Windows 11 → `15.0.0` (the Win11 persona
        //     reports the Win11 value; the UA keeps `Windows NT 10.0`).
        //   * macOS — the real `major.minor.patch`, never `10_15_7` (that is
        //     the frozen UA token used since Big Sur; a UA-CH
        //     `platformVersion` of `10_15_7` is a two-line self-contradiction).
        //   * Linux — the kernel release `major.minor.patch`
        //     (Chrome-for-Testing 131.0.6778.204 measured `7.0.0` on this
        //     host's kernel; the persona pins an Ubuntu 24.04-era `6.8.0`).
        //   * Android — `major.minor.patch` (`14.0.0` for Android 14).
        // Gecko has no UA-CH at all, so the Firefox persona leaves it empty
        // (the prelude removes `navigator.userAgentData` wholesale).
        match self {
            PersonaProfile::Chrome131Win11 => "15.0.0",
            PersonaProfile::Chrome131MacOS => "15.3.0",
            PersonaProfile::Chrome131Linux => "6.8.0",
            PersonaProfile::Chrome131HeadlessLinux => "6.8.0",
            PersonaProfile::Chrome131Android => "14.0.0",
            PersonaProfile::FirefoxLinux => "",
        }
    }

    fn ua_architecture(&self) -> &'static str {
        match self {
            PersonaProfile::Chrome131Win11 => "x86",
            PersonaProfile::Chrome131MacOS => "x86",
            PersonaProfile::Chrome131Linux => "x86",
            PersonaProfile::Chrome131HeadlessLinux => "x86",
            PersonaProfile::Chrome131Android => "arm",
            PersonaProfile::FirefoxLinux => "x86",
        }
    }

    fn ua_bitness(&self) -> &'static str {
        // KYVELIX-WKA56: Chrome reports the POINTER width, `"64"` for every
        // 64-bit build (measured `x86`/`64` on Chrome-for-Testing
        // 131.0.6778.204 here). `""` is reserved for a 32-bit build, so it is
        // never right for these personas — including Android, whose Pixel 8
        // arm64 build reports `architecture:"arm", bitness:"64"`.
        match self {
            PersonaProfile::Chrome131Win11 => "64",
            PersonaProfile::Chrome131MacOS => "64",
            PersonaProfile::Chrome131Linux => "64",
            PersonaProfile::Chrome131HeadlessLinux => "64",
            PersonaProfile::Chrome131Android => "64",
            PersonaProfile::FirefoxLinux => "64",
        }
    }

    fn ua_model(&self) -> &'static str {
        match self {
            PersonaProfile::Chrome131Win11 => "",
            PersonaProfile::Chrome131MacOS => "",
            PersonaProfile::Chrome131Linux => "",
            PersonaProfile::Chrome131HeadlessLinux => "",
            PersonaProfile::Chrome131Android => "Pixel 8",
            PersonaProfile::FirefoxLinux => "",
        }
    }

    fn ua_mobile(&self) -> bool {
        matches!(self, PersonaProfile::Chrome131Android)
    }

fn viewport(&self) -> Viewport {
        match self {
            PersonaProfile::Chrome131Win11 => Viewport { width: 1920, height: 1040, device_pixel_ratio: 1.0 },
            PersonaProfile::Chrome131MacOS => Viewport { width: 1680, height: 1018, device_pixel_ratio: 2.0 },
            PersonaProfile::Chrome131Linux => Viewport { width: 1920, height: 1040, device_pixel_ratio: 1.0 },
            PersonaProfile::Chrome131HeadlessLinux => Viewport { width: 1920, height: 1040, device_pixel_ratio: 1.0 },
            PersonaProfile::Chrome131Android => Viewport { width: 412, height: 853, device_pixel_ratio: 2.625 },
            PersonaProfile::FirefoxLinux => Viewport { width: 1920, height: 1040, device_pixel_ratio: 1.0 },
        }
    }

    fn screen(&self) -> Screen {
        match self {
            PersonaProfile::Chrome131Win11 => Screen { width: 1920, height: 1080, avail_width: 1920, avail_height: 1040, color_depth: 24, pixel_depth: 24 },
            PersonaProfile::Chrome131MacOS => Screen { width: 1680, height: 1050, avail_width: 1680, avail_height: 1018, color_depth: 30, pixel_depth: 30 },
            PersonaProfile::Chrome131Linux => Screen { width: 1920, height: 1080, avail_width: 1920, avail_height: 1040, color_depth: 24, pixel_depth: 24 },
            PersonaProfile::Chrome131HeadlessLinux => Screen { width: 1920, height: 1080, avail_width: 1920, avail_height: 1040, color_depth: 24, pixel_depth: 24 },
            PersonaProfile::Chrome131Android => Screen { width: 412, height: 915, avail_width: 412, avail_height: 853, color_depth: 24, pixel_depth: 24 },
            PersonaProfile::FirefoxLinux => Screen { width: 1920, height: 1080, avail_width: 1920, avail_height: 1040, color_depth: 24, pixel_depth: 24 },
        }
    }

    fn timezone(&self) -> Timezone {
        match self {
            PersonaProfile::Chrome131Win11 => Timezone { iana_name: "America/Los_Angeles".to_string(), offset_minutes: -480 },
            PersonaProfile::Chrome131MacOS => Timezone { iana_name: "America/New_York".to_string(), offset_minutes: -300 },
            PersonaProfile::Chrome131Linux => Timezone { iana_name: "Europe/Berlin".to_string(), offset_minutes: 60 },
            PersonaProfile::Chrome131HeadlessLinux => Timezone { iana_name: "America/New_York".to_string(), offset_minutes: -300 },
            PersonaProfile::Chrome131Android => Timezone { iana_name: "America/Los_Angeles".to_string(), offset_minutes: -480 },
            PersonaProfile::FirefoxLinux => Timezone { iana_name: "UTC".to_string(), offset_minutes: 0 },
        }
    }

    fn locales(&self) -> Vec<Locale> {
        match self {
            PersonaProfile::Chrome131Win11 => vec![Locale { code: "en-US".to_string(), region: Some("US".to_string()) }],
            PersonaProfile::Chrome131MacOS => vec![Locale { code: "en-US".to_string(), region: Some("US".to_string()) }],
            PersonaProfile::Chrome131Linux => vec![Locale { code: "de-DE".to_string(), region: Some("DE".to_string()) }],
            PersonaProfile::Chrome131HeadlessLinux => vec![Locale { code: "en-US".to_string(), region: Some("US".to_string()) }],
            PersonaProfile::Chrome131Android => vec![Locale { code: "en-US".to_string(), region: Some("US".to_string()) }],
            PersonaProfile::FirefoxLinux => vec![Locale { code: "en-US".to_string(), region: Some("US".to_string()) }],
        }
    }

    /// KYVELIX-W91A: `navigator.languages` is the UI-language list, and a stock
    /// single-locale Chrome 131 reports exactly ONE entry — verified live against
    /// Chrome-for-Testing 131.0.6778.33 (`navigator.languages === ["en-US"]`).
    /// The old data appended a bare `"en"` fallback, so CreepJS rendered
    /// `navigator.language` as `"en-US, en (en-US)"` where real Chrome renders
    /// `"en-US (en-US)"` — a self-inflicted lie in the `navigator` probe and in
    /// the stable `creep.navigator` fingerprint object.
    fn languages(&self) -> Vec<String> {
        match self {
            PersonaProfile::Chrome131Win11 => vec!["en-US".to_string()],
            PersonaProfile::Chrome131MacOS => vec!["en-US".to_string()],
            PersonaProfile::Chrome131Linux => vec!["de-DE".to_string()],
            PersonaProfile::Chrome131HeadlessLinux => vec!["en-US".to_string()],
            PersonaProfile::Chrome131Android => vec!["en-US".to_string()],
            PersonaProfile::FirefoxLinux => vec!["en-US".to_string()],
        }
    }

    fn hardware_concurrency(&self) -> u32 {
        match self {
            PersonaProfile::Chrome131Win11 => 12,
            PersonaProfile::Chrome131MacOS => 8,
            PersonaProfile::Chrome131Linux => 16,
            PersonaProfile::Chrome131HeadlessLinux => 8,
            PersonaProfile::Chrome131Android => 8,
            PersonaProfile::FirefoxLinux => 12,
        }
    }

    fn device_memory(&self) -> f32 {
        match self {
            PersonaProfile::Chrome131Win11 => 8.0,
            PersonaProfile::Chrome131MacOS => 8.0,
            // W757A: `navigator.deviceMemory` is capped at 8 by the spec
            // (0.25/0.5/1/2/4/8) — Chrome on a 32 GiB box still reports 8.
            // 16 was a one-line tell on the Linux persona (W750A/W752A).
            PersonaProfile::Chrome131Linux => 8.0,
            PersonaProfile::Chrome131HeadlessLinux => 8.0,
            PersonaProfile::Chrome131Android => 4.0,
            PersonaProfile::FirefoxLinux => 8.0,
        }
    }

    fn webgl(&self) -> WebGlInfo {
        match self {
            PersonaProfile::Chrome131Win11 => WebGlInfo {
                vendor: "Google Inc. (NVIDIA)".to_string(),
                renderer: "ANGLE (NVIDIA, NVIDIA GeForce RTX 3080 Direct3D11 vs_5_0 ps_5_0, D3D11)".to_string(),
                unmasked_vendor: "NVIDIA".to_string(),
                unmasked_renderer: "NVIDIA GeForce RTX 3080".to_string(),
            },
            PersonaProfile::Chrome131MacOS => WebGlInfo {
                vendor: "Google Inc. (Apple)".to_string(),
                renderer: "ANGLE (Apple, Apple M1 Pro, OpenGL 4.1)".to_string(),
                unmasked_vendor: "Apple".to_string(),
                unmasked_renderer: "Apple M1 Pro".to_string(),
            },
            PersonaProfile::Chrome131Linux => WebGlInfo {
                vendor: "Google Inc. (NVIDIA)".to_string(),
                renderer: "ANGLE (NVIDIA, NVIDIA GeForce RTX 3080, OpenGL 4.6)".to_string(),
                unmasked_vendor: "NVIDIA".to_string(),
                unmasked_renderer: "NVIDIA GeForce RTX 3080".to_string(),
            },
            // KYVELIX-W80B: headless Chrome renders through SwiftShader —
            // the classic "headless WebGL" fingerprint. Vendor/renderer match
            // what ANGLE reports for the SwiftShader Vulkan device.
            PersonaProfile::Chrome131HeadlessLinux => WebGlInfo {
                vendor: "Google Inc. (Google)".to_string(),
                renderer: "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero) (0x0000C0DE)), SwiftShader driver)".to_string(),
                // KYVELIX-W81C: Chrome's UNMASKED_VENDOR_WEBGL for the
                // SwiftShader device is "Google Inc. (Google)" (captured from
                // Chrome-for-Testing 131 headless, WebGL.vendor probe field),
                // not the bare "Google" — a detector reading the debug
                // extension sees the full string.
                unmasked_vendor: "Google Inc. (Google)".to_string(),
                unmasked_renderer: "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero) (0x0000C0DE)), SwiftShader driver)".to_string(),
            },
            PersonaProfile::Chrome131Android => WebGlInfo {
                vendor: "Google Inc. (Qualcomm)".to_string(),
                renderer: "ANGLE (Qualcomm, Adreno 730, OpenGL ES 3.2)".to_string(),
                unmasked_vendor: "Qualcomm".to_string(),
                unmasked_renderer: "Adreno 730".to_string(),
            },
            PersonaProfile::FirefoxLinux => WebGlInfo {
                vendor: "Mozilla".to_string(),
                renderer: "Mesa Intel(R) UHD Graphics 770 (ADL GT2)".to_string(),
                unmasked_vendor: "Intel".to_string(),
                unmasked_renderer: "Mesa Intel(R) UHD Graphics 770 (ADL GT2)".to_string(),
            },
        }
    }

    fn fonts(&self) -> Vec<String> {
        // KYVELIX-W764A: the font list is the persona's INSTALLED FAMILY
        // INVENTORY, not the host's. A detector enumerates families with
        // `measureText` (canvas) or by timing; the list here is what
        // `document.fonts`/the metrics layer resolves against, so it has to be
        // the set of faces a stock install of the claimed OS actually ships
        // (the same names Chrome's own font-fallback probes see there), not the
        // six DejaVu faces this Linux container happens to have.
        match self {
            // Windows 11 (DirectWrite inventory; the CSS-visible subset).
            PersonaProfile::Chrome131Win11 => str_list(&[
                "Arial", "Arial Black", "Bahnschrift", "Calibri", "Cambria", "Cambria Math",
                "Candara", "Comic Sans MS", "Consolas", "Constantia", "Corbel", "Courier New",
                "Ebrima", "Franklin Gothic Medium", "Gabriola", "Gadugi", "Georgia",
                "HoloLens MDL2 Assets", "Impact", "Ink Free", "Javanese Text", "Leelawadee UI",
                "Lucida Console", "Lucida Sans Unicode", "Malgun Gothic", "Marlett",
                "Microsoft Himalaya", "Microsoft JhengHei", "Microsoft New Tai Lue",
                "Microsoft PhagsPa", "Microsoft Sans Serif", "Microsoft Tai Le",
                "Microsoft YaHei", "Microsoft Yi Baiti", "MingLiU-ExtB", "Mongolian Baiti",
                "MS Gothic", "MV Boli", "Myanmar Text", "Nirmala UI", "Palatino Linotype",
                "Segoe MDL2 Assets", "Segoe Print", "Segoe Script", "Segoe UI",
                "Segoe UI Emoji", "Segoe UI Historic", "Segoe UI Symbol", "SimSun",
                "Sitka Banner", "Sitka Display", "Sitka Heading", "Sitka Small",
                "Sitka Subheading", "Sitka Text", "Sylfaen", "Symbol", "Tahoma",
                "Times New Roman", "Trebuchet MS", "Verdana", "Webdings", "Wingdings",
            ]),
            // macOS Sonoma (CoreText inventory; the CSS-visible subset).
            PersonaProfile::Chrome131MacOS => str_list(&[
                "American Typewriter", "Andale Mono", "Apple Chancery", "AppleGothic",
                "AppleMyungjo", "Arial", "Arial Black", "Arial Narrow",
                "Arial Rounded MT Bold", "Arial Unicode MS", "Avenir", "Avenir Next",
                "Avenir Next Condensed", "Baskerville", "Big Caslon", "Bodoni 72",
                "Bradley Hand", "Brush Script MT", "Chalkboard", "Chalkboard SE",
                "Chalkduster", "Charter", "Cochin", "Comic Sans MS", "Copperplate",
                "Courier", "Courier New", "Didot", "Futura", "Geneva", "Georgia", "Gill Sans",
                "Helvetica", "Helvetica Neue", "Herculanum", "Hiragino Kaku Gothic ProN",
                "Hiragino Mincho ProN", "Hoefler Text", "Impact", "Kailasa", "Kefa",
                "Khmer MN", "Kohinoor Devanagari", "Krungthep", "Lucida Grande", "Luminari",
                "Marker Felt", "Menlo", "Microsoft Sans Serif", "Monaco", "Mshtakan",
                "Myanmar MN", "Noteworthy", "Optima", "Palatino", "Papyrus", "Phosphate",
                "PT Mono", "PT Sans", "PT Serif", "Rockwell", "Savoye LET", "SignPainter",
                "Silom", "Skia", "Snell Roundhand", "Songti SC", "STHeiti", "Sukhumvit Set",
                "Symbol", "Tahoma", "Tamil MN", "Telugu MN", "Thonburi", "Times",
                "Times New Roman", "Trattatello", "Trebuchet MS", "Verdana",
                "Zapf Dingbats", "Zapfino",
            ]),
            // Ubuntu desktop (fontconfig inventory: the DejaVu/Liberation/Noto
            // faces plus the metric aliases 30-metric-aliases.conf resolves, so
            // `check('14px Arial')`/`measureText` answer for Arial the way a
            // stock desktop Chrome does — via Liberation Sans).
            PersonaProfile::Chrome131Linux => str_list(&[
                "Arial", "Arial Black", "Arial Narrow", "Bitstream Charter", "C059",
                "Cantarell", "Carlito", "Century Schoolbook L", "Comic Sans MS", "Courier",
                "Courier New", "DejaVu Sans", "DejaVu Sans Mono", "DejaVu Serif", "Dingbats",
                "FreeMono", "FreeSans", "FreeSerif", "Georgia", "Helvetica", "Impact", "Lato",
                "Liberation Mono", "Liberation Sans", "Liberation Serif", "Nimbus Mono PS",
                "Nimbus Roman", "Nimbus Sans", "Noto Color Emoji", "Noto Mono", "Noto Sans",
                "Noto Serif", "Open Sans", "P052", "Standard Symbols PS", "Tahoma", "Times",
                "Times New Roman", "Trebuchet MS", "Ubuntu", "Ubuntu Condensed", "Ubuntu Mono",
                "URW Bookman", "Verdana", "Z003",
            ]),
            // New-headless Chrome on Linux sees the SAME fontconfig set as
            // headed Linux (W757A), so the inventory is identical.
            PersonaProfile::Chrome131HeadlessLinux => str_list(&[
                "Arial", "Arial Black", "Arial Narrow", "Bitstream Charter", "C059",
                "Cantarell", "Carlito", "Century Schoolbook L", "Comic Sans MS", "Courier",
                "Courier New", "DejaVu Sans", "DejaVu Sans Mono", "DejaVu Serif", "Dingbats",
                "FreeMono", "FreeSans", "FreeSerif", "Georgia", "Helvetica", "Impact", "Lato",
                "Liberation Mono", "Liberation Sans", "Liberation Serif", "Nimbus Mono PS",
                "Nimbus Roman", "Nimbus Sans", "Noto Color Emoji", "Noto Mono", "Noto Sans",
                "Noto Serif", "Open Sans", "P052", "Standard Symbols PS", "Tahoma", "Times",
                "Times New Roman", "Trebuchet MS", "Ubuntu", "Ubuntu Condensed", "Ubuntu Mono",
                "URW Bookman", "Verdana", "Z003",
            ]),
            // Android 14 (AOSP system fonts).
            PersonaProfile::Chrome131Android => str_list(&[
                "Roboto", "Roboto Condensed", "Roboto Mono", "Noto Sans", "Noto Serif",
                "Noto Sans Mono", "Noto Color Emoji", "Cutive Mono", "Droid Sans",
                "Droid Serif", "Droid Sans Mono", "Coming Soon", "Dancing Script",
                "Carrois Gothic",
            ]),
            // Gecko on Linux resolves through fontconfig too.
            PersonaProfile::FirefoxLinux => str_list(&[
                "Arial", "Bitstream Charter", "C059", "Cantarell", "Carlito", "Comic Sans MS",
                "Courier", "Courier New", "DejaVu Sans", "DejaVu Sans Mono", "DejaVu Serif",
                "Dingbats", "FreeMono", "FreeSans", "FreeSerif", "Georgia", "Helvetica",
                "Liberation Mono", "Liberation Sans", "Liberation Serif", "Nimbus Mono PS",
                "Nimbus Roman", "Nimbus Sans", "Noto Color Emoji", "Noto Mono", "Noto Sans",
                "Noto Serif", "P052", "Standard Symbols PS", "Tahoma", "Times",
                "Times New Roman", "Trebuchet MS", "Ubuntu", "Ubuntu Mono", "URW Bookman",
                "Verdana", "Z003",
            ]),
        }
    }
}

/// `&[&str]` → `Vec<String>` (the persona font list is a `Vec<String>`).
fn str_list(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

/// Deterministic persona generator from a seed.
pub struct PersonaGenerator {
    rng: Xorshift64Star,
    profile: PersonaProfile,
}

impl PersonaGenerator {
    /// Create a new generator for a specific profile and seed.
    pub fn new(profile: PersonaProfile, seed: u64) -> Self {
        Self {
            rng: Xorshift64Star::new(seed),
            profile,
        }
    }

    /// Generate a complete, self-consistent persona.
    pub fn generate(&mut self) -> Persona {
        let id = format!("persona_{:016x}", self.rng.next_u64());
        let seed = self.rng.next_u64();

        let user_agent = self.profile.user_agent().to_string();
        let platform = self.profile.platform().to_string();

        // KYVELIX-M6-FP (Agent C): the UA-CH brand list must be byte-identical
        // to what Chrome's `navigator.userAgentData.brands` exposes, because a
        // detector reads it verbatim. The old data was self-contradictory in
        // three ways at once:
        //   * the GREASE token was spelled `"Not;A Brand"` — the semicolon is
        //     the HTTP-header escaping (`Sec-CH-UA`), never the JS surface,
        //     which uses the plain `Not_A Brand`;
        //   * brand and version were stored PRE-QUOTED, so the prelude
        //     emitted `{"brand":"\"Not_A Brand\"","version":"\"99\""}` —
        //     JSON-stringified quotes inside the values;
        //   * the GREASE version was `99` instead of Chrome 131's `24`, and
        //     `Google Chrome` was listed at all (Chrome 131's JS surface
        //     reports only `Chromium` + the GREASE token).
        // Version numbers are bare decimal strings (no quotes): the prelude
        // serialises them as JS string literals, which is what the DOM shows.
        let ua_client_hints = UaClientHints {
            brands: vec![
                BrandVersion { brand: "Chromium".to_string(), version: "131".to_string() },
                BrandVersion { brand: "Not_A Brand".to_string(), version: "24".to_string() },
            ],
            // KYVELIX-WKA33: the FULL build version. It never appears in
            // `User-Agent` / `navigator.userAgent` / `navigator.appVersion`
            // (those carry the reduced `131.0.0.0`); Chrome exposes it only via
            // `navigator.userAgentData.getHighEntropyValues(["uaFullVersion",
            // "fullVersionList"])` and `Sec-CH-UA-Full-Version[-List]` after an
            // `Accept-CH` opt-in — all three read this field.
            //
            // KYVELIX-WKA56: pinned to the build this host actually runs
            // (Chrome-for-Testing **131.0.6778.204**, measured
            // `uaFullVersion`/`fullVersionList[0].version`), so the fingerprint
            // probe can be diffed field-for-field against it.
            full_version: "131.0.6778.204".to_string(),
            platform: self.profile.ua_platform().to_string(),
            platform_version: self.profile.ua_platform_version().to_string(),
            architecture: self.profile.ua_architecture().to_string(),
            bitness: self.profile.ua_bitness().to_string(),
            model: self.profile.ua_model().to_string(),
            mobile: self.profile.ua_mobile(),
        };

        let viewport = self.profile.viewport();
        let screen = self.profile.screen();
        let timezone = self.profile.timezone();
        let locales = self.profile.locales();
        let languages = self.profile.languages();
        let hardware_concurrency = self.profile.hardware_concurrency();
        let device_memory = self.profile.device_memory();
        let webgl = self.profile.webgl();
        let fonts = self.profile.fonts();

        // Derive noise seeds from the main seed
        let canvas_noise_seed = CanvasNoiseSeed(self.rng.next_u64());
        let audio_noise_seed = AudioNoiseSeed(self.rng.next_u64());

        Persona {
            id,
            seed,
            user_agent,
            ua_client_hints,
            viewport,
            screen,
            timezone,
            locales,
            languages,
            hardware_concurrency,
            device_memory,
            webgl,
            canvas_noise_seed,
            audio_noise_seed,
            fonts,
            platform,
        }
    }
}

impl Persona {
    /// Create a persona from a profile and seed (convenience method).
    pub fn from_profile(profile: PersonaProfile, seed: u64) -> Self {
        let mut gen = PersonaGenerator::new(profile, seed);
        gen.generate()
    }

    /// Get the Chrome major version from user agent.
    pub fn chrome_major_version(&self) -> Option<u32> {
        // Parse "Chrome/131.0.0.0"
        self.user_agent
            .split("Chrome/")
            .nth(1)?
            .split('.')
            .next()?
            .parse()
            .ok()
    }

    /// Get the Chrome major version from UA-CH brands.
    pub fn ua_ch_major_version(&self) -> Option<u32> {
        self.ua_client_hints
            .brands
            .iter()
            .find(|b| b.brand.contains("Chrome") || b.brand.contains("Chromium"))?
            .version
            .trim_matches('"')
            .split('.')
            .next()?
            .parse()
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KYVELIX-WKA33: every Chrome profile sends the **reduced** User-Agent.
    ///
    /// Chrome 131 freezes the minor/build/patch to zero (`Chrome/131.0.0.0`)
    /// on the wire, in CDP and in `navigator.userAgent`/`appVersion` — measured
    /// on Chrome-for-Testing 131.0.6778.204 on this host (wire header, CDP
    /// `Network.requestWillBeSent`, `Browser.getVersion`, JS: all four agree).
    /// The full build number is a HIGH-ENTROPY hint, exposed only by
    /// `getHighEntropyValues` / `Sec-CH-UA-Full-Version[-List]`.
    ///
    /// A full version in the UA is a one-line tell (it is a build Chrome never
    /// puts there) and it also contradicts `brands`, which are major-only.
    #[test]
    fn chrome_profiles_send_the_reduced_user_agent() {
        for profile in PersonaProfile::all() {
            let p = Persona::from_profile(*profile, 0x5EED_5EED_5EED_5EED);
            if *profile == PersonaProfile::FirefoxLinux {
                assert!(
                    !p.user_agent.contains("Chrome/"),
                    "firefox-linux must not carry a Chrome token"
                );
                continue;
            }

            // 1. The UA carries the reduced version and nothing finer.
            assert!(
                p.user_agent.contains("Chrome/131.0.0.0 "),
                "{}: UA must carry the reduced version: {}",
                profile.name(),
                p.user_agent
            );
            assert!(
                !p.user_agent.contains("131.0.6778"),
                "{}: the full build must never leak into the UA: {}",
                profile.name(),
                p.user_agent
            );
            assert!(
                !p.user_agent.contains("131.0.0.0."),
                "{}: reduced version must be exactly 131.0.0.0",
                profile.name()
            );

            // 2. The full build survives ONLY as the high-entropy hint.
            assert_eq!(
                p.ua_client_hints.full_version, "131.0.6778.204",
                "{}: full_version is the getHighEntropyValues value",
                profile.name()
            );
            // 2b. KYVELIX-WKA56: `platformVersion` is a three-part version on
            // every Chromium platform (Chrome 131 encodes Windows 11 as
            // `15.0.0`, macOS as its real release, Linux as the kernel).
            let pv = &p.ua_client_hints.platform_version;
            assert_eq!(
                pv.split('.').count(),
                3,
                "{}: platformVersion must be major.minor.patch, got {:?}",
                profile.name(),
                pv
            );
            assert!(
                pv.split('.').all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())),
                "{}: platformVersion must be numeric, got {:?}",
                profile.name(),
                pv
            );

            // 3. Low-entropy brands stay major-only (what `Sec-CH-UA` sends).
            for b in &p.ua_client_hints.brands {
                assert!(
                    !b.version.contains('.'),
                    "{}: brand version must be major-only, got {:?}",
                    profile.name(),
                    b.version
                );
            }

            // 4. Platform hints agree with the UA family (no mixed persona).
            match *profile {
                PersonaProfile::Chrome131Win11 => {
                    assert!(p.user_agent.contains("Windows NT 10.0; Win64; x64"));
                    assert_eq!(p.ua_client_hints.platform, "Windows");
                    assert!(!p.ua_client_hints.mobile);
                }
                PersonaProfile::Chrome131MacOS => {
                    assert!(p.user_agent.contains("Macintosh; Intel Mac OS X"));
                    assert_eq!(p.ua_client_hints.platform, "macOS");
                    assert!(!p.ua_client_hints.mobile);
                }
                PersonaProfile::Chrome131Linux | PersonaProfile::Chrome131HeadlessLinux => {
                    assert!(p.user_agent.contains("X11; Linux x86_64"));
                    assert_eq!(p.ua_client_hints.platform, "Linux");
                    assert!(!p.ua_client_hints.mobile);
                }
                PersonaProfile::Chrome131Android => {
                    assert!(p.user_agent.contains("Linux; Android 14; Pixel 8"));
                    assert_eq!(p.ua_client_hints.platform, "Android");
                    assert!(p.ua_client_hints.mobile);
                    assert!(p.user_agent.contains("Mobile Safari/537.36"));
                }
                PersonaProfile::FirefoxLinux => unreachable!(),
            }
        }
    }

    /// The linter's UA↔UA-CH rule must keep passing on the reduced UA: it
    /// compares the MAJOR version only (`131`), which is exactly Chrome's
    /// invariant between the reduced UA and the full high-entropy version.
    #[test]
    fn reduced_ua_keeps_the_major_version_consistent() {
        // The same four profiles the crate's existing lint-clean test covers.
        for profile in [
            PersonaProfile::Chrome131Win11,
            PersonaProfile::Chrome131MacOS,
            PersonaProfile::Chrome131Linux,
            PersonaProfile::Chrome131Android,
        ] {
            let p = Persona::from_profile(profile, 0x5EED_5EED_5EED_5EED);
            let violations = crate::linter::lint(&p);
            assert!(
                violations.is_empty(),
                "{}: reduced UA must keep the persona lint-clean: {:?}",
                profile.name(),
                violations
            );
            let major = p.chrome_major_version().expect("Chrome token in UA");
            assert_eq!(Some(major), p.ua_ch_major_version());
            assert_eq!(major, 131);
        }
    }

    /// KYVELIX-W91A: `navigator.languages` is the UI-language list, and a stock
    /// single-locale Chrome 131 reports exactly ONE entry — verified live
    /// against Chrome-for-Testing 131.0.6778.33 (`["en-US"]`). The old tables
    /// appended a bare `"en"` fallback, so CreepJS rendered
    /// `navigator.language` as `"en-US, en (en-US)"` where real Chrome renders
    /// `"en-US (en-US)"` — a self-inflicted lie in the `navigator` probe and in
    /// the stable `creep.navigator` fingerprint object.
    #[test]
    fn test_languages_are_a_single_entry_per_profile() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            assert_eq!(
                persona.languages.len(),
                1,
                "{}: stock Chrome 131 reports exactly one navigator.languages entry",
                profile.name()
            );
            // The single entry must still satisfy the linter's locale rule.
            let locale = persona.locales.first().expect("at least one locale");
            assert_eq!(
                persona.languages[0], locale.code,
                "{}: the sole language must equal the primary locale",
                profile.name()
            );
        }
    }

    /// The GREASE token must be distinguishable from the real brand by version,
    /// because `fullVersionList` is derived from exactly that distinction.
    #[test]
    fn test_grease_brand_is_distinguishable_from_the_real_brand() {
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 0xABCDEF0123456789);
            // Firefox personas carry no Chrome/ token and no GREASE brand.
            let Some(major) = persona.chrome_major_version() else { continue };
            let grease = persona
                .ua_client_hints
                .brands
                .iter()
                .find(|b| b.brand == "Not_A Brand")
                .unwrap_or_else(|| panic!("{}: GREASE brand missing", profile.name()));
            assert_ne!(
                grease.version.parse::<u32>().ok(),
                Some(major),
                "{}: GREASE version must differ from the Chrome major version",
                profile.name()
            );
        }
    }
}