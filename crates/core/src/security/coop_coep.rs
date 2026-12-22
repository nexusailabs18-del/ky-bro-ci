use bitflags::bitflags;

bitflags! {
    pub struct CoopValue: u8 {
        const NONE = 0;
        const SAME_ORIGIN = 1 << 0;
        const SAME_ORIGIN_ALLOW_POPUPS = 1 << 1;
        const UNSAFE_NONE = 1 << 2;
    }
}

bitflags! {
    pub struct CoepValue: u8 {
        const NONE = 0;
        const REQUIRE_CORP = 1 << 0;
        const CREDENTIALESS = 1 << 1;
    }
}

#[derive(Debug, Clone)]
pub struct CoopCoep {
    pub coop: CoopValue,
    pub coep: CoepValue,
}

impl CoopCoep {
    pub fn new() -> Self {
        Self {
            coop: CoopValue::NONE,
            coep: CoepValue::NONE,
        }
    }

    pub fn parse_coop(header: &str) -> CoopValue {
        let mut value = CoopValue::NONE;
        for token in header.split(',') {
            let token = token.trim().to_lowercase();
            match token.as_str() {
                "same-origin" => value |= CoopValue::SAME_ORIGIN,
                "same-origin-allow-popups" => value |= CoopValue::SAME_ORIGIN_ALLOW_POPUPS,
                "unsafe-none" => value |= CoopValue::UNSAFE_NONE,
                _ => {}
            }
        }
        value
    }

    pub fn parse_coep(header: &str) -> CoepValue {
        let mut value = CoepValue::NONE;
        for token in header.split(',') {
            let token = token.trim().to_lowercase();
            match token.as_str() {
                "require-corp" => value |= CoepValue::REQUIRE_CORP,
                "credentialless" => value |= CoepValue::CREDENTIALESS,
                _ => {}
            }
        }
        value
    }

    pub fn is_cross_origin_isolated(&self) -> bool {
        self.coop.contains(CoopValue::SAME_ORIGIN) || self.coop.contains(CoopValue::SAME_ORIGIN_ALLOW_POPUPS)
            && self.coep.contains(CoepValue::REQUIRE_CORP)
    }

    pub fn check_coop(&self, opener_coop: CoopValue) -> bool {
        if self.coop.contains(CoopValue::SAME_ORIGIN) {
            return opener_coop.contains(CoopValue::SAME_ORIGIN);
        }
        if self.coop.contains(CoopValue::SAME_ORIGIN_ALLOW_POPUPS) {
            return opener_coop.contains(CoopValue::SAME_ORIGIN) || opener_coop.contains(CoopValue::SAME_ORIGIN_ALLOW_POPUPS);
        }
        true
    }

    pub fn check_coep(&self, resource_coep: CoepValue) -> bool {
        if self.coep.contains(CoepValue::REQUIRE_CORP) {
            return resource_coep.contains(CoepValue::REQUIRE_CORP);
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossOriginIsolation {
    None,
    CoopOnly,
    CoepOnly,
    Full,
}

impl Default for CoopCoep {
    fn default() -> Self {
        Self::new()
    }
}