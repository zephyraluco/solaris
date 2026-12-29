use super::events::publish;
use solaris_agent::AgentEvent;

use super::*;
use solaris_agent::test_support::messages::MessageFixture;
struct Connector;
#[async_trait::async_trait]
impl solaris_agent::ModelConnector for Connector {
    async fn model_client(
        self: Arc<Self>,
    ) -> Result<solaris_agent::ModelClient, solaris_agent::BackendError> {
        Ok(solaris_agent::test_support::client(
            Default::default(),
            |request| async move {
                if request
                    .history
                    .last()
                    .is_some_and(|message| message.text() == "wait")
                {
                    Ok(Box::pin(futures::stream::pending()) as AgentEventStream)
                } else {
                    Ok(Box::pin(futures::stream::iter([
                        AgentEvent::TextDelta("answer".into()),
                        AgentEvent::TurnComplete {
                            usage: solaris_agent::Usage::new(10, 1),
                            cost_usd: 0.0,
                        },
                    ])) as AgentEventStream)
                }
            },
        ))
    }
}
fn fixture_agent() -> solaris_agent::Agent {
    solaris_agent::Agent::new(
        solaris_agent::ConnectionConfig {
            backend: Arc::new(Connector),
            model: "fixture".into(),
            provider_id: None,
            fallback_context_window: 128_000,
            instructions: None,
        },
        Arc::new(solaris_agent::ToolRegistry::with_tools(Vec::new())),
        solaris_agent::AgentOptions::default().with_subagents(false),
    )
}
fn runtime() -> SessionRuntime {
    SessionRuntime::new(fixture_agent())
}

#[test]
fn journal_attachment_changes_the_visible_id_and_close_releases_the_lease() {
    let dir = tempfile::tempdir().unwrap();
    let store = solaris_agent::SessionStore::open(&dir.path().join("sessions.sqlite")).unwrap();
    let owner = Runtime::default();
    let session = owner.open(fixture_agent()).unwrap();
    let original = session.snapshot().session_id;
    assert!(owner.session(&original).is_some());
    let journal = store.create(dir.path(), "fixture", None).unwrap();
    let id = journal.id().to_owned();
    session.attach_journal(journal).unwrap();
    assert!(owner.session(&original).is_none());
    assert!(owner.session(&id).is_some());
    drop(session);
    assert!(owner.close(&id));
    assert!(!owner.close(&id));
    assert!(store.resume(&id).is_ok());
}

async fn collect(stream: RuntimeEventStream) -> Vec<RuntimeEvent> {
    tokio::time::timeout(std::time::Duration::from_secs(3), stream.collect())
        .await
        .unwrap()
}
#[tokio::test]
async fn stopping_a_session_wakes_subscribers_and_refuses_new_commands() {
    let session = runtime();
    let mut events = session.subscribe_from(0);
    session.shutdown();
    assert!(
        session
            .dispatch(RuntimeCommand::Prompt {
                text: "no".into(),
                mode: solaris_agent::Mode::Default
            })
            .is_err()
    );
    assert!(events.next().await.unwrap_err().contains("stopped"));
}
#[tokio::test]
async fn resource_replacement_waits_for_the_execution_boundary_before_acknowledging() {
    let session = runtime();
    session
        .dispatch(RuntimeCommand::Prompt {
            text: "wait".into(),
            mode: solaris_agent::Mode::Default,
        })
        .unwrap()
        .accepted()
        .await
        .unwrap();
    let receipt = session
        .dispatch(RuntimeCommand::ReplaceResources {
            resources: solaris_agent::ResourceSnapshot::default(),
        })
        .unwrap();
    let accepted = receipt.accepted();
    tokio::pin!(accepted);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), &mut accepted)
            .await
            .is_err()
    );
    session
        .dispatch(RuntimeCommand::Cancel)
        .unwrap()
        .accepted()
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), accepted)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn detached_dispatch_outlives_subscribers_and_cancels_only_explicitly() {
    let runtime = runtime();
    let observer = runtime.subscribe();
    let accepted = runtime
        .dispatch(RuntimeCommand::Prompt {
            text: "wait".into(),
            mode: solaris_agent::Mode::Default,
        })
        .unwrap()
        .accepted()
        .await
        .unwrap();
    assert!(accepted.task_id.is_some());
    drop(observer);
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(runtime.snapshot().task_id.is_some());
    let mut observer = runtime.subscribe_from(runtime.snapshot().sequence);
    runtime
        .dispatch(RuntimeCommand::Cancel)
        .unwrap()
        .accepted()
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if matches!(observer.next().await.unwrap().event, AgentEvent::Error(_)) {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(runtime.snapshot().task_id.is_none());
}

#[tokio::test]
async fn lagging_durable_subscription_replays_pages_without_gaps_or_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let store = solaris_agent::SessionStore::open(&dir.path().join("sessions.sqlite")).unwrap();
    let journal = store.create(dir.path(), "fixture", None).unwrap();
    let runtime = runtime();
    runtime.attach_journal(journal.clone()).unwrap();
    let mut observer = runtime.subscribe_from(0);
    for index in 0..1500 {
        publish(
            &runtime.core,
            Some(8),
            solaris_agent::Mode::Default,
            AgentEvent::TextDelta(index.to_string()),
        )
        .await;
    }
    for sequence in 1..=1500 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), observer.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.sequence, Some(sequence));
        assert_eq!(event.task_id, Some(8));
    }
    let (records, sequence) = journal.history().unwrap();
    assert_eq!(sequence, 1500);
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record, solaris_agent::SessionRecord::RuntimeEvent { .. }))
            .count(),
        1500
    );
}

