//! Cross-platform shell configuration, executable discovery, and command formatting.
use std::path::{Path, PathBuf};

/// PowerShell flags used for both `pwsh` and `powershell`.
pub(super) const POWERSHELL_FLAGS: &[&str] =
    &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"];

/// UTF-8 prelude prepended to PowerShell commands so Windows PowerShell 5.1 and
/// PowerShell 7 both emit UTF-8 on redirected pipes.
const POWERSHELL_UTF8_PRELUDE: &str = "\
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)\n\
$OutputEncoding = [Console]::OutputEncoding\n";

/// User-supplied shell overrides, independent of the built-in platform defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellOptions {
    /// Explicit shell executable path (e.g. Git Bash or a custom `pwsh.exe`).
    pub shell_path: Option<PathBuf>,
    /// Optional setup snippet prepended to every shell command before execution.
    pub command_prefix: Option<String>,
}

/// Which shell a tool runs commands with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellConfig {
    /// Name the model calls the tool by.
    pub tool_name: &'static str,
    /// One-line description handed to the model.
    pub description: &'static str,
    /// Candidate `(program, args)` pairs, best first. The first usable
    /// executable wins, so Windows uses `pwsh`, then `powershell`, and finally
    /// falls back to `cmd /C`.
    pub programs: &'static [(&'static str, &'static [&'static str])],
}

impl ShellConfig {
    /// `bash`, for Unix — and optionally on Windows via Git Bash or `shell_path`.
    pub const BASH: ShellConfig = ShellConfig {
        tool_name: "bash",
        description: "Run a shell command in the session directory with bash and return everything \
                      it printed, stdout and stderr together. The output is truncated to the last \
                      2000 lines or 50KB; when that happens the full output is written to a file \
                      whose path is reported. Commands that never finish need a `timeout`.",
        programs: &[("bash", &["-c"])],
    };

    /// PowerShell, for Windows, with `cmd /C` fallback if PowerShell is absent.
    pub const POWERSHELL: ShellConfig = ShellConfig {
        tool_name: "powershell",
        description: "Run a command in the session directory with PowerShell (falling back to \
                      cmd.exe if PowerShell is unavailable) and return everything it printed, \
                      stdout and stderr together. The output is truncated to the last 2000 lines \
                      or 50KB; when that happens the full output is written to a file whose path \
                      is reported. Commands that never finish need a `timeout`.",
        programs: &[
            ("pwsh", POWERSHELL_FLAGS),
            ("powershell", POWERSHELL_FLAGS),
            ("cmd", &["/C"]),
        ],
    };

    /// `cmd.exe`, for Windows callers that explicitly want Command Prompt.
    pub const CMD: ShellConfig = ShellConfig {
        tool_name: "cmd",
        description: "Run a command in the session directory with cmd.exe and return everything \
                      it printed, stdout and stderr together. The output is truncated to the last \
                      2000 lines or 50KB; when that happens the full output is written to a file \
                      whose path is reported. Commands that never finish need a `timeout`.",
        programs: &[("cmd", &["/C"])],
    };
}

/// Resolve a `bash` executable path: explicit override first, then Git for
/// Windows standard install locations on Windows, then `PATH`.
pub fn resolve_bash_path(override_path: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = override_path {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "configured `shell_path` does not exist: {}",
            path.display()
        ));
    }
    #[cfg(windows)]
    {
        for env_var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(env_var) {
                let candidate = PathBuf::from(root).join("Git").join("bin").join("bash.exe");
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
        if let Some(found) = find_on_path("bash.exe") {
            return Ok(found);
        }
        Err(
            "no bash shell found — install Git for Windows or set `shell_path` in settings.json"
                .to_string(),
        )
    }
    #[cfg(not(windows))]
    {
        Ok(PathBuf::from("bash"))
    }
}

#[cfg(windows)]
fn find_on_path(executable: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(executable);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(super) fn is_powershell_program(program: &Path) -> bool {
    program
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            stem.eq_ignore_ascii_case("pwsh") || stem.eq_ignore_ascii_case("powershell")
        })
}

pub(super) fn is_cmd_program(program: &Path) -> bool {
    program
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cmd"))
}

pub(super) fn flags_for_program(program: &Path) -> &'static [&'static str] {
    if is_powershell_program(program) {
        POWERSHELL_FLAGS
    } else if is_cmd_program(program) {
        &["/C"]
    } else {
        &["-c"]
    }
}

pub(super) fn prepare_command(program: &Path, command: &str, prefix: Option<&str>) -> String {
    let body = match prefix.map(str::trim).filter(|value| !value.is_empty()) {
        // `cmd.exe /C` truncates at the first newline, so chain prefix and
        // command with `&&` instead of `\n`.
        Some(prefix) if is_cmd_program(program) => format!("{prefix} && {command}"),
        Some(prefix) => format!("{prefix}\n{command}"),
        None => command.to_owned(),
    };
    if cfg!(windows) && is_powershell_program(program) {
        format!("{POWERSHELL_UTF8_PRELUDE}{body}")
    } else {
        body
    }
}

pub(super) fn should_try_next_candidate(error: &std::io::Error) -> bool {
    if matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    ) {
        return true;
    }
    // Windows Store App Execution Aliases (e.g. WindowsApps\pwsh.exe) can fail
    // with ERROR_CANT_ACCESS_FILE (1920) when inaccessible in restricted hosts.
    #[cfg(windows)]
    if error.raw_os_error() == Some(1920) {
        return true;
    }
    false
}
