//! Comprehensive tests for the fp crate.

use fp::persona::{Persona, PersonaProfile, PersonaGenerator};
use fp::linter::{lint, is_consistent};
use fp::entropy::{derive_canvas_seed, derive_audio_seed, generate_canvas_noise, apply_canvas_noise, EntropyGovernor};
use fp::prelude::fingerprint_prelude;

#[test]
fn test_persona_generation_deterministic() {
    let mut gen1 = PersonaGenerator::new(PersonaProfile::Chrome131Win11, 0xDEADBEEF);
    let mut gen2 = PersonaGenerator::new(PersonaProfile::Chrome131Win11, 0xDEADBEEF);
    
    let p1 = gen1.generate();
    let p2 = gen2.generate();
    
    assert_eq!(p1, p2, "Same seed should produce identical persona");
}

#[test]
fn test_persona_generation_different_seeds() {
    let mut gen1 = PersonaGenerator::new(PersonaProfile::Chrome131Win11, 0x1111111111111111);
    let mut gen2 = PersonaGenerator::new(PersonaProfile::Chrome131Win11, 0x2222222222222222);
    
    let p1 = gen1.generate();
    let p2 = gen2.generate();
    
    assert_ne!(p1.seed, p2.seed);
    assert_ne!(p1.canvas_noise_seed.0, p2.canvas_noise_seed.0);
    assert_ne!(p1.audio_noise_seed.0, p2.audio_noise_seed.0);
}

#[test]
fn test_all_profiles_generate_valid_personas() {
    let profiles = [
        PersonaProfile::Chrome131Win11,
        PersonaProfile::Chrome131MacOS,
        PersonaProfile::Chrome131Linux,
        PersonaProfile::Chrome131Android,
        PersonaProfile::FirefoxLinux,
    ];
    
    for profile in profiles {
        let persona = Persona::from_profile(profile, 0x123456789ABCDEF0);
        
        // Basic validity
        assert!(!persona.user_agent.is_empty());
        assert!(!persona.platform.is_empty());
        assert!(!persona.ua_client_hints.brands.is_empty());
        assert!(persona.viewport.width > 0);
        assert!(persona.viewport.height > 0);
        assert!(persona.screen.width > 0);
        assert!(persona.screen.height > 0);
        assert!(!persona.timezone.iana_name.is_empty());
        assert!(!persona.languages.is_empty());
        assert!(!persona.locales.is_empty());
        assert!(persona.hardware_concurrency > 0);
        assert!(persona.device_memory > 0.0);
        assert!(!persona.webgl.vendor.is_empty());
        assert!(!persona.webgl.renderer.is_empty());
        assert!(persona.canvas_noise_seed.0 != 0);
        assert!(persona.audio_noise_seed.0 != 0);
        assert!(!persona.fonts.is_empty());
    }
}

#[test]
fn test_persona_passes_all_lint_rules() {
    let profiles = [
        PersonaProfile::Chrome131Win11,
        PersonaProfile::Chrome131MacOS,
        PersonaProfile::Chrome131Linux,
        PersonaProfile::Chrome131Android,
    ];
    
    for profile in profiles {
        let persona = Persona::from_profile(profile, 0x123456789ABCDEF0);
        let violations = lint(&persona);
        
        // Print violations for debugging
        if !violations.is_empty() {
            for v in &violations {
                eprintln!("Profile {:?} violation: {} - {}", profile, v.rule_id, v.details);
            }
        }
        
        assert!(violations.is_empty(), "Profile {:?} should pass all lint rules, got {} violations", profile, violations.len());
    }
}

#[test]
fn test_lint_rule_count() {
    use fp::linter::LINT_RULES;
    assert!(LINT_RULES.len() >= 47, "Must have at least 47 lint rules, got {}", LINT_RULES.len());
    println!("Total lint rules: {}", LINT_RULES.len());
}

