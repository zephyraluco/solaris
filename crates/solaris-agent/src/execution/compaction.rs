//! Conversation compaction coordination over `rig-memory`.
//!
//! Compaction uses the official cut policy, request builder, validation and
//! summary splice. It runs only between SDK tasks, so no live runner is mutated.
use std::sync::Arc;

use rig_core::conversation::Author;
use rig_core::message::{Message, ToolResultContent, UserContent};
use solaris_backend::{ModelConnector, Usage};
use solaris_tools::Cancel;

use crate::context::compaction::Compaction;
use crate::context::prompt::{COMPACT_PROMPT, UPDATE_COMPACT_PROMPT};
use crate::storage::memory::Conversation;

use super::wait_for_cancel;

/// Tool outputs in older turns above this character length are candidates for
/// zero-cost microcompaction before invoking the LLM summarizer.
const MICROCOMPACT_MIN_CHARS: usize = 2_000;
/// Leading characters preserved when microcompacting an older tool result.
const MICROCOMPACT_HEAD_CHARS: usize = 400;
/// Trailing characters preserved when microcompacting an older tool result.
const MICROCOMPACT_TAIL_CHARS: usize = 200;
/// Extra headroom required below the compaction threshold before microcompact
/// skips full summarization, avoiding back-to-back prompt-cache invalidations.
const MICROCOMPACT_HEADROOM_PERCENT: u32 = 15;

#[derive(Default)]
pub(super) struct SummaryOutcome {
    pub(super) text: Option<String>,
    pub(super) usage: Usage,
    pub(super) cost_usd: f64,
    pub(super) dropped: usize,
}

async fn run_summary(
    client: &solaris_backend::ModelClient,
    cancel: &Cancel,
    request: rig_core::completion::CompletionRequest,
    outcome: &mut SummaryOutcome,
) -> Option<String> {
    use rig_core::{
        effect::{Answered, EffectId, EffectKind},
        serve::{Dispatch, Serve},
    };
    let request = Arc::new(request);
    let kind = EffectKind::Completion {
        request: Arc::clone(&request),
        stream: true,
    };
    let answer = tokio::select! {
        biased;
        _ = wait_for_cancel(cancel) => return None,
        result = async { client.serve(kind, Dispatch::new(EffectId::from_raw(0), true)).await.into_outcome().await } => result,
    };
    let Ok(Answered::Completion(response)) = answer else {
        return None;
    };
    let usage = crate::context::estimate::usage(
        || crate::context::estimate::request_tokens(&request),
        &response,
    );
    let cost = client.settle(usage, response.usage.cost).ok()?;
    outcome.usage = outcome.usage.merge(usage);
    outcome.cost_usd += cost;
    rig_memory::summary_text(&response, "compaction").ok()
}

fn summary_spec(
    provider: rig_core::providers::registry::ProviderId,
    caps: &solaris_backend::ModelCapabilities,
    fallback_window: u32,
) -> rig_core::catalog::ModelSpec {
    let mut spec = rig_core::catalog::ModelSpec::new(provider, "session");
    spec.context_window = caps
        .context_window
        .or((fallback_window > 0).then_some(fallback_window));
    spec.max_input_tokens = caps.max_input;
    spec.max_output_tokens = caps.max_output.or(caps.output_budget);
    spec
}

async fn prepare_client(
    inner: &Arc<dyn ModelConnector>,
    cancel: &Cancel,
) -> Option<solaris_backend::ModelClient> {
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel) => None,
        result = Arc::clone(inner).model_client() => result.ok(),
    }
}

