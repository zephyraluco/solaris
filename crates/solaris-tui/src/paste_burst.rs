//! Paste-burst detection for terminals without bracketed paste support.
//!
//! On Windows, `crossterm` reads Win32 console input records and does not decode
//! DECSET 2004 bracketed-paste sequences, so multi-line pastes arrive as a rapid
//! stream of `KeyEvent`s (`Char`, `Enter`, `Tab`). Without coalescing, each
//! embedded `Enter` submits the current line immediately instead of inserting
//! the entire pasted payload at once.
//!
//! [`PasteBurst`] buffers ultra-fast key bursts with a short timeout and
//! promotes multi-line or long rapid bursts into a single paste payload, while
//! replaying normal typing and fast human `text + Enter` sequences untouched as
//! regular key events.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Maximum inter-key gap for consecutive characters in a paste burst.
const BURST_CHAR_INTERVAL: Duration = Duration::from_millis(12);
/// Wait time before flushing tentative buffered keys as normal key events.
const PENDING_FLUSH_TIMEOUT: Duration = Duration::from_millis(16);
/// Silence window before flushing a confirmed paste burst as `handle_paste`.
const ACTIVE_FLUSH_TIMEOUT: Duration = Duration::from_millis(35);
/// Rapid character count before `Enter` that confirms a single-line paste with
/// a trailing newline (preventing premature submit).
const ENTER_CONFIRM_CHAR_COUNT: usize = 6;
/// Rapid character count without newlines that confirms a long single-line paste.
const LONG_SINGLE_LINE_CONFIRM_COUNT: usize = 32;

/// Action returned by [`PasteBurst`] to tell the driver what to dispatch.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BurstAction {
    /// Event was absorbed into the buffer; dispatch nothing yet.
    Buffered,
    /// Dispatch a single key event immediately (buffer was empty).
    PassThrough(KeyEvent),
    /// Flush previously buffered output (either keys or a paste) and then
    /// optionally handle the triggering key event.
    Flush {
        flushed: FlushedBurst,
        next_key: Option<KeyEvent>,
    },
}

/// Previously buffered input ready to be dispatched.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FlushedBurst {
    /// Replayed as normal key events (e.g. normal typing or IME commit).
    Keys(Vec<KeyEvent>),
    /// Coalesced paste payload routed through `Component::handle_paste`.
    Paste(String),
}

enum BurstState {
    Idle,
    /// Tentative rapid keys that may still be normal typing or an IME commit.
    Pending {
        events: Vec<KeyEvent>,
        last_event: Instant,
    },
    /// Confirmed paste burst accumulating into a single string payload.
    Active {
        text: String,
        last_event: Instant,
        last_was_cr: bool,
    },
}

/// Coalesces rapid multi-line or long key bursts into atomic paste payloads.
pub(crate) struct PasteBurst {
    state: BurstState,
}

impl Default for PasteBurst {
    fn default() -> Self {
        Self::new()
    }
}

impl PasteBurst {
    pub(crate) fn new() -> Self {
        Self {
            state: BurstState::Idle,
        }
    }

    /// Whether a confirmed paste burst is currently accumulating.
    pub(crate) fn is_active(&self) -> bool {
        matches!(self.state, BurstState::Active { .. })
    }

    /// Remaining time until the buffered state should be flushed, if any.
    pub(crate) fn poll_timeout(&self, now: Instant) -> Option<Duration> {
        let (last_event, timeout) = match &self.state {
            BurstState::Idle => return None,
            BurstState::Pending { last_event, .. } => (*last_event, PENDING_FLUSH_TIMEOUT),
            BurstState::Active { last_event, .. } => (*last_event, ACTIVE_FLUSH_TIMEOUT),
        };
        Some(timeout.saturating_sub(now.saturating_duration_since(last_event)))
    }

    /// Flush buffered events whose timeout has elapsed.
    pub(crate) fn flush_if_due(&mut self, now: Instant) -> Option<FlushedBurst> {
        let due = match &self.state {
            BurstState::Idle => false,
            BurstState::Pending { last_event, .. } => {
                now.saturating_duration_since(*last_event) >= PENDING_FLUSH_TIMEOUT
            }
            BurstState::Active { last_event, .. } => {
                now.saturating_duration_since(*last_event) >= ACTIVE_FLUSH_TIMEOUT
            }
        };
        if due { self.flush() } else { None }
    }

