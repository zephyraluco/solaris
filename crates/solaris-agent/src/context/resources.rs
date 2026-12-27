//! Minimal, reloadable filesystem resources shared by the application and agent.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::{SkillRoot, SkillSource, SkillWarning, Skills};

/// An instruction file with its source retained for the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptFile {
    /// Absolute source path.
    pub path: PathBuf,
    /// Instructions read from the file.
    pub content: String,
}

/// User and project instructions appended to the built-in prompt.
#[derive(Debug, Clone, Default)]
pub struct PromptContext {
    /// Model-visible path strings prepared during resource loading.
    pub model_paths: BTreeMap<PathBuf, String>,
    /// Global instructions followed by ancestor and working-directory rules.
    pub project_rules: Vec<PromptFile>,
    /// User APPEND_SYSTEM.md followed by project APPEND_SYSTEM.md.
    pub append_system: Vec<PromptFile>,
}

impl PromptContext {
    pub fn prepare_paths(&mut self, cwd: &Path) {
        for path in std::iter::once(cwd).chain(
            self.project_rules
                .iter()
                .chain(&self.append_system)
                .map(|file| file.path.as_path()),
        ) {
            self.model_paths
                .entry(path.to_path_buf())
                .or_insert_with(|| solaris_tools::environment::display_path(path));
        }
    }

    pub(crate) fn model_path(&self, path: &Path) -> String {
        self.model_paths
            .get(path)
            .cloned()
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    }
}

/// One consistent view of the resources advertised to the model and user.
#[derive(Debug, Clone, Default)]
pub struct ResourceSnapshot {
    /// Discovered skills, including explicitly invoked ones.
    pub skills: Skills,
    /// Instructions used to build the system prompt.
    pub prompt: PromptContext,
    /// Lifecycle hooks loaded from user and project `hooks.json`.
    pub hooks: crate::LifecycleHooks,
    /// Nonfatal instruction-file diagnostics. Skill diagnostics live in skills.
    pub warnings: Vec<SkillWarning>,
}

/// Locations to load at startup and again on /reload.
#[derive(Debug, Clone)]
pub struct ResourcePaths {
    /// Working directory; all relative configured paths resolve here.
    pub cwd: PathBuf,
    /// Solaris user configuration directory.
    pub config_dir: Option<PathBuf>,
    /// Home containing the shared .agents/skills directory.
    pub home_dir: Option<PathBuf>,
    /// Additional skill files or directories, in CLI order.
    pub extra_skills: Vec<PathBuf>,
}

impl ResourcePaths {
    /// Load a new snapshot. A missing working directory is a structural failure;
    /// individual bad resource files instead produce diagnostics.
    pub fn load(&self) -> std::io::Result<ResourceSnapshot> {
        let cwd = std::path::absolute(&self.cwd)?;
        // Do not replace a good snapshot with an empty one after losing access
        // to the directory the session is meant to operate in.
        std::fs::read_dir(&cwd)?;
        let config = self
            .config_dir
            .as_deref()
            .map(|path| absolute_from(&cwd, path));
        let ancestors = project_ancestors(&cwd);
        let mut roots = Vec::new();
        if let Some(dir) = &config {
            roots.push(SkillRoot::new(dir.join("skills"), SkillSource::User));
        }
        if let Some(home) = &self.home_dir {
            roots.push(SkillRoot::new(
                absolute_from(&cwd, home).join(".agents/skills"),
                SkillSource::User,
            ));
        }
        roots.push(SkillRoot::new(
            cwd.join(".solaris/skills"),
            SkillSource::Project,
        ));
        // Nearest project definition wins; global skills keep their precedence.
        roots.extend(
            ancestors
                .iter()
                .map(|dir| SkillRoot::new(dir.join(".agents/skills"), SkillSource::Project)),
        );
        let extra: Vec<_> = self
            .extra_skills
            .iter()
            .map(|path| absolute_from(&cwd, path))
            .collect();
        let mut snapshot = ResourceSnapshot {
            skills: Skills::load(&roots, &extra),
            ..Default::default()
        };

        let mut seen = BTreeSet::new();
        if let Some(dir) = &config {
            load_rule(
                dir,
                &mut snapshot.prompt.project_rules,
                &mut seen,
                &mut snapshot.warnings,
            );
        }
        for dir in ancestors.iter().rev() {
            load_rule(
                dir,
                &mut snapshot.prompt.project_rules,
                &mut seen,
                &mut snapshot.warnings,
            );
        }
        // Addenda are a distinct layer, with independent source deduplication.
        seen.clear();
        if let Some(dir) = &config {
            load_file(
                &dir.join("APPEND_SYSTEM.md"),
                &mut snapshot.prompt.append_system,
                &mut seen,
                &mut snapshot.warnings,
            );
        }
        load_file(
            &cwd.join(".solaris/APPEND_SYSTEM.md"),
            &mut snapshot.prompt.append_system,
            &mut seen,
            &mut snapshot.warnings,
        );

        seen.clear();
        if let Some(dir) = &config {
            load_hooks(
                &dir.join("hooks.json"),
                &mut snapshot.hooks,
                &mut seen,
                &mut snapshot.warnings,
            );
        }
        load_hooks(
            &cwd.join(".solaris/hooks.json"),
            &mut snapshot.hooks,
            &mut seen,
            &mut snapshot.warnings,
        );

        snapshot.prompt.prepare_paths(&cwd);
        Ok(snapshot)
    }
}

