//! Conversation compaction coordination over `rig-memory`.
//!
//! Compaction uses the official cut policy, request builder, validation and
//! summary splice. It runs only between SDK tasks, so no live runner is mutated.
use std::sync::Arc;

use solaris_backend::{ModelConnector, Usage};
use solaris_tools::Cancel;

use crate::context::compaction::Compaction;
use crate::context::prompt::{COMPACT_PROMPT, UPDATE_COMPACT_PROMPT};
use crate::storage::memory::Conversation;

use super::wait_for_cancel;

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
    let outcome = compact_memory(inner, cancel, conversation, config, fallback_window, false).await;
    outcome.text.map(|_| outcome.dropped)
}
