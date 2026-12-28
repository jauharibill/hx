use crate::config::Limits;
use crate::mcp::McpManager;
use crate::model::ToolSpec;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct ToolResult {
    pub content: String,
    pub is_error: bool,
}

pub struct ToolRegistry {
    pub enabled: Vec<String>,
    pub workdir: PathBuf,
    pub limits: Limits,
    pub mcp: Option<Arc<McpManager>>,
    /// Where `remember` appends persistent notes (see `[agents] memory_file`).
    pub memory_file: Option<PathBuf>,
    /// Byte cap for that file; 0 = no cap.
    pub memory_max_bytes: usize,
}

impl ToolRegistry {
    pub fn new(enabled: Vec<String>, workdir: PathBuf, limits: Limits) -> Self {
        ToolRegistry {
            enabled,
            workdir,
            limits,
            mcp: None,
            memory_file: None,
            memory_max_bytes: 0,
        }
    }

    /// Enable the `remember` tool, writing to `path`.
    pub fn with_memory(mut self, path: PathBuf, max_bytes: usize) -> Self {
        self.memory_file = Some(path);
        self.memory_max_bytes = max_bytes;
        self
    }

    pub fn with_mcp(mut self, mcp: Arc<McpManager>) -> Self {
        self.mcp = Some(mcp);
        self
    }

