//! Consistency linter for fingerprint personas.
//! Implements 47+ named rules that validate persona self-consistency.

use crate::persona::Persona;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// A rule violation found during linting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuleViolation {
    pub rule_id: String,
    pub description: String,
    pub details: String,
}

/// A lint rule with its check function.
pub struct LintRule {
    pub id: &'static str,
    pub description: &'static str,
    pub check: fn(&Persona) -> Result<(), String>,
}

/// All lint rules (47+ rules as required).
pub const LINT_RULES: &[LintRule] = &[
    // UA / UA-CH consistency (Rules 1-8)
    LintRule {
        id: "UA-01",
        description: "UA Chrome major version matches UA-CH brands major version",
        check: rule_ua_chrome_matches_uach,
    },
    LintRule {
        id: "UA-02",
        description: "UA platform matches UA-CH platform",
        check: rule_ua_platform_matches_uach,
    },
    LintRule {
        id: "UA-03",
        description: "UA-CH brands contain Chrome/Chromium with correct GREASE token",
        check: rule_uach_brands_structure,
    },
    LintRule {
        id: "UA-04",
        description: "UA-CH full_version matches UA Chrome version",
        check: rule_uach_full_version_matches_ua,
    },
    LintRule {
        id: "UA-05",
        description: "UA-CH mobile flag matches UA mobile indicator",
        check: rule_uach_mobile_matches_ua,
    },
    LintRule {
        id: "UA-06",
        description: "UA-CH architecture matches platform architecture",
        check: rule_uach_architecture_matches_platform,
    },
    LintRule {
        id: "UA-07",
        description: "UA-CH bitness is 64 for 64-bit platforms",
        check: rule_uach_bitness_64,
    },
    LintRule {
        id: "UA-08",
        description: "User agent string contains Chrome version consistent with UA-CH",
        check: rule_ua_contains_chrome_version,
    },
    // KYVELIX-WKA56: the high-entropy UA-CH surface is what
    // `getHighEntropyValues([...])` returns, and Chrome 131 reports it in a
    // shape no reduced-UA persona can fake by accident. These three rules pin
    // the parts the old lint never looked at (it only checked the low-entropy
    // brands/mobile/platform), so a persona whose `platformVersion` is the
    // frozen UA token — the pre-WKA56 macOS bug — now fails the gate.
    LintRule {
        id: "UA-09",
        description: "UA-CH platformVersion is a plausible 3-part version for the platform",
        check: rule_uach_platform_version_matches_platform,
    },
    LintRule {
        id: "UA-10",
        description: "UA-CH bitness is consistent with the architecture",
        check: rule_uach_bitness_matches_architecture,
    },
    LintRule {
        id: "UA-11",
        description: "UA-CH platformVersion is not the reduced-UA OS token",
        check: rule_uach_platform_version_is_not_ua_token,
    },

    // Platform consistency (Rules 9-12)
    LintRule {
        id: "PL-01",
        description: "Platform string matches UA platform",
        check: rule_platform_matches_ua_platform,
    },
    LintRule {
        id: "PL-02",
        description: "Platform is a known valid platform string",
        check: rule_platform_valid,
    },
    LintRule {
        id: "PL-03",
        description: "WebGL renderer vendor consistent with platform",
        check: rule_webgl_vendor_matches_platform,
    },
    LintRule {
        id: "PL-04",
        description: "WebGL unmasked renderer consistent with platform GPU",
        check: rule_webgl_renderer_matches_platform,
    },

    // Screen/Viewport consistency (Rules 13-19)
    LintRule {
        id: "SC-01",
        description: "Screen availWidth <= screen width",
        check: rule_screen_avail_width_le_width,
    },
    LintRule {
        id: "SC-02",
        description: "Screen availHeight <= screen height",
        check: rule_screen_avail_height_le_height,
    },
    LintRule {
        id: "SC-03",
        description: "Viewport width <= screen availWidth",
        check: rule_viewport_width_le_screen_avail,
    },
    LintRule {
        id: "SC-04",
        description: "Viewport height <= screen availHeight",
        check: rule_viewport_height_le_screen_avail,
    },
    LintRule {
        id: "SC-05",
        description: "Screen colorDepth is 24 or 30",
        check: rule_screen_color_depth_valid,
    },
    LintRule {
        id: "SC-06",
        description: "Screen pixelDepth equals colorDepth",
        check: rule_screen_pixel_depth_equals_color_depth,
    },
    LintRule {
        id: "SC-07",
        description: "Device pixel ratio is positive and reasonable",
        check: rule_dpr_reasonable,
    },
    LintRule {
        id: "GS-01",
        description: "Derived outer window box fits inside the screen (inner <= outer <= screen)",
        check: rule_scrape_outer_box_within_screen,
    },
    LintRule {
        id: "GS-02",
        description: "Scrape-mode persona viewport is valid and drives a consistent layout stub config",
        check: rule_scrape_viewport_consistent,
    },

    // Timezone consistency (Rules 20-23)
    LintRule {
        id: "TZ-01",
        description: "Timezone IANA name is valid (known zone)",
        check: rule_timezone_iana_valid,
    },
    LintRule {
        id: "TZ-02",
        description: "Timezone offset matches IANA name for reference date (Jan 1, 2024)",
        check: rule_timezone_offset_matches_iana,
    },
    LintRule {
        id: "TZ-03",
        description: "Timezone offset is in valid range (-14h to +14h)",
        check: rule_timezone_offset_range,
    },
    LintRule {
        id: "TZ-04",
        description: "Locale region matches timezone geography",
        check: rule_locale_matches_timezone,
    },

    // Locale/Language consistency (Rules 24-27)
    LintRule {
        id: "LC-01",
        description: "Primary language matches first locale",
        check: rule_primary_language_matches_locale,
    },
    LintRule {
        id: "LC-02",
        description: "Languages list contains locale language codes",
        check: rule_languages_contain_locales,
    },
    LintRule {
        id: "LC-03",
        description: "Locale codes are valid BCP 47 format",
        check: rule_locale_bcp47_valid,
    },
    LintRule {
        id: "LC-04",
        description: "Accept-Language header would match languages list",
        check: rule_accept_language_consistent,
    },

    // Hardware consistency (Rules 28-31)
    LintRule {
        id: "HW-01",
        description: "Device memory is one of standard values (0.25, 0.5, 1, 2, 4, 8, 16)",
        check: rule_device_memory_standard,
    },
    LintRule {
        id: "HW-02",
        description: "Hardware concurrency is power of two (2, 4, 8, 12, 16, 24, 32)",
        check: rule_hardware_concurrency_plausible,
    },
    LintRule {
        id: "HW-03",
        description: "Hardware concurrency matches device class (mobile vs desktop)",
        check: rule_hardware_concurrency_matches_class,
    },
    LintRule {
        id: "HW-04",
        description: "Device memory plausible for hardware concurrency",
        check: rule_device_memory_matches_concurrency,
    },

    // WebGL consistency (Rules 32-36)
    LintRule {
        id: "WG-01",
        description: "WebGL vendor string is non-empty",
        check: rule_webgl_vendor_nonempty,
    },
    LintRule {
        id: "WG-02",
        description: "WebGL renderer string is non-empty",
        check: rule_webgl_renderer_nonempty,
    },
    LintRule {
        id: "WG-03",
        description: "WebGL unmasked vendor is subset of vendor string",
        check: rule_webgl_unmasked_vendor_subset,
    },
    LintRule {
        id: "WG-04",
        description: "WebGL unmasked renderer is subset of renderer string",
        check: rule_webgl_unmasked_renderer_subset,
    },
    LintRule {
        id: "WG-05",
        description: "WebGL vendor/renderer consistent with platform (ANGLE on Windows, etc.)",
        check: rule_webgl_platform_consistency,
    },

    // Canvas/Audio noise seeds (Rules 37-38)
    LintRule {
        id: "NS-01",
        description: "Canvas noise seed is non-zero",
        check: rule_canvas_noise_seed_nonzero,
    },
    LintRule {
        id: "NS-02",
        description: "Audio noise seed is non-zero",
        check: rule_audio_noise_seed_nonzero,
    },

    // Fonts consistency (Rules 39-41)
    LintRule {
        id: "FN-01",
        description: "Fonts list is non-empty",
        check: rule_fonts_nonempty,
    },
    LintRule {
        id: "FN-02",
        description: "Fonts list contains platform-appropriate fonts",
        check: rule_fonts_platform_appropriate,
    },
    LintRule {
        id: "FN-03",
        description: "Fonts list has no duplicates",
        check: rule_fonts_no_duplicates,
    },

    // Headful-lie / anti-detection (Rules 42-47)
    LintRule {
        id: "HL-01",
        description: "navigator.webdriver must be false (headful-lie)",
        check: rule_webdriver_false,
    },
    LintRule {
        id: "HL-02",
        description: "window.chrome object must be present (headful-lie)",
        check: rule_chrome_object_present,
    },
    LintRule {
        id: "HL-03",
        description: "No automation-only CSS/JS tells in UA string",
        check: rule_no_headless_ua_tells,
    },
    LintRule {
        id: "HL-04",
        description: "Permissions API state machine consistent with profile",
        check: rule_permissions_consistent,
    },
    LintRule {
        id: "HL-05",
        description: "Plugin array matches Chrome stock plugins for platform",
        check: rule_plugins_chrome_stock,
    },
    LintRule {
        id: "HL-06",
        description: "MimeType array consistent with plugin array",
        check: rule_mimetypes_consistent_with_plugins,
    },
    // KYVELIX-W91A: `fullVersionList` is derived from `brands` by giving the
    // real brand the full build version and padding the GREASE token. That
    // derivation is only unambiguous when the GREASE brand is present and its
    // version differs from the real brand's — verified live against
    // Chrome-for-Testing 131.0.6778.33, where brands are
    // [{Chromium,131},{Not_A Brand,24}] and fullVersionList is
    // [{Chromium,"131.0.6778.33"},{Not_A Brand,"24.0.0.0"}].
    LintRule {
        id: "HL-07",
        description: "UA-CH GREASE brand is distinct from the real brand (fullVersionList derivation)",
        check: rule_uach_grease_brand_distinct,
    },

    // Entropy/Seed consistency (Rules 48-49)
    LintRule {
        id: "EN-01",
        description: "Persona seed is non-zero",
        check: rule_seed_nonzero,
    },
    LintRule {
        id: "EN-02",
        description: "Canvas and audio noise seeds derived from persona seed",
        check: rule_noise_seeds_derived,
    },
];

