//! Read-only inspection of the model's active context window.
//!
//! Computes a per-category token breakdown (system prompt, loaded instruction
//! files, skills listing, declared tools, and conversation messages) alongside
//! a human-readable snapshot of the system prompt and every message currently
//! retained in native memory.

use std::collections::HashMap;
use std::fmt::Write as _;

use rig_core::conversation::Conversation;
use rig_core::message::{AssistantContent, CallId, Message, ToolResultContent, UserContent};
use rig_memory::HeuristicTokenCounter;
use solaris_backend::ContextUsage;

use crate::context::projection::Header;
use crate::context::resources::ResourceSnapshot;
use crate::runtime::mode::Mode;

/// A named contributor to the model context (such as a tool schema or rule file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextSource {
    pub name: String,
    pub tokens: u32,
}

/// High-level role of a message inside the model's active conversation history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextRole {
    User,
    Assistant,
    ToolResult,
    Summary,
    System,
}

impl ContextRole {
    /// Short display label for the role.
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::ToolResult => "tool",
            Self::Summary => "summary",
            Self::System => "system",
        }
    }
}

/// One message currently inside the model's active conversation window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMessage {
    /// 1-based position in the active conversation history.
    pub index: usize,
    /// 1-based conversation turn number (`0` for compaction summaries before turn 1).
    pub turn: usize,
    /// Message role.
    pub role: ContextRole,
    /// Heuristic token estimate for this message.
    pub tokens: u32,
    /// Short descriptive tags (e.g. `call:read`, `result:read`, `1 image`).
    pub tags: Vec<String>,
    /// Human-readable textual representation of the message body.
    pub content: String,
}

/// Snapshot of what the model sees in the active context window for a mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextInspection {
    /// Active model identifier.
    pub model: String,
    /// Active working mode.
    pub mode: Mode,
    /// Measured or estimated context usage from the session projection.
    pub usage: ContextUsage,
    /// Estimated tokens for the built-in system prompt (excluding rules & skills).
    pub system_prompt_tokens: u32,
    /// Estimated tokens for loaded project/additional instruction files.
    pub instructions_tokens: u32,
    /// Loaded instruction files and their individual token estimates.
    pub instruction_files: Vec<ContextSource>,
    /// Estimated tokens for the skills listing section in the system prompt.
    pub skills_tokens: u32,
    /// Number of loaded skills advertised in the system prompt.
    pub skill_count: usize,
    /// Estimated tokens for declared tool schemas.
    pub tools_tokens: u32,
    /// Declared tools and their individual token estimates.
    pub tools: Vec<ContextSource>,
    /// Estimated tokens for user messages (excluding pure tool results).
    pub user_message_tokens: u32,
    /// Estimated tokens for assistant messages.
    pub assistant_message_tokens: u32,
    /// Estimated tokens for tool result messages.
    pub tool_result_tokens: u32,
    /// Estimated tokens for compaction summary messages.
    pub summary_tokens: u32,
    /// Full assembled system prompt sent to the model.
    pub system_prompt: String,
    /// Ordered messages currently in the model's active conversation window.
    pub messages: Vec<ContextMessage>,
}

impl ContextInspection {
    /// Sum of all estimated message buckets currently in the conversation window.
    pub fn message_tokens(&self) -> u32 {
        self.user_message_tokens
            .saturating_add(self.assistant_message_tokens)
            .saturating_add(self.tool_result_tokens)
            .saturating_add(self.summary_tokens)
    }

    /// Sum of all estimated overhead + message buckets.
    pub fn estimated_total_tokens(&self) -> u32 {
        self.system_prompt_tokens
            .saturating_add(self.instructions_tokens)
            .saturating_add(self.skills_tokens)
            .saturating_add(self.tools_tokens)
            .saturating_add(self.message_tokens())
    }

    /// Number of user turns present in the active conversation window.
    pub fn turn_count(&self) -> usize {
        self.messages
            .iter()
            .map(|message| message.turn)
            .max()
            .unwrap_or(0)
    }
}

