//! Tool-step, shell, and subagent layout builders for the transcript view.
use std::collections::BTreeMap;

use ratatui::style::Style;
use ratatui::text::Line;
use serde::Deserialize;
use solaris_tui::components::markdown::{MarkdownStyle, render_markdown};
use solaris_tui::components::{
    Collapsible, CollapsibleStatus, CollapsibleStyles, SubagentSummaryStatus,
};
use solaris_tui::theme::Theme;

use crate::tui::state::ToolStep;

use super::{
    CollapsibleHeader, SPINNER, ToolTranscript, TranscriptHeaders, push_prompt, push_steps,
};

pub(super) fn is_shell(step: &ToolStep) -> bool {
    matches!(
        step.call.name.as_str(),
        "shell" | "bash" | "powershell" | "cmd"
    )
}

pub(super) fn tool_group_view(
    steps: &[ToolStep],
    turn_complete: bool,
    theme: &Theme,
) -> (Collapsible, Vec<usize>) {
    let pending = steps.iter().any(|step| !step.is_done());
    let running = pending && !turn_complete;
    let interrupted = pending && turn_complete;
    let failed = !running && (interrupted || steps.iter().any(ToolStep::is_error));
    let label = if running { "Exploring" } else { "Explored" };
    let title = format!("{label}: {}", tool_counts(steps, running));
    // The first call anchors the group, so appending calls or receiving results
    // cannot replace the user's disclosure state.
    let mut view = step_view(&steps[0], title, running, failed, theme);
    let mut rows = Vec::new();
    if steps[0].disclosure.is_expanded() {
        let mut children = Vec::new();
        for step in steps {
            let question_summary = step.result.as_ref().and_then(question_display_text);
            let mut child = Collapsible::new(tool_step_title(step, question_summary.as_deref()))
                .with_state(step.detail_disclosure)
                .styles(CollapsibleStyles::from_theme(theme))
                .indentation(0, 2);
            child.set_status(if running && !step.is_done() {
                CollapsibleStatus::Running
            } else if step.is_error() || (!step.is_done() && turn_complete) {
                CollapsibleStatus::Failed
            } else {
                CollapsibleStatus::Idle
            });
            let output = match &step.result {
                Some(result) if result.output.is_empty() => "No output.".to_string(),
                Some(result) => tool_display_text_with_summary(result, question_summary),
                None if running => "Running…".to_string(),
                None => "No output.".to_string(),
            };
            let content: Vec<_> = output
                .lines()
                .map(|line| {
                    Line::styled(
                        single_line(line),
                        Style::default().fg(if step.is_error() {
                            theme.error
                        } else {
                            theme.dim
                        }),
                    )
                })
                .collect();
            rows.push(content.len().max(1));
            child.set_content(content);
            children.push(child);
        }
        view.set_children(children);
    }
    (view, rows)
}

pub(super) fn shell_view(
    step: &ToolStep,
    turn_complete: bool,
    theme: &Theme,
) -> (Collapsible, usize) {
    let running = !step.is_done() && !turn_complete;
    let interrupted = !step.is_done() && turn_complete;
    let failed = !running && (interrupted || step.is_error());
    let command = step.call.input["command"]
        .as_str()
        .map(single_line)
        .unwrap_or_else(|| step.call.input.to_string());
    let mut title = format!("Shell: {command}");
    if let Some(elapsed) = step.duration_ms() {
        title.push_str(&format!("  ·  {elapsed}ms"));
    }
    let mut view = step_view(step, title, running, failed, theme);
    let output = match &step.result {
        Some(result) if result.output.is_empty() => "No output.".to_string(),
        Some(result) => tool_display_text(result),
        None if running => "Running…".to_string(),
        None => "No output.".to_string(),
    };
    let rows = output.lines().count().max(1);
    if step.disclosure.is_expanded() {
        let style = Style::default().fg(if failed { theme.error } else { theme.muted });
        view.set_content(
            output
                .lines()
                .map(|line| Line::styled(single_line(line), style))
                .collect(),
        );
    }
    (view, rows)
}