    /// Unconditionally flush whatever is currently buffered.
    pub(crate) fn flush(&mut self) -> Option<FlushedBurst> {
        match std::mem::replace(&mut self.state, BurstState::Idle) {
            BurstState::Idle => None,
            BurstState::Pending { events, .. } => Some(FlushedBurst::Keys(events)),
            BurstState::Active { text, .. } => Some(FlushedBurst::Paste(text)),
        }
    }

    /// Feed a non-release key event into the detector.
    ///
    /// `has_more_queued` indicates whether another terminal event is already
    /// waiting in the input buffer (`event::poll(Duration::ZERO)`).
    pub(crate) fn on_key(
        &mut self,
        key: KeyEvent,
        has_more_queued: bool,
        now: Instant,
    ) -> BurstAction {
        // Key-repeat events are always held physical keys, never pastes.
        if key.kind == KeyEventKind::Repeat {
            return self.flush_then_pass(key);
        }

        let Some(token) = paste_token(&key) else {
            return self.flush_then_pass(key);
        };

        // Handle Active state first.
        if let BurstState::Active {
            text,
            last_event,
            last_was_cr,
        } = &mut self.state
        {
            if now.saturating_duration_since(*last_event) <= ACTIVE_FLUSH_TIMEOUT {
                push_token(text, token, last_was_cr);
                *last_event = now;
                return BurstAction::Buffered;
            }
            // Active burst timed out before this key arrived; flush it and
            // process the new key freshly from Idle.
            let flushed = self.flush();
            let follow = self.handle_from_idle(key, token, has_more_queued, now);
            return match (flushed, follow) {
                (Some(flushed), BurstAction::PassThrough(next)) => BurstAction::Flush {
                    flushed,
                    next_key: Some(next),
                },
                (Some(flushed), BurstAction::Buffered) => BurstAction::Flush {
                    flushed,
                    next_key: None,
                },
                (None, action) => action,
                (Some(_), BurstAction::Flush { .. }) => {
                    unreachable!("handle_from_idle never flushes")
                }
            };
        }

        // Handle Pending state.
        if let BurstState::Pending { last_event, .. } = &self.state {
            if now.saturating_duration_since(*last_event) > BURST_CHAR_INTERVAL {
                let flushed = self.flush();
                let follow = self.handle_from_idle(key, token, has_more_queued, now);
                return match (flushed, follow) {
                    (Some(flushed), BurstAction::PassThrough(next)) => BurstAction::Flush {
                        flushed,
                        next_key: Some(next),
                    },
                    (Some(flushed), BurstAction::Buffered) => BurstAction::Flush {
                        flushed,
                        next_key: None,
                    },
                    (None, action) => action,
                    (Some(_), BurstAction::Flush { .. }) => {
                        unreachable!("handle_from_idle never flushes")
                    }
                };
            }

            if let BurstState::Pending { events, last_event } = &mut self.state {
                let already_has_newline = events
                    .iter()
                    .any(|ev| matches!(paste_token(ev), Some(PasteToken::Cr | PasteToken::Lf)));
                let existing_len = events.len();
                events.push(key);
                *last_event = now;

                let should_promote = match token {
                    // Text or another newline arriving right after a buffered
                    // newline confirms a multi-line paste (even for `"a\nb"` or `"\n\n"`).
                    _ if already_has_newline => true,
                    // A newline arriving right after many ultra-fast characters
                    // confirms a pasted line with a trailing newline.
                    PasteToken::Cr | PasteToken::Lf => existing_len >= ENTER_CONFIRM_CHAR_COUNT,
                    // Many ultra-fast characters in a row confirm a single-line paste.
                    PasteToken::Char(_) | PasteToken::Tab => {
                        events.len() >= LONG_SINGLE_LINE_CONFIRM_COUNT
                    }
                };

                if should_promote {
                    let buffered = match std::mem::replace(&mut self.state, BurstState::Idle) {
                        BurstState::Pending { events, .. } => events,
                        _ => unreachable!(),
                    };
                    let mut text = String::with_capacity(buffered.len());
                    let mut last_was_cr = false;
                    for ev in buffered {
                        if let Some(tok) = paste_token(&ev) {
                            push_token(&mut text, tok, &mut last_was_cr);
                        }
                    }
                    self.state = BurstState::Active {
                        text,
                        last_event: now,
                        last_was_cr,
                    };
                }
                return BurstAction::Buffered;
            }
        }

        // Idle state.
        self.handle_from_idle(key, token, has_more_queued, now)
    }

