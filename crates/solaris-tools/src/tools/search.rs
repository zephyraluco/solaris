//! Shared validation, process execution and output limits for local searches.
use crate::{
    ToolContext, ToolOutput, path_utils,
    runner::{CommandOutput, CommandRunner},
    tool::{optional_count_arg, optional_string_arg, string_arg},
    truncate::{Limits, head},
};
use serde_json::Value;

#[derive(Clone, Copy)]
pub(super) enum Search {
    Paths,
    Contents,
}

pub(super) struct Results {
    pub pattern: String,
    pub path: String,
    pub limit: usize,
    pub output: CommandOutput,
}

impl Search {
    pub async fn execute(
        self,
        input: &Value,
        default_limit: usize,
        runner: &dyn CommandRunner,
        ctx: &ToolContext,
    ) -> Result<Results, ToolOutput> {
        let pattern = string_arg(input, "pattern")?;
        let path = optional_string_arg(input, "path")?.unwrap_or_else(|| ".".into());
        let (program, label, args) = match self {
            Self::Paths => ("find", "find", find_args(&pattern, &path)),
            Self::Contents => ("grep", "grep", grep_args(input, &pattern, &path)?),
        };
        let limit = optional_count_arg(input, "limit")?.unwrap_or(default_limit);
        if !path_utils::exists(&path_utils::resolve(&ctx.cwd, &path)).await {
            return Err(ToolOutput::error(format!("{path} does not exist")));
        }
        let output = runner
            .run(program, &args, ctx)
            .await
            .map_err(ToolOutput::error)?;
        // `grep` exits with code 1 when no lines matched; that is not an error.
        let no_matches = matches!(self, Self::Contents) && output.code == Some(1);
        if !output.succeeded() && !no_matches {
            return Err(ToolOutput::error(format!(
                "{label} failed: {}",
                output.failure_message()
            )));
        }
        Ok(Results {
            pattern,
            path,
            limit,
            output,
        })
    }
}

pub(super) fn search_output(
    listing: &str,
    limits: Limits,
    capped: Option<String>,
    truncated: bool,
) -> ToolOutput {
    let result = head(listing, limits);
    let capture = truncated
        .then(|| "search output truncated at the 2 MiB capture limit; narrow the query".to_owned());
    let notices: Vec<_> = [capped, capture, result.notice(limits)]
        .into_iter()
        .flatten()
        .collect();
    let mut text = result.content;
    if !notices.is_empty() {
        text.push_str(&format!("\n\n[{}]", notices.join(". ")));
    }
    ToolOutput::ok(text)
}

fn search_root(path: &str) -> String {
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    }
}

/// Normalize a search root for `find` so paths starting with `-`, `!`, `(`, or
/// `)` are never parsed as predicates.
fn safe_find_path(search_path: &str) -> String {
    let normalized = search_root(search_path);
    if normalized.starts_with(['-', '!', '(', ')']) {
        format!("./{normalized}")
    } else {
        normalized
    }
}

/// The `find` invocation for one glob search, pruning `.git`.
pub(super) fn find_args(pattern: &str, search_path: &str) -> Vec<String> {
    let mut args = vec![
        safe_find_path(search_path),
        "(".to_string(),
        "-name".to_string(),
        ".git".to_string(),
        "-prune".to_string(),
        ")".to_string(),
        "-o".to_string(),
        "(".to_string(),
    ];

    // Narrow candidates before the output cap. find -path lets '*' cross
    // separators, so the caller checks directory components separately.
    let normalized = pattern.replace('\\', "/");
    let basename = normalized.rsplit('/').next().unwrap_or("*");
    args.push("-name".to_string());
    args.push(basename.to_string());
    args.push("-print".to_string());
    args.push(")".to_string());
    args
}

fn grep_args(input: &Value, pattern: &str, path: &str) -> Result<Vec<String>, ToolOutput> {
    use crate::tool::{optional_bool_arg, optional_string_arg};
    let glob = optional_string_arg(input, "glob")?;
    let ignore_case = optional_bool_arg(input, "ignoreCase")?.unwrap_or(false);
    let literal = optional_bool_arg(input, "literal")?.unwrap_or(false);
    let context = match input.get("context") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| ToolOutput::error("`context` must be a non-negative integer"))?,
    };
    Ok(grep_cmd_args(
        pattern,
        path,
        glob.as_deref(),
        ignore_case,
        literal,
        usize::try_from(context).unwrap_or(usize::MAX),
    ))
}

/// The standard `grep` invocation for one search.
///
/// Uses `-rnHI` (recursive, line numbers, always show filename, skip binary
/// files), `--color=never`, and `--exclude-dir=.git`. Compatible with both GNU
/// `grep` (Linux / Windows Git Bash) and BSD `grep` (macOS).
pub(super) fn grep_cmd_args(
    pattern: &str,
    search_path: &str,
    glob: Option<&str>,
    ignore_case: bool,
    literal: bool,
    context: usize,
) -> Vec<String> {
    let mut args = vec![
        "-r".to_string(),
        "-n".to_string(),
        "-H".to_string(),
        "--null".to_string(),
        "-I".to_string(),
        "--color=never".to_string(),
        "--exclude-dir=.git".to_string(),
    ];
    if literal {
        args.push("-F".to_string());
    } else {
        args.push("-E".to_string());
    }
    if ignore_case {
        args.push("-i".to_string());
    }
    if let Some(glob) = glob.and_then(normalize_grep_include) {
        args.push(format!("--include={glob}"));
    }
    if context > 0 {
        args.push("-C".to_string());
        args.push(context.to_string());
    }
    // `-e` keeps a pattern that starts with `-` from being parsed as a flag,
    // and `--` protects the search path the same way.
    args.push("-e".to_string());
    args.push(pattern.to_string());
    args.push("--".to_string());
    args.push(search_root(search_path));
    args
}

/// GNU/BSD `grep --include` matches file basenames; strip leading path
/// components such as `**/` so patterns like `**/*.rs` work as expected.
fn normalize_grep_include(raw: &str) -> Option<String> {
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty() {
        return None;
    }
    let basename = normalized.rsplit('/').next().unwrap_or(&normalized);
    (!basename.is_empty()).then(|| basename.to_string())
}

#[cfg(unix)]
#[test]
fn unix_search_roots_preserve_literal_backslashes() {
    let root = r"a\b";
    let grep = grep_cmd_args("needle", root, None, false, false, 0);
    assert_eq!(grep.last().unwrap(), root);
    assert_eq!(find_args("*", root)[0], root);
}
