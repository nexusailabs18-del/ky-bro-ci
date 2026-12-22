use thiserror::Error;
use crate::security::origin::{Origin, Site};

#[derive(Debug, Error)]
pub enum SameOriginError {
    #[error("Cross-origin access denied: {0} -> {1}")]
    CrossOriginDenied(String, String),
    #[error("Opaque origin access denied")]
    OpaqueOriginDenied,
    #[error("Scheme mismatch: {0} vs {1}")]
    SchemeMismatch(String, String),
    #[error("Host mismatch: {0} vs {1}")]
    HostMismatch(String, String),
    #[error("Port mismatch: {0} vs {1}")]
    PortMismatch(u16, u16),
}

pub struct SameOriginPolicy;

impl SameOriginPolicy {
    pub fn check_same_origin(&self, a: &Origin, b: &Origin) -> Result<(), SameOriginError> {
        if a.is_opaque() || b.is_opaque() {
            return Err(SameOriginError::OpaqueOriginDenied);
        }

        if a.scheme != b.scheme {
            return Err(SameOriginError::SchemeMismatch(a.scheme.clone(), b.scheme.clone()));
        }

        if a.host != b.host {
            return Err(SameOriginError::HostMismatch(a.host.clone(), b.host.clone()));
        }

        if a.port != b.port {
            return Err(SameOriginError::PortMismatch(a.port, b.port));
        }

        Ok(())
    }

    pub fn check_same_site(&self, a: &Site, b: &Site) -> Result<(), SameOriginError> {
        if a.scheme != b.scheme {
            return Err(SameOriginError::SchemeMismatch(a.scheme.clone(), b.scheme.clone()));
        }

        if a.registrable_domain != b.registrable_domain {
            return Err(SameOriginError::HostMismatch(a.registrable_domain.clone(), b.registrable_domain.clone()));
        }

        Ok(())
    }

    pub fn is_same_origin(&self, a: &Origin, b: &Origin) -> bool {
        self.check_same_origin(a, b).is_ok()
    }

    pub fn is_same_site(&self, a: &Site, b: &Site) -> bool {
        self.check_same_site(a, b).is_ok()
    }
}

impl Default for SameOriginPolicy {
    fn default() -> Self {
        Self
    }
}