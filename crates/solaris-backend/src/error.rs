use thiserror::Error;

/// High-level category of a backend failure so callers can branch without
/// scraping human-readable error strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendErrorKind {
    AuthExpired,
    Unauthorized,
    PaymentRequired,
    RateLimited,
    UnsupportedCapability,
    Configuration,
    Transport,
    Other,
}

/// Errors a backend can fail with before/while streaming.
#[derive(Debug, Error)]
pub enum BackendError {
    #[error("{0}")]
    Message(String),
    #[error("{message}")]
    Classified {
        kind: BackendErrorKind,
        message: String,
    },
}

impl BackendError {
    pub fn new(message: impl Into<String>) -> Self {
        BackendError::Message(message.into())
    }

    pub fn with_kind(kind: BackendErrorKind, message: impl Into<String>) -> Self {
        BackendError::Classified {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> BackendErrorKind {
        match self {
            BackendError::Message(_) => BackendErrorKind::Other,
            BackendError::Classified { kind, .. } => *kind,
        }
    }
}
