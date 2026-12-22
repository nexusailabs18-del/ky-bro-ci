use std::collections::HashMap;
use bitflags::bitflags;

bitflags! {
    pub struct PermissionFlags: u32 {
        const NONE = 0;
        const GEOLOCATION = 1 << 0;
        const NOTIFICATIONS = 1 << 1;
        const CAMERA = 1 << 2;
        const MICROPHONE = 1 << 3;
        const MIDI = 1 << 4;
        const MIDI_SYSEX = 1 << 5;
        const PUSH = 1 << 6;
        const VIBRATE = 1 << 7;
        const PAYMENT = 1 << 8;
        const USB = 1 << 9;
        const BLUETOOTH = 1 << 10;
        const SERIAL = 1 << 11;
        const NFC = 1 << 12;
        const SCREEN_WAKE_LOCK = 1 << 13;
        const CLIPBOARD_READ = 1 << 14;
        const CLIPBOARD_WRITE = 1 << 15;
        const IDLE_DETECTION = 1 << 16;
        const WINDOW_MANAGEMENT = 1 << 17;
        const LOCAL_FONTS = 1 << 18;
        const DISPLAY_CAPTURE = 1 << 19;
        const FILE_SYSTEM = 1 << 20;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PermissionState {
    Granted,
    Denied,
    Prompt,
}

#[derive(Debug, Clone)]
pub struct PermissionsPolicy {
    directives: HashMap<String, PermissionFlags>,
    default_allowlist: PermissionFlags,
}

impl PermissionsPolicy {
    pub fn new() -> Self {
        Self {
            directives: HashMap::new(),
            default_allowlist: PermissionFlags::NONE,
        }
    }

    pub fn parse(header: &str) -> Self {
        let mut policy = Self::new();
        for directive in header.split(',') {
            let directive = directive.trim();
            if directive.is_empty() {
                continue;
            }
            let parts: Vec<&str> = directive.splitn(2, '=').collect();
            let feature = parts[0].trim().to_lowercase();
            let allowlist = parts.get(1).map(|s| s.trim()).unwrap_or("*");

            let mut flags = PermissionFlags::NONE;
            for token in allowlist.split(' ') {
                let token = token.trim();
                match token {
                    "*" => flags = PermissionFlags::all(),
                    "self" => flags |= PermissionFlags::GEOLOCATION | PermissionFlags::NOTIFICATIONS,
                    "none" => flags = PermissionFlags::NONE,
                    _ => {}
                }
            }
            policy.directives.insert(feature, flags);
        }
        policy
    }

    pub fn is_allowed(&self, feature: &str, _origin: &crate::security::origin::Origin) -> PermissionState {
        if let Some(flags) = self.directives.get(feature) {
            if flags.contains(PermissionFlags::all()) {
                return PermissionState::Granted;
            }
            if flags.is_empty() {
                return PermissionState::Denied;
            }
        }
        PermissionState::Prompt
    }

    pub fn set_default_allowlist(&mut self, flags: PermissionFlags) {
        self.default_allowlist = flags;
    }
}

impl Default for PermissionsPolicy {
    fn default() -> Self {
        Self::new()
    }
}