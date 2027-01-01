use crate::config::McpServerConfig;
use crate::model::ToolSpec;
use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{oneshot, watch};

const PROTOCOL_VERSION: &str = "2025-03-26";

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

#[derive(Clone, Debug)]
pub struct McpTool {
    pub name: String,
    pub raw_name: String,
    pub server: String,
    pub description: String,
    pub schema: Value,
}

/// Upper bound for one health check, so a hung server never stalls the loop.
const PING_TIMEOUT: Duration = Duration::from_secs(10);

/// Result of [`McpManager::check`] for one configured server.
#[derive(Clone, Debug, PartialEq)]
pub enum Health {
    /// Loaded at startup and answering pings.
    Connected,
    /// Failed to load earlier but answers now (restart the chat to use it).
    Reachable,
    /// Not answering; carries the error.
    Down(String),
    /// `enabled = false` in config.
    Disabled,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServerHealth {
    pub name: String,
    pub health: Health,
}

fn server_label(cfg: &McpServerConfig) -> String {
    let n = cfg.name.trim();
    if n.is_empty() { "<unnamed>".into() } else { n.into() }
}

struct ServerHandle {
    name: String,
    transport: Transport,
    timeout: Duration,
}

pub struct McpManager {
    servers: Vec<ServerHandle>,
    tools: Vec<McpTool>,
    errors: Vec<String>,
}

impl McpManager {
    pub async fn connect(configs: &[McpServerConfig]) -> Arc<Self> {
        let mut servers = Vec::new();
        let mut tools = Vec::new();
        let mut errors = Vec::new();
        let mut used: HashMap<String, String> = HashMap::new();
        for cfg in configs.iter().filter(|c| c.enabled) {
            match connect_server(cfg, &mut used).await {
                Ok((handle, mut server_tools)) => {
                    tools.append(&mut server_tools);
                    servers.push(handle);
                }
                Err(e) => {
                    let label = if cfg.name.trim().is_empty() { "<unnamed>" } else { cfg.name.trim() };
                    let msg = format!("{label}: {e:#}");
                    // No eprintln: chat connects in the background, and a
                    // stray stderr line would tear the full-screen UI.
                    tracing::debug!(target: "hx::mcp", "mcp server {msg}");
                    errors.push(msg);
                }
            }
        }
        Arc::new(McpManager { servers, tools, errors })
    }

    pub fn tools(&self) -> &[McpTool] {
        &self.tools
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .map(|t| ToolSpec {
                name: t.name.clone(),
                description: t.description.clone(),
                schema: t.schema.clone(),
            })
            .collect()
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.name == name)
    }

    pub async fn call(&self, registered: &str, input: &Value) -> std::result::Result<String, String> {
        let tool = match self.tools.iter().find(|t| t.name == registered) {
            Some(t) => t.clone(),
            None => return Err(format!("unknown mcp tool `{registered}`")),
        };
        let (transport, timeout) = match self.servers.iter().find(|s| s.name == tool.server) {
            Some(s) => (s.transport.clone(), s.timeout),
            None => return Err(format!("mcp server `{}` is not connected", tool.server)),
        };
        let args = if input.is_object() { input.clone() } else { json!({}) };
        let result = transport
            .request(
                "tools/call",
                json!({"name": tool.raw_name, "arguments": args}),
                timeout,
            )
            .await
            .map_err(|e| format!("mcp `{}/{}` failed: {e:#}", tool.server, tool.raw_name))?;
        let text = format_tool_result(&result);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            Err(text)
        } else {
            Ok(text)
        }
    }

    /// Health of every configured server, in config order. Loaded servers get
    /// a JSON-RPC `ping` (a "method not found" reply still proves the server
    /// is alive); servers that failed to load are probed with a fresh
    /// connect that is dropped right after, so a server that came back shows
    /// up as reachable. Disabled entries are reported as such.
    pub async fn check(&self, configs: &[McpServerConfig]) -> Vec<ServerHealth> {
        let probes = configs.iter().map(|cfg| async move {
            let name = server_label(cfg);
            let health = if !cfg.enabled {
                Health::Disabled
            } else if let Some(s) = self.servers.iter().find(|s| s.name == cfg.name.trim()) {
                let timeout = s.timeout.min(PING_TIMEOUT);
                match s.transport.request("ping", json!({}), timeout).await {
                    Ok(_) => Health::Connected,
                    Err(e) if format!("{e:#}").contains("JSON-RPC error") => Health::Connected,
                    Err(e) => Health::Down(format!("{e:#}")),
                }
            } else {
                let mut used = HashMap::new();
                let mut probe = cfg.clone();
                probe.timeout_secs = probe.timeout_secs.min(PING_TIMEOUT.as_secs()).max(1);
                match connect_server(&probe, &mut used).await {
                    Ok(_) => Health::Reachable,
                    Err(e) => Health::Down(format!("{e:#}")),
                }
            };
            ServerHealth { name, health }
        });
        futures_util::future::join_all(probes).await
    }

    pub fn summary_lines(&self) -> Vec<String> {
        if self.servers.is_empty() && self.errors.is_empty() {
            return vec!["no MCP servers configured (add [[mcp.servers]] to config.toml)".into()];
        }
        let mut lines = Vec::new();
        for s in &self.servers {
            let names: Vec<&str> = self
                .tools
                .iter()
                .filter(|t| t.server == s.name)
                .map(|t| t.raw_name.as_str())
                .collect();
            lines.push(format!("{}: {} tool(s) [{}]", s.name, names.len(), names.join(", ")));
        }
        for e in &self.errors {
            lines.push(format!("failed: {e}"));
        }
        lines
    }
}

