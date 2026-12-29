//! Running the external programs the search tools lean on.
//!
//! `grep` and `find` are thin wrappers over standard `grep` and `find` (resolved
//! from Git for Windows's `usr/bin` on Windows so `System32\find.exe` is never
//! invoked by mistake). What this module adds is the seam a test can stand in —
//! the suite drives a canned runner, so it needs neither program installed nor a
//! real directory tree.

use std::path::Path;
use std::process::Stdio;

use crate::{Cancel, ToolContext};
use async_trait::async_trait;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// What a finished program left behind.
#[derive(Debug, Clone, Default)]
pub struct CommandOutput {
    /// Everything the program wrote to stdout.
    pub stdout: String,
    /// Everything it wrote to stderr.
    pub stderr: String,
    /// Its exit code, or `None` when a signal killed it.
    pub code: Option<i32>,
    /// Whether stdout hit the capture ceiling and was truncated.
    pub truncated: bool,
}

impl CommandOutput {
    /// Whether the program reported success.
    pub fn succeeded(&self) -> bool {
        self.code == Some(0)
    }

    /// The best explanation available for a non-zero exit.
    pub fn failure_message(&self) -> String {
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            return stderr.to_string();
        }
        match self.code {
            Some(code) => format!("the command exited with code {code}"),
            None => "the command was killed".to_string(),
        }
    }
}

/// Runs an external program and collects what it printed.
#[async_trait]
pub trait CommandRunner: Send + Sync {
    /// Run with the working directory and cancellation token from this turn.
    async fn run(
        &self,
        program: &str,
        args: &[String],
        ctx: &ToolContext,
    ) -> Result<CommandOutput, String>;
}

/// The real runner: a child process with piped output.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalRunner;

#[async_trait]
impl CommandRunner for LocalRunner {
    async fn run(
        &self,
        program: &str,
        args: &[String],
        ctx: &ToolContext,
    ) -> Result<CommandOutput, String> {
        run_local(program, args, &ctx.cwd, &ctx.cancel).await
    }
}

async fn run_local(
    program: &str,
    args: &[String],
    cwd: &Path,
    cancel: &Cancel,
) -> Result<CommandOutput, String> {
    const CAP: usize = 2 * 1024 * 1024;
    let executable = if matches!(program, "grep" | "find") {
        crate::tools::shell::resolve_gnu_tool(program)?
    } else {
        std::path::PathBuf::from(program)
    };
    let mut command = Command::new(&executable);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(crate::process::CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .map_err(|error| describe_spawn_failure(program, &error))?;
    let pid = child.id();
    let mut stdout = child.stdout.take().ok_or("stdout unavailable")?;
    let mut stderr = child.stderr.take().ok_or("stderr unavailable")?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut out_open = true;
    let mut err_open = true;
    let mut out_block = [0; 8192];
    let mut err_block = [0; 8192];
    let cancelled = cancel.cancelled();
    tokio::pin!(cancelled);
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(60));
    tokio::pin!(deadline);
    let mut stdout_truncated = false;
    let mut stderr_truncated = false;
    let mut failure = None;
    while out_open || err_open {
        tokio::select! {
            biased;
            _ = &mut cancelled => {
                failure = Some("search cancelled".into());
                break;
            }
            bytes = stdout.read(&mut out_block), if out_open => match bytes {
                Ok(0) => out_open = false,
                Ok(n) => {
                    let keep = n.min(CAP.saturating_sub(out.len()));
                    out.extend_from_slice(&out_block[..keep]);
                    if keep < n {
                        stdout_truncated = true;
                        break;
                    }
                }
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            },
            bytes = stderr.read(&mut err_block), if err_open => match bytes {
                Ok(0) => err_open = false,
                Ok(n) => {
                    let keep = n.min(CAP.saturating_sub(err.len()));
                    err.extend_from_slice(&err_block[..keep]);
                    if keep < n {
                        stderr_truncated = true;
                        break;
                    }
                }
                Err(error) => {
                    failure = Some(error.to_string());
                    break;
                }
            },
            _ = &mut deadline => {
                failure = Some("search exceeded 60 seconds".into());
                break;
            }
        }
    }
    let exceeded = stdout_truncated || stderr_truncated;
    if exceeded || failure.is_some() {
        crate::process::kill_tree(pid).await;
        let _ = child.kill().await;
    }
    let status = loop {
        tokio::select! {
            status = child.wait() => break status.map_err(|error| error.to_string())?,
            _ = &mut cancelled, if failure.is_none() => {
                failure = Some("search cancelled".into());
                crate::process::kill_tree(pid).await;
                let _ = child.kill().await;
            }
            _ = &mut deadline => {
                crate::process::kill_tree(pid).await;
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err("search exceeded 60 seconds".into());
            }
        }
    };
    if let Some(error) = failure {
        return Err(error);
    }
    let stdout = String::from_utf8_lossy(&out).into_owned();
    let mut stderr = String::from_utf8_lossy(&err).into_owned();
    if stderr_truncated {
        stderr.push_str("\n[stderr truncated at the 2 MiB capture limit]");
    }
    Ok(CommandOutput {
        stdout,
        stderr,
        // Only treat stdout capture truncation as a normal partial success;
        // stderr overflow should preserve the real exit status.
        code: if stdout_truncated && !stderr_truncated {
            Some(0)
        } else {
            status.code()
        },
        truncated: stdout_truncated,
    })
}

