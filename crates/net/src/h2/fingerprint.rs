//! HTTP/2 fingerprint parity with Chrome (readme.md §6.2, §8.1 H2/QUIC fingerprint).
//!
//! Chrome-parity SETTINGS, priority behavior, WINDOW_UPDATE patterns.

use crate::h2::flow::ConnectionFlowControl;
use crate::h2::frames::{Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId};

/// H2 fingerprint profile (per persona).
#[derive(Debug, Clone)]
pub struct H2Profile {
    /// Known SETTINGS to send immediately after preface (Chrome 131 wire order:
    /// 1,2,4,6 — no MAX_CONCURRENT_STREAMS, no MAX_FRAME_SIZE).
    pub settings: Vec<Setting>,
    /// Pinned GREASE SETTINGS id. `None` (the Chrome-parity default) draws a
    /// fresh `0x?A?A` id per connection exactly like Chrome; `Some(id)` pins it
    /// for tests and reproducible personas.
    pub unknown_setting_id: Option<u16>,
    /// Injectable RNG seed for the GREASE id/value draws. `None` = entropy from
    /// the clock + a process-wide counter (production); `Some(seed)` makes the
    /// draw fully deterministic so golden tests can pin it.
    pub grease_rng_seed: Option<u64>,
    /// Whether to send standalone PRIORITY frames (Chrome sends none since v108).
    pub send_priority: bool,
    /// Initial connection WINDOW_UPDATE increment (Chrome 131: 15,663,105).
    pub initial_connection_window_update: u32,
    /// Stream initial window size.
    pub initial_stream_window: u32,
    /// Whether to emit RFC 9218 PRIORITY_UPDATE frames. Chrome 131 does NOT —
    /// it carries urgency in the `priority` request header instead.
    pub use_priority_update: bool,
    /// RFC 9218 `priority` request-header value (e.g. `"u=0, i"`). Chrome embeds
    /// stream priority in HEADERS + this header, not standalone PRIORITY frames.
    pub priority_header: String,
    /// Max concurrent streams (internal cap; not advertised — Chrome omits it).
    pub max_concurrent_streams: u32,
    /// Max frame size (RFC default 16384; not advertised — Chrome omits it).
    pub max_frame_size: u32,
    /// Max header list size.
    pub max_header_list_size: u32,
    /// Header table size.
    pub header_table_size: u32,
    /// Enable push.
    pub enable_push: u32,
    /// Whether to advertise SETTINGS_MAX_CONCURRENT_STREAMS (id 3) in the
    /// initial SETTINGS frame. Chrome omits it (fingerprint parity), but
    /// advertising it tells the server the client can handle more concurrent
    /// streams, which can improve multiplexed subresource loads on origins
    /// that honor it. Default `false` for Chrome-parity wire behavior.
    pub advertise_max_concurrent_streams: bool,
}

impl Default for H2Profile {
    fn default() -> Self {
        Self::chrome_131_windows()
    }
}

impl H2Profile {
    /// Chrome 131 on Windows 11 profile (readme.md §6.2).
    ///
    /// Aligned to the measured capture (`tests/chrome-reference/chrome/h2-netlog.json`):
    /// SETTINGS wire order 1,2,4,6 + one GREASE-style unknown id drawn per
    /// connection from Chrome's `0x?A?A` family; connection WINDOW_UPDATE delta
    /// 15,663,105; priority embedded in HEADERS + RFC 9218 `priority` header; no
    /// standalone PRIORITY frames.
    pub fn chrome_131_windows() -> Self {
        Self {
            settings: vec![
                Setting {
                    id: SettingId::HeaderTableSize,
                    value: 65536,
                },
                Setting {
                    id: SettingId::EnablePush,
                    value: 0,
                },
                Setting {
                    id: SettingId::InitialWindowSize,
                    value: 6_291_456,
                }, // 6MB
                Setting {
                    id: SettingId::MaxHeaderListSize,
                    value: 262_144,
                },
            ],
            // Chrome randomizes BOTH the GREASE id and its value every
            // connection (net/spdy/spdy_session.cc SendInitialData). `None` =
            // "draw a fresh one"; a pinned id is only for tests/personas.
            unknown_setting_id: None,
            grease_rng_seed: None,
            send_priority: false,
            initial_connection_window_update: 15_663_105, // 15,728,640 - 65,535
            initial_stream_window: 6_291_456,
            use_priority_update: false, // Chrome uses the `priority` request header, not PRIORITY_UPDATE
            priority_header: "u=0, i".to_string(),
            max_concurrent_streams: 1000,
            max_frame_size: 16384,
            max_header_list_size: 262_144,
            header_table_size: 65536,
            enable_push: 0,
            advertise_max_concurrent_streams: false,
        }
    }