async fn connect_server(
    cfg: &McpServerConfig,
    used: &mut HashMap<String, String>,
) -> Result<(ServerHandle, Vec<McpTool>)> {
    let name = cfg.name.trim().to_string();
    if name.is_empty() {
        bail!("server name is required");
    }
    let timeout = Duration::from_secs(cfg.timeout_secs.max(1));
    let kind = transport_kind(cfg);
    let transport = match kind {
        "stdio" => Transport::Stdio(Arc::new(StdioTransport::spawn(cfg).await?)),
        "http" | "streamable-http" | "streamable_http" => {
            Transport::Http(Arc::new(HttpTransport::new(cfg)?))
        }
        "sse" => Transport::Sse(Arc::new(SseTransport::connect(cfg, timeout).await?)),
        other => bail!("unknown transport `{other}` (use stdio, http, or sse)"),
    };
    transport
        .request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "hx", "version": env!("CARGO_PKG_VERSION")}
            }),
            timeout,
        )
        .await
        .context("initialize")?;
    transport
        .notify("notifications/initialized", json!({}), timeout)
        .await
        .context("initialized notification")?;

    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..50 {
        let params = match &cursor {
            Some(c) => json!({"cursor": c}),
            None => json!({}),
        };
        let result = transport
            .request("tools/list", params, timeout)
            .await
            .context("tools/list")?;
        if let Some(arr) = result.get("tools").and_then(Value::as_array) {
            for raw in arr {
                let Some(raw_name) = raw
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if !tool_allowed(cfg, raw_name) {
                    continue;
                }
                let mut schema = raw
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                if !schema.is_object() {
                    schema = json!({"type": "object", "properties": {}});
                }
                let variants = flatten_top_level_combinators(&mut schema);
                let description = raw
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mut description = if description.is_empty() {
                    format!("MCP tool `{raw_name}` from server `{name}`")
                } else {
                    description
                };
                if variants > 1 {
                    description.push_str(&format!(
                        "\n\nInput accepts {variants} alternative shapes; supply only the fields of one of them."
                    ));
                }
                let mut registered = registered_tool_name(&name, raw_name);
                let ident = format!("{name}/{raw_name}");
                if let Some(prev) = used.get(&registered) {
                    if prev != &ident {
                        registered = shorten_with_hash(&registered, &ident);
                    }
                }
                used.insert(registered.clone(), ident);
                tools.push(McpTool {
                    name: registered,
                    raw_name: raw_name.to_string(),
                    server: name.clone(),
                    description,
                    schema,
                });
            }
        }
        cursor = result
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    Ok((ServerHandle { name, transport, timeout }, tools))
}

