//! `grep` — search file contents.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::search::{Results, Search, search_output};
use crate::runner::CommandRunner;
use crate::tool::{Tool, ToolContext, ToolOutput};
use crate::truncate::Limits;

/// Most matches one search returns.
const DEFAULT_LIMIT: usize = 100;

/// Searches file contents with `grep`.
#[derive(Clone)]
pub struct GrepTool {
    runner: Arc<dyn CommandRunner>,
    limits: Limits,
    default_limit: usize,
}

impl GrepTool {
    /// A searcher that shells out to `grep`.
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            limits: Limits::default(),
            default_limit: DEFAULT_LIMIT,
        }
    }

    /// A searcher with its own output budget.
    pub fn with_limits(mut self, limits: Limits, default_limit: usize) -> Self {
        self.limits = limits;
        self.default_limit = default_limit;
        self
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents with `grep` and return matching lines as `path:line:text`. Binary \
         files and `.git` directories are skipped. Use `glob` to filter file names (e.g. '*.rs'), \
         and `literal` when the pattern contains regex characters that should be matched as plain \
         text."
    }

    fn guideline(&self) -> Option<&'static str> {
        Some(
            "Narrow the search with `glob` (which files) before widening `context`. Pass \
             `literal: true` when the pattern is text rather than a regex.",
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Extended regular expression to search for, or literal text with `literal`",
                },
                "path": {
                    "type": "string",
                    "description": "Directory or file to search (default: the session directory)",
                },
                "glob": {
                    "type": "string",
                    "description": "Only search files matching this filename glob, e.g. '*.rs'",
                },
                "ignoreCase": {
                    "type": "boolean",
                    "description": "Match case-insensitively",
                },
                "literal": {
                    "type": "boolean",
                    "description": "Treat the pattern as literal text rather than a regex",
                },
                "context": {
                    "type": "integer",
                    "description": "Lines of context to show around each match",
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of matches to return (default: 100)",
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
        } = match Search::Contents
            .execute(&input, self.default_limit, self.runner.as_ref(), ctx)
            .await
        {
            Ok(results) => results,
            Err(error) => return error,
        };

        let (matches, capped) = parse_grep_output(&output.stdout, limit);
        if matches.is_empty() {
            if output.truncated {
                return ToolOutput::ok(
                    "[search output truncated at the 2 MiB capture limit before a complete match; narrow the query]",
                );
            }
            return ToolOutput::ok(format!("no matches for `{pattern}` in {search_path}"));
        }

        search_output(
            &matches.join("\n"),
            self.limits,
            capped.then(|| format!("stopped at {limit} matches; raise `limit` for more")),
            output.truncated,
        )
    }
}

