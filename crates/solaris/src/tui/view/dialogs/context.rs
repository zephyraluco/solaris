//! Reflowable content builder for the `/context` inspection dialog.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use solaris_agent::{ContextInspection, ContextMessage, ContextRole};
use solaris_tui::theme::Theme;
use solaris_tui::util::{display_width, wrap_text};

/// Maximum body lines shown per message in the default `/context` overview.
const OVERVIEW_MESSAGE_LINES: usize = 4;

/// Which view `/context` renders inside the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextViewMode {
    /// Category breakdown plus a compact per-turn preview of active messages.
    Overview,
    /// Full assembled system prompt sent to the model.
    SystemPrompt,
    /// Category breakdown plus every active message without truncation.
    Full,
    /// Every active message belonging to a specific 1-based turn without truncation.
    Turn(usize),
}

impl ContextViewMode {
    /// Parse the optional argument passed to `/context [full|system|<turn>]`.
    pub fn parse(args: &str) -> Result<Self, String> {
        let trimmed = args.trim();
        if trimmed.is_empty() {
            return Ok(Self::Overview);
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "full" | "all" => Ok(Self::Full),
            "system" | "prompt" => Ok(Self::SystemPrompt),
            other => match other.parse::<usize>() {
                Ok(turn) if turn >= 1 => Ok(Self::Turn(turn)),
                _ => Err(format!(
                    "unknown /context target `{trimmed}` — use /context [full|system|<turn>]"
                )),
            },
        }
    }

    /// Dialog title matching the selected view.
    pub fn title(self) -> String {
        match self {
            Self::Overview => "Context".to_string(),
            Self::SystemPrompt => "Context · System Prompt".to_string(),
            Self::Full => "Context · Full".to_string(),
            Self::Turn(turn) => format!("Context · Turn #{turn}"),
        }
    }
}

/// Build width-aware lines for `/context`.
pub fn context_lines(
    inspection: &ContextInspection,
    view: ContextViewMode,
    width: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let wrap_width = usize::from(width).saturating_sub(2).max(16);
    match view {
        ContextViewMode::SystemPrompt => render_system_prompt(inspection, wrap_width, theme),
        ContextViewMode::Turn(turn) => render_turn(inspection, turn, wrap_width, theme),
        ContextViewMode::Overview => render_overview(inspection, false, wrap_width, theme),
        ContextViewMode::Full => render_overview(inspection, true, wrap_width, theme),
    }
}

