//! HTTP plumbing shared by both wire protocols: one client, one error
//! vocabulary, one retry policy.

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::{Client, StatusCode};

use crate::BackendError;

/// How long a connect may take before it counts as a failure.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a streaming response may sit idle between two chunks. Generous,
/// because a model can think for a while before its first token.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Backoff between attempts; the length is also the number of retries.
const BACKOFF: [Duration; 3] = [
    Duration::from_millis(400),
    Duration::from_millis(1_200),
    Duration::from_millis(3_600),
];

/// Longest pause a `Retry-After` header may impose on us.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Longest provider error message kept from a response body.
const MAX_DETAIL: usize = 200;

/// Return the shared HTTP client both wires use.
///
/// Deliberately no whole-request timeout: a turn legitimately streams for
/// minutes, so only the gap between two chunks is bounded. Reusing one client
/// shares the TLS configuration and connection pool across backends.
pub fn client() -> Result<Client, BackendError> {
    static SHARED: OnceLock<Client> = OnceLock::new();
    if let Some(client) = SHARED.get() {
        return Ok(client.clone());
    }
    let built = Client::builder()
        .user_agent(concat!("solaris/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|error| BackendError::new(format!("could not set up HTTP: {error}")))?;
    Ok(SHARED.get_or_init(|| built).clone())
}

/// How many times a failed attempt is worth repeating.
pub fn max_retries() -> usize {
    BACKOFF.len()
}

/// How long to wait before retry number `attempt` (zero based).
///
/// The server's own `Retry-After` wins when it sent one, but is never allowed
/// to hold the turn for longer than [`MAX_RETRY_AFTER`].
pub fn backoff(attempt: usize, server_delay: Option<Duration>) -> Duration {
    let asked = server_delay.unwrap_or_default();
    let scheduled = BACKOFF[attempt.min(BACKOFF.len() - 1)];
    asked.clamp(scheduled, MAX_RETRY_AFTER)
}

/// Same schedule as [`backoff`], plus up to 20% pseudo-random jitter when no
/// explicit server `Retry-After` dominates, preventing concurrent subagents
/// from synchronizing retry storms.
pub(crate) fn backoff_with_jitter(attempt: usize, server_delay: Option<Duration>) -> Duration {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static JITTER_SEQ: AtomicU64 = AtomicU64::new(0);
    let base = backoff(attempt, server_delay);
    if base >= MAX_RETRY_AFTER {
        return base;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as u64);
    let seq = JITTER_SEQ.fetch_add(1, Ordering::Relaxed);
    let mix = nanos
        .wrapping_mul(6364136223846793005)
        .wrapping_add(seq.wrapping_mul(1442695040888963407));
    let percent = mix % 21; // 0..=20%
    let extra_ms = (base.as_millis() as u64).saturating_mul(percent) / 100;
    (base + Duration::from_millis(extra_ms)).min(MAX_RETRY_AFTER)
}

/// A message the user can act on, preferring the provider's own wording.
pub fn describe(status: StatusCode, body: &str, provider: &str, env_keys: &[&str]) -> String {
    let hint = if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        match env_keys.first() {
            Some(key) => format!(" — run /connect to replace the key, or check {key}"),
            None => " — run /connect to sign in again".to_string(),
        }
    } else if status == StatusCode::PAYMENT_REQUIRED {
        " — the account has no funds left, so top it up or check the plan in the provider's console"
            .to_string()
    } else if status == StatusCode::NOT_FOUND {
        " — the model or endpoint may be wrong, check /model".to_string()
    } else if status == StatusCode::TOO_MANY_REQUESTS {
        " — rate limited, try again shortly".to_string()
    } else {
        String::new()
    };

    let mut message = format!("{provider} returned {status}{hint}");
    if let Some(detail) = provider_message(body) {
        message.push_str(&format!(": {detail}"));
    }
    message
}

/// The message a provider wrapped its error in, when it sent one.
pub fn provider_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body.trim()).ok()?;

    let error = value.get("error");
    let message = error
        .and_then(|error| {
            error
                .get("message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| error.as_str())
        })
        .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
        .or_else(|| value.get("detail").and_then(serde_json::Value::as_str))?;

    Some(ellipsise(message))
}

