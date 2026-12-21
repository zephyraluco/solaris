//! Tool declarations and invocations, shared by the app, the backend and the
//! tool layer.
//!
//! A [`ToolSpec`] is what a model is told a tool can do; a [`ToolCall`] is what
//! the model asked for; a [`ToolResult`] is what running it produced. All three
//! are plain data: nothing here knows how a call is executed, which is the tool
//! layer's business.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A tool declared to a model: what it does and the JSON Schema of its input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Name the model calls it by.
    pub name: String,
    /// One-line description, which is how the model decides to use it.
    pub description: String,
    /// JSON Schema for the arguments object (`{"type":"object","properties":…}`).
    pub parameters: Value,
}

impl ToolSpec {
    /// A spec with a name, a description and a schema.
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// A tool invocation the model asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned id, echoed back with the result so the model can pair
    /// the two.
    pub id: String,
    /// Name of the tool to run.
    pub name: String,
    /// Arguments as the model emitted them, already parsed. The tool validates
    /// the shape it needs; a call with unusable arguments is an error result
    /// rather than a failed turn.
    pub input: Value,
}

impl ToolCall {
    /// A call with an id, a tool name and parsed arguments.
    pub fn new(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            input,
        }
    }
}

/// What running a tool produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    /// Text handed back to the model.
    ///
    /// Anything the caller would want to know — that output was truncated, that
    /// a write created directories — has to be in here, because the model is the
    /// reader.
    pub text: String,
    /// Whether the tool failed. A failure is still a result: the turn goes on so
    /// the model can react to it.
    pub is_error: bool,
    /// Structured display and execution data; never parsed from text.
    pub metadata: Box<crate::ToolMetadata>,
}

impl ToolOutput {
    /// A successful run.
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            metadata: Box::default(),
        }
    }

    /// A failed run, with the reason.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            metadata: Box::new(crate::ToolMetadata {
                status: crate::ToolStatus::Failed,
                ..Default::default()
            }),
        }
    }

    /// Attach call identity without rebuilding or losing execution metadata.
    pub fn into_result(self, call: &ToolCall) -> ToolResult {
        ToolResult {
            id: call.id.clone(),
            name: call.name.clone(),
            output: self.text,
            is_error: self.is_error,
            metadata: self.metadata,
        }
    }
}

/// What running a [`ToolCall`] produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    /// Id of the call this answers.
    pub id: String,
    /// Name of the tool that ran, kept for display and for the Messages API,
    /// which does not echo it back on the wire.
    pub name: String,
    /// Text handed back to the model. Truncation, when it happened, is already
    /// described in here — the model is the reader.
    pub output: String,
    /// Whether the tool failed. A failure is still a result: the turn continues
    /// so the model can react to it.
    pub is_error: bool,
    /// Display metadata excluded from provider request bodies.
    #[serde(default)]
    pub metadata: Box<crate::ToolMetadata>,
}

impl ToolResult {
    /// A successful result.
    pub fn ok(call: &ToolCall, output: impl Into<String>) -> Self {
        ToolOutput::ok(output).into_result(call)
    }

    /// A failed result.
    pub fn error(call: &ToolCall, output: impl Into<String>) -> Self {
        ToolOutput::error(output).into_result(call)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_spec_carries_the_schema_it_is_declared_with() {
        let spec = ToolSpec::new(
            "read",
            "Read file contents",
            json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        );
        assert_eq!(spec.name, "read");
        assert_eq!(spec.parameters["properties"]["path"]["type"], "string");
    }

    #[test]
    fn attaching_call_identity_preserves_specific_failure_metadata() {
        let mut output = ToolOutput::error("timeout");
        output.metadata.status = crate::ToolStatus::TimedOut;
        output.metadata.details = json!({"seconds": 5});
        let result = output.into_result(&ToolCall::new("1", "shell", json!({})));
        assert!(result.is_error);
        assert_eq!(result.metadata.status, crate::ToolStatus::TimedOut);
        assert_eq!(result.metadata.details["seconds"], 5);
    }

    #[test]
    fn results_echo_the_call_they_answer() {
        let call = ToolCall::new("call-1", "read", json!({ "path": "a.txt" }));

        let ok = ToolResult::ok(&call, "contents");
        assert_eq!(ok.id, "call-1");
        assert_eq!(ok.name, "read");
        assert!(!ok.is_error);
        assert_eq!(ok.metadata.status, crate::ToolStatus::Success);

        let failed = ToolResult::error(&call, "no such file");
        assert_eq!(failed.id, "call-1");
        assert!(failed.is_error);
        assert_eq!(failed.metadata.status, crate::ToolStatus::Failed);
    }
}
