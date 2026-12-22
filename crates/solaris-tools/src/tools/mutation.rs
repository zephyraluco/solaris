//! Blocking filesystem operations shared by edit and write under the mutation lock.
use crate::{ToolContext, ToolOutput};
use std::path::{Path, PathBuf};

pub(super) async fn read_before_change(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || crate::changes::read_optional(&path))
        .await
        .map_err(std::io::Error::other)?
}

// Both edit and write hold the mutation lock across the read and commit.
pub(super) async fn commit_change(
    target: PathBuf,
    before: Option<Vec<u8>>,
    after: String,
    ctx: &ToolContext,
    path: &str,
    success: impl FnOnce() -> String,
) -> ToolOutput {
    let context = ctx.clone();
    match tokio::task::spawn_blocking(move || {
        crate::changes::commit(&target, before.as_deref(), after.as_bytes(), &context)
    })
    .await
    .unwrap_or_else(|error| Err(std::io::Error::other(error)))
    {
        Ok(metadata) => ToolOutput {
            text: success(),
            is_error: false,
            metadata: Box::new(metadata),
        },
        Err(error) => ToolOutput::error(format!("could not write {path}: {error}")),
    }
}
