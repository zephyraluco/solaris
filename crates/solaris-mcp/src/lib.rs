//! MCP clients adapt external tools to the same approval, budget and result path as local tools.
mod adapter;
mod config;
mod transport;

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use rmcp::{RoleClient, service::RunningService};
use solaris_tools::Tool;

use adapter::{McpTool, ProtocolOperation, ProtocolTool};
use config::valid_name;
use transport::{connect_server, discover_tools};

pub use config::{McpConfig, ServerConfig, ServerStatus};

struct ServerOutcome {
    status: ServerStatus,
    service: Option<Arc<RunningService<RoleClient, ()>>>,
    tools: Vec<Arc<dyn Tool>>,
}

impl ServerOutcome {
    // Only static diagnostics: server errors can contain authorization headers or URLs.
    fn failed(name: String, message: &'static str) -> Self {
        Self {
            status: ServerStatus {
                name,
                connected: false,
                tools: 0,
                message: message.into(),
            },
            service: None,
            tools: Vec::new(),
        }
    }
}

/// Owns connections and discovered adapters without registering tools.
/// Cloned adapters keep their service alive independently of this manager.
pub struct McpManager {
    services: Vec<Arc<RunningService<RoleClient, ()>>>,
    pub status: Vec<ServerStatus>,
    tools: Vec<Arc<dyn Tool>>,
}

impl McpManager {
    /// Discovered tool adapters; the application decides where to register them.
    pub fn tools(&self) -> &[Arc<dyn Tool>] {
        &self.tools
    }

    /// Gracefully cancel and drop all managed MCP server connections.
    pub fn shutdown(&mut self) {
        self.tools.clear();
        for service in self.services.drain(..) {
            service.cancellation_token().cancel();
        }
    }

    /// Connect configured servers concurrently and discover adapters without registering them.
    /// Failures are recorded per server and do not discard other connections.
    pub async fn connect(config: McpConfig, cwd: &Path) -> Self {
        let outcomes = join_all(
            config
                .servers
                .into_iter()
                .map(|(name, server)| connect_and_discover(name, server, cwd)),
        )
        .await;

        Self::from_outcomes(outcomes)
    }

    fn from_outcomes(outcomes: Vec<ServerOutcome>) -> Self {
        // Distinct server/tool pairs can produce the same public name when
        // either contains "__". Never let registration order choose a winner.
        let mut seen = HashSet::new();
        let mut ambiguous = HashSet::new();
        for tool in outcomes.iter().flat_map(|outcome| &outcome.tools) {
            if !seen.insert(tool.name()) {
                ambiguous.insert(tool.name().to_owned());
            }
        }
        let mut manager = Self {
            services: Vec::new(),
            status: Vec::with_capacity(outcomes.len()),
            tools: Vec::new(),
        };
        for mut outcome in outcomes {
            if !ambiguous.is_empty() {
                let before = outcome.tools.len();
                outcome
                    .tools
                    .retain(|tool| !ambiguous.contains(tool.name()));
                let skipped = before - outcome.tools.len();
                if skipped > 0 {
                    outcome.status.tools = outcome.tools.len();
                    outcome
                        .status
                        .message
                        .push_str(&format!(" ({skipped} ambiguous tool name(s) skipped)"));
                }
            }
            manager.status.push(outcome.status);
            if let Some(service) = outcome.service {
                manager.services.push(service);
            }
            manager.tools.extend(outcome.tools);
        }
        manager
    }
}

async fn connect_and_discover(name: String, mut server: ServerConfig, cwd: &Path) -> ServerOutcome {
    if !valid_name(&name) {
        return ServerOutcome::failed(name, "invalid server name");
    }
    let trusted_read_only = match &mut server {
        ServerConfig::Stdio {
            read_only_tools, ..
        }
        | ServerConfig::Http {
            read_only_tools, ..
        } => std::mem::take(read_only_tools),
        ServerConfig::ClientStdio { .. } | ServerConfig::ClientHttp { .. } => BTreeSet::new(),
    };
    let service =
        match tokio::time::timeout(Duration::from_secs(15), connect_server(server, cwd)).await {
            Ok(Ok(service)) => Arc::new(service),
            _ => {
                return ServerOutcome::failed(
                    name,
                    "connection failed or timed out; check server configuration and access",
                );
            }
        };
    discover_server(name, service, trusted_read_only).await
}