#[tokio::test]
async fn late_durable_subscription_pages_past_1024_events_on_idle_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = solaris_agent::SessionStore::open(&dir.path().join("sessions.sqlite")).unwrap();
    let journal = store.create(dir.path(), "fixture", None).unwrap();
    let runtime = runtime();
    runtime.attach_journal(journal).unwrap();
    for index in 0..1500 {
        publish(
            &runtime.core,
            Some(9),
            solaris_agent::Mode::Default,
            AgentEvent::TextDelta(index.to_string()),
        )
        .await;
    }
    // Subscribing after all 1500 events have already landed must still page
    // through the entire history without blocking at the 1024-row page limit.
    let mut observer = runtime.subscribe_from(0);
    for sequence in 1..=1500 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), observer.next())
            .await
            .expect("late subscription stalled past page boundary")
            .unwrap();
        assert_eq!(event.sequence, Some(sequence));
    }
}

#[tokio::test]
async fn expired_ephemeral_history_requires_explicit_resynchronization() {
    let runtime = runtime();
    for _ in 0..1100 {
        publish(
            &runtime.core,
            None,
            solaris_agent::Mode::Default,
            AgentEvent::Status("status".into()),
        )
        .await;
    }
    assert!(
        runtime
            .replay_after(0)
            .await
            .unwrap_err()
            .contains("reload")
    );
}

#[tokio::test]
async fn forked_event_history_preserves_waterline_and_rebinds_session_identity() {
    let dir = tempfile::tempdir().unwrap();
    let store = solaris_agent::SessionStore::open(&dir.path().join("sessions.sqlite")).unwrap();
    let journal = store.create(dir.path(), "fixture", None).unwrap();
    let source = runtime();
    source.attach_journal(journal.clone()).unwrap();
    publish(
        &source.core,
        Some(1),
        solaris_agent::Mode::Default,
        AgentEvent::TextDelta("saved".into()),
    )
    .await;
    let fork = journal.fork(dir.path(), "fixture").unwrap();
    assert_eq!(fork.history().unwrap().1, 1);
    let branch = runtime();
    branch.attach_journal(fork.clone()).unwrap();
    let events = collect(
        branch
            .execute(RuntimeCommand::Prompt {
                text: "next".into(),
                mode: solaris_agent::Mode::Default,
            })
            .await
            .unwrap(),
    )
    .await;
    assert!(events.iter().all(|event| event.sequence.unwrap() > 1));
    assert!(
        events
            .iter()
            .filter_map(|event| event.task_id)
            .all(|id| id > 1)
    );
    assert!(
        fork.events_after(0)
            .unwrap()
            .iter()
            .all(|event| event.session_id == fork.id())
    );
}