fn absolute_from(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Nearest directory first, stopping at the first repository marker. A .git
/// file counts too, for linked worktrees and submodules.
fn project_ancestors(cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for dir in cwd.ancestors() {
        dirs.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            break;
        }
    }
    dirs
}

fn load_rule(
    dir: &Path,
    files: &mut Vec<PromptFile>,
    seen: &mut BTreeSet<PathBuf>,
    warnings: &mut Vec<SkillWarning>,
) {
    for name in ["AGENTS.override.md", "AGENTS.md", "CLAUDE.md"] {
        let path = dir.join(name);
        if path.exists() {
            load_file(&path, files, seen, warnings);
            break;
        }
    }
}

fn load_file(
    path: &Path,
    files: &mut Vec<PromptFile>,
    seen: &mut BTreeSet<PathBuf>,
    warnings: &mut Vec<SkillWarning>,
) {
    if !path.exists() {
        return;
    }
    match std::fs::canonicalize(path).and_then(|real| {
        if seen.contains(&real) {
            return Ok(None);
        }
        let content = std::fs::read_to_string(path)?;
        seen.insert(real);
        Ok(Some(content))
    }) {
        Ok(Some(content)) => files.push(PromptFile {
            path: path.to_path_buf(),
            content: content
                .strip_prefix('\u{feff}')
                .unwrap_or(&content)
                .to_string(),
        }),
        Ok(None) => {}
        Err(error) => warnings.push(SkillWarning {
            path: path.to_path_buf(),
            message: format!("could not read instructions: {error}"),
        }),
    }
}