async fn discover_server(
    name: String,
    service: Arc<RunningService<RoleClient, ()>>,
    trusted_read_only: BTreeSet<String>,
) -> ServerOutcome {
    let tools = match tokio::time::timeout(Duration::from_secs(15), discover_tools(&service)).await
    {
        Ok(Ok(tools)) => tools,
        _ => {
            return ServerOutcome::failed(
                name,
                "tool discovery failed, timed out, or exceeded 512 tools",
            );
        }
    };
    let advertised = tools.len();
    let mut adapters: Vec<Arc<dyn Tool>> = tools
        .into_iter()
        .filter_map(|tool| McpTool::from_remote(&name, tool, &trusted_read_only, &service))
        .map(|tool| Arc::new(tool) as Arc<dyn Tool>)
        .collect();
    let skipped = advertised - adapters.len();
    if let Some(info) = service.peer_info() {
        let mut add = |operation| {
            adapters.push(Arc::new(ProtocolTool::new(
                &name,
                operation,
                Arc::clone(&service),
            )));
        };
        if info.capabilities.resources.is_some() {
            add(ProtocolOperation::ListResources);
            add(ProtocolOperation::ListResourceTemplates);
            add(ProtocolOperation::ReadResource);
        }
        if info.capabilities.prompts.is_some() {
            add(ProtocolOperation::ListPrompts);
            add(ProtocolOperation::GetPrompt);
        }
    }
    let count = adapters.len();
    let message = if skipped > 0 {
        format!("connected ({skipped} tool(s) skipped due to invalid names)")
    } else {
        "connected".into()
    };
    ServerOutcome {
        status: ServerStatus {
            name,
            connected: true,
            tools: count,
            message,
        },
        service: Some(service),
        tools: adapters,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::tool_output;
    use rmcp::ServiceExt;
    use serde_json::{Value, json};
    use solaris_tools::{ToolContext, ToolOutput};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn output(value: Value, images_enabled: bool) -> ToolOutput {
        let mut ctx = ToolContext::new(".", std::env::temp_dir());
        ctx.images_enabled = images_enabled;
        tool_output(
            serde_json::from_value(value).expect("MCP result fixture"),
            &ctx,
        )
    }

    #[test]
    fn structured_only_results_reach_model_facing_text() {
        let result = output(
            json!({"content":[],"structuredContent":{"answer":42,"items":["中文"]}}),
            false,
        );
        assert!(!result.is_error);
        assert!(result.text.contains("\"answer\":42"), "{}", result.text);
        assert!(result.text.contains("中文"));
        assert_eq!(
            result.metadata.details["mcp"]["structuredContent"]["answer"],
            42
        );
    }

    #[test]
    fn embedded_text_resources_reach_model_facing_text() {
        let result = output(
            json!({"content":[
                {"type":"text","text":"resource result"},
                {"type":"resource","resource":{"uri":"test://notes","mimeType":"text/plain","text":"embedded resource body 中文"}}
            ]}),
            false,
        );
        assert!(result.text.contains("resource result"));
        assert!(
            result.text.contains("embedded resource body 中文"),
            "{}",
            result.text
        );
        assert!(result.text.contains("test://notes"));
    }

    #[test]
    fn structured_results_keep_error_status_and_image_capability_gates() {
        let value = json!({"isError":true,"structuredContent":{"reason":"failed"},"content":[
            {"type":"image","mimeType":"image/png","data":"YWJj"}
        ]});
        for enabled in [false, true] {
            let result = output(value.clone(), enabled);
            assert!(result.is_error);
            assert!(result.text.contains("failed"));
            assert_eq!(result.metadata.images.len(), usize::from(enabled));
            assert_eq!(result.metadata.details["mcp"]["content"][0]["data"], "YWJj");
        }
    }

    #[test]
    fn structured_text_is_bounded_without_discarding_full_metadata() {
        let text = "中".repeat(30_000);
        let result = output(
            json!({"content":[],"structuredContent":{"text":text}}),
            false,
        );
        assert!(!result.is_error);
        assert!(result.text.ends_with("[MCP output truncated]"));
        assert!(result.text.len() <= 50 * 1024 + 32);
        assert_eq!(
            result.metadata.details["mcp"]["structuredContent"]["text"],
            text
        );
    }

    #[test]
    fn oversized_mcp_results_are_refused_before_formatting() {
        let result = output(
            json!({"content":[],"structuredContent":{"text":"x".repeat(2 * 1024 * 1024)}}),
            false,
        );
        assert!(result.is_error);
        assert!(result.text.contains("2 MiB result limit"));
    }

    #[test]
    fn a_matching_json_text_block_is_not_duplicated() {
        let result = output(
            json!({"content":[{"type":"text","text":"{\"answer\":42}"}],"structuredContent":{"answer":42}}),
            false,
        );
        assert_eq!(result.text, "{\"answer\":42}");
    }

    async fn fixture() -> (
        Arc<RunningService<RoleClient, ()>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (client, server) = tokio::io::duplex(65536);
        let (read, mut write) = tokio::io::split(server);
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(read).lines();
            while let Some(line) = lines.next_line().await.expect("request") {
                let request: Value = serde_json::from_str(&line).expect("request json");
                let Some(id) = request.get("id") else {
                    continue;
                };
                let result = match request["method"].as_str().expect("method") {
                    "initialize" => {
                        json!({"protocolVersion":request["params"]["protocolVersion"],"serverInfo":{"name":"fixture","version":"1"},"capabilities":{"tools":{},"resources":{},"prompts":{}}})
                    }
                    "resources/list" | "resources/templates/list" | "prompts/list" => {
                        let later = match request["params"].get("cursor") {
                            None => false,
                            Some(value) => {
                                assert_eq!(value, "opaque \t +/== cursor");
                                true
                            }
                        };
                        let name = if later { "second" } else { "first" };
                        let mut result = match request["method"].as_str().expect("method") {
                            "resources/list" => {
                                json!({"resources":[{"name":name,"uri":format!("test://{name}")}]})
                            }
                            "resources/templates/list" => {
                                json!({"resourceTemplates":[{"name":name,"uriTemplate":format!("test://{name}/{{id}}") }]})
                            }
                            _ => json!({"prompts":[{"name":name}]}),
                        };
                        if !later {
                            result["nextCursor"] = json!("opaque \t +/== cursor");
                        }
                        result
                    }
                    "tools/list" => {
                        json!({"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]})
                    }
                    "tools/call" => match request["params"]["arguments"]["format"].as_str() {
                        Some("structured") => {
                            json!({"content":[],"structuredContent":{"answer":42}})
                        }
                        Some("resource") => {
                            json!({"content":[{"type":"resource","resource":{"uri":"test://notes","text":"resource body","mimeType":"text/plain"}}]})
                        }
                        _ => {
                            json!({"content":[{"type":"text","text":request["params"]["arguments"]["text"]}]})
                        }
                    },
                    _ => json!({}),
                };
                let response = json!({"jsonrpc":"2.0","id":id,"result":result}).to_string();
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .expect("reply");
            }
        });
        let (read, write) = tokio::io::split(client);
        let service = Arc::new(().serve((read, write)).await.expect("initialize"));
        (service, server)
    }

    #[tokio::test]
    async fn application_registers_discovered_tools_and_keeps_connections_alive() {
        let (service, server) = fixture().await;
        let outcome =
            discover_server("fixture".into(), service, BTreeSet::from(["echo".into()])).await;
        let manager = McpManager::from_outcomes(vec![outcome]);
        assert!(manager.status[0].connected);
        // One remote tool, three resource operations and two prompt operations.
        assert_eq!(manager.status[0].tools, 6);
        let mut registry = solaris_tools::ToolRegistry::builtin();
        assert!(registry.get("mcp__fixture__echo").is_none());
        for tool in manager.tools() {
            registry.add(Arc::clone(tool));
        }
        assert!(registry.get("read").is_some());
        assert_eq!(
            registry
                .names()
                .iter()
                .filter(|name| name.starts_with("mcp_"))
                .count(),
            6
        );
        let tool = registry.get("mcp__fixture__echo").expect("registered tool");
        assert!(tool.is_read_only());
        drop(manager);
        let output = tool
            .run(
                json!({"text":"still connected"}),
                &ToolContext::new(".", std::env::temp_dir()),
            )
            .await;
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(output.text, "still connected");
        server.abort();
    }

    #[tokio::test]
    async fn ambiguous_tools_are_excluded_without_losing_other_adapters() {
        let (service, server) = fixture().await;
        let mut first = discover_server("a".into(), Arc::clone(&service), BTreeSet::new()).await;
        let second = discover_server("a__b".into(), Arc::clone(&service), BTreeSet::new()).await;
        let mut remote = discover_tools(&service).await.unwrap().remove(0);
        remote.name = "b__echo".into();
        let collision = McpTool::from_remote("a", remote, &BTreeSet::new(), &service).unwrap();
        first.tools.push(Arc::new(collision));
        first.status.tools = first.tools.len();
        let mut manager = McpManager::from_outcomes(vec![first, second]);
        assert_eq!(manager.status[0].tools, 6);
        assert_eq!(manager.status[1].tools, 5);
        assert!(
            manager
                .status
                .iter()
                .all(|status| status.message.contains("ambiguous"))
        );
        assert!(
            manager
                .tools()
                .iter()
                .all(|tool| tool.name() != "mcp__a__b__echo")
        );
        assert!(
            manager
                .tools()
                .iter()
                .any(|tool| tool.name() == "mcp__a__echo")
        );
        manager.shutdown();
        assert!(manager.tools().is_empty());
        assert!(service.is_closed());
        server.abort();
    }

    #[tokio::test]
    async fn official_client_discovers_and_calls_tools_over_json_rpc() {
        let (service, server) = fixture().await;
        let tools = discover_tools(&service).await.expect("discover");
        assert_eq!(tools[0].name, "echo");
        let tool = McpTool::from_remote(
            "fixture",
            tools.into_iter().next().unwrap(),
            &BTreeSet::new(),
            &service,
        )
        .expect("valid tool");
        assert!(!tool.is_read_only());
        assert_eq!(tool.parameters()["type"], "object");
        assert!(tool.parameters()["properties"].is_object());
        let output = tool
            .run(
                json!({"text":"中文 echo"}),
                &ToolContext::new(".", std::env::temp_dir()),
            )
            .await;
        assert!(!output.is_error);
        assert_eq!(output.text, "中文 echo");
        assert_eq!(
            output.metadata.details["mcp"]["content"][0]["text"],
            "中文 echo"
        );
        for (format, expected) in [
            ("structured", "\"answer\":42"),
            ("resource", "resource body"),
        ] {
            let output = tool
                .run(
                    json!({"format":format}),
                    &ToolContext::new(".", std::env::temp_dir()),
                )
                .await;
            assert!(!output.is_error);
            assert!(output.text.contains(expected), "{}", output.text);
        }
        drop(tool);
        server.abort();
    }

    #[test]
    fn config_references_credentials_by_name_and_rejects_unknown_options() {
        assert!(serde_json::from_value::<McpConfig>(json!({"servers":{"remote":{"transport":"http","url":"https://example.com/mcp","auth_env":"MY_TOKEN"}}})).is_ok());
        assert!(serde_json::from_value::<McpConfig>(json!({"servers":{"remote":{"transport":"http","url":"https://example.com/mcp","token":"literal"}}})).is_err());
        assert!(!valid_name("server/path"));
    }

    #[tokio::test]
    async fn official_client_forwards_opaque_cursors_for_all_listing_operations() {
        let (service, server) = fixture().await;
        let ctx = ToolContext::new(".", std::env::temp_dir());
        for (operation, key) in [
            (ProtocolOperation::ListResources, "resources"),
            (
                ProtocolOperation::ListResourceTemplates,
                "resourceTemplates",
            ),
            (ProtocolOperation::ListPrompts, "prompts"),
        ] {
            let tool = ProtocolTool::new("fixture", operation, Arc::clone(&service));
            assert_eq!(tool.parameters()["properties"]["cursor"]["type"], "string");
            let first = tool.run(json!({}), &ctx).await;
            assert!(!first.is_error, "{}", first.text);
            let first: Value = serde_json::from_str(&first.text).expect("first page");
            assert_eq!(first[key][0]["name"], "first");
            let second = tool.run(json!({"cursor":first["nextCursor"]}), &ctx).await;
            assert!(!second.is_error, "{}", second.text);
            let second: Value = serde_json::from_str(&second.text).expect("second page");
            assert_eq!(second[key][0]["name"], "second");
            assert!(second.get("nextCursor").is_none());
            let invalid = tool.run(json!({"cursor":42}), &ctx).await;
            assert!(invalid.is_error);
            assert!(invalid.text.contains("cursor must be a string"));
        }
        drop(service);
        server.abort();
    }
}
