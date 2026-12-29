use serde_json::{json, Value};

/// Error that is rendered as an OpenAI-style JSON error response.
#[derive(Debug, Clone)]
pub struct GatewayError {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub error_type: String,
}

impl GatewayError {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        let error_type = match status {
            400 | 413 | 415 => "invalid_request_error",
            401 | 403 => "authentication_error",
            404 => "not_found_error",
            429 => "rate_limit_error",
            500..=599 => "api_error",
            _ => "invalid_request_error",
        };
        GatewayError {
            status,
            code: code.to_string(),
            message: message.into(),
            error_type: error_type.to_string(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "error": {
                "message": self.message,
                "type": self.error_type,
                "code": self.code
            }
        })
    }
}
