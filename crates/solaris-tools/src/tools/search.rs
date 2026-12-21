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
            Self::Paths => ("fd", "fd", fd_args(&pattern, &path)),
            Self::Contents => ("rg", "ripgrep", grep_args(input, &pattern, &path)?),
        };
        let limit = optional_count_arg(input, "limit")?.unwrap_or(default_limit);
        if !path_utils::exists(&path_utils::resolve(&ctx.cwd, &path)).await {
            return Err(ToolOutput::error(format!("{path} does not exist")));
        }
        let output = runner
            .run(program, &args, ctx)
            .await
            .map_err(ToolOutput::error)?;
        // Only ripgrep uses exit code 1 for a successful search with no matches.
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

/// The fd invocation for one search.
///
/// `--no-require-git` is always passed so a `.gitignore` is honoured in a plain
/// directory too: a person who wrote one there meant it.
pub(super) fn fd_args(pattern: &str, search_path: &str) -> Vec<String> {
    let mut args = vec![
        "--color=never".to_string(),
        "--hidden".to_string(),
        "--exclude".to_string(),
        ".git".to_string(),
        "--no-require-git".to_string(),
        "--glob".to_string(),
    ];
    // fd matches a glob against the file name unless told to consider the whole
    // path, which is what a pattern containing a path separator is asking for.
    if pattern.contains('/') || pattern.contains('\\') {
        args.push("--full-path".to_string());
    }
    // `--` so a pattern or path that starts with `-` is never parsed as a flag
    // (for example, `fd --exec=...`).
    args.push("--".to_string());
    args.push(pattern.to_string());
    args.push(search_path.to_string());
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
    Ok(ripgrep_args(
        pattern,
        path,
        glob.as_deref(),
        ignore_case,
        literal,
        usize::try_from(context).unwrap_or(usize::MAX),
    ))
}

/// The ripgrep invocation for one search.
///
/// `--hidden` includes dotfiles but leaves `.gitignore` in force, which is what
/// a person means by "search the project".
pub(super) fn ripgrep_args(
    pattern: &str,
    search_path: &str,
    glob: Option<&str>,
    ignore_case: bool,
    literal: bool,
    context: usize,
) -> Vec<String> {
    let mut args = vec![
        "--json".to_string(),
        "--line-number".to_string(),
        "--color=never".to_string(),
        "--hidden".to_string(),
        "--no-require-git".to_string(),
        "--glob=!.git".to_string(),
    ];
    if ignore_case {
        args.push("--ignore-case".to_string());
    }
    if literal {
        args.push("--fixed-strings".to_string());
    }
    if let Some(glob) = glob {
        args.push(format!("--glob={glob}"));
    }
    if context > 0 {
        args.push("--context".to_string());
        args.push(context.to_string());
    }
    // `--` so a pattern that starts with `-` is still a pattern.
    args.push("--".to_string());
    args.push(pattern.to_string());
    args.push(search_path.to_string());
    args
}
