//! ACP v1 transport for Solaris.

mod input;
mod questions;
mod server;
mod session;

pub use server::serve;

use solaris_agent::{
    Agent, ApprovalRequest, ChildBackendFactory, Mode, SessionApprover, SessionJournal,
};
use std::{path::Path, sync::Arc};

/// Builds an agent for a canonical workspace. Return None for an unknown resume ID.
pub trait SessionFactory: Send + Sync + 'static {
    fn open(
        &self,
        cwd: &Path,
        resume: Option<&str>,
        mcp: solaris_mcp::McpConfig,
    ) -> impl Future<Output = anyhow::Result<Option<PreparedSession>>> + Send;
}

/// Application-owned inputs for a new or resumed ACP session.
pub struct PreparedSession {
    pub agent: Agent,
    pub journal: Arc<SessionJournal>,
    pub history: Vec<solaris_agent::SessionRecord>,
    pub mode: Mode,
    pub model: String,
    pub models: Vec<(String, String)>,
    pub resolve: ChildBackendFactory,
    pub approvals: tokio::sync::mpsc::UnboundedReceiver<ApprovalRequest>,
    pub session_approver: Option<Arc<SessionApprover>>,
    /// Keeps application resources such as MCP connections alive until session teardown.
    pub guard: Box<dyn Send + Sync>,
}