/// With --null the filename ends at NUL. Only the separator after the
/// line number distinguishes a match from context.
fn parse_grep_output(stdout: &str, limit: usize) -> (Vec<String>, bool) {
    let mut lines = Vec::new();
    let mut matches = 0;
    let mut remaining = stdout;
    while let Some((path, tail)) = remaining.split_once('\0') {
        // Context groups are separated by a standalone "--" line.
        let path = path
            .strip_prefix("--\n")
            .or_else(|| path.strip_prefix("--\r\n"))
            .unwrap_or(path);
        let (record, rest) = tail.split_once('\n').unwrap_or((tail, ""));
        remaining = rest;
        let record = record.trim_end_matches('\r');
        let number_len = record.bytes().take_while(u8::is_ascii_digit).count();
        if number_len == 0 {
            continue;
        }
        let separator = match record.as_bytes().get(number_len) {
            Some(b':') => {
                if matches >= limit {
                    return (lines, true);
                }
                matches += 1;
                ':'
            }
            Some(b'-') => '-',
            _ => continue,
        };
        let path = path.strip_prefix("./").unwrap_or(path);
        lines.push(format!("{path}{separator}{record}"));
    }

    (lines, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::CommandOutput;
    use crate::runner::tests::StubRunner;
    use crate::tools::search::grep_cmd_args;
    use crate::tools::test_dir;
    use std::path::Path;

    fn tool(output: CommandOutput) -> GrepTool {
        GrepTool::new(Arc::new(StubRunner(output)))
    }

    fn ok(stdout: String) -> CommandOutput {
        CommandOutput {
            stdout,
            code: Some(0),
            ..Default::default()
        }
    }

    fn context(dir: &Path) -> ToolContext {
        ToolContext::new(dir, dir)
    }

    #[test]
    fn the_invocation_is_what_grep_expects() {
        let args = grep_cmd_args("fn main", "src", Some("**/*.rs"), true, true, 2);
        assert_eq!(
            args,
            vec![
                "-r",
                "-n",
                "-H",
                "--null",
                "-I",
                "--color=never",
                "--exclude-dir=.git",
                "-F",
                "-i",
                "--include=*.rs",
                "-C",
                "2",
                "-e",
                "fn main",
                "--",
                "src",
            ]
        );
    }

    #[test]
    fn a_pattern_that_looks_like_a_flag_is_still_a_pattern() {
        let args = grep_cmd_args("--version", ".", None, false, false, 0);
        let flag = args.iter().position(|arg| arg == "-e").expect("-e");
        assert_eq!(args[flag + 1], "--version");
    }

    #[test]
    fn grep_preserves_newlines_inside_filenames() {
        let (lines, _) = parse_grep_output("./foo\nbar.rs\x001:needle\n--\n./a\x002:hit\n", 10);
        assert_eq!(lines, ["foo\nbar.rs:1:needle", "a:2:hit"]);
    }

    #[test]
    fn single_letter_filenames_keep_their_matches() {
        let (lines, capped) = parse_grep_output("./a\x001:needle\n", 10);
        assert_eq!(lines, ["a:1:needle"]);
        assert!(!capped);
    }

    #[test]
    fn matches_and_context_are_rendered_and_windows_drives_are_handled() {
        let stdout = "\
./src/a.rs\x003:fn main() {\n\
./src/a.rs\x004-    body:80:ok\n\
--\n\
C:\\repo\\my-file.rs\x009:fn main() {\n";
        let (lines, capped) = parse_grep_output(stdout, 10);

        assert_eq!(
            lines,
            vec![
                "src/a.rs:3:fn main() {",
                "src/a.rs-4-    body:80:ok",
                "C:\\repo\\my-file.rs:9:fn main() {",
            ]
        );
        assert!(!capped);
    }

    #[test]
    fn the_limit_counts_matches_and_reports_that_it_cut() {
        let stdout = (1..=5)
            .map(|line| format!("a.rs\x00{line}:hit"))
            .collect::<Vec<_>>()
            .join("\n");
        let (lines, capped) = parse_grep_output(&stdout, 2);

        assert_eq!(lines.len(), 2);
        assert!(capped);
    }

    #[tokio::test]
    async fn a_match_comes_back_as_a_line() {
        let dir = test_dir("grep-match");
        let output = ok("src/a.rs\x003:fn main() {\n".to_string());

        let result = tool(output)
            .run(json!({ "pattern": "fn main" }), &context(&dir))
            .await;

        assert!(!result.is_error, "{}", result.text);
        assert_eq!(result.text, "src/a.rs:3:fn main() {");
    }

    #[tokio::test]
    async fn nothing_matched_is_an_answer_not_a_failure() {
        let dir = test_dir("grep-none");
        let output = CommandOutput {
            code: Some(1),
            ..Default::default()
        };

        let result = tool(output)
            .run(json!({ "pattern": "nothing" }), &context(&dir))
            .await;

        assert!(!result.is_error, "{}", result.text);
        assert!(result.text.contains("no matches"), "{}", result.text);
    }

    #[tokio::test]
    async fn a_bad_pattern_is_reported_with_greps_own_wording() {
        let dir = test_dir("grep-bad");
        let output = CommandOutput {
            stderr: "grep: Unmatched ( or \\(".to_string(),
            code: Some(2),
            ..Default::default()
        };

        let result = tool(output)
            .run(json!({ "pattern": "(" }), &context(&dir))
            .await;

        assert!(result.is_error);
        assert!(result.text.contains("Unmatched"), "{}", result.text);
    }

    #[tokio::test]
    async fn a_missing_grep_explains_how_to_get_it() {
        struct Missing;
        #[async_trait]
        impl CommandRunner for Missing {
            async fn run(
                &self,
                program: &str,
                _args: &[String],
                _ctx: &ToolContext,
            ) -> Result<CommandOutput, String> {
                Err(format!(
                    "`{program}` was not found on PATH — install it and try again"
                ))
            }
        }

        let dir = test_dir("grep-missing");
        let result = GrepTool::new(Arc::new(Missing))
            .run(json!({ "pattern": "x" }), &context(&dir))
            .await;

        assert!(result.is_error);
        assert!(result.text.contains("PATH"), "{}", result.text);
    }

    #[tokio::test]
    async fn searching_somewhere_that_is_not_there_is_refused_before_running_grep() {
        let dir = test_dir("grep-missing-path");
        let result = tool(CommandOutput::default())
            .run(json!({ "pattern": "x", "path": "nope" }), &context(&dir))
            .await;

        assert!(result.is_error);
        assert!(result.text.contains("does not exist"), "{}", result.text);
    }

    #[test]
    fn the_declaration_requires_a_pattern() {
        let tool = tool(CommandOutput::default());
        assert_eq!(tool.name(), "grep");
        assert_eq!(tool.parameters()["required"][0], "pattern");
    }

    #[tokio::test]
    async fn dated_filenames_respect_the_match_limit() {
        if cfg!(windows) && !crate::has_git_bash() {
            return;
        }
        let dir = test_dir("grep-dated");
        std::fs::write(dir.join("report-2026-01.txt"), "hit one\nhit two\n").unwrap();
        let result = GrepTool::new(Arc::new(crate::LocalRunner))
            .run(json!({"pattern": "hit", "limit": 1}), &context(&dir))
            .await;
        assert!(
            result.text.contains("report-2026-01.txt:1:hit one"),
            "{}",
            result.text
        );
        assert!(!result.text.contains("hit two"), "{}", result.text);
        assert!(result.text.contains("stopped at 1"), "{}", result.text);
    }

    #[tokio::test]
    async fn live_grep_searches_files_and_skips_git_dir() {
        if cfg!(windows) && !crate::has_git_bash() {
            return;
        }
        let dir = test_dir("grep-live");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join(".git").join("config"), "needle_token\n").unwrap();
        std::fs::write(dir.join("src").join("lib.rs"), "pub fn needle_token() {}\n").unwrap();
        std::fs::write(dir.join("src").join("note.txt"), "needle_token\n").unwrap();

        let result = GrepTool::new(Arc::new(crate::LocalRunner))
            .run(
                json!({ "pattern": "needle_token", "glob": "*.rs" }),
                &context(&dir),
            )
            .await;

        assert!(!result.is_error, "{}", result.text);
        assert!(
            result.text.contains("src/lib.rs:1:pub fn needle_token()"),
            "{}",
            result.text
        );
        assert!(!result.text.contains(".git"), "{}", result.text);
        assert!(!result.text.contains("note.txt"), "{}", result.text);
    }
}
