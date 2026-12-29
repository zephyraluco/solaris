//! Declarative lifecycle hooks (`PreToolUse`, `PostToolUse`, `Stop`).
//!
//! Hooks are loaded from `<config_dir>/hooks.json` and `<cwd>/.solaris/hooks.json`
//! via [`crate::ResourcePaths`]. Each hook command runs in the session working
//! directory and receives a JSON payload on `stdin` — never interpolated into
//! the shell command string.
//!
//! Exit-code contract:
//! - `0`: allow / continue (non-empty stdout is surfaced as optional feedback).
//! - `2`: block the tool call or stop transition, returning stderr/stdout to the model.
//! - Any other non-zero code or timeout: emit a non-blocking warning.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use solaris_tools::Cancel;
use solaris_types::{ToolCall, ToolResult};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const DEFAULT_HOOK_TIMEOUT_SECS: u64 = 30;
const MIN_HOOK_TIMEOUT_SECS: u64 = 1;
const MAX_HOOK_TIMEOUT_SECS: u64 = 300;
const MAX_HOOK_OUTPUT_BYTES: usize = 4 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// One configured lifecycle hook command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRule {
    /// Optional pipe-separated glob pattern matching tool names (for example
    /// `"edit|write"`, `"mcp_*"`, or `"*"`). Omitted or `"*"` matches all tools.
    /// Ignored for `Stop` hooks.
    #[serde(default)]
    pub matcher: Option<String>,
    /// Shell command executed in the session working directory.
    pub command: String,
    /// Optional timeout in seconds (defaults to 30, clamped to 1..=300).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

impl HookRule {
    /// Whether this rule matches `tool_name`.
    pub fn matches_tool(&self, tool_name: &str) -> bool {
        let Some(matcher) = self.matcher.as_deref().map(str::trim) else {
            return true;
        };
        if matcher.is_empty() || matcher == "*" {
            return true;
        }
        matcher
            .split('|')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .any(|pattern| super::glob_matches(pattern, tool_name))
    }

    fn timeout(&self) -> Duration {
        let secs = self
            .timeout_secs
            .unwrap_or(DEFAULT_HOOK_TIMEOUT_SECS)
            .clamp(MIN_HOOK_TIMEOUT_SECS, MAX_HOOK_TIMEOUT_SECS);
        Duration::from_secs(secs)
    }
}

/// Lifecycle hook definitions loaded from user and project `hooks.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleHooks {
    #[serde(default, rename = "PreToolUse")]
    pub pre_tool_use: Vec<HookRule>,
    #[serde(default, rename = "PostToolUse")]
    pub post_tool_use: Vec<HookRule>,
    #[serde(default, rename = "Stop")]
    pub stop: Vec<HookRule>,
}

impl LifecycleHooks {
    /// True when no hooks are configured for any lifecycle event.
    pub fn is_empty(&self) -> bool {
        self.pre_tool_use.is_empty() && self.post_tool_use.is_empty() && self.stop.is_empty()
    }

    /// Append rules from `other` after existing rules (project rules follow global).
    pub fn extend(&mut self, other: Self) {
        self.pre_tool_use.extend(other.pre_tool_use);
        self.post_tool_use.extend(other.post_tool_use);
        self.stop.extend(other.stop);
    }

    /// Execute matching `PreToolUse` hooks sequentially; stops on the first block.
    pub async fn run_pre_tool_use(
        &self,
        call: &ToolCall,
        cwd: &Path,
        cancel: &Cancel,
    ) -> HookOutcome {
        if self.pre_tool_use.is_empty() {
            return HookOutcome::allow_empty();
        }
        let payload = json!({
            "event": "PreToolUse",
            "tool_name": call.name,
            "tool_input": call.input,
            "call_id": call.id,
            "cwd": cwd.display().to_string(),
        });
        run_rules(
            self.pre_tool_use
                .iter()
                .filter(|rule| rule.matches_tool(&call.name)),
            "PreToolUse",
            &payload,
            cwd,
            cancel,
        )
        .await
    }