    fn handle_from_idle(
        &mut self,
        key: KeyEvent,
        token: PasteToken,
        has_more_queued: bool,
        now: Instant,
    ) -> BurstAction {
        match token {
            // Standalone Enter or Tab with nothing queued behind it passes
            // through immediately with zero latency.
            PasteToken::Cr | PasteToken::Lf | PasteToken::Tab if !has_more_queued => {
                BurstAction::PassThrough(key)
            }
            // Plain characters (and Enter/Tab that have more events queued
            // right behind them) enter Pending briefly to detect a paste burst.
            _ => {
                self.state = BurstState::Pending {
                    events: vec![key],
                    last_event: now,
                };
                BurstAction::Buffered
            }
        }
    }

    fn flush_then_pass(&mut self, key: KeyEvent) -> BurstAction {
        match self.flush() {
            Some(flushed) => BurstAction::Flush {
                flushed,
                next_key: Some(key),
            },
            None => BurstAction::PassThrough(key),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasteToken {
    Char(char),
    Cr,
    Lf,
    Tab,
}

fn paste_token(key: &KeyEvent) -> Option<PasteToken> {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return None;
    }
    match key.code {
        KeyCode::Enter => Some(PasteToken::Cr),
        KeyCode::Tab => Some(PasteToken::Tab),
        KeyCode::Char('\r') => Some(PasteToken::Cr),
        KeyCode::Char('\n') => Some(PasteToken::Lf),
        KeyCode::Char('\t') => Some(PasteToken::Tab),
        KeyCode::Char(ch) if !ch.is_control() => Some(PasteToken::Char(ch)),
        _ => None,
    }
}

fn push_token(out: &mut String, token: PasteToken, last_was_cr: &mut bool) {
    match token {
        PasteToken::Char(ch) => {
            *last_was_cr = false;
            out.push(ch);
        }
        PasteToken::Tab => {
            *last_was_cr = false;
            out.push('\t');
        }
        PasteToken::Cr => {
            *last_was_cr = true;
            out.push('\n');
        }
        PasteToken::Lf => {
            if *last_was_cr {
                // Collapse a `\r` + `\n` pair into a single newline.
                *last_was_cr = false;
            } else {
                out.push('\n');
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    fn repeat(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::empty(), KeyEventKind::Repeat)
    }

    #[test]
    fn standalone_enter_passes_through_with_zero_delay() {
        let mut burst = PasteBurst::new();
        let now = Instant::now();
        assert_eq!(
            burst.on_key(press(KeyCode::Enter), false, now),
            BurstAction::PassThrough(press(KeyCode::Enter))
        );
        assert_eq!(burst.poll_timeout(now), None);
    }

    #[test]
    fn fast_short_word_plus_enter_flushes_as_normal_keys() {
        let mut burst = PasteBurst::new();
        let start = Instant::now();
        assert_eq!(
            burst.on_key(press(KeyCode::Char('o')), false, start),
            BurstAction::Buffered
        );
        assert_eq!(
            burst.on_key(
                press(KeyCode::Char('k')),
                false,
                start + Duration::from_millis(5)
            ),
            BurstAction::Buffered
        );
        assert_eq!(
            burst.on_key(
                press(KeyCode::Enter),
                false,
                start + Duration::from_millis(10)
            ),
            BurstAction::Buffered
        );
        assert!(!burst.is_active());
        let flushed = burst.flush_if_due(start + Duration::from_millis(30));
        assert_eq!(
            flushed,
            Some(FlushedBurst::Keys(vec![
                press(KeyCode::Char('o')),
                press(KeyCode::Char('k')),
                press(KeyCode::Enter),
            ]))
        );
    }

    #[test]
    fn two_line_rapid_burst_coalesces_into_one_paste() {
        let mut burst = PasteBurst::new();
        let start = Instant::now();
        let events = [
            press(KeyCode::Char('a')),
            press(KeyCode::Enter),
            press(KeyCode::Char('b')),
        ];
        for (i, ev) in events.into_iter().enumerate() {
            assert_eq!(
                burst.on_key(ev, i < 2, start + Duration::from_millis(i as u64)),
                BurstAction::Buffered
            );
        }
        assert!(burst.is_active());
        assert_eq!(
            burst.flush_if_due(start + Duration::from_millis(50)),
            Some(FlushedBurst::Paste("a\nb".to_string()))
        );
    }

    #[test]
    fn multiline_paste_with_trailing_enter_does_not_submit() {
        let mut burst = PasteBurst::new();
        let start = Instant::now();
        let mut t = start;
        let stream = [
            press(KeyCode::Char('1')),
            press(KeyCode::Enter),
            press(KeyCode::Char('2')),
            press(KeyCode::Enter),
            press(KeyCode::Char('3')),
            press(KeyCode::Enter),
        ];
        for ev in stream {
            assert_eq!(burst.on_key(ev, true, t), BurstAction::Buffered);
            t += Duration::from_millis(1);
        }
        assert!(burst.is_active());
        assert_eq!(
            burst.flush_if_due(t + Duration::from_millis(40)),
            Some(FlushedBurst::Paste("1\n2\n3\n".to_string()))
        );
    }

    #[test]
    fn paste_starting_with_newline_coalesces_when_queued() {
        let mut burst = PasteBurst::new();
        let start = Instant::now();
        assert_eq!(
            burst.on_key(press(KeyCode::Enter), true, start),
            BurstAction::Buffered
        );
        assert_eq!(
            burst.on_key(
                press(KeyCode::Char('x')),
                false,
                start + Duration::from_millis(1)
            ),
            BurstAction::Buffered
        );
        assert!(burst.is_active());
        assert_eq!(
            burst.flush_if_due(start + Duration::from_millis(40)),
            Some(FlushedBurst::Paste("\nx".to_string()))
        );
    }

    #[test]
    fn cr_lf_pair_in_paste_burst_collapses_to_single_newline() {
        let mut burst = PasteBurst::new();
        let start = Instant::now();
        let stream = [
            press(KeyCode::Char('a')),
            press(KeyCode::Enter),
            press(KeyCode::Char('\n')),
            press(KeyCode::Char('b')),
        ];
        for (i, ev) in stream.into_iter().enumerate() {
            assert_eq!(
                burst.on_key(ev, true, start + Duration::from_millis(i as u64)),
                BurstAction::Buffered
            );
        }
        assert_eq!(
            burst.flush_if_due(start + Duration::from_millis(50)),
            Some(FlushedBurst::Paste("a\nb".to_string()))
        );
    }

    #[test]
    fn ime_commit_without_newline_flushes_as_normal_keys() {
        let mut burst = PasteBurst::new();
        let start = Instant::now();
        for (i, ch) in "你好世界".chars().enumerate() {
            assert_eq!(
                burst.on_key(
                    press(KeyCode::Char(ch)),
                    i < 3,
                    start + Duration::from_millis(i as u64)
                ),
                BurstAction::Buffered
            );
        }
        assert!(!burst.is_active());
        assert_eq!(
            burst.flush_if_due(start + Duration::from_millis(25)),
            Some(FlushedBurst::Keys(
                "你好世界"
                    .chars()
                    .map(|ch| press(KeyCode::Char(ch)))
                    .collect()
            ))
        );
    }

    #[test]
    fn control_key_flushes_pending_buffer_before_passing_through() {
        let mut burst = PasteBurst::new();
        let start = Instant::now();
        assert_eq!(
            burst.on_key(press(KeyCode::Char('a')), false, start),
            BurstAction::Buffered
        );
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(
            burst.on_key(ctrl_c, false, start + Duration::from_millis(5)),
            BurstAction::Flush {
                flushed: FlushedBurst::Keys(vec![press(KeyCode::Char('a'))]),
                next_key: Some(ctrl_c),
            }
        );
    }

    #[test]
    fn repeated_key_never_triggers_paste_burst() {
        let mut burst = PasteBurst::new();
        let start = Instant::now();
        assert_eq!(
            burst.on_key(repeat(KeyCode::Char('a')), true, start),
            BurstAction::PassThrough(repeat(KeyCode::Char('a')))
        );
        assert!(!burst.is_active());
    }

    #[test]
    fn long_single_line_burst_with_trailing_enter_does_not_submit() {
        let mut burst = PasteBurst::new();
        let start = Instant::now();
        let mut t = start;
        for ch in "hello world".chars() {
            assert_eq!(
                burst.on_key(press(KeyCode::Char(ch)), true, t),
                BurstAction::Buffered
            );
            t += Duration::from_millis(1);
        }
        assert_eq!(
            burst.on_key(press(KeyCode::Enter), false, t),
            BurstAction::Buffered
        );
        assert!(burst.is_active());
        assert_eq!(
            burst.flush_if_due(t + Duration::from_millis(40)),
            Some(FlushedBurst::Paste("hello world\n".to_string()))
        );
    }
}