#[test]
fn test_corrupted_persona_fails_specific_rules() {
    let mut persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    
    // Corrupt: UA major version mismatch
    persona.user_agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/120.0.0.0 Safari/537.36".to_string();
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "UA-01"), "Should fail UA-01");
    
    // Corrupt: platform mismatch
    persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    persona.platform = "MacIntel".to_string();
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "PL-01"), "Should fail PL-01");
    
    // Corrupt: screen avail > total
    persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    persona.screen.avail_width = 2000;
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "SC-01"), "Should fail SC-01");
    
    // Corrupt: device memory non-standard
    persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    persona.device_memory = 3.0;
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "HW-01"), "Should fail HW-01");
    
    // Corrupt: hardware concurrency implausible
    persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    persona.hardware_concurrency = 3;
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "HW-02"), "Should fail HW-02");
    
    // Corrupt: zero noise seed
    persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    persona.canvas_noise_seed = fp::persona::CanvasNoiseSeed(0);
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "NS-01"), "Should fail NS-01");
    
    // Corrupt: HeadlessChrome in UA
    persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    persona.user_agent = "Mozilla/5.0 HeadlessChrome/131.0.0.0".to_string();
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "HL-03"), "Should fail HL-03");

    // KYVELIX-WKA56: the high-entropy UA-CH surface.
    // The frozen reduced-UA OS token must never be reported as the real
    // release (the pre-WKA56 macOS persona did exactly that).
    persona = Persona::from_profile(PersonaProfile::Chrome131MacOS, 0x123456789ABCDEF0);
    persona.ua_client_hints.platform_version = "10_15_7".to_string();
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "UA-11"), "Should fail UA-11");

    // An empty platformVersion is a missing high-entropy surface.
    persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    persona.ua_client_hints.platform_version = String::new();
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "UA-09"), "Should fail UA-09");

    // x86 with a non-64 pointer width is not a Chrome build.
    persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    persona.ua_client_hints.bitness = "32".to_string();
    let violations = lint(&persona);
    assert!(violations.iter().any(|v| v.rule_id == "UA-10"), "Should fail UA-10");
}

#[test]
fn test_entropy_governor_deterministic() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    let gov = EntropyGovernor::new(&persona);
    
    let seed1 = gov.derive_canvas_seed("example.com");
    let seed2 = gov.derive_canvas_seed("example.com");
    assert_eq!(seed1, seed2);
    
    let seed3 = gov.derive_audio_seed("example.com");
    assert_ne!(seed1, seed3);
}

#[test]
fn test_entropy_cross_site_different() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    
    let seed1 = derive_canvas_seed(&persona, "site1.com");
    let seed2 = derive_canvas_seed(&persona, "site2.com");
    assert_ne!(seed1, seed2, "Different sites must have different seeds");
    
    let seed3 = derive_audio_seed(&persona, "site1.com");
    let seed4 = derive_audio_seed(&persona, "site2.com");
    assert_ne!(seed3, seed4);
}

#[test]
fn test_entropy_different_personas_different() {
    let p1 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x1111111111111111);
    let p2 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x2222222222222222);
    
    let seed1 = derive_canvas_seed(&p1, "example.com");
    let seed2 = derive_canvas_seed(&p2, "example.com");
    assert_ne!(seed1, seed2, "Different personas must have different seeds");
}

#[test]
fn test_canvas_noise_generation() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    
    let noise1 = generate_canvas_noise(&persona, "example.com", 100);
    let noise2 = generate_canvas_noise(&persona, "example.com", 100);
    assert_eq!(noise1, noise2, "Noise must be deterministic");
    assert_eq!(noise1.len(), 100);
    
    // Noise should vary
    let unique: std::collections::HashSet<_> = noise1.iter().collect();
    assert!(unique.len() > 1, "Noise should have variation");
}

#[test]
fn test_apply_canvas_noise_reversible() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    let mut pixels = vec![0x80u8; 200]; // Mid-gray RGBA
    let original = pixels.clone();
    
    apply_canvas_noise(&persona, "example.com", &mut pixels, "test_region");
    
    // Pixels should be modified
    assert_ne!(pixels, original, "Noise should modify pixels");
    
    // Apply again - XOR twice restores
    apply_canvas_noise(&persona, "example.com", &mut pixels, "test_region");
    assert_eq!(pixels, original, "Double XOR should restore original");
}