/// Anthropic (and some OpenAI-compatible gateways) reject tool input schemas
/// with `oneOf`/`anyOf`/`allOf` at the top level. Merge those branches into a
/// single object schema: properties are unioned (first definition wins),
/// `allOf` requirements are unioned, `anyOf`/`oneOf` keep only the fields every
/// branch requires. Returns the number of alternative branches folded in
/// (0 when the schema was already flat).
fn flatten_top_level_combinators(schema: &mut Value) -> usize {
    let Some(obj) = schema.as_object_mut() else {
        return 0;
    };
    let mut properties = match obj.remove("properties") {
        Some(Value::Object(p)) => p,
        _ => serde_json::Map::new(),
    };
    let mut required: Vec<String> = obj
        .remove("required")
        .and_then(|r| serde_json::from_value(r).ok())
        .unwrap_or_default();
    let mut variants = 0;

    if let Some(Value::Array(branches)) = obj.remove("allOf") {
        for mut b in branches {
            flatten_top_level_combinators(&mut b);
            let (props, req) = branch_parts(&b);
            merge_props(&mut properties, props);
            for r in req {
                if !required.contains(&r) {
                    required.push(r);
                }
            }
        }
    }
    for key in ["anyOf", "oneOf"] {
        let Some(Value::Array(branches)) = obj.remove(key) else {
            continue;
        };
        let mut common: Option<Vec<String>> = None;
        for mut b in branches {
            let nested = flatten_top_level_combinators(&mut b);
            variants += nested.max(1);
            let (props, req) = branch_parts(&b);
            merge_props(&mut properties, props);
            common = Some(match common {
                None => req,
                Some(c) => c.into_iter().filter(|r| req.contains(r)).collect(),
            });
        }
        for r in common.unwrap_or_default() {
            if !required.contains(&r) {
                required.push(r);
            }
        }
    }

    obj.insert("type".into(), json!("object"));
    obj.insert("properties".into(), Value::Object(properties));
    if !required.is_empty() {
        obj.insert("required".into(), json!(required));
    }
    variants
}

fn branch_parts(b: &Value) -> (serde_json::Map<String, Value>, Vec<String>) {
    let props = b
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let req = b
        .get("required")
        .and_then(|r| serde_json::from_value(r.clone()).ok())
        .unwrap_or_default();
    (props, req)
}

fn merge_props(into: &mut serde_json::Map<String, Value>, from: serde_json::Map<String, Value>) {
    for (k, v) in from {
        into.entry(k).or_insert(v);
    }
}

fn transport_kind(cfg: &McpServerConfig) -> &str {
    let t = cfg.transport.trim();
    if !t.is_empty() {
        t
    } else if !cfg.command.trim().is_empty() {
        "stdio"
    } else if !cfg.url.trim().is_empty() {
        "http"
    } else {
        "stdio"
    }
}

fn tool_allowed(cfg: &McpServerConfig, tool: &str) -> bool {
    if cfg.disabled_tools.iter().any(|t| t == tool) {
        return false;
    }
    cfg.enabled_tools.is_empty() || cfg.enabled_tools.iter().any(|t| t == tool)
}

pub fn registered_tool_name(server: &str, tool: &str) -> String {
    let base = format!(
        "mcp__{}__{}",
        sanitize_component(server),
        sanitize_component(tool)
    );
    if base.len() <= 64 {
        return base;
    }
    shorten_with_hash(&base, &base)
}

fn sanitize_component(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn shorten_with_hash(base: &str, seed: &str) -> String {
    let suffix = format!("_{:08x}", fnv1a(seed) & 0xffff_ffff);
    let max_prefix = 64usize.saturating_sub(suffix.len());
    let mut prefix = String::new();
    for c in base.chars() {
        if prefix.len() + c.len_utf8() > max_prefix {
            break;
        }
        prefix.push(c);
    }
    format!("{prefix}{suffix}")
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn format_tool_result(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(arr) = result.get("content").and_then(Value::as_array) {
        for b in arr {
            match b.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        parts.push(t.to_string());
                    }
                }
                "image" => {
                    let mime = b.get("mimeType").and_then(Value::as_str).unwrap_or("image");
                    let len = b
                        .get("data")
                        .and_then(Value::as_str)
                        .map(|d| d.len())
                        .unwrap_or(0);
                    parts.push(format!("[image {mime}, {len} base64 chars]"));
                }
                "audio" => {
                    let mime = b.get("mimeType").and_then(Value::as_str).unwrap_or("audio");
                    parts.push(format!("[audio {mime}]"));
                }
                "resource" => {
                    if let Some(r) = b.get("resource") {
                        let uri = r.get("uri").and_then(Value::as_str).unwrap_or("");
                        if let Some(t) = r.get("text").and_then(Value::as_str) {
                            parts.push(format!("[resource {uri}]\n{t}"));
                        } else {
                            parts.push(format!("[resource {uri} (binary)]"));
                        }
                    } else {
                        parts.push(b.to_string());
                    }
                }
                "resource_link" => {
                    let uri = b.get("uri").and_then(Value::as_str).unwrap_or("");
                    parts.push(format!("[resource link {uri}]"));
                }
                _ => parts.push(b.to_string()),
            }
        }
    }
    let mut text = parts.join("\n");
    if text.trim().is_empty() {
        if let Some(sc) = result.get("structuredContent") {
            text = serde_json::to_string_pretty(sc).unwrap_or_default();
        }
    }
    if text.is_empty() {
        "(no output)".to_string()
    } else {
        text
    }
}