    /// Chrome 131 on macOS profile.
    pub fn chrome_131_macos() -> Self {
        let mut p = Self::chrome_131_windows();
        // macOS Chrome has slightly different values
        p.settings
            .iter_mut()
            .find(|s| s.id == SettingId::InitialWindowSize)
            .map(|s| s.value = 6_291_456);
        p
    }

    /// Chrome 131 on Android profile.
    pub fn chrome_131_android() -> Self {
        let mut p = Self::chrome_131_windows();
        p.settings
            .iter_mut()
            .find(|s| s.id == SettingId::InitialWindowSize)
            .map(|s| s.value = 6_291_456);
        p
    }

    /// Chrome 131 on Linux profile.
    pub fn chrome_131_linux() -> Self {
        let mut p = Self::chrome_131_windows();
        p.settings
            .iter_mut()
            .find(|s| s.id == SettingId::InitialWindowSize)
            .map(|s| s.value = 6_291_456);
        p
    }

    /// Build the initial SETTINGS frame: the known settings (1,2,4,6) followed by
    /// the GREASE-style unknown setting (Chrome emits one per connection).
    ///
    /// When [`H2Profile::advertise_max_concurrent_streams`] is set, MAX_CONCURRENT_STREAMS
    /// (id 3) is appended after the known settings and before the GREASE entry.
    pub fn build_settings_frame(&self) -> Frame {
        let mut settings = self.settings.clone();
        if self.advertise_max_concurrent_streams {
            settings.push(Setting {
                id: SettingId::MaxConcurrentStreams,
                value: self.max_concurrent_streams,
            });
        }
        if let Some(id) = self.grease_setting_id() {
            let mut rng = self.grease_rng();
            let value = random_setting_value(&mut rng);
            settings.push(Setting {
                id: SettingId::Unknown(id),
                value,
            });
        }
        Frame {
            header: FrameHeader {
                length: (settings.len() * 6) as u32,
                frame_type: FrameType::Settings,
                flags: 0,
                stream_id: 0,
            },
            payload: FramePayload::Settings {
                settings,
                ack: false,
            },
        }
    }

    /// The GREASE SETTINGS id this profile would emit right now: the pinned id
    /// if set, otherwise a fresh draw from Chrome's `0x?A?A` family.
    pub fn grease_setting_id(&self) -> Option<u16> {
        self.unknown_setting_id
            .or_else(|| Some(random_grease_setting_id(&mut self.grease_rng())))
    }

    /// RNG for the GREASE draws. Seeded from [`H2Profile::grease_rng_seed`] when
    /// present (deterministic, for tests), otherwise from clock + counter entropy.
    fn grease_rng(&self) -> GreaseRng {
        match self.grease_rng_seed {
            Some(seed) => GreaseRng::from_seed(seed),
            None => GreaseRng::from_entropy(),
        }
    }

    /// Build the initial connection WINDOW_UPDATE frame (Chrome-specific).
    pub fn build_initial_window_update(&self) -> Frame {
        Frame {
            header: FrameHeader {
                length: 4,
                frame_type: FrameType::WindowUpdate,
                flags: 0,
                stream_id: 0,
            },
            payload: FramePayload::WindowUpdate {
                window_size_increment: self.initial_connection_window_update,
            },
        }
    }

    /// Apply profile to connection flow control.
    pub fn apply_to_connection(&self, conn: &mut ConnectionFlowControl) {
        conn.max_frame_size = self.max_frame_size;
        // The initial stream window is applied when streams are created.
    }

    /// Get initial stream window size.
    pub fn stream_initial_window(&self) -> u32 {
        self.initial_stream_window
    }
}

/// Deterministic, seed-injectable RNG for the GREASE draws.
///
/// xorshift64\* — the same family the value generator already used. Kept as a
/// struct (rather than a free function) so a golden test can pin a seed and get
/// a bit-for-bit reproducible SETTINGS frame, while production draws from
/// clock + counter entropy.
#[derive(Debug, Clone)]
pub struct GreaseRng {
    state: u64,
}

