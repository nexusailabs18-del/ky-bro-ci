use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum MixedContentClassification {
    Secure,
    MixedPassive,
    MixedActive,
    Blocked,
}

#[derive(Debug, Clone)]
pub struct MixedContent {
    pub classification: MixedContentClassification,
    pub resource_url: Url,
    pub document_url: Url,
}

impl MixedContent {
    pub fn classify(resource_url: &Url, document_url: &Url) -> Self {
        let resource_scheme = resource_url.scheme();
        let document_scheme = document_url.scheme();

        if document_scheme != "https" {
            return Self {
                classification: MixedContentClassification::Secure,
                resource_url: resource_url.clone(),
                document_url: document_url.clone(),
            };
        }

        if resource_scheme == "https" {
            return Self {
                classification: MixedContentClassification::Secure,
                resource_url: resource_url.clone(),
                document_url: document_url.clone(),
            };
        }

        if resource_scheme == "http" {
            let is_active = Self::is_active_resource(resource_url);
            return Self {
                classification: if is_active {
                    MixedContentClassification::MixedActive
                } else {
                    MixedContentClassification::MixedPassive
                },
                resource_url: resource_url.clone(),
                document_url: document_url.clone(),
            };
        }

        Self {
            classification: MixedContentClassification::Blocked,
            resource_url: resource_url.clone(),
            document_url: document_url.clone(),
        }
    }

    fn is_active_resource(url: &Url) -> bool {
        let path = url.path().to_lowercase();
        path.ends_with(".js") || path.ends_with(".mjs") || path.ends_with(".wasm") ||
        path.contains("/api/") || path.contains("/graphql") ||
        url.query().map(|q| q.contains("callback")).unwrap_or(false)
    }

    pub fn should_block(&self, csp_upgrade_insecure: bool) -> bool {
        match self.classification {
            MixedContentClassification::Secure => false,
            MixedContentClassification::MixedPassive => !csp_upgrade_insecure,
            MixedContentClassification::MixedActive => true,
            MixedContentClassification::Blocked => true,
        }
    }

    pub fn should_upgrade(&self) -> bool {
        matches!(self.classification, MixedContentClassification::MixedPassive)
    }
}