#[derive(Clone)]
enum Transport {
    Stdio(Arc<StdioTransport>),
    Http(Arc<HttpTransport>),
    Sse(Arc<SseTransport>),
}

impl Transport {
    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        match self {
            Transport::Stdio(t) => t.request(method, params, timeout).await,
            Transport::Http(t) => t.request(method, params, timeout).await,
            Transport::Sse(t) => t.request(method, params, timeout).await,
        }
    }

    async fn notify(&self, method: &str, params: Value, timeout: Duration) -> Result<()> {
        match self {
            Transport::Stdio(t) => t.notify(method, params).await,
            Transport::Http(t) => t.notify(method, params, timeout).await,
            Transport::Sse(t) => t.notify(method, params, timeout).await,
        }
    }
}

fn parse_rpc_response(v: &Value) -> std::result::Result<Value, String> {
    if let Some(err) = v.get("error") {
        let msg = err.get("message").and_then(Value::as_str).unwrap_or("unknown error");
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        return Err(format!("JSON-RPC error {code}: {msg}"));
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

fn response_for_id(v: &Value, id: u64) -> Option<std::result::Result<Value, String>> {
    if let Some(arr) = v.as_array() {
        for item in arr {
            if let Some(r) = response_for_id(item, id) {
                return Some(r);
            }
        }
        return None;
    }
    if v.get("id").and_then(Value::as_u64) != Some(id) {
        return None;
    }
    if v.get("method").is_some() {
        return None;
    }
    Some(parse_rpc_response(v))
}

fn deliver_rpc(v: &Value, pending: &Pending) {
    let items: Vec<&Value> = match v.as_array() {
        Some(arr) => arr.iter().collect(),
        None => vec![v],
    };
    for m in items {
        if m.get("method").is_some() {
            continue;
        }
        if let Some(id) = m.get("id").and_then(Value::as_u64) {
            if let Some(tx) = pending.lock().unwrap().remove(&id) {
                let _ = tx.send(parse_rpc_response(m));
            }
        }
    }
}

// ---------- stdio transport ----------

struct StdioTransport {
    stdin: Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
    pending: Pending,
    next_id: AtomicU64,
    child: Mutex<tokio::process::Child>,
    reader: tokio::task::JoinHandle<()>,
    stderr_task: tokio::task::JoinHandle<()>,
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.reader.abort();
        self.stderr_task.abort();
        if let Ok(mut child) = self.child.lock() {
            let _ = child.start_kill();
        }
        self.pending.lock().unwrap().clear();
    }
}

impl StdioTransport {
    async fn spawn(cfg: &McpServerConfig) -> Result<Self> {
        if cfg.command.trim().is_empty() {
            bail!("stdio server requires `command`");
        }
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in &cfg.env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn `{}`", cfg.command))?;
        let stdin = child.stdin.take().context("child stdin unavailable")?;
        let stdout = child.stdout.take().context("child stdout unavailable")?;
        let stderr = child.stderr.take().context("child stderr unavailable")?;
        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));

        let reader_pending = pending.clone();
        let reader_stdin = stdin.clone();
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let items: Vec<&Value> = match v.as_array() {
                    Some(arr) => arr.iter().collect(),
                    None => vec![&v],
                };
                for m in items {
                    if let Some(method) = m.get("method").and_then(Value::as_str) {
                        if let Some(id) = m.get("id") {
                            let reply = if method == "ping" {
                                json!({"jsonrpc": "2.0", "id": id, "result": {}})
                            } else {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {"code": -32601, "message": format!("method not supported: {method}")}
                                })
                            };
                            let _ = write_json_line(&reader_stdin, &reply).await;
                        }
                        continue;
                    }
                    deliver_rpc(m, &reader_pending);
                }
            }
            let mut map = reader_pending.lock().unwrap();
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("mcp stdio server closed stdout".into()));
            }
        });

        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(target: "hx::mcp", "stderr: {line}");
            }
        });

        Ok(StdioTransport {
            stdin,
            pending,
            next_id: AtomicU64::new(1),
            child: Mutex::new(child),
            reader,
            stderr_task,
        })
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = write_json_line(&self.stdin, &msg).await {
            self.pending.lock().unwrap().remove(&id);
            bail!("write `{method}` failed: {e}");
        }
        match tokio::time::timeout(timeout, rx).await {
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                bail!("`{method}` timed out after {}s", timeout.as_secs());
            }
            Ok(Err(_)) => bail!("`{method}` response channel closed"),
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => bail!("`{method}` failed: {e}"),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        write_json_line(&self.stdin, &msg)
            .await
            .with_context(|| format!("write notification `{method}`"))
    }
}