pub(crate) fn inspect_context(
    model: String,
    mode: Mode,
    usage: ContextUsage,
    system_prompt: String,
    header: &Header,
    resources: &ResourceSnapshot,
    native: Option<&Conversation>,
) -> ContextInspection {
    let counter = HeuristicTokenCounter::default();

    let system_total = if system_prompt.is_empty() {
        0
    } else {
        saturating_u32(counter.count(&Message::system(&system_prompt)))
    };

    let reader = header
        .tools()
        .any(|tool| tool.name.as_str() == "read")
        .then_some("read");
    let skills_section = resources.skills.prompt_section(reader);
    let skills_tokens = if skills_section.is_empty() {
        0
    } else {
        saturating_u32(counter.count(&Message::system(&skills_section))).min(system_total)
    };

    let instruction_files: Vec<ContextSource> = resources
        .prompt
        .project_rules
        .iter()
        .chain(&resources.prompt.append_system)
        .map(|file| ContextSource {
            name: resources.prompt.model_path(&file.path),
            tokens: saturating_u32(counter.count(&Message::system(file.content.trim()))),
        })
        .collect();
    let raw_instructions_tokens = instruction_files
        .iter()
        .fold(0u32, |acc, item| acc.saturating_add(item.tokens));
    let instructions_tokens =
        raw_instructions_tokens.min(system_total.saturating_sub(skills_tokens));

    let system_prompt_tokens = system_total
        .saturating_sub(skills_tokens)
        .saturating_sub(instructions_tokens);

    let tools: Vec<ContextSource> = header
        .tools()
        .map(|tool| ContextSource {
            name: tool.name.to_string(),
            tokens: saturating_u32(counter.count_tool(tool)),
        })
        .collect();
    let tools_tokens = tools
        .iter()
        .fold(0u32, |acc, item| acc.saturating_add(item.tokens));

    let mut user_message_tokens = 0u32;
    let mut assistant_message_tokens = 0u32;
    let mut tool_result_tokens = 0u32;
    let mut summary_tokens = 0u32;
    let mut messages = Vec::new();

    if let Some(conversation) = native {
        let summary_text = rig_memory::summary_state(conversation).summary;
        let mut call_names: HashMap<CallId, String> = HashMap::new();
        let mut current_turn = 0usize;

        for (position, message) in conversation.messages().iter().enumerate() {
            let tokens = saturating_u32(counter.count(message));
            let summary_needle =
                (position == 0 && !summary_text.is_empty()).then_some(summary_text.as_str());

            let (role, tags, content) = describe_message(message, summary_needle, &mut call_names);

            let turn = match role {
                ContextRole::Summary => 0,
                ContextRole::User => {
                    current_turn += 1;
                    current_turn
                }
                ContextRole::Assistant | ContextRole::ToolResult | ContextRole::System => {
                    current_turn
                }
            };

            match role {
                ContextRole::User | ContextRole::System => {
                    user_message_tokens = user_message_tokens.saturating_add(tokens);
                }
                ContextRole::Assistant => {
                    assistant_message_tokens = assistant_message_tokens.saturating_add(tokens);
                }
                ContextRole::ToolResult => {
                    tool_result_tokens = tool_result_tokens.saturating_add(tokens);
                }
                ContextRole::Summary => {
                    summary_tokens = summary_tokens.saturating_add(tokens);
                }
            }

            messages.push(ContextMessage {
                index: position + 1,
                turn,
                role,
                tokens,
                tags,
                content,
            });
        }
    }

    ContextInspection {
        model,
        mode,
        usage,
        system_prompt_tokens,
        instructions_tokens,
        instruction_files,
        skills_tokens,
        skill_count: resources.skills.len(),
        tools_tokens,
        tools,
        user_message_tokens,
        assistant_message_tokens,
        tool_result_tokens,
        summary_tokens,
        system_prompt,
        messages,
    }
}