impl GreaseRng {
    /// Deterministic seed (tests, reproducible personas).
    pub fn from_seed(seed: u64) -> Self {
        Self { state: seed | 1 }
    }

    /// Production entropy: wall-clock nanoseconds mixed with a process-wide
    /// counter, so two connections in the same nanosecond still differ.
    pub fn from_entropy() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
        Self::from_seed(seed)
    }

    /// Next value in `[0, bound)`. `bound` must be a power of two — the mask
    /// below is exact only then (all current callers pass 16).
    fn next(&mut self, bound: u32) -> u32 {
        self.raw() & (bound - 1)
    }

    /// Full 32-bit draw (used for the GREASE value).
    fn next_u32(&mut self) -> u32 {
        self.raw()
    }

    /// One xorshift64\* step, returning its high 32 bits.
    fn raw(&mut self) -> u32 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }
}

/// Chrome's GREASE SETTINGS **id** generator.
///
/// Verbatim from Chromium `net/spdy/spdy_session.cc` (`SpdySession::SendInitialData`):
///
/// ```text
/// greased_id = 0x0a0a + 0x1000 * RandGenerator(0xf + 1)
///                      + 0x0010 * RandGenerator(0xf + 1);
/// ```
///
/// Every draw therefore lands in the `0x?A?A` family: nibbles 2 and 4 are
/// always `0xA`, nibbles 1 and 3 are uniform over `0x0..0xF` — 256 equally
/// likely ids. The five ids observed in the w110a Chrome captures
/// (43530=`0xAA1A`, 51898=`0xCA8A`, 43674=`0xAA9A`, 18970=`0x4A1A`,
/// 27258=`0x6A7A`) all match, which is what pinned the family.
///
/// Note this is NOT the RFC 8701 / QUIC `31*n+33` pattern — that one produces
/// `0x1F*n+0x21` ids and does not fit the observed SETTINGS values.
pub fn random_grease_setting_id(rng: &mut GreaseRng) -> u16 {
    let hi = rng.next(0x10);
    let lo = rng.next(0x10);
    0x0a0a + 0x1000 * hi as u16 + 0x0010 * lo as u16
}

/// Per-connection random u32 for the GREASE-style unknown SETTINGS value.
/// Chrome randomizes this every connection; only the id's presence is a stable
/// fingerprint element, so any value is acceptable (tests assert the id, not it).
fn random_setting_value(rng: &mut GreaseRng) -> u32 {
    rng.next_u32()
}

/// Stream priority, mirroring Chromium's `net::RequestPriority`
/// (`net/base/request_priority.h`). Blink assigns one per resource; the value
/// selects the HTTP/2 weight via [`chrome_h2_weight_byte`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestPriority {
    Throttled = 0,
    Idle = 1,
    Lowest = 2,
    Low = 3,
    Medium = 4,
    Highest = 5,
}

impl Default for RequestPriority {
    /// Chrome's `DEFAULT_PRIORITY`.
    fn default() -> Self {
        Self::Lowest
    }
}

/// Chrome's exact SPDY3→HTTP/2 weight mapping, returning the **wire byte**
/// (i.e. `weight - 1`, what RFC 9113 puts in the priority field).
///
/// Verbatim from quiche `spdy_protocol.cc`:
///
/// ```text
/// weight = floor(255.9 / 7 * (7 - spdy_priority)) + 1
/// ```
///
/// with `spdy_priority = MAXIMUM_PRIORITY - RequestPriority`
/// (`net/spdy/spdy_http_utils.cc` `ConvertRequestPriorityToSpdyPriority`).
/// Since HTTP/2 transmits `weight - 1`, the wire byte is
/// `floor(255.9 * (7 - spdy) / 7)` — evaluated in exact integer arithmetic as
/// `2559 * (7 - spdy) / 70` so there is no float rounding to argue about.
///
/// | `RequestPriority` | spdy | wire byte | logical weight |
/// |---|---|---|---|
/// | `Highest` | 0 | 255 | 256 |
/// | `Medium`  | 1 | 219 | 220 |
/// | `Low`     | 2 | 182 | 183 |
/// | `Lowest`  | 3 | 146 | 147 |
/// | `Idle`    | 4 | 109 | 110 |
/// | `Throttled` | 5 | 73 | 74 |
pub fn chrome_h2_weight_byte(priority: RequestPriority) -> u8 {
    const MAXIMUM_PRIORITY: u32 = 5;
    let spdy = MAXIMUM_PRIORITY - priority as u32;
    ((2559 * (7 - spdy)) / 70) as u8
}

