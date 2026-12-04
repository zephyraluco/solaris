//! Compatibility repairs for explicit gateway rejections before output.
use serde_json::Value;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repair {
    /// Drop `stream_options.include_usage`, which older servers reject as an
    /// unknown field. The cost is losing the reported token counts.
    DropStreamOptions,
    /// Rename `max_tokens` to `max_completion_tokens`, which the reasoning
    /// models require.
    UseMaxCompletionTokens,
}

/// The next unapplied repair requested by a 400 response body.
///
/// Inspects the structured provider error message first when available, falling
/// back to the raw body, and skips repairs already applied so one field name
/// cannot shadow another when a gateway mentions both.
pub fn next_repair(body: &str, applied: &[Repair]) -> Option<Repair> {
    let extracted = crate::http::provider_message(body);
    let haystack = extracted.as_deref().unwrap_or(body);
    for (needle, repair) in [
        ("stream_options", Repair::DropStreamOptions),
        ("max_completion_tokens", Repair::UseMaxCompletionTokens),
    ] {
        if !applied.contains(&repair) && (haystack.contains(needle) || body.contains(needle)) {
            return Some(repair);
        }
    }
    None
}

/// Apply `repair` to a request body.
pub fn apply_repair(body: &mut Value, repair: Repair) {
    match repair {
        Repair::DropStreamOptions => {
            let Some(object) = body.as_object_mut() else {
                return;
            };
            object.remove("stream_options");
        }
        Repair::UseMaxCompletionTokens => {
            let Some(object) = body.as_object_mut() else {
                return;
            };
            let Some(max_tokens) = object.remove("max_tokens") else {
                return;
            };
            object.insert("max_completion_tokens".to_string(), max_tokens);
        }
    }
}

#[cfg(test)]
mod repair_tests {
    use super::{Repair, apply_repair, next_repair};
    use serde_json::json;

    #[test]
    fn token_budget_repair_preserves_the_budget_and_other_fields() {
        let mut body = json!({"max_tokens":8192,"model":"custom","messages":[]});
        apply_repair(&mut body, Repair::UseMaxCompletionTokens);
        assert_eq!(
            body,
            json!({"max_completion_tokens":8192,"model":"custom","messages":[]})
        );
        apply_repair(&mut body, Repair::UseMaxCompletionTokens);
        assert_eq!(body["max_completion_tokens"], 8192);
        assert_eq!(
            next_repair("use max_completion_tokens", &[]),
            Some(Repair::UseMaxCompletionTokens)
        );
        assert_eq!(next_repair("invalid credentials", &[]), None);
    }

    #[test]
    fn next_repair_does_not_shadow_second_field_after_first_is_applied() {
        let body = "unsupported fields: stream_options and max_completion_tokens";
        assert_eq!(next_repair(body, &[]), Some(Repair::DropStreamOptions));
        assert_eq!(
            next_repair(body, &[Repair::DropStreamOptions]),
            Some(Repair::UseMaxCompletionTokens)
        );
        assert_eq!(
            next_repair(
                body,
                &[Repair::DropStreamOptions, Repair::UseMaxCompletionTokens]
            ),
            None
        );
    }
}
