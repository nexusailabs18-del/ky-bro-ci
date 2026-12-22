//! PersonaStore: persistence + rotation DSL parser.
//!
//! W144A adds the identity surface the cdp wiring needs to stamp a per-target
//! `TlsConfig::identity` (W139A's persona-partitioned TLS session cache is
//! keyed by `(origin, identity)`): [`PersonaStore::current_identity`],
//! [`PersonaStore::identity_for_target`], and atomic rotation through
//! [`PersonaStore::rotate`].
//!
//! W245A adds the stor-side half of the fp `RotationPolicy` bridge:
//! [`PersonaRotator`] now emits [`RotationEvent`]s at every decision point
//! (drainable via [`PersonaRotator::drain_events`]), [`PersonaStore::next_persona`]
//! combines the rotation decision with the store's round-robin advance, and
//! [`PersonaStore::rotation_policy`] builds a [`StorRotationPolicy`] that the
//! cdp layer can install on `fp::registry::PersonaRegistry::set_rotation_policy`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use kyvelix_fp::persona::Persona;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// Identity normalization for the TLS session-cache key (W139A).
///
/// Re-exported from `net` so the normalization lives in exactly ONE place:
/// `net::tls::session::normalize_identity` is the rule `TlsConfig` and
/// `CacheKey` already apply, and the identity this store hands to the cdp
/// wiring must land in the same partition spelling. Re-exporting (instead of
/// copying the two-line fn) means a future change to the rule — e.g. also
/// lowercasing — cannot drift between the producer (stor) and the consumer
/// (net). `stor` depends on `net` with its default features, and `m4-tls`
/// (which exports this fn) is one of them, so the symbol is always present.
pub use kyvelix_net::normalize_identity;

/// Rotation rule parsed from DSL.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum RotationRule {
    /// Rotate every N requests.
    EveryRequests(u64),
    /// Rotate on ban detection (HTTP 403, 429, etc.).
    OnBan,
    /// Rotate on CAPTCHA challenge.
    OnCaptcha,
    /// Sticky session: keep same persona for session ID.
    StickySession(String),
    /// Rotate after N seconds.
    EverySeconds(u64),
    /// Rotate on custom condition (expression).
    Custom(String),
}

/// Parsed rotation DSL.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RotationConfig {
    pub rules: Vec<RotationRule>,
}

impl RotationConfig {
    /// Parse rotation DSL from string.
    /// Lines like:
    ///   rotate every 100 requests
    ///   rotate on ban
    ///   rotate on captcha
    ///   sticky session <id>
    ///   rotate every 300 seconds
    pub fn parse(dsl: &str) -> Result<Self> {
        let mut rules = Vec::new();
        for line in dsl.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let rule = Self::parse_line(line)?;
            rules.push(rule);
        }
        Ok(Self { rules })
    }

    fn parse_line(line: &str) -> Result<RotationRule> {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            return Err(Error::InvalidInput("Empty rotation rule".into()));
        }

        match parts[0] {
            "rotate" => {
                if parts.len() < 2 {
                    return Err(Error::InvalidInput(format!("Invalid rotate rule: {}", line)));
                }
                match parts[1] {
                    "every" => {
                        if parts.len() < 4 {
                            return Err(Error::InvalidInput(format!("Invalid rotate every rule: {}", line)));
                        }
                        let count: u64 = parts[2].parse()
                            .map_err(|_| Error::InvalidInput(format!("Invalid count: {}", parts[2])))?;
                        match parts[3] {
                            "requests" | "request" => Ok(RotationRule::EveryRequests(count)),
                            "seconds" | "second" => Ok(RotationRule::EverySeconds(count)),
                            _ => Err(Error::InvalidInput(format!("Invalid unit: {}", parts[3]))),
                        }
                    }
                    "on" => {
                        if parts.len() < 3 {
                            return Err(Error::InvalidInput(format!("Invalid rotate on rule: {}", line)));
                        }
                        match parts[2] {
                            "ban" => Ok(RotationRule::OnBan),
                            "captcha" => Ok(RotationRule::OnCaptcha),
                            _ => Err(Error::InvalidInput(format!("Invalid condition: {}", parts[2]))),
                        }
                    }
                    "custom" => {
                        if parts.len() < 3 {
                            return Err(Error::InvalidInput(format!("Invalid rotate custom rule: {}", line)));
                        }
                        // The expression may contain spaces; rejoin the tail
                        // so `rotate custom <expr>` round-trips through
                        // `rule_to_dsl` (PersonaStore reloads .rot files).
                        Ok(RotationRule::Custom(parts[2..].join(" ")))
                    }
                    _ => Err(Error::InvalidInput(format!("Unknown rotate subcommand: {}", parts[1]))),
                }
            }
            "sticky" => {
                if parts.len() < 3 || parts[1] != "session" {
                    return Err(Error::InvalidInput(format!("Invalid sticky rule: {}", line)));
                }
                Ok(RotationRule::StickySession(parts[2].to_string()))
            }
            _ => Err(Error::InvalidInput(format!("Unknown rule: {}", parts[0]))),
        }
    }
}

/// Why a rotation decision fired.
///
/// KYVELIX-W245A: the stor-side counterpart of `fp::registry::RotationReason`.
/// fp's reason describes a change to the registry's active-persona slot; this
/// describes which *rule* drove the rotator's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationTrigger {
    /// `rotate every N requests` fired (carries the configured N).
    EveryRequests(u64),
    /// `rotate every N seconds` fired (carries the configured N).
    EverySeconds(u64),
    /// `rotate on ban` — the caller signalled a ban via [`PersonaRotator::note_ban`].
    OnBan,
    /// `rotate on captcha` — the caller signalled a captcha via [`PersonaRotator::note_captcha`].
    OnCaptcha,
    /// A sticky-session rule matched; the persona is kept.
    StickySession,
}

/// Event emitted by [`PersonaRotator`] at each decision point.
///
/// KYVELIX-W245A. This is the stor-side counterpart of
/// `fp::registry::RotationEvent`: fp's event describes a change to the
/// registry's active-persona slot, whereas this event describes the rotator's
/// *decision* — which rule fired and whether rotation was requested. The cdp
/// layer drains these (or reads them off [`NextPersona::event`]) for
/// observability, and bridges the decision into fp's `RotationPolicy` via
/// [`StorRotationPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationEvent {
    /// Persona id the decision was made for.
    pub persona_id: String,
    /// `true` when the rotator wants the caller to switch personas.
    pub rotate: bool,
    /// Which rule fired; `None` when no rule fired (persona stays).
    pub trigger: Option<RotationTrigger>,
    /// Request counter value at decision time (after increment).
    pub request_count: u64,
    /// Epoch seconds at decision time.
    pub at_epoch: u64,
}

/// Persona rotator applying rotation rules.
#[derive(Debug)]
pub struct PersonaRotator {
    config: RotationConfig,
    request_count: Mutex<u64>,
    _current_persona_id: Mutex<Option<String>>,
    sticky_session: Mutex<Option<String>>,
    /// Epoch seconds of the last time-based rotation (or construction).
    last_rotation: Mutex<u64>,
    /// Decision events, oldest first. Bounded by [`MAX_ROTATION_EVENTS`];
    /// when full, the oldest event is dropped.
    events: Mutex<VecDeque<RotationEvent>>,
    /// A ban/captcha signal awaiting the next decision (set by
    /// [`Self::note_ban`] / [`Self::note_captcha`], consumed by the next
    /// `before_request*` call).
    pending: Mutex<Option<RotationTrigger>>,
}

/// Maximum number of [`RotationEvent`]s buffered per rotator.
///
/// Events are a debugging/observability aid, not a durable log: a caller that
/// never drains must not grow memory without bound. When the buffer is full
/// the oldest event is dropped.
pub const MAX_ROTATION_EVENTS: usize = 256;

impl PersonaRotator {
    pub fn new(config: RotationConfig) -> Self {
        Self::new_at(config, now_epoch())
    }

    /// Construct with an explicit last-rotation watermark (epoch seconds).
    ///
    /// KYVELIX-W171A: `new` stamps the watermark with the wall clock, which
    /// makes every time-based rotation decision a function of "when the test
    /// happened to run". Taking the epoch as a constructor argument (paired
    /// with [`Self::before_request_at]) is what makes the rotation sequence
    /// reproducible: two rotators built at the same fake epoch and driven by
    /// the same request timeline fire at exactly the same requests.
    pub fn new_at(config: RotationConfig, last_rotation_epoch: u64) -> Self {
        Self {
            config,
            request_count: Mutex::new(0),
            _current_persona_id: Mutex::new(None),
            sticky_session: Mutex::new(None),
            last_rotation: Mutex::new(last_rotation_epoch),
            events: Mutex::new(VecDeque::new()),
            pending: Mutex::new(None),
        }
    }

    /// Check if rotation is needed before a request.
    /// Returns the persona ID to use, or None if rotation should happen.
    pub fn before_request(&self, persona_id: &str, session_id: Option<&str>) -> Option<String> {
        let event = self.decide(persona_id, session_id, now_epoch());
        if event.rotate {
            None
        } else {
            Some(persona_id.to_string())
        }
    }

