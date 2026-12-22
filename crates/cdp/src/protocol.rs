//! CDP protocol types (V8-shaped) — local to cdp crate.
//!
//! These types mirror the Chrome DevTools Protocol `Runtime.RemoteObject`
//! and are used for CDP serialization. They are intentionally duplicated
//! from jsrt::protocol to maintain the seam boundary (readme.md §5.0).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// CDP request from client.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpRequest {
    pub id: i64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// KYVELIX-W62: owning WS connection id (server-assigned, 0 = pipe/webdriver).
    /// Sessions remember their owner so a disconnect can drop them and a new
    /// connection's setAutoAttach re-attaches existing targets (Chrome semantics).
    #[serde(default, skip_serializing)]
    pub conn: u64,
}

/// CDP response to client.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpResponse {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<CdpError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl CdpResponse {
    pub fn ok(id: i64, result: Value, session_id: Option<String>) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
            session_id,
        }
    }

    pub fn err(id: i64, code: i64, message: impl Into<String>, session_id: Option<String>) -> Self {
        Self {
            id,
            result: None,
            error: Some(CdpError { code, message: message.into() }),
            session_id,
        }
    }
}

/// CDP error object.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpError {
    pub code: i64,
    pub message: String,
}

/// CDP event (notification) to client.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Standard JSON-RPC error codes.
pub const ERR_INVALID_PARAMS: i64 = -32602;

/// V8-shaped CDP `Runtime.RemoteObject` (subset; no `objectId` yet).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteObject {
    /// "undefined" | "object" | "function" | "boolean" | "number" | "string"
    /// | "symbol" | "bigint"
    #[serde(rename = "type")]
    pub object_type: String,
    /// e.g. "null" | "array" | "error" | "promise" | "regexp" | "date" | ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtype: Option<String>,
    /// Human-readable description (V8 `description` field).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON value for primitives (and inlined JSON for plain objects/arrays).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    /// Optional objectId for debugger references (not yet implemented).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_id: Option<String>,
}

impl RemoteObject {
    /// Create a RemoteObject for undefined.
    pub fn undefined() -> Self {
        Self {
            object_type: "undefined".to_string(),
            subtype: None,
            description: Some("undefined".to_string()),
            value: None,
            object_id: None,
        }
    }

    /// Create a RemoteObject for null.
    pub fn null() -> Self {
        Self {
            object_type: "object".to_string(),
            subtype: Some("null".to_string()),
            description: Some("null".to_string()),
            value: Some(serde_json::Value::Null),
            object_id: None,
        }
    }
}