//! Application-owned MCP lifetime shared by CLI and ACP sessions.
use std::{path::Path, sync::Arc};

use solaris_mcp::{McpConfig, McpManager, ServerStatus};
use solaris_tools::ToolRegistry;

pub(crate) struct SessionMcp(McpManager);

impl SessionMcp {
    pub async fn connect(config: McpConfig, cwd: &Path) -> Self {
        Self(McpManager::connect(config, cwd).await)
    }

    pub fn status(&self) -> &[ServerStatus] {
        &self.0.status
    }

    pub fn register(&self, registry: &mut ToolRegistry) {
        for tool in self.0.tools() {
            registry.add(Arc::clone(tool));
        }
        for server in self.status().iter().filter(|server| !server.connected) {
            eprintln!("MCP {}: {}", server.name, server.message);
        }
    }
}

// The library permits independent cloned adapters. The application owns
// the entire session and cancels its servers even on an early return.
impl Drop for SessionMcp {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}
