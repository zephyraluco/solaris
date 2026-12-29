//! Publish ordered events after persistence and refresh the session snapshot.
use super::{Core, ModeContexts, RuntimeEvent, TurnCompletion};
use solaris_agent::AgentEvent;
pub(super) fn refresh(core: &Core, task_id: Option<u64>, mode: Option<solaris_agent::Mode>) {
    let view = core.view.read().unwrap_or_else(|p| p.into_inner());
    // Compute services before taking the UI snapshot lock: Jobs may be waiting
    // for persistence, but drawing must still be able to read the previous view.
    let contexts = ModeContexts::from_agent(&view);
    let tasks = view.active_tasks();
    let billing = view.usage_totals();
    let mut snapshot = core.snapshot.write().unwrap_or_else(|p| p.into_inner());
    if let Some(journal) = view.journal() {
        if snapshot.session_id != journal.id() {
            snapshot.sequence = journal.event_sequence().unwrap_or_else(|error| {
                view.fail(error);
                snapshot.sequence
            });
        }
        snapshot.session_id = journal.id().into();
    }
    snapshot.task_id = task_id;
    snapshot.model = view.model().into();
    if let Some(mode) = mode {
        snapshot.mode = mode;
    }
    snapshot.label = view.label().into();
    snapshot.provider_id = view.provider_id().map(str::to_owned);
    snapshot.capabilities = view.capabilities();
    snapshot.contexts = contexts;
    snapshot.active_tasks = tasks;
    snapshot.stop_reason = view.stop_reason();
    if let Some(billing) = billing {
        snapshot.billing = Some(billing);
    }
}
pub(super) fn build_completion(core: &Core, started_at: std::time::Instant) -> TurnCompletion {
    let snapshot = core.snapshot.read().unwrap_or_else(|p| p.into_inner());
    let provider = (!snapshot.label.is_empty()).then(|| snapshot.label.clone());
    let model = (!snapshot.model.is_empty()).then(|| snapshot.model.clone());
    let duration_ms = started_at.elapsed().as_millis().min(u64::MAX as u128) as u64;
    let completed_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0);
    TurnCompletion {
        duration_ms,
        completed_at_ms,
        provider,
        model,
    }
}
pub(super) async fn publish(
    core: &Core,
    task_id: Option<u64>,
    mode: solaris_agent::Mode,
    event: AgentEvent,
) -> RuntimeEvent {
    publish_with_meta(core, task_id, mode, event, None, None).await
}
pub(super) async fn publish_with_meta(
    core: &Core,
    task_id: Option<u64>,
    mode: solaris_agent::Mode,
    event: AgentEvent,
    prompt: Option<String>,
    completion: Option<TurnCompletion>,
) -> RuntimeEvent {
    // Streaming text/thinking deltas never mutate session metadata (context
    // window, active tasks, billing, model, or mode), so skip full snapshot
    // refresh on the hot delta path.
    let is_streaming_delta = matches!(
        event,
        AgentEvent::TextDelta(_) | AgentEvent::ThinkingDelta(_)
    );
    if !is_streaming_delta {
        refresh(
            core,
            if event.is_terminal() { None } else { task_id },
            (!event.is_terminal() && task_id.is_some()).then_some(mode),
        );
    }
    let mut event = event;
    let journal = core
        .view
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .journal();
    // Offload synchronous SQLite WAL transactions to Tokio's blocking pool so
    // streaming turns and concurrent subagents never stall async worker threads.
    let persisted = match journal {
        Some(journal) => {
            let persisted_event = event.clone();
            let persisted_prompt = prompt.clone();
            let persisted_completion = completion.clone();
            let result = tokio::task::spawn_blocking(move || {
                journal.publish_runtime_event(
                    task_id,
                    &persisted_event,
                    persisted_prompt,
                    persisted_completion,
                )
            })
            .await;
            Some(match result {
                Ok(inner) => inner,
                Err(error) => Err(solaris_agent::StoreError::Invalid(format!(
                    "event persistence task failed: {error}"
                ))),
            })
        }
        None => None,
    };
    let mut history = core.history.lock().unwrap_or_else(|p| p.into_inner());
    let mut snapshot = core.snapshot.write().unwrap_or_else(|p| p.into_inner());
    let sequence = match persisted {
        Some(Ok(sequence)) => {
            snapshot.sequence = sequence;
            Some(sequence)
        }
        Some(Err(error)) => {
            let agent = core.view.read().unwrap_or_else(|p| p.into_inner());
            agent.fail(&error);
            agent.cancel_handle().cancel();
            event = AgentEvent::Error(format!("cannot persist session event: {error}"));
            None
        }
        None => {
            snapshot.sequence += 1;
            Some(snapshot.sequence)
        }
    };
    let event = RuntimeEvent {
        session_id: snapshot.session_id.clone(),
        sequence,
        task_id,
        prompt,
        completion,
        event,
    };
    history.push_back(event.clone());
    if history.len() > 1024 {
        history.pop_front();
    }
    drop(history);
    let _ = core.events.send(event.clone());
    event
}
