//! Entropy governor: deterministic per-site noise derivation.
//! Uses HMAC-SHA256 (via ring) to derive stable per-(persona, site) seeds.

use crate::persona::Persona;
use ring::hmac;
use sha2::{Digest, Sha256};

/// Entropy governor for deriving per-site noise seeds.
pub struct EntropyGovernor {
    persona_seed: u64,
    canvas_base_seed: u64,
    audio_base_seed: u64,
}

impl EntropyGovernor {
    /// Create a new entropy governor from a persona.
    pub fn new(persona: &Persona) -> Self {
        Self {
            persona_seed: persona.seed,
            canvas_base_seed: persona.canvas_noise_seed.0,
            audio_base_seed: persona.audio_noise_seed.0,
        }
    }

    /// Derive a deterministic per-site seed for canvas noise.
    /// Same (persona, site_key) always produces same seed.
    /// Different sites produce different seeds.
    pub fn derive_canvas_seed(&self, site_key: &str) -> u64 {
        derive_site_seed(self.canvas_base_seed, site_key, "canvas")
    }

    /// Derive a deterministic per-site seed for audio noise.
    pub fn derive_audio_seed(&self, site_key: &str) -> u64 {
        derive_site_seed(self.audio_base_seed, site_key, "audio")
    }

    /// Derive a generic per-site seed for any purpose.
    pub fn derive_seed(&self, site_key: &str, purpose: &str) -> u64 {
        derive_site_seed(self.persona_seed, site_key, purpose)
    }
}

/// Derive a site-specific seed using HMAC-SHA256.
/// 
/// This is deterministic: same (base_seed, site_key, purpose) always returns same value.
/// Different site_keys produce uncorrelated seeds.
/// 
/// Uses ring's HMAC for cryptographic strength.
pub fn derive_site_seed(base_seed: u64, site_key: &str, purpose: &str) -> u64 {
    // Create HMAC key from base seed
    let key_bytes = base_seed.to_le_bytes();
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key_bytes);
    
    // Create message: purpose || site_key
    let mut message = Vec::with_capacity(purpose.len() + site_key.len() + 1);
    message.extend_from_slice(purpose.as_bytes());
    message.push(0); // separator
    message.extend_from_slice(site_key.as_bytes());
    
    // Compute HMAC
    let tag = hmac::sign(&key, &message);
    
    // Take first 8 bytes as u64
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&tag.as_ref()[..8]);
    u64::from_le_bytes(bytes)
}

/// Derive a canvas noise seed for a specific site.
/// Convenience function that doesn't require EntropyGovernor struct.
pub fn derive_canvas_seed(persona: &Persona, site_key: &str) -> u64 {
    let gov = EntropyGovernor::new(persona);
    gov.derive_canvas_seed(site_key)
}

/// Derive an audio noise seed for a specific site.
pub fn derive_audio_seed(persona: &Persona, site_key: &str) -> u64 {
    let gov = EntropyGovernor::new(persona);
    gov.derive_audio_seed(site_key)
}

/// Derive a generic seed for a specific site and purpose.
pub fn derive_site_seed_generic(persona: &Persona, site_key: &str, purpose: &str) -> u64 {
    let gov = EntropyGovernor::new(persona);
    gov.derive_seed(site_key, purpose)
}

/// Generate deterministic noise bytes for canvas pixel manipulation.
/// Returns a vector of noise bytes (0-255) of the requested length.
pub fn generate_canvas_noise(persona: &Persona, site_key: &str, length: usize) -> Vec<u8> {
    let seed = derive_canvas_seed(persona, site_key);
    generate_noise_bytes(seed, length)
}

/// Generate deterministic noise bytes for audio processing.
pub fn generate_audio_noise(persona: &Persona, site_key: &str, length: usize) -> Vec<u8> {
    let seed = derive_audio_seed(persona, site_key);
    generate_noise_bytes(seed, length)
}

/// Generate deterministic noise bytes from a seed using SHA256 in counter mode.
fn generate_noise_bytes(seed: u64, length: usize) -> Vec<u8> {
    let mut output = Vec::with_capacity(length);
    let mut counter = 0u64;
    
    while output.len() < length {
        let mut hasher = Sha256::new();
        hasher.update(seed.to_le_bytes());
        hasher.update(counter.to_le_bytes());
        let hash = hasher.finalize();
        
        let remaining = length - output.len();
        let take = std::cmp::min(32, remaining);
        output.extend_from_slice(&hash[..take]);
        
        counter += 1;
    }
    
    output
}

/// Apply canvas noise to pixel data (XOR with deterministic noise).
/// This is the core canvas fingerprinting function.
/// 
/// `pixels` is RGBA data (4 bytes per pixel).
/// `region` identifies the canvas region (e.g., "full", "rect_100x100").
pub fn apply_canvas_noise(persona: &Persona, site_key: &str, pixels: &mut [u8], region: &str) {
    let region_key = format!("{}::{}", site_key, region);
    let noise = generate_canvas_noise(persona, &region_key, pixels.len());
    
    for (pixel, noise_byte) in pixels.iter_mut().zip(noise.iter()) {
        // XOR only the low 2 bits for subtle, plausible noise (±1 LSB)
        *pixel ^= noise_byte & 0x03;
    }
}

