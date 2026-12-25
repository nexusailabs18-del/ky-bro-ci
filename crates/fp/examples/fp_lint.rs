//! fp_lint — Lint a fingerprint report (JSON) against the fp crate's linter rules.
//! 
//! Usage: cargo run --release -p fp --example fp_lint -- <report.json>
//! 
//! The report.json should be the output from the probe.html page (window.__fpReport).
//! This binary reconstructs a Persona from the report and runs all 50 linter rules.

use fp::persona::{Persona, UaClientHints, BrandVersion, Viewport, Screen, Timezone, Locale, WebGlInfo, CanvasNoiseSeed, AudioNoiseSeed};
use fp::linter::{lint, LINT_RULES};
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::fs;
use std::process;

fn deserialize_media_devices<'de, D>(deserializer: D) -> Result<Vec<MediaDeviceReport>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Array(arr) => {
            let mut result = Vec::new();
            for item in arr {
                if let Ok(report) = serde_json::from_value(item) {
                    result.push(report);
                }
            }
            Ok(result)
        }
        serde_json::Value::Object(_) => Ok(Vec::new()), // Empty object -> empty vec
        _ => Ok(Vec::new()),
    }
}

#[derive(Debug, Deserialize)]
struct ProbeReport {
    timestamp: u64,
    #[serde(rename = "userAgent")]
    user_agent: String,
    navigator: NavigatorReport,
    screen: ScreenReport,
    window: WindowReport,
    webgl: WebGLReport,
    canvas: CanvasReport,
    audio: AudioReport,
    performance: PerformanceReport,
    intl: IntlReport,
    plugins: Vec<PluginReport>,
    #[serde(rename = "mimeTypes")]
    mime_types: Vec<MimeTypeReport>,
    #[serde(default)]
    permissions: HashMap<String, String>,
    #[serde(rename = "mediaDevices", default, deserialize_with = "deserialize_media_devices")]
    media_devices: Vec<MediaDeviceReport>,
    #[serde(default)]
    battery: BatteryReport,
    #[serde(default)]
    webrtc: WebRTCReport,
    #[serde(rename = "matchMedia")]
    match_media: HashMap<String, MatchMediaReport>,
    visibility: VisibilityReport,
    chrome: ChromeReport,
    date: DateReport,
    fonts: FontsReport,
    #[serde(rename = "toStringTags")]
    to_string_tags: HashMap<String, String>,
    #[serde(rename = "automationTells")]
    automation_tells: Vec<String>,
    errors: Vec<ErrorReport>,
}

#[derive(Debug, Deserialize)]
struct NavigatorReport {
    #[serde(rename = "userAgent")]
    user_agent: String,
    #[serde(rename = "appVersion")]
    app_version: String,
    #[serde(rename = "appName")]
    app_name: String,
    #[serde(rename = "appCodeName")]
    app_code_name: String,
    platform: String,
    vendor: String,
    #[serde(rename = "vendorSub")]
    vendor_sub: String,
    product: String,
    #[serde(rename = "productSub")]
    product_sub: String,
    #[serde(rename = "hardwareConcurrency")]
    hardware_concurrency: u32,
    #[serde(rename = "deviceMemory")]
    device_memory: f32,
    #[serde(rename = "maxTouchPoints")]
    max_touch_points: u32,
    language: String,
    languages: Vec<String>,
    webdriver: bool,
    #[serde(rename = "cookieEnabled")]
    cookie_enabled: bool,
    #[serde(rename = "doNotTrack")]
    do_not_track: Option<String>,
    #[serde(rename = "onLine")]
    on_line: bool,
    #[serde(rename = "pdfViewerEnabled")]
    pdf_viewer_enabled: bool,
    connection: Option<ConnectionReport>,
    #[serde(rename = "userAgentData")]
    user_agent_data: Option<UserAgentDataReport>,
    oscpu: Option<String>,
    #[serde(rename = "javaEnabled")]
    java_enabled: Option<bool>,
    #[serde(rename = "sendBeacon")]
    send_beacon: bool,
    vibrate: bool,
    #[serde(rename = "getBattery")]
    get_battery: bool,
    #[serde(rename = "getGamepads")]
    get_gamepads: bool,
    #[serde(rename = "requestMediaKeySystemAccess")]
    request_media_key_system_access: bool,
    #[serde(rename = "requestMIDIAccess")]
    request_midi_access: bool,
    permissions: bool,
    #[serde(rename = "mediaDevices")]
    media_devices: bool,
}