#[test]
fn test_prelude_generation_all_profiles() {
    let profiles = [
        PersonaProfile::Chrome131Win11,
        PersonaProfile::Chrome131MacOS,
        PersonaProfile::Chrome131Linux,
        PersonaProfile::Chrome131Android,
        PersonaProfile::FirefoxLinux,
    ];
    
    for profile in profiles {
        let persona = Persona::from_profile(profile, 0x123456789ABCDEF0);
        let prelude = fingerprint_prelude(&persona);
        
        // Must contain key fingerprinting vectors
        assert!(prelude.contains("userAgent"), "Missing userAgent for {:?}", profile);
        assert!(prelude.contains("webdriver"), "Missing webdriver for {:?}", profile);
        assert!(prelude.contains("chrome"), "Missing window.chrome for {:?}", profile);
        assert!(prelude.contains("getTimezoneOffset"), "Missing timezone for {:?}", profile);
        assert!(prelude.contains("CanvasRenderingContext2D"), "Missing canvas for {:?}", profile);
        assert!(prelude.contains("WebGLRenderingContext"), "Missing webgl for {:?}", profile);
        assert!(prelude.contains("AudioContext"), "Missing audio for {:?}", profile);
        assert!(prelude.contains("fonts"), "Missing fonts for {:?}", profile);
        assert!(prelude.contains("userAgentData"), "Missing userAgentData for {:?}", profile);
        assert!(prelude.contains("permissions"), "Missing permissions for {:?}", profile);
        assert!(prelude.contains("plugins"), "Missing plugins for {:?}", profile);
        assert!(prelude.contains("mimeTypes"), "Missing mimeTypes for {:?}", profile);
        assert!(prelude.contains("__kyInstallPerformance"), "Missing performance installer for {:?}", profile);
        assert!(prelude.contains("performance"), "Missing performance surface for {:?}", profile);
        assert!(prelude.contains("RTCPeerConnection"), "Missing WebRTC for {:?}", profile);
        assert!(prelude.contains("battery"), "Missing battery for {:?}", profile);
        assert!(prelude.contains("mediaDevices"), "Missing mediaDevices for {:?}", profile);
        
        // Should be valid JS (no obvious syntax errors)
        assert!(prelude.len() > 5000, "Prelude too short for {:?}: {} bytes", profile, prelude.len());
    }
}

#[test]
fn test_prelude_contains_persona_specific_data() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    let prelude = fingerprint_prelude(&persona);
    
    // Check specific values from the persona are embedded
    assert!(prelude.contains(&persona.user_agent));
    assert!(prelude.contains(&persona.platform));
    assert!(prelude.contains(&persona.webgl.vendor));
    assert!(prelude.contains(&persona.webgl.renderer));
    assert!(prelude.contains(&persona.timezone.iana_name));
    assert!(prelude.contains(&persona.timezone.offset_minutes.to_string()));
    assert!(prelude.contains(&persona.hardware_concurrency.to_string()));
    assert!(prelude.contains(&persona.device_memory.to_string()));
    assert!(prelude.contains(&persona.canvas_noise_seed.0.to_string()));
    assert!(prelude.contains(&persona.audio_noise_seed.0.to_string()));
}

#[test]
fn test_persona_serialization() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    
    // Serialize to JSON
    let json = serde_json::to_string(&persona).expect("Serialization failed");
    assert!(!json.is_empty());
    
    // Deserialize back
    let deserialized: Persona = serde_json::from_str(&json).expect("Deserialization failed");
    assert_eq!(persona, deserialized);
}

#[test]
fn test_persona_from_profile_convenience() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEADBEEF);
    // Seed should be non-zero and different from input seed
    assert_ne!(persona.seed, 0);
    assert_ne!(persona.seed, 0xDEADBEEF);
    // Canvas and audio seeds should also be non-zero and different
    assert_ne!(persona.canvas_noise_seed.0, 0);
    assert_ne!(persona.audio_noise_seed.0, 0);
    assert_ne!(persona.canvas_noise_seed.0, persona.seed);
    assert_ne!(persona.audio_noise_seed.0, persona.seed);
}

#[test]
fn test_chrome_version_extraction() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    
    let ua_major = persona.chrome_major_version().expect("Should extract UA major");
    let uach_major = persona.ua_ch_major_version().expect("Should extract UA-CH major");
    
    assert_eq!(ua_major, 131);
    assert_eq!(uach_major, 131);
    assert_eq!(ua_major, uach_major);
}

