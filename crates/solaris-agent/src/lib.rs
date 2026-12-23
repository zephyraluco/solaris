//! Session runtime and policy over the official Rig executor and memory.
//!
//! [`SessionRuntime`] serializes commands and publishes sequenced events and
//! snapshots. [`Agent`] constructs the execution state supplied to that runtime;
//! model connections and tools are injected by the application. Provider selection
//! and authentication never enter this crate. SDK message history has one owner:
//! native memory. Product events and request settlements live in the journal.

pub use storage::billing::{UsageKind, UsageTotals};

pub use context::compaction::Compaction;
pub use context::inspect::{ContextInspection, ContextMessage, ContextRole, ContextSource};
pub use context::resources::{PromptContext, PromptFile, ResourcePaths, ResourceSnapshot};
pub use context::skills::{Skill, SkillRoot, SkillSource, SkillWarning, Skills};
pub use execution::DEFAULT_MAX_PARALLEL;
pub use policy::approver::{
    AlwaysApprove, Approval, ApprovalRequest, Approver, ChannelApprover, DenyAll, FnApprover,
    SessionAllowRule, SessionApprover,
};
pub use runtime::agent::{Agent, AgentOptions};
pub use runtime::connection::ConnectionConfig;
pub use runtime::input::{InputError, expand_input};
pub use runtime::mode::{Mode, default_tool_names};
pub use runtime::queue::Queue;
pub use tasks::{SUBAGENT_TOOL, agent_tool_registry, agent_tool_registry_with_shell};

// The conversation: what a turn is written in and what it streams back.
pub use solaris_backend::{BackendError, ContextUsage, ModelClient, ModelConnector, Usage};
pub use solaris_types::{ToolCall, ToolResult, ToolSpec};
// The tools, as the application sees them: what to hold, and what to hand in.
pub use solaris_tools::{
    BUILTIN_TOOLS, Cancel, CommandOutput, CommandRunner, LocalRunner, SHELL_TOOL, ShellOptions,
    Tool, ToolContext, ToolOutput, ToolRegistry, ToolSelection,
};

pub use storage::{SessionInfo, SessionJournal, SessionRecord, SessionStore, StoreError};

pub use policy::hooks::{HookOutcome, HookRule, LifecycleHooks};
pub use policy::{PermissionEffect, PermissionRule, PolicyApprover, PolicyProfile};

/// Per-session execution settings; children inherit these ceilings.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExecutionSettings {
    #[serde(default)]
    pub profile: PolicyProfile,
    #[serde(default)]
    pub rules: Vec<PermissionRule>,
    /// Optional logical model-step limit; the final step is a text-only report.
    #[serde(default)]
    pub steps: Option<std::num::NonZeroU32>,
    /// Optional per-turn cost ceiling in USD; reaching it stops before the next model request.
    #[serde(default)]
    pub max_budget_usd: Option<f64>,
    #[serde(default = "default_subagent_depth")]
    pub subagent_depth: u32,
}

fn default_subagent_depth() -> u32 {
    1
}
impl Default for ExecutionSettings {
    fn default() -> Self {
        Self {
            profile: Default::default(),
            rules: Vec::new(),
            steps: None,
            max_budget_usd: None,
            subagent_depth: 1,
        }
    }
}

pub use runtime::jobs::{JobInfo, JobResult, JobStatus, Jobs, StopReason};
pub use runtime::{
    DispatchReceipt, ModeContexts, Runtime, RuntimeCommand, RuntimeEvent, RuntimeEventStream,
    RuntimeSnapshot, RuntimeSubscription, SessionRuntime, TurnCompletion,
};

pub type ChildBackendFactory =
    std::sync::Arc<dyn Fn(&str) -> Result<ConnectionConfig, String> + Send + Sync>;

pub use runtime::event::AgentEvent;
pub type AgentEventStream = std::pin::Pin<Box<dyn futures::Stream<Item = AgentEvent> + Send>>;
#[cfg(any(test, feature = "test-utils"))]
extern crate self as solaris_agent;

mod context;
mod execution;
mod policy;
mod runtime;
mod storage;
mod tasks;

mod identity;

mod questions;
pub use questions::Questions;
pub use solaris_types::{
    Question, QuestionAnswer, QuestionOption, QuestionRequest, QuestionResponse,
};

#[cfg(any(test, feature = "test-utils"))]
#[path = "../tests/support/mod.rs"]
mod test_support_inner;

#[cfg(any(test, feature = "test-utils"))]
#[path = "../tests/support/memory.rs"]
mod test_support_memory;

#[cfg(any(test, feature = "test-utils"))]
pub mod test_support {
    pub use super::test_support_inner::*;

    pub mod memory {
        pub use super::super::test_support_memory::{messages, seed};
    }
}