/// Trim `text` to something that fits one status line without collecting the
/// entire body into memory when the provider returns a huge payload.
fn ellipsise(text: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        let needed = usize::from(pending_space) + 1;
        if count + needed > MAX_DETAIL {
            let trimmed: String = out.chars().take(MAX_DETAIL - 1).collect();
            return format!("{trimmed}…");
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(ch);
        count += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_honours_retry_after() {
        let plain = |attempt| backoff(attempt, None);
        assert!(plain(0) < plain(1));
        assert!(plain(1) < plain(2));
        // The last entry repeats rather than panicking.
        assert_eq!(plain(9), plain(2));

        // A server asking for longer than our schedule gets what it asked for.
        let asked = backoff(0, Some(Duration::from_secs(5)));
        assert_eq!(asked, Duration::from_secs(5));

        // …but never longer than the cap.
        let capped = backoff(0, Some(Duration::from_secs(600)));
        assert_eq!(capped, MAX_RETRY_AFTER);

        // A server asking for less than our schedule does not shorten it.
        assert_eq!(backoff(2, Some(Duration::ZERO)), plain(2));
    }

    #[test]
    fn error_messages_prefer_the_providers_wording() {
        let openai =
            r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#;
        assert_eq!(
            provider_message(openai).as_deref(),
            Some("Incorrect API key provided")
        );

        let anthropic = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
        assert_eq!(
            provider_message(anthropic).as_deref(),
            Some("invalid x-api-key")
        );

        // Some compatible servers use a bare string or a `detail` field.
        assert_eq!(
            provider_message(r#"{"error":"bad model"}"#).as_deref(),
            Some("bad model")
        );
        assert_eq!(
            provider_message(r#"{"detail":"not found"}"#).as_deref(),
            Some("not found")
        );

        assert_eq!(provider_message("<html>502</html>"), None);
        assert_eq!(provider_message(""), None);
    }

    #[test]
    fn long_provider_messages_are_flattened_and_trimmed() {
        let body = format!(r#"{{"error":{{"message":"{}"}}}}"#, "x".repeat(500));
        let message = provider_message(&body).expect("message");
        assert!(message.ends_with('…'));
        assert_eq!(message.chars().count(), MAX_DETAIL);

        let multiline = r#"{"error":{"message":"line one\n\n  line two"}}"#;
        assert_eq!(
            provider_message(multiline).as_deref(),
            Some("line one line two")
        );
    }

    #[test]
    fn a_rejected_key_says_how_to_fix_it() {
        let message = describe(
            StatusCode::UNAUTHORIZED,
            r#"{"error":{"message":"invalid x-api-key"}}"#,
            "Anthropic",
            &["ANTHROPIC_API_KEY"],
        );
        assert!(message.contains("Anthropic returned 401"), "{message}");
        assert!(message.contains("ANTHROPIC_API_KEY"), "{message}");
        assert!(message.contains("invalid x-api-key"), "{message}");

        // A provider with no environment variable gets the generic advice.
        let message = describe(StatusCode::UNAUTHORIZED, "", "Custom endpoint", &[]);
        assert!(message.contains("run /connect"), "{message}");
    }

    #[test]
    fn an_empty_account_says_where_to_top_it_up() {
        let message = describe(
            StatusCode::PAYMENT_REQUIRED,
            r#"{"error":{"message":"Insufficient account funds"}}"#,
            "OpenCode Go",
            &[],
        );
        assert!(message.contains("OpenCode Go returned 402"), "{message}");
        assert!(message.contains("console"), "{message}");
        assert!(message.contains("Insufficient account funds"), "{message}");
    }

    #[test]
    fn an_unexplained_status_still_reads_as_a_sentence() {
        let message = describe(StatusCode::BAD_REQUEST, "not json", "Groq", &[]);
        assert_eq!(message, "Groq returned 400 Bad Request");
    }
}
