use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ReferrerPolicy {
    NoReferrer,
    NoReferrerWhenDowngrade,
    Origin,
    OriginWhenCrossOrigin,
    SameOrigin,
    StrictOrigin,
    StrictOriginWhenCrossOrigin,
    UnsafeUrl,
}

impl ReferrerPolicy {
    pub fn parse(header: &str) -> Self {
        match header.to_lowercase().as_str() {
            "no-referrer" => Self::NoReferrer,
            "no-referrer-when-downgrade" => Self::NoReferrerWhenDowngrade,
            "origin" => Self::Origin,
            "origin-when-cross-origin" => Self::OriginWhenCrossOrigin,
            "same-origin" => Self::SameOrigin,
            "strict-origin" => Self::StrictOrigin,
            "strict-origin-when-cross-origin" => Self::StrictOriginWhenCrossOrigin,
            "unsafe-url" => Self::UnsafeUrl,
            _ => Self::StrictOriginWhenCrossOrigin,
        }
    }

    pub fn compute_referrer(&self, from: &Url, to: &Url) -> Option<String> {
        let from_origin = crate::security::origin::Origin::from_url(from);
        let to_origin = crate::security::origin::Origin::from_url(to);

        let cross_origin = from_origin.as_ref() != to_origin.as_ref();
        let downgrade = from.scheme() == "https" && to.scheme() == "http";

        match self {
            Self::NoReferrer => None,
            Self::NoReferrerWhenDowngrade => {
                if downgrade { None } else { Some(from.to_string()) }
            }
            Self::Origin => Some(from_origin?.serialize()),
            Self::OriginWhenCrossOrigin => {
                if cross_origin { Some(from_origin?.serialize()) } else { Some(from.to_string()) }
            }
            Self::SameOrigin => {
                if cross_origin { None } else { Some(from.to_string()) }
            }
            Self::StrictOrigin => {
                if downgrade { None } else { Some(from_origin?.serialize()) }
            }
            Self::StrictOriginWhenCrossOrigin => {
                if cross_origin {
                    if downgrade { None } else { Some(from_origin?.serialize()) }
                } else {
                    Some(from.to_string())
                }
            }
            Self::UnsafeUrl => Some(from.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Referrer {
    pub policy: ReferrerPolicy,
    pub url: Option<String>,
}

impl Referrer {
    pub fn new(policy: ReferrerPolicy, url: Option<String>) -> Self {
        Self { policy, url }
    }

    pub fn header_value(&self) -> Option<String> {
        self.url.as_ref().and_then(|u| {
            Url::parse(u).ok().and_then(|from| {
                self.policy.compute_referrer(&from, &Url::parse("about:blank").unwrap())
            })
        })
    }
}

impl Default for ReferrerPolicy {
    fn default() -> Self {
        Self::StrictOriginWhenCrossOrigin
    }
}