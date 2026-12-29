//! `find` — locate paths by glob.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::search::{Results, Search, search_output};
use crate::runner::CommandRunner;
use crate::tool::{Tool, ToolContext, ToolOutput};
use crate::truncate::Limits;

/// Most paths one search returns.
const DEFAULT_LIMIT: usize = 1000;

/// Finds paths with `find`.
#[derive(Clone)]
pub struct FindTool {
    runner: Arc<dyn CommandRunner>,
    limits: Limits,
    default_limit: usize,
}

impl FindTool {
    /// A finder that shells out to `find`.
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            limits: Limits::default(),
            default_limit: DEFAULT_LIMIT,
        }
    }

    /// A finder with its own output budget.
    pub fn with_limits(mut self, limits: Limits, default_limit: usize) -> Self {
        self.limits = limits;
        self.default_limit = default_limit;
        self
    }
}

#[async_trait]
impl Tool for FindTool {
    fn name(&self) -> &str {
        "find"
    }

    fn description(&self) -> &str {
        "Find files and directories by glob pattern using `find`, returning paths. `.git` \
         directories are skipped. Use `grep` to search what is inside files."
    }

    fn guideline(&self) -> Option<&'static str> {
        Some(
            "`find` matches *paths* by glob. When you need to search what is inside files, use \
             `grep` instead.",
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob to match, e.g. '*.rs', '**/*.test.ts' or 'src/**'",
                },
                "path": {
                    "type": "string",
                    "description": "Directory to search in (default: the session directory)",
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of paths to return (default: 1000)",
                },
            },
            "required": ["pattern"],
        })
    }

    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        let Results {
            pattern,
            path: search_path,
            limit,
            output,
        } = match Search::Paths
            .execute(&input, self.default_limit, self.runner.as_ref(), ctx)
            .await
        {
            Ok(results) => results,
            Err(error) => return error,
        };

        let normalized = pattern.replace('\\', "/");
        let normalized = normalized.trim_start_matches("./");
        let matcher = if normalized.contains('/') {
            let glob = if normalized.starts_with('/') || normalized.starts_with("**/") {
                normalized.to_owned()
            } else {
                format!("**/{normalized}")
            };
            match glob::Pattern::new(&glob) {
                Ok(pattern) => Some(pattern),
                Err(error) => return ToolOutput::error(format!("invalid glob: {error}")),
            }
        } else {
            None
        };
        let options = glob::MatchOptions {
            require_literal_separator: true,
            ..glob::MatchOptions::new()
        };
        let mut paths: Vec<&str> = output
            .stdout
            .lines()
            .map(str::trim)
            .map(|line| line.strip_prefix("./").unwrap_or(line))
            .filter(|line| !line.is_empty() && *line != ".")
            .filter(|path| {
                matcher
                    .as_ref()
                    .is_none_or(|glob| glob.matches_with(path, options))
            })
            .collect();
        paths.sort_by_cached_key(|path| path.to_lowercase());

        if paths.is_empty() {
            if output.truncated {
                return ToolOutput::ok(
                    "[search output truncated at the 2 MiB capture limit; narrow the query]",
                );
            }
            return ToolOutput::ok(format!("no paths match `{pattern}` in {search_path}"));
        }

        let capped = paths.len() > limit;
        paths.truncate(limit);
        search_output(
            &paths.join("\n"),
            self.limits,
            capped.then(|| format!("stopped at {limit} paths; raise `limit` for more")),
            output.truncated,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::CommandOutput;
    use crate::runner::tests::StubRunner;
    use crate::tools::search::find_args;
    use crate::tools::test_dir;
    use std::path::Path;

    fn tool(paths: &[&str]) -> FindTool {
        let stdout = paths.join("\n");
        FindTool::new(Arc::new(StubRunner(CommandOutput {
            stdout,
            code: Some(0),
            ..Default::default()
        })))
    }

    fn context(dir: &Path) -> ToolContext {
        ToolContext::new(dir, dir)
    }

    #[test]
    fn a_plain_glob_uses_name_and_prunes_git() {
        assert_eq!(
            find_args("*.rs", "."),
            vec![
                ".", "(", "-name", ".git", "-prune", ")", "-o", "(", "-name", "*.rs", "-print", ")"
            ]
        );
    }

    #[test]
    fn a_flag_like_path_is_prefixed_safely() {
        let args = find_args("*.rs", "-weird");
        assert_eq!(args[0], "./-weird");
    }

    #[test]
    fn recursive_globs_filter_by_basename_before_capture() {
        let args = find_args("src/**/main.rs", ".");
        assert!(args.windows(2).any(|pair| pair == ["-name", "main.rs"]));
    }

    #[test]
    fn leading_double_star_reduces_to_name_match() {
        let args = find_args("**/*.test.ts", ".");
        assert!(args.contains(&"-name".to_string()), "{args:?}");
        assert!(args.contains(&"*.test.ts".to_string()), "{args:?}");
    }

    #[tokio::test]
    async fn paths_come_back_sorted_without_leading_dot_slash() {
        let dir = test_dir("find-sorted");
        let result = tool(&["./src/b.rs", "./src/a.rs", "./Cargo.toml", "."])
            .run(json!({ "pattern": "*.rs" }), &context(&dir))
            .await;

        assert!(!result.is_error, "{}", result.text);
        assert_eq!(result.text, "Cargo.toml\nsrc/a.rs\nsrc/b.rs");
    }

    #[tokio::test]
    async fn nothing_found_is_an_answer_not_a_failure() {
        let dir = test_dir("find-none");
        let result = tool(&[])
            .run(json!({ "pattern": "*.zzz" }), &context(&dir))
            .await;

        assert!(!result.is_error, "{}", result.text);
        assert!(result.text.contains("no paths match"), "{}", result.text);
    }

    #[tokio::test]
    async fn the_limit_is_reported_with_a_way_past_it() {
        let dir = test_dir("find-limit");
        let result = tool(&["a", "b", "c"])
            .run(json!({ "pattern": "*", "limit": 2 }), &context(&dir))
            .await;

        assert!(result.text.starts_with("a\nb\n"), "{}", result.text);
        assert!(!result.text.contains("\nc\n"), "{}", result.text);
        assert!(result.text.contains("raise `limit`"), "{}", result.text);
    }

    #[tokio::test]
    async fn a_failure_is_reported_with_finds_own_wording() {
        let dir = test_dir("find-failure");
        let tool = FindTool::new(Arc::new(StubRunner(CommandOutput {
            stderr: "find: invalid predicate".to_string(),
            code: Some(1),
            ..Default::default()
        })));

        let result = tool.run(json!({ "pattern": "[" }), &context(&dir)).await;

        assert!(result.is_error);
        assert!(result.text.contains("invalid predicate"), "{}", result.text);
    }

    #[tokio::test]
    async fn searching_somewhere_that_is_not_there_is_refused_before_running_find() {
        let dir = test_dir("find-missing-path");
        let result = tool(&[])
            .run(json!({ "pattern": "*", "path": "nope" }), &context(&dir))
            .await;

        assert!(result.is_error);
        assert!(result.text.contains("does not exist"), "{}", result.text);
    }

    #[test]
    fn the_declaration_requires_a_pattern() {
        let tool = tool(&[]);
        assert_eq!(tool.name(), "find");
        assert_eq!(tool.parameters()["required"][0], "pattern");
    }

    #[tokio::test]
    async fn live_find_locates_files_and_skips_git_dir() {
        if cfg!(windows) && !crate::has_git_bash() {
            return;
        }
        let dir = test_dir("find-live");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("src").join("nested")).unwrap();
        std::fs::write(dir.join(".git").join("ignored.rs"), "").unwrap();
        std::fs::write(dir.join("src").join("main.rs"), "").unwrap();
        std::fs::write(dir.join("src").join("nested").join("mod.rs"), "").unwrap();
        std::fs::write(dir.join("README.md"), "").unwrap();

        let result = FindTool::new(Arc::new(crate::LocalRunner))
            .run(json!({ "pattern": "src/**/*.rs" }), &context(&dir))
            .await;

        assert!(!result.is_error, "{}", result.text);
        assert_eq!(result.text, "src/main.rs\nsrc/nested/mod.rs");
        std::fs::write(dir.join("src/notmain.rs"), "").unwrap();
        std::fs::write(dir.join("src/nested/notmain.rs"), "").unwrap();
        std::fs::write(dir.join("src/nested/main.rs"), "").unwrap();
        let result = FindTool::new(Arc::new(crate::LocalRunner))
            .run(json!({ "pattern": "src/**/main.rs" }), &context(&dir))
            .await;
        assert_eq!(result.text, "src/main.rs\nsrc/nested/main.rs");
    }
}