    /// [`Self::before_request`] with an injected epoch-second `now`.
    ///
    /// KYVELIX-W171A: the real-clock entry point reads `now_epoch()`; taking
    /// `now` as a parameter is the seam that makes time-based rotation
    /// testable without sleeping (and lets a caller replay a recorded
    /// request timeline deterministically). Everything else — the request
    /// counter, the sticky session, the rule evaluation — is already a pure
    /// function of the call sequence.
    pub fn before_request_at(
        &self,
        persona_id: &str,
        session_id: Option<&str>,
        now: u64,
    ) -> Option<String> {
        let event = self.decide(persona_id, session_id, now);
        if event.rotate {
            None
        } else {
            Some(persona_id.to_string())
        }
    }

    /// Like [`Self::before_request`] but returns the full [`RotationEvent`]
    /// (which rule fired, the request counter, the timestamp) instead of the
    /// bare keep/rotate decision. The event is also buffered for
    /// [`Self::drain_events`].
    pub fn before_request_event(
        &self,
        persona_id: &str,
        session_id: Option<&str>,
    ) -> RotationEvent {
        self.decide(persona_id, session_id, now_epoch())
    }

    /// [`Self::before_request_event`] with an injected epoch-second `now`.
    pub fn before_request_event_at(
        &self,
        persona_id: &str,
        session_id: Option<&str>,
        now: u64,
    ) -> RotationEvent {
        self.decide(persona_id, session_id, now)
    }

    fn decide(&self, persona_id: &str, session_id: Option<&str>, now: u64) -> RotationEvent {
        let mut count = self.request_count.lock().unwrap();
        *count += 1;
        let request_count = *count;

        // Check sticky session
        if let Some(session_id) = session_id {
            let mut sticky = self.sticky_session.lock().unwrap();
            if sticky.is_none() {
                *sticky = Some(session_id.to_string());
            } else if *sticky != Some(session_id.to_string()) {
                // Session changed, reset sticky
                *sticky = Some(session_id.to_string());
            }
        }

        // A ban/captcha signalled via note_ban/note_captcha wins over every
        // rule (and over sticky sessions): the caller observed an actual
        // block, so the persona must change now.
        if let Some(trigger) = self.pending.lock().unwrap().take() {
            return self.record(RotationEvent {
                persona_id: persona_id.to_string(),
                rotate: true,
                trigger: Some(trigger),
                request_count,
                at_epoch: now,
            });
        }

        // Check rules
        for rule in &self.config.rules {
            match rule {
                RotationRule::EveryRequests(n) => {
                    // KYVELIX-W171A: a zero interval is degenerate — `count % 0`
                    // panics — so it is treated as "never rotate" instead of
                    // taking down the request path. `n >= 1` keeps the exact
                    // fire points (every n-th request) unchanged.
                    if *n > 0 && *count % *n == 0 {
                        return self.record(RotationEvent {
                            persona_id: persona_id.to_string(),
                            rotate: true,
                            trigger: Some(RotationTrigger::EveryRequests(*n)),
                            request_count,
                            at_epoch: now,
                        });
                    }
                }
                RotationRule::EverySeconds(n) => {
                    // Time-based rotation: fire once `n` seconds have
                    // elapsed since the last rotation (or construction).
                    // Previously this arm was empty, so the rule never did
                    // anything despite parsing and persisting fine.
                    //
                    // KYVELIX-W171A: `n == 0` would make the comparison true
                    // on every call (including twice within one tick, since
                    // the watermark is re-stamped each fire) — a zero interval
                    // is therefore also treated as "never rotate". The
                    // watermark only advances on an actual fire, so a clock
                    // that steps backwards (`now < last`) saturates to 0 and
                    // holds instead of firing.
                    let mut last = self.last_rotation.lock().unwrap();
                    if *n > 0 && now.saturating_sub(*last) >= *n {
                        *last = now;
                        return self.record(RotationEvent {
                            persona_id: persona_id.to_string(),
                            rotate: true,
                            trigger: Some(RotationTrigger::EverySeconds(*n)),
                            request_count,
                            at_epoch: now,
                        });
                    }
                }
                RotationRule::StickySession(sid) => {
                    if session_id == Some(sid.as_str()) {
                        // Stay with current persona
                        return self.record(RotationEvent {
                            persona_id: persona_id.to_string(),
                            rotate: false,
                            trigger: Some(RotationTrigger::StickySession),
                            request_count,
                            at_epoch: now,
                        });
                    }
                }
                _ => {}
            }
        }

        self.record(RotationEvent {
            persona_id: persona_id.to_string(),
            rotate: false,
            trigger: None,
            request_count,
            at_epoch: now,
        })
    }

    fn record(&self, event: RotationEvent) -> RotationEvent {
        let mut events = self.events.lock().unwrap();
        if events.len() >= MAX_ROTATION_EVENTS {
            events.pop_front();
        }
        events.push_back(event.clone());
        event
    }

    /// Drain the buffered decision events (oldest first).
    ///
    /// The buffer is bounded by [`MAX_ROTATION_EVENTS`]; events that were
    /// dropped to make room are lost, so drain regularly if you need them all.
    pub fn drain_events(&self) -> Vec<RotationEvent> {
        self.events.lock().unwrap().drain(..).collect()
    }

    /// Number of buffered (not yet drained) decision events.
    pub fn pending_events(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    /// Signal that the caller observed a ban (HTTP 403/429, challenge page, …).
    ///
    /// Returns `true` when the rotation config has an `OnBan` rule and the
    /// signal was recorded; the next `before_request*` call then reports
    /// `rotate: true` with [`RotationTrigger::OnBan`]. Returns `false` (and
    /// records nothing) when the config has no `OnBan` rule. The signal is
    /// consumed by the next decision — one ban, one rotation request.
    pub fn note_ban(&self) -> bool {
        if self.config.rules.iter().any(|r| matches!(r, RotationRule::OnBan)) {
            *self.pending.lock().unwrap() = Some(RotationTrigger::OnBan);
            true
        } else {
            false
        }
    }

    /// Signal that the caller observed a CAPTCHA challenge.
    ///
    /// Same contract as [`Self::note_ban`], for `OnCaptcha` rules.
    pub fn note_captcha(&self) -> bool {
        if self.config.rules.iter().any(|r| matches!(r, RotationRule::OnCaptcha)) {
            *self.pending.lock().unwrap() = Some(RotationTrigger::OnCaptcha);
            true
        } else {
            false
        }
    }

    /// Advisory hook: does the rotation config include an `OnBan` rule?
    ///
    /// KYVELIX-W129A: this is a **query, not an action**. Detecting a ban
    /// requires observing HTTP responses / challenge pages, which happens in
    /// the `net` layer; `stor` deliberately has no `net` dependency (and no
    /// logging crate), so it cannot observe or log the event itself. The
    /// caller (anti-bot / net layer) detects the ban, asks this question, and
    /// if `true` switches persona — a [`PersonaRotator`] signals rotation by
    /// returning `None` from [`PersonaRotator::before_request`]. The return
    /// value is intentionally `bool` rather than `Result<()>` so a store with
    /// no `OnBan` rule is a cheap, infallible no-op.
    pub fn on_ban(&self) -> bool {
        self.config.rules.iter().any(|r| matches!(r, RotationRule::OnBan))
    }

    /// Advisory hook: does the rotation config include an `OnCaptcha` rule?
    ///
    /// KYVELIX-W129A: same contract as [`Self::on_ban`] — a query for the
    /// caller (anti-bot / net layer) that detects the CAPTCHA challenge and
    /// decides whether to rotate. `stor` neither observes nor logs the event.
    pub fn on_captcha(&self) -> bool {
        self.config.rules.iter().any(|r| matches!(r, RotationRule::OnCaptcha))
    }

    pub fn reset_count(&self) {
        *self.request_count.lock().unwrap() = 0;
    }

    pub fn request_count(&self) -> u64 {
        *self.request_count.lock().unwrap()
    }
}

/// Derives the TLS identity for `persona`: its profile name (e.g.
/// `"chrome131-win11"`), normalized by [`normalize_identity`].
///
/// Why the profile name and not `persona.id`: `Persona::from_profile` mints a
/// fresh random id (`persona_<16 hex>`) on every generation, so the id changes
/// on each rotation even when the TLS ClientHello does not. The W139A session
/// cache is keyed by `(origin, identity)`, and two sessions may share a
/// partition only when their ClientHellos are indistinguishable — which is
/// exactly "same profile". Keying by profile name therefore lets every
/// persona of a profile resume that profile's harvested sessions, while a
/// different profile (different ClientHello) can never resume them.
///
/// `fp`'s `Persona` carries no profile field (the generator consumes the
/// `PersonaProfile` and emits only concrete data, and its `user_agent()` /
/// `platform()` accessors are crate-private), so the profile is recovered from
/// the persona's public surface: the UA first, with the WebGL renderer
/// disambiguating headed vs headless Linux (identical UAs — KYVELIX-W80B).
/// An unrecognized persona falls back to its own id: we cannot prove two
/// unknown personas share a ClientHello, so they must not share a partition.
///
/// The names returned by [`profile_name_of`] must stay byte-identical to
/// `fp::persona::PersonaProfile::name()`; `identity_derives_from_profile_name`
/// is the canary test that fails if `fp` grows a profile this matcher misses.
pub fn identity_for_persona(persona: &Persona) -> String {
    let raw = profile_name_of(persona).unwrap_or_else(|| persona.id.as_str());
    normalize_identity(raw)
}

/// The `fp` profile name behind `persona`, or `None` when unrecognized.
///
/// Matches on the public `Persona` fields only. Order matters: the Firefox UA
/// also contains `X11; Linux x86_64`, so the Firefox arm must come first.
fn profile_name_of(persona: &Persona) -> Option<&'static str> {
    let ua = persona.user_agent.as_str();
    if ua.contains("Firefox/") {
        Some("firefox-linux")
    } else if ua.contains("Android") {
        Some("chrome131-android")
    } else if ua.contains("Windows NT") {
        Some("chrome131-win11")
    } else if ua.contains("Macintosh") {
        Some("chrome131-macos")
    } else if ua.contains("X11; Linux x86_64") {
        // Same UA as headed Linux (KYVELIX-W80B); SwiftShader is the tell.
        if persona.webgl.renderer.contains("SwiftShader") {
            Some("chrome131-headless-linux")
        } else {
            Some("chrome131-linux")
        }
    } else {
        None
    }
}