fn render_overview(
    inspection: &ContextInspection,
    full_messages: bool,
    wrap_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let heading = Style::default()
        .fg(theme.heading)
        .add_modifier(Modifier::BOLD);
    let label = Style::default().fg(theme.muted);
    let value = Style::default().fg(theme.fg);
    let dim = Style::default().fg(theme.dim);

    let window = u64::from(inspection.usage.window);
    let estimated_total = u64::from(inspection.estimated_total_tokens());
    let active_tokens = inspection
        .usage
        .tokens
        .map(u64::from)
        .unwrap_or(estimated_total);
    let has_messages = !inspection.messages.is_empty();
    let display_used = if has_messages {
        active_tokens
    } else {
        estimated_total
    };
    let model = if inspection.model.is_empty() {
        "(none yet)"
    } else {
        inspection.model.as_str()
    };

    let mut lines = vec![
        Line::from(Span::styled("Context Window", heading)),
        Line::default(),
        Line::from(vec![
            Span::styled("  ", value),
            Span::styled(model.to_string(), value.add_modifier(Modifier::BOLD)),
            Span::styled(format!(" · {} · ", inspection.mode.label()), label),
            Span::styled(
                format_usage_summary(
                    display_used,
                    window,
                    !has_messages || inspection.usage.estimated,
                ),
                value,
            ),
        ]),
    ];

    if !has_messages {
        lines.push(Line::from(Span::styled(
            "  Baseline overhead before first turn (active usage is 0%).",
            dim,
        )));
    }

    let rules_and_skills = inspection
        .instructions_tokens
        .saturating_add(inspection.skills_tokens);
    let messages_total = inspection.message_tokens();

    let bar_width = wrap_width.saturating_sub(4).clamp(16, 44);
    lines.push(Line::default());
    lines.push(render_bar(
        bar_width,
        window.max(estimated_total).max(1),
        &[
            (u64::from(inspection.system_prompt_tokens), theme.accent),
            (u64::from(rules_and_skills), theme.heading),
            (u64::from(inspection.tools_tokens), theme.warning),
            (u64::from(messages_total), theme.success),
        ],
        theme.dim,
    ));

    lines.push(Line::default());
    lines.push(breakdown_row(
        "■",
        theme.accent,
        "System prompt",
        u64::from(inspection.system_prompt_tokens),
        window,
        "",
        theme,
    ));
    lines.push(breakdown_row(
        "■",
        theme.heading,
        "Instructions",
        u64::from(inspection.instructions_tokens),
        window,
        &format_count(inspection.instruction_files.len(), "file", "files"),
        theme,
    ));
    for file in &inspection.instruction_files {
        lines.push(Line::from(vec![
            Span::styled("      ", dim),
            Span::styled(file.name.clone(), label),
            Span::styled(
                format!(" (~{} tok)", format_tokens(u64::from(file.tokens))),
                dim,
            ),
        ]));
    }
    lines.push(breakdown_row(
        "■",
        theme.heading,
        "Skills",
        u64::from(inspection.skills_tokens),
        window,
        &format_count(inspection.skill_count, "skill", "skills"),
        theme,
    ));
    lines.push(breakdown_row(
        "■",
        theme.warning,
        "Tools",
        u64::from(inspection.tools_tokens),
        window,
        &format_count(inspection.tools.len(), "tool", "tools"),
        theme,
    ));
    if !inspection.tools.is_empty() {
        let tool_list = inspection
            .tools
            .iter()
            .map(|tool| format!("{} ({})", tool.name, format_tokens(u64::from(tool.tokens))))
            .collect::<Vec<_>>()
            .join(", ");
        for wrapped in wrap_text(&tool_list, wrap_width.saturating_sub(6).max(12)) {
            lines.push(Line::from(Span::styled(format!("      {wrapped}"), dim)));
        }
    }

    let message_meta = format!(
        "{}, {}",
        format_count(inspection.messages.len(), "msg", "msgs"),
        format_count(inspection.turn_count(), "turn", "turns")
    );
    lines.push(breakdown_row(
        "■",
        theme.success,
        "Messages",
        u64::from(messages_total),
        window,
        &message_meta,
        theme,
    ));
    if has_messages {
        let mut sub_parts = vec![
            format!(
                "user {}",
                format_tokens(u64::from(inspection.user_message_tokens))
            ),
            format!(
                "assistant {}",
                format_tokens(u64::from(inspection.assistant_message_tokens))
            ),
            format!(
                "tool results {}",
                format_tokens(u64::from(inspection.tool_result_tokens))
            ),
        ];
        if inspection.summary_tokens > 0 {
            sub_parts.push(format!(
                "summary {}",
                format_tokens(u64::from(inspection.summary_tokens))
            ));
        }
        for wrapped in wrap_text(&sub_parts.join(" · "), wrap_width.saturating_sub(6).max(12)) {
            lines.push(Line::from(Span::styled(format!("      {wrapped}"), dim)));
        }
    }

    let free_tokens = window.saturating_sub(display_used);
    lines.push(breakdown_row(
        "░",
        theme.dim,
        "Free space",
        free_tokens,
        window,
        "",
        theme,
    ));

    if has_messages && !inspection.usage.estimated && inspection.usage.tokens.is_some() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "  Total comes from the latest provider usage; per-category rows are heuristic estimates.",
            dim,
        )));
    }

    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        format!("Messages ({})", inspection.messages.len()),
        heading,
    )));
    lines.push(Line::default());

    if inspection.messages.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No messages in context yet. Send a prompt or use /context system.",
            label,
        )));
    } else {
        append_messages(
            &mut lines,
            &inspection.messages,
            full_messages,
            wrap_width,
            theme,
        );
    }

    lines
}