/// Apply audio noise to sample data (additive deterministic noise).
/// `samples` is f32 audio data in range [-1.0, 1.0].
pub fn apply_audio_noise(persona: &Persona, site_key: &str, samples: &mut [f32], region: &str) {
    let region_key = format!("{}::{}", site_key, region);
    let seed = derive_audio_seed(persona, &region_key);
    
    let mut counter = 0u64;
    for sample in samples.iter_mut() {
        let mut hasher = Sha256::new();
        hasher.update(seed.to_le_bytes());
        hasher.update(counter.to_le_bytes());
        let hash = hasher.finalize();
        
        // Convert first 4 bytes to f32 in range [-1, 1], scale to ±1 LSB at 24-bit
        let noise_bits = u32::from_le_bytes([hash[0], hash[1], hash[2], hash[3]]);
        let noise = (noise_bits as f32 / u32::MAX as f32) * 2.0 - 1.0;
        let lsb_24bit = 1.0 / (1 << 24) as f32;
        
        *sample += noise * lsb_24bit;
        *sample = sample.clamp(-1.0, 1.0);
        
        counter += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona::{Persona, PersonaProfile};

    fn test_persona() -> Persona {
        Persona::from_profile(PersonaProfile::Chrome131Win11, 0x123456789ABCDEF0)
    }

    #[test]
    fn test_derive_canvas_seed_deterministic() {
        let persona = test_persona();
        let seed1 = derive_canvas_seed(&persona, "example.com");
        let seed2 = derive_canvas_seed(&persona, "example.com");
        assert_eq!(seed1, seed2, "Same site should produce same seed");
    }

    #[test]
    fn test_derive_canvas_seed_different_sites() {
        let persona = test_persona();
        let seed1 = derive_canvas_seed(&persona, "example.com");
        let seed2 = derive_canvas_seed(&persona, "other.com");
        assert_ne!(seed1, seed2, "Different sites should produce different seeds");
    }

    #[test]
    fn test_derive_audio_seed_deterministic() {
        let persona = test_persona();
        let seed1 = derive_audio_seed(&persona, "example.com");
        let seed2 = derive_audio_seed(&persona, "example.com");
        assert_eq!(seed1, seed2, "Same site should produce same audio seed");
    }

    #[test]
    fn test_canvas_audio_seeds_different() {
        let persona = test_persona();
        let canvas_seed = derive_canvas_seed(&persona, "example.com");
        let audio_seed = derive_audio_seed(&persona, "example.com");
        assert_ne!(canvas_seed, audio_seed, "Canvas and audio seeds should differ");
    }

    #[test]
    fn test_different_personas_different_seeds() {
        let persona1 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x1111111111111111);
        let persona2 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x2222222222222222);
        let seed1 = derive_canvas_seed(&persona1, "example.com");
        let seed2 = derive_canvas_seed(&persona2, "example.com");
        assert_ne!(seed1, seed2, "Different personas should produce different seeds");
    }

    #[test]
    fn test_generate_canvas_noise_deterministic() {
        let persona = test_persona();
        let noise1 = generate_canvas_noise(&persona, "example.com", 100);
        let noise2 = generate_canvas_noise(&persona, "example.com", 100);
        assert_eq!(noise1, noise2, "Noise should be deterministic");
    }

    #[test]
    fn test_apply_canvas_noise_reversible() {
        let persona = test_persona();
        let mut pixels = vec![0x80u8; 100]; // Mid-gray
        let original = pixels.clone();
        
        apply_canvas_noise(&persona, "example.com", &mut pixels, "test");
        
        // Apply again - XOR twice should restore (since noise is deterministic)
        apply_canvas_noise(&persona, "example.com", &mut pixels, "test");
        
        assert_eq!(pixels, original, "Double XOR should restore original");
    }

    #[test]
    fn test_apply_audio_noise_bounded() {
        let persona = test_persona();
        let mut samples = vec![0.0f32; 1000];
        
        apply_audio_noise(&persona, "example.com", &mut samples, "test");
        
        for sample in samples {
            assert!(sample >= -1.0 && sample <= 1.0, "Audio samples must stay in [-1, 1]");
        }
    }

    #[test]
    fn test_entropy_governor() {
        let persona = test_persona();
        let gov = EntropyGovernor::new(&persona);
        
        let seed1 = gov.derive_canvas_seed("example.com");
        let seed2 = gov.derive_canvas_seed("example.com");
        assert_eq!(seed1, seed2);
        
        let seed3 = gov.derive_audio_seed("example.com");
        assert_ne!(seed1, seed3);
        
        let seed4 = gov.derive_seed("example.com", "webgl");
        assert_ne!(seed1, seed4);
    }
}