pub(super) async fn compact_memory(
    inner: &Arc<dyn ModelConnector>,
    cancel: &Cancel,
    conversation: &Conversation,
    config: Compaction,
    fallback_window: u32,
    force: bool,
    allow_microcompact: bool,
) -> SummaryOutcome {
    let mut outcome = SummaryOutcome::default();
    if cancel.is_cancelled() {
        return outcome;
    }
    let mut native = match conversation.native() {
        Ok(native) => native,
        Err(_) => return outcome,
    };
    let Some(plan) =
        rig_memory::prepare_compaction(&native, u64::from(config.keep_recent_tokens), force)
    else {
        return outcome;
    };

    // Level 1 (Microcompact): before spending a model round on summarization,
    // trim oversized tool outputs from older messages that would otherwise be
    // summarized away. When this alone brings the conversation back under
    // budget (for non-forced automatic compaction), save immediately with zero
    // LLM cost.
    if allow_microcompact && !plan.replaces.is_empty() {
        let trimmed = microcompact_entries(&mut native, plan.replaces.len());
        if trimmed > 0 {
            if let Err(error) =
                rig_memory::save(&conversation.storage(), "conversation", &mut native)
            {
                conversation.failed(error);
                return outcome;
            }
            conversation.refresh();
            let counter = rig_memory::HeuristicTokenCounter::default();
            let remaining_tokens = native
                .messages()
                .iter()
                .map(|message| counter.count(message))
                .fold(0usize, usize::saturating_add);
            let remaining_u32 = u32::try_from(remaining_tokens).unwrap_or(u32::MAX);
            let usable = fallback_window.saturating_sub(config.reserve_tokens);
            let headroom = usable.saturating_mul(MICROCOMPACT_HEADROOM_PERCENT) / 100;
            let effective = remaining_u32.saturating_add(headroom);
            if !force && !config.should_compact(effective, fallback_window) {
                outcome.text = Some("microcompact".into());
                outcome.dropped = trimmed;
                return outcome;
            }
        }
    }

    let Some(plan) =
        rig_memory::prepare_compaction(&native, u64::from(config.keep_recent_tokens), force)
    else {
        return outcome;
    };
    let provider = match rig_core::providers::registry::ProviderId::declare("solaris") {
        Ok(provider) => provider,
        Err(_) => return outcome,
    };

    let history_summary = if plan.to_summarize.is_empty() {
        rig_memory::no_history(plan.previous.as_ref())
    } else {
        // Prepare a dedicated `ModelClient` per completion so each request gets
        // its own settlement handle and billing id.
        let Some(client) = prepare_client(inner, cancel).await else {
            return outcome;
        };
        let spec = summary_spec(provider, &client.capabilities(), fallback_window);
        let conversation_text = rig_memory::serialize_conversation(&plan.to_summarize);
        let prompt = match plan
            .previous
            .as_ref()
            .and_then(rig_memory::SummaryState::previous_summary)
        {
            Some(previous) => {
                format!(
                    "<conversation>\n{conversation_text}\n</conversation>\n\n{UPDATE_COMPACT_PROMPT}{previous}"
                )
            }
            None => {
                format!("<conversation>\n{conversation_text}\n</conversation>\n\n{COMPACT_PROMPT}")
            }
        };
        let Ok(request) = rig_memory::summarization_request(
            (rig_memory::SUMMARIZATION_SYSTEM_PROMPT, prompt),
            &spec,
            None,
            None,
        ) else {
            return outcome;
        };
        let Some(text) = run_summary(&client, cancel, request, &mut outcome).await else {
            return outcome;
        };
        text
    };
    let summary = if plan.turn_prefix.is_empty() {
        history_summary
    } else {
        // Request a fresh `ModelClient` for the split-turn prefix summary rather
        // than reusing the already-settled history client.
        let Some(client) = prepare_client(inner, cancel).await else {
            return outcome;
        };
        let spec = summary_spec(provider, &client.capabilities(), fallback_window);
        let Ok(request) = rig_memory::turn_prefix_request(&plan.turn_prefix, "", &spec, None)
        else {
            return outcome;
        };
        let Some(prefix) = run_summary(&client, cancel, request, &mut outcome).await else {
            return outcome;
        };
        rig_memory::merge_split_turn(&history_summary, &prefix)
    };
    let state = rig_memory::SummaryState {
        summary: summary.clone(),
        read_files: plan.files.read_files,
        modified_files: plan.files.modified_files,
    };
    if rig_memory::apply_summary(&mut native, &plan.replaces, &state).is_none() {
        return outcome;
    }
    if let Err(error) = rig_memory::save(&conversation.storage(), "conversation", &mut native) {
        conversation.failed(error);
        return outcome;
    }
    conversation.refresh();
    outcome.text = Some(summary);
    outcome.dropped = plan.replaces.len();
    outcome
}

pub(crate) async fn compact_now(
    inner: &Arc<dyn ModelConnector>,
    conversation: &Conversation,
    config: Compaction,
    fallback_window: u32,
    cancel: &Cancel,
) -> Option<usize> {
    if !config.enabled {
        return None;
    }
    let outcome = compact_memory(
        inner,
        cancel,
        conversation,
        config,
        fallback_window,
        false,
        false,
    )
    .await;
    outcome.text.map(|_| outcome.dropped)
}