fn render_system_prompt(
    inspection: &ContextInspection,
    wrap_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let heading = Style::default()
        .fg(theme.heading)
        .add_modifier(Modifier::BOLD);
    let label = Style::default().fg(theme.muted);
    let value = Style::default().fg(theme.fg);

    let total_system = u64::from(inspection.system_prompt_tokens)
        .saturating_add(u64::from(inspection.instructions_tokens))
        .saturating_add(u64::from(inspection.skills_tokens));
    let model = if inspection.model.is_empty() {
        "(none yet)"
    } else {
        inspection.model.as_str()
    };

    let mut lines = vec![
        Line::from(Span::styled("System Prompt", heading)),
        Line::from(Span::styled(
            format!(
                "  {model} · {} · ~{} tok · {} · {}",
                inspection.mode.label(),
                format_tokens(total_system),
                format_count(
                    inspection.instruction_files.len(),
                    "instruction file",
                    "instruction files"
                ),
                format_count(inspection.skill_count, "skill", "skills"),
            ),
            label,
        )),
        Line::default(),
    ];

    if inspection.system_prompt.is_empty() {
        lines.push(Line::from(Span::styled("  (empty system prompt)", label)));
    } else {
        for wrapped in wrap_text(
            &inspection.system_prompt,
            wrap_width.saturating_sub(2).max(12),
        ) {
            lines.push(Line::from(Span::styled(format!("  {wrapped}"), value)));
        }
    }

    lines
}

fn render_turn(
    inspection: &ContextInspection,
    turn: usize,
    wrap_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let heading = Style::default()
        .fg(theme.heading)
        .add_modifier(Modifier::BOLD);
    let label = Style::default().fg(theme.muted);

    let matching: Vec<&ContextMessage> = inspection
        .messages
        .iter()
        .filter(|message| message.turn == turn)
        .collect();
    let turn_tokens = matching.iter().fold(0u64, |acc, message| {
        acc.saturating_add(u64::from(message.tokens))
    });

    let mut lines = vec![
        Line::from(Span::styled(format!("Turn #{turn}"), heading)),
        Line::from(Span::styled(
            format!(
                "  {} · ~{} tok (full untruncated context)",
                format_count(matching.len(), "message", "messages"),
                format_tokens(turn_tokens),
            ),
            label,
        )),
        Line::default(),
    ];

    if matching.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("  No messages found for turn #{turn}."),
            label,
        )));
    } else {
        for message in matching {
            append_single_message(&mut lines, message, true, wrap_width, theme);
        }
    }

    lines
}

fn append_messages(
    out: &mut Vec<Line<'static>>,
    messages: &[ContextMessage],
    full: bool,
    wrap_width: usize,
    theme: &Theme,
) {
    let turn_style = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let mut last_turn: Option<usize> = None;

    for message in messages {
        if last_turn != Some(message.turn) {
            if last_turn.is_some() {
                out.push(Line::default());
            }
            let title = if message.turn == 0 {
                "  ── Compaction summary ──".to_string()
            } else {
                format!("  ── Turn #{} ──", message.turn)
            };
            out.push(Line::from(Span::styled(title, turn_style)));
            last_turn = Some(message.turn);
        }
        append_single_message(out, message, full, wrap_width, theme);
    }
}