    /// Execute matching `PostToolUse` hooks sequentially; stops on the first block.
    pub async fn run_post_tool_use(
        &self,
        call: &ToolCall,
        result: &ToolResult,
        cwd: &Path,
        cancel: &Cancel,
    ) -> HookOutcome {
        if self.post_tool_use.is_empty() {
            return HookOutcome::allow_empty();
        }
        let payload = json!({
            "event": "PostToolUse",
            "tool_name": call.name,
            "tool_input": call.input,
            "call_id": call.id,
            "output": truncate_utf8(&result.output, MAX_HOOK_OUTPUT_BYTES),
            "is_error": result.is_error,
            "cwd": cwd.display().to_string(),
        });
        run_rules(
            self.post_tool_use
                .iter()
                .filter(|rule| rule.matches_tool(&call.name)),
            "PostToolUse",
            &payload,
            cwd,
            cancel,
        )
        .await
    }

    /// Execute `Stop` hooks when the model is about to finish a turn.
    pub async fn run_stop(
        &self,
        assistant_text: &str,
        turn_cost_usd: f64,
        cwd: &Path,
        cancel: &Cancel,
    ) -> HookOutcome {
        if self.stop.is_empty() {
            return HookOutcome::allow_empty();
        }
        let payload = json!({
            "event": "Stop",
            "assistant_text": truncate_utf8(assistant_text, MAX_HOOK_OUTPUT_BYTES),
            "turn_cost_usd": turn_cost_usd,
            "cwd": cwd.display().to_string(),
        });
        run_rules(self.stop.iter(), "Stop", &payload, cwd, cancel).await
    }
}

/// Aggregate result of running all matching hooks for one lifecycle event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    /// Allowed to proceed, with optional combined stdout feedback and warnings.
    Allow {
        feedback: Option<String>,
        warnings: Vec<String>,
    },
    /// Blocked by a hook returning exit code 2.
    Block {
        reason: String,
        warnings: Vec<String>,
    },
}

impl HookOutcome {
    fn allow_empty() -> Self {
        Self::Allow {
            feedback: None,
            warnings: Vec::new(),
        }
    }
}

async fn run_rules<'a>(
    rules: impl Iterator<Item = &'a HookRule>,
    event_name: &str,
    payload: &Value,
    cwd: &Path,
    cancel: &Cancel,
) -> HookOutcome {
    let payload_bytes = serde_json::to_vec(payload).unwrap_or_default();
    let mut feedback_parts = Vec::new();
    let mut warnings = Vec::new();

    for rule in rules {
        if cancel.is_cancelled() {
            break;
        }
        if rule.command.trim().is_empty() {
            continue;
        }
        match execute_one(rule, &payload_bytes, cwd, cancel).await {
            SingleResult::Ok(stdout) => {
                if !stdout.is_empty() {
                    feedback_parts.push(stdout);
                }
            }
            SingleResult::Blocked(reason) => {
                return HookOutcome::Block { reason, warnings };
            }
            SingleResult::Warning(message) => {
                warnings.push(format!("{event_name} hook warning: {message}"));
            }
        }
    }

    let feedback = (!feedback_parts.is_empty()).then(|| feedback_parts.join("\n"));
    HookOutcome::Allow { feedback, warnings }
}

enum SingleResult {
    Ok(String),
    Blocked(String),
    Warning(String),
}

async fn read_capped<R: AsyncRead + Unpin>(mut pipe: R, limit: usize) -> Vec<u8> {
    let mut captured = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if captured.len() < limit {
                    let keep = (limit - captured.len()).min(n);
                    captured.extend_from_slice(&chunk[..keep]);
                }
            }
        }
    }
    captured
}

