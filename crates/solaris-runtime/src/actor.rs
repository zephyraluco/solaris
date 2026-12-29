//! Per-session command, progress and event loop.
use super::events::{build_completion, publish, publish_with_meta, refresh};
use super::{Core, Request, RuntimeCommand, RuntimeEvent, TurnCompletion};
use futures::StreamExt;
use solaris_agent::{AgentEvent, AgentEventStream};
use std::sync::Arc;
/// Maximum immediately-ready streaming chunks coalesced into one durable event.
const MAX_COALESCE_CHUNKS: usize = 64;

struct Active {
    id: u64,
    mode: solaris_agent::Mode,
    stream: AgentEventStream,
    /// One lookahead slot used when coalescing adjacent streaming deltas hits a
    /// non-matching event.
    pending: Option<AgentEvent>,
    /// Set once `stream` returns `None` during lookahead coalescing.
    stream_ended: bool,
    output: Option<tokio::sync::mpsc::UnboundedSender<RuntimeEvent>>,
    terminal: Option<(AgentEvent, Option<TurnCompletion>)>,
    turn_started_at: std::time::Instant,
}

fn coalesce_ready_deltas(run: &mut Active, event: &mut AgentEvent) {
    use futures::FutureExt;

    if !matches!(
        event,
        AgentEvent::TextDelta(_) | AgentEvent::ThinkingDelta(_)
    ) {
        return;
    }
    for _ in 0..MAX_COALESCE_CHUNKS {
        let Some(next) = run.stream.next().now_or_never() else {
            break;
        };
        let Some(next_event) = next else {
            run.stream_ended = true;
            break;
        };
        match (&mut *event, next_event) {
            (AgentEvent::TextDelta(acc), AgentEvent::TextDelta(chunk)) => acc.push_str(&chunk),
            (AgentEvent::ThinkingDelta(acc), AgentEvent::ThinkingDelta(chunk)) => {
                acc.push_str(&chunk)
            }
            (_, other) => {
                run.pending = Some(other);
                break;
            }
        }
    }
}
pub(super) async fn serve(
    weak: std::sync::Weak<Core>,
    mut commands: tokio::sync::mpsc::UnboundedReceiver<Request>,
) {
    let Some(core) = weak.upgrade() else { return };
    let jobs = core.view.read().unwrap_or_else(|p| p.into_inner()).jobs();
    let mut closed = core.closed.subscribe();
    let mut deferred = std::collections::VecDeque::<Request>::new();
    let mut job_changes = jobs.subscribe();
    let mut progress_owner = core
        .snapshot
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .session_id
        .clone();
    let mut progress = jobs.progress_for(&progress_owner);
    let mut next_id = core
        .snapshot
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .sequence;
    drop(core);
    let mut active: Option<Active> = None;
    loop {
        if *closed.borrow() {
            break;
        }
        if let Some(core) = weak.upgrade() {
            let current_owner = core
                .snapshot
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .session_id
                .clone();
            if current_owner != progress_owner {
                progress_owner = current_owner;
                progress = jobs.progress_for(&progress_owner);
            }
        } else {
            break;
        }
        if active.is_none() && deferred.is_empty() {
            let Some(core) = weak.upgrade() else { break };
            let agent = Arc::clone(&core.view.read().unwrap_or_else(|p| p.into_inner()));
            if core.auto_wake && agent.has_notifications() {
                let mode = core.snapshot.read().unwrap_or_else(|p| p.into_inner()).mode;
                next_id += 1;
                active = Some(Active {
                    id: next_id,
                    mode,
                    stream: agent.run_pending(mode),
                    pending: None,
                    stream_ended: false,
                    output: None,
                    terminal: None,
                    turn_started_at: std::time::Instant::now(),
                });
            }
        }
        let abandoned_output = active.as_ref().and_then(|run| run.output.clone());
        let idle = active.is_none();
        tokio::select! {
            biased;
            _ = closed.changed()=>break,
            request = async {if idle && !deferred.is_empty(){deferred.pop_front()}else{commands.recv().await}} => {
                let Some(Request { command, output, accepted }) = request else { break };
                let Some(core) = weak.upgrade() else { break };
                let agent = Arc::clone(&core.view.read().unwrap_or_else(|p| p.into_inner()));
                let busy = active.is_some();
                if busy && matches!(&command,RuntimeCommand::ReplaceResources {..} | RuntimeCommand::ReplaceConnection {..}) {
                    deferred.push_back(Request {command,output,accepted});continue;
                }
                let mut result = Ok(());
                let command = match command {
                    RuntimeCommand::PromptWithImages { text, mode, images } if !busy => {
                        let attached = agent.expand_input(&text).map_err(|error| error.to_string())
                            .and_then(|_| agent.attach_images(images));
                        if let Err(error) = attached {
                            let _ = accepted.send(Err(error));
                            continue;
                        }
                        RuntimeCommand::Prompt { text, mode }
                    }
                    command => command,
                };
                match command {
                    RuntimeCommand::Prompt { text, mode } if !busy => {
                        next_id += 1;
                        let display=text.clone();
                        let stream = agent.run_turn(text, mode);
                        active = Some(Active {
                            id: next_id,
                            mode,
                            stream,
                            pending: None,
                            stream_ended: false,
                            output: output.clone(),
                            terminal: None,
                            turn_started_at: std::time::Instant::now(),
                        });
                        refresh(&core, Some(next_id), Some(mode));
                        let event = publish_with_meta(
                            &core,
                            Some(next_id),
                            mode,
                            AgentEvent::Status("working".into()),
                            Some(display),
                            None,
                        )
                        .await;
                        if let Some(output) = &output {
                            let _ = output.send(event);
                        }
                    }
                    RuntimeCommand::Cancel => agent.cancel_handle().cancel(),
                    RuntimeCommand::PreparedSteer { text } => {
                        result = agent.enqueue_prepared(&text, false).map_err(|e| e.to_string());
                    }
                    RuntimeCommand::PreparedQueue { text } => {
                        result = agent.enqueue_prepared(&text, true).map_err(|e| e.to_string());
                    }
                    RuntimeCommand::CancelTask { id } => {
                        if !agent.cancel_task(&id) {
                            result = Err("task is not active".into());
                        }
                    }
                    RuntimeCommand::AnswerQuestion { request_id, response } => {
                        result = agent.answer_question(&request_id, response);
                    }
                    RuntimeCommand::Clear if !busy => result=agent.clear_checked(),
                    RuntimeCommand::ReplaceResources { resources } if !busy => agent.replace_resources(resources),
                    RuntimeCommand::ReplaceConnection { connection, children } if !busy => {
                        let mut replacement = agent.with_refreshed_backend(connection);
                        if let Some(factory) = children { replacement = replacement.with_child_backend(factory); }
                        *core.view.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(replacement);
                    }
                    RuntimeCommand::Compact if !busy => {
                        let mode = core.snapshot.read().unwrap_or_else(|p| p.into_inner()).mode;
                        if let Some(stream) = agent.start_compact() {
                            next_id += 1;
                            active = Some(Active {
                                id: next_id,
                                mode,
                                stream,
                                pending: None,
                                stream_ended: false,
                                output,
                                terminal: None,
                                turn_started_at: std::time::Instant::now(),
                            });
                        } else {
                            result = Err("session already has an active operation".into());
                        }
                    }
                    _ => result = Err("session already has an active operation".into()),
                }
                refresh(&core, active.as_ref().map(|a| a.id), active.as_ref().map(|a| a.mode));
                let _ = accepted.send(result.map(|()|core.snapshot.read().unwrap_or_else(|p|p.into_inner()).clone()));
            }
            event = progress.recv() => {
                let Some(core) = weak.upgrade() else { break };
                let state = core.snapshot.read().unwrap_or_else(|p| p.into_inner()).clone();
                match event {
                    Ok(event) => {
                        let event = publish(&core, active.as_ref().map(|run|run.id), state.mode, event).await;
                        if let Some(run) = &active && let Some(output) = &run.output { let _ = output.send(event); }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        // Never emit terminal `AgentEvent::Error` here: an active
                        // turn may still be running and must retain its terminal contract.
                        publish(
                            &core,
                            active.as_ref().map(|run| run.id),
                            state.mode,
                            AgentEvent::Status(format!(
                                "background progress lagged ({skipped} events skipped); consult the child session journal"
                            )),
                        )
                        .await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        progress = jobs.progress_for(&state.session_id);
                        progress_owner = state.session_id;
                    }
                }
            }
            _ = job_changes.changed() => {},
            _ = async { match &abandoned_output {
                Some(output) => output.closed().await,
                _ => std::future::pending().await,
            }} => {
                let Some(core) = weak.upgrade() else { break };
                core.view.read().unwrap_or_else(|p| p.into_inner()).cancel_handle().cancel();
                if let Some(run) = active.as_mut() { run.output = None; }
            }
            event = async { match active.as_mut() {
                Some(active) => {
                    if let Some(pending) = active.pending.take() {
                        Some(pending)
                    } else if active.stream_ended {
                        None
                    } else {
                        active.stream.next().await
                    }
                }
                None => std::future::pending().await,
            }} => {
                let Some(core) = weak.upgrade() else { break };
                match event {
                    Some(mut event) => {
                        let Some(run) = active.as_mut() else {
                            continue;
                        };
                        if event.is_terminal() {
                            let completion = matches!(event, AgentEvent::TurnComplete { .. })
                                .then(|| build_completion(&core, run.turn_started_at));
                            run.terminal = Some((event, completion));
                            continue;
                        }
                        coalesce_ready_deltas(run, &mut event);
                        let completion = if matches!(event, AgentEvent::FollowUp { .. }) {
                            let meta = build_completion(&core, run.turn_started_at);
                            run.turn_started_at = std::time::Instant::now();
                            Some(meta)
                        } else {
                            None
                        };
                        let event = publish_with_meta(&core, Some(run.id), run.mode, event, None, completion).await;
                        if let Some(output) = &run.output && output.send(event).is_err() { core.view.read().unwrap_or_else(|p| p.into_inner()).cancel_handle().cancel(); }
                    }
                    None => {
                        let Some(run) = active.take() else {
                            continue;
                        };
                        if let Some((terminal, completion)) = run.terminal {
                            let event = publish_with_meta(&core, Some(run.id), run.mode, terminal, None, completion).await;
                            if let Some(output) = &run.output { let _ = output.send(event); }
                        }
                        refresh(&core, None, None);
                    }
                }
            }
        }
    }
    let running = active.is_some();
    drop(active);
    if let Some(core) = weak.upgrade() {
        refresh(&core, None, None);
        if running && *closed.borrow() {
            core.snapshot
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .stop_reason = Some(solaris_agent::StopReason::Shutdown);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn burst_streaming_deltas_coalesce_and_preserve_following_events() {
        let stream: AgentEventStream = Box::pin(futures::stream::iter(vec![
            AgentEvent::TextDelta("hel".into()),
            AgentEvent::TextDelta("lo ".into()),
            AgentEvent::TextDelta("world".into()),
            AgentEvent::Status("done".into()),
        ]));
        let mut active = Active {
            id: 1,
            mode: solaris_agent::Mode::Default,
            stream,
            pending: None,
            stream_ended: false,
            output: None,
            terminal: None,
            turn_started_at: std::time::Instant::now(),
        };

        let mut first = active.stream.next().await.expect("first delta");
        coalesce_ready_deltas(&mut active, &mut first);
        assert!(matches!(first, AgentEvent::TextDelta(ref text) if text == "hello world"));
        assert!(matches!(
            active.pending,
            Some(AgentEvent::Status(ref status)) if status == "done"
        ));
    }
}