fn describe_message(
    message: &Message,
    summary_needle: Option<&str>,
    call_names: &mut HashMap<CallId, String>,
) -> (ContextRole, Vec<String>, String) {
    match message {
        Message::User { content } => {
            let mut tags = Vec::new();
            let mut body = Vec::new();
            let mut has_non_tool = false;
            let mut has_tool_result = false;
            let mut image_count = 0usize;

            for part in content {
                match part {
                    UserContent::Text(text) => {
                        has_non_tool = true;
                        if !text.text.is_empty() {
                            body.push(text.text.clone());
                        }
                    }
                    UserContent::Image(_) => {
                        has_non_tool = true;
                        image_count += 1;
                        body.push("[image]".to_string());
                    }
                    UserContent::ToolResult(result) => {
                        has_tool_result = true;
                        let name = call_names
                            .get(&result.call)
                            .cloned()
                            .unwrap_or_else(|| result.call.to_string());
                        tags.push(format!("result:{name}"));
                        let mut parts = Vec::new();
                        for item in &result.content {
                            match item {
                                ToolResultContent::Text(text) => parts.push(text.text.clone()),
                                ToolResultContent::Image(_) => {
                                    image_count += 1;
                                    parts.push("[image]".to_string());
                                }
                                _ => parts.push("[content]".to_string()),
                            }
                        }
                        let rendered = parts.join("\n");
                        let mut section = String::new();
                        let _ = write!(section, "[{name}]");
                        if !rendered.is_empty() {
                            section.push('\n');
                            section.push_str(&rendered);
                        }
                        body.push(section);
                    }
                    _ => {
                        has_non_tool = true;
                        body.push("[content]".to_string());
                    }
                }
            }

            if image_count == 1 {
                tags.push("1 image".to_string());
            } else if image_count > 1 {
                tags.push(format!("{image_count} images"));
            }

            let joined = body.join("\n\n");
            let is_summary = summary_needle.is_some_and(|needle| joined.contains(needle));
            let role = if is_summary {
                ContextRole::Summary
            } else if has_tool_result && !has_non_tool {
                ContextRole::ToolResult
            } else {
                ContextRole::User
            };
            (role, tags, joined)
        }
        Message::Assistant(assistant) => {
            let mut tags = Vec::new();
            let mut body = Vec::new();
            let mut has_thinking = false;
            let mut image_count = 0usize;

            for part in &assistant.content {
                match part {
                    AssistantContent::Text(text) => {
                        if !text.text.is_empty() {
                            body.push(text.text.clone());
                        }
                    }
                    AssistantContent::ToolCall(call) => {
                        let name = call.function.name.to_string();
                        call_names.insert(call.id.clone(), name.clone());
                        tags.push(format!("call:{name}"));
                        let args = serde_json::to_string(&call.function.arguments)
                            .unwrap_or_else(|_| "{}".to_string());
                        body.push(format!("[call {name}] {args}"));
                    }
                    AssistantContent::Reasoning(_) => {
                        has_thinking = true;
                    }
                    AssistantContent::Image(_) => {
                        image_count += 1;
                        body.push("[image]".to_string());
                    }
                    _ => {}
                }
            }

            if has_thinking {
                tags.push("thinking".to_string());
                if body.is_empty() {
                    body.push("[thinking]".to_string());
                }
            }
            if image_count == 1 {
                tags.push("1 image".to_string());
            } else if image_count > 1 {
                tags.push(format!("{image_count} images"));
            }

            (ContextRole::Assistant, tags, body.join("\n\n"))
        }
        other => (
            ContextRole::System,
            Vec::new(),
            other.rag_text().unwrap_or_default(),
        ),
    }
}

