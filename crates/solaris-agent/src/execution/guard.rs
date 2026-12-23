//! Execution loop guardrails: doom-loop detection, oscillation/churn detection,
//! and bounded recovery retries.
//!
//! Protects unbounded (`max_turns(usize::MAX)`) agent runs from spinning
//! indefinitely on repeated identical failures, period-2/3 oscillating tool
//! cycles, varying-argument failure churn, or compact/overflow/hook cycles.

use std::collections::VecDeque;

use serde_json::Value;

/// Consecutive identical failing tool calls before injecting a corrective hint.
pub(crate) const LOOP_WARN_THRESHOLD: u32 = 3;
/// Consecutive identical failing tool calls before aborting the turn.
pub(crate) const LOOP_ABORT_THRESHOLD: u32 = 5;
/// Consecutive failing tool calls (even with varying args) before warning.
pub(crate) const CHURN_WARN_THRESHOLD: u32 = 6;
/// Consecutive failing tool calls (even with varying args) before aborting.
pub(crate) const CHURN_ABORT_THRESHOLD: u32 = 10;
/// Full oscillation cycles (e.g. A->B->A->B->A->B) before warning.
pub(crate) const OSCILLATION_WARN_CYCLES: usize = 3;
/// Full oscillation cycles before aborting.
pub(crate) const OSCILLATION_ABORT_CYCLES: usize = 4;
/// Sliding window capacity (fits period-3 * 4 cycles = 12 entries).
const FINGERPRINT_WINDOW: usize = 12;

/// Maximum reactive context-overflow compaction retries before giving up.
pub(crate) const MAX_OVERFLOW_RETRIES: u32 = 2;
/// Maximum consecutive compaction phases without a successful model phase.
pub(crate) const MAX_CONSECUTIVE_COMPACTIONS: u32 = 3;
/// Maximum automatic continuations when a text-only response hits `max_tokens`.
pub(crate) const MAX_TRUNCATION_CONTINUATIONS: u32 = 3;
/// Maximum times a `Stop` hook may block turn completion before allowing exit.
pub(crate) const MAX_STOP_HOOK_BLOCKS: u32 = 3;