fn question_display_text(result: &solaris_agent::ToolResult) -> Option<String> {
    let data = &result.metadata.details["question"];
    let questions: Vec<solaris_agent::Question> = Vec::deserialize(&data["questions"]).ok()?;
    let response: solaris_agent::QuestionResponse =
        solaris_agent::QuestionResponse::deserialize(&data["response"]).ok()?;
    Some(match response {
        solaris_agent::QuestionResponse::Dismissed => "Question dismissed by the user.".into(),
        solaris_agent::QuestionResponse::Answered { answers } => questions
            .iter()
            .map(|q| {
                let answer = answers.iter().find(|a| a.question_id == q.id);
                let mut labels = answer
                    .into_iter()
                    .flat_map(|a| a.selected.iter())
                    .filter_map(|id| {
                        q.options
                            .iter()
                            .find(|o| &o.id == id)
                            .map(|o| o.label.as_str())
                    })
                    .collect::<Vec<_>>();
                if let Some(custom) = answer.and_then(|a| a.custom.as_ref()) {
                    labels.push(custom);
                }
                format!("{} → {}", q.question, labels.join(", "))
            })
            .collect::<Vec<_>>()
            .join("\n"),
    })
}

fn tool_display_text(result: &solaris_agent::ToolResult) -> String {
    tool_display_text_with_summary(result, question_display_text(result))
}

fn tool_display_text_with_summary(
    result: &solaris_agent::ToolResult,
    summary: Option<String>,
) -> String {
    let mut output = summary.unwrap_or_else(|| result.output.clone());
    if let Some(patch) = result.metadata.details["change"]["patch"].as_str() {
        output.push_str("\n\n");
        output.push_str(patch);
        if let Some(id) = result.metadata.details["change"]["id"].as_str() {
            output.push_str(&format!("\nChange: {id} (solaris --undo {id})"));
        }
    }
    output
}

fn step_view(
    step: &ToolStep,
    title: String,
    running: bool,
    failed: bool,
    theme: &Theme,
) -> Collapsible {
    let mut view = Collapsible::new(title)
        .with_state(step.disclosure)
        .styles(CollapsibleStyles::from_theme(theme))
        .indentation(2, 4);
    // Failure only changes the palette after execution has stopped. It never
    // adds a message or changes the user's disclosure state.
    view.set_status(if running {
        CollapsibleStatus::Running
    } else if failed {
        CollapsibleStatus::Failed
    } else {
        CollapsibleStatus::Idle
    });
    view
}

pub(super) fn single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

pub(super) fn spinner(frame: Option<u16>) -> &'static str {
    SPINNER[usize::from(frame.unwrap_or(0)) % SPINNER.len()]
}

pub(super) fn subagent_summary(
    step: &ToolStep,
    turn_complete: bool,
    theme: &Theme,
) -> Option<(String, Style, SubagentSummaryStatus)> {
    let child = step.subagent.as_ref()?;
    let running = child.result.is_none() && !turn_complete;
    let colour = if running { theme.accent } else { theme.muted };
    Some((
        format!("SubAgent: {}", subagent_task_name(step)),
        Style::default().fg(colour),
        if running {
            SubagentSummaryStatus::Running
        } else {
            SubagentSummaryStatus::Complete
        },
    ))
}

pub(super) fn subagent_task_name(step: &ToolStep) -> String {
    ["name", "prompt"]
        .into_iter()
        .filter_map(|key| step.call.input[key].as_str())
        .find_map(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
        .map(single_line)
        .unwrap_or_else(|| step.call.id.clone())
}

/// The dedicated child terminal contains its task, live calls, and final report.
pub fn subagent_lines(
    step: &ToolStep,
    turn_complete: bool,
    width: u16,
    theme: &Theme,
    spinner_frame: Option<u16>,
) -> Vec<Line<'static>> {
    subagent_layout(step, turn_complete, width, theme, spinner_frame).lines
}

/// Child tools use the same disclosures and nested hit targets as the main view.
#[derive(Default)]
pub struct SubagentTranscript {
    pub lines: Vec<Line<'static>>,
    pub headers: Vec<CollapsibleHeader>,
}

