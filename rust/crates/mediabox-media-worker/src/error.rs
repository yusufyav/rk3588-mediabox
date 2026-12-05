//! Errors the worker reports across its HTTP surface (`media/errors.py`).
//!
//! The code is the contract: callers key on it, and the status that goes with
//! each code is the one the Python worker sent.

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct MediaError {
    pub code: String,
    pub message: String,
    pub status: u16,
    pub details: Option<Box<Value>>,
}

impl MediaError {
    pub fn new(code: &str, message: impl Into<String>, status: u16) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status,
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(Box::new(details));
        self
    }

    /// `InvalidRequest`: 400.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new("INVALID_REQUEST", message, 400)
    }

    /// `NotFound`: 404.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("NOT_FOUND", message, 404)
    }

    /// `ProbeError`: ffprobe could not produce usable information. 502.
    pub fn probe(message: impl Into<String>) -> Self {
        Self::new("PROBE_FAILED", message, 502)
    }

    /// `ProbeTimeout`: 504.
    pub fn probe_timeout(message: impl Into<String>) -> Self {
        Self::new("PROBE_TIMEOUT", message, 504)
    }

    /// `UpstreamError`: a provider failed. 502.
    pub fn upstream(message: impl Into<String>) -> Self {
        Self::new("UPSTREAM_FAILED", message, 502)
    }

    /// `SessionError`: its own code, 409 unless said otherwise.
    pub fn session(code: &str, message: impl Into<String>, status: Option<u16>) -> Self {
        Self::new(code, message, status.unwrap_or(409))
    }

    /// No new work is admitted after service shutdown has begun.
    pub fn shutting_down() -> Self {
        Self::new("WORKER_STOPPING", "the media worker is stopping", 503)
    }

    /// The 500 every unhandled failure becomes.
    pub fn internal() -> Self {
        Self::new("INTERNAL_ERROR", "Internal server error", 500)
    }

    /// `{"error": {"code", "message", "details"?}}`.
    pub fn as_json(&self) -> Value {
        let mut error = Map::new();
        error.insert("code".into(), json!(self.code));
        error.insert("message".into(), json!(self.message));
        if let Some(details) = &self.details {
            error.insert("details".into(), Value::clone(details));
        }
        json!({ "error": error })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_shape_is_the_python_one() {
        assert_eq!(
            MediaError::not_found("no such library item").as_json(),
            json!({"error": {"code": "NOT_FOUND", "message": "no such library item"}})
        );
        let probe = MediaError::probe("ffprobe failed")
            .with_details(json!({"returncode": 1, "stderr": ""}));
        assert_eq!(probe.status, 502);
        assert_eq!(probe.as_json()["error"]["details"]["returncode"], 1);
        // `details` is present whenever it was given, even empty.
        assert!(
            MediaError::upstream("x").with_details(json!({})).as_json()["error"]
                .get("details")
                .is_some()
        );
        assert_eq!(MediaError::probe_timeout("t").status, 504);
        assert_eq!(
            MediaError::session("SESSION_STOPPED", "ended", None).status,
            409
        );
        assert_eq!(MediaError::invalid_request("x").code, "INVALID_REQUEST");
    }
}
