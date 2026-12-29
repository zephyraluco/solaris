//! ACP v1 transport over the application session runtime.

use agent_client_protocol::v1::schema::*;
use agent_client_protocol::{Error, v1::ConnectionTo};
use futures::StreamExt;
use solaris_agent::{
    AgentEvent, Approval, ApprovalRequest, ChildBackendFactory, Mode, SessionAllowRule,
    SessionApprover, SessionRecord,
};
use solaris_runtime::{Runtime, RuntimeCommand, SessionRuntime};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, mpsc};

use super::{input, questions};
use crate::{PreparedSession, SessionFactory};

pub(super) struct Server<F> {
    pub(super) factory: F,
    pub(super) mcp: solaris_mcp::McpConfig,
    pub(super) runtime: Runtime,
    pub(super) sessions: Mutex<HashMap<String, Arc<Session>>>,
    pub(super) forms: std::sync::atomic::AtomicBool,
}

pub(super) struct Session {
    cwd: PathBuf,
    _guard: Box<dyn Send + Sync>,
    pub(super) runtime: SessionRuntime,
    config: Mutex<Config>,
    pub(super) operation: Arc<Mutex<()>>,
    pub(super) forms: bool,
}

struct Config {
    mode: Mode,
    model: String,
    models: Vec<(String, String)>,
    resolve: ChildBackendFactory,
}

impl Config {
    fn options(&self) -> Vec<SessionConfigOption> {
        let mut options = vec![
            SessionConfigOption::select(
                "mode",
                "Mode",
                self.mode.id(),
                vec![
                    SessionConfigSelectOption::new("default", "Default"),
                    SessionConfigSelectOption::new("plan", "Plan"),
                    SessionConfigSelectOption::new("auto", "Auto"),
                    SessionConfigSelectOption::new("ask", "Ask"),
                ],
            )
            .category(SessionConfigOptionCategory::Mode),
        ];
        if !self.model.is_empty() {
            options.push(
                SessionConfigOption::select(
                    "model",
                    "Model",
                    self.model.clone(),
                    self.models
                        .iter()
                        .map(|(id, name)| SessionConfigSelectOption::new(id.clone(), name.clone()))
                        .collect::<Vec<_>>(),
                )
                .category(SessionConfigOptionCategory::Model),
            );
        }
        options
    }
}

pub(super) fn invalid(message: impl ToString) -> Error {
    Error::invalid_params().data(message.to_string())
}

pub(super) fn failure(message: impl ToString) -> Error {
    Error::internal_error().data(message.to_string())
}

pub(super) type ClientConnection = ConnectionTo<agent_client_protocol::Client>;

impl<F: SessionFactory> Server<F> {
    pub(super) async fn session(&self, id: &SessionId) -> Result<Arc<Session>, Error> {
        self.sessions
            .lock()
            .await
            .get(id.0.as_ref())
            .cloned()
            .ok_or_else(|| invalid("unknown Solaris session"))
    }

