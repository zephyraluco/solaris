//! Whether a tool call may run.
//!
//! The hook exists so a UI can ask before something irreversible happens. It is
//! asynchronous because the answer may have to come from somewhere else: the
//! loop runs in a background task, so a prompt has to travel to whatever draws
//! the screen and the answer has to come back. [`ChannelApprover`] is that
//! shape; a policy that decides on the spot stays synchronous in spirit and just
//! answers immediately.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use solaris_types::ToolCall;
use tokio::sync::{mpsc::UnboundedSender, oneshot};

/// The answer to "may this call run?".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    /// Run it.
    Approved,
    /// Do not run it. The model is told the call was refused.
    Denied,
    /// Do not run it, and forward the user's feedback directly to the model.
    DeniedWithReason(String),
}

/// Decides whether a tool call may run.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Whether `call` may run.
    ///
    /// Answering may take as long as it takes: a UI that draws a prompt answers
    /// when the user does, and the loop waits for it.
    async fn approve(&self, call: &ToolCall) -> Approval;
}

/// Approves everything.
///
/// The default: a terminal agent is already acting on the user's behalf, and a
/// prompt for every read would be noise. It is the wrong default for a session
/// nobody is watching, which is why the hook exists.
#[derive(Debug, Default, Clone, Copy)]
pub struct AlwaysApprove;

#[async_trait]
impl Approver for AlwaysApprove {
    async fn approve(&self, _call: &ToolCall) -> Approval {
        Approval::Approved
    }
}

/// Approves nothing, for a session that must not touch anything.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAll;

#[async_trait]
impl Approver for DenyAll {
    async fn approve(&self, _call: &ToolCall) -> Approval {
        Approval::Denied
    }
}

/// An approver built from a closure, for callers with their own policy.
pub struct FnApprover<F>(F);

impl<F> FnApprover<F> {
    /// Wrap `decide`.
    pub fn new(decide: F) -> Self {
        Self(decide)
    }
}

#[async_trait]
impl<F: Fn(&ToolCall) -> Approval + Send + Sync> Approver for FnApprover<F> {
    async fn approve(&self, call: &ToolCall) -> Approval {
        (self.0)(call)
    }
}

/// A decision the loop is waiting for.
#[derive(Debug)]
pub struct ApprovalRequest {
    /// The call awaiting an answer.
    pub call: ToolCall,
    /// Where the answer goes.
    pub reply: oneshot::Sender<Approval>,
}

/// Asks a UI over a channel, and waits for its answer.
///
/// This is the shape a terminal needs: the loop runs in a background task, so a
/// prompt has to reach whatever draws the screen, and the answer has to come
/// back the same way. A UI that has gone away denies the call, which is the safe
/// direction to fail in.
pub struct ChannelApprover {
    requests: UnboundedSender<ApprovalRequest>,
}

impl ChannelApprover {
    /// An approver that sends each call to whoever holds the other end.
    pub fn new(requests: UnboundedSender<ApprovalRequest>) -> Self {
        Self { requests }
    }
}

#[async_trait]
impl Approver for ChannelApprover {
    async fn approve(&self, call: &ToolCall) -> Approval {
        let (reply, answer) = oneshot::channel();
        let request = ApprovalRequest {
            call: call.clone(),
            reply,
        };
        if self.requests.send(request).is_err() {
            return Approval::Denied;
        }
        // A dropped sender means the UI went away without answering, which must
        // not be read as permission.
        answer.await.unwrap_or(Approval::Denied)
    }
}

/// Shell metacharacters that indicate compound commands, pipes, subshells, or
/// redirections. A prefix allow-rule never widens across these characters.
const SHELL_META: &[char] = &[';', '|', '&', '`', '$', '>', '<', '\n', '\r'];