async fn execute_one(
    rule: &HookRule,
    payload_bytes: &[u8],
    cwd: &Path,
    cancel: &Cancel,
) -> SingleResult {
    let mut child = match spawn_shell(&rule.command, cwd) {
        Ok(child) => child,
        Err(error) => return SingleResult::Warning(error),
    };
    let pid = child.id();
    let stdout_task = child
        .stdout
        .take()
        .map(|pipe| tokio::spawn(read_capped(pipe, MAX_HOOK_OUTPUT_BYTES * 2)));
    let stderr_task = child
        .stderr
        .take()
        .map(|pipe| tokio::spawn(read_capped(pipe, MAX_HOOK_OUTPUT_BYTES * 2)));

    let timeout = rule.timeout();
    // A hook can leave its stdin pipe full. Budget delivery and exit together.
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled".into()),
        _ = tokio::time::sleep(timeout) => Err(format!("timed out after {}s", timeout.as_secs())),
        result = async {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(payload_bytes).await;
                let _ = stdin.shutdown().await;
            }
            child.wait().await
        } => result.map_err(|error| format!("wait failed: {error}")),
    };
    let status = match result {
        Ok(status) => status,
        Err(message) => {
            solaris_tools::kill_tree(pid).await;
            let _ = child.kill().await;
            let _ = child.wait().await;
            if let Some(task) = stdout_task {
                task.abort();
            }
            if let Some(task) = stderr_task {
                task.abort();
            }
            return SingleResult::Warning(message);
        }
    };

    let stdout_bytes = match stdout_task {
        Some(task) => tokio::time::timeout(Duration::from_millis(250), task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let stderr_bytes = match stderr_task {
        Some(task) => tokio::time::timeout(Duration::from_millis(250), task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => Vec::new(),
    };

    let stdout = truncate_utf8(
        String::from_utf8_lossy(&stdout_bytes).trim(),
        MAX_HOOK_OUTPUT_BYTES,
    );
    let stderr = truncate_utf8(
        String::from_utf8_lossy(&stderr_bytes).trim(),
        MAX_HOOK_OUTPUT_BYTES,
    );

    match status.code() {
        Some(0) => SingleResult::Ok(stdout),
        Some(2) => {
            let reason = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                "blocked by lifecycle hook".into()
            };
            SingleResult::Blocked(reason)
        }
        Some(code) => {
            let detail = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                format!("exited with status {code}")
            };
            SingleResult::Warning(format!("exited with code {code}: {detail}"))
        }
        None => SingleResult::Warning("terminated by signal".into()),
    }
}

