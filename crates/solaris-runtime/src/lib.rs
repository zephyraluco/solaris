//! Multi-session host for Solaris agents. Commands are serialized per session.
//! Subscribers can recover missed events from the session journal.
mod actor;
mod events;
mod registry;
mod subscription;
pub use registry::Runtime;
pub use solaris_agent::{RuntimeEvent, TurnCompletion};
pub use subscription::RuntimeSubscription;

use futures::StreamExt;
use solaris_agent::{AgentEventStream, SessionJournal};
use std::sync::Arc;

/// Current session state at a published event sequence.
#[derive(Debug, Clone)]
pub struct RuntimeSnapshot {
    pub session_id: String,
    pub sequence: u64,
    pub task_id: Option<u64>,
    pub model: String,
    pub mode: solaris_agent::Mode,
    pub label: String,
    pub provider_id: Option<String>,
    pub capabilities: solaris_types::ModelCapabilities,
    pub contexts: ModeContexts,
    pub active_tasks: Vec<String>,
    pub billing: Option<solaris_agent::UsageTotals>,
    pub stop_reason: Option<solaris_agent::StopReason>,
}

#[derive(Debug, Clone, Copy)]
pub struct ModeContexts {
    pub default: solaris_agent::ContextUsage,
    pub plan: solaris_agent::ContextUsage,
    pub auto: solaris_agent::ContextUsage,
    pub ask: solaris_agent::ContextUsage,
}
impl ModeContexts {
    fn from_agent(agent: &solaris_agent::Agent) -> Self {
        Self {
            default: agent.context_usage(solaris_agent::Mode::Default),
            plan: agent.context_usage(solaris_agent::Mode::Plan),
            auto: agent.context_usage(solaris_agent::Mode::Auto),
            ask: agent.context_usage(solaris_agent::Mode::Ask),
        }
    }
}
impl RuntimeSnapshot {
    pub fn context(&self, mode: solaris_agent::Mode) -> solaris_agent::ContextUsage {
        match mode {
            solaris_agent::Mode::Default => self.contexts.default,
            solaris_agent::Mode::Plan => self.contexts.plan,
            solaris_agent::Mode::Auto => self.contexts.auto,
            solaris_agent::Mode::Ask => self.contexts.ask,
        }
    }
}

pub type RuntimeEventStream = std::pin::Pin<Box<dyn futures::Stream<Item = RuntimeEvent> + Send>>;

pub struct DispatchReceipt {
    ready: tokio::sync::oneshot::Receiver<Result<RuntimeSnapshot, String>>,
}
impl DispatchReceipt {
    pub async fn accepted(self) -> Result<RuntimeSnapshot, String> {
        self.ready
            .await
            .map_err(|_| "session runtime stopped".to_string())?
    }
}

struct Request {
    command: RuntimeCommand,
    output: Option<tokio::sync::mpsc::UnboundedSender<RuntimeEvent>>,
    accepted: tokio::sync::oneshot::Sender<Result<RuntimeSnapshot, String>>,
}
struct Core {
    closed: tokio::sync::watch::Sender<bool>,
    history: std::sync::Mutex<std::collections::VecDeque<RuntimeEvent>>,
    auto_wake: bool,
    view: std::sync::RwLock<Arc<solaris_agent::Agent>>,
    sender: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<Request>>>,
    events: tokio::sync::broadcast::Sender<RuntimeEvent>,
    snapshot: std::sync::RwLock<RuntimeSnapshot>,
}
impl Drop for Core {
    fn drop(&mut self) {
        self.view
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .cancel_handle()
            .cancel();
    }
}

/// One command owner for every interactive and headless session.
#[derive(Clone)]
pub struct SessionRuntime {
    core: Arc<Core>,
}
impl SessionRuntime {
    pub fn new(agent: solaris_agent::Agent) -> Self {
        Self::from_agent(
            Arc::new(agent.with_child_sessions(|child| Arc::new(Self::from_agent(child, false)))),
            true,
        )
    }
    fn from_agent(agent: Arc<solaris_agent::Agent>, auto_wake: bool) -> Self {
        let session_id = agent.session_id();
        let sequence = agent
            .journal()
            .map(|journal| journal.event_sequence())
            .transpose()
            .unwrap_or_else(|error| {
                agent.fail(error);
                None
            })
            .unwrap_or(0);
        let snapshot = RuntimeSnapshot {
            session_id,
            sequence,
            task_id: None,
            model: agent.model().into(),
            mode: solaris_agent::Mode::Default,
            label: agent.label().into(),
            provider_id: agent.provider_id().map(str::to_owned),
            capabilities: agent.capabilities(),
            contexts: ModeContexts::from_agent(&agent),
            active_tasks: agent.active_tasks(),
            billing: agent.usage_totals(),
            stop_reason: agent.stop_reason(),
        };
        Self {
            core: Arc::new(Core {
                closed: tokio::sync::watch::channel(false).0,
                history: Default::default(),
                auto_wake,
                view: std::sync::RwLock::new(agent),
                sender: Default::default(),
                events: tokio::sync::broadcast::channel(1024).0,
                snapshot: std::sync::RwLock::new(snapshot),
            }),
        }
    }
    pub(crate) fn has_id(&self, id: &str) -> bool {
        self.core
            .snapshot
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .session_id
            == id
    }