fn append_single_message(
    out: &mut Vec<Line<'static>>,
    message: &ContextMessage,
    full: bool,
    wrap_width: usize,
    theme: &Theme,
) {
    let role_color = match message.role {
        ContextRole::User => theme.user,
        ContextRole::Assistant => theme.assistant,
        ContextRole::ToolResult => theme.warning,
        ContextRole::Summary => theme.accent,
        ContextRole::System => theme.muted,
    };
    let role_style = Style::default().fg(role_color).add_modifier(Modifier::BOLD);
    let value = Style::default().fg(theme.fg);
    let dim = Style::default().fg(theme.dim);

    let mut header_spans = vec![
        Span::styled(format!("  #{:<3} ", message.index), dim),
        Span::styled(format!("[{}]", message.role.label()), role_style),
        Span::styled(
            format!("  ~{} tok", format_tokens(u64::from(message.tokens))),
            dim,
        ),
    ];
    if !message.tags.is_empty() {
        header_spans.push(Span::styled(
            format!("  {}", message.tags.join(" · ")),
            Style::default().fg(theme.muted),
        ));
    }
    out.push(Line::from(header_spans));

    let body_width = wrap_width.saturating_sub(4).max(12);
    let content = message.content.trim();
    if content.is_empty() {
        out.push(Line::from(Span::styled("    (empty)", dim)));
        return;
    }

    let wrapped = wrap_text(content, body_width);
    let shown = if full {
        wrapped.len()
    } else {
        wrapped.len().min(OVERVIEW_MESSAGE_LINES)
    };
    for line in wrapped.iter().take(shown) {
        out.push(Line::from(Span::styled(format!("    {line}"), value)));
    }
    let omitted = wrapped.len().saturating_sub(shown);
    if omitted > 0 {
        let hint = if message.turn > 0 {
            format!(
                "    … (+{omitted} more lines — /context {} or /context full)",
                message.turn
            )
        } else {
            format!("    … (+{omitted} more lines — /context full)")
        };
        out.push(Line::from(Span::styled(hint, dim)));
    }
}

fn render_bar(
    width: usize,
    total: u64,
    segments: &[(u64, Color)],
    free_color: Color,
) -> Line<'static> {
    let mut spans = vec![Span::raw("  ")];
    let mut used_cells = 0usize;

    for &(tokens, color) in segments {
        if tokens == 0 || used_cells >= width {
            continue;
        }
        let mut cells = ((tokens as f64 / total as f64) * width as f64).round() as usize;
        if cells == 0 {
            cells = 1;
        }
        cells = cells.min(width - used_cells);
        if cells > 0 {
            spans.push(Span::styled("█".repeat(cells), Style::default().fg(color)));
            used_cells += cells;
        }
    }

    let remaining = width.saturating_sub(used_cells);
    if remaining > 0 {
        spans.push(Span::styled(
            "░".repeat(remaining),
            Style::default().fg(free_color),
        ));
    }
    Line::from(spans)
}

fn breakdown_row(
    swatch: &str,
    swatch_color: Color,
    name: &str,
    tokens: u64,
    window: u64,
    extra: &str,
    theme: &Theme,
) -> Line<'static> {
    let label = Style::default().fg(theme.muted);
    let value = Style::default().fg(theme.fg);
    let dim = Style::default().fg(theme.dim);

    let pad = " ".repeat(15usize.saturating_sub(display_width(name)));
    let pct = if window == 0 {
        0.0
    } else {
        (tokens as f64 / window as f64) * 100.0
    };
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(format!("{swatch} "), Style::default().fg(swatch_color)),
        Span::styled(format!("{name}{pad}"), label),
        Span::styled(
            format!("{:>8} tok  ({:>4.1}%)", format_tokens(tokens), pct),
            value,
        ),
    ];
    if !extra.is_empty() {
        spans.push(Span::styled(format!("  · {extra}"), dim));
    }
    Line::from(spans)
}

fn format_usage_summary(used: u64, window: u64, estimated: bool) -> String {
    let prefix = if estimated { "~" } else { "" };
    if window == 0 {
        return format!("{prefix}{} tok", format_tokens(used));
    }
    let pct = (used as f64 / window as f64) * 100.0;
    format!(
        "{prefix}{} / {} tok ({})",
        format_tokens(used),
        format_tokens(window),
        format_percent(pct),
    )
}