fn load_hooks(
    path: &Path,
    hooks: &mut crate::LifecycleHooks,
    seen: &mut BTreeSet<PathBuf>,
    warnings: &mut Vec<SkillWarning>,
) {
    if !path.exists() {
        return;
    }
    match std::fs::canonicalize(path).and_then(|real| {
        if !seen.insert(real) {
            return Ok(None);
        }
        let content = std::fs::read_to_string(path)?;
        Ok(Some(content))
    }) {
        Ok(Some(content)) => match serde_json::from_str::<crate::LifecycleHooks>(&content) {
            Ok(parsed) => hooks.extend(parsed),
            Err(error) => warnings.push(SkillWarning {
                path: path.to_path_buf(),
                message: format!("could not parse hooks.json: {error}"),
            }),
        },
        Ok(None) => {}
        Err(error) => warnings.push(SkillWarning {
            path: path.to_path_buf(),
            message: format!("could not read hooks.json: {error}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subdirectory_inherits_rules_and_nearest_skills_without_crossing_repo_root() {
        let root = std::env::temp_dir().join(format!("solaris-resources-{}", std::process::id()));
        let repo = root.join("repo");
        let cwd = repo.join("src");
        let user = root.join("user");
        for dir in [
            &cwd,
            &user,
            &repo.join(".git"),
            &repo.join(".agents/skills/test"),
            &cwd.join(".agents/skills/test"),
            &cwd.join(".solaris"),
        ] {
            std::fs::create_dir_all(dir).expect("directory");
        }
        for (path, text) in [
            (root.join("AGENTS.md"), "outside"),
            (user.join("AGENTS.md"), "global"),
            (repo.join("AGENTS.md"), "repo"),
            (cwd.join("AGENTS.override.md"), "override"),
            (cwd.join("AGENTS.md"), "shadowed"),
            (user.join("APPEND_SYSTEM.md"), "user addendum"),
            (cwd.join(".solaris/APPEND_SYSTEM.md"), "project addendum"),
            (
                repo.join(".agents/skills/test/SKILL.md"),
                "---\ndescription: ancestor\n---\nOld",
            ),
            (
                cwd.join(".agents/skills/test/SKILL.md"),
                "---\ndescription: nearest\n---\nNew",
            ),
        ] {
            std::fs::write(path, text).expect("file");
        }
        let paths = ResourcePaths {
            cwd,
            config_dir: Some(user),
            home_dir: None,
            extra_skills: Vec::new(),
        };
        let snapshot = paths.load().expect("resources");
        assert_eq!(
            snapshot
                .prompt
                .project_rules
                .iter()
                .map(|file| file.content.as_str())
                .collect::<Vec<_>>(),
            ["global", "repo", "override"]
        );
        assert_eq!(
            snapshot
                .prompt
                .append_system
                .iter()
                .map(|file| file.content.as_str())
                .collect::<Vec<_>>(),
            ["user addendum", "project addendum"]
        );
        assert_eq!(
            snapshot.skills.get("test").expect("skill").description(),
            "nearest"
        );
        std::fs::write(paths.cwd.join("AGENTS.override.md"), "updated").expect("update");
        assert_eq!(
            paths
                .load()
                .expect("reload")
                .prompt
                .project_rules
                .last()
                .expect("rule")
                .content,
            "updated"
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }
    #[test]
    fn prepared_path_text_is_retained_in_the_resource_snapshot() {
        let cwd = PathBuf::from("/workspace");
        let mut context = PromptContext::default();
        context
            .model_paths
            .insert(cwd.clone(), "/prepared/workspace".into());
        context.prepare_paths(&cwd);
        assert_eq!(context.model_path(&cwd), "/prepared/workspace");
    }

    #[test]
    fn loads_global_and_project_hooks_json_in_order_and_warns_on_invalid_json() {
        let root = tempfile::tempdir().expect("tempdir");
        let user = root.path().join("user");
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&user).expect("user dir");
        std::fs::create_dir_all(cwd.join(".solaris")).expect("project .solaris");

        std::fs::write(
            user.join("hooks.json"),
            r#"{"PreToolUse":[{"matcher":"bash","command":"echo global"}]}"#,
        )
        .expect("write user hooks");
        std::fs::write(
            cwd.join(".solaris/hooks.json"),
            r#"{"PreToolUse":[{"matcher":"edit","command":"echo project"}],"Stop":[{"command":"echo check"}]}"#,
        )
        .expect("write project hooks");

        let paths = ResourcePaths {
            cwd: cwd.clone(),
            config_dir: Some(user),
            home_dir: None,
            extra_skills: Vec::new(),
        };
        let snapshot = paths.load().expect("load resources");
        assert_eq!(snapshot.hooks.pre_tool_use.len(), 2);
        assert_eq!(snapshot.hooks.pre_tool_use[0].command, "echo global");
        assert_eq!(snapshot.hooks.pre_tool_use[1].command, "echo project");
        assert_eq!(snapshot.hooks.stop.len(), 1);
        assert!(snapshot.warnings.is_empty());

        // Malformed project hooks.json produces a non-fatal warning.
        std::fs::write(cwd.join(".solaris/hooks.json"), "{invalid json").expect("write bad json");
        let snapshot = paths.load().expect("load resources with warning");
        assert_eq!(snapshot.hooks.pre_tool_use.len(), 1);
        assert!(
            snapshot
                .warnings
                .iter()
                .any(|w| w.message.contains("hooks.json")),
            "expected hooks warning: {:?}",
            snapshot.warnings
        );
    }
}