async fn write_json_line(
    stdin: &tokio::sync::Mutex<tokio::process::ChildStdin>,
    msg: &Value,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(msg).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut guard = stdin.lock().await;
    guard.write_all(line.as_bytes()).await?;
    guard.flush().await
}

// ---------- streamable HTTP transport ----------

struct HttpTransport {
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl HttpTransport {
    fn new(cfg: &McpServerConfig) -> Result<Self> {
        let url = cfg.url.trim().to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("http server requires `url` starting with http:// or https://");
        }
        Ok(HttpTransport {
            client: http_client()?,
            url,
            headers: cfg.headers.clone(),
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    fn build_post(&self, msg: &Value, timeout: Duration) -> reqwest::RequestBuilder {
        let mut rb = self
            .client
            .post(&self.url)
            .timeout(timeout)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", PROTOCOL_VERSION)
            .json(msg);
        for (k, v) in &self.headers {
            rb = rb.header(k, v);
        }
        if let Some(sid) = self.session_id.lock().unwrap().clone() {
            rb = rb.header("mcp-session-id", sid);
        }
        rb
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp = self
            .build_post(&msg, timeout)
            .send()
            .await
            .with_context(|| format!("POST {}", self.url))?;
        let status = resp.status();
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session_id.lock().unwrap() = Some(sid.to_string());
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("HTTP {status}: {}", crate::tools::clip(&body, 300));
        }
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ctype.contains("text/event-stream") {
            let mut parser = SseParser::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.context("read SSE response")?;
                for ev in parser.push(&chunk) {
                    if ev.data.trim().is_empty() {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&ev.data) else {
                        continue;
                    };
                    if let Some(r) = response_for_id(&v, id) {
                        return r.map_err(|e| anyhow!(e));
                    }
                }
            }
            bail!("SSE response ended without a reply for `{method}`");
        }
        let body = resp.text().await.context("read response body")?;
        let v: Value = serde_json::from_str(&body).context("parse response JSON")?;
        if let Some(r) = response_for_id(&v, id) {
            return r.map_err(|e| anyhow!(e));
        }
        bail!("response missing result for `{method}`")
    }

    async fn notify(&self, method: &str, params: Value, timeout: Duration) -> Result<()> {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let resp = self
            .build_post(&msg, timeout)
            .send()
            .await
            .with_context(|| format!("POST {}", self.url))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("HTTP {status}: {}", crate::tools::clip(&body, 300));
        }
        Ok(())
    }
}

// ---------- legacy SSE transport ----------