    pub(super) async fn open(
        &self,
        cwd: &Path,
        resume: Option<&SessionId>,
        mcp_servers: Vec<McpServer>,
        connection: &ClientConnection,
    ) -> Result<(SessionId, Vec<SessionConfigOption>), Error> {
        if !cwd.is_absolute() {
            return Err(invalid("cwd must be absolute"));
        }
        let cwd = cwd.canonicalize().map_err(invalid)?;
        if !cwd.is_dir() {
            return Err(invalid("cwd must be a directory"));
        }
        // Release the registry lock before replaying history or awaiting config.
        let existing = match resume {
            Some(id) => self.sessions.lock().await.get(id.0.as_ref()).cloned(),
            None => None,
        };
        if let (Some(id), Some(existing)) = (resume, existing) {
            if existing.cwd != cwd {
                return Err(invalid("session not found in this directory"));
            }
            let history = existing
                .runtime
                .journal()
                .map(|journal| journal.history())
                .transpose()
                .map_err(failure)?
                .map_or_else(Vec::new, |(records, _)| records);
            replay(connection, id, history)?;
            let options = existing.config.lock().await.options();
            return Ok((id.clone(), options));
        }

        let mcp = input::merge_mcp(self.mcp.clone(), mcp_servers)?;
        let PreparedSession {
            agent,
            journal,
            history,
            mode,
            model,
            models,
            resolve,
            approvals: approval_rx,
            session_approver,
            guard,
        } = self
            .factory
            .open(&cwd, resume.map(|id| id.0.as_ref()), mcp)
            .await
            .map_err(failure)?
            .ok_or_else(|| invalid("session not found in this directory"))?;
        let id = SessionId::new(journal.id());
        let config = Config {
            mode,
            model,
            models,
            resolve,
        };
        let config_options = config.options();
        agent.attach_journal(journal).map_err(failure)?;
        let session = Arc::new(Session {
            cwd,
            _guard: guard,
            runtime: self.runtime.open(agent).map_err(failure)?,
            config: Mutex::new(config),
            operation: Arc::default(),
            forms: self.forms.load(std::sync::atomic::Ordering::Relaxed),
        });

        let approval_connection = connection.clone();
        let approval_session = Arc::downgrade(&session);
        let approval_id = id.clone();
        let start = replay(connection, &id, history).and_then(|()| {
            connection.spawn(async move {
                approve_calls(
                    approval_connection,
                    approval_id,
                    approval_session,
                    approval_rx,
                    session_approver,
                )
                .await;
                Ok(())
            })
        });
        if let Err(error) = start {
            self.runtime.close(id.0.as_ref());
            return Err(error);
        }
        self.sessions.lock().await.insert(id.0.to_string(), session);
        Ok((id, config_options))
    }
}

async fn approve_calls(
    connection: ClientConnection,
    id: SessionId,
    session: std::sync::Weak<Session>,
    mut requests: mpsc::UnboundedReceiver<ApprovalRequest>,
    session_approver: Option<Arc<SessionApprover>>,
) {
    loop {
        let request = tokio::select! {
            _ = connection.incoming_closed() => return,
            request = requests.recv() => request,
        };
        let Some(ApprovalRequest { call, mut reply }) = request else {
            return;
        };
        if reply.is_closed() {
            continue;
        }
        // The session owns the approval sender. The receiver must not keep
        // that sender alive while waiting for the next approval.
        let Some(active) = session.upgrade() else {
            return;
        };
        // Every request arriving here has already been gated by `PolicyApprover`
        // for the active mode (`Default` confirms mutations, `Ask` confirms all,
        // `Auto` only reaches here on explicit `Ask` rules, `Plan` never does).
        if session_approver
            .as_ref()
            .is_some_and(|approver| approver.matches(&call))
        {
            let _ = reply.send(Approval::Approved);
            continue;
        }
        let rule = SessionAllowRule::for_call(&call);
        let scope_label = rule.label();
        let request = RequestPermissionRequest::new(
            id.clone(),
            ToolCallUpdate::new(
                call_id(active.runtime.snapshot().task_id, &call.id),
                ToolCallUpdateFields::new()
                    .title(call.name.clone())
                    .raw_input(call.input.clone()),
            ),
            vec![
                PermissionOption::new("allow", "Allow once", PermissionOptionKind::AllowOnce),
                PermissionOption::new(
                    "allow_always",
                    format!("Always allow {scope_label} (session)"),
                    PermissionOptionKind::AllowAlways,
                ),
                PermissionOption::new("reject", "Reject", PermissionOptionKind::RejectOnce),
            ],
        );
        drop(active);
        let response = tokio::select! {
            _ = connection.incoming_closed() => return,
            _ = reply.closed() => continue,
            response = connection.send_request(request).block_task() => response,
        };
        let selected = match response {
            Ok(response) => match response.outcome {
                RequestPermissionOutcome::Selected(outcome) => Some(outcome.option_id.0),
                _ => None,
            },
            Err(_) => None,
        };
        let approval = match selected.as_deref() {
            Some("allow") => Approval::Approved,
            Some("allow_always") => {
                if let Some(approver) = &session_approver {
                    approver.allow(rule);
                }
                Approval::Approved
            }
            _ => Approval::Denied,
        };
        let _ = reply.send(approval);
    }
}

pub(super) fn call_id(run: Option<u64>, id: &str) -> ToolCallId {
    ToolCallId::new(match run {
        Some(run) => format!("{run}:{id}"),
        None => id.to_owned(),
    })
}

fn notify(
    connection: &ClientConnection,
    id: &SessionId,
    update: SessionUpdate,
) -> Result<(), Error> {
    connection.send_notification(SessionNotification::new(id.clone(), update))
}

fn emit(
    connection: &ClientConnection,
    id: &SessionId,
    run: Option<u64>,
    event: AgentEvent,
) -> Result<(), Error> {
    let update = match event {
        AgentEvent::TextDelta(text) => {
            SessionUpdate::AgentMessageChunk(ContentChunk::new(text.into()))
        }
        AgentEvent::ThinkingDelta(text) => {
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(text.into()))
        }
        AgentEvent::ToolCall(call) => SessionUpdate::ToolCall(
            ToolCall::new(call_id(run, &call.id), call.name)
                .raw_input(call.input)
                .status(ToolCallStatus::InProgress),
        ),
        AgentEvent::ToolResult { result, .. } => {
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                call_id(run, &result.id),
                ToolCallUpdateFields::new()
                    .status(if result.is_error {
                        ToolCallStatus::Failed
                    } else {
                        ToolCallStatus::Completed
                    })
                    .content(vec![ToolCallContent::Content(Content::new(result.output))]),
            ))
        }
        AgentEvent::FollowUp { prompt } | AgentEvent::Steered { text: prompt } => {
            SessionUpdate::UserMessageChunk(ContentChunk::new(prompt.into()))
        }
        _ => return Ok(()),
    };
    notify(connection, id, update)
}

fn replay(
    connection: &ClientConnection,
    id: &SessionId,
    mut history: Vec<SessionRecord>,
) -> Result<(), Error> {
    if let Some(cleared) = history
        .iter()
        .rposition(|record| matches!(record, SessionRecord::Cleared))
    {
        history.drain(..=cleared);
    }
    // A durable Runtime prompt follows the expanded legacy Prompt record.
    // Defer the legacy text until the next display event so it is emitted once.
    let mut legacy_prompt = None;
    let mut user_index = 0;
    let mut user_message = |text: String| {
        user_index += 1;
        notify(
            connection,
            id,
            SessionUpdate::UserMessageChunk(
                ContentChunk::new(text.into())
                    .message_id(MessageId::new(format!("user:{user_index}"))),
            ),
        )
    };
    for record in history {
        let (run, event, prompt) = match record {
            SessionRecord::RuntimeEvent { envelope } => {
                (envelope.task_id, envelope.event, envelope.prompt)
            }
            SessionRecord::Event { event } => (None, event, None),
            SessionRecord::Prompt { text } => {
                if let Some(previous) = legacy_prompt.replace(text) {
                    user_message(previous)?;
                }
                continue;
            }
            _ => continue,
        };
        let pending = legacy_prompt.take();
        if let Some(text) = prompt.or(pending) {
            user_message(text)?;
        }
        match event {
            AgentEvent::FollowUp { prompt } | AgentEvent::Steered { text: prompt } => {
                user_message(prompt)?
            }
            event => emit(connection, id, run, event)?,
        }
    }
    if let Some(text) = legacy_prompt {
        user_message(text)?;
    }
    Ok(())
}