#[test]
fn test_ua_client_hints_structure() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    let hints = &persona.ua_client_hints;

    // KYVELIX-M6-FP (Agent C): Chrome 131's `navigator.userAgentData.brands`
    // JS surface reports exactly TWO entries — `Chromium` and the GREASE
    // token — with bare unquoted values. The old expectation of 3 entries
    // (including a quoted `"Not;A Brand"` and a `Google Chrome` brand) was
    // the persona self-contradiction the M6 probe caught.
    assert_eq!(hints.brands.len(), 2);
    assert!(hints.brands.iter().any(|b| b.brand == "Not_A Brand"));
    assert!(hints.brands.iter().any(|b| b.brand == "Chromium"));
    for b in &hints.brands {
        assert!(!b.brand.contains('"'), "brand must be unquoted: {}", b.brand);
        assert!(!b.version.contains('"'), "version must be unquoted: {}", b.version);
    }
    assert_eq!(hints.full_version, "131.0.6778.204");
    assert_eq!(hints.platform, "Windows");
    assert_eq!(hints.architecture, "x86");
    assert_eq!(hints.bitness, "64");
    assert!(!hints.mobile);
}

#[test]
fn test_mobile_profile_has_mobile_flag() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Android, 0x123456789ABCDEF0);
    assert!(persona.ua_client_hints.mobile);
    assert!(persona.user_agent.contains("Mobile"));
    assert!(persona.viewport.width < 800); // Mobile viewport
}

#[test]
fn test_firefox_profile_different_ua() {
    let persona = Persona::from_profile(PersonaProfile::FirefoxLinux, 0x123456789ABCDEF0);
    assert!(persona.user_agent.contains("Firefox"));
    assert!(!persona.user_agent.contains("Chrome"));
    assert_eq!(persona.webgl.vendor, "Mozilla");
}

#[test]
fn test_xorshift_prng_properties() {
    use fp::persona::Xorshift64Star;
    
    let mut rng = Xorshift64Star::new(0x123456789ABCDEF0);
    
    // Generate sequence
    let mut values = Vec::new();
    for _ in 0..1000 {
        values.push(rng.next_u64());
    }
    
    // All values should be different (period is 2^64-1)
    let unique: std::collections::HashSet<_> = values.iter().collect();
    assert_eq!(unique.len(), 1000, "PRNG should not repeat in 1000 iterations");
    
    // Deterministic
    let mut rng2 = Xorshift64Star::new(0x123456789ABCDEF0);
    for v in values {
        assert_eq!(rng2.next_u64(), v);
    }
}

#[test]
fn test_lint_rule_ids_unique() {
    use fp::linter::LINT_RULES;
    let mut ids = std::collections::HashSet::new();
    for rule in LINT_RULES {
        assert!(ids.insert(rule.id), "Duplicate rule ID: {}", rule.id);
    }
}

#[test]
fn test_is_consistent_helper() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    assert!(is_consistent(&persona));
    
    let mut bad = persona.clone();
    bad.device_memory = 3.0; // Non-standard
    assert!(!is_consistent(&bad));
}

#[test]
fn test_entropy_governor_generic_seed() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    let gov = EntropyGovernor::new(&persona);
    
    let seed1 = gov.derive_seed("example.com", "webgl");
    let seed2 = gov.derive_seed("example.com", "webgl");
    assert_eq!(seed1, seed2);
    
    let seed3 = gov.derive_seed("example.com", "canvas");
    assert_ne!(seed1, seed3, "Different purposes should give different seeds");
}

#[test]
fn test_audio_noise_application() {
    use fp::entropy::apply_audio_noise;
    
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0);
    let mut samples = vec![0.0f32; 1000];
    
    apply_audio_noise(&persona, "example.com", &mut samples, "test");
    
    // All samples should be in valid range
    for s in &samples {
        assert!(*s >= -1.0 && *s <= 1.0, "Audio sample out of range: {}", s);
    }
    
    // Should have some variation (not all zero)
    let non_zero = samples.iter().filter(|&&s| s != 0.0).count();
    assert!(non_zero > 0, "Audio noise should produce non-zero samples");
}