/// The active persona and the identity derived from it.
///
/// The pair is stored TOGETHER under one mutex and only ever written as a
/// unit, so a reader can never observe a persona id from one generation
/// paired with an identity derived from another (a torn read). Rotation
/// swaps the whole pair in a single critical section, which makes a rule
/// change (rotate → new persona) visible to `current_identity()` immediately.
#[derive(Debug, Clone)]
struct ActiveIdentity {
    /// Persona id of the active persona (`None` = none selected yet).
    persona_id: Option<String>,
    /// Identity derived from the active persona, already normalized.
    identity: String,
}

impl Default for ActiveIdentity {
    fn default() -> Self {
        // `normalize_identity("")` IS net's `DEFAULT_IDENTITY` ("default") —
        // deriving it instead of hardcoding keeps one source of truth for the
        // empty-identity partition that `TlsConfig::identity` also defaults to.
        Self { persona_id: None, identity: normalize_identity("") }
    }
}

/// Persona store with persistence and rotation support.
pub struct PersonaStore {
    root_dir: PathBuf,
    personas: Mutex<HashMap<String, Persona>>,
    rotation_configs: Mutex<HashMap<String, RotationConfig>>,
    /// Process-wide active persona + its derived identity (one atomic pair).
    active: Mutex<ActiveIdentity>,
    /// Per-target identity overrides (`target_id` → normalized identity).
    /// A target with no entry falls back to [`PersonaStore::current_identity`]
    /// — the store itself is process-wide, so this map is the per-target seam
    /// the cdp wiring pins `TlsConfig::identity` through.
    target_identities: Mutex<HashMap<String, String>>,
    /// Persistent rotators backing [`Self::next_persona`], keyed by persona id.
    /// A rotator is created lazily from the persona's rotation config on first
    /// use and cached so its request counter survives across calls (and across
    /// round-robin rotations back to the same persona). Entries are dropped
    /// when the persona's rotation config is replaced or the persona is
    /// deleted, so a stale config can never drive a decision.
    rotators: Mutex<HashMap<String, PersonaRotator>>,
}

impl PersonaStore {
    pub fn new(root_dir: impl AsRef<Path>) -> Result<Self> {
        let root_dir = root_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&root_dir)?;

        let mut personas = HashMap::new();
        let mut rotation_configs = HashMap::new();

