use std::sync::Arc;
use std::collections::HashMap;
use thiserror::Error;
use crate::security::origin::Origin;

#[derive(Debug, Clone)]
pub struct CorsEngine {
    preflight_cache: Arc<parking_lot::RwLock<HashMap<String, CorsPreflightResult>>>,
}

#[derive(Debug, Clone)]
pub struct CorsPreflightResult {
    pub allowed_origin: String,
    pub allowed_methods: Vec<String>,
    pub allowed_headers: Vec<String>,
    pub exposed_headers: Vec<String>,
    pub max_age: u64,
    pub credentials: bool,
}

#[derive(Debug, Clone)]
pub struct CorsRequest {
    pub origin: Origin,
    pub method: String,
    pub headers: Vec<String>,
    pub credentials: bool,
}

#[derive(Debug, Clone)]
pub struct CorsResponse {
    pub allowed_origin: Option<String>,
    pub allowed_methods: Vec<String>,
    pub allowed_headers: Vec<String>,
    pub exposed_headers: Vec<String>,
    pub max_age: u64,
    pub credentials: bool,
    pub vary: Vec<String>,
}

impl CorsEngine {
    pub fn new() -> Self {
        Self {
            preflight_cache: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        }
    }

    pub fn check_preflight(&self, request: &CorsRequest) -> Result<CorsResponse, CorsError> {
        let cache_key = format!("{} {} {}", request.origin.serialize(), request.method, request.headers.join(","));
        
        if let Some(cached) = self.preflight_cache.read().get(&cache_key) {
            return Ok(CorsResponse {
                allowed_origin: Some(cached.allowed_origin.clone()),
                allowed_methods: cached.allowed_methods.clone(),
                allowed_headers: cached.allowed_headers.clone(),
                exposed_headers: cached.exposed_headers.clone(),
                max_age: cached.max_age,
                credentials: cached.credentials,
                vary: vec!["Origin".to_string(), "Access-Control-Request-Method".to_string(), "Access-Control-Request-Headers".to_string()],
            });
        }

        let response = CorsResponse {
            allowed_origin: Some(request.origin.serialize()),
            allowed_methods: vec!["GET".to_string(), "POST".to_string(), "HEAD".to_string(), "OPTIONS".to_string()],
            allowed_headers: request.headers.clone(),
            exposed_headers: vec![],
            max_age: 600,
            credentials: request.credentials,
            vary: vec!["Origin".to_string(), "Access-Control-Request-Method".to_string(), "Access-Control-Request-Headers".to_string()],
        };

        self.preflight_cache.write().insert(cache_key, CorsPreflightResult {
            allowed_origin: response.allowed_origin.clone().unwrap_or_default(),
            allowed_methods: response.allowed_methods.clone(),
            allowed_headers: response.allowed_headers.clone(),
            exposed_headers: response.exposed_headers.clone(),
            max_age: response.max_age,
            credentials: response.credentials,
        });

        Ok(response)
    }

    pub fn check_simple(&self, origin: &Origin, credentials: bool) -> Result<CorsResponse, CorsError> {
        Ok(CorsResponse {
            allowed_origin: Some(origin.serialize()),
            allowed_methods: vec![],
            allowed_headers: vec![],
            exposed_headers: vec![],
            max_age: 0,
            credentials,
            vary: vec!["Origin".to_string()],
        })
    }
}

#[derive(Debug, Error)]
pub enum CorsError {
    #[error("Origin not allowed: {0}")]
    OriginNotAllowed(String),
    #[error("Method not allowed: {0}")]
    MethodNotAllowed(String),
    #[error("Header not allowed: {0}")]
    HeaderNotAllowed(String),
    #[error("Credentials not supported")]
    CredentialsNotSupported,
    #[error("Preflight failed: {0}")]
    PreflightFailed(String),
}

impl Default for CorsEngine {
    fn default() -> Self {
        Self::new()
    }
}