/// Decision returned after recording one tool execution result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoopCheck {
    /// Proceed normally.
    Continue,
    /// Append a corrective note to the tool result so the model changes strategy.
    Warn(String),
    /// Trip the circuit breaker and terminate the turn safely.
    Abort(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolFingerprint {
    tool: String,
    args_hash: u64,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn fingerprint(tool_name: &str, input: &Value) -> ToolFingerprint {
    let serialized = serde_json::to_string(input).unwrap_or_default();
    ToolFingerprint {
        tool: tool_name.to_owned(),
        args_hash: fnv1a_64(serialized.as_bytes()),
    }
}

/// Per-turn loop safety guard shared across phases and tool calls.
#[derive(Debug, Default)]
pub(crate) struct LoopGuard {
    last_failure_key: Option<ToolFingerprint>,
    consecutive_identical_failures: u32,
    consecutive_any_failures: u32,
    window: VecDeque<ToolFingerprint>,
    aborted_reason: Option<String>,
    overflow_retries: u32,
    consecutive_compactions: u32,
    truncation_continuations: u32,
    stop_hook_blocks: u32,
}

impl LoopGuard {
    /// Reset repeated-failure and oscillation tracking (e.g. on user steering).
    pub(crate) fn reset_failures(&mut self) {
        self.last_failure_key = None;
        self.consecutive_identical_failures = 0;
        self.consecutive_any_failures = 0;
        self.window.clear();
        self.aborted_reason = None;
        self.truncation_continuations = 0;
        self.stop_hook_blocks = 0;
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

    /// Consume one `Stop` hook block attempt; returns `false` once capped.
    pub(crate) fn try_stop_hook_block(&mut self) -> bool {
        if self.stop_hook_blocks >= MAX_STOP_HOOK_BLOCKS {
            return false;
        }
        self.stop_hook_blocks += 1;
        true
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

    /// Observe one completed tool call and check for identical failures,
    /// period-2/3 oscillations, or sustained failure churn.
    pub(crate) fn record_tool_result(
        &mut self,
        tool_name: &str,
        input: &Value,
        is_error: bool,
    ) -> LoopCheck {
        let fp = fingerprint(tool_name, input);
        if self.window.len() == FINGERPRINT_WINDOW {
            self.window.pop_front();
        }
        self.window.push_back(fp.clone());

        if is_error {
            self.consecutive_any_failures = self.consecutive_any_failures.saturating_add(1);
            if self.last_failure_key.as_ref() == Some(&fp) {
                self.consecutive_identical_failures =
                    self.consecutive_identical_failures.saturating_add(1);
            } else {
                self.last_failure_key = Some(fp);
                self.consecutive_identical_failures = 1;
            }
        } else {
            self.last_failure_key = None;
            self.consecutive_identical_failures = 0;
            self.consecutive_any_failures = 0;
        }

        // 1. Consecutive identical tool failures.
        if self.consecutive_identical_failures >= LOOP_ABORT_THRESHOLD {
            let reason = format!(
                "stopped after tool `{tool_name}` failed {} consecutive times with identical arguments",
                self.consecutive_identical_failures
            );
            self.aborted_reason = Some(reason.clone());
            return LoopCheck::Abort(reason);
        }

        // 2. Period-2 / Period-3 exact oscillation cycles (even if some calls succeed).
        if let Some((period, cycles, tools)) = self.detect_oscillation() {
            if cycles >= OSCILLATION_ABORT_CYCLES {
                let reason = format!(
                    "stopped after repeating a {period}-step tool cycle ({tools}) {cycles} times without progress"
                );
                self.aborted_reason = Some(reason.clone());
                return LoopCheck::Abort(reason);
            }
            if cycles == OSCILLATION_WARN_CYCLES {
                return LoopCheck::Warn(format!(
                    "Notice: you have repeated the exact same {period}-step tool sequence ({tools}) \
                     {cycles} times in a row. Stop oscillating and change your approach."
                ));
            }
        }

        // 3. Sustained consecutive failure churn (even across varying arguments).
        if self.consecutive_any_failures >= CHURN_ABORT_THRESHOLD {
            let reason = format!(
                "stopped after {} consecutive failing tool calls without progress",
                self.consecutive_any_failures
            );
            self.aborted_reason = Some(reason.clone());
            return LoopCheck::Abort(reason);
        }

        if self.consecutive_identical_failures >= LOOP_WARN_THRESHOLD {
            return LoopCheck::Warn(format!(
                "Notice: `{tool_name}` has failed {} times in a row with the exact same arguments. \
                 Stop repeating this call, diagnose the failure, and try a different approach.",
                self.consecutive_identical_failures
            ));
        }

        if self.consecutive_any_failures >= CHURN_WARN_THRESHOLD {
            return LoopCheck::Warn(format!(
                "Notice: the last {} tool calls have all failed. Pause, re-read the error \
                 messages carefully, and reconsider your strategy before trying again.",
                self.consecutive_any_failures
            ));
        }

        LoopCheck::Continue
    }

    fn detect_oscillation(&self) -> Option<(usize, usize, String)> {
        let len = self.window.len();
        for period in [2usize, 3usize] {
            let max_cycles = len / period;
            if max_cycles < OSCILLATION_WARN_CYCLES {
                continue;
            }
            // Ignore degenerate single-element repeats (all entries identical);
            // those are handled by the identical-call detector above.
            let cycle_start = len - period;
            let first = &self.window[cycle_start];
            if (1..period).all(|offset| self.window[cycle_start + offset] == *first) {
                continue;
            }

            let mut matched_cycles = 1usize;
            while matched_cycles < max_cycles {
                let prev_start = len - (matched_cycles + 1) * period;
                let matches = (0..period).all(|offset| {
                    self.window[prev_start + offset] == self.window[cycle_start + offset]
                });
                if matches {
                    matched_cycles += 1;
                } else {
                    break;
                }
            }
            if matched_cycles >= OSCILLATION_WARN_CYCLES {
                let tools = (0..period)
                    .map(|offset| self.window[cycle_start + offset].tool.as_str())
                    .collect::<Vec<_>>()
                    .join(" -> ");
                return Some((period, matched_cycles, tools));
            }
        }
        None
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
            LoopCheck::Warn(msg) if msg.contains("3 times")
        ));
        // A successful call clears the streak.
        assert_eq!(
            guard.record_tool_result("read", &args, false),
            LoopCheck::Continue
        );
        assert!(guard.abort_reason().is_none());

        for _ in 0..4 {
            let _ = guard.record_tool_result("read", &args, true);
        }
        assert!(matches!(
            guard.record_tool_result("read", &args, true),
            LoopCheck::Abort(msg) if msg.contains("5 consecutive times")
        ));
        assert!(guard.abort_reason().is_some());
    }

    #[test]
    fn different_arguments_reset_identical_streak_but_churn_still_trips() {
        let mut guard = LoopGuard::default();
        for i in 0..(CHURN_WARN_THRESHOLD - 1) {
            assert_eq!(
                guard.record_tool_result("bash", &json!({"command": format!("try {i}")}), true),
                LoopCheck::Continue
            );
        }
        assert!(matches!(
            guard.record_tool_result("bash", &json!({"command": "try warn"}), true),
            LoopCheck::Warn(msg) if msg.contains("all failed")
        ));
        for i in CHURN_WARN_THRESHOLD..(CHURN_ABORT_THRESHOLD - 1) {
            let _ = guard.record_tool_result("bash", &json!({"command": format!("try {i}")}), true);
        }
        assert!(matches!(
            guard.record_tool_result("bash", &json!({"command": "try abort"}), true),
            LoopCheck::Abort(msg) if msg.contains("consecutive failing tool calls")
        ));
    }

    #[test]
    fn period_two_oscillation_warns_at_three_cycles_and_aborts_at_four() {
        let mut guard = LoopGuard::default();
        let a = ("edit", json!({"path": "a.rs", "old": "x", "new": "y"}));
        let b = ("bash", json!({"command": "cargo test"}));

        // 2 cycles: no warning yet.
        for _ in 0..2 {
            assert_eq!(
                guard.record_tool_result(a.0, &a.1, false),
                LoopCheck::Continue
            );
            assert_eq!(
                guard.record_tool_result(b.0, &b.1, true),
                LoopCheck::Continue
            );
        }
        // 3rd cycle: warn on completing B.
        assert_eq!(
            guard.record_tool_result(a.0, &a.1, false),
            LoopCheck::Continue
        );
        assert!(matches!(
            guard.record_tool_result(b.0, &b.1, true),
            LoopCheck::Warn(msg) if msg.contains("2-step tool sequence")
        ));
        // 4th cycle: completing A forms 3 full (B -> A) cycles (warn), and
        // completing B forms 4 full (A -> B) cycles (abort).
        assert!(matches!(
            guard.record_tool_result(a.0, &a.1, false),
            LoopCheck::Warn(msg) if msg.contains("2-step tool sequence")
        ));
        assert!(matches!(
            guard.record_tool_result(b.0, &b.1, true),
            LoopCheck::Abort(msg) if msg.contains("2-step tool cycle")
        ));
    }

    #[test]
    fn overflow_compaction_truncation_and_stop_hook_budgets_are_bounded() {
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

        for _ in 0..MAX_STOP_HOOK_BLOCKS {
            assert!(guard.try_stop_hook_block());
        }
        assert!(!guard.try_stop_hook_block());
    }
}
