//! MCP client transport setup (stdio and Streamable HTTP) and tool discovery.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt, service::RunningService};

use crate::config::ServerConfig;

fn shared_http_client() -> Result<reqwest::Client, String> {
    static SHARED: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = SHARED.get() {
        return Ok(client.clone());
    }
    let built = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "MCP TLS client initialization failed".to_string())?;
    Ok(SHARED.get_or_init(|| built).clone())
}

pub(crate) async fn connect_server(
    server: ServerConfig,
    cwd: &Path,
) -> Result<RunningService<RoleClient, ()>, String> {
    match server {
        ServerConfig::Stdio {
            command, args, env, ..
        } => {
            let env = env
                .into_iter()
                .map(|(target, source)| {
                    let value =
                        std::env::var_os(source).ok_or("missing MCP environment binding")?;
                    Ok((target, value))
                })
                .collect::<Result<BTreeMap<_, _>, &str>>()?;
            connect_stdio(Path::new(&command), args, env, cwd).await
        }
        ServerConfig::ClientStdio { command, args, env } => {
            connect_stdio(&command, args, env, cwd).await
        }
        ServerConfig::Http { url, auth_env, .. } => {
            let auth = auth_env
                .map(|name| std::env::var(name).map_err(|_| "missing MCP auth environment binding"))
                .transpose()?;
            connect_http(url, auth, BTreeMap::new()).await
        }
        ServerConfig::ClientHttp { url, headers } => connect_http(url, None, headers).await,
    }
}

async fn connect_stdio(
    command: &Path,
    args: Vec<String>,
    env: BTreeMap<String, impl AsRef<std::ffi::OsStr>>,
    cwd: &Path,
) -> Result<RunningService<RoleClient, ()>, String> {
    let mut process = tokio::process::Command::new(command);
    process
        .args(args)
        .envs(env)
        .current_dir(cwd)
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    #[cfg(windows)]
    process.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let transport = TokioChildProcess::builder(process)
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|(transport, _)| transport)
        .map_err(|_| "MCP process could not start")?;
    ().serve(transport)
        .await
        .map_err(|_| "MCP initialization failed".into())
}

fn is_loopback_http(parsed: &reqwest::Url) -> bool {
    if parsed.scheme() != "http" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let addr = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    addr.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

async fn connect_http(
    url: String,
    auth: Option<String>,
    headers: BTreeMap<String, String>,
) -> Result<RunningService<RoleClient, ()>, String> {
    let parsed = reqwest::Url::parse(&url).map_err(|_| "invalid MCP URL")?;
    if parsed.scheme() != "https" && !is_loopback_http(&parsed) {
        return Err("MCP HTTP requires HTTPS except on loopback".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() {
        return Err("use headers instead of URL credentials or query tokens".into());
    }
    let mut config = StreamableHttpClientTransportConfig::with_uri(url);
    for (name, value) in headers {
        let name =
            reqwest::header::HeaderName::try_from(name).map_err(|_| "invalid MCP header name")?;
        let mut value = reqwest::header::HeaderValue::try_from(value)
            .map_err(|_| "invalid MCP header value")?;
        value.set_sensitive(true);
        config.custom_headers.insert(name, value);
    }
    config.max_sse_event_size = 2 * 1024 * 1024;
    config.reinit_on_expired_session = false;
    if let Some(auth) = auth {
        config = config.auth_header(auth);
    }
    let client = shared_http_client()?;
    let transport = StreamableHttpClientTransport::with_client(client, config);
    ().serve(transport)
        .await
        .map_err(|_| "MCP initialization failed".into())
}

pub(crate) async fn discover_tools(
    service: &RunningService<RoleClient, ()>,
) -> Result<Vec<rmcp::model::Tool>, String> {
    if service
        .peer_info()
        .is_some_and(|info| info.capabilities.tools.is_none())
    {
        return Ok(Vec::new());
    }
    let mut tools = Vec::new();
    let mut cursor = None;
    let mut cursors = BTreeSet::new();
    for _ in 0..16 {
        let page = service
            .list_tools(Some(
                rmcp::model::PaginatedRequestParams::default().with_cursor(cursor),
            ))
            .await
            .map_err(|_| "tool discovery failed")?;
        tools.extend(page.tools);
        if tools.len() > 512 {
            return Err("too many MCP tools".into());
        }
        cursor = page.next_cursor;
        let Some(next) = &cursor else {
            return Ok(tools);
        };
        if !cursors.insert(next.clone()) {
            return Err("repeated discovery cursor".into());
        }
    }
    Err("too many discovery pages".into())
}

#[cfg(test)]
mod tests {
    use super::is_loopback_http;

    #[test]
    fn loopback_http_accepts_ipv4_ipv6_and_localhost_only() {
        for url in [
            "http://localhost:8080/mcp",
            "http://LOCALHOST/mcp",
            "http://127.0.0.1:8080/mcp",
            "http://[::1]:8080/mcp",
        ] {
            let parsed = reqwest::Url::parse(url).expect("valid url");
            assert!(is_loopback_http(&parsed), "should accept {url}");
        }
        for url in ["http://example.com/mcp", "http://192.168.1.1/mcp"] {
            let parsed = reqwest::Url::parse(url).expect("valid url");
            assert!(!is_loopback_http(&parsed), "should reject {url}");
        }
    }
}