/// Trim oversized `ToolResult` text blocks inside the oldest `prefix_len`
/// entries of `native`, preserving message identities and tool pairings.
/// Returns the number of tool result text parts trimmed.
fn microcompact_entries(
    native: &mut rig_core::conversation::Conversation,
    prefix_len: usize,
) -> usize {
    let total = native.messages().len();
    let limit = prefix_len.min(total);
    if limit == 0 {
        return 0;
    }

    let mut entries: Vec<_> = (0..total).filter_map(|at| native.entry(at)).collect();
    let mut trimmed = 0usize;

    for entry in entries.iter_mut().take(limit) {
        if let Message::User { content } = Arc::make_mut(&mut entry.message) {
            for part in content {
                if let UserContent::ToolResult(result) = part {
                    for item in &mut result.content {
                        if let ToolResultContent::Text(text) = item
                            && let Some(shortened) = trim_tool_text(&text.text)
                        {
                            text.text = shortened;
                            trimmed += 1;
                        }
                    }
                }
            }
        }
    }

    if trimmed > 0 {
        native.set_entries(entries, Author::plugin("solaris/microcompact"));
    }
    trimmed
}

fn trim_tool_text(text: &str) -> Option<String> {
    let total_chars = text.chars().count();
    if total_chars <= MICROCOMPACT_MIN_CHARS {
        return None;
    }
    let head_end = text
        .char_indices()
        .nth(MICROCOMPACT_HEAD_CHARS)
        .map_or(text.len(), |(idx, _)| idx);
    let tail_start = text
        .char_indices()
        .nth(total_chars.saturating_sub(MICROCOMPACT_TAIL_CHARS))
        .map_or(0, |(idx, _)| idx);
    if head_end >= tail_start {
        return None;
    }
    let omitted = total_chars.saturating_sub(MICROCOMPACT_HEAD_CHARS + MICROCOMPACT_TAIL_CHARS);
    Some(format!(
        "{}\n\n[trimmed older tool output: omitted {omitted} chars to save context]\n\n{}",
        &text[..head_end],
        &text[tail_start..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use solaris_types::{ToolCall, ToolResult};

    #[test]
    fn microcompact_trims_old_oversized_tool_results_and_keeps_recent_suffix() {
        let mut native = rig_core::conversation::Conversation::new();
        let old_call = ToolCall::new("c1", "read", serde_json::json!({"path": "old.rs"}));
        let new_call = ToolCall::new("c2", "read", serde_json::json!({"path": "new.rs"}));
        let big_output = format!("HEAD_MARKER_{}_TAIL_MARKER", "x".repeat(4_000));
        native.extend([
            Message::user("read old"),
            crate::test_support::messages::tool_uses([old_call.clone()]),
            crate::test_support::messages::tool_result(ToolResult::ok(&old_call, &big_output)),
            Message::assistant("got old"),
            Message::user("read new"),
            crate::test_support::messages::tool_uses([new_call.clone()]),
            crate::test_support::messages::tool_result(ToolResult::ok(&new_call, &big_output)),
        ]);

        // Only the older prefix (first 4 messages) is eligible for trimming.
        let trimmed = microcompact_entries(&mut native, 4);
        assert_eq!(trimmed, 1);

        let tool_result_text = |message: &Message| -> String {
            let Message::User { content } = message else {
                panic!("expected user tool result message");
            };
            content
                .iter()
                .filter_map(|part| match part {
                    UserContent::ToolResult(result) => Some(
                        result
                            .content
                            .iter()
                            .filter_map(|item| match item {
                                ToolResultContent::Text(text) => Some(text.text.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let old_text = tool_result_text(&native.messages()[2]);
        assert!(old_text.contains("HEAD_MARKER_"), "{old_text}");
        assert!(old_text.contains("_TAIL_MARKER"), "{old_text}");
        assert!(old_text.contains("trimmed older tool output"), "{old_text}");
        assert!(old_text.len() < big_output.len());

        // Recent suffix stays untouched.
        let new_text = tool_result_text(&native.messages()[6]);
        assert_eq!(new_text, big_output);
    }
}
