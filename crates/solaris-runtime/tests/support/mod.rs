#![allow(dead_code)]
use futures::StreamExt;
pub use solaris_agent::test_support::*;
pub async fn run_turn(
    session: &solaris_runtime::SessionRuntime,
    text: &str,
    mode: solaris_agent::Mode,
) -> solaris_agent::AgentEventStream {
    Box::pin(
        session
            .execute(solaris_runtime::RuntimeCommand::Prompt {
                text: text.into(),
                mode,
            })
            .await
            .unwrap()
            .map(|event| event.event),
    )
}

pub async fn compact(session: &solaris_runtime::SessionRuntime) -> Option<usize> {
    let mut stream = session
        .execute(solaris_runtime::RuntimeCommand::Compact)
        .await
        .unwrap();
    let mut compacted = None;
    while let Some(event) = stream.next().await {
        if let solaris_agent::AgentEvent::Compacted { dropped } = event.event {
            compacted = Some(dropped);
        }
    }
    compacted
}
