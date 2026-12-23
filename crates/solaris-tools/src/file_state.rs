//! Per-session file read/write state for stale-read and read-before-edit guards.
//!
//! Tracks SHA-256 fingerprints of files observed via `read`, `edit`, or `write`
//! in the current session so an agent cannot silently overwrite user edits made
//! between turns or blindly modify an existing file without reading it first.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use sha2::{Digest, Sha256};

fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn key_for(path: &Path) -> PathBuf {
    crate::filesystem::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Shared session-scoped tracker of file contents last observed by tools.
#[derive(Debug, Default)]
pub struct ReadFileState {
    files: RwLock<HashMap<PathBuf, [u8; 32]>>,
}

impl ReadFileState {
    /// Create an empty file state tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `path` was observed or written with `bytes`.
    pub fn record(&self, path: &Path, bytes: &[u8]) {
        let key = key_for(path);
        let digest = hash_bytes(bytes);
        self.files
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, digest);
    }

    /// Verify that mutating `path` is safe against the session's observed state.
    ///
    /// - Creating a brand-new file (`current_bytes == None`) is always allowed.
    /// - Editing or overwriting an existing file requires that the file was
    ///   previously read or written in this session and that its on-disk bytes
    ///   have not changed externally since then.
    pub fn check_before_mutate(
        &self,
        path: &Path,
        display_path: &str,
        current_bytes: Option<&[u8]>,
        is_edit: bool,
    ) -> Result<(), String> {
        let Some(bytes) = current_bytes else {
            return Ok(());
        };
        let key = key_for(path);
        let verb = if is_edit { "editing" } else { "overwriting" };
        let recorded = self
            .files
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .copied();
        let Some(expected) = recorded else {
            return Err(format!(
                "{display_path} has not been read in this session — call `read` before {verb} an existing file"
            ));
        };
        if hash_bytes(bytes) != expected {
            return Err(format!(
                "{display_path} changed on disk since it was last read — call `read` again before {verb}"
            ));
        }
        Ok(())
    }

    /// Forget all tracked files (for example when clearing a conversation).
    pub fn clear(&self) {
        self.files
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_read_before_mutate_and_detects_external_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").expect("seed");

        let state = ReadFileState::new();

        // Creating a non-existent file is allowed without prior read.
        assert!(
            state
                .check_before_mutate(&dir.path().join("new.rs"), "new.rs", None, false)
                .is_ok()
        );

        // Editing or overwriting an unread existing file is rejected.
        let err = state
            .check_before_mutate(&file, "demo.rs", Some(b"fn main() {}\n"), true)
            .expect_err("unread file must fail");
        assert!(err.contains("has not been read"), "{err}");

        // After reading, mutation is allowed while bytes match.
        state.record(&file, b"fn main() {}\n");
        assert!(
            state
                .check_before_mutate(&file, "demo.rs", Some(b"fn main() {}\n"), true)
                .is_ok()
        );

        // External disk change invalidates the recorded fingerprint.
        let stale = state
            .check_before_mutate(
                &file,
                "demo.rs",
                Some(b"fn main() { /* edited */ }\n"),
                false,
            )
            .expect_err("external modification must fail");
        assert!(stale.contains("changed on disk"), "{stale}");
    }
}