        // Load existing personas
        for entry in std::fs::read_dir(&root_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Some(persona_id) = path.file_stem().and_then(|s| s.to_str()) {
                    if let Ok(data) = std::fs::read_to_string(&path) {
                        if let Ok(persona) = serde_json::from_str::<Persona>(&data) {
                            personas.insert(persona_id.to_string(), persona);
                        }
                    }
                }
            } else if path.extension().and_then(|s| s.to_str()) == Some("rot") {
                if let Some(persona_id) = path.file_stem().and_then(|s| s.to_str()) {
                    if let Ok(data) = std::fs::read_to_string(&path) {
                        if let Ok(config) = RotationConfig::parse(&data) {
                            rotation_configs.insert(persona_id.to_string(), config);
                        }
                    }
                }
            }
        }

        Ok(Self {
            root_dir,
            personas: Mutex::new(personas),
            rotation_configs: Mutex::new(rotation_configs),
            // The active persona is in-memory state (not persisted): the
            // dispatcher selects it at boot from its `--profile` and calls
            // `set_active_persona`, so a fresh store starts on the default
            // partition until a persona is activated.
            active: Mutex::new(ActiveIdentity::default()),
            target_identities: Mutex::new(HashMap::new()),
            rotators: Mutex::new(HashMap::new()),
        })
    }

    pub fn save(&self, persona: &Persona) -> Result<()> {
        let json = serde_json::to_string_pretty(persona)?;
        let file_path = self.root_dir.join(format!("{}.json", persona.id));
        crate::atomic_write(&file_path, json.as_bytes())?;

        // Lock order is always `personas` → `active` (never the reverse), so
        // the refresh below cannot deadlock against `rotate`/`set_active_persona`.
        let mut personas = self.personas.lock().unwrap();
        personas.insert(persona.id.clone(), persona.clone());
        // Re-saving the ACTIVE persona can change its derived identity (a new
        // UA → a different profile). Refresh the cached pair so readers never
        // observe a stale identity for the active persona.
        let mut active = self.active.lock().unwrap();
        if active.persona_id.as_deref() == Some(persona.id.as_str()) {
            active.identity = identity_for_persona(persona);
        }
        Ok(())
    }

    pub fn save_all(&self) -> Result<PathBuf> {
        let personas = self.personas.lock().unwrap().clone();
        for persona in personas.values() {
            let json = serde_json::to_string_pretty(persona)?;
            let file_path = self.root_dir.join(format!("{}.json", persona.id));
            crate::atomic_write(&file_path, json.as_bytes())?;
        }
        Ok(self.root_dir.clone())
    }

    pub fn load(&self, persona_id: &str) -> Option<Persona> {
        self.personas.lock().unwrap().get(persona_id).cloned()
    }

    pub fn delete(&self, persona_id: &str) -> bool {
        // Same lock order as `save`: `personas` → `active`.
        let mut personas = self.personas.lock().unwrap();
        let removed = personas.remove(persona_id).is_some();
        let file_path = self.root_dir.join(format!("{}.json", persona_id));
        let _ = std::fs::remove_file(file_path);
        if removed {
            // The active persona is gone: its identity partition has no persona
            // behind it anymore, so fall back to the default partition.
            let mut active = self.active.lock().unwrap();
            if active.persona_id.as_deref() == Some(persona_id) {
                *active = ActiveIdentity::default();
            }
            drop(active);
            // Drop the cached rotator too: its config may reference the
            // deleted persona, and a stale counter must not survive a
            // delete/re-add cycle.
            self.rotators.lock().unwrap().remove(persona_id);
        }
        removed
    }

    pub fn list(&self) -> Vec<Persona> {
        self.personas.lock().unwrap().values().cloned().collect()
    }

    pub fn set_rotation_config(&self, persona_id: &str, config: RotationConfig) -> Result<()> {
        let rot_path = self.root_dir.join(format!("{}.rot", persona_id));
        let dsl = config.rules.iter().map(|r| Self::rule_to_dsl(r)).collect::<Vec<_>>().join("\n");
        crate::atomic_write(&rot_path, dsl.as_bytes())?;

        self.rotation_configs.lock().unwrap().insert(persona_id.to_string(), config);
        // Invalidate the cached rotator (if any) so the next `next_persona`
        // decision is driven by the NEW config, not a stale counter/config.
        self.rotators.lock().unwrap().remove(persona_id);
        Ok(())
    }

    pub fn get_rotation_config(&self, persona_id: &str) -> Option<RotationConfig> {
        self.rotation_configs.lock().unwrap().get(persona_id).cloned()
    }

    pub fn create_rotator(&self, persona_id: &str) -> Option<PersonaRotator> {
        self.rotation_configs.lock().unwrap()
            .get(persona_id)
            .cloned()
            .map(PersonaRotator::new)
    }

    // ---- KYVELIX-W144A: identity surface for the cdp TLS wiring ----
    //
    // W139A partitions the process-global TLS session cache by
    // `(origin, identity)`. The identity half is the persona's profile name
    // (see [`identity_for_persona]), and this store is its single source:
    // the cdp wave reads `identity_for_target(target_id)` and stamps it onto
    // the per-target `TlsConfig`, so every connection a target opens resumes
    // only sessions harvested under that target's persona.

    /// Identity of the process-wide ACTIVE persona (normalized).
    ///
    /// `"default"` until a persona is activated — the same partition
    /// `net::tls::TlsConfig::identity` defaults to, so a store that never
    /// selected a persona and a config that never named an identity agree.
    pub fn current_identity(&self) -> String {
        self.active.lock().unwrap().identity.clone()
    }

    /// Snapshot of the active `(persona_id, identity)` pair.
    ///
    /// Both halves are read under ONE lock, so a caller can act on the pair
    /// without racing a concurrent [`Self::rotate`] (reading the two through
    /// the separate accessors could pair an old id with a new identity).
    pub fn active_snapshot(&self) -> (Option<String>, String) {
        let active = self.active.lock().unwrap();
        (active.persona_id.clone(), active.identity.clone())
    }

    /// Persona id of the active persona, if one is selected.
    pub fn active_persona_id(&self) -> Option<String> {
        self.active.lock().unwrap().persona_id.clone()
    }

    /// Clone of the active persona, if one is selected (and still stored).
    pub fn active_persona(&self) -> Option<Persona> {
        let id = self.active_persona_id()?;
        self.load(&id)
    }

    /// Identity for one target: the explicit per-target override if one was
    /// pinned via [`Self::set_identity_for_target`], else the process-wide
    /// [`Self::current_identity`].
    ///
    /// This is the call the cdp wiring makes when building a target's
    /// `TlsConfig`; the override lets a single tab be pinned to a different
    /// partition than the rest of the process (e.g. a logged-in identity).
    pub fn identity_for_target(&self, target_id: &str) -> String {
        // `target_identities` and `active` are independent leaves of the lock
        // graph (nothing ever takes `active` → `target_identities`), and each
        // value is read whole under its own lock, so a rotation landing
        // between the two lookups can only ever return the NEWER identity —
        // never a mix.
        if let Some(identity) = self.target_identities.lock().unwrap().get(target_id) {
            return identity.clone();
        }
        self.current_identity()
    }

    /// Pin `target_id` to `identity` (normalized). Empty/whitespace collapses
    /// to the default partition, exactly like `TlsConfig`'s own default.
    pub fn set_identity_for_target(&self, target_id: &str, identity: &str) {
        self.target_identities.lock().unwrap()
            .insert(target_id.to_string(), normalize_identity(identity));
    }

    /// Drop a target's pinned identity (target closed / override retired).
    /// Returns whether an override was actually removed.
    pub fn clear_identity_for_target(&self, target_id: &str) -> bool {
        self.target_identities.lock().unwrap().remove(target_id).is_some()
    }

    /// Select the active persona. Returns `false` (and changes nothing) when
    /// `persona_id` is not in the store.
    ///
    /// The persona id and its derived identity are written as one pair under
    /// the `active` lock, so `current_identity()` flips to the new value
    /// atomically — a concurrent reader sees either the whole old pair or the
    /// whole new one.
    pub fn set_active_persona(&self, persona_id: &str) -> bool {
        // Both locks, in the same order as `rotate`/`save`/`delete`
        // (`personas` → `active`), so the pair can never name a persona that a
        // concurrent `delete` removed between the lookup and the write.
        let personas = self.personas.lock().unwrap();
        let Some(persona) = personas.get(persona_id) else {
            return false;
        };
        let identity = identity_for_persona(persona);
        let mut active = self.active.lock().unwrap();
        active.persona_id = Some(persona_id.to_string());
        active.identity = identity;
        true
    }

    /// Rotate to the next stored persona and return its new identity.
    ///
    /// Round-robin over the persona ids in sorted order (deterministic, unlike
    /// `HashMap` iteration), wrapping at the end; a store with no personas
    /// returns `None` and leaves the default partition in place. The swap of
    /// the `(persona_id, identity)` pair happens in a single critical section,
    /// so a rotation triggered by a [`PersonaRotator`] rule is visible to
    /// [`Self::current_identity`] immediately — no window where the id and the
    /// identity disagree.
    pub fn rotate(&self) -> Option<String> {
        let personas = self.personas.lock().unwrap();
        if personas.is_empty() {
            return None;
        }
        let mut ids: Vec<String> = personas.keys().cloned().collect();
        ids.sort();
        let mut active = self.active.lock().unwrap();
        let next_idx = match active
            .persona_id
            .as_deref()
            .and_then(|cur| ids.iter().position(|id| id == cur))
        {
            Some(i) => (i + 1) % ids.len(),
            None => 0,
        };
        let next_id = ids[next_idx].clone();
        let identity = identity_for_persona(&personas[&next_id]);
        active.persona_id = Some(next_id);
        active.identity = identity.clone();
        Some(identity)
    }

    // ---- KYVELIX-W245A: stor-side half of the fp RotationPolicy bridge ----
    //
    // fp's `PersonaRegistry` owns the active-persona slot and fires fp's
    // `RotationEvent`s; this store owns the rotation *decision* (request
    // counts, time-based rules, ban/captcha signals). The cdp layer bridges
    // the two either by installing [`StorRotationPolicy`] on the registry, or
    // by driving [`Self::next_persona`] directly and reading the returned
    // [`NextPersona::event`].

    /// Rotator for the ACTIVE persona, built fresh from its rotation config.
    ///
    /// The returned rotator has a zeroed request counter — use it when the
    /// caller wants its own independent counting (e.g. a per-target rotator).
    /// For the store-driven decision path use [`Self::next_persona`], which
    /// keeps a persistent per-persona rotator (the counter survives across
    /// calls). Returns `None` when no persona is active or the active persona
    /// has no rotation config.
    pub fn rotator(&self) -> Option<PersonaRotator> {
        let id = self.active_persona_id()?;
        self.create_rotator(&id)
    }

    /// Decide which persona to use for the next request.
    ///
    /// Consults the rotation config of the ACTIVE persona using a persistent
    /// per-persona rotator cached in the store (the request counter survives
    /// across calls, and across round-robin rotations back to the same
    /// persona). When the rotator signals rotation, the store advances
    /// round-robin ([`Self::rotate`]) and the returned persona is the new
    /// active one.
    ///
    /// Returns `None` when the store holds no personas. When the active
    /// persona has no rotation config the decision is "keep" with a synthetic
    /// `trigger: None` event (`request_count: 0`).
    pub fn next_persona(&self, session_id: Option<&str>) -> Option<NextPersona> {
        let active = self.active_persona()?;
        let id = active.id.clone();

        // Fetch the config first so the cache lock is never nested inside
        // the configs lock.
        let config = self.rotation_configs.lock().unwrap().get(&id).cloned();
        let event = match config {
            Some(cfg) => {
                let mut cache = self.rotators.lock().unwrap();
                cache
                    .entry(id.clone())
                    .or_insert_with(|| PersonaRotator::new(cfg))
                    .before_request_event(&id, session_id)
            }
            None => RotationEvent {
                persona_id: id.clone(),
                rotate: false,
                trigger: None,
                request_count: 0,
                at_epoch: now_epoch(),
            },
        };

        if event.rotate {
            self.rotate();
            let persona = self.active_persona()?;
            Some(NextPersona { persona, event, rotated: true })
        } else {
            Some(NextPersona { persona: active, event, rotated: false })
        }
    }

    /// Drain the decision events buffered by the store's cached rotators.
    ///
    /// Events are grouped by persona (cache iteration order, unspecified),
    /// not globally time-ordered; use [`NextPersona::event`] for the decision
    /// that produced the current persona.
    pub fn drain_rotation_events(&self) -> Vec<RotationEvent> {
        let mut cache = self.rotators.lock().unwrap();
        let mut out = Vec::new();
        for rotator in cache.values_mut() {
            out.extend(rotator.drain_events());
        }
        out
    }

    /// Build a bridge from this store's active-persona rotation config into
    /// fp's `RotationPolicy`, for installation on
    /// `fp::registry::PersonaRegistry::set_rotation_policy`.
    ///
    /// The returned policy owns a fresh rotator (zeroed counter); each
    /// `should_rotate` call counts one request against the active persona's
    /// config. Returns `None` when no persona is active or the active persona
    /// has no rotation config.
    ///
    /// ```ignore
    /// let policy = store.rotation_policy(Some("session-1")).unwrap();
    /// registry.set_rotation_policy(Box::new(policy));
    /// ```
    pub fn rotation_policy(&self, session_id: Option<&str>) -> Option<StorRotationPolicy> {
        let id = self.active_persona_id()?;
        let rotator = self.create_rotator(&id)?;
        Some(StorRotationPolicy {
            rotator,
            session_id: session_id.map(str::to_string),
        })
    }

    fn rule_to_dsl(rule: &RotationRule) -> String {
        match rule {
            RotationRule::EveryRequests(n) => format!("rotate every {} requests", n),
            RotationRule::EverySeconds(n) => format!("rotate every {} seconds", n),
            RotationRule::OnBan => "rotate on ban".to_string(),
            RotationRule::OnCaptcha => "rotate on captcha".to_string(),
            RotationRule::StickySession(id) => format!("sticky session {}", id),
            RotationRule::Custom(expr) => format!("rotate custom {}", expr),
        }
    }
}