/// Why a program could not be started, in words the user can act on.
///
/// A missing binary is the common case and the message has to say what to
/// install: "No such file or directory" leaves a person guessing.
pub fn describe_spawn_failure(program: &str, error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        format!("`{program}` was not found on PATH — install it and try again")
    } else {
        format!("could not run `{program}`: {error}")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A runner that returns what it was told to, whatever it is asked.
    pub(crate) struct StubRunner(pub CommandOutput);

    #[async_trait]
    impl CommandRunner for StubRunner {
        async fn run(
            &self,
            _program: &str,
            _args: &[String],
            _ctx: &ToolContext,
        ) -> Result<CommandOutput, String> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn a_missing_program_explains_itself() {
        let error = LocalRunner
            .run(
                "solaris-a-program-that-does-not-exist",
                &[],
                &ToolContext::new(".", std::env::temp_dir()),
            )
            .await
            .expect_err("nothing is installed under that name");
        assert!(error.contains("PATH"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn both_pipes_are_drained_without_deadlock_and_output_is_bounded() {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            LocalRunner.run(
                "bash",
                &[
                    "-c".into(),
                    "head -c 300000 /dev/zero >&2; head -c 300000 /dev/zero".into(),
                ],
                &ToolContext::new(".", std::env::temp_dir()),
            ),
        )
        .await
        .expect("no pipe deadlock")
        .expect("run");
        assert_eq!(result.stdout.len(), 300000);
        assert_eq!(result.stderr.len(), 300000);
        let result = LocalRunner
            .run(
                "bash",
                &["-c".into(), "yes data".into()],
                &ToolContext::new(".", std::env::temp_dir()),
            )
            .await
            .expect("bounded capture");
        assert!(result.stdout.len() <= 2 * 1024 * 1024);
        assert!(result.truncated);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_running_search_observes_cancellation() {
        assert_search_cancellation("sleep 30").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_still_works_after_both_output_pipes_close() {
        assert_search_cancellation("exec 1>&- 2>&-; sleep 30").await;
    }

    #[cfg(unix)]
    async fn assert_search_cancellation(command: &str) {
        let ctx = ToolContext {
            images_enabled: false,
            cwd: Path::new(".").into(),
            temp_dir: std::env::temp_dir(),
            cancel: Cancel::new(),
            file_state: None,
        };
        let cancel = ctx.cancel.clone();
        let command = command.to_owned();
        let work =
            tokio::spawn(
                async move { LocalRunner.run("bash", &["-c".into(), command], &ctx).await },
            );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), work)
            .await
            .expect("prompt cancellation")
            .expect("join");
        assert!(result.expect_err("cancelled").contains("cancelled"));
    }

    #[test]
    fn a_failure_prefers_the_programs_own_wording() {
        let output = CommandOutput {
            stdout: String::new(),
            stderr: "  grep: regex parse error  \n".to_string(),
            code: Some(2),
            truncated: false,
        };
        assert_eq!(output.failure_message(), "grep: regex parse error");
        assert!(!output.succeeded());

        let silent = CommandOutput {
            code: Some(1),
            ..Default::default()
        };
        assert_eq!(silent.failure_message(), "the command exited with code 1");
    }
}