/// KYVELIX-W378A: the RFC 9218 `priority` request-header value Chrome 131
/// carries for a given request priority (`u` = urgency 0..7, `i` = incremental).
///
/// Chrome's navigation stream is `u=0, i` (Highest); subresources ride
/// `u=2` (Medium) unless the page attached a Fetch Priority hint. The h2
/// driver now derives this from the SAME `RequestPriority` that selects the
/// HEADERS weight, instead of stamping one constant value on every stream, so
/// a server that schedules on the header can order the navigation before its
/// images.
pub fn rfc9218_priority_header(priority: RequestPriority) -> &'static str {
    match priority {
        RequestPriority::Highest => "u=0, i",
        RequestPriority::Medium => "u=2",
        RequestPriority::Low => "u=3",
        RequestPriority::Lowest => "u=5",
        RequestPriority::Idle => "u=6",
        RequestPriority::Throttled => "u=7",
    }
}

/// Priority frame builder (for completeness, though Chrome doesn't send PRIORITY).
#[derive(Debug, Clone, Copy)]
pub struct PriorityParam {
    pub stream_dependency: u32,
    pub weight: u8,
    pub exclusive: bool,
}

impl PriorityParam {
    pub fn to_frame(&self, stream_id: u32) -> Frame {
        Frame {
            header: FrameHeader {
                length: 5,
                frame_type: FrameType::Priority,
                flags: 0,
                stream_id,
            },
            payload: FramePayload::Priority {
                stream_dependency: self.stream_dependency,
                weight: self.weight,
                exclusive: self.exclusive,
            },
        }
    }
}

/// PRIORITY_UPDATE frame (RFC 9218) - Chrome uses this instead of PRIORITY.
#[derive(Debug, Clone, Copy)]
pub struct PriorityUpdate {
    pub prioritized_stream_id: u32,
    pub urgency: u8, // 0-7
    pub incremental: bool,
}

impl PriorityUpdate {
    /// Encode as PRIORITY_UPDATE frame (type 0x10 = 16, but we use extension).
    /// Note: PRIORITY_UPDATE is an extension frame type (0x10).
    /// For now we encode as a custom frame; real implementation would use
    /// the extended frame format.
    pub fn to_frame(&self) -> Frame {
        // PRIORITY_UPDATE frame format:
        // 31-bit Prioritized Stream ID
        // 1-bit Incremental (I)
        // 6-bit reserved
        // 3-bit Urgency
        let mut payload = Vec::with_capacity(5);
        payload.push((self.prioritized_stream_id >> 24) as u8);
        payload.push((self.prioritized_stream_id >> 16) as u8);
        payload.push((self.prioritized_stream_id >> 8) as u8);
        payload.push(self.prioritized_stream_id as u8);
        let mut byte = (self.urgency & 0x07) as u8;
        if self.incremental {
            byte |= 0x80;
        }
        payload.push(byte);

        Frame {
            header: FrameHeader {
                length: 5,
                frame_type: FrameType::from_u8(0x10).unwrap_or(FrameType::Priority), // Use Priority as placeholder
                flags: 0,
                stream_id: 0, // Connection-level
            },
            payload: FramePayload::Priority {
                stream_dependency: self.prioritized_stream_id,
                weight: self.urgency,
                exclusive: self.incremental,
            },
        }
    }
}

/// WINDOW_UPDATE pattern matching Chrome behavior.
pub struct WindowUpdatePattern;

impl WindowUpdatePattern {
    /// Chrome sends initial connection WINDOW_UPDATE immediately after SETTINGS ACK.
    /// Then sends stream WINDOW_UPDATE as data is consumed.
    pub fn initial_connection_update(profile: &H2Profile) -> Frame {
        profile.build_initial_window_update()
    }

    /// Stream WINDOW_UPDATE when receive window drops below threshold.
    /// Chrome uses aggressive WINDOW_UPDATE to keep pipe full.
    pub fn stream_update(stream_id: u32, increment: u32) -> Frame {
        Frame {
            header: FrameHeader {
                length: 4,
                frame_type: FrameType::WindowUpdate,
                flags: 0,
                stream_id,
            },
            payload: FramePayload::WindowUpdate {
                window_size_increment: increment,
            },
        }
    }
}