/// Outcome of [`PersonaStore::next_persona`].
///
/// KYVELIX-W245A: bundles the persona to use with the decision that produced
/// it, so the cdp layer can log/forward the [`RotationEvent`] without a
/// second lookup.
#[derive(Debug, Clone)]
pub struct NextPersona {
    /// Persona to use for the upcoming request.
    pub persona: Persona,
    /// The rotation decision that led to this persona.
    pub event: RotationEvent,
    /// `true` when the store rotated to a different persona to produce this.
    pub rotated: bool,
}

/// Bridge from stor's rotation decision into fp's `RotationPolicy`.
///
/// KYVELIX-W245A: install on `fp::registry::PersonaRegistry::set_rotation_policy`;
/// the registry then consults this policy in `maybe_rotate()`. Each
/// `should_rotate` call counts one request against the wrapped rotator
/// (against the persona id the registry passes in, falling back to
/// [`None`] → `true` when the registry has no active persona, so the registry
/// selects one). Drain [`Self::drain_events`] to observe the decisions.
///
/// Build one via [`PersonaStore::rotation_policy`], or wrap any rotator with
/// [`StorRotationPolicy::new`].
#[derive(Debug)]
pub struct StorRotationPolicy {
    rotator: PersonaRotator,
    session_id: Option<String>,
}

impl StorRotationPolicy {
    /// Wrap an existing rotator (e.g. from [`PersonaStore::create_rotator`])
    /// with an optional sticky-session id.
    pub fn new(rotator: PersonaRotator, session_id: Option<String>) -> Self {
        Self { rotator, session_id }
    }

    /// Drain the decision events buffered by the wrapped rotator.
    pub fn drain_events(&mut self) -> Vec<RotationEvent> {
        self.rotator.drain_events()
    }

    /// Borrow the wrapped rotator.
    pub fn rotator(&self) -> &PersonaRotator {
        &self.rotator
    }

    /// The sticky-session id this policy was built with, if any.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }
}

impl kyvelix_fp::registry::RotationPolicy for StorRotationPolicy {
    fn should_rotate(&mut self, active_id: Option<&str>) -> bool {
        match active_id {
            // Registry has no active persona: ask it to rotate so it selects one.
            None => true,
            Some(id) => self.rotator.before_request(id, self.session_id.as_deref()).is_none(),
        }
    }
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kyvelix_fp::persona::{Persona, PersonaProfile};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn rotation_dsl_parse() {
        let dsl = r#"
            rotate every 100 requests
            rotate on ban
            rotate on captcha
            sticky session abc123
            rotate every 300 seconds
        "#;
        let config = RotationConfig::parse(dsl).unwrap();
        assert_eq!(config.rules.len(), 5);
        assert!(matches!(config.rules[0], RotationRule::EveryRequests(100)));
        assert!(matches!(config.rules[1], RotationRule::OnBan));
        assert!(matches!(config.rules[2], RotationRule::OnCaptcha));
        assert!(matches!(config.rules[3], RotationRule::StickySession(ref s) if s == "abc123"));
        assert!(matches!(config.rules[4], RotationRule::EverySeconds(300)));
    }

    #[test]
    fn rotation_dsl_invalid() {
        assert!(RotationConfig::parse("rotate every").is_err());
        assert!(RotationConfig::parse("rotate on unknown").is_err());
        assert!(RotationConfig::parse("sticky").is_err());
        assert!(RotationConfig::parse("unknown command").is_err());
    }

    #[test]
    fn persona_rotator_basic() {
        let config = RotationConfig::parse("rotate every 3 requests").unwrap();
        let rotator = PersonaRotator::new(config);

        // First 2 requests - no rotation
        assert_eq!(rotator.before_request("persona1", None), Some("persona1".to_string()));
        assert_eq!(rotator.before_request("persona1", None), Some("persona1".to_string()));
        // 3rd request - rotation
        assert_eq!(rotator.before_request("persona1", None), None);
        // 4th request - no rotation
        assert_eq!(rotator.before_request("persona1", None), Some("persona1".to_string()));
    }

    #[test]
    fn persona_rotator_sticky() {
        let config = RotationConfig::parse("sticky session mysession").unwrap();
        let rotator = PersonaRotator::new(config);

        assert_eq!(rotator.before_request("persona1", Some("mysession")), Some("persona1".to_string()));
        assert_eq!(rotator.before_request("persona1", Some("mysession")), Some("persona1".to_string()));
        // Different session - no sticky
        assert_eq!(rotator.before_request("persona1", Some("other")), Some("persona1".to_string()));
    }

