//! Turn chrome and completion metadata formatting for the transcript view.
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use solaris_tui::theme::Theme;
use solaris_tui::util::truncate_to_width;

use crate::tui::state::Turn;

use super::single_line;

/// A message the user added while the turn was running.
pub(super) fn push_steering(
    out: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    theme: &Theme,
) {
    let label = "steered";
    let used = 6 + label.chars().count();
    out.push(Line::from(vec![
        Span::styled("  ", Style::default()),
        Span::styled("↳ ", Style::default().fg(theme.accent)),
        Span::styled(
            label.to_string(),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  {}",
                truncate_to_width(&summarize(text), width.saturating_sub(used).max(8), "…")
            ),
            Style::default().fg(theme.fg),
        ),
    ]));
}

/// A note that earlier messages were summarized away during this turn.
///
/// It is drawn before the calls because that is where it happened — the model
/// read less from the first round onwards — and because a turn that forgot
/// things has to say so somewhere it can be read back.
pub(super) fn push_compaction(out: &mut Vec<Line<'static>>, turn: &Turn, theme: &Theme) {
    if turn.compacted == 0 {
        return;
    }
    out.push(Line::from(vec![
        Span::styled("  ", Style::default()),
        Span::styled("⌁ ", Style::default().fg(theme.muted)),
        Span::styled(
            format!(
                "{} earlier messages summarized to make room",
                turn.compacted
            ),
            Style::default().fg(theme.muted),
        ),
    ]));
}

/// A metadata footer shown below a completed turn: elapsed duration, completion
/// timestamp, and provider/model identity.
pub(super) fn push_completion(
    out: &mut Vec<Line<'static>>,
    completion: &solaris_agent::TurnCompletion,
    width: usize,
    theme: &Theme,
) {
    let summary = format_turn_completion(completion);
    if summary.is_empty() {
        return;
    }
    let body_width = width.saturating_sub(2).max(1);
    out.push(Line::default());
    out.push(Line::from(vec![
        Span::styled("✓ ", Style::default().fg(theme.success)),
        Span::styled(
            truncate_to_width(&summary, body_width, "…"),
            Style::default().fg(theme.dim),
        ),
    ]));
}

fn format_turn_completion(completion: &solaris_agent::TurnCompletion) -> String {
    let mut parts = Vec::with_capacity(3);
    parts.push(format_duration(completion.duration_ms));
    if let Some(timestamp) = format_local_timestamp(completion.completed_at_ms) {
        parts.push(timestamp);
    }
    if let Some(model) =
        format_model_info(completion.provider.as_deref(), completion.model.as_deref())
    {
        parts.push(model);
    }
    parts.join(" · ")
}

pub(super) fn format_duration(duration_ms: u64) -> String {
    if duration_ms < 1_000 {
        return format!("{duration_ms}ms");
    }
    let tenths = duration_ms.saturating_add(50) / 100;
    if tenths < 600 {
        return format!("{}.{}s", tenths / 10, tenths % 10);
    }
    let total_secs = duration_ms.saturating_add(500) / 1_000;
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else {
        format!("{minutes}m {seconds}s")
    }
}

pub(super) fn format_local_timestamp(completed_at_ms: u64) -> Option<String> {
    if completed_at_ms == 0 {
        return None;
    }
    let millis = i64::try_from(completed_at_ms).ok()?;
    let utc = chrono::DateTime::from_timestamp_millis(millis)?;
    let local = utc.with_timezone(&chrono::Local);
    Some(local.format("%Y-%m-%d %H:%M:%S").to_string())
}

pub(super) fn format_model_info(provider: Option<&str>, model: Option<&str>) -> Option<String> {
    let provider = provider.map(str::trim).filter(|s| !s.is_empty());
    let model = model.map(str::trim).filter(|s| !s.is_empty());
    let raw = match (provider, model) {
        (Some(provider), Some(model)) => {
            if model.starts_with(provider) && model.as_bytes().get(provider.len()) == Some(&b'/') {
                model.to_string()
            } else {
                format!("{provider}/{model}")
            }
        }
        (None, Some(model)) => model.to_string(),
        (Some(provider), None) => provider.to_string(),
        (None, None) => return None,
    };
    Some(single_line(&raw))
}

/// First line of `text`, trimmed and shortened for the collapsed thinking label.
pub fn summarize(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let trimmed = line.trim();
    let mut out: String = trimmed.chars().take(70).collect();
    if trimmed.chars().count() > 70 {
        out.push('…');
    }
    out
}