#[derive(Debug, Deserialize)]
struct ConnectionReport {
    #[serde(rename = "effectiveType")]
    effective_type: String,
    downlink: f32,
    rtt: f32,
    #[serde(rename = "saveData")]
    save_data: bool,
}

#[derive(Debug, Deserialize)]
struct UserAgentDataReport {
    brands: Vec<BrandVersionReport>,
    mobile: bool,
    platform: String,
    #[serde(rename = "platformVersion")]
    platform_version: String,
    architecture: String,
    bitness: String,
    model: String,
    #[serde(rename = "fullVersionList")]
    full_version_list: Vec<BrandVersionReport>,
}

#[derive(Debug, Deserialize)]
struct BrandVersionReport {
    brand: String,
    version: String,
}

#[derive(Debug, Deserialize)]
struct ScreenReport {
    width: u32,
    height: u32,
    #[serde(rename = "availWidth")]
    avail_width: u32,
    #[serde(rename = "availHeight")]
    avail_height: u32,
    #[serde(rename = "colorDepth")]
    color_depth: u8,
    #[serde(rename = "pixelDepth")]
    pixel_depth: u8,
    #[serde(rename = "availLeft")]
    avail_left: u32,
    #[serde(rename = "availTop")]
    avail_top: u32,
    #[serde(rename = "isExtended")]
    is_extended: bool,
    orientation: Option<OrientationReport>,
}

#[derive(Debug, Deserialize)]
struct OrientationReport {
    #[serde(rename = "type")]
    type_: String,
    angle: i32,
}

#[derive(Debug, Deserialize)]
struct WindowReport {
    #[serde(rename = "innerWidth")]
    inner_width: u32,
    #[serde(rename = "innerHeight")]
    inner_height: u32,
    #[serde(rename = "outerWidth")]
    outer_width: u32,
    #[serde(rename = "outerHeight")]
    outer_height: u32,
    #[serde(rename = "screenX")]
    screen_x: i32,
    #[serde(rename = "screenY")]
    screen_y: i32,
    #[serde(rename = "devicePixelRatio")]
    device_pixel_ratio: f32,
    #[serde(rename = "visualViewport")]
    visual_viewport: Option<VisualViewportReport>,
}

#[derive(Debug, Deserialize)]
struct VisualViewportReport {
    width: f32,
    height: f32,
    scale: f32,
    #[serde(rename = "offsetLeft")]
    offset_left: f32,
    #[serde(rename = "offsetTop")]
    offset_top: f32,
    #[serde(rename = "pageLeft")]
    page_left: f32,
    #[serde(rename = "pageTop")]
    page_top: f32,
}

#[derive(Debug, Deserialize, Default)]
struct WebGLReport {
    #[serde(default)]
    webgl1: Option<WebGLContextReport>,
    #[serde(default)]
    webgl2: Option<WebGLContextReport>,
}

#[derive(Debug, Deserialize)]
struct WebGLContextReport {
    context: String,
    vendor: String,
    renderer: String,
    version: String,
    #[serde(rename = "shadingLanguageVersion")]
    shading_language_version: String,
    #[serde(rename = "unmaskedVendor")]
    unmasked_vendor: Option<String>,
    #[serde(rename = "unmaskedRenderer")]
    unmasked_renderer: Option<String>,
    extensions: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
struct CanvasReport {
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(rename = "pixelSample", default)]
    pixel_sample: Vec<u8>,
    #[serde(rename = "dataURLPrefix", default)]
    data_url_prefix: String,
    #[serde(rename = "toBlobResult", default)]
    to_blob_result: String,
    #[serde(rename = "getImageDataOverridden", default)]
    get_image_data_overridden: bool,
}