/// Build complete client preface + settings + window update per Chrome.
pub fn build_client_preface(profile: &H2Profile) -> Vec<Frame> {
    let mut frames = Vec::new();

    // 1. Connection preface (handled by transport)
    // 2. SETTINGS frame
    frames.push(profile.build_settings_frame());

    // 3. Initial connection WINDOW_UPDATE (Chrome-specific)
    frames.push(profile.build_initial_window_update());

    frames
}

/// Validate that received SETTINGS match expected Chrome server behavior.
pub fn validate_server_settings(settings: &[Setting]) -> Result<(), &'static str> {
    // Server should ACK our settings
    // Server may send its own settings
    for s in settings {
        match s.id {
            SettingId::MaxConcurrentStreams => {
                if s.value == 0 {
                    return Err("server SETTINGS_MAX_CONCURRENT_STREAMS = 0");
                }
            }
            SettingId::InitialWindowSize => {
                if s.value > 2_147_483_647 {
                    return Err("server SETTINGS_INITIAL_WINDOW_SIZE too large");
                }
            }
            SettingId::MaxFrameSize => {
                if s.value < 16384 || s.value > 16_777_215 {
                    return Err("server SETTINGS_MAX_FRAME_SIZE invalid");
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_131_profile_defaults() {
        let profile = H2Profile::chrome_131_windows();
        assert_eq!(profile.header_table_size, 65536);
        assert_eq!(profile.enable_push, 0);
        assert_eq!(profile.max_concurrent_streams, 1000);
        assert_eq!(profile.initial_stream_window, 6_291_456);
        assert_eq!(profile.max_frame_size, 16384);
        assert_eq!(profile.max_header_list_size, 262_144);
        assert!(!profile.send_priority);
        // Chrome 131 carries priority in HEADERS + the RFC 9218 request header,
        // NOT PRIORITY_UPDATE frames.
        assert!(!profile.use_priority_update);
        assert_eq!(profile.priority_header, "u=0, i");
        // Chrome 131 wire: SETTINGS 1,2,4,6 (no MAX_CONCURRENT_STREAMS / MAX_FRAME_SIZE).
        assert_eq!(profile.settings.len(), 4);
        assert_eq!(profile.settings[0].id, SettingId::HeaderTableSize);
        assert_eq!(profile.settings[1].id, SettingId::EnablePush);
        assert_eq!(profile.settings[2].id, SettingId::InitialWindowSize);
        assert_eq!(profile.settings[3].id, SettingId::MaxHeaderListSize);
        assert!(!profile
            .settings
            .iter()
            .any(|s| s.id == SettingId::MaxConcurrentStreams));
        assert!(!profile
            .settings
            .iter()
            .any(|s| s.id == SettingId::MaxFrameSize));
        // GREASE setting is emitted per connection with a randomized id.
        assert_eq!(
            profile.unknown_setting_id, None,
            "Chrome-parity default randomizes the id"
        );
        assert_eq!(
            profile.grease_rng_seed, None,
            "production draws use entropy, not a fixed seed"
        );
        // Connection WINDOW_UPDATE delta matches the capture (15,663,105).
        assert_eq!(profile.initial_connection_window_update, 15_663_105);
    }

    #[test]
    fn settings_frame_encoding() {
        let profile = H2Profile::chrome_131_windows();
        let frame = profile.build_settings_frame();
        assert_eq!(frame.header.frame_type, FrameType::Settings);
        assert_eq!(frame.header.stream_id, 0);
        // 4 known + 1 GREASE unknown = 5 settings * 6 bytes.
        assert_eq!(frame.header.length, (5 * 6) as u32);
        if let FramePayload::Settings { settings, ack } = frame.payload {
            assert!(!ack);
            assert_eq!(settings.len(), 5);
            // Wire order 1,2,4,6 then the GREASE id.
            assert_eq!(settings[0].id.to_u16(), 0x1);
            assert_eq!(settings[1].id.to_u16(), 0x2);
            assert_eq!(settings[2].id.to_u16(), 0x4);
            assert_eq!(settings[3].id.to_u16(), 0x6);
            // GREASE id is in the 0x?A?A family (nibbles 2 and 4 are 0xA).
            assert!(is_grease_0xa0a_family(settings[4].id.to_u16()));
        } else {
            panic!("wrong payload");
        }
    }

    /// Chrome's GREASE id family: `0x0a0a + 0x1000*rand(0..16) + 0x0010*rand(0..16)`.
    /// Every draw has nibbles 2 and 4 equal to `0xA`; nibbles 1 and 3 are free.
    fn is_grease_0xa0a_family(id: u16) -> bool {
        (id & 0x0F0F) == 0x0A0A
    }

    /// The GREASE id is drawn per connection, not pinned: repeated draws must
    /// not collapse onto a single value (8 draws all equal has probability
    /// ~(1/256)^7, so this cannot flake).
    #[test]
    fn grease_setting_id_is_randomized_per_connection() {
        let profile = H2Profile::chrome_131_windows();
        let ids: Vec<u16> = (0..8)
            .map(|_| profile.grease_setting_id().expect("GREASE id is emitted"))
            .collect();
        for id in &ids {
            assert!(
                is_grease_0xa0a_family(*id),
                "id {id:#06x} leaves the 0x?A?A family"
            );
        }
        let first = ids[0];
        assert!(
            ids.iter().any(|id| *id != first),
            "GREASE id must be redrawn per connection"
        );
    }

    /// The GREASE id distribution covers the whole `0x?A?A` family and is
    /// uniform over its 256 members (Chrome draws both nibbles independently).
    #[test]
    fn grease_setting_id_distribution_covers_0xa0a_family() {
        let mut rng = GreaseRng::from_seed(0x5EED_1234);
        let mut seen = [false; 256];
        for _ in 0..4096 {
            let id = random_grease_setting_id(&mut rng);
            assert!(
                is_grease_0xa0a_family(id),
                "id {id:#06x} leaves the 0x?A?A family"
            );
            let slot = (((id >> 12) & 0xF) << 4) | ((id >> 4) & 0xF);
            seen[slot as usize] = true;
        }
        let covered = seen.iter().filter(|s| **s).count();
        assert_eq!(covered, 256, "every 0x?A?A id must be reachable");
    }

    /// A pinned seed makes the GREASE id and value bit-for-bit reproducible,
    /// which is what lets the golden test assert an exact SETTINGS frame.
    #[test]
    fn grease_draw_is_deterministic_under_a_seed() {
        let seeded = || {
            let mut p = H2Profile::chrome_131_windows();
            p.grease_rng_seed = Some(0xABCD_1234);
            p
        };
        let a = seeded().build_settings_frame();
        let b = seeded().build_settings_frame();
        let pair = |f: Frame| match f.payload {
            FramePayload::Settings { settings, .. } => {
                let s = settings.last().copied().unwrap();
                (s.id.to_u16(), s.value)
            }
            _ => unreachable!(),
        };
        assert_eq!(
            pair(a),
            pair(b),
            "same seed must reproduce the same GREASE draw"
        );
        // Two different seeds must (overwhelmingly likely) differ.
        let mut other = H2Profile::chrome_131_windows();
        other.grease_rng_seed = Some(0x0000_0001);
        assert_ne!(
            pair(other.build_settings_frame()),
            pair(seeded().build_settings_frame())
        );
    }

    /// A pinned `unknown_setting_id` still wins over the random draw.
    #[test]
    fn pinned_grease_id_overrides_random_draw() {
        let mut p = H2Profile::chrome_131_windows();
        p.unknown_setting_id = Some(0x6a7a);
        p.grease_rng_seed = Some(7);
        let frame = p.build_settings_frame();
        match frame.payload {
            FramePayload::Settings { settings, .. } => {
                assert_eq!(settings.last().unwrap().id.to_u16(), 0x6a7a);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn settings_unknown_value_is_randomized() {
        // The unknown setting's VALUE differs per connection; only the id is stable.
        let profile = H2Profile::chrome_131_windows();
        let a = profile.build_settings_frame();
        let b = profile.build_settings_frame();
        let val = |f: Frame| match f.payload {
            FramePayload::Settings { settings, .. } => {
                settings
                    .iter()
                    .find(|s| is_grease_0xa0a_family(s.id.to_u16()))
                    .unwrap()
                    .value
            }
            _ => unreachable!(),
        };
        // The value is drawn fresh (extremely likely to differ).
        assert_eq!(val(a.clone()) != val(b), true);
    }

    /// Chrome's SPDY3→HTTP/2 weight mapping, verified against the quiche source
    /// (`weight = floor(255.9/7 * (7 - spdy)) + 1`, wire byte = weight - 1).
    #[test]
    fn chrome_h2_weight_mapping() {
        // HIGHEST drives the navigation stream; MEDIUM the subresource stream.
        assert_eq!(chrome_h2_weight_byte(RequestPriority::Highest), 255);
        assert_eq!(chrome_h2_weight_byte(RequestPriority::Medium), 219);
        // The rest of the ladder, for completeness.
        assert_eq!(chrome_h2_weight_byte(RequestPriority::Low), 182);
        assert_eq!(chrome_h2_weight_byte(RequestPriority::Lowest), 146);
        assert_eq!(chrome_h2_weight_byte(RequestPriority::Idle), 109);
        assert_eq!(chrome_h2_weight_byte(RequestPriority::Throttled), 73);
        // Chrome's DEFAULT_PRIORITY is LOWEST.
        assert_eq!(RequestPriority::default(), RequestPriority::Lowest);
    }

    #[test]
    fn initial_window_update_frame() {
        let profile = H2Profile::chrome_131_windows();
        let frame = profile.build_initial_window_update();
        assert_eq!(frame.header.frame_type, FrameType::WindowUpdate);
        assert_eq!(frame.header.stream_id, 0);
        assert_eq!(frame.header.length, 4);
        if let FramePayload::WindowUpdate {
            window_size_increment,
        } = frame.payload
        {
            assert_eq!(window_size_increment, 15_663_105);
        } else {
            panic!("wrong payload");
        }
    }

    #[test]
    fn client_preface_frames() {
        let profile = H2Profile::chrome_131_windows();
        let frames = build_client_preface(&profile);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].header.frame_type, FrameType::Settings);
        assert_eq!(frames[1].header.frame_type, FrameType::WindowUpdate);
        assert_eq!(frames[1].header.stream_id, 0);
    }

    #[test]
    fn priority_update_frame() {
        let pu = PriorityUpdate {
            prioritized_stream_id: 3,
            urgency: 2,
            incremental: false,
        };
        let frame = pu.to_frame();
        assert_eq!(frame.header.frame_type, FrameType::Priority); // placeholder
        assert_eq!(frame.header.stream_id, 0);
    }

    #[test]
    fn validate_server_settings_ok() {
        let settings = vec![
            Setting {
                id: SettingId::MaxConcurrentStreams,
                value: 100,
            },
            Setting {
                id: SettingId::InitialWindowSize,
                value: 65535,
            },
            Setting {
                id: SettingId::MaxFrameSize,
                value: 16384,
            },
        ];
        assert!(validate_server_settings(&settings).is_ok());
    }

    #[test]
    fn validate_server_settings_bad_max_streams() {
        let settings = vec![Setting {
            id: SettingId::MaxConcurrentStreams,
            value: 0,
        }];
        assert!(validate_server_settings(&settings).is_err());
    }

    #[test]
    fn validate_server_settings_bad_window() {
        let settings = vec![Setting {
            id: SettingId::InitialWindowSize,
            value: 3_000_000_000,
        }];
        assert!(validate_server_settings(&settings).is_err());
    }

    #[test]
    fn apply_profile_to_connection() {
        let profile = H2Profile::chrome_131_windows();
        let mut conn = ConnectionFlowControl::new(65535);
        profile.apply_to_connection(&mut conn);
        assert_eq!(conn.max_frame_size, 16384);
    }

    #[test]
    fn w378a_rfc9218_priority_header_follows_request_priority() {
        assert_eq!(rfc9218_priority_header(RequestPriority::Highest), "u=0, i");
        assert_eq!(rfc9218_priority_header(RequestPriority::Medium), "u=2");
        assert_eq!(rfc9218_priority_header(RequestPriority::Low), "u=3");
        assert_eq!(rfc9218_priority_header(RequestPriority::Lowest), "u=5");
        // The weight byte and the header are derived from the same priority:
        // a HIGHEST navigation sorts before a MEDIUM subresource on both.
        assert!(chrome_h2_weight_byte(RequestPriority::Highest)
            > chrome_h2_weight_byte(RequestPriority::Medium));
    }
}