fn saturating_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::resources::{PromptContext, PromptFile};
    use crate::context::skills::{Skill, Skills};
    use rig_core::message::{AssistantMessage, ToolName};
    use solaris_types::{ToolCall, ToolResult, ToolSpec};
    use std::path::PathBuf;

    #[test]
    fn breakdown_accounts_for_prompt_rules_skills_tools_and_messages() {
        let mut resources = ResourceSnapshot {
            skills: Skills::from_skills(vec![Skill::sample(
                "review",
                "Review a patch.",
                "/skills/review/SKILL.md",
            )]),
            prompt: PromptContext {
                project_rules: vec![PromptFile {
                    path: PathBuf::from("AGENTS.md"),
                    content: "Always run cargo test before finishing.".into(),
                }],
                ..Default::default()
            },
            hooks: Default::default(),
            warnings: Vec::new(),
        };
        resources.prompt.prepare_paths(std::path::Path::new("."));

        let specs = vec![ToolSpec::new(
            "read",
            "Read a file",
            serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        )];
        let system_prompt = crate::context::prompt::build_system_prompt(
            Mode::Default,
            &[],
            &resources.skills,
            None,
            std::path::Path::new("."),
            &resources.prompt,
        );
        let header = Header::new("test-model", &system_prompt, &specs);

        let mut conversation = Conversation::new();
        conversation.extend([
            Message::user("inspect README.md"),
            Message::Assistant(AssistantMessage::new(vec![
                AssistantContent::text("Let me read it."),
                AssistantContent::tool_call(
                    "call-1",
                    ToolName::new("read").unwrap(),
                    serde_json::json!({"path": "README.md"}),
                ),
            ])),
            crate::test_support::messages::tool_result(ToolResult::ok(
                &ToolCall::new("call-1", "read", serde_json::json!({"path": "README.md"})),
                "# Solaris",
            )),
            Message::assistant("Done."),
        ]);

        let inspection = inspect_context(
            "test-model".into(),
            Mode::Default,
            ContextUsage {
                tokens: Some(400),
                window: 100_000,
                estimated: false,
            },
            system_prompt,
            &header,
            &resources,
            Some(&conversation),
        );

        assert!(inspection.system_prompt_tokens > 0);
        assert!(inspection.instructions_tokens > 0);
        assert_eq!(inspection.instruction_files.len(), 1);
        assert!(inspection.skills_tokens > 0);
        assert_eq!(inspection.skill_count, 1);
        assert!(inspection.tools_tokens > 0);
        assert_eq!(inspection.tools.len(), 1);
        assert_eq!(inspection.tools[0].name, "read");
        assert!(inspection.user_message_tokens > 0);
        assert!(inspection.assistant_message_tokens > 0);
        assert!(inspection.tool_result_tokens > 0);
        assert_eq!(inspection.turn_count(), 1);
        assert_eq!(inspection.messages.len(), 4);
        assert_eq!(inspection.messages[0].role, ContextRole::User);
        assert_eq!(inspection.messages[1].role, ContextRole::Assistant);
        assert!(
            inspection.messages[1]
                .tags
                .contains(&"call:read".to_string())
        );
        assert_eq!(inspection.messages[2].role, ContextRole::ToolResult);
        assert!(
            inspection.messages[2]
                .tags
                .contains(&"result:read".to_string()),
            "tool result should resolve tool name from call id: {:?}",
            inspection.messages[2].tags
        );
        assert_eq!(inspection.messages[3].role, ContextRole::Assistant);
    }

    #[test]
    fn compaction_summary_is_classified_separately_as_summary() {
        let mut conversation = Conversation::new();
        conversation.extend([Message::user("old task")]);
        let state = rig_memory::SummaryState {
            summary: "## Goal\nBuild context viewer".into(),
            ..Default::default()
        };
        let replaces = conversation.messages().to_vec();
        rig_memory::apply_summary(&mut conversation, &replaces, &state).unwrap();
        conversation.extend([Message::user("next step"), Message::assistant("on it")]);

        let header = Header::new("test-model", "system", &[]);
        let inspection = inspect_context(
            "test-model".into(),
            Mode::Default,
            ContextUsage {
                tokens: Some(100),
                window: 1000,
                estimated: true,
            },
            "system".into(),
            &header,
            &ResourceSnapshot::default(),
            Some(&conversation),
        );

        assert!(inspection.summary_tokens > 0);
        assert_eq!(inspection.messages[0].role, ContextRole::Summary);
        assert_eq!(inspection.messages[0].turn, 0);
        assert_eq!(inspection.messages[1].role, ContextRole::User);
        assert_eq!(inspection.messages[1].turn, 1);
        assert_eq!(inspection.turn_count(), 1);
    }
}