    fn view(&self) -> Arc<solaris_agent::Agent> {
        Arc::clone(&self.core.view.read().unwrap_or_else(|p| p.into_inner()))
    }
    /// Whether a live request still accepts a reply in this session.
    pub fn is_question_pending(&self, request_id: &str) -> bool {
        self.view().is_question_pending(request_id)
    }
    /// Current live requests; historical events do not recreate pending tools.
    pub fn pending_questions(&self) -> Vec<solaris_agent::QuestionRequest> {
        self.view().pending_questions()
    }
    pub fn snapshot(&self) -> RuntimeSnapshot {
        self.core
            .snapshot
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    /// Inspect the active model context window for `mode` (breakdown, system prompt, and messages).
    pub fn inspect_context(&self, mode: solaris_agent::Mode) -> solaris_agent::ContextInspection {
        self.view().inspect_context(mode)
    }
    /// Subscribe before submitting commands. Lag requires resynchronizing from snapshot().
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<RuntimeEvent> {
        self.core.events.subscribe()
    }
    pub fn shutdown(&self) {
        self.core.closed.send_replace(true);
        self.cancel_handle().cancel();
    }
    fn sender(&self) -> Result<tokio::sync::mpsc::UnboundedSender<Request>, String> {
        if *self.core.closed.borrow() {
            return Err("session runtime stopped".into());
        }
        let mut sender = self.core.sender.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tx) = sender.as_ref() {
            return Ok(tx.clone());
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| "session commands require an async runtime")?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *sender = Some(tx.clone());
        runtime.spawn(actor::serve(Arc::downgrade(&self.core), rx));
        Ok(tx)
    }
    pub fn activate(&self) -> Result<(), String> {
        self.sender().map(|_| ())
    }
    fn send(&self, request: Request) -> Result<(), String> {
        self.sender()?
            .send(request)
            .map_err(|_| "session runtime stopped".into())
    }
    /// Submit an application-owned operation. Lifetime is independent of observers;
    /// use Cancel explicitly. The receipt contains no duplicate event stream.
    pub fn dispatch(&self, command: RuntimeCommand) -> Result<DispatchReceipt, String> {
        let (accepted, ready) = tokio::sync::oneshot::channel();
        self.send(Request {
            command,
            output: None,
            accepted,
        })?;
        Ok(DispatchReceipt { ready })
    }

    pub async fn execute(&self, command: RuntimeCommand) -> Result<RuntimeEventStream, String> {
        let (output, rx) = tokio::sync::mpsc::unbounded_channel();
        let (accepted, ready) = tokio::sync::oneshot::channel();
        self.send(Request {
            command,
            output: Some(output),
            accepted,
        })?;
        ready
            .await
            .map_err(|_| "session runtime stopped".to_string())??;
        Ok(Box::pin(futures::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|event| (event, rx))
        })))
    }
    fn idle(
        &self,
        operation: impl FnOnce(&solaris_agent::Agent) -> Result<(), String>,
    ) -> Result<(), String> {
        let sender = self.core.sender.lock().unwrap_or_else(|p| p.into_inner());
        if sender.is_some() {
            return Err("use a runtime command after session startup".into());
        }
        operation(&self.view())?;
        events::refresh(&self.core, None, None);
        Ok(())
    }
    /// Attach a journal before the session starts.
    pub fn attach_journal(
        &self,
        journal: Arc<SessionJournal>,
    ) -> Result<(), solaris_agent::StoreError> {
        self.idle(|agent| agent.attach_journal(journal).map_err(|e| e.to_string()))
            .map_err(solaris_agent::StoreError::Invalid)
    }
    pub fn attach_image(&self, image: solaris_backend::InlineImage) -> Result<(), String> {
        self.idle(|agent| agent.attach_image(image))
    }
    pub fn journal(&self) -> Option<Arc<SessionJournal>> {
        self.view().journal()
    }

    pub fn conversation_len(&self) -> usize {
        self.view().conversation_len()
    }
    pub fn prompt_context(&self) -> solaris_agent::PromptContext {
        self.view().prompt_context()
    }
    pub fn expand_input(&self, text: &str) -> Result<String, solaris_agent::InputError> {
        self.view().expand_input(text)
    }
    pub fn cancel_handle(&self) -> solaris_agent::Cancel {
        self.view().cancel_handle()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn steering_pending(&self) -> bool {
        self.view().steering_handle().has_pending()
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub fn follow_up_pending(&self) -> bool {
        self.view().follow_up_handle().has_pending()
    }
}
#[derive(Clone)]
/// A serialized operation submitted to a session.
pub enum RuntimeCommand {
    AnswerQuestion {
        request_id: String,
        response: solaris_agent::QuestionResponse,
    },
    Prompt {
        text: String,
        mode: solaris_agent::Mode,
    },
    PromptWithImages {
        text: String,
        mode: solaris_agent::Mode,
        images: Vec<solaris_backend::InlineImage>,
    },
    Cancel,
    Clear,
    Compact,
    PreparedSteer {
        text: String,
    },
    PreparedQueue {
        text: String,
    },
    CancelTask {
        id: String,
    },
    ReplaceResources {
        resources: solaris_agent::ResourceSnapshot,
    },
    ReplaceConnection {
        connection: solaris_agent::ConnectionConfig,
        children: Option<solaris_agent::ChildBackendFactory>,
    },
}

#[async_trait::async_trait]
impl solaris_agent::ChildSession for SessionRuntime {
    async fn prompt(
        &self,
        text: String,
        mode: solaris_agent::Mode,
    ) -> Result<AgentEventStream, String> {
        let events = self.execute(RuntimeCommand::Prompt { text, mode }).await?;
        Ok(Box::pin(events.map(|event| event.event)))
    }
}

#[cfg(test)]
mod tests;