/// Multi-word CLI tools where `<exe> <subcommand>` is the natural session scope.
const SUBCOMMAND_EXECUTABLES: &[&str] = &[
    "git",
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "uv",
    "pip",
    "poetry",
    "docker",
    "kubectl",
    "helm",
    "gh",
    "rustup",
    "dotnet",
    "go",
    "terraform",
    "make",
    "just",
];

fn is_shell_tool(name: &str) -> bool {
    matches!(name, "bash" | "powershell" | "cmd")
}

fn has_shell_metacharacters(command: &str) -> bool {
    command.chars().any(|ch| SHELL_META.contains(&ch))
}

/// A session-scoped auto-approval rule created when the user chooses
/// "Always allow for this session".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAllowRule {
    /// Allow any invocation of this non-shell tool for the rest of the session.
    Tool(String),
    /// Allow simple (non-chained) invocations of `tool` whose command equals
    /// `prefix` or starts with `"{prefix} "`.
    ShellPrefix { tool: String, prefix: String },
    /// Allow only an exact command string for `tool` (used when the command
    /// contains shell metacharacters so compound commands cannot widen scope).
    ShellExact { tool: String, command: String },
}

impl SessionAllowRule {
    /// Derive a safe session-scoped rule for `call`.
    pub fn for_call(call: &ToolCall) -> Self {
        if !is_shell_tool(&call.name) {
            return Self::Tool(call.name.clone());
        }
        let command = call.input["command"].as_str().unwrap_or("").trim();
        if command.is_empty() || has_shell_metacharacters(command) {
            return Self::ShellExact {
                tool: call.name.clone(),
                command: command.to_owned(),
            };
        }
        let mut parts = command.split_whitespace();
        let Some(first) = parts.next() else {
            return Self::ShellExact {
                tool: call.name.clone(),
                command: command.to_owned(),
            };
        };
        let exe = std::path::Path::new(first)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(first)
            .to_ascii_lowercase();
        let prefix = match parts.next() {
            Some(second)
                if SUBCOMMAND_EXECUTABLES.contains(&exe.as_str()) && !second.starts_with('-') =>
            {
                format!("{first} {second}")
            }
            _ => first.to_owned(),
        };
        Self::ShellPrefix {
            tool: call.name.clone(),
            prefix,
        }
    }

    /// Whether `call` is covered by this session allow-rule.
    pub fn matches(&self, call: &ToolCall) -> bool {
        match self {
            Self::Tool(name) => call.name == *name,
            Self::ShellPrefix { tool, prefix } => {
                if call.name != *tool {
                    return false;
                }
                let Some(command) = call.input["command"].as_str().map(str::trim) else {
                    return false;
                };
                if has_shell_metacharacters(command) {
                    return false;
                }
                command == prefix
                    || command
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
            }
            Self::ShellExact { tool, command } => {
                call.name == *tool
                    && call.input["command"]
                        .as_str()
                        .is_some_and(|actual| actual.trim() == command)
            }
        }
    }

    /// Short human-readable label for UI prompts and notifications.
    pub fn label(&self) -> String {
        match self {
            Self::Tool(name) => format!("`{name}`"),
            Self::ShellPrefix { prefix, .. } => format!("`{prefix} *`"),
            Self::ShellExact { command, .. } => {
                let mut preview: String = command.chars().take(40).collect();
                if command.chars().count() > 40 {
                    preview.push('…');
                }
                format!("`{preview}`")
            }
        }
    }
}

/// Wraps an inner [`Approver`] with dynamically added session-scoped allow
/// rules, shared across turns and child subagents.
pub struct SessionApprover {
    inner: Arc<dyn Approver>,
    rules: RwLock<Vec<SessionAllowRule>>,
}

impl SessionApprover {
    /// Create a session approver delegating unapproved calls to `inner`.
    pub fn new(inner: Arc<dyn Approver>) -> Self {
        Self {
            inner,
            rules: RwLock::new(Vec::new()),
        }
    }

    /// Record a new session-scoped allow rule (deduplicated).
    pub fn allow(&self, rule: SessionAllowRule) {
        let mut rules = self.rules.write().unwrap_or_else(|p| p.into_inner());
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }

    /// Whether `call` is already covered by a recorded session rule.
    pub fn matches(&self, call: &ToolCall) -> bool {
        self.rules
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|rule| rule.matches(call))
    }
}

#[async_trait]
impl Approver for SessionApprover {
    async fn approve(&self, call: &ToolCall) -> Approval {
        if self.matches(call) {
            return Approval::Approved;
        }
        self.inner.approve(call).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str) -> ToolCall {
        ToolCall::new("call-1", name, json!({}))
    }

    #[tokio::test]
    async fn the_default_approves_the_other_denies() {
        assert_eq!(
            AlwaysApprove.approve(&call("bash")).await,
            Approval::Approved
        );
        assert_eq!(DenyAll.approve(&call("bash")).await, Approval::Denied);
    }

    #[tokio::test]
    async fn a_closure_becomes_an_approver() {
        let read_only = FnApprover::new(|call: &ToolCall| {
            if call.name == "read" {
                Approval::Approved
            } else {
                Approval::Denied
            }
        });

        assert_eq!(read_only.approve(&call("read")).await, Approval::Approved);
        assert_eq!(read_only.approve(&call("bash")).await, Approval::Denied);
    }

    #[tokio::test]
    async fn a_channel_approver_carries_the_call_and_returns_the_answer() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let approver = ChannelApprover::new(tx);

        let asked = tokio::spawn(async move { approver.approve(&call("write")).await });

        let request = rx.recv().await.expect("a request");
        assert_eq!(request.call.name, "write");
        request.reply.send(Approval::Denied).expect("answered");

        assert_eq!(asked.await.expect("joined"), Approval::Denied);
    }

    #[tokio::test]
    async fn a_channel_approver_denies_when_the_ui_is_gone() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        let approver = ChannelApprover::new(tx);

        assert_eq!(approver.approve(&call("write")).await, Approval::Denied);
    }

    #[tokio::test]
    async fn session_allow_rule_matches_safe_prefix_and_blocks_chained_commands() {
        let git_status = ToolCall::new("c1", "bash", json!({"command": "git status -sb"}));
        let rule = SessionAllowRule::for_call(&git_status);
        assert_eq!(
            rule,
            SessionAllowRule::ShellPrefix {
                tool: "bash".into(),
                prefix: "git status".into(),
            }
        );
        assert!(rule.matches(&ToolCall::new(
            "c2",
            "bash",
            json!({"command": "git status"})
        )));
        assert!(rule.matches(&ToolCall::new(
            "c3",
            "bash",
            json!({"command": "git status --short"})
        )));
        // Must never widen to a different subcommand or a chained command.
        assert!(!rule.matches(&ToolCall::new(
            "c4",
            "bash",
            json!({"command": "git push --force"})
        )));
        assert!(!rule.matches(&ToolCall::new(
            "c5",
            "bash",
            json!({"command": "git status && rm -rf /"})
        )));
        assert!(!rule.matches(&ToolCall::new(
            "c6",
            "bash",
            json!({"command": "git status; whoami"})
        )));

        // Compound commands fall back to exact matching only.
        let chained = ToolCall::new("c7", "bash", json!({"command": "cargo fmt && cargo test"}));
        let chained_rule = SessionAllowRule::for_call(&chained);
        assert!(matches!(chained_rule, SessionAllowRule::ShellExact { .. }));
        assert!(chained_rule.matches(&chained));
        assert!(!chained_rule.matches(&ToolCall::new(
            "c8",
            "bash",
            json!({"command": "cargo fmt && cargo test --all"})
        )));

        // SessionApprover short-circuits matching calls without asking inner.
        let session = SessionApprover::new(Arc::new(DenyAll));
        assert_eq!(session.approve(&git_status).await, Approval::Denied);
        session.allow(rule);
        assert_eq!(session.approve(&git_status).await, Approval::Approved);
    }
}
