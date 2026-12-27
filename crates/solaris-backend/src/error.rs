use thiserror::Error;

/// High-level category of a backend failure so callers can branch without
/// scraping human-readable error strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendErrorKind {
    AuthExpired,
    Unauthorized,
    PaymentRequired,
    RateLimited,
    ContextOverflow,
    UnsupportedCapability,
    Configuration,
    Transport,
    Other,
}

/// Whether an upstream error string indicates that the prompt exceeded the
/// model's context window (covering OpenAI, Anthropic, Gemini, and gateway
/// phrasings).
pub fn is_context_overflow_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "context length exceeded",
        "context_length_exceeded",
        "maximum context length",
        "prompt is too long",
        "input is too long",
        "exceeds the context window",
        "context window exceeded",
        "request too large",
        "too many tokens",
        "exceeds the maximum number of tokens",
    ];
    PATTERNS.iter().any(|needle| lower.contains(needle))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_overflow_classifier_matches_provider_phrasings_only() {
        for message in [
            "context length exceeded: OpenAI returned 400",
            "This model's maximum context length is 128000 tokens",
            "prompt is too long: 210000 tokens > 200000 maximum",
            "context_length_exceeded",
            "Request exceeds the context window",
        ] {
            assert!(is_context_overflow_message(message), "{message}");
        }
        for message in [
            "rate limit exceeded",
            "invalid api key",
            "connection reset by peer",
        ] {
            assert!(!is_context_overflow_message(message), "{message}");
        }
    }
}