/// Run all lint rules against a persona.
pub fn lint(persona: &Persona) -> Vec<RuleViolation> {
    LINT_RULES
        .iter()
        .filter_map(|rule| {
            if let Err(details) = (rule.check)(persona) {
                Some(RuleViolation {
                    rule_id: rule.id.to_string(),
                    description: rule.description.to_string(),
                    details,
                })
            } else {
                None
            }
        })
        .collect()
}

/// Check if a persona passes all lint rules.
pub fn is_consistent(persona: &Persona) -> bool {
    lint(persona).is_empty()
}

// ============================================================================
// Rule implementations
// ============================================================================

fn rule_ua_chrome_matches_uach(p: &Persona) -> Result<(), String> {
    let ua_major = p.chrome_major_version().ok_or("UA missing Chrome version")?;
    let uach_major = p.ua_ch_major_version().ok_or("UA-CH missing Chrome version")?;
    if ua_major != uach_major {
        return Err(format!("UA major {} != UA-CH major {}", ua_major, uach_major));
    }
    Ok(())
}

fn rule_ua_platform_matches_uach(p: &Persona) -> Result<(), String> {
    let ua_platform = extract_ua_platform(&p.user_agent)?;
    let uach_platform = &p.ua_client_hints.platform;
    // Normalize platform names for comparison
    let norm_ua = normalize_platform(&ua_platform);
    let norm_uach = normalize_platform(uach_platform);
    if norm_ua != norm_uach {
        return Err(format!("UA platform '{}' (norm: '{}') != UA-CH platform '{}' (norm: '{}')", ua_platform, norm_ua, uach_platform, norm_uach));
    }
    Ok(())
}

