use bitflags::bitflags;

bitflags! {
    #[derive(serde::Serialize, serde::Deserialize)]
    pub struct SandboxFlags: u32 {
        const NONE = 0;
        const ALLOW_FORMS = 1 << 0;
        const ALLOW_MODALS = 1 << 1;
        const ALLOW_ORIGIN = 1 << 2;
        const ALLOW_POINTER_LOCK = 1 << 3;
        const ALLOW_POPUPS = 1 << 4;
        const ALLOW_POPUPS_TO_ESCAPE_SANDBOX = 1 << 5;
        const ALLOW_PRESENTATION = 1 << 6;
        const ALLOW_SCRIPTS = 1 << 7;
        const ALLOW_TOP_NAVIGATION = 1 << 8;
        const ALLOW_TOP_NAVIGATION_BY_USER_ACTIVATION = 1 << 9;
        const ALLOW_DOWNLOADS = 1 << 10;
        const ALLOW_DOWNLOADS_WITHOUT_USER_ACTIVATION = 1 << 11;
        const ALLOW_SAME_ORIGIN = 1 << 12;
        const ALLOW_STORAGE_ACCESS_BY_USER_ACTIVATION = 1 << 13;
    }
}

#[derive(Debug, Clone)]
pub struct SandboxViolation {
    pub flag: SandboxFlags,
    pub message: String,
}

pub struct SandboxEnforcer {
    flags: SandboxFlags,
}

impl SandboxEnforcer {
    pub fn new(flags: SandboxFlags) -> Self {
        Self { flags }
    }

    pub fn check_script_allowed(&self) -> Result<(), SandboxViolation> {
        if !self.flags.contains(SandboxFlags::ALLOW_SCRIPTS) {
            return Err(SandboxViolation {
                flag: SandboxFlags::ALLOW_SCRIPTS,
                message: "Scripts are disabled by sandbox".to_string(),
            });
        }
        Ok(())
    }

    pub fn check_forms_allowed(&self) -> Result<(), SandboxViolation> {
        if !self.flags.contains(SandboxFlags::ALLOW_FORMS) {
            return Err(SandboxViolation {
                flag: SandboxFlags::ALLOW_FORMS,
                message: "Forms are disabled by sandbox".to_string(),
            });
        }
        Ok(())
    }

    pub fn check_modals_allowed(&self) -> Result<(), SandboxViolation> {
        if !self.flags.contains(SandboxFlags::ALLOW_MODALS) {
            return Err(SandboxViolation {
                flag: SandboxFlags::ALLOW_MODALS,
                message: "Modals are disabled by sandbox".to_string(),
            });
        }
        Ok(())
    }

    pub fn check_popups_allowed(&self) -> Result<(), SandboxViolation> {
        if !self.flags.contains(SandboxFlags::ALLOW_POPUPS) {
            return Err(SandboxViolation {
                flag: SandboxFlags::ALLOW_POPUPS,
                message: "Popups are disabled by sandbox".to_string(),
            });
        }
        Ok(())
    }

    pub fn check_top_navigation_allowed(&self, user_activation: bool) -> Result<(), SandboxViolation> {
        if user_activation && self.flags.contains(SandboxFlags::ALLOW_TOP_NAVIGATION_BY_USER_ACTIVATION) {
            return Ok(());
        }
        if self.flags.contains(SandboxFlags::ALLOW_TOP_NAVIGATION) {
            return Ok(());
        }
        Err(SandboxViolation {
            flag: SandboxFlags::ALLOW_TOP_NAVIGATION,
            message: "Top-level navigation is disabled by sandbox".to_string(),
        })
    }

    pub fn check_same_origin_allowed(&self) -> Result<(), SandboxViolation> {
        if !self.flags.contains(SandboxFlags::ALLOW_SAME_ORIGIN) {
            return Err(SandboxViolation {
                flag: SandboxFlags::ALLOW_SAME_ORIGIN,
                message: "Same-origin access is disabled by sandbox".to_string(),
            });
        }
        Ok(())
    }

    pub fn flags(&self) -> SandboxFlags {
        self.flags
    }
}

impl Default for SandboxEnforcer {
    fn default() -> Self {
        Self::new(SandboxFlags::NONE)
    }
}