pub fn subagent_layout(
    step: &ToolStep,
    turn_complete: bool,
    width: u16,
    theme: &Theme,
    spinner_frame: Option<u16>,
) -> SubagentTranscript {
    let mut out = Vec::new();
    let Some(child) = step.subagent.as_ref() else {
        return SubagentTranscript::default();
    };
    let running = child.result.is_none() && !turn_complete;
    let markdown = MarkdownStyle::from_theme(theme);
    if let Some(prompt) = step.call.input["prompt"].as_str() {
        push_prompt(&mut out, prompt, usize::from(width), theme);
        out.push(Line::default());
    }
    let mut headers = TranscriptHeaders::default();
    push_steps(
        &mut out,
        ToolTranscript {
            offset: 0,
            steps: &child.steps,
            steering: &[],
            complete: !running,
        },
        usize::from(width),
        theme,
        spinner_frame,
        0,
        &mut headers,
    );
    out.push(Line::default());
    if let Some(result) = &child.result {
        out.extend(render_markdown(&result.output, width, &markdown));
    } else {
        out.push(Line::styled(
            if running {
                format!("{} working…", spinner(spinner_frame))
            } else {
                "Interrupted".into()
            },
            Style::default().fg(if running { theme.accent } else { theme.error }),
        ));
    }
    SubagentTranscript {
        lines: out,
        headers: headers.tools,
    }
}

fn tool_counts(steps: &[ToolStep], running: bool) -> String {
    let mut counts = BTreeMap::<(&str, &str), usize>::new();
    for step in steps {
        let label = match step.call.name.as_str() {
            "read" => ("read", "reads"),
            "webfetch" => ("fetch", "fetches"),
            "grep" | "find" | "glob" | "websearch" => ("search", "searches"),
            "ls" => ("listing", "listings"),
            "edit" | "patch" => ("edit", "edits"),
            "write" => ("write", "writes"),
            "shell" | "bash" | "powershell" | "cmd" => ("command", "commands"),
            _ => ("tool call", "tool calls"),
        };
        *counts.entry(label).or_default() += 1;
    }
    if counts.is_empty() {
        return if running {
            "starting…"
        } else {
            "no tool calls"
        }
        .to_string();
    }
    counts
        .into_iter()
        .map(|((single, plural), count)| {
            format!("{count} {}", if count == 1 { single } else { plural })
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn tool_step_title(step: &ToolStep, question_summary: Option<&str>) -> String {
    let label = match step.call.name.as_str() {
        "question" => "Question",
        "read" => "Read",
        "grep" => "Grep",
        "find" => "Find",
        "ls" => "List",
        "glob" => "Glob",
        "edit" => "Edit",
        "patch" => "Patch",
        "write" => "Write",
        "shell" | "bash" | "powershell" | "cmd" => "Shell",
        "webfetch" => "WebFetch",
        "websearch" => "WebSearch",
        name => name,
    };
    let input = &step.call.input;
    let mut detail = ["path", "url", "command", "pattern"]
        .iter()
        .find_map(|key| input[*key].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| input.to_string());
    if step.call.name == "question" {
        detail = question_summary.map(str::to_owned).unwrap_or_else(|| {
            input["questions"]
                .as_array()
                .map(|questions| {
                    questions
                        .iter()
                        .filter_map(|q| q["question"].as_str())
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .unwrap_or_else(|| "Waiting for your answer".into())
        });
    }
    if step.call.name == "read" {
        let offset = input["offset"].as_u64();
        let limit = input["limit"].as_u64();
        if offset.is_some() || limit.is_some() {
            let start = offset.unwrap_or(1);
            detail.push_str(&format!(":{start}"));
            if let Some(limit) = limit {
                detail.push_str(&format!(
                    "-{}",
                    start.saturating_add(limit.saturating_sub(1))
                ));
            }
        }
    }
    if let Some(elapsed) = step.duration_ms() {
        detail.push_str(&format!("  ·  {elapsed}ms"));
    }
    format!("{} {}", single_line(label), single_line(&detail))
}

#[cfg(test)]
mod tests {
    use super::question_display_text;
    use serde_json::json;
    use solaris_agent::{ToolCall, ToolResult};

    #[test]
    fn question_summary_preserves_selection_order_and_appends_custom_text() {
        let call = ToolCall::new("id", "question", json!({}));
        let mut result = ToolResult::ok(&call, "");
        result.metadata.details = json!({"question": {
            "questions": [{"id":"q", "header":"Tools", "question":"Which?", "multiple":true,
                "options":[{"id":"a","label":"Alpha","description":""},
                           {"id":"b","label":"Beta","description":""}]}],
            "response":{"status":"answered","answers":[
                {"question_id":"q","selected":["b","a"],"custom":"其他"}
            ]}
        }});
        assert_eq!(
            question_display_text(&result).as_deref(),
            Some("Which? → Beta, Alpha, 其他")
        );
    }
}
