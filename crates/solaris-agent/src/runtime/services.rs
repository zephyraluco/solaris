use crate::UsageTotals;
use std::sync::Arc;

/// Session services are runtime state, never user configuration.
#[derive(Clone, Default)]
pub(crate) struct SessionServices {
    pub jobs: crate::Jobs,
    pub depth: u32,
    pub child_backend: Option<crate::ChildBackendFactory>,
    pub report: Option<ChildReport>,
    /// Shared USD spend ledger for a budgeted turn and all subagents it spawns.
    pub turn_budget: Option<Arc<std::sync::Mutex<f64>>>,
}
#[derive(Clone)]
pub(crate) struct ChildReport {
    pub task_id: String,
    pub totals: Arc<std::sync::Mutex<UsageTotals>>,
    pub tx: Option<tokio::sync::mpsc::UnboundedSender<crate::AgentEvent>>,
}