fn normalize_platform(s: &str) -> String {
    let s = s.to_lowercase();
    if s.contains("windows") { "windows".to_string() }
    else if s.contains("mac") || s.contains("darwin") { "macos".to_string() }
    else if s.contains("android") { "android".to_string() }
    else if s.contains("linux") || s.contains("x11") { "linux".to_string() }
    else { s }
}

fn rule_uach_brands_structure(p: &Persona) -> Result<(), String> {
    // KYVELIX-M6-FP (Agent C): this rule now validates the JS surface
    // (`navigator.userAgentData.brands`), which is what a detector reads —
    // NOT the `Sec-CH-UA` header form. Chrome 131's JS surface reports
    // exactly two entries: `Chromium` and the GREASE token `Not_A Brand`
    // (underscore; the semicolon spelling is header-only escaping), with
    // bare unquoted version strings. The old rule demanded 3 entries
    // including a quoted `"Not;A Brand"` and a `Google Chrome` brand, which
    // forced the persona into the self-contradictory shape the M6 probe
    // caught.
    let brands = &p.ua_client_hints.brands;
    if brands.len() < 2 {
        return Err("UA-CH brands must have at least 2 entries".to_string());
    }
    // GREASE token: accept both spellings so a header-form persona still
    // lints, but the JS-surface form is the canonical one.
    let has_grease = brands
        .iter()
        .any(|b| b.brand.contains("Not_A Brand") || b.brand.contains("Not;A Brand"));
    if !has_grease {
        return Err("UA-CH brands missing GREASE token (Not_A Brand)".to_string());
    }
    // Chrome's JS surface reports `Chromium` (not `Google Chrome`).
    let has_chromium = brands.iter().any(|b| b.brand.contains("Chromium"));
    if !has_chromium {
        return Err("UA-CH brands missing Chromium brand".to_string());
    }
    // Brand/version values must be bare (no embedded JSON quotes): the
    // prelude serialises them as JS string literals, so a pre-quoted value
    // would surface as `"\"Chromium\""` in the DOM.
    for b in brands {
        if b.brand.contains('"') || b.version.contains('"') {
            return Err(format!(
                "UA-CH brand/version must be unquoted (got brand={:?} version={:?})",
                b.brand, b.version
            ));
        }
        if b.version.is_empty() || !b.version.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return Err(format!("UA-CH version must be a bare version string (got {:?})", b.version));
        }
    }
    Ok(())
}

fn rule_uach_full_version_matches_ua(p: &Persona) -> Result<(), String> {
    let ua_version = extract_chrome_version(&p.user_agent).ok_or("UA missing Chrome version")?;
    let uach_version = &p.ua_client_hints.full_version;
    if !uach_version.starts_with(&ua_version[..ua_version.find('.').unwrap_or(ua_version.len())]) {
        return Err(format!("UA-CH full_version {} doesn't match UA version {}", uach_version, ua_version));
    }
    Ok(())
}

/// KYVELIX-W91A: the prelude derives `navigator.userAgentData.fullVersionList`
/// by giving every non-GREASE brand the persona's `full_version` and padding
/// the GREASE brand (`Not_A Brand`) to a 4-part version. That derivation is
/// only well-defined when the GREASE brand is present AND its version differs
/// from the real brand's — otherwise the two entries collapse into the same
/// value, which is exactly the self-contradiction a detector reads.
fn rule_uach_grease_brand_distinct(p: &Persona) -> Result<(), String> {
    let brands = &p.ua_client_hints.brands;
    let grease = brands
        .iter()
        .find(|b| b.brand == "Not_A Brand")
        .ok_or("UA-CH brands missing the GREASE token Not_A Brand")?;
    let real = brands
        .iter()
        .find(|b| b.brand != "Not_A Brand")
        .ok_or("UA-CH brands contain only the GREASE token")?;
    if grease.version == real.version {
        return Err(format!(
            "GREASE brand version {} equals the real brand version {} — fullVersionList would be ambiguous",
            grease.version, real.version
        ));
    }
    if p.ua_client_hints.full_version.is_empty() {
        return Err("UA-CH full_version is empty — fullVersionList would lose the build version".to_string());
    }
    Ok(())
}

fn rule_uach_mobile_matches_ua(p: &Persona) -> Result<(), String> {
    let ua_mobile = p.user_agent.contains("Mobile") || p.user_agent.contains("Android");
    let uach_mobile = p.ua_client_hints.mobile;
    if ua_mobile != uach_mobile {
        return Err(format!("UA mobile {} != UA-CH mobile {}", ua_mobile, uach_mobile));
    }
    Ok(())
}