    pub fn specs(&self, allow_shell: bool) -> Vec<ToolSpec> {
        let mut out = Vec::new();
        for name in &self.enabled {
            match name.as_str() {
                "bash" if allow_shell => out.push(ToolSpec {
                    name: "bash".into(),
                    description: "Run a shell command and return its combined stdout/stderr.".into(),
                    schema: json!({
                        "type": "object",
                        "properties": {
                            "command": {"type": "string", "description": "Shell command to run"},
                            "cwd": {"type": "string", "description": "Optional working directory"}
                        },
                        "required": ["command"]
                    }),
                }),
                "read_file" => out.push(ToolSpec {
                    name: "read_file".into(),
                    description: "Read a text file. Optionally start at a 1-based line offset and limit the number of lines.".into(),
                    schema: json!({
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "offset": {"type": "integer", "description": "1-based start line"},
                            "limit": {"type": "integer", "description": "max lines"}
                        },
                        "required": ["path"]
                    }),
                }),
                "write_file" => out.push(ToolSpec {
                    name: "write_file".into(),
                    description: "Create or overwrite a text file (parent dirs are created).".into(),
                    schema: json!({
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "content": {"type": "string"}
                        },
                        "required": ["path", "content"]
                    }),
                }),
                "edit_file" => out.push(ToolSpec {
                    name: "edit_file".into(),
                    description: "Replace an exact, unique occurrence of old_text with new_text in a file.".into(),
                    schema: json!({
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "old_text": {"type": "string"},
                            "new_text": {"type": "string"},
                            "replace_all": {"type": "boolean"}
                        },
                        "required": ["path", "old_text", "new_text"]
                    }),
                }),
                "web_fetch" => out.push(ToolSpec {
                    name: "web_fetch".into(),
                    description: "Fetch a URL over HTTP(S) and return the response body as text.".into(),
                    schema: json!({
                        "type": "object",
                        "properties": {
                            "url": {"type": "string"}
                        },
                        "required": ["url"]
                    }),
                }),
                "remember" if self.memory_file.is_some() => out.push(ToolSpec {
                    name: "remember".into(),
                    description: "Append a durable note (a preference, rule, or fact worth keeping \
                                  across sessions) to the project's AGENTS.local.md memory file. \
                                  One concise line per note; use it instead of repeating facts in chat."
                        .into(),
                    schema: json!({
                        "type": "object",
                        "properties": {
                            "note": {"type": "string", "description": "The fact or rule to remember, one line"},
                            "section": {"type": "string", "description": "Optional heading to file it under (default: Notes)"}
                        },
                        "required": ["note"]
                    }),
                }),
                _ => {}
            }
        }
        if let Some(mcp) = &self.mcp {
            out.extend(mcp.specs());
        }
        out
    }

    pub fn has_tool(&self, name: &str, allow_shell: bool) -> bool {
        if self.specs(allow_shell).iter().any(|t| t.name == name) {
            return true;
        }
        self.mcp.as_ref().map(|m| m.has_tool(name)).unwrap_or(false)
    }

    pub async fn execute(&self, name: &str, input: &Value, allow_shell: bool) -> ToolResult {
        if !self.has_tool(name, allow_shell) {
            return ToolResult { content: format!("tool `{name}` is not enabled"), is_error: true };
        }
        let res = match name {
            "bash" => self.bash(input).await,
            "read_file" => self.read_file(input),
            "write_file" => self.write_file(input),
            "edit_file" => self.edit_file(input),
            "web_fetch" => self.web_fetch(input).await,
            "remember" => self.remember(input),
            _ => match &self.mcp {
                Some(mcp) if mcp.has_tool(name) => mcp.call(name, input).await,
                _ => Err(format!("unknown tool `{name}`")),
            },
        };
        match res {
            Ok(content) => ToolResult { content: clip(&content, self.limits.tool_output_limit), is_error: false },
            Err(e) => ToolResult { content: e, is_error: true },
        }
    }

    fn resolve(&self, p: &str) -> PathBuf {
        let path = Path::new(p);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workdir.join(path)
        }
    }

    async fn bash(&self, input: &Value) -> Result<String, String> {
        let cmd = input["command"].as_str().ok_or("missing `command`")?;
        let cwd = match input["cwd"].as_str() {
            Some(c) if !c.is_empty() => self.resolve(c),
            _ => self.workdir.clone(),
        };
        let fut = tokio::process::Command::new("bash")
            .arg("-c")
            .arg(cmd)
            .current_dir(&cwd)
            .kill_on_drop(true)
            .output();
        let timeout = Duration::from_secs(self.limits.bash_timeout_secs.max(1));
        match tokio::time::timeout(timeout, fut).await {
            Err(_) => Err(format!("command timed out after {}s", self.limits.bash_timeout_secs)),
            Ok(Err(e)) => Err(format!("failed to run bash: {e}")),
            Ok(Ok(out)) => {
                let mut s = String::new();
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                if !stdout.is_empty() {
                    s.push_str(&stdout);
                }
                if !stderr.is_empty() {
                    if !s.is_empty() && !s.ends_with('\n') {
                        s.push('\n');
                    }
                    s.push_str(&stderr);
                }
                let code = out.status.code().unwrap_or(-1);
                if s.trim().is_empty() {
                    s = format!("(exit {code})");
                } else if code != 0 {
                    s = format!("{s}\n(exit {code})");
                }
                if code == 0 { Ok(s) } else { Err(s) }
            }
        }
    }

    fn read_file(&self, input: &Value) -> Result<String, String> {
        let path = self.resolve(input["path"].as_str().ok_or("missing `path`")?);
        let raw = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let offset = input["offset"].as_u64().unwrap_or(1).max(1) as usize;
        let limit = input["limit"].as_u64().map(|v| v as usize).unwrap_or(usize::MAX);
        if offset == 1 && limit == usize::MAX {
            return Ok(raw);
        }
        let lines: Vec<&str> = raw.lines().skip(offset - 1).take(limit).collect();
        Ok(lines.join("\n"))
    }

    fn write_file(&self, input: &Value) -> Result<String, String> {
        let path = self.resolve(input["path"].as_str().ok_or("missing `path`")?);
        let content = input["content"].as_str().ok_or("missing `content`")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::write(&path, content).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(format!("wrote {} bytes to {}", content.len(), path.display()))
    }

    fn edit_file(&self, input: &Value) -> Result<String, String> {
        let path = self.resolve(input["path"].as_str().ok_or("missing `path`")?);
        let old = input["old_text"].as_str().ok_or("missing `old_text`")?;
        let new = input["new_text"].as_str().ok_or("missing `new_text`")?;
        if old.is_empty() {
            return Err("`old_text` must not be empty".into());
        }
        let raw = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let count = raw.matches(old).count();
        if count == 0 {
            return Err(format!("old_text not found in {}", path.display()));
        }
        let replace_all = input["replace_all"].as_bool().unwrap_or(false);
        if count > 1 && !replace_all {
            return Err(format!("old_text matches {count} times; pass replace_all=true or make it unique"));
        }
        let updated = if replace_all { raw.replace(old, new) } else { raw.replacen(old, new, 1) };
        std::fs::write(&path, updated).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(format!("edited {} ({count} replacement{})", path.display(), if count == 1 { "" } else { "s" }))
    }

    fn remember(&self, input: &Value) -> Result<String, String> {
        let Some(path) = &self.memory_file else {
            return Err("the `remember` tool is not configured".into());
        };
        let note = input["note"].as_str().ok_or("missing `note`")?;
        let section = input["section"].as_str().unwrap_or("");
        match crate::agents::append_note(path, section, note, self.memory_max_bytes) {
            Ok(crate::agents::NoteOutcome::Added { path }) => {
                Ok(format!("remembered in {}", path.display()))
            }
            Ok(crate::agents::NoteOutcome::AlreadyThere { path }) => {
                Ok(format!("already remembered in {}", path.display()))
            }
            Err(e) => Err(e.to_string()),
        }
    }

    async fn web_fetch(&self, input: &Value) -> Result<String, String> {
        let url = input["url"].as_str().ok_or("missing `url`")?;
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err("url must start with http:// or https://".into());
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("hx-agent/0.1")
            .build()
            .map_err(|e| e.to_string())?;
        let resp = client.get(url).send().await.map_err(|e| format!("fetch failed: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| format!("read body failed: {e}"))?;
        if !status.is_success() {
            return Err(format!("HTTP {status}: {}", clip(&text, 500)));
        }
        Ok(text)
    }
}

/// Clip long text in the middle, preserving head and tail (char-boundary safe).
pub fn clip(s: &str, limit: usize) -> String {
    if s.len() <= limit || limit < 64 {
        if s.len() <= limit {
            return s.to_string();
        }
        let mut end = limit;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return format!("{}…", &s[..end]);
    }
    let head = limit * 2 / 3;
    let tail = limit - head;
    let mut h = head;
    while h > 0 && !s.is_char_boundary(h) {
        h -= 1;
    }
    let mut t = s.len() - tail;
    while t < s.len() && !s.is_char_boundary(t) {
        t += 1;
    }
    format!("{}\n…[{} chars omitted]…\n{}", &s[..h], t - h, &s[t..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_short_unchanged() {
        assert_eq!(clip("hello", 100), "hello");
    }

    #[test]
    fn clip_long_keeps_head_tail() {
        let s = "H".repeat(1000) + &"T".repeat(1000);
        let c = clip(&s, 200);
        assert!(c.contains("chars omitted"));
        assert!(c.starts_with('H'));
        assert!(c.ends_with('T'));
        assert!(c.len() < 300);
    }
}