struct SseTransport {
    client: reqwest::Client,
    headers: BTreeMap<String, String>,
    endpoint: Mutex<Option<String>>,
    pending: Pending,
    next_id: AtomicU64,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SseTransport {
    fn drop(&mut self) {
        self.task.abort();
        self.pending.lock().unwrap().clear();
    }
}

impl SseTransport {
    async fn connect(cfg: &McpServerConfig, timeout: Duration) -> Result<Self> {
        let url = cfg.url.trim().to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("sse server requires `url` starting with http:// or https://");
        }
        let client = http_client()?;
        let base_url = reqwest::Url::parse(&url).with_context(|| format!("invalid url {url}"))?;
        let mut rb = client
            .get(&url)
            .header("accept", "text/event-stream")
            .header("cache-control", "no-cache");
        for (k, v) in &cfg.headers {
            rb = rb.header(k, v);
        }
        let resp = rb.send().await.with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("HTTP {status}: {}", crate::tools::clip(&body, 300));
        }
        let (endpoint_tx, mut endpoint_rx) = watch::channel::<Option<String>>(None);
        let endpoint_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let endpoint_task = endpoint_slot.clone();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let task_pending = pending.clone();
        let task = tokio::spawn(async move {
            let mut parser = SseParser::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let Ok(chunk) = chunk else { break };
                for ev in parser.push(&chunk) {
                    if ev.event == "endpoint" {
                        let raw = ev.data.trim();
                        let resolved = base_url
                            .join(raw)
                            .map(|u| u.to_string())
                            .unwrap_or_else(|_| raw.to_string());
                        *endpoint_task.lock().unwrap() = Some(resolved.clone());
                        let _ = endpoint_tx.send(Some(resolved));
                    } else if ev.event.is_empty() || ev.event == "message" {
                        if let Ok(v) = serde_json::from_str::<Value>(&ev.data) {
                            deliver_rpc(&v, &task_pending);
                        }
                    }
                }
            }
            let mut map = task_pending.lock().unwrap();
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("mcp SSE stream closed".into()));
            }
        });
        let endpoint = tokio::time::timeout(timeout, async {
            loop {
                if let Some(v) = endpoint_rx.borrow().clone() {
                    return v;
                }
                if endpoint_rx.changed().await.is_err() {
                    return String::new();
                }
            }
        })
        .await;
        let endpoint_url = match endpoint {
            Ok(u) if !u.is_empty() => u,
            Ok(_) => {
                task.abort();
                bail!("SSE stream closed before endpoint event");
            }
            Err(_) => {
                task.abort();
                bail!("timed out waiting for SSE endpoint event");
            }
        };
        *endpoint_slot.lock().unwrap() = Some(endpoint_url.clone());
        Ok(SseTransport {
            client,
            headers: cfg.headers.clone(),
            endpoint: Mutex::new(Some(endpoint_url)),
            pending,
            next_id: AtomicU64::new(1),
            task,
        })
    }

    fn build_post(&self, msg: &Value, timeout: Duration) -> Result<reqwest::RequestBuilder> {
        let endpoint = self
            .endpoint
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("SSE endpoint unknown"))?;
        let mut rb = self
            .client
            .post(endpoint)
            .timeout(timeout)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .json(msg);
        for (k, v) in &self.headers {
            rb = rb.header(k, v);
        }
        Ok(rb)
    }

    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let rb = match self.build_post(&msg, timeout) {
            Ok(rb) => rb,
            Err(e) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(e);
            }
        };
        match rb.send().await {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                self.pending.lock().unwrap().remove(&id);
                bail!("HTTP {status}: {}", crate::tools::clip(&body, 300));
            }
            Err(e) => {
                self.pending.lock().unwrap().remove(&id);
                bail!("POST failed: {e}");
            }
        }
        match tokio::time::timeout(timeout, rx).await {
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                bail!("`{method}` timed out after {}s", timeout.as_secs());
            }
            Ok(Err(_)) => bail!("`{method}` response channel closed"),
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => bail!("`{method}` failed: {e}"),
        }
    }

    async fn notify(&self, method: &str, params: Value, timeout: Duration) -> Result<()> {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let resp = self
            .build_post(&msg, timeout)?
            .send()
            .await
            .with_context(|| format!("POST notification `{method}`"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("HTTP {status}: {}", crate::tools::clip(&body, 300));
        }
        Ok(())
    }
}

// ---------- shared helpers ----------

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .context("build http client")
}

#[derive(Debug, PartialEq, Eq)]
struct SseEvent {
    event: String,
    data: String,
}

struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    fn new() -> Self {
        SseParser { buf: Vec::new(), event: None, data: Vec::new() }
    }

    fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            let Some(pos) = self.buf.iter().position(|b| *b == b'\n') else {
                break;
            };
            let mut line_bytes: Vec<u8> = self.buf.drain(..=pos).collect();
            line_bytes.pop();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes).into_owned();
            if line.is_empty() {
                if !self.data.is_empty() || self.event.is_some() {
                    let event = self.event.take().unwrap_or_else(|| "message".into());
                    let data = self.data.join("\n");
                    self.data.clear();
                    out.push(SseEvent { event, data });
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (
                    f.to_string(),
                    v.strip_prefix(' ').unwrap_or(v).to_string(),
                ),
                None => (line.clone(), String::new()),
            };
            match field.as_str() {
                "event" => self.event = Some(value),
                "data" => self.data.push(value),
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn top_level_any_of_is_flattened() {
        let mut s = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "anyOf": [
                {"type": "object", "properties": {"a": {"type": "string"}, "shared": {"type": "integer"}}, "required": ["a", "shared"]},
                {"type": "object", "properties": {"b": {"type": "string"}, "shared": {"type": "number"}}, "required": ["b", "shared"]}
            ]
        });
        assert_eq!(flatten_top_level_combinators(&mut s), 2);
        assert!(s.get("anyOf").is_none());
        assert_eq!(s["type"], "object");
        assert_eq!(s["properties"]["a"]["type"], "string");
        assert_eq!(s["properties"]["b"]["type"], "string");
        assert_eq!(s["properties"]["shared"]["type"], "integer");
        assert_eq!(s["required"], json!(["shared"]));
        assert_eq!(s["$schema"], "http://json-schema.org/draft-07/schema#");
    }

    #[test]
    fn top_level_all_of_unions_required() {
        let mut s = json!({
            "allOf": [
                {"properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"properties": {"b": {"type": "string"}}, "required": ["b"]}
            ]
        });
        assert_eq!(flatten_top_level_combinators(&mut s), 0);
        assert!(s.get("allOf").is_none());
        assert_eq!(s["required"], json!(["a", "b"]));
    }

    #[test]
    fn flat_schema_is_untouched() {
        let orig = json!({"type": "object", "properties": {"x": {"anyOf": [{"type": "string"}, {"type": "null"}]}}, "required": ["x"]});
        let mut s = orig.clone();
        assert_eq!(flatten_top_level_combinators(&mut s), 0);
        assert_eq!(s, orig);
    }

    #[test]
    fn tool_name_is_sanitized_and_bounded() {
        assert_eq!(registered_tool_name("fs server", "read.file"), "mcp__fs_server__read_file");
        let long = registered_tool_name(&"s".repeat(80), &"t".repeat(80));
        assert!(long.len() <= 64, "len={} name={long}", long.len());
        assert!(long.starts_with("mcp__"));
        let a = registered_tool_name("server", &"x".repeat(100));
        let b = registered_tool_name("server", &"y".repeat(100));
        assert_ne!(a, b);
    }

    #[test]
    fn transport_defaults_inferred() {
        let mut c = McpServerConfig::default();
        assert_eq!(transport_kind(&c), "stdio");
        c.command = "npx".into();
        assert_eq!(transport_kind(&c), "stdio");
        c.command.clear();
        c.url = "http://127.0.0.1:1/mcp".into();
        assert_eq!(transport_kind(&c), "http");
        c.transport = "sse".into();
        assert_eq!(transport_kind(&c), "sse");
    }

    #[test]
    fn sse_parser_splits_events() {
        let mut p = SseParser::new();
        let events = p.push(b"event: endpoint\ndata: /messages?id=1\n\ndata: {\"a\":");
        assert_eq!(events, vec![SseEvent { event: "endpoint".into(), data: "/messages?id=1".into() }]);
        let events = p.push(b"1}\n\n");
        assert_eq!(events, vec![SseEvent { event: "message".into(), data: "{\"a\":1}".into() }]);
    }

    fn tmp_script(content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("hx-mcp-mock-{}.py", uuid::Uuid::new_v4()));
        std::fs::write(&path, content).unwrap();
        path
    }

    #[tokio::test]
    async fn stdio_server_lifecycle_and_filtering() {
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let script = r#"
import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    if "id" not in req:
        continue
    method = req.get("method")
    rid = req["id"]
    if method == "initialize":
        result = {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": "mock", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [
            {"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
            {"name": "blocked", "description": "Blocked", "inputSchema": {"type": "object"}}
        ]}
    elif method == "tools/call":
        p = req.get("params", {})
        if p.get("name") == "echo":
            result = {"content": [{"type": "text", "text": "echo:" + str(p.get("arguments", {}).get("text", ""))}]}
        else:
            result = {"content": [{"type": "text", "text": "nope"}], "isError": True}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "no"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": result}), flush=True)
"#;
        let script_path = tmp_script(script);
        let mut cfg = McpServerConfig::default();
        cfg.name = "mock".into();
        cfg.command = "python3".into();
        cfg.args = vec![script_path.to_string_lossy().to_string()];
        cfg.enabled_tools = vec!["echo".into(), "blocked".into()];
        cfg.disabled_tools = vec!["blocked".into()];
        cfg.timeout_secs = 5;

        let manager = McpManager::connect(&[cfg]).await;
        assert!(manager.errors.is_empty(), "errors: {:?}", manager.errors);
        let tools = manager.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "mcp__mock__echo");
        assert_eq!(tools[0].raw_name, "echo");
        assert!(manager.has_tool("mcp__mock__echo"));
        let out = manager
            .call("mcp__mock__echo", &json!({"text": "hi"}))
            .await
            .unwrap();
        assert_eq!(out, "echo:hi");
        assert!(manager.call("mcp__mock__missing", &json!({})).await.is_err());
        // `ping` is not implemented by the mock: an RPC error still means alive.
        let mut broken = McpServerConfig::default();
        broken.name = "broken".into();
        broken.command = "/nonexistent/hx-mcp".into();
        let mut off = McpServerConfig::default();
        off.name = "off".into();
        off.enabled = false;
        let mut live = McpServerConfig::default();
        live.name = "mock".into();
        let health = manager.check(&[live, broken, off]).await;
        assert_eq!(health[0].health, Health::Connected, "{health:?}");
        assert!(matches!(health[1].health, Health::Down(_)), "{health:?}");
        assert_eq!(health[2].health, Health::Disabled);
        drop(manager);
        let _ = std::fs::remove_file(script_path);
    }

    #[tokio::test]
    async fn http_streamable_lifecycle_with_sse_reply() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = stream.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let cl = head
                        .lines()
                        .find_map(|l| {
                            let lower = l.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + cl {
                        let n = stream.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let end = (header_end + cl).min(buf.len());
                    let req: Value = serde_json::from_slice(&buf[header_end..end]).unwrap_or(Value::Null);
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    if id.is_null() {
                        let _ = stream
                            .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    let (ctype, payload) = match method {
                        "initialize" => (
                            "application/json",
                            serde_json::to_string(&json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": "mock", "version": "1"}}
                            }))
                            .unwrap(),
                        ),
                        "tools/list" => (
                            "application/json",
                            serde_json::to_string(&json!({
                                "jsonrpc": "2.0", "id": id,
                                "result": {"tools": [
                                    {"name": "echo", "description": "Echo text", "inputSchema": {"type": "object"}},
                                    {"name": "blocked", "description": "Blocked", "inputSchema": {"type": "object"}}
                                ]}
                            }))
                            .unwrap(),
                        ),
                        "tools/call" => {
                            let name = req.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
                            let text = req
                                .pointer("/params/arguments/text")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let result = if name == "echo" {
                                json!({"content": [{"type": "text", "text": format!("echo:{text}")}]})
                            } else {
                                json!({"content": [{"type": "text", "text": "nope"}], "isError": true})
                            };
                            let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
                            ("text/event-stream", format!("event: message\ndata: {resp}\n\n"))
                        }
                        _ => (
                            "application/json",
                            serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "no"}}))
                                .unwrap(),
                        ),
                    };
                    let session = if method == "initialize" {
                        "Mcp-Session-Id: test-session\r\n"
                    } else {
                        ""
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\n{session}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        let mut cfg = McpServerConfig::default();
        cfg.name = "mock http".into();
        cfg.transport = "http".into();
        cfg.url = format!("http://{addr}/mcp");
        cfg.enabled_tools = vec!["echo".into()];
        cfg.timeout_secs = 5;

        let manager = McpManager::connect(&[cfg]).await;
        assert!(manager.errors.is_empty(), "errors: {:?}", manager.errors);
        assert_eq!(manager.tools().len(), 1);
        assert_eq!(manager.tools()[0].name, "mcp__mock_http__echo");
        let out = manager
            .call("mcp__mock_http__echo", &json!({"text": "yo"}))
            .await
            .unwrap();
        assert_eq!(out, "echo:yo");
        drop(manager);
        server.abort();
    }

    #[tokio::test]
    async fn legacy_sse_lifecycle() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::sync::mpsc;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let rx = Arc::new(tokio::sync::Mutex::new(Some(rx)));
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let tx = tx.clone();
                let rx_slot = rx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = stream.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let first = head.lines().next().unwrap_or("").to_string();
                    if first.starts_with("GET /sse") {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\nevent: endpoint\ndata: /messages\n\n",
                            )
                            .await;
                        let _ = stream.flush().await;
                        let Some(mut rx) = rx_slot.lock().await.take() else { return };
                        while let Some(payload) = rx.recv().await {
                            let ev = format!("event: message\ndata: {payload}\n\n");
                            if stream.write_all(ev.as_bytes()).await.is_err() {
                                break;
                            }
                            let _ = stream.flush().await;
                        }
                        return;
                    }
                    let cl = head
                        .lines()
                        .find_map(|l| {
                            let lower = l.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + cl {
                        let n = stream.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let end = (header_end + cl).min(buf.len());
                    let req: Value = serde_json::from_slice(&buf[header_end..end]).unwrap_or(Value::Null);
                    let _ = stream
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    if id.is_null() {
                        return;
                    }
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let result = match method {
                        "initialize" => json!({
                            "protocolVersion": "2025-03-26",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "mock", "version": "1"}
                        }),
                        "tools/list" => json!({
                            "tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}]
                        }),
                        "tools/call" => json!({"content": [{"type": "text", "text": "sse-ok"}]}),
                        _ => json!({}),
                    };
                    let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
                    let _ = tx.send(resp.to_string());
                });
            }
        });
        let mut cfg = McpServerConfig::default();
        cfg.name = "legacy".into();
        cfg.transport = "sse".into();
        cfg.url = format!("http://{addr}/sse");
        cfg.timeout_secs = 5;
        let manager = McpManager::connect(&[cfg]).await;
        assert!(manager.errors.is_empty(), "errors: {:?}", manager.errors);
        assert_eq!(manager.tools().len(), 1);
        let out = manager
            .call("mcp__legacy__echo", &json!({"text": "hi"}))
            .await
            .unwrap();
        assert_eq!(out, "sse-ok");
        drop(manager);
        server.abort();
    }
}