    #[test]
    fn persona_store_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();

        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 42);
        store.save(&persona).unwrap();

        let loaded = store.load(&persona.id).unwrap();
        assert_eq!(loaded.id, persona.id);
        assert_eq!(loaded.seed, persona.seed);
        assert_eq!(loaded.user_agent, persona.user_agent);
    }

    #[test]
    fn persona_store_rotation_config() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();

        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 42);
        store.save(&persona).unwrap();

        let config = RotationConfig::parse("rotate every 50 requests\nrotate on ban").unwrap();
        store.set_rotation_config(&persona.id, config.clone()).unwrap();

        let loaded_config = store.get_rotation_config(&persona.id).unwrap();
        assert_eq!(loaded_config.rules.len(), 2);

        let rotator = store.create_rotator(&persona.id).unwrap();
        assert_eq!(rotator.before_request(&persona.id, None), Some(persona.id.clone()));
    }

    // KYVELIX-W106A: `rule_to_dsl(Custom(expr))` wrote `rotate custom <expr>`
    // which `parse_line` rejected, so any rotation config containing a Custom
    // rule failed to reload from its .rot file.
    #[test]
    fn rotation_dsl_custom_roundtrip() {
        let config = RotationConfig::parse("rotate custom response.status == 429").unwrap();
        assert_eq!(config.rules, vec![RotationRule::Custom("response.status == 429".to_string())]);
        // What `set_rotation_config` writes must re-parse identically.
        let dsl = config.rules.iter().map(|r| PersonaStore::rule_to_dsl(r)).collect::<Vec<_>>().join("\n");
        assert_eq!(RotationConfig::parse(&dsl).unwrap().rules, config.rules);
    }

    #[test]
    fn persona_store_rotation_config_reload() {
        let dir = tempfile::tempdir().unwrap();
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 42);
        let config = RotationConfig::parse(
            "rotate every 50 requests\nrotate custom x > 3\nsticky session s1\nrotate on ban",
        )
        .unwrap();

        {
            let store = PersonaStore::new(dir.path()).unwrap();
            store.save(&persona).unwrap();
            store.set_rotation_config(&persona.id, config.clone()).unwrap();
        }

        // Reload from disk: the .rot file must parse back to the same rules.
        let store2 = PersonaStore::new(dir.path()).unwrap();
        let loaded = store2.get_rotation_config(&persona.id).unwrap();
        assert_eq!(loaded.rules, config.rules);
    }

    // KYVELIX-W106A: the EverySeconds arm was empty ("would need a clock"),
    // so the rule never fired.
    #[test]
    fn persona_rotator_every_seconds_fires_after_interval() {
        let config = RotationConfig::parse("rotate every 1 seconds").unwrap();
        let rotator = PersonaRotator::new(config);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        // Interval elapsed → rotation signalled.
        assert_eq!(rotator.before_request("p1", None), None);
    }

    #[test]
    fn persona_rotator_every_seconds_holds_within_interval() {
        let config = RotationConfig::parse("rotate every 3600 seconds").unwrap();
        let rotator = PersonaRotator::new(config);
        for _ in 0..5 {
            assert_eq!(rotator.before_request("p1", None), Some("p1".to_string()));
        }
    }

    // ---- KYVELIX-W144A: identity surface for the cdp TLS wiring ----

    #[test]
    fn identity_defaults_to_default_partition() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();
        // No persona selected yet → the same partition TlsConfig defaults to.
        assert_eq!(store.current_identity(), "default");
        assert_eq!(store.identity_for_target("target-1"), "default");
        assert!(store.active_persona_id().is_none());
        assert!(store.active_persona().is_none());
        assert_eq!(store.active_snapshot(), (None, "default".to_string()));
    }

    #[test]
    fn identity_derives_from_profile_name() {
        // Canary: every fp profile must map to its own kebab-case name, so a
        // new fp profile cannot silently land in the per-persona fallback.
        for profile in PersonaProfile::all() {
            let persona = Persona::from_profile(*profile, 42);
            assert_eq!(
                identity_for_persona(&persona),
                profile.name(),
                "profile {:?} (ua {:?}) did not map to {}",
                profile,
                persona.user_agent,
                profile.name()
            );
        }
    }

    #[test]
    fn identity_unknown_persona_falls_back_to_persona_id() {
        // An unrecognized surface cannot be proven to share a ClientHello with
        // anything, so it partitions per-persona (its own stable id).
        let mut persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 42);
        persona.user_agent = "Mozilla/5.0 (TotallyUnknownOS) Bot/1.0".to_string();
        assert_eq!(identity_for_persona(&persona), persona.id);
    }

    #[test]
    fn identity_normalizes_blank_and_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();
        store.set_identity_for_target("t-blank", "");
        store.set_identity_for_target("t-space", "   ");
        store.set_identity_for_target("t-pad", "  custom-identity  ");
        assert_eq!(store.identity_for_target("t-blank"), "default");
        assert_eq!(store.identity_for_target("t-space"), "default");
        assert_eq!(store.identity_for_target("t-pad"), "custom-identity");
    }

    #[test]
    fn set_active_persona_switches_identity() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();
        let win = Persona::from_profile(PersonaProfile::Chrome131Win11, 1);
        let mac = Persona::from_profile(PersonaProfile::Chrome131MacOS, 2);
        store.save(&win).unwrap();
        store.save(&mac).unwrap();

        // Unknown id: no-op, identity untouched.
        assert!(!store.set_active_persona("no-such-persona"));
        assert_eq!(store.current_identity(), "default");

        assert!(store.set_active_persona(&win.id));
        assert_eq!(store.current_identity(), "chrome131-win11");
        assert_eq!(store.active_persona_id(), Some(win.id.clone()));
        assert_eq!(store.active_persona().unwrap().id, win.id);
        // A target with no override follows the process-wide active identity.
        assert_eq!(store.identity_for_target("t"), "chrome131-win11");

        assert!(store.set_active_persona(&mac.id));
        assert_eq!(store.current_identity(), "chrome131-macos");
        assert_eq!(store.identity_for_target("t"), "chrome131-macos");
    }

    #[test]
    fn rotate_changes_identity_and_wraps() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();
        let a = Persona::from_profile(PersonaProfile::Chrome131Win11, 1);
        let b = Persona::from_profile(PersonaProfile::FirefoxLinux, 2);
        let c = Persona::from_profile(PersonaProfile::Chrome131Android, 3);
        store.save(&a).unwrap();
        store.save(&b).unwrap();
        store.save(&c).unwrap();

        // First rotation activates the lowest sorted id; the next two visit
        // the remaining personas; the fourth wraps back to the first.
        let first = store.rotate().unwrap();
        let second = store.rotate().unwrap();
        let third = store.rotate().unwrap();
        assert_ne!(first, second);
        assert_ne!(second, third);
        assert_ne!(first, third);
        assert_eq!(store.rotate().unwrap(), first);
        // The rotated-to persona is the active one, and the pair agrees.
        let (pid, identity) = store.active_snapshot();
        assert_eq!(identity, first);
        assert_eq!(identity_for_persona(&store.load(&pid.unwrap()).unwrap()), first);
    }

    #[test]
    fn rotate_on_empty_store_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();
        assert!(store.rotate().is_none());
        assert_eq!(store.current_identity(), "default");
    }

    #[test]
    fn deleting_active_persona_resets_identity() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();
        let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 7);
        store.save(&persona).unwrap();
        assert!(store.set_active_persona(&persona.id));
        assert_eq!(store.current_identity(), "chrome131-win11");

        assert!(store.delete(&persona.id));
        assert_eq!(store.current_identity(), "default");
        assert!(store.active_persona_id().is_none());
        // Deleting a non-active persona leaves the identity alone.
        let other = Persona::from_profile(PersonaProfile::FirefoxLinux, 8);
        store.save(&other).unwrap();
        assert!(store.set_active_persona(&other.id));
        assert_eq!(store.current_identity(), "firefox-linux");
    }

    #[test]
    fn resaving_active_persona_refreshes_identity() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();
        let mut persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 7);
        store.save(&persona).unwrap();
        store.set_active_persona(&persona.id);
        assert_eq!(store.current_identity(), "chrome131-win11");

        // Same id, different surface (now a Firefox persona): the derived
        // identity must follow the re-save, not stay cached.
        persona.user_agent =
            "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0".to_string();
        store.save(&persona).unwrap();
        assert_eq!(store.current_identity(), "firefox-linux");
    }

    #[test]
    fn target_override_is_stable_across_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();
        let win = Persona::from_profile(PersonaProfile::Chrome131Win11, 1);
        let mac = Persona::from_profile(PersonaProfile::Chrome131MacOS, 2);
        store.save(&win).unwrap();
        store.save(&mac).unwrap();

        store.set_identity_for_target("pinned", "pinned-identity");
        store.set_active_persona(&win.id);
        assert_eq!(store.identity_for_target("pinned"), "pinned-identity");

        // Rotation moves the process-wide identity; the pin does not follow.
        store.rotate();
        assert_eq!(store.identity_for_target("pinned"), "pinned-identity");
        assert_eq!(store.identity_for_target("unpinned"), store.current_identity());

        // Clearing the pin restores the fallback.
        assert!(store.clear_identity_for_target("pinned"));
        assert!(!store.clear_identity_for_target("pinned"));
        assert_eq!(store.identity_for_target("pinned"), store.current_identity());
    }

    #[test]
    fn rotation_visible_immediately_no_torn_reads() {
        // Concurrent readers must never observe a persona id from one
        // generation paired with an identity derived from another: the pair
        // is written under one lock, so every snapshot is self-consistent.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(PersonaStore::new(dir.path()).unwrap());
        let profiles = [
            PersonaProfile::Chrome131Win11,
            PersonaProfile::Chrome131MacOS,
            PersonaProfile::Chrome131Linux,
            PersonaProfile::Chrome131HeadlessLinux,
            PersonaProfile::FirefoxLinux,
            PersonaProfile::Chrome131Android,
        ];
        for (i, profile) in profiles.iter().enumerate() {
            let persona = Persona::from_profile(*profile, 100 + i as u64);
            store.save(&persona).unwrap();
        }
        let mut valid: BTreeSet<String> =
            profiles.iter().map(|p| normalize_identity(p.name())).collect();
        assert_eq!(valid.len(), profiles.len());
        // `default` is also a legal whole value: a reader that starts before
        // the writer's first rotation legitimately observes the pre-activation
        // partition. What must NEVER appear is a mix (old id + new identity).
        valid.insert(normalize_identity(""));
        // Activate one persona up front so the readers exercise rotation from
        // their very first iteration.
        assert!(store.set_active_persona(&store.list()[0].id));

        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let store = Arc::clone(&store);
            let stop = Arc::clone(&stop);
            let valid = valid.clone();
            readers.push(std::thread::spawn(move || {
                let mut observed = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    // Whole-pair read: id and identity can never disagree.
                    let (pid, identity) = store.active_snapshot();
                    assert!(valid.contains(&identity), "torn identity: {}", identity);
                    if let Some(pid) = pid {
                        let persona = store.load(&pid).expect("active persona must be stored");
                        assert_eq!(
                            identity_for_persona(&persona),
                            identity,
                            "pair torn: id {} vs identity {}",
                            pid,
                            identity
                        );
                    }
                    // The per-target view (no override pinned) always returns
                    // a valid identity — it falls back to the active one,
                    // possibly a newer one if a rotation lands mid-call.
                    assert!(valid.contains(&store.identity_for_target("t")));
                    observed += 1;
                }
                observed
            }));
        }
        let writer = {
            let store = Arc::clone(&store);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut rotations = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    if store.rotate().is_some() {
                        rotations += 1;
                    }
                }
                rotations
            })
        };

        std::thread::sleep(Duration::from_millis(250));
        stop.store(true, Ordering::Relaxed);
        let total: usize = readers.into_iter().map(|h| h.join().unwrap()).sum();
        let rotations = writer.join().unwrap();
        assert!(rotations > 0, "writer never rotated");
        assert!(total > 0, "readers never observed a value");
    }

    // ---- KYVELIX-W171A: rotation determinism ----

    /// Drive `rotator` over a request timeline with an injected clock; one
    /// bool per request (`true` = rotation signalled).
    fn drive_rotator(rotator: &PersonaRotator, timeline: &[u64]) -> Vec<bool> {
        timeline
            .iter()
            .map(|now| rotator.before_request_at("p1", None, *now).is_none())
            .collect()
    }

    #[test]
    fn persona_rotator_every_seconds_fake_clock_deterministic() {
        let config = RotationConfig::parse("rotate every 300 seconds").unwrap();
        // Two independent rotators started at the SAME fake epoch.
        let a = PersonaRotator::new_at(config.clone(), 1_000);
        let b = PersonaRotator::new_at(config, 1_000);

        // Request timeline (epoch seconds); the interval boundary is 1300.
        let timeline =
            [1_000u64, 1_000, 1_100, 1_299, 1_300, 1_300, 1_400, 1_599, 1_600, 1_601, 5_000];
        let seq_a = drive_rotator(&a, &timeline);
        let seq_b = drive_rotator(&b, &timeline);
        assert_eq!(seq_a, seq_b, "same fake clock must reproduce the same sequence");

        // Fires exactly at 1300 and 1600 (one per interval) and again at 5000:
        // never before the boundary, never twice inside one interval.
        assert_eq!(
            seq_a,
            vec![false, false, false, false, true, false, false, false, true, false, true]
        );
    }

    #[test]
    fn persona_rotator_every_seconds_no_double_fire_per_tick() {
        let config = RotationConfig::parse("rotate every 60 seconds").unwrap();
        let rotator = PersonaRotator::new_at(config, 1_000);

        // Dense timeline across three intervals: exactly one fire per
        // 60-second window, at its first request.
        let mut fires = Vec::new();
        for now in 1_000..=1_181 {
            if rotator.before_request_at("p1", None, now).is_none() {
                fires.push(now);
            }
        }
        assert_eq!(fires, vec![1_060, 1_120, 1_180]);

        // Many requests inside ONE tick still fire at most once: the
        // watermark is re-stamped by the fire itself.
        let rotator = PersonaRotator::new_at(
            RotationConfig::parse("rotate every 60 seconds").unwrap(),
            1_000,
        );
        let mut same_tick_fires = 0;
        for _ in 0..10 {
            if rotator.before_request_at("p1", None, 1_060).is_none() {
                same_tick_fires += 1;
            }
        }
        assert_eq!(same_tick_fires, 1, "one tick must fire at most once");
    }

    #[test]
    fn persona_rotator_every_seconds_clock_skew_backwards_holds() {
        let config = RotationConfig::parse("rotate every 300 seconds").unwrap();
        let rotator = PersonaRotator::new_at(config, 1_000);

        // Clock steps 500s backwards: saturating_sub → 0, no fire, no panic,
        // and the skewed reading does NOT re-stamp the watermark.
        assert_eq!(rotator.before_request_at("p1", None, 500), Some("p1".to_string()));
        // The original interval still fires on schedule.
        assert_eq!(rotator.before_request_at("p1", None, 1_300), None);
        // The watermark advanced to the fire (1300), not to the skew.
        assert_eq!(rotator.before_request_at("p1", None, 1_599), Some("p1".to_string()));
        assert_eq!(rotator.before_request_at("p1", None, 1_600), None);
    }

    #[test]
    fn persona_rotator_zero_interval_never_fires() {
        // `rotate every 0 requests` used to panic (`count % 0`) and
        // `rotate every 0 seconds` used to fire on every call; both are
        // degenerate intervals and now hold for the whole timeline.
        let config =
            RotationConfig::parse("rotate every 0 requests\nrotate every 0 seconds").unwrap();
        let rotator = PersonaRotator::new_at(config, 1_000);
        for now in 1_000..1_020 {
            assert_eq!(rotator.before_request_at("p1", None, now), Some("p1".to_string()));
        }
        assert_eq!(rotator.request_count(), 20);
    }

    #[test]
    fn persona_rotator_every_requests_fire_points_deterministic() {
        let config = RotationConfig::parse("rotate every 3 requests").unwrap();
        let a = PersonaRotator::new(config.clone());
        let b = PersonaRotator::new(config);

        let seq_a: Vec<bool> =
            (0..9).map(|_| a.before_request("p1", None).is_none()).collect();
        let seq_b: Vec<bool> =
            (0..9).map(|_| b.before_request("p1", None).is_none()).collect();
        assert_eq!(seq_a, seq_b, "count-based rotation has no clock to race");
        // Fire exactly on requests 3, 6 and 9 — never on 1, 2 or twice in a row.
        assert_eq!(seq_a, vec![false, false, true, false, false, true, false, false, true]);
        assert_eq!(a.request_count(), 9);
    }

    #[test]
    fn persona_rotation_round_robin_order_stable() {
        // Fixed ids so the sorted round-robin order is knowable; the two
        // stores insert the SAME personas in DIFFERENT orders.
        let mk = |id: &str, profile: PersonaProfile| {
            let mut persona = Persona::from_profile(profile, 42);
            persona.id = id.to_string();
            persona
        };
        let dir_a = tempfile::tempdir().unwrap();
        let store_a = PersonaStore::new(dir_a.path()).unwrap();
        store_a.save(&mk("p-c", PersonaProfile::FirefoxLinux)).unwrap();
        store_a.save(&mk("p-a", PersonaProfile::Chrome131Win11)).unwrap();
        store_a.save(&mk("p-b", PersonaProfile::Chrome131MacOS)).unwrap();

        let dir_b = tempfile::tempdir().unwrap();
        let store_b = PersonaStore::new(dir_b.path()).unwrap();
        store_b.save(&mk("p-b", PersonaProfile::Chrome131MacOS)).unwrap();
        store_b.save(&mk("p-c", PersonaProfile::FirefoxLinux)).unwrap();
        store_b.save(&mk("p-a", PersonaProfile::Chrome131Win11)).unwrap();

        let expected_ids = ["p-a", "p-b", "p-c"];
        let expected_identities =
            ["chrome131-win11", "chrome131-macos", "firefox-linux"];
        let expected: Vec<(String, String)> = (0..6)
            .map(|i| {
                (expected_ids[i % 3].to_string(), expected_identities[i % 3].to_string())
            })
            .collect();

        let run = |store: &PersonaStore| -> Vec<(String, String)> {
            (0..6)
                .map(|_| {
                    let identity = store.rotate().unwrap();
                    (store.active_persona_id().unwrap(), identity)
                })
                .collect()
        };
        // Two full cycles: every persona exactly once per cycle, in sorted
        // id order, wrapping at the end — independent of insertion order.
        assert_eq!(run(&store_a), expected);
        assert_eq!(run(&store_b), expected, "insertion order must not change the sequence");

        // Deleting the ACTIVE persona mid-cycle resets the selection to the
        // default partition (see `delete`), so the next rotation restarts
        // from the lowest sorted id — still deterministic.
        assert_eq!(store_a.active_persona_id().as_deref(), Some("p-c"));
        assert!(store_a.delete("p-c"));
        assert_eq!(store_a.current_identity(), "default");
        assert_eq!(store_a.rotate().as_deref(), Some("chrome131-win11"));
        assert_eq!(store_a.active_persona_id().as_deref(), Some("p-a"));
    }

    #[test]
    fn persona_rotation_rules_survive_restart_deterministic() {
        let dir = tempfile::tempdir().unwrap();
        let mut persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 42);
        persona.id = "p-restart".to_string();
        let config = RotationConfig::parse("rotate every 300 seconds").unwrap();
        let timeline = [1_000u64, 1_299, 1_300, 1_300, 1_600, 1_601];
        let expected = vec![false, false, true, false, true, false];

        let pre_restart = {
            let store = PersonaStore::new(dir.path()).unwrap();
            store.save(&persona).unwrap();
            store.set_rotation_config(&persona.id, config.clone()).unwrap();
            // The rotator the store hands out carries the stored rules.
            assert!(store.create_rotator(&persona.id).is_some());
            drive_rotator(&PersonaRotator::new_at(config.clone(), 1_000), &timeline)
        };
        assert_eq!(pre_restart, expected);

        // "Process restart": a brand-new store over the same root directory.
        let post_restart = {
            let store = PersonaStore::new(dir.path()).unwrap();
            let reloaded = store.get_rotation_config(&persona.id).unwrap();
            assert_eq!(reloaded.rules, config.rules, ".rot rules must survive the restart");
            assert!(store.create_rotator(&persona.id).is_some());
            drive_rotator(&PersonaRotator::new_at(reloaded, 1_000), &timeline)
        };
        assert_eq!(post_restart, expected, "rotation sequence must be reproducible after restart");

        // What is deliberately NOT persisted: the active selection and the
        // rotator's runtime counters. The dispatcher re-selects the boot
        // persona at startup, so a fresh store starts on the default
        // partition — and the persona itself IS persisted, so that boot
        // selection still succeeds.
        let store = PersonaStore::new(dir.path()).unwrap();
        assert!(store.active_persona_id().is_none());
        assert_eq!(store.current_identity(), "default");
        assert!(store.set_active_persona(&persona.id));
        assert_eq!(store.current_identity(), "chrome131-win11");
    }
    // ---- KYVELIX-W245A: RotationEvent / next_persona / fp bridge ----

    fn store_with_two_personas(dir: &std::path::Path) -> (PersonaStore, String, String) {
        let store = PersonaStore::new(dir).unwrap();
        let mut a = Persona::from_profile(PersonaProfile::Chrome131Win11, 101);
        a.id = "p-a".to_string();
        let mut b = Persona::from_profile(PersonaProfile::FirefoxLinux, 102);
        b.id = "p-b".to_string();
        store.save(&a).unwrap();
        store.save(&b).unwrap();
        (store, "p-a".to_string(), "p-b".to_string())
    }

    #[test]
    fn rotator_events_record_decision_details() {
        let config = RotationConfig::parse("rotate every 2 requests").unwrap();
        let rotator = PersonaRotator::new_at(config, 1_000);

        let e1 = rotator.before_request_event_at("p-a", None, 1_000);
        assert_eq!(e1.persona_id, "p-a");
        assert!(!e1.rotate);
        assert_eq!(e1.trigger, None);
        assert_eq!(e1.request_count, 1);
        assert_eq!(e1.at_epoch, 1_000);

        let e2 = rotator.before_request_event_at("p-a", None, 1_001);
        assert!(e2.rotate);
        assert_eq!(e2.trigger, Some(RotationTrigger::EveryRequests(2)));
        assert_eq!(e2.request_count, 2);

        // Both events are buffered and drain in order.
        let drained = rotator.drain_events();
        assert_eq!(drained, vec![e1, e2]);
        assert_eq!(rotator.pending_events(), 0);
        assert!(rotator.drain_events().is_empty());
    }

    #[test]
    fn rotator_event_buffer_is_bounded() {
        let config = RotationConfig::parse("rotate every 1000000 requests").unwrap();
        let rotator = PersonaRotator::new(config);
        for _ in 0..(MAX_ROTATION_EVENTS + 10) {
            rotator.before_request("p-a", None);
        }
        assert_eq!(rotator.pending_events(), MAX_ROTATION_EVENTS);
        let drained = rotator.drain_events();
        assert_eq!(drained.len(), MAX_ROTATION_EVENTS);
        // Oldest events were dropped: first buffered event is #11.
        assert_eq!(drained[0].request_count, 11);
    }

    #[test]
    fn note_ban_forces_one_rotation_then_clears() {
        let config = RotationConfig::parse("rotate on ban\nrotate every 100 requests").unwrap();
        let rotator = PersonaRotator::new(config);

        assert!(rotator.note_ban());
        let e = rotator.before_request_event("p-a", None);
        assert!(e.rotate);
        assert_eq!(e.trigger, Some(RotationTrigger::OnBan));
        // Signal consumed: next decision is governed by the rules again.
        let e2 = rotator.before_request_event("p-a", None);
        assert!(!e2.rotate);
        assert_eq!(e2.trigger, None);
    }

    #[test]
    fn note_captcha_requires_rule_and_fires_once() {
        // No OnCaptcha rule -> signal refused, nothing recorded.
        let rotator = PersonaRotator::new(RotationConfig::parse("rotate every 100 requests").unwrap());
        assert!(!rotator.note_captcha());
        assert!(!rotator.before_request_event("p-a", None).rotate);

        let rotator = PersonaRotator::new(RotationConfig::parse("rotate on captcha").unwrap());
        assert!(rotator.note_captcha());
        let e = rotator.before_request_event("p-a", None);
        assert!(e.rotate);
        assert_eq!(e.trigger, Some(RotationTrigger::OnCaptcha));
        assert!(!rotator.before_request_event("p-a", None).rotate);
    }

    #[test]
    fn note_ban_without_rule_is_noop() {
        let rotator = PersonaRotator::new(RotationConfig::parse("rotate every 100 requests").unwrap());
        assert!(!rotator.note_ban());
        assert!(!rotator.before_request_event("p-a", None).rotate);
    }

    #[test]
    fn sticky_session_event_marks_trigger() {
        let config = RotationConfig::parse("sticky session s1").unwrap();
        let rotator = PersonaRotator::new(config);
        let e = rotator.before_request_event("p-a", Some("s1"));
        assert!(!e.rotate);
        assert_eq!(e.trigger, Some(RotationTrigger::StickySession));
    }

    #[test]
    fn next_persona_without_config_keeps_active() {
        let dir = tempfile::tempdir().unwrap();
        let (store, a, _b) = store_with_two_personas(dir.path());
        assert!(store.set_active_persona(&a));
        let next = store.next_persona(None).unwrap();
        assert_eq!(next.persona.id, a);
        assert!(!next.rotated);
        assert_eq!(next.event.trigger, None);
        assert_eq!(next.event.request_count, 0);
    }

    #[test]
    fn next_persona_rotates_when_rule_fires() {
        let dir = tempfile::tempdir().unwrap();
        let (store, a, b) = store_with_two_personas(dir.path());
        store.set_rotation_config(&a, RotationConfig::parse("rotate every 2 requests").unwrap()).unwrap();
        assert!(store.set_active_persona(&a));

        let first = store.next_persona(None).unwrap();
        assert_eq!(first.persona.id, a);
        assert!(!first.rotated);
        assert_eq!(first.event.request_count, 1);

        let second = store.next_persona(None).unwrap();
        assert!(second.rotated);
        assert_eq!(second.persona.id, b);
        assert_eq!(second.event.trigger, Some(RotationTrigger::EveryRequests(2)));
        // The store's active persona actually changed.
        assert_eq!(store.active_persona_id().as_deref(), Some(b.as_str()));
    }

    #[test]
    fn next_persona_empty_store_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = PersonaStore::new(dir.path()).unwrap();
        assert!(store.next_persona(None).is_none());
    }

    #[test]
    fn next_persona_counter_survives_round_robin() {
        let dir = tempfile::tempdir().unwrap();
        let (store, a, b) = store_with_two_personas(dir.path());
        // Both personas rotate every request.
        store.set_rotation_config(&a, RotationConfig::parse("rotate every 1 requests").unwrap()).unwrap();
        store.set_rotation_config(&b, RotationConfig::parse("rotate every 1 requests").unwrap()).unwrap();
        assert!(store.set_active_persona(&a));

        let n1 = store.next_persona(None).unwrap(); // a fires -> rotate to b
        assert_eq!(n1.persona.id, b);
        let n2 = store.next_persona(None).unwrap(); // b fires -> rotate to a
        assert_eq!(n2.persona.id, a);
        let n3 = store.next_persona(None).unwrap(); // a fires again (counter persisted) -> b
        assert_eq!(n3.persona.id, b);
        assert_eq!(n3.event.request_count, 2);
    }

    #[test]
    fn set_rotation_config_invalidates_cached_rotator() {
        let dir = tempfile::tempdir().unwrap();
        let (store, a, _b) = store_with_two_personas(dir.path());
        store.set_rotation_config(&a, RotationConfig::parse("rotate every 100 requests").unwrap()).unwrap();
        assert!(store.set_active_persona(&a));
        assert!(!store.next_persona(None).unwrap().rotated);

        // Tighten the rule; the cached rotator must be rebuilt.
        store.set_rotation_config(&a, RotationConfig::parse("rotate every 1 requests").unwrap()).unwrap();
        let next = store.next_persona(None).unwrap();
        assert!(next.rotated);
    }

    #[test]
    fn drain_rotation_events_collects_cached_rotators() {
        let dir = tempfile::tempdir().unwrap();
        let (store, a, _b) = store_with_two_personas(dir.path());
        store.set_rotation_config(&a, RotationConfig::parse("rotate every 100 requests").unwrap()).unwrap();
        assert!(store.set_active_persona(&a));
        let _ = store.next_persona(None);
        let _ = store.next_persona(None);
        let events = store.drain_rotation_events();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e.persona_id == a));
        assert!(store.drain_rotation_events().is_empty());
    }

    #[test]
    fn rotation_policy_bridges_into_fp_registry() {
        use kyvelix_fp::registry::{PersonaRegistry, RotationPolicy, RotationReason};

        let dir = tempfile::tempdir().unwrap();
        let (store, a, _b) = store_with_two_personas(dir.path());
        store.set_rotation_config(&a, RotationConfig::parse("rotate every 2 requests").unwrap()).unwrap();
        assert!(store.set_active_persona(&a));

        let mut policy = store.rotation_policy(Some("sess-1")).expect("policy");
        // First request: no rotation.
        assert!(!policy.should_rotate(Some(&a)));
        // Second request: rotate.
        assert!(policy.should_rotate(Some(&a)));
        // No active persona in the registry -> ask it to rotate (no event:
        // there is no persona to attribute a decision to).
        assert!(policy.should_rotate(None));

        let events = policy.drain_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].trigger, None);
        assert_eq!(events[1].trigger, Some(RotationTrigger::EveryRequests(2)));

        // And it installs into fp's registry as a boxed policy.
        let mut registry = PersonaRegistry::new();
        let p = store.load(&a).unwrap();
        registry.register(p);
        assert!(registry.set_active(&a));
        registry.set_rotation_policy(Box::new(store.rotation_policy(None).unwrap()));
        assert!(registry.maybe_rotate().is_none()); // 1st request: no
        let ev = registry.maybe_rotate(); // 2nd request: rotate
        assert!(ev.is_some());
        assert_eq!(ev.unwrap().reason, RotationReason::Policy);
    }

    #[test]
    fn rotation_policy_none_without_config_or_active() {
        let dir = tempfile::tempdir().unwrap();
        let (store, a, _b) = store_with_two_personas(dir.path());
        // No active persona yet.
        assert!(store.rotation_policy(None).is_none());
        assert!(store.set_active_persona(&a));
        // Active but no rotation config.
        assert!(store.rotation_policy(None).is_none());
        assert!(store.rotator().is_none());
    }

    #[test]
    fn rotator_for_active_persona_is_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let (store, a, _b) = store_with_two_personas(dir.path());
        store.set_rotation_config(&a, RotationConfig::parse("rotate every 100 requests").unwrap()).unwrap();
        assert!(store.set_active_persona(&a));
        let rotator = store.rotator().expect("rotator");
        assert_eq!(rotator.request_count(), 0);
    }
}