#[tokio::test]
async fn cancellation_keeps_controls_responsive_and_cannot_poison_the_next_task() {
    let runtime = runtime();
    let running = runtime
        .execute(RuntimeCommand::Prompt {
            text: "wait".into(),
            mode: solaris_agent::Mode::Default,
        })
        .await
        .unwrap();
    assert!(runtime.execute(RuntimeCommand::Clear).await.is_err());
    assert!(
        runtime
            .execute(RuntimeCommand::Prompt {
                text: "other".into(),
                mode: solaris_agent::Mode::Default
            })
            .await
            .is_err()
    );
    drop(runtime.execute(RuntimeCommand::Cancel).await.unwrap());
    let cancelled = collect(running).await;
    assert!(
        matches!(&cancelled.last().unwrap().event, AgentEvent::Error(error) if error.contains("cancelled"))
    );
    let first_id = cancelled.last().unwrap().task_id;
    let next = collect(
        runtime
            .execute(RuntimeCommand::Prompt {
                text: "next".into(),
                mode: solaris_agent::Mode::Default,
            })
            .await
            .unwrap(),
    )
    .await;
    assert!(matches!(
        next.last().unwrap().event,
        AgentEvent::TurnComplete { .. }
    ));
    assert_ne!(first_id, next.last().unwrap().task_id);
    assert!(runtime.snapshot().task_id.is_none());
}
#[tokio::test]
async fn all_clients_share_session_identity_sequence_and_billing_snapshots() {
    let runtime = runtime();
    let mut subscriber = runtime.subscribe();
    let first = collect(
        runtime
            .execute(RuntimeCommand::Prompt {
                text: "one".into(),
                mode: solaris_agent::Mode::Default,
            })
            .await
            .unwrap(),
    )
    .await;
    let second = collect(
        runtime
            .execute(RuntimeCommand::Prompt {
                text: "two".into(),
                mode: solaris_agent::Mode::Default,
            })
            .await
            .unwrap(),
    )
    .await;
    let mut previous = 0;
    for expected in first.iter().chain(&second) {
        let observed = subscriber.recv().await.unwrap();
        assert_eq!(observed.session_id, runtime.snapshot().session_id);
        assert_eq!(observed.sequence, expected.sequence);
        assert_eq!(observed.sequence, Some(previous + 1));
        previous = observed.sequence.unwrap();
    }
    assert_eq!(runtime.snapshot().sequence, previous);
    assert_eq!(runtime.snapshot().billing.unwrap().usage.total(), 22);
    collect(runtime.execute(RuntimeCommand::Clear).await.unwrap()).await;
    assert_eq!(runtime.conversation_len(), 0);
    assert_eq!(runtime.snapshot().billing.unwrap().usage.total(), 0);
}
#[tokio::test]
async fn dropping_the_command_stream_cancels_a_stalled_task() {
    let runtime = runtime();
    let stream = runtime
        .execute(RuntimeCommand::Prompt {
            text: "wait".into(),
            mode: solaris_agent::Mode::Default,
        })
        .await
        .unwrap();
    drop(stream);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while runtime.snapshot().task_id.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let next = collect(
        runtime
            .execute(RuntimeCommand::Prompt {
                text: "next".into(),
                mode: solaris_agent::Mode::Default,
            })
            .await
            .unwrap(),
    )
    .await;
    assert!(matches!(
        next.last().unwrap().event,
        AgentEvent::TurnComplete { .. }
    ));
}
#[tokio::test]
async fn event_sequence_continues_after_reopening_a_persistent_session() {
    let directory = tempfile::tempdir().unwrap();
    let store =
        solaris_agent::SessionStore::open(&directory.path().join("sessions.sqlite")).unwrap();
    let journal = store.create(directory.path(), "fixture", None).unwrap();
    let id = journal.id().to_owned();
    let first = runtime();
    first.attach_journal(journal).unwrap();
    let events = collect(
        first
            .execute(RuntimeCommand::Prompt {
                text: "first".into(),
                mode: solaris_agent::Mode::Plan,
            })
            .await
            .unwrap(),
    )
    .await;
    let sequence = events.last().unwrap().sequence.unwrap();
    assert_eq!(first.snapshot().mode, solaris_agent::Mode::Plan);
    drop(first);
    let second = runtime();
    second.attach_journal(store.resume(&id).unwrap()).unwrap();
    assert_eq!(second.snapshot().sequence, sequence);
    let events = collect(
        second
            .execute(RuntimeCommand::Prompt {
                text: "second".into(),
                mode: solaris_agent::Mode::Default,
            })
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(events[0].sequence, Some(sequence + 1));
    assert_eq!(events[0].session_id, id);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_command_updates_the_snapshot_before_acknowledging() {
    let runtime = runtime();
    for index in 0..16 {
        let model = format!("model-{index}");
        let provider = format!("provider-{index}");
        let window = 32_000 + index;
        let _events = runtime
            .execute(RuntimeCommand::ReplaceConnection {
                connection: solaris_agent::ConnectionConfig {
                    backend: Arc::new(Connector),
                    model: model.clone(),
                    provider_id: Some(provider.clone()),
                    fallback_context_window: window,
                    instructions: None,
                },
                children: None,
            })
            .await
            .unwrap();
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.model, model);
        assert_eq!(snapshot.provider_id.as_deref(), Some(provider.as_str()));
        assert_eq!(
            snapshot.context(solaris_agent::Mode::Default).window,
            window
        );
        assert_eq!(snapshot.context(solaris_agent::Mode::Plan).window, window);
        assert!(snapshot.task_id.is_none());
    }
}
#[tokio::test]
async fn manual_compaction_preserves_the_session_mode_in_the_snapshot() {
    let runtime = runtime();
    collect(
        runtime
            .execute(RuntimeCommand::Prompt {
                text: "question".into(),
                mode: solaris_agent::Mode::Plan,
            })
            .await
            .unwrap(),
    )
    .await;
    collect(runtime.execute(RuntimeCommand::Compact).await.unwrap()).await;
    let snapshot = runtime.snapshot();
    assert_eq!(snapshot.mode, solaris_agent::Mode::Plan);
    assert!(snapshot.task_id.is_none());
    assert_eq!(snapshot.context(solaris_agent::Mode::Plan).window, 128_000);
}