fn format_percent(percent: f64) -> String {
    let tenths = (percent.max(0.0) * 10.0).round() as u64;
    if tenths.is_multiple_of(10) {
        format!("{}%", tenths / 10)
    } else {
        format!("{}.{}%", tenths / 10, tenths % 10)
    }
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 10_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_count(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solaris_agent::{ContextSource, ContextUsage, Mode};

    fn sample_inspection() -> ContextInspection {
        ContextInspection {
            model: "claude-sonnet-4-5".into(),
            mode: Mode::Default,
            usage: ContextUsage {
                tokens: Some(1200),
                window: 200_000,
                estimated: false,
            },
            system_prompt_tokens: 400,
            instructions_tokens: 150,
            instruction_files: vec![ContextSource {
                name: "AGENTS.md".into(),
                tokens: 150,
            }],
            skills_tokens: 80,
            skill_count: 2,
            tools_tokens: 300,
            tools: vec![
                ContextSource {
                    name: "read".into(),
                    tokens: 120,
                },
                ContextSource {
                    name: "shell".into(),
                    tokens: 180,
                },
            ],
            user_message_tokens: 100,
            assistant_message_tokens: 120,
            tool_result_tokens: 50,
            summary_tokens: 0,
            system_prompt: "You are solaris.\nFollow project rules.".into(),
            messages: vec![
                ContextMessage {
                    index: 1,
                    turn: 1,
                    role: ContextRole::User,
                    tokens: 100,
                    tags: Vec::new(),
                    content: "line1\nline2\nline3\nline4\nline5\nline6".into(),
                },
                ContextMessage {
                    index: 2,
                    turn: 1,
                    role: ContextRole::Assistant,
                    tokens: 120,
                    tags: vec!["call:read".into()],
                    content: "[call read] {\"path\":\"README.md\"}".into(),
                },
                ContextMessage {
                    index: 3,
                    turn: 1,
                    role: ContextRole::ToolResult,
                    tokens: 50,
                    tags: vec!["result:read".into()],
                    content: "[read]\n# Solaris".into(),
                },
            ],
        }
    }

    fn flatten(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn parses_context_view_modes() {
        assert_eq!(ContextViewMode::parse(""), Ok(ContextViewMode::Overview));
        assert_eq!(ContextViewMode::parse("full"), Ok(ContextViewMode::Full));
        assert_eq!(
            ContextViewMode::parse("system"),
            Ok(ContextViewMode::SystemPrompt)
        );
        assert_eq!(ContextViewMode::parse("2"), Ok(ContextViewMode::Turn(2)));
        assert!(ContextViewMode::parse("0").is_err());
        assert!(ContextViewMode::parse("bogus").is_err());
    }

    #[test]
    fn overview_renders_breakdown_and_truncates_long_messages() {
        let theme = Theme::dark();
        let text = flatten(&context_lines(
            &sample_inspection(),
            ContextViewMode::Overview,
            80,
            &theme,
        ));
        assert!(text.contains("Context Window"), "{text}");
        assert!(text.contains("claude-sonnet-4-5"), "{text}");
        assert!(text.contains("System prompt"), "{text}");
        assert!(text.contains("AGENTS.md"), "{text}");
        assert!(text.contains("2 skills"), "{text}");
        assert!(text.contains("2 tools"), "{text}");
        assert!(text.contains("Turn #1"), "{text}");
        assert!(text.contains("call:read"), "{text}");
        assert!(text.contains("result:read"), "{text}");
        assert!(
            text.contains("+2 more lines"),
            "overview should truncate long messages:\n{text}"
        );
    }

    #[test]
    fn full_and_turn_views_show_untruncated_content() {
        let theme = Theme::dark();
        let inspection = sample_inspection();
        let full = flatten(&context_lines(
            &inspection,
            ContextViewMode::Full,
            80,
            &theme,
        ));
        assert!(full.contains("line6"), "{full}");
        assert!(!full.contains("more lines"), "{full}");

        let turn = flatten(&context_lines(
            &inspection,
            ContextViewMode::Turn(1),
            80,
            &theme,
        ));
        assert!(turn.contains("Turn #1"), "{turn}");
        assert!(turn.contains("line6"), "{turn}");
        assert!(turn.contains("# Solaris"), "{turn}");
    }

    #[test]
    fn system_view_renders_full_system_prompt() {
        let theme = Theme::dark();
        let text = flatten(&context_lines(
            &sample_inspection(),
            ContextViewMode::SystemPrompt,
            80,
            &theme,
        ));
        assert!(text.contains("You are solaris."), "{text}");
        assert!(text.contains("Follow project rules."), "{text}");
    }
}
