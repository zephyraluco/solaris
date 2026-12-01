//! Configuration and status types for MCP server connections.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// User-level configuration. Secret values are referenced by environment name.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: BTreeMap<String, ServerConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum ServerConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        read_only_tools: BTreeSet<String>,
    },
    Http {
        url: String,
        #[serde(default)]
        auth_env: Option<String>,
        #[serde(default)]
        read_only_tools: BTreeSet<String>,
    },
    /// Session-provided values, kept separate from persistent environment bindings.
    #[serde(skip)]
    ClientStdio {
        command: std::path::PathBuf,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    #[serde(skip)]
    ClientHttp {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub name: String,
    pub connected: bool,
    pub tools: usize,
    pub message: String,
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
