//! Provider-independent metadata. Model-facing text and UI details stay separate.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// Final state of an execution, independent of its display text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    #[default]
    Success,
    Failed,
    Cancelled,
    TimedOut,
    Interrupted,
}

/// An output retained outside the model context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub path: PathBuf,
    pub media_type: String,
}

/// Why the returned text is only part of the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncationInfo {
    pub max_bytes: usize,
    pub max_lines: usize,
    pub kept: String,
}

/// Structured execution data preserved in events and session journals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMetadata {
    #[serde(default)]
    pub status: ToolStatus,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Artifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<InlineImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationInfo>,
}

/// Capability knowledge distinguishes an explicit refusal from missing metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    Supported,
    Unsupported,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelCapabilities {
    pub tool_calling: Support,
    pub structured_output: Support,
    pub image_input: Support,
    pub reasoning: Support,
    pub prompt_caching: Support,
    pub temperature: Support,
    pub max_input: Option<u32>,
    pub context_window: Option<u32>,
    pub max_output: Option<u32>,
    /// Actual reply budget used by the transport, distinct from the model limit.
    pub output_budget: Option<u32>,
    pub price_known: Option<bool>,
}

/// An inline image, encoded once by the file/MCP boundary and carried on the wire.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineImage {
    pub media_type: String,
    pub data: String,
}

impl std::fmt::Debug for InlineImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InlineImage")
            .field("media_type", &self.media_type)
            .field("data_bytes", &self.data.len())
            .finish()
    }
}

/// Current context occupancy; independent from cumulative task billing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub tokens: Option<u32>,
    pub window: u32,
    pub estimated: bool,
}

mod tool;
pub use tool::{ToolCall, ToolOutput, ToolResult, ToolSpec};

mod question;
pub use question::{Question, QuestionAnswer, QuestionOption, QuestionRequest, QuestionResponse};