#[test]
fn test_all_profiles_have_distinct_fingerprints() {
    let profiles = [
        PersonaProfile::Chrome131Win11,
        PersonaProfile::Chrome131MacOS,
        PersonaProfile::Chrome131Linux,
        PersonaProfile::Chrome131Android,
        PersonaProfile::FirefoxLinux,
    ];
    
    let mut seeds = Vec::new();
    for (i, profile) in profiles.iter().enumerate() {
        // Use different seeds for different profiles to test distinctness
        let seed = 0x123456789ABCDEF0 + i as u64;
        let persona = Persona::from_profile(*profile, seed);
        seeds.push(persona.seed);
        seeds.push(persona.canvas_noise_seed.0);
        seeds.push(persona.audio_noise_seed.0);
    }
    
    // All seeds should be unique
    let unique: std::collections::HashSet<_> = seeds.iter().collect();
    assert_eq!(unique.len(), seeds.len(), "All profiles should have distinct seeds");
}

#[test]
fn test_viewport_screen_consistency() {
    let profiles = [
        PersonaProfile::Chrome131Win11,
        PersonaProfile::Chrome131MacOS,
        PersonaProfile::Chrome131Linux,
        PersonaProfile::Chrome131Android,
        PersonaProfile::FirefoxLinux,
    ];
    
    for profile in profiles {
        let persona = Persona::from_profile(profile, 0x123456789ABCDEF0);
        
        // Viewport should fit within screen avail
        assert!(persona.viewport.width <= persona.screen.avail_width, 
            "{:?}: viewport width {} > screen avail width {}", profile, persona.viewport.width, persona.screen.avail_width);
        assert!(persona.viewport.height <= persona.screen.avail_height,
            "{:?}: viewport height {} > screen avail height {}", profile, persona.viewport.height, persona.screen.avail_height);
        
        // Screen avail should fit within total
        assert!(persona.screen.avail_width <= persona.screen.width);
        assert!(persona.screen.avail_height <= persona.screen.height);
    }
}

#[test]
fn test_timezone_offsets_correct() {
    // Test that our hardcoded offsets match expectations
    let win11 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x1);
    assert_eq!(win11.timezone.offset_minutes, -480); // PST
    
    let macos = Persona::from_profile(PersonaProfile::Chrome131MacOS, 0x1);
    assert_eq!(macos.timezone.offset_minutes, -300); // EST
    
    let linux = Persona::from_profile(PersonaProfile::Chrome131Linux, 0x1);
    assert_eq!(linux.timezone.offset_minutes, 60); // CET
    
    let android = Persona::from_profile(PersonaProfile::Chrome131Android, 0x1);
    assert_eq!(android.timezone.offset_minutes, -480); // PST
    
    let firefox = Persona::from_profile(PersonaProfile::FirefoxLinux, 0x1);
    assert_eq!(firefox.timezone.offset_minutes, 0); // UTC
}

#[test]
fn test_fonts_platform_appropriate() {
    let win11 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x1);
    let fonts_lower: Vec<String> = win11.fonts.iter().map(|f| f.to_lowercase()).collect();
    assert!(fonts_lower.iter().any(|f| f.contains("segoe") || f.contains("arial") || f.contains("calibri")));
    
    let macos = Persona::from_profile(PersonaProfile::Chrome131MacOS, 0x1);
    let fonts_lower: Vec<String> = macos.fonts.iter().map(|f| f.to_lowercase()).collect();
    assert!(fonts_lower.iter().any(|f| f.contains("san francisco") || f.contains("helvetica") || f.contains("avenir")));
    
    let linux = Persona::from_profile(PersonaProfile::Chrome131Linux, 0x1);
    let fonts_lower: Vec<String> = linux.fonts.iter().map(|f| f.to_lowercase()).collect();
    assert!(fonts_lower.iter().any(|f| f.contains("dejavu") || f.contains("liberation") || f.contains("noto") || f.contains("ubuntu")));
    
    let android = Persona::from_profile(PersonaProfile::Chrome131Android, 0x1);
    let fonts_lower: Vec<String> = android.fonts.iter().map(|f| f.to_lowercase()).collect();
    assert!(fonts_lower.iter().any(|f| f.contains("roboto") || f.contains("noto") || f.contains("droid")));
}