fn spawn_shell(command: &str, cwd: &Path) -> Result<tokio::process::Child, String> {
    #[cfg(windows)]
    let candidates: Vec<(std::path::PathBuf, &'static [&'static str])> = {
        let mut list = Vec::new();
        if let Some(git_bash) = solaris_tools::detect_git_bash() {
            list.push((git_bash, &["-c"][..]));
        }
        list.push((
            std::path::PathBuf::from("pwsh"),
            &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"],
        ));
        list.push((
            std::path::PathBuf::from("powershell"),
            &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"],
        ));
        list.push((std::path::PathBuf::from("cmd"), &["/C"]));
        list
    };
    #[cfg(unix)]
    let candidates: Vec<(std::path::PathBuf, &'static [&'static str])> =
        vec![(std::path::PathBuf::from("sh"), &["-c"])];

    let mut last_error = String::new();
    for (program, flags) in candidates {
        let mut cmd = Command::new(&program);
        cmd.args(flags)
            .arg(command)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        #[cfg(unix)]
        cmd.process_group(0);

        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                last_error = format!("`{}` not found", program.display());
                continue;
            }
            Err(error) => return Err(format!("could not spawn `{}`: {error}", program.display())),
        }
    }
    Err(format!("no shell available for hook ({last_error})"))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_matcher_supports_wildcards_and_pipe_alternation() {
        let rule = HookRule {
            matcher: Some("edit|write|mcp_*".into()),
            command: "echo ok".into(),
            timeout_secs: None,
        };
        assert!(rule.matches_tool("edit"));
        assert!(rule.matches_tool("write"));
        assert!(rule.matches_tool("mcp_github_search"));
        assert!(!rule.matches_tool("read"));
        assert!(!rule.matches_tool("bash"));

        let any = HookRule {
            matcher: None,
            command: "echo ok".into(),
            timeout_secs: None,
        };
        assert!(any.matches_tool("anything"));
    }

    #[tokio::test]
    async fn pre_tool_use_exit_two_blocks_and_exit_zero_allows_with_feedback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let use_posix = solaris_tools::default_shell_tool() == "bash";
        let block_cmd = if use_posix {
            "echo 'dangerous command blocked' >&2; exit 2"
        } else {
            "[Console]::Error.WriteLine('dangerous command blocked'); exit 2"
        };
        let ok_cmd = if use_posix {
            "echo 'formatted ok'; exit 0"
        } else {
            "Write-Output 'formatted ok'; exit 0"
        };

        let hooks = LifecycleHooks {
            pre_tool_use: vec![HookRule {
                matcher: Some("bash|powershell".into()),
                command: block_cmd.into(),
                timeout_secs: Some(10),
            }],
            post_tool_use: vec![HookRule {
                matcher: Some("edit".into()),
                command: ok_cmd.into(),
                timeout_secs: Some(10),
            }],
            stop: Vec::new(),
        };

        let call = ToolCall::new("c1", "bash", json!({"command": "rm -rf /"}));
        let pre = hooks
            .run_pre_tool_use(&call, dir.path(), &Cancel::new())
            .await;
        assert!(
            matches!(pre, HookOutcome::Block { ref reason, .. } if reason.contains("dangerous command blocked")),
            "expected block outcome: {pre:?}"
        );

        let edit_call = ToolCall::new("c2", "edit", json!({"path": "a.rs"}));
        let edit_result = ToolResult::ok(&edit_call, "Replaced 1 block(s).");
        let post = hooks
            .run_post_tool_use(&edit_call, &edit_result, dir.path(), &Cancel::new())
            .await;
        assert!(
            matches!(post, HookOutcome::Allow { feedback: Some(ref msg), .. } if msg.contains("formatted ok")),
            "expected feedback outcome: {post:?}"
        );
    }

    #[tokio::test]
    async fn blocked_hook_stdin_obeys_timeout_and_cancellation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rule = HookRule {
            matcher: None,
            command: if solaris_tools::default_shell_tool() == "bash" {
                "sleep 12"
            } else {
                "Start-Sleep -Seconds 12"
            }
            .into(),
            timeout_secs: Some(1),
        };
        let payload = vec![b'x'; 4 * 1024 * 1024];
        let cancel = Cancel::new();
        let run = |rule| {
            tokio::time::timeout(
                Duration::from_secs(6),
                execute_one(rule, &payload, dir.path(), &cancel),
            )
        };
        let outcome = run(&rule)
            .await
            .expect("blocked stdin exceeded hook deadline");
        assert!(matches!(outcome, SingleResult::Warning(message) if message.contains("timed out")));
        let long = HookRule {
            timeout_secs: Some(10),
            ..rule.clone()
        };
        let (outcome, ()) = tokio::join!(run(&long), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        });
        assert!(matches!(outcome, Ok(SingleResult::Warning(message)) if message == "cancelled"));
    }

    #[tokio::test]
    async fn hook_timeout_kills_process_tree_and_returns_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        let slow_cmd = if solaris_tools::default_shell_tool() == "bash" {
            "sleep 30"
        } else {
            "Start-Sleep -Seconds 30"
        };

        let hooks = LifecycleHooks {
            pre_tool_use: vec![HookRule {
                matcher: Some("read".into()),
                command: slow_cmd.into(),
                timeout_secs: Some(1),
            }],
            post_tool_use: Vec::new(),
            stop: Vec::new(),
        };

        let started = std::time::Instant::now();
        let call = ToolCall::new("c1", "read", json!({"path": "a.rs"}));
        let outcome = hooks
            .run_pre_tool_use(&call, dir.path(), &Cancel::new())
            .await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timed-out hook should terminate promptly"
        );
        assert!(
            matches!(outcome, HookOutcome::Allow { ref warnings, .. } if warnings.iter().any(|w| w.contains("timed out"))),
            "expected non-blocking timeout warning: {outcome:?}"
        );
    }
}
