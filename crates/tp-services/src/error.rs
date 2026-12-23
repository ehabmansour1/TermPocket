//! The error every handler returns: a code (`E_…`, PROTOCOL.md §10.5), a message, optional data.

use serde_json::Value;

/// Bytes in a mebibyte, for the "too large" messages.
const MIB: f64 = 1_048_576.0;

/// A failed call. `code` matches `^E_[A-Z_]+$`; `message` keeps the phrases clients match.
#[derive(Debug, Clone)]
pub struct SvcError {
    pub code: &'static str,
    pub message: String,
    pub data: Option<Value>,
}

/// What every handler returns.
pub type SvcResult = Result<Value, SvcError>;

impl SvcError {
    pub fn new(code: &'static str, message: impl Into<String>) -> SvcError {
        SvcError {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// The same error with `data` (sent next to `code`).
    pub fn with_data(self, data: Value) -> SvcError {
        SvcError {
            data: Some(data),
            ..self
        }
    }

    /// E_BADPARAM "missing or invalid parameter: {name}".
    pub fn bad_param(name: &str) -> SvcError {
        let message = format!("missing or invalid parameter: {name}");
        SvcError::new("E_BADPARAM", message)
    }

    /// E_NOTFOUND "{path} does not exist".
    pub fn not_found(path: &str) -> SvcError {
        SvcError::new("E_NOTFOUND", format!("{path} does not exist"))
    }

    /// E_EXISTS "{path} already exists".
    pub fn exists(path: &str) -> SvcError {
        SvcError::new("E_EXISTS", format!("{path} already exists"))
    }

    /// An OS error: NotFound becomes [`SvcError::not_found`], anything else E_IO.
    pub fn io(op: &str, path: &str, e: &std::io::Error) -> SvcError {
        if e.kind() == std::io::ErrorKind::NotFound {
            return SvcError::not_found(path);
        }
        SvcError::new("E_IO", format!("{op} {path} failed: {e}"))
    }

    /// E_TIMEOUT with the caller's message.
    pub fn timeout(message: impl Into<String>) -> SvcError {
        SvcError::new("E_TIMEOUT", message)
    }

    /// E_TOOBIG "{what} is too large (n MB; limit m MB)".
    pub fn too_big(what: &str, size: u64, limit: u64) -> SvcError {
        let size = size as f64 / MIB;
        let limit = limit as f64 / MIB;
        let message = format!("{what} is too large ({size:.1} MB; limit {limit} MB)");
        SvcError::new("E_TOOBIG", message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_keep_the_phrases_clients_match() {
        assert_eq!(SvcError::bad_param("ws").code, "E_BADPARAM");
        let missing = SvcError::not_found("a.txt");
        assert_eq!(missing.message, "a.txt does not exist");
        assert_eq!(SvcError::exists("b").message, "b already exists");
        let e = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(SvcError::io("read", "c", &e).code, "E_NOTFOUND");
        let e = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(SvcError::io("read", "c", &e).code, "E_IO");
    }

    #[test]
    fn too_big_names_both_sizes() {
        let e = SvcError::too_big("content", 13 * 1024 * 1024, 12 * 1024 * 1024);
        assert_eq!(e.code, "E_TOOBIG");
        assert_eq!(e.message, "content is too large (13.0 MB; limit 12 MB)");
        let data = serde_json::json!({"hash": null});
        assert!(e.with_data(data).data.is_some());
    }
}