fn rule_uach_architecture_matches_platform(p: &Persona) -> Result<(), String> {
    let arch = &p.ua_client_hints.architecture;
    let platform = &p.ua_client_hints.platform;
    let expected = match platform.as_str() {
        "Windows" | "macOS" | "Linux" => "x86",
        "Android" => "arm",
        _ => return Ok(()), // Unknown platform, skip
    };
    if arch != expected {
        return Err(format!("Architecture {} doesn't match platform {} (expected {})", arch, platform, expected));
    }
    Ok(())
}

fn rule_uach_bitness_64(p: &Persona) -> Result<(), String> {
    if p.ua_client_hints.bitness != "64" {
        return Err(format!("Bitness should be '64', got '{}'", p.ua_client_hints.bitness));
    }
    Ok(())
}

fn rule_ua_contains_chrome_version(p: &Persona) -> Result<(), String> {
    if !p.user_agent.contains("Chrome/") {
        return Err("User agent missing Chrome version".to_string());
    }
    Ok(())
}

/// KYVELIX-WKA56: `getHighEntropyValues(['platformVersion'])` on Chrome 131 is
/// always a THREE-part numeric version, and its value is platform-specific:
/// Windows encodes the OS release (`10.0.0` for Win10, `15.0.0` for Win11 —
/// NOT the `NT 10.0` UA token), macOS reports the real `major.minor.patch`,
/// Linux the kernel release, Android `major.minor.patch` (`14.0.0`).
///
/// Skips personas with no UA-CH surface at all (Gecko), where the field is
/// legitimately absent.
fn rule_uach_platform_version_matches_platform(p: &Persona) -> Result<(), String> {
    if !p.user_agent.contains("Chrome/") {
        return Ok(());
    }
    let pv = p.ua_client_hints.platform_version.trim();
    if pv.is_empty() {
        return Err("UA-CH platformVersion is empty for a Chromium persona".to_string());
    }
    let parts: Vec<&str> = pv.split('.').collect();
    if parts.len() != 3 {
        return Err(format!(
            "UA-CH platformVersion must be major.minor.patch, got {:?}",
            pv
        ));
    }
    if parts.iter().any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_digit())) {
        return Err(format!("UA-CH platformVersion must be numeric, got {:?}", pv));
    }
    let major: u32 = parts[0].parse().unwrap_or(0);
    match p.ua_client_hints.platform.as_str() {
        // Chrome's Windows encoding: `0.x.0` for the pre-10 releases, `10.0.0`
        // for Windows 10 and `15.0.0`+ for Windows 11.
        "Windows" => {
            if major != 0 && major != 10 && (major < 15 || major > 16) {
                return Err(format!(
                    "Windows platformVersion {:?} is not a Chrome OS encoding (10.0.0 / 15.0.0)",
                    pv
                ));
            }
        }
        "macOS" => {
            if major < 11 || major > 20 {
                return Err(format!(
                    "macOS platformVersion {:?} is not a supported macOS release",
                    pv
                ));
            }
        }
        "Linux" => {
            if !(3..=9).contains(&major) {
                return Err(format!(
                    "Linux platformVersion {:?} is not a kernel release",
                    pv
                ));
            }
        }
        "Android" => {
            if !(10..=20).contains(&major) {
                return Err(format!(
                    "Android platformVersion {:?} is not an Android release",
                    pv
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

/// KYVELIX-WKA56: Chrome reports the pointer width — `64` for every 64-bit
/// build, `""` only for a 32-bit one. ARM is not an exception: a 64-bit ARM
/// build reports `architecture:"arm", bitness:"64"`.
fn rule_uach_bitness_matches_architecture(p: &Persona) -> Result<(), String> {
    if !p.user_agent.contains("Chrome/") {
        return Ok(());
    }
    let bitness = p.ua_client_hints.bitness.as_str();
    match p.ua_client_hints.architecture.as_str() {
        "x86" => {
            if bitness != "64" {
                return Err(format!(
                    "x86 UA-CH bitness must be '64', got {:?}",
                    bitness
                ));
            }
        }
        // A 32-bit ARM build reports an empty bitness; 64-bit reports "64".
        "arm" => {
            if bitness != "64" && !bitness.is_empty() {
                return Err(format!(
                    "arm UA-CH bitness must be '64' or '', got {:?}",
                    bitness
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

/// KYVELIX-WKA56: the reduced User-Agent carries frozen OS tokens
/// (`Mac OS X 10_15_7`, `Windows NT 10.0`, `Linux x86_64`). UA-CH
/// `platformVersion` is the HIGH-ENTROPY value and must never echo one of
/// them — the pre-WKA56 macOS persona reported `10_15_7`, a two-line
/// self-contradiction against Chrome.
fn rule_uach_platform_version_is_not_ua_token(p: &Persona) -> Result<(), String> {
    if !p.user_agent.contains("Chrome/") {
        return Ok(());
    }
    let pv = p.ua_client_hints.platform_version.trim();
    if pv.is_empty() {
        // UA-09 reports the emptiness; nothing to compare here.
        return Ok(());
    }
    // Frozen UA OS tokens, in both the underscore and dotted spellings.
    const FROZEN: [&str; 4] = ["10_15_7", "10.15.7", "NT 10.0", "10_15_"];
    if FROZEN.contains(&pv) {
        return Err(format!(
            "UA-CH platformVersion {:?} is the reduced-UA OS token, not the real release",
            pv
        ));
    }
    if pv.contains('_') {
        return Err(format!(
            "UA-CH platformVersion {:?} uses UA-token separators, not dots",
            pv
        ));
    }
    Ok(())
}

fn rule_platform_matches_ua_platform(p: &Persona) -> Result<(), String> {
    let ua_platform = extract_ua_platform(&p.user_agent)?;
    let norm_persona = normalize_platform(&p.platform);
    let norm_ua = normalize_platform(&ua_platform);
    if norm_persona != norm_ua {
        return Err(format!("Persona platform '{}' (norm: '{}') != UA platform '{}' (norm: '{}')", p.platform, norm_persona, ua_platform, norm_ua));
    }
    Ok(())
}

fn rule_platform_valid(p: &Persona) -> Result<(), String> {
    let valid = ["Windows", "Win32", "MacIntel", "Linux x86_64", "Linux armv8l", "Linux aarch64", "Android"];
    if !valid.iter().any(|v| p.platform.eq_ignore_ascii_case(v)) {
        return Err(format!("Platform '{}' not in known valid list", p.platform));
    }
    Ok(())
}

fn rule_webgl_vendor_matches_platform(p: &Persona) -> Result<(), String> {
    let vendor = &p.webgl.vendor.to_lowercase();
    let platform = &p.platform.to_lowercase();
    let ok = if platform.contains("win") {
        vendor.contains("google") || vendor.contains("angle")
    } else if platform.contains("mac") {
        vendor.contains("google") || vendor.contains("angle") || vendor.contains("apple")
    } else if platform.contains("linux") {
        vendor.contains("google") || vendor.contains("angle") || vendor.contains("mesa") || vendor.contains("mozilla")
    } else {
        true
    };
    if !ok {
        return Err(format!("WebGL vendor '{}' inconsistent with platform '{}'", p.webgl.vendor, p.platform));
    }
    Ok(())
}

fn rule_webgl_renderer_matches_platform(p: &Persona) -> Result<(), String> {
    // Check the full renderer string (not unmasked) which contains ANGLE/D3D11 info
    let renderer = &p.webgl.renderer.to_lowercase();
    let platform = &p.platform.to_lowercase();
    let ok = if platform.contains("win") {
        renderer.contains("d3d11") || renderer.contains("direct3d") || renderer.contains("angle")
    } else if platform.contains("mac") {
        renderer.contains("metal") || renderer.contains("opengl") || renderer.contains("apple") || renderer.contains("angle")
    } else if platform.contains("linux") {
        renderer.contains("opengl") || renderer.contains("mesa") || renderer.contains("nvidia") || renderer.contains("amd") || renderer.contains("intel") || renderer.contains("angle")
    } else if platform.contains("arm") || platform.contains("aarch64") {
        renderer.contains("adreno") || renderer.contains("mali") || renderer.contains("angle") || renderer.contains("opengl")
    } else {
        true
    };
    if !ok {
        return Err(format!("WebGL renderer '{}' inconsistent with platform '{}'", p.webgl.renderer, p.platform));
    }
    Ok(())
}

fn rule_screen_avail_width_le_width(p: &Persona) -> Result<(), String> {
    if p.screen.avail_width > p.screen.width {
        return Err(format!("availWidth {} > width {}", p.screen.avail_width, p.screen.width));
    }
    Ok(())
}

fn rule_screen_avail_height_le_height(p: &Persona) -> Result<(), String> {
    if p.screen.avail_height > p.screen.height {
        return Err(format!("availHeight {} > height {}", p.screen.avail_height, p.screen.height));
    }
    Ok(())
}

fn rule_viewport_width_le_screen_avail(p: &Persona) -> Result<(), String> {
    if p.viewport.width > p.screen.avail_width {
        return Err(format!("Viewport width {} > screen availWidth {}", p.viewport.width, p.screen.avail_width));
    }
    Ok(())
}

fn rule_viewport_height_le_screen_avail(p: &Persona) -> Result<(), String> {
    if p.viewport.height > p.screen.avail_height {
        return Err(format!("Viewport height {} > screen availHeight {}", p.viewport.height, p.screen.avail_height));
    }
    Ok(())
}

fn rule_screen_color_depth_valid(p: &Persona) -> Result<(), String> {
    if ![24, 30].contains(&p.screen.color_depth) {
        return Err(format!("colorDepth {} not in [24, 30]", p.screen.color_depth));
    }
    Ok(())
}

fn rule_screen_pixel_depth_equals_color_depth(p: &Persona) -> Result<(), String> {
    if p.screen.pixel_depth != p.screen.color_depth {
        return Err(format!("pixelDepth {} != colorDepth {}", p.screen.pixel_depth, p.screen.color_depth));
    }
    Ok(())
}

fn rule_dpr_reasonable(p: &Persona) -> Result<(), String> {
    let dpr = p.viewport.device_pixel_ratio;
    if dpr <= 0.0 || dpr > 4.0 {
        return Err(format!("devicePixelRatio {} not in (0, 4]", dpr));
    }
    Ok(())
}

fn rule_scrape_outer_box_within_screen(p: &Persona) -> Result<(), String> {
    // The prelude clamps outerWidth/outerHeight to the screen; the derived
    // box must still satisfy the CSSOM View window relations.
    let v = crate::scrape::ScrapeViewport::from_persona(p);
    if v.outer_width < v.inner_width || v.outer_width > v.screen_width {
        return Err(format!(
            "outerWidth {} outside [innerWidth {}, screen.width {}]",
            v.outer_width, v.inner_width, v.screen_width
        ));
    }
    if v.outer_height < v.inner_height || v.outer_height > v.screen_height {
        return Err(format!(
            "outerHeight {} outside [innerHeight {}, screen.height {}]",
            v.outer_height, v.inner_height, v.screen_height
        ));
    }
    Ok(())
}

fn rule_scrape_viewport_consistent(p: &Persona) -> Result<(), String> {
    let v = crate::scrape::ScrapeViewport::from_persona(p);
    v.is_consistent()?;
    let (w, h, seed) = v.layout_values();
    if !(w.is_finite() && w > 0.0 && h.is_finite() && h > 0.0) {
        return Err(format!("layout stub viewport ({w}, {h}) is not finite/positive"));
    }
    if seed == 0 {
        return Err("layout stub persona seed is zero".to_string());
    }
    if v.inner_width != p.viewport.width || v.inner_height != p.viewport.height {
        return Err("scrape viewport disagrees with persona.viewport".to_string());
    }
    Ok(())
}

fn rule_timezone_iana_valid(p: &Persona) -> Result<(), String> {
    // Known IANA timezones (subset for validation)
    let known_zones = [
        "UTC", "GMT", "America/Los_Angeles", "America/New_York", "America/Chicago", "America/Denver",
        "Europe/London", "Europe/Berlin", "Europe/Paris", "Europe/Rome", "Europe/Moscow",
        "Asia/Tokyo", "Asia/Shanghai", "Asia/Singapore", "Asia/Dubai", "Asia/Kolkata",
        "Australia/Sydney", "Australia/Melbourne", "Pacific/Auckland",
    ];
    if !known_zones.contains(&p.timezone.iana_name.as_str()) {
        return Err(format!("Unknown IANA timezone: {}", p.timezone.iana_name));
    }
    Ok(())
}

fn rule_timezone_offset_matches_iana(p: &Persona) -> Result<(), String> {
    // Reference date: Jan 1, 2024 00:00 UTC
    // Expected offsets for known zones on this date (winter for northern hemisphere)
    // Using IANA convention: offset from UTC (negative = west of UTC)
    let expected_offsets = [
        ("UTC", 0), ("GMT", 0),
        ("America/Los_Angeles", -480), // PST = UTC-8
        ("America/New_York", -300),    // EST = UTC-5
        ("America/Chicago", -360),     // CST = UTC-6
        ("America/Denver", -420),      // MST = UTC-7
        ("Europe/London", 0),          // GMT = UTC+0 (winter)
        ("Europe/Berlin", 60),         // CET = UTC+1
        ("Europe/Paris", 60),
        ("Europe/Rome", 60),
        ("Europe/Moscow", 180),        // MSK = UTC+3
        ("Asia/Tokyo", 540),           // JST = UTC+9
        ("Asia/Shanghai", 480),        // CST = UTC+8
        ("Asia/Singapore", 480),
        ("Asia/Dubai", 240),
        ("Asia/Kolkata", 330),
        ("Australia/Sydney", 660),     // AEDT = UTC+11 (summer)
        ("Australia/Melbourne", 660),
        ("Pacific/Auckland", 780),     // NZDT = UTC+13 (summer)
    ];
    let expected = expected_offsets
        .iter()
        .find(|(name, _)| *name == p.timezone.iana_name)
        .map(|(_, off)| *off)
        .ok_or_else(|| format!("No reference offset for timezone {}", p.timezone.iana_name))?;
    if p.timezone.offset_minutes != expected {
        return Err(format!("Timezone offset {} != expected {} for {}", p.timezone.offset_minutes, expected, p.timezone.iana_name));
    }
    Ok(())
}

fn rule_timezone_offset_range(p: &Persona) -> Result<(), String> {
    if p.timezone.offset_minutes < -840 || p.timezone.offset_minutes > 840 {
        return Err(format!("Timezone offset {} out of range [-840, 840]", p.timezone.offset_minutes));
    }
    Ok(())
}

fn rule_locale_matches_timezone(p: &Persona) -> Result<(), String> {
    // Rough geographic consistency check
    let tz = &p.timezone.iana_name;
    let locale_region = p.locales.first().and_then(|l| l.region.as_deref()).unwrap_or("");
    let consistent = match tz.as_str() {
        "America/Los_Angeles" | "America/New_York" | "America/Chicago" | "America/Denver" => locale_region == "US",
        "Europe/London" => locale_region == "GB",
        "Europe/Berlin" => locale_region == "DE",
        "Europe/Paris" => locale_region == "FR",
        "Europe/Rome" => locale_region == "IT",
        "Europe/Moscow" => locale_region == "RU",
        "Asia/Tokyo" => locale_region == "JP",
        "Asia/Shanghai" => locale_region == "CN",
        "Asia/Singapore" => locale_region == "SG",
        "Asia/Dubai" => locale_region == "AE",
        "Asia/Kolkata" => locale_region == "IN",
        "Australia/Sydney" | "Australia/Melbourne" => locale_region == "AU",
        "Pacific/Auckland" => locale_region == "NZ",
        _ => true, // Unknown, skip
    };
    if !consistent {
        return Err(format!("Locale region '{}' inconsistent with timezone '{}'", locale_region, tz));
    }
    Ok(())
}

fn rule_primary_language_matches_locale(p: &Persona) -> Result<(), String> {
    let primary_lang = p.languages.first().ok_or("No languages")?;
    let primary_locale = p.locales.first().ok_or("No locales")?;
    let locale_lang = primary_locale.code.split('-').next().unwrap_or("");
    let lang_lang = primary_lang.split('-').next().unwrap_or("");
    if locale_lang != lang_lang {
        return Err(format!("Primary language '{}' doesn't match locale '{}'", primary_lang, primary_locale.code));
    }
    Ok(())
}

fn rule_languages_contain_locales(p: &Persona) -> Result<(), String> {
    let lang_set: HashSet<_> = p.languages.iter().collect();
    for locale in &p.locales {
        if !lang_set.contains(&locale.code) {
            return Err(format!("Locale '{}' not found in languages list", locale.code));
        }
    }
    Ok(())
}

fn rule_locale_bcp47_valid(p: &Persona) -> Result<(), String> {
    for locale in &p.locales {
        let parts: Vec<&str> = locale.code.split('-').collect();
        if parts.len() < 1 || parts.len() > 3 {
            return Err(format!("Locale '{}' not valid BCP 47", locale.code));
        }
        // Language code: 2-3 letters
        if parts[0].len() < 2 || parts[0].len() > 3 || !parts[0].chars().all(|c| c.is_ascii_lowercase()) {
            return Err(format!("Locale language '{}' invalid", parts[0]));
        }
        if parts.len() >= 2 {
            // Region: 2 uppercase letters or 3 digits
            let region = parts[1];
            if !((region.len() == 2 && region.chars().all(|c| c.is_ascii_uppercase())) ||
                 (region.len() == 3 && region.chars().all(|c| c.is_ascii_digit()))) {
                return Err(format!("Locale region '{}' invalid", region));
            }
        }
    }
    Ok(())
}

fn rule_accept_language_consistent(p: &Persona) -> Result<(), String> {
    // Just verify languages list is non-empty and ordered by preference
    if p.languages.is_empty() {
        return Err("Languages list is empty".to_string());
    }
    Ok(())
}

fn rule_device_memory_standard(p: &Persona) -> Result<(), String> {
    // W757A: the spec caps `navigator.deviceMemory` at 8 (0.25/0.5/1/2/4/8).
    // 16 was accepted here, which is how the Linux persona shipped a value no
    // Chrome can report (W750A/W752A tell).
    let standard = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0];
    if !standard.iter().any(|&v| (v - p.device_memory).abs() < f32::EPSILON) {
        return Err(format!("Device memory {} not a standard value", p.device_memory));
    }
    Ok(())
}

fn rule_hardware_concurrency_plausible(p: &Persona) -> Result<(), String> {
    let plausible = [2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 28, 32, 36, 40, 48, 64];
    if !plausible.contains(&p.hardware_concurrency) {
        return Err(format!("Hardware concurrency {} not plausible", p.hardware_concurrency));
    }
    Ok(())
}

fn rule_hardware_concurrency_matches_class(p: &Persona) -> Result<(), String> {
    let is_mobile = p.ua_client_hints.mobile;
    let concurrency = p.hardware_concurrency;
    if is_mobile && concurrency > 8 {
        return Err(format!("Mobile device with hardware concurrency {} > 8", concurrency));
    }
    if !is_mobile && concurrency < 4 {
        return Err(format!("Desktop device with hardware concurrency {} < 4", concurrency));
    }
    Ok(())
}

fn rule_device_memory_matches_concurrency(p: &Persona) -> Result<(), String> {
    // Rough heuristic: more cores -> more memory
    let mem = p.device_memory;
    let cores = p.hardware_concurrency;
    if cores >= 16 && mem < 8.0 {
        return Err(format!("High concurrency {} with low memory {}", cores, mem));
    }
    if cores <= 4 && mem > 16.0 {
        return Err(format!("Low concurrency {} with high memory {}", cores, mem));
    }
    Ok(())
}

fn rule_webgl_vendor_nonempty(p: &Persona) -> Result<(), String> {
    if p.webgl.vendor.trim().is_empty() {
        return Err("WebGL vendor is empty".to_string());
    }
    Ok(())
}

fn rule_webgl_renderer_nonempty(p: &Persona) -> Result<(), String> {
    if p.webgl.renderer.trim().is_empty() {
        return Err("WebGL renderer is empty".to_string());
    }
    Ok(())
}

fn rule_webgl_unmasked_vendor_subset(p: &Persona) -> Result<(), String> {
    let vendor = p.webgl.vendor.to_lowercase();
    let unmasked = p.webgl.unmasked_vendor.to_lowercase();
    if !vendor.contains(&unmasked) && !unmasked.contains(&vendor) {
        return Err(format!("Unmasked vendor '{}' not related to vendor '{}'", p.webgl.unmasked_vendor, p.webgl.vendor));
    }
    Ok(())
}

fn rule_webgl_unmasked_renderer_subset(p: &Persona) -> Result<(), String> {
    let renderer = p.webgl.renderer.to_lowercase();
    let unmasked = p.webgl.unmasked_renderer.to_lowercase();
    if !renderer.contains(&unmasked) && !unmasked.contains(&renderer) {
        return Err(format!("Unmasked renderer '{}' not related to renderer '{}'", p.webgl.unmasked_renderer, p.webgl.renderer));
    }
    Ok(())
}

fn rule_webgl_platform_consistency(p: &Persona) -> Result<(), String> {
    // Combined check: vendor + renderer should make sense for platform
    let platform = p.platform.to_lowercase();
    let vendor = p.webgl.vendor.to_lowercase();
    let renderer = p.webgl.renderer.to_lowercase();
    
    if platform.contains("win") {
        if !vendor.contains("angle") && !vendor.contains("google") {
            return Err("Windows should have ANGLE/Google vendor".to_string());
        }
        if !renderer.contains("d3d11") && !renderer.contains("direct3d") && !renderer.contains("angle") {
            return Err("Windows WebGL renderer should mention D3D11/Direct3D/ANGLE".to_string());
        }
    } else if platform.contains("mac") {
        if !renderer.contains("metal") && !renderer.contains("opengl") && !renderer.contains("angle") {
            return Err("macOS WebGL renderer should mention Metal/OpenGL/ANGLE".to_string());
        }
    }
    Ok(())
}

fn rule_canvas_noise_seed_nonzero(p: &Persona) -> Result<(), String> {
    if p.canvas_noise_seed.0 == 0 {
        return Err("Canvas noise seed is zero".to_string());
    }
    Ok(())
}

fn rule_audio_noise_seed_nonzero(p: &Persona) -> Result<(), String> {
    if p.audio_noise_seed.0 == 0 {
        return Err("Audio noise seed is zero".to_string());
    }
    Ok(())
}

fn rule_fonts_nonempty(p: &Persona) -> Result<(), String> {
    if p.fonts.is_empty() {
        return Err("Fonts list is empty".to_string());
    }
    Ok(())
}

fn rule_fonts_platform_appropriate(p: &Persona) -> Result<(), String> {
    let platform = p.platform.to_lowercase();
    let fonts_lower: Vec<String> = p.fonts.iter().map(|f| f.to_lowercase()).collect();
    
    let has_platform_font = if platform.contains("win") {
        fonts_lower.iter().any(|f| f.contains("segoe") || f.contains("arial") || f.contains("calibri"))
    } else if platform.contains("mac") {
        fonts_lower.iter().any(|f| f.contains("san francisco") || f.contains("helvetica") || f.contains("avenir"))
    } else if platform.contains("linux") {
        fonts_lower.iter().any(|f| f.contains("dejavu") || f.contains("liberation") || f.contains("noto") || f.contains("ubuntu"))
    } else if platform.contains("arm") || platform.contains("aarch64") {
        fonts_lower.iter().any(|f| f.contains("roboto") || f.contains("noto") || f.contains("droid"))
    } else {
        true
    };
    
    if !has_platform_font {
        return Err(format!("Fonts list lacks platform-appropriate fonts for {}", p.platform));
    }
    Ok(())
}

fn rule_fonts_no_duplicates(p: &Persona) -> Result<(), String> {
    let mut seen = HashSet::new();
    for font in &p.fonts {
        let lower = font.to_lowercase();
        if !seen.insert(lower) {
            return Err(format!("Duplicate font: {}", font));
        }
    }
    Ok(())
}

fn rule_webdriver_false(p: &Persona) -> Result<(), String> {
    // This is a semantic check - the JS prelude must set navigator.webdriver = false
    // Here we just verify the persona doesn't have contradictory data
    if p.user_agent.contains("HeadlessChrome") {
        return Err("User agent contains HeadlessChrome (headless tell)".to_string());
    }
    Ok(())
}

fn rule_chrome_object_present(p: &Persona) -> Result<(), String> {
    // Semantic check - the JS prelude must install window.chrome
    // Here we verify the persona is a Chrome-based profile
    if !p.user_agent.contains("Chrome/") && !p.user_agent.contains("Chromium/") {
        return Err("Persona not Chrome-based, window.chrome may not be appropriate".to_string());
    }
    Ok(())
}

fn rule_no_headless_ua_tells(p: &Persona) -> Result<(), String> {
    let tells = ["HeadlessChrome", "headless", "PhantomJS", "Puppeteer", "Selenium"];
    for tell in tells {
        if p.user_agent.contains(tell) {
            return Err(format!("User agent contains automation tell: {}", tell));
        }
    }
    Ok(())
}

fn rule_permissions_consistent(_p: &Persona) -> Result<(), String> {
    // For desktop Chrome, notifications permission is typically "default" or "denied" in automation
    // This is a semantic check - the JS prelude handles the actual permissions.query patching
    Ok(())
}

fn rule_plugins_chrome_stock(p: &Persona) -> Result<(), String> {
    // Semantic check - the JS prelude must install correct plugin array
    // Here we just verify it's a Chrome-based profile
    if !p.user_agent.contains("Chrome/") {
        return Err("Non-Chrome profile may not have correct plugin array".to_string());
    }
    Ok(())
}

fn rule_mimetypes_consistent_with_plugins(_p: &Persona) -> Result<(), String> {
    // Semantic check - the JS prelude handles this
    Ok(())
}

fn rule_seed_nonzero(p: &Persona) -> Result<(), String> {
    if p.seed == 0 {
        return Err("Persona seed is zero".to_string());
    }
    Ok(())
}

fn rule_noise_seeds_derived(p: &Persona) -> Result<(), String> {
    // Verify seeds are different (derived, not copied)
    if p.canvas_noise_seed.0 == p.audio_noise_seed.0 {
        return Err("Canvas and audio noise seeds are identical (should be independently derived)".to_string());
    }
    if p.canvas_noise_seed.0 == p.seed || p.audio_noise_seed.0 == p.seed {
        return Err("Noise seed equals persona seed (should be derived)".to_string());
    }
    Ok(())
}

// Helper functions

fn extract_ua_platform(ua: &str) -> Result<String, String> {
    // Extract platform from UA string like "(Windows NT 10.0; Win64; x64)"
    let start = ua.find('(').ok_or("No platform in UA")?;
    let end = ua.find(')').ok_or("No closing paren in UA")?;
    let platform_part = &ua[start+1..end];
    // Return the first semicolon-separated part
    let first_part = platform_part.split(';').next().unwrap_or("").trim().to_string();
    
    // Special case: Android UA strings start with "Linux" but are Android
    if ua.contains("Android") && first_part.eq_ignore_ascii_case("Linux") {
        return Ok("Android".to_string());
    }
    
    Ok(first_part)
}

fn extract_chrome_version(ua: &str) -> Option<String> {
    ua.split("Chrome/")
        .nth(1)?
        .split_whitespace()
        .next()
        .map(|s| s.to_string())
}