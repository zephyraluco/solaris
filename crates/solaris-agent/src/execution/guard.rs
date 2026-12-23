//! Execution loop guardrails: doom-loop detection and bounded recovery retries.
//!
//! Protects unbounded (`max_turns(usize::MAX)`) agent runs from spinning
//! indefinitely on repeated identical tool failures or compact/overflow cycles.

use serde_json::Value;

/// Consecutive identical failing tool calls before injecting a corrective hint.
pub(crate) const LOOP_WARN_THRESHOLD: u32 = 3;
/// Consecutive identical failing tool calls before aborting the turn.
pub(crate) const LOOP_ABORT_THRESHOLD: u32 = 5;
/// Maximum reactive context-overflow compaction retries before giving up.
pub(crate) const MAX_OVERFLOW_RETRIES: u32 = 2;
/// Maximum consecutive compaction phases without a successful model phase.
pub(crate) const MAX_CONSECUTIVE_COMPACTIONS: u32 = 3;
/// Maximum automatic continuations when a text-only response hits `max_tokens`.
pub(crate) const MAX_TRUNCATION_CONTINUATIONS: u32 = 3;

/// Decision returned after recording one tool execution result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoopCheck {
    /// Proceed normally.
    Continue,
    /// Append a corrective note to the tool error so the model changes strategy.
    Warn(String),
    /// Trip the circuit breaker and terminate the turn safely.
    Abort(String),
}

/// Per-turn loop safety guard shared across phases and tool calls.
#[derive(Debug, Default)]
pub(crate) struct LoopGuard {
    last_failure_key: Option<(String, String)>,
    consecutive_failures: u32,
    aborted_reason: Option<String>,
    overflow_retries: u32,
    consecutive_compactions: u32,
    truncation_continuations: u32,
}

impl LoopGuard {
    /// Reset repeated-failure tracking (for example, when the user steers).
    pub(crate) fn reset_failures(&mut self) {
        self.last_failure_key = None;
        self.consecutive_failures = 0;
        self.aborted_reason = None;
        self.truncation_continuations = 0;
    }

    /// Record a successful non-compaction phase, clearing recovery counters.
    pub(crate) fn note_phase_progress(&mut self) {
        self.overflow_retries = 0;
        self.consecutive_compactions = 0;
        self.truncation_continuations = 0;
    }

    /// Consume one automatic continuation after a `FinishReason::Length` cutoff.
    pub(crate) fn try_truncation_continuation(&mut self) -> bool {
        if self.truncation_continuations >= MAX_TRUNCATION_CONTINUATIONS {
            return false;
        }
        self.truncation_continuations += 1;
        true
    }

    /// Clear truncation continuation budget after a complete model response.
    pub(crate) fn reset_truncation_continuations(&mut self) {
        self.truncation_continuations = 0;
    }

    /// Whether the doom-loop breaker has tripped, returning the reason.
    pub(crate) fn abort_reason(&self) -> Option<&str> {
        self.aborted_reason.as_deref()
    }

    /// Consume one reactive context-overflow recovery attempt if within budget.
    pub(crate) fn try_overflow_retry(&mut self) -> bool {
        if self.overflow_retries >= MAX_OVERFLOW_RETRIES {
            return false;
        }
        self.overflow_retries += 1;
        true
    }

    /// Consume one consecutive compaction phase if within budget.
    pub(crate) fn try_compaction(&mut self) -> bool {
        if self.consecutive_compactions >= MAX_CONSECUTIVE_COMPACTIONS {
            return false;
        }
        self.consecutive_compactions += 1;
        true
    }

    /// Observe one completed tool call and check for repeated identical failures.
    pub(crate) fn record_tool_result(
        &mut self,
        tool_name: &str,
        input: &Value,
        is_error: bool,
    ) -> LoopCheck {
        if !is_error {
            self.last_failure_key = None;
            self.consecutive_failures = 0;
            return LoopCheck::Continue;
        }

        let key = (
            tool_name.to_owned(),
            serde_json::to_string(input).unwrap_or_default(),
        );
        if self.last_failure_key.as_ref() == Some(&key) {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        } else {
            self.last_failure_key = Some(key);
            self.consecutive_failures = 1;
        }

        if self.consecutive_failures >= LOOP_ABORT_THRESHOLD {
            let reason = format!(
                "stopped after tool `{tool_name}` failed {} consecutive times with identical arguments",
                self.consecutive_failures
            );
            self.aborted_reason = Some(reason.clone());
            LoopCheck::Abort(reason)
        } else if self.consecutive_failures >= LOOP_WARN_THRESHOLD {
            LoopCheck::Warn(format!(
                "Notice: `{tool_name}` has failed {} times in a row with the exact same arguments. \
                 Stop repeating this call, diagnose the failure, and try a different approach.",
                self.consecutive_failures
            ))
        } else {
            LoopCheck::Continue
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_identical_failures_warn_then_abort_and_success_resets() {
        let mut guard = LoopGuard::default();
        let args = json!({"path": "missing.rs"});

        assert_eq!(
            guard.record_tool_result("read", &args, true),
            LoopCheck::Continue
        );
        assert_eq!(
            guard.record_tool_result("read", &args, true),
            LoopCheck::Continue
        );
        assert!(matches!(
            guard.record_tool_result("read", &args, true),
            LoopCheck::Warn(_)
        ));
        assert!(matches!(
            guard.record_tool_result("read", &args, true),
            LoopCheck::Warn(_)
        ));
        assert!(matches!(
            guard.record_tool_result("read", &args, true),
            LoopCheck::Abort(_)
        ));
        assert!(guard.abort_reason().is_some());

        // A user steering reset or successful tool clears failure tracking.
        guard.reset_failures();
        assert!(guard.abort_reason().is_none());
        assert_eq!(
            guard.record_tool_result("read", &args, true),
            LoopCheck::Continue
        );
        assert_eq!(
            guard.record_tool_result("read", &args, false),
            LoopCheck::Continue
        );
        assert_eq!(
            guard.record_tool_result("read", &args, true),
            LoopCheck::Continue
        );
    }

    #[test]
    fn different_arguments_reset_the_streak() {
        let mut guard = LoopGuard::default();
        for _ in 0..2 {
            assert_eq!(
                guard.record_tool_result("read", &json!({"path": "a.rs"}), true),
                LoopCheck::Continue
            );
        }
        assert_eq!(
            guard.record_tool_result("read", &json!({"path": "b.rs"}), true),
            LoopCheck::Continue
        );
    }

    #[test]
    fn overflow_and_compaction_retries_are_bounded_and_reset_on_progress() {
        let mut guard = LoopGuard::default();
        for _ in 0..MAX_OVERFLOW_RETRIES {
            assert!(guard.try_overflow_retry());
        }
        assert!(!guard.try_overflow_retry());

        for _ in 0..MAX_CONSECUTIVE_COMPACTIONS {
            assert!(guard.try_compaction());
        }
        assert!(!guard.try_compaction());

        guard.note_phase_progress();
        assert!(guard.try_overflow_retry());
        assert!(guard.try_compaction());

        for _ in 0..MAX_TRUNCATION_CONTINUATIONS {
            assert!(guard.try_truncation_continuation());
        }
        assert!(!guard.try_truncation_continuation());
        guard.reset_truncation_continuations();
        assert!(guard.try_truncation_continuation());
    }
}
