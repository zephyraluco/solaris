//! Cross-platform shell configuration, executable discovery, and command formatting.
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::OnceLock;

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
    /// executable wins, so Windows PowerShell uses `pwsh`, then `powershell`,
    /// and finally falls back to `cmd /C`.
    pub programs: &'static [(&'static str, &'static [&'static str])],
}

impl ShellConfig {
    /// `bash`, for Unix — and on Windows via Git Bash (preferred when present)
    /// or an explicit `shell_path`.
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

/// Detect a Git Bash (`bash.exe`) installation on Windows, cached for the
/// lifetime of the process. Always returns `None` on non-Windows platforms.
pub fn detect_git_bash() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        static DETECTED: OnceLock<Option<PathBuf>> = OnceLock::new();
        DETECTED
            .get_or_init(|| {
                let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
                    .map(|val| std::env::split_paths(&val).collect())
                    .unwrap_or_default();
                let mut install_roots = Vec::new();
                for env_var in ["ProgramFiles", "ProgramFiles(x86)"] {
                    if let Some(root) = std::env::var_os(env_var) {
                        install_roots.push(PathBuf::from(root).join("Git"));
                    }
                }
                if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                    install_roots.push(PathBuf::from(local).join("Programs").join("Git"));
                }
                let mut system_roots = Vec::new();
                for env_var in ["SystemRoot", "WINDIR"] {
                    if let Some(root) = std::env::var_os(env_var) {
                        system_roots.push(PathBuf::from(root));
                    }
                }
                detect_git_bash_in(&path_dirs, &install_roots, &system_roots)
            })
            .clone()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Whether a usable Git Bash environment was detected on Windows.
pub fn has_git_bash() -> bool {
    detect_git_bash().is_some()
}

/// Pure, testable Git Bash discovery:
/// 1. Locate `git.exe` on `path_dirs` and derive `<git_root>/bin/bash.exe` or
///    `<git_root>/usr/bin/bash.exe` (handles custom install drives, Scoop,
///    Chocolatey, PortableGit, etc.).
/// 2. Check standard Git for Windows `install_roots`.
/// 3. Fall back to `bash.exe` on `path_dirs`, excluding Windows WSL stubs under
///    `System32`, `SysWOW64`, and `WindowsApps`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn detect_git_bash_in(
    path_dirs: &[PathBuf],
    install_roots: &[PathBuf],
    system_roots: &[PathBuf],
) -> Option<PathBuf> {
    // 1. Derive Git Bash from `git.exe` on PATH.
    for dir in path_dirs {
        let git_exe = dir.join("git.exe");
        if git_exe.is_file()
            && let Some(bash) = bash_from_git_dir(dir)
        {
            return Some(bash);
        }
    }

    // 2. Check standard Git for Windows installation directories.
    for root in install_roots {
        if let Some(bash) = bash_in_git_root(root) {
            return Some(bash);
        }
    }

    // 3. Check `bash.exe` on PATH, ignoring Windows WSL stub launchers.
    for dir in path_dirs {
        let candidate = dir.join("bash.exe");
        if candidate.is_file() && !is_wsl_stub_path(&candidate, system_roots) {
            return Some(candidate);
        }
    }

    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn bash_from_git_dir(git_dir: &Path) -> Option<PathBuf> {
    // Typical Git for Windows layouts:
    // - <root>\cmd\git.exe         -> parent is <root>
    // - <root>\bin\git.exe         -> parent is <root>
    // - <root>\mingw64\bin\git.exe -> grandparent is <root>
    // - <root>\usr\bin\git.exe     -> grandparent is <root>
    let mut roots = vec![git_dir];
    if let Some(parent) = git_dir.parent() {
        roots.push(parent);
        if let Some(grandparent) = parent.parent() {
            roots.push(grandparent);
        }
    }
    for root in roots {
        if let Some(bash) = bash_in_git_root(root) {
            return Some(bash);
        }
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn bash_in_git_root(root: &Path) -> Option<PathBuf> {
    for rel in [
        Path::new("bin").join("bash.exe"),
        Path::new("usr").join("bin").join("bash.exe"),
    ] {
        let candidate = root.join(rel);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn is_wsl_stub_path(candidate: &Path, system_roots: &[PathBuf]) -> bool {
    let lower = candidate
        .to_string_lossy()
        .replace('/', "\\")
        .to_lowercase();
    if lower.contains("\\windowsapps\\") {
        return true;
    }
    for root in system_roots {
        let root_lower = root
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase();
        if root_lower.is_empty() {
            continue;
        }
        if lower == format!("{root_lower}\\system32\\bash.exe")
            || lower == format!("{root_lower}\\syswow64\\bash.exe")
        {
            return true;
        }
    }
    false
}

/// Resolve a `bash` executable path: explicit override first, then Git for
/// Windows detection on Windows (`git.exe` on `PATH`, standard install roots,
/// non-WSL `bash.exe` on `PATH`).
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
        detect_git_bash().ok_or_else(|| {
            "no Git Bash shell found — install Git for Windows or set `shell_path` in settings.json"
                .to_string()
        })
    }
    #[cfg(not(windows))]
    {
        Ok(PathBuf::from("bash"))
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_git_bash_from_git_exe_on_path_first() {
        let dir = tempfile::tempdir().unwrap();
        let custom_git = dir.path().join("custom-git");
        std::fs::create_dir_all(custom_git.join("cmd")).unwrap();
        std::fs::create_dir_all(custom_git.join("bin")).unwrap();
        std::fs::write(custom_git.join("cmd").join("git.exe"), b"").unwrap();
        let expected = custom_git.join("bin").join("bash.exe");
        std::fs::write(&expected, b"").unwrap();

        let fallback_git = dir.path().join("ProgramFiles").join("Git");
        std::fs::create_dir_all(fallback_git.join("bin")).unwrap();
        std::fs::write(fallback_git.join("bin").join("bash.exe"), b"").unwrap();

        let found = detect_git_bash_in(&[custom_git.join("cmd")], &[fallback_git], &[]);
        assert_eq!(found, Some(expected));
    }

    #[test]
    fn detects_git_bash_from_standard_install_roots_including_usr_bin() {
        let dir = tempfile::tempdir().unwrap();
        let git_root = dir.path().join("Git");
        std::fs::create_dir_all(git_root.join("usr").join("bin")).unwrap();
        let expected = git_root.join("usr").join("bin").join("bash.exe");
        std::fs::write(&expected, b"").unwrap();

        let found = detect_git_bash_in(&[], &[git_root], &[]);
        assert_eq!(found, Some(expected));
    }

    #[test]
    fn ignores_wsl_system32_and_windowsapps_bash_stubs() {
        let dir = tempfile::tempdir().unwrap();
        let windows_dir = dir.path().join("Windows");
        let sys32 = windows_dir.join("System32");
        let winapps = dir
            .path()
            .join("Local")
            .join("Microsoft")
            .join("WindowsApps");
        std::fs::create_dir_all(&sys32).unwrap();
        std::fs::create_dir_all(&winapps).unwrap();
        std::fs::write(sys32.join("bash.exe"), b"").unwrap();
        std::fs::write(winapps.join("bash.exe"), b"").unwrap();

        let found = detect_git_bash_in(&[sys32, winapps], &[], &[windows_dir]);
        assert_eq!(found, None);
    }

    #[test]
    fn returns_none_when_no_git_environment_is_present() {
        let dir = tempfile::tempdir().unwrap();
        let found = detect_git_bash_in(&[dir.path().to_path_buf()], &[dir.path().join("Git")], &[]);
        assert_eq!(found, None);
    }
}