#[derive(Debug, Deserialize, Default)]
struct AudioReport {
    #[serde(rename = "baseLatency", default)]
    base_latency: Option<f32>,
    #[serde(rename = "outputLatency", default)]
    output_latency: Option<f32>,
    #[serde(rename = "sampleRate", default)]
    sample_rate: Option<f32>,
    #[serde(default)]
    state: Option<String>,
    #[serde(rename = "maxChannelCount", default)]
    max_channel_count: Option<u32>,
    #[serde(rename = "channelCount", default)]
    channel_count: Option<u32>,
    #[serde(rename = "channelCountMode", default)]
    channel_count_mode: Option<String>,
    #[serde(rename = "channelInterpretation", default)]
    channel_interpretation: Option<String>,
    #[serde(default)]
    offline: Option<OfflineAudioReport>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OfflineAudioReport {
    length: u32,
    duration: f32,
    #[serde(rename = "sampleRate")]
    sample_rate: f32,
    #[serde(rename = "numberOfChannels")]
    number_of_channels: u32,
    #[serde(rename = "firstSamples")]
    first_samples: Vec<f32>,
}

#[derive(Debug, Deserialize)]
struct PerformanceReport {
    now: f32,
    timing: Option<TimingReport>,
    navigation: Vec<NavigationEntryReport>,
    memory: Option<MemoryReport>,
    #[serde(rename = "getEntriesByType")]
    get_entries_by_type: bool,
    #[serde(rename = "getEntriesByName")]
    get_entries_by_name: bool,
    #[serde(rename = "getEntries")]
    get_entries: bool,
}

#[derive(Debug, Deserialize)]
struct TimingReport {
    #[serde(rename = "navigationStart")]
    navigation_start: f32,
    #[serde(rename = "loadEventEnd")]
    load_event_end: f32,
    #[serde(rename = "domComplete")]
    dom_complete: f32,
}

#[derive(Debug, Deserialize)]
struct NavigationEntryReport {
    name: String,
    #[serde(rename = "entryType")]
    entry_type: String,
    #[serde(rename = "startTime")]
    start_time: f32,
    duration: f32,
    #[serde(rename = "nextHopProtocol")]
    next_hop_protocol: String,
}

#[derive(Debug, Deserialize)]
struct MemoryReport {
    #[serde(rename = "jsHeapSizeLimit")]
    js_heap_size_limit: f32,
    #[serde(rename = "totalJSHeapSize")]
    total_js_heap_size: f32,
    #[serde(rename = "usedJSHeapSize")]
    used_js_heap_size: f32,
}

#[derive(Debug, Deserialize, Default)]
struct IntlReport {
    #[serde(rename = "DateTimeFormat", default)]
    date_time_format: Option<DateTimeFormatReport>,
    #[serde(rename = "NumberFormat", default)]
    number_format: Option<NumberFormatReport>,
    #[serde(rename = "Collator", default)]
    collator: bool,
    #[serde(rename = "PluralRules", default)]
    plural_rules: bool,
    #[serde(rename = "RelativeTimeFormat", default)]
    relative_time_format: bool,
    #[serde(rename = "ListFormat", default)]
    list_format: bool,
    #[serde(rename = "getCanonicalLocales", default)]
    get_canonical_locales: bool,
    #[serde(rename = "supportedValuesOf", default)]
    supported_values_of: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DateTimeFormatReport {
    #[serde(rename = "resolvedOptions")]
    resolved_options: HashMap<String, serde_json::Value>,
    format: String,
    #[serde(rename = "formatToParts")]
    format_to_parts: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct NumberFormatReport {
    #[serde(rename = "resolvedOptions")]
    resolved_options: HashMap<String, serde_json::Value>,
    format: String,
}

#[derive(Debug, Deserialize)]
struct PluginReport {
    name: String,
    filename: String,
    description: String,
    length: u32,
    #[serde(rename = "mimeTypes")]
    mime_types: Vec<PluginMimeTypeReport>,
}

#[derive(Debug, Deserialize)]
struct PluginMimeTypeReport {
    #[serde(rename = "type")]
    r#type: String,
    suffixes: String,
    description: String,
}

#[derive(Debug, Deserialize)]
struct MimeTypeReport {
    #[serde(rename = "type")]
    r#type: String,
    suffixes: String,
    description: String,
    enabled_plugin: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MediaDeviceReport {
    kind: String,
    label: String,
    #[serde(rename = "deviceId")]
    device_id: String,
    #[serde(rename = "groupId")]
    group_id: String,
}

#[derive(Debug, Deserialize, Default)]
struct BatteryReport {
    #[serde(default)]
    charging: bool,
    #[serde(rename = "chargingTime", default)]
    charging_time: f32,
    #[serde(rename = "dischargingTime", default)]
    discharging_time: f32,
    #[serde(default)]
    level: f32,
}

#[derive(Debug, Deserialize, Default)]
struct WebRTCReport {
    #[serde(rename = "offerSDP", default)]
    offer_sdp: Option<String>,
    #[serde(rename = "hasHostCandidates", default)]
    has_host_candidates: bool,
}

#[derive(Debug, Deserialize)]
struct MatchMediaReport {
    media: String,
    matches: bool,
}

#[derive(Debug, Deserialize, Default)]
struct VisibilityReport {
    #[serde(default)]
    hidden: bool,
    #[serde(rename = "visibilityState", default)]
    visibility_state: String,
}

#[derive(Debug, Deserialize, Default)]
struct ChromeReport {
    #[serde(default)]
    runtime: bool,
    #[serde(default)]
    app: bool,
    #[serde(default)]
    csi: bool,
    #[serde(rename = "loadTimes", default)]
    load_times: bool,
    #[serde(rename = "runtimeOnConnect", default)]
    runtime_on_connect: bool,
    #[serde(rename = "runtimeOnMessage", default)]
    runtime_on_message: bool,
    #[serde(rename = "runtimeSendMessage", default)]
    runtime_send_message: bool,
    #[serde(rename = "runtimeConnect", default)]
    runtime_connect: bool,
    #[serde(rename = "runtimeGetManifest", default)]
    runtime_get_manifest: bool,
    #[serde(rename = "runtimeGetURL", default)]
    runtime_get_url: bool,
    #[serde(rename = "runtimeId", default)]
    runtime_id: Option<String>,
    #[serde(default)]
    present: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct DateReport {
    now: String,
    #[serde(rename = "nowISO")]
    now_iso: String,
    #[serde(rename = "getTimezoneOffset")]
    get_timezone_offset: i32,
    #[serde(rename = "janOffset")]
    jan_offset: i32,
    #[serde(rename = "julOffset")]
    jul_offset: i32,
    #[serde(rename = "dstDiff")]
    dst_diff: i32,
    #[serde(rename = "toLocaleDateString")]
    to_locale_date_string: String,
    #[serde(rename = "toLocaleTimeString")]
    to_locale_time_string: String,
    #[serde(rename = "toLocaleString")]
    to_locale_string: String,
}

#[derive(Debug, Deserialize, Default)]
struct FontsReport {
    #[serde(default)]
    available: Vec<String>,
    #[serde(default)]
    count: usize,
}

#[derive(Debug, Deserialize)]
struct ErrorReport {
    context: String,
    message: String,
    stack: Option<String>,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("Usage: {} <report.json>", args[0]);
        process::exit(1);
    }

    let report_path = &args[1];
    let json = fs::read_to_string(report_path).unwrap_or_else(|e| {
        eprintln!("Failed to read report file: {}", e);
        process::exit(1);
    });

    let report: ProbeReport = serde_json::from_str(&json).unwrap_or_else(|e| {
        eprintln!("Failed to parse JSON: {}", e);
        process::exit(1);
    });

    // Reconstruct a Persona from the probe report
    let persona = reconstruct_persona(&report);
    
    // Run the linter
    let violations = lint(&persona);
    
    // Print results
    println!("=== KYVELIX Fingerprint Lint Report ===");
    println!("Report file: {}", report_path);
    println!("Persona ID: {}", persona.id);
    println!("Total rules: {}", LINT_RULES.len());
    println!("Violations: {}", violations.len());
    println!();
    
    if violations.is_empty() {
        println!("✓ ALL RULES PASS");
    } else {
        println!("✗ VIOLATIONS FOUND:");
        for (i, v) in violations.iter().enumerate() {
            println!("  {}. [{}] {}", i + 1, v.rule_id, v.description);
            println!("     Details: {}", v.details);
        }
    }
    println!();
    
    // Print rule-by-rule status
    println!("=== Rule-by-Rule Status ===");
    let mut pass_count = 0;
    let mut fail_count = 0;
    for rule in LINT_RULES {
        let result = (rule.check)(&persona);
        match result {
            Ok(_) => {
                println!("  PASS [{}] {}", rule.id, rule.description);
                pass_count += 1;
            }
            Err(details) => {
                println!("  FAIL [{}] {} - {}", rule.id, rule.description, details);
                fail_count += 1;
            }
        }
    }
    println!();
    println!("Summary: {} PASS, {} FAIL", pass_count, fail_count);
    
    if fail_count > 0 {
        process::exit(1);
    }
}

fn reconstruct_persona(report: &ProbeReport) -> Persona {
    // Extract UA-CH brands
    let brands = report.navigator.user_agent_data.as_ref()
        .map(|uad| uad.brands.iter().map(|b| BrandVersion {
            brand: b.brand.clone(),
            version: b.version.clone(),
        }).collect())
        .unwrap_or_else(|| vec![
            BrandVersion { brand: "Chromium".to_string(), version: "131".to_string() },
            BrandVersion { brand: "Not_A Brand".to_string(), version: "24".to_string() },
        ]);
    
    let ua_client_hints = UaClientHints {
        brands,
        // KYVELIX-WKA33: the UA carries only the REDUCED version
        // (`Chrome/131.0.0.0`), so the full build number must be read from the
        // high-entropy surface — `fullVersionList`'s real brand — exactly where
        // Chrome exposes it. Falling back to the UA keeps old reports (and
        // Firefox, which has no UA-CH) working.
        full_version: report
            .navigator
            .user_agent_data
            .as_ref()
            .and_then(|uad| {
                uad.full_version_list
                    .iter()
                    .find(|b| b.brand != "Not_A Brand")
                    .map(|b| b.version.clone())
            })
            .or_else(|| extract_chrome_version(&report.user_agent))
            .unwrap_or_else(|| "131.0.6778.33".to_string()),
        platform: report.navigator.user_agent_data.as_ref()
            .map(|uad| uad.platform.clone())
            .unwrap_or_else(|| extract_platform_from_ua(&report.user_agent)),
        platform_version: report.navigator.user_agent_data.as_ref()
            .map(|uad| uad.platform_version.clone())
            .unwrap_or_default(),
        architecture: report.navigator.user_agent_data.as_ref()
            .map(|uad| uad.architecture.clone())
            .unwrap_or_else(|| "x86".to_string()),
        bitness: report.navigator.user_agent_data.as_ref()
            .map(|uad| uad.bitness.clone())
            .unwrap_or_else(|| "64".to_string()),
        model: report.navigator.user_agent_data.as_ref()
            .map(|uad| uad.model.clone())
            .unwrap_or_default(),
        mobile: report.navigator.user_agent_data.as_ref()
            .map(|uad| uad.mobile)
            .unwrap_or(false),
    };
    
    // Screen
    let screen = Screen {
        width: report.screen.width,
        height: report.screen.height,
        avail_width: report.screen.avail_width,
        avail_height: report.screen.avail_height,
        color_depth: report.screen.color_depth,
        pixel_depth: report.screen.pixel_depth,
    };
    
    // Viewport
    let viewport = Viewport {
        width: report.window.inner_width,
        height: report.window.inner_height,
        device_pixel_ratio: report.window.device_pixel_ratio,
    };
    
    // Timezone - use the Jan 1 offset as the standard offset
    // JavaScript's getTimezoneOffset() returns minutes to ADD to local to get UTC
    // (positive for west of UTC). IANA convention is offset FROM UTC (negative for west).
    // So we negate the JavaScript offset to get IANA convention.
    let js_offset = report.date.jan_offset;
    let iana_offset = -js_offset;
    let timezone = Timezone {
        iana_name: guess_timezone_from_offset(iana_offset),
        offset_minutes: iana_offset,
    };
    
    // Locales from navigator.languages
    let locales: Vec<Locale> = report.navigator.languages.iter()
        .filter_map(|lang| {
            let parts: Vec<&str> = lang.split('-').collect();
            if parts.len() >= 2 {
                Some(Locale {
                    code: lang.clone(),
                    region: Some(parts[1].to_string()),
                })
            } else {
                None
            }
        })
        .collect();
    
    let languages = report.navigator.languages.clone();
    
    // WebGL
    let webgl = if let Some(w1) = &report.webgl.webgl1 {
        WebGlInfo {
            vendor: w1.vendor.clone(),
            renderer: w1.renderer.clone(),
            unmasked_vendor: w1.unmasked_vendor.clone().unwrap_or_default(),
            unmasked_renderer: w1.unmasked_renderer.clone().unwrap_or_default(),
        }
    } else {
        WebGlInfo {
            vendor: "Google Inc. (NVIDIA)".to_string(),
            renderer: "ANGLE (NVIDIA, NVIDIA GeForce RTX 3080 Direct3D11 vs_5_0 ps_5_0, D3D11)".to_string(),
            unmasked_vendor: "NVIDIA".to_string(),
            unmasked_renderer: "NVIDIA GeForce RTX 3080".to_string(),
        }
    };
    
    // Fonts
    let fonts = report.fonts.available.clone();
    
    // Platform
    let platform = report.navigator.platform.clone();
    
    // Generate a deterministic seed from the report for noise seeds
    let seed = hash_string(&report.user_agent);
    let canvas_noise_seed = CanvasNoiseSeed(hash_string(&format!("{}canvas", report.user_agent)));
    let audio_noise_seed = AudioNoiseSeed(hash_string(&format!("{}audio", report.user_agent)));
    
    Persona {
        id: format!("probe_{:016x}", seed),
        seed,
        user_agent: report.user_agent.clone(),
        ua_client_hints,
        viewport,
        screen,
        timezone,
        locales,
        languages,
        hardware_concurrency: report.navigator.hardware_concurrency,
        device_memory: report.navigator.device_memory,
        webgl,
        canvas_noise_seed,
        audio_noise_seed,
        fonts,
        platform,
    }
}

fn extract_chrome_version(ua: &str) -> Option<String> {
    ua.split("Chrome/")
        .nth(1)?
        .split_whitespace()
        .next()
        .map(|s| s.to_string())
}

fn extract_platform_from_ua(ua: &str) -> String {
    let start = ua.find('(').unwrap_or(0);
    let end = ua.find(')').unwrap_or(ua.len());
    let platform_part = &ua[start+1..end];
    let first_part = platform_part.split(';').next().unwrap_or("").trim();
    
    if ua.contains("Android") && first_part.eq_ignore_ascii_case("Linux") {
        "Android".to_string()
    } else if first_part.contains("Windows") {
        "Windows".to_string()
    } else if first_part.contains("Macintosh") || first_part.contains("Mac OS X") {
        "macOS".to_string()
    } else if first_part.contains("Linux") || first_part.contains("X11") {
        "Linux".to_string()
    } else {
        first_part.to_string()
    }
}

fn guess_timezone_from_offset(offset_minutes: i32) -> String {
    // IANA convention: offset FROM UTC (negative = west of UTC, positive = east)
    match offset_minutes {
        -480 => "America/Los_Angeles".to_string(),  // PST = UTC-8
        -420 => "America/Denver".to_string(),       // MST = UTC-7
        -360 => "America/Chicago".to_string(),      // CST = UTC-6
        -300 => "America/New_York".to_string(),     // EST = UTC-5
        0 => "Europe/London".to_string(),           // GMT = UTC+0
        60 => "Europe/Berlin".to_string(),          // CET = UTC+1
        540 => "Asia/Tokyo".to_string(),            // JST = UTC+9
        480 => "Asia/Shanghai".to_string(),         // CST = UTC+8
        330 => "Asia/Kolkata".to_string(),          // IST = UTC+5:30
        660 => "Australia/Sydney".to_string(),      // AEDT = UTC+11
        780 => "Pacific/Auckland".to_string(),      // NZDT = UTC+13
        _ => "UTC".to_string(),
    }
}

fn hash_string(s: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}