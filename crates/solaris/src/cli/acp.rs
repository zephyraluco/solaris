use anyhow::Result;
use solaris::application::{
    execution::with_approval,
    history::{ConnectionOverrides, find_session},
    session::{SessionTarget, build_agent, child_backend, open_journal},
};
use solaris_acp::{PreparedSession, SessionFactory};
use solaris_agent::{
    AgentOptions, ChannelApprover, ExecutionSettings, Mode, ResourcePaths, SessionApprover,
    SessionStore, ToolRegistry, ToolSelection,
};
use solaris_provider::{AuthStore, BackendOptions};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::mpsc;

use super::{Args, Startup, sessions};
use crate::session_mcp::SessionMcp;

pub(super) fn serve_acp(
    startup: Startup,
    args: &Args,
    execution: ExecutionSettings,
    ask_approval: bool,
) -> Result<()> {
    let store = sessions::acp_store(&startup)?;
    let mcp = startup.mcp_config(args)?;
    let Startup {
        resource_paths,
        registry,
        tools,
        auth,
        auth_path,
        backend_options,
        config,
        ..
    } = startup;
    tokio::runtime::Runtime::new()?.block_on(solaris_acp::serve(
        mcp,
        Settings {
            store,
            resources: resource_paths,
            registry,
            selection: tools,
            execution,
            auth,
            auth_path,
            backend_options,
            model: config.model,
            mode: config.mode,
            overrides: args.connection_overrides(),
            confirm_tools: ask_approval,
        },
    ))
}

struct Settings {
    store: Arc<SessionStore>,
    resources: ResourcePaths,
    registry: ToolRegistry,
    selection: ToolSelection,
    execution: ExecutionSettings,
    auth: AuthStore,
    auth_path: Option<PathBuf>,
    backend_options: BackendOptions,
    model: String,
    mode: Mode,
    overrides: ConnectionOverrides,
    confirm_tools: bool,
}

impl SessionFactory for Settings {
    async fn open(
        &self,
        cwd: &Path,
        resume: Option<&str>,
        mcp_config: solaris_mcp::McpConfig,
    ) -> Result<Option<PreparedSession>> {
        let mut auth = self.auth.clone();
        let mut model = self.model.clone();
        let journal = if let Some(id) = resume {
            let Some(info) = find_session(&self.store, cwd, id)? else {
                return Ok(None);
            };
            self.overrides.restore(info, &mut model, &mut auth);
            Some(open_journal(
                &self.store,
                cwd,
                &model,
                SessionTarget::Resume(id),
                None,
            )?)
        } else {
            None
        };
        let factory = Arc::new(solaris_provider::refreshing_backend_factory(
            auth,
            self.auth_path.clone(),
            self.backend_options.clone(),
        ));
        let choice = factory(&model);
        let mut models = choice
            .provider_id
            .as_deref()
            .map_or_else(Vec::new, |id| self.backend_options.configuration.models(id));
        if !choice.model.is_empty() && !models.iter().any(|(id, _)| id == &choice.model) {
            models.insert(0, (choice.model.clone(), choice.model.clone()));
        }
        let journal = match journal {
            Some(journal) => journal,
            None => open_journal(&self.store, cwd, &choice.model, SessionTarget::New, None)?,
        };
        let history = if resume.is_some() {
            journal.history()?.0
        } else {
            Vec::new()
        };
        let mut resources = self.resources.clone();
        resources.cwd = cwd.to_owned();
        let resources = resources.load()?;
        let mcp = SessionMcp::connect(mcp_config, cwd).await;
        let mut registry = self.registry.clone();
        mcp.register(&mut registry);
        let (approval_tx, approval_rx) = mpsc::unbounded_channel();
        let session_approver = Arc::new(SessionApprover::new(Arc::new(ChannelApprover::new(
            approval_tx,
        ))));
        let mut options =
            AgentOptions::in_directory(cwd.to_owned()).with_selection(self.selection.clone());
        // Always wire `ChannelApprover` (wrapped in `SessionApprover`) so
        // `Mode::Default`, `Mode::Ask`, and explicit `Ask` permission rules all
        // reach the IDE client through `PolicyApprover`.
        options.approver = Arc::clone(&session_approver) as Arc<dyn solaris_agent::Approver>;
        options.execution = with_approval(self.execution.clone(), self.confirm_tools);
        options.questions = Some(Default::default());
        let children = factory.clone();
        let model = choice.model.clone();
        let agent = build_agent(
            choice,
            Arc::new(registry),
            options,
            resources,
            move |model| children(model),
        );
        Ok(Some(PreparedSession {
            agent,
            journal,
            history,
            mode: self.mode,
            model,
            models,
            resolve: child_backend(move |model| factory(model)),
            approvals: approval_rx,
            session_approver: Some(session_approver),
            guard: Box::new(mcp),
        }))
    }
}