pub(super) async fn start_prompt(
    session: &Session,
    request: PromptRequest,
) -> Result<solaris_runtime::RuntimeEventStream, Error> {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for part in request.prompt {
        match part {
            ContentBlock::Text(part) => text.push(part.text),
            ContentBlock::Image(image) => {
                if images.len() == 8 {
                    return Err(invalid("at most eight images per prompt"));
                }
                images.push(input::image(image)?);
            }
            _ => return Err(invalid("Solaris ACP accepts text and image prompts")),
        }
    }
    let text = text.join("\n");
    if text.trim().is_empty() && images.is_empty() {
        return Err(invalid("prompt is empty"));
    }
    let text = if text.trim().is_empty() {
        "See the attached image.".into()
    } else {
        text
    };
    let mode = session.config.lock().await.mode;
    let command = if images.is_empty() {
        RuntimeCommand::Prompt { text, mode }
    } else {
        RuntimeCommand::PromptWithImages { text, mode, images }
    };
    session.runtime.execute(command).await.map_err(failure)
}

pub(super) async fn finish_prompt(
    session: &Session,
    id: &SessionId,
    connection: &ClientConnection,
    mut events: solaris_runtime::RuntimeEventStream,
) -> Result<PromptResponse, Error> {
    let mut terminal = None;
    let mut truncated = false;
    loop {
        let event = tokio::select! {
            _ = connection.incoming_closed() => {
                session.runtime.cancel_handle().cancel();
                return Ok(PromptResponse::new(StopReason::Cancelled));
            }
            event = events.next() => event,
        };
        let Some(event) = event else {
            break;
        };
        match &event.event {
            AgentEvent::TurnComplete { .. } => {
                terminal = Some(Ok(if truncated {
                    StopReason::MaxTokens
                } else {
                    StopReason::EndTurn
                }))
            }
            AgentEvent::Error(error) => terminal = Some(Err(failure(error))),
            AgentEvent::OutputTruncated => truncated = true,
            AgentEvent::QuestionRequested(question) => {
                let question = question.clone();
                let client = connection.clone();
                let runtime = session.runtime.clone();
                let id = id.clone();
                let forms = session.forms;
                let run = event.task_id;
                connection.spawn(async move {
                    questions::answer(client, runtime, id, run, question, forms).await;
                    Ok(())
                })?;
            }
            _ => {}
        }
        emit(connection, id, event.task_id, event.event)?;
    }
    match session.runtime.snapshot().stop_reason {
        Some(solaris_agent::StopReason::UserCancelled) => {
            return Ok(PromptResponse::new(StopReason::Cancelled));
        }
        Some(solaris_agent::StopReason::StepLimit) => {
            return Ok(PromptResponse::new(StopReason::MaxTurnRequests));
        }
        _ => {}
    }
    terminal
        .unwrap_or_else(|| Err(failure("execution ended without a terminal event")))
        .map(PromptResponse::new)
}

pub(super) async fn configure(
    session: Arc<Session>,
    request: SetSessionConfigOptionRequest,
) -> Result<SetSessionConfigOptionResponse, Error> {
    let _operation = session
        .operation
        .try_lock()
        .map_err(|_| invalid("session is busy"))?;
    let mut config = session.config.lock().await;
    let SessionConfigOptionValue::ValueId { value } = request.value else {
        return Err(invalid("configuration requires a selection"));
    };
    match request.config_id.0.as_ref() {
        "mode" => {
            config.mode = Mode::parse(value.0.as_ref()).ok_or_else(|| invalid("unknown mode"))?;
        }
        "model" if config.models.iter().any(|(id, _)| id == value.0.as_ref()) => {
            if session.runtime.snapshot().task_id.is_some() {
                return Err(invalid("session is busy"));
            }
            let choice = (config.resolve)(value.0.as_ref()).map_err(failure)?;
            let model = choice.model.clone();
            session
                .runtime
                .dispatch(RuntimeCommand::ReplaceConnection {
                    connection: choice,
                    children: Some(config.resolve.clone()),
                })
                .map_err(failure)?
                .accepted()
                .await
                .map_err(failure)?;
            config.model = model;
        }
        _ => return Err(invalid("unknown configuration option or value")),
    }
    Ok(SetSessionConfigOptionResponse::new(config.options()))
}
