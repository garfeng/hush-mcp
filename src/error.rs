use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ApiError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into(), details: None }
    }
    pub fn with_details(code: impl Into<String>, message: impl Into<String>, details: Value) -> Self {
        Self { code: code.into(), message: message.into(), details: Some(details) }
    }
    pub fn usage(msg: impl Into<String>) -> Self { Self::new("USAGE_ERROR", msg) }
    pub fn not_found(msg: impl Into<String>) -> Self { Self::new("NOT_FOUND", msg) }
    pub fn denied(msg: impl Into<String>) -> Self { Self::new("ACCESS_DENIED", msg) }
    pub fn readonly(msg: impl Into<String>) -> Self { Self::new("READONLY", msg) }
    pub fn conflict(msg: impl Into<String>) -> Self { Self::new("CONFLICT", msg) }
    pub fn internal(msg: impl Into<String>) -> Self { Self::new("INTERNAL_ERROR", msg) }

    pub fn exit_code(&self) -> i32 {
        match self.code.as_str() {
            "USAGE_ERROR" | "INVALID_ARGUMENT" | "BAD_REQUEST" => 2,
            "NOT_FOUND" | "FILE_NOT_FOUND" | "JOB_NOT_FOUND" => 4,
            "UNAUTHORIZED" | "AUTH_ERROR" => 5,
            "ACCESS_DENIED" | "READONLY" | "POLICY_DENIED" | "SANDBOX_VIOLATION" => 6,
            "CONFLICT" | "HASH_MISMATCH" | "ALREADY_EXISTS" => 7,
            _ => 1,
        }
    }

    pub fn to_json_value(&self) -> Value {
        json!({ "error": self })
    }
}

/// Parse a numeric CLI/DSL flag value strictly, returning `USAGE_ERROR` on invalid input.
pub fn parse_num_flag<T: std::str::FromStr>(flag: &str, val: &str) -> Result<T, ApiError> {
    val.parse::<T>()
        .map_err(|_| ApiError::usage(format!("invalid numeric value for {}: '{}'", flag, val)))
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.code.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "[{}] {}", self.code, self.message)
        }
    }
}

impl std::error::Error for ApiError {}

impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::NotFound => ApiError::not_found(e.to_string()),
            std::io::ErrorKind::PermissionDenied => ApiError::denied(e.to_string()),
            std::io::ErrorKind::AlreadyExists => ApiError::conflict(e.to_string()),
            _ => ApiError::internal(e.to_string()),
        }
    }
}

fn append_nearby_and_hint(out: &mut String, obj: &Value) {
    if let Some(arr) = obj.get("nearby_context").and_then(|v| v.as_array()) {
        if !arr.is_empty() {
            out.push_str("nearby lines:\n");
            for item in arr {
                let ln = item.get("line_number").and_then(|v| v.as_i64()).unwrap_or(0);
                let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                out.push_str(&format!("  {}|{}\n", ln, text));
            }
        }
    }
    if let Some(hint) = obj.get("hint").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        out.push_str(&format!("hint: {}\n", hint));
    }
}

pub fn format_edit_nearby_context(err: &ApiError) -> String {
    let Some(details) = err.details.as_ref() else {
        return String::new();
    };
    let mut out = String::new();
    if let Some(failures) = details.get("failures").and_then(|v| v.as_array()).filter(|a| !a.is_empty()) {
        for item in failures {
            if let Some(msg) = item.get("message").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                out.push_str(msg);
                out.push('\n');
            }
            append_nearby_and_hint(&mut out, item);
        }
    } else {
        append_nearby_and_hint(&mut out, details);
    }
    out.trim_end_matches('\n').to_string()
}
