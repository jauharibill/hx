use crate::guard::PermissionMode;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG: &str = r#"# Helix (hx) — a Hermes alternative built in Rust
# Default model. Any OpenAI-compatible endpoint works (LiteLLM, OpenRouter,
# DeepSeek, Groq, Ollama, aswap proxy, ...).
[model]
provider = "openai_compat"          # openai_compat | anthropic | a [[custom_providers]] name
model = "claude-opus-5-5"
base_url = "http://127.0.0.1:8787/v1"
api_key = ""
api_key_env = "HX_API_KEY"
stream_usage = true                 # send stream_options.include_usage
reasoning = ""                      # off | low | medium | high | max; empty = provider default
reasoning_style = "auto"            # auto | openai | deepseek | qwen | zai | generic

[limits]
context_budget = 80000              # tokens; older tool output is pruned locally
context_window = 0                  # model's context window in tokens; 0 = use context_budget
tool_output_limit = 8000            # chars per tool result
max_steps = 200                     # tool-call rounds per turn
max_tokens = 4096                   # assistant reply cap
bash_timeout_secs = 180             # bash tool timeout in seconds (3 min)
image_max_bytes = 5242880           # max attached image size (bytes)
image_history_keep = 2              # recent images kept inline; older ones dropped
auto_compact = true                  # summarise the chat when the context gets too big
compact_threshold = 0.8              # start compacting at 80% of context_budget
compact_keep_recent = 6              # messages kept verbatim after a compaction
auto_title = true                   # retitle the session when its context compacts

[tools]
enabled = ["bash", "read_file", "write_file", "edit_file", "web_fetch"]
allow_shell = true                  # shell in `hx chat` / `hx run`
allow_shell_in_serve = false        # shell when driven from Telegram/Slack
workdir = ""                        # empty = current dir at start

[guardrails]
# plan = planning only (default): read/research, no writes, shell, or MCP
# ask  = ask before every write/access
# yolo = no approval prompts for normal tools; a hard guardrail hit (secrets,
#        database writes) asks instead of auto-denying
mode = "plan"
ask_timeout_secs = 30               # seconds an unanswered guardrail prompt waits; 0 = hard-deny again
ask_default = "deny"                # what to do when nobody answers: deny | allow

[telegram]
enabled = false
bot_token = ""
bot_token_env = "HX_TELEGRAM_TOKEN"
allow_users = []                    # empty = anyone

[slack]
enabled = false
bot_token = ""
app_token = ""
bot_token_env = "HX_SLACK_BOT_TOKEN"
app_token_env = "HX_SLACK_APP_TOKEN"
allow_users = []                    # empty = anyone
require_mention = true              # in channels; DMs always answered

# Skills: folders containing SKILL.md (YAML frontmatter: name, description).
# Scanned from ~/.hx/skills/<name>/SKILL.md and <workdir>/.hx/skills/<name>/SKILL.md.
# The model gets a compact index and loads the body with read_file on demand.
[skills]
enabled = true
extra_dirs = []

# Agents memory: markdown files injected into the system prompt as standing
# instructions (persona, rules, knowledge base, persistent notes). `~/` expands
# to the home directory; other entries are relative to the working directory.
# A missing file is skipped; CLAUDE.md is only used when no AGENTS.md sits next
# to it. The user-wide ~/AGENTS.md loads before the hx-scoped ~/.hx/AGENTS.md so
# hx rules can refine it. The `remember` tool appends notes to memory_file.
[agents]
enabled = true
files = ["~/AGENTS.md", "~/.hx/AGENTS.md", "AGENTS.md", "AGENTS.local.md", "CLAUDE.md"]
memory_file = "AGENTS.local.md"
max_file_bytes = 16384              # per file; longer files are clipped

# MCP servers (Model Context Protocol). Transport: stdio | http | sse.
[mcp]
# [[mcp.servers]]
# name = "filesystem"
# transport = "stdio"
# command = "npx"
# args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/dir"]
# env = { SOME_TOKEN = "..." }
# enabled = true
# timeout_secs = 30
# enabled_tools = []                # empty = all tools
# disabled_tools = []
#
# [[mcp.servers]]
# name = "remote"
# transport = "http"                # streamable HTTP; use "sse" for legacy SSE
# url = "https://example.com/mcp"
# headers = { Authorization = "Bearer ..." }
# enabled = true
# enabled_tools = []
# disabled_tools = []

# Named providers: reusable base_url + key + dialect, referenced by name from
# [model] or a [[preset]] (`provider = "aswap"`). `dialect` is the wire
# protocol: openai_compat | anthropic. [model].base_url / api_key /
# api_key_env only override the entry while non-empty; stream_usage comes
# from the entry. `models` is an optional hint list shown in the pickers.
# Manage them with `hx providers` (list / add / remove) or `hx connect`.
# [[custom_providers]]
# name = "aswap"
# dialect = "openai_compat"
# base_url = "http://127.0.0.1:8787/v1"
# api_key = ""
# api_key_env = "ASWAP_PROXY_TOKEN"
# models = ["round-robin"]
# stream_usage = true

# Named models: `hx run --model opus`, `/models opus` in chat.
# [[preset]]
# name = "opus"
# provider = "openai_compat"
# model = "claude-opus-5-5"
# base_url = "http://127.0.0.1:8787/v1"
# api_key_env = "HX_API_KEY"
#
# [[preset]]
# name = "sonnet"
# provider = "anthropic"
# model = "claude-sonnet-4-5"
# base_url = "https://api.anthropic.com"
# api_key_env = "ANTHROPIC_API_KEY"
#
# [[preset]]
# name = "gpt"
# provider = "openai_compat"
# model = "gpt-5"
# base_url = "https://api.openai.com/v1"
# api_key_env = "OPENAI_API_KEY"
#
# # a preset can reuse a named provider instead of repeating url + key
# [[preset]]
# name = "proxy"
# provider = "aswap"
# model = "round-robin"
"#;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub model: ModelSection,
    pub limits: Limits,
    pub tools: ToolsSection,
    pub guardrails: GuardrailsSection,
    pub telegram: TelegramSection,
    pub slack: SlackSection,
    pub skills: SkillsSection,
    pub agents: AgentsSection,
    pub mcp: McpSection,
    pub preset: Vec<Preset>,
    pub custom_providers: Vec<CustomProvider>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelSection {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub api_key_env: String,
    pub stream_usage: bool,
    /// Reasoning level: off | low | medium | high | max. Empty = provider default.
    pub reasoning: String,
    /// How the level is encoded on the wire; `auto` detects from the model id.
    pub reasoning_style: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Preset {
    pub name: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub reasoning: Option<String>,
    pub reasoning_style: Option<String>,
}

/// Built-in provider names; `[model].provider` and `[[preset]].provider` may
/// use these, or the `name` of a `[[custom_providers]]` entry.
pub const BUILTIN_PROVIDERS: &[&str] = &["openai_compat", "anthropic", "claude_subscription", "codex"];

/// A named, reusable provider: base url, key and dialect in one place,
/// referenced from `[model]` or a `[[preset]]` by `name`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomProvider {
    /// Unique id, `[a-z0-9_-]+`; built-in names are reserved.
    pub name: String,
    /// Wire protocol: `openai_compat` | `anthropic`.
    pub dialect: String,
    pub base_url: String,
    /// Literal key (kept private); `api_key_env` is used when this is empty.
    pub api_key: String,
    /// Env var holding the key.
    pub api_key_env: String,
    /// Optional model ids shown in the pickers.
    pub models: Vec<String>,
    /// Send `stream_options.include_usage`; some proxies reject it.
    pub stream_usage: bool,
}

impl Default for CustomProvider {
    fn default() -> Self {
        CustomProvider {
            name: String::new(),
            dialect: "openai_compat".into(),
            base_url: String::new(),
            api_key: String::new(),
            api_key_env: String::new(),
            models: Vec::new(),
            stream_usage: true,
        }
    }
}

impl CustomProvider {
    /// Check the entry on its own: name format, reserved/duplicate names, known dialect.
    pub fn validate(&self, existing: &[CustomProvider]) -> Result<()> {
        let name = self.name.trim();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-') {
            bail!("invalid provider name `{}` (use [a-z0-9_-]+)", self.name);
        }
        if BUILTIN_PROVIDERS.contains(&name) {
            bail!("`{name}` is a built-in provider name and cannot be used for a custom provider");
        }
        if existing.iter().any(|c| c.name == name) {
            bail!("a custom provider named `{name}` already exists");
        }
        match builtin_dialect(&self.dialect) {
            Some(_) => Ok(()),
            None => bail!("unknown dialect `{}` for provider `{name}` (use openai_compat or anthropic)", self.dialect),
        }
    }

    /// Effective key: literal value, else the named env var, else empty. Never printed.
    pub fn key(&self) -> String {
        if !self.api_key.is_empty() {
            return self.api_key.clone();
        }
        if self.api_key_env.is_empty() {
            return String::new();
        }
        std::env::var(&self.api_key_env).unwrap_or_default()
    }

    /// Describe the key source without touching the value.
    pub fn key_state(&self) -> &'static str {
        if !self.api_key.is_empty() {
            "set"
        } else if self.api_key_env.is_empty() {
            "missing"
        } else if std::env::var(&self.api_key_env).ok().filter(|v| !v.is_empty()).is_some() {
            "from env"
        } else {
            "env not set"
        }
    }
}

/// Built-in names, plus the legacy aliases `hx` has always accepted.
fn builtin_dialect(name: &str) -> Option<&'static str> {
    match name.trim() {
        "openai_compat" | "openai" | "custom" => Some("openai_compat"),
        "anthropic" => Some("anthropic"),
        "claude_subscription" | "claude_oauth" => Some("claude_subscription"),
        "codex" | "chatgpt" | "chatgpt_subscription" => Some("codex"),
        _ => None,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub context_budget: usize,
    /// The model's real context window, when known. 0 falls back to
    /// `context_budget`, which is what auto-compact actually measures against.
    pub context_window: usize,
    pub tool_output_limit: usize,
    pub max_steps: usize,
    pub max_tokens: u32,
    pub bash_timeout_secs: u64,
    /// Max size of an attached image in bytes.
    pub image_max_bytes: usize,
    /// How many recent images stay inline in history; older ones are dropped.
    pub image_history_keep: usize,
    /// Summarise the conversation instead of dropping context when it grows too big.
    pub auto_compact: bool,
    /// Fraction of `context_budget` that triggers a compaction (0.0 - 1.0).
    pub compact_threshold: f64,
    /// How many recent messages survive a compaction untouched.
    pub compact_keep_recent: usize,
    /// Rename the session as part of a compaction: the model rewrites a short
    /// human title from the conversation summary (see `/title` in the chat).
    pub auto_title: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsSection {
    pub enabled: Vec<String>,
    pub allow_shell: bool,
    pub allow_shell_in_serve: bool,
    pub workdir: String,
}

/// What an unanswered guardrail prompt resolves to.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AskDefault {
    /// Nobody answered => the guarded action stays denied (safest).
    #[default]
    Deny,
    /// Nobody answered => the guarded action runs.
    Allow,
}

impl AskDefault {
    pub fn is_allow(self) -> bool {
        self == AskDefault::Allow
    }
}

impl std::str::FromStr for AskDefault {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "deny" | "no" | "block" => Ok(AskDefault::Deny),
            "allow" | "yes" => Ok(AskDefault::Allow),
            other => Err(format!("unknown ask_default `{other}` (use deny or allow)")),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GuardrailsSection {
    #[serde(deserialize_with = "crate::guard::deserialize_permission_mode")]
    pub mode: PermissionMode,
    /// Seconds an unanswered *guardrail* prompt waits before `ask_default`
    /// decides. Ordinary `ask`-mode prompts (plain writes/reads) ignore it.
    /// 0 restores the old behaviour: guardrail hits are denied outright.
    pub ask_timeout_secs: u64,
    /// Outcome of a guardrail prompt nobody answered in time.
    pub ask_default: AskDefault,
}

impl Default for GuardrailsSection {
    fn default() -> Self {
        GuardrailsSection {
            mode: PermissionMode::Plan,
            ask_timeout_secs: 30,
            ask_default: AskDefault::Deny,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsSection {
    pub enabled: bool,
    pub extra_dirs: Vec<String>,
    /// Skill names switched off from `/skills` (kept on disk, hidden from the model).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disabled: Vec<String>,
}

impl Default for SkillsSection {
    fn default() -> Self {
        SkillsSection { enabled: true, extra_dirs: Vec::new(), disabled: Vec::new() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentsSection {
    /// Inject AGENTS.md-style files into the system prompt.
    pub enabled: bool,
    /// Files to load, in order. `~/` expands to home, others are workdir-relative.
    pub files: Vec<String>,
    /// File the `remember` tool appends notes to (workdir-relative or `~/...`).
    pub memory_file: String,
    /// Per-file prompt cap in bytes; 0 falls back to the default.
    pub max_file_bytes: usize,
}

impl Default for AgentsSection {
    fn default() -> Self {
        AgentsSection {
            enabled: true,
            files: crate::agents::DEFAULT_FILES.iter().map(|s| s.to_string()).collect(),
            memory_file: crate::agents::DEFAULT_MEMORY_FILE.to_string(),
            max_file_bytes: crate::agents::DEFAULT_MAX_FILE_BYTES,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct McpSection {
    pub servers: Vec<McpServerConfig>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub enabled: bool,
    pub timeout_secs: u64,
    pub enabled_tools: Vec<String>,
    pub disabled_tools: Vec<String>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        McpServerConfig {
            name: String::new(),
            transport: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: String::new(),
            headers: BTreeMap::new(),
            enabled: true,
            timeout_secs: 30,
            enabled_tools: Vec::new(),
            disabled_tools: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramSection {
    pub enabled: bool,
    pub bot_token: String,
    pub bot_token_env: String,
    pub allow_users: Vec<i64>,
}

impl Default for TelegramSection {
    fn default() -> Self {
        TelegramSection {
            enabled: false,
            bot_token: String::new(),
            bot_token_env: "HX_TELEGRAM_TOKEN".into(),
            allow_users: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SlackSection {
    pub enabled: bool,
    pub bot_token: String,
    pub app_token: String,
    pub bot_token_env: String,
    pub app_token_env: String,
    pub allow_users: Vec<String>,
    pub require_mention: bool,
}

impl Default for SlackSection {
    fn default() -> Self {
        SlackSection {
            enabled: false,
            bot_token: String::new(),
            app_token: String::new(),
            bot_token_env: "HX_SLACK_BOT_TOKEN".into(),
            app_token_env: "HX_SLACK_APP_TOKEN".into(),
            allow_users: Vec::new(),
            require_mention: true,
        }
    }
}

impl Default for ModelSection {
    fn default() -> Self {
        ModelSection {
            provider: "openai_compat".into(),
            model: "claude-opus-5-5".into(),
            base_url: "http://127.0.0.1:8787/v1".into(),
            api_key: String::new(),
            api_key_env: "HX_API_KEY".into(),
            stream_usage: true,
            reasoning: String::new(),
            reasoning_style: String::new(),
        }
    }
}

impl Limits {
    /// The denominator for the context meter: the real window when the config
    /// names one, otherwise the budget auto-compact measures against.
    pub fn context_limit(&self) -> usize {
        if self.context_window > 0 {
            self.context_window
        } else {
            self.context_budget
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            context_budget: 80_000,
            context_window: 0,
            tool_output_limit: 8_000,
            max_steps: 200,
            max_tokens: 4096,
            bash_timeout_secs: 180,
            image_max_bytes: crate::image::DEFAULT_MAX_BYTES,
            image_history_keep: 2,
            auto_compact: true,
            compact_threshold: 0.8,
            compact_keep_recent: 6,
            auto_title: true,
        }
    }
}

impl Default for ToolsSection {
    fn default() -> Self {
        ToolsSection {
            enabled: vec!["bash".into(), "read_file".into(), "write_file".into(), "edit_file".into(), "web_fetch".into()],
            allow_shell: true,
            allow_shell_in_serve: false,
            workdir: String::new(),
        }
    }
}

impl Config {
    pub fn path(config_arg: Option<&Path>) -> PathBuf {
        if let Some(p) = config_arg {
            return p.to_path_buf();
        }
        if let Ok(p) = std::env::var("HX_CONFIG") {
            return PathBuf::from(p);
        }
        hx_dir().join("config.toml")
    }

    pub fn load(config_arg: Option<&Path>) -> Result<Self> {
        let path = Self::path(config_arg);
        if !path.exists() {
            bail!("no config at {} — run `hx connect provider` or `hx init` first", path.display());
        }
        let raw = std::fs::read_to_string(&path)?;
        let cfg: Config = toml::from_str(&raw).map_err(|e| anyhow!("invalid config {}: {e}", path.display()))?;
        Ok(cfg)
    }

    pub fn write_default(config_arg: Option<&Path>, force: bool) -> Result<PathBuf> {
        let path = Self::path(config_arg);
        if path.exists() && !force {
            bail!("{} already exists (use --force to overwrite)", path.display());
        }
        write_private(&path, DEFAULT_CONFIG)?;
        Ok(path)
    }

    /// Serialize the full config to TOML with private permissions (0600 on Unix).
    pub fn save(path: &Path, cfg: &Config) -> Result<()> {
        let mut out = String::from("# Helix (hx) — written by `hx connect` (keep this file private; contains API key)\n");
        out.push_str(&toml::to_string_pretty(cfg)?);
        write_private(path, &out)
    }

    /// Set one boolean `key` in `[section]` of the config file in place,
    /// keeping every other line, comment and the key's own trailing comment.
    /// Used by in-chat toggles, which must not reformat a hand-edited file.
    pub fn set_bool(path: &Path, section: &str, key: &str, value: bool) -> Result<()> {
        let raw = std::fs::read_to_string(path)?;
        let mut doc: toml_edit::DocumentMut =
            raw.parse().map_err(|e| anyhow!("invalid config {}: {e}", path.display()))?;
        let table = doc
            .entry(section)
            .or_insert_with(toml_edit::table)
            .as_table_like_mut()
            .ok_or_else(|| anyhow!("`{section}` in {} is not a table", path.display()))?;
        match table.get_mut(key).and_then(|i| i.as_value_mut()) {
            // Replace the value only: the key keeps its leading comment, the
            // value keeps its spacing and trailing comment.
            Some(old) => {
                let decor = old.decor().clone();
                *old = toml_edit::Value::from(value);
                *old.decor_mut() = decor;
            }
            None => {
                table.insert(key, toml_edit::value(value));
            }
        }
        write_private(path, &doc.to_string())
    }

    /// Replace `[skills] disabled = [...]` in place (other lines untouched).
    pub fn set_skills_disabled(path: &Path, names: &[String]) -> Result<()> {
        let mut doc = read_doc(path)?;
        let table = doc
            .entry("skills")
            .or_insert_with(toml_edit::table)
            .as_table_like_mut()
            .ok_or_else(|| anyhow!("`skills` in {} is not a table", path.display()))?;
        if names.is_empty() {
            table.remove("disabled");
        } else {
            let mut arr = toml_edit::Array::new();
            for n in names {
                arr.push(n.as_str());
            }
            table.insert("disabled", toml_edit::value(arr));
        }
        write_private(path, &doc.to_string())
    }

    /// Set `enabled` on the `[[mcp.servers]]` entry called `name`.
    pub fn set_mcp_enabled(path: &Path, name: &str, enabled: bool) -> Result<()> {
        let mut doc = read_doc(path)?;
        let server = mcp_servers_mut(&mut doc, path)?
            .iter_mut()
            .find(|t| t.get("name").and_then(|v| v.as_str()).map(str::trim) == Some(name))
            .ok_or_else(|| anyhow!("no MCP server `{name}` in {}", path.display()))?;
        match server.get_mut("enabled").and_then(|i| i.as_value_mut()) {
            Some(old) => {
                let decor = old.decor().clone();
                *old = toml_edit::Value::from(enabled);
                *old.decor_mut() = decor;
            }
            None => {
                server.insert("enabled", toml_edit::value(enabled));
            }
        }
        write_private(path, &doc.to_string())
    }

    /// Drop the `[[mcp.servers]]` entry called `name` (with its leading comment).
    pub fn remove_mcp_server(path: &Path, name: &str) -> Result<()> {
        let mut doc = read_doc(path)?;
        let servers = mcp_servers_mut(&mut doc, path)?;
        let idx = servers
            .iter()
            .position(|t| t.get("name").and_then(|v| v.as_str()).map(str::trim) == Some(name))
            .ok_or_else(|| anyhow!("no MCP server `{name}` in {}", path.display()))?;
        servers.remove(idx);
        write_private(path, &doc.to_string())
    }

    /// Resolve the effective model: `name` may be a preset name or a raw model id.
    pub fn resolve(&self, name: Option<&str>) -> Result<ResolvedModel> {
        let mut base = ResolvedModel {
            name: self.model.model.clone(),
            provider: self.model.provider.clone(),
            provider_name: self.model.provider.trim().to_string(),
            model: self.model.model.clone(),
            base_url: self.model.base_url.clone(),
            api_key: self.model.api_key.clone(),
            api_key_env: self.model.api_key_env.clone(),
            stream_usage: self.model.stream_usage,
            reasoning: crate::reasoning::parse_opt(&self.model.reasoning).map_err(|e| anyhow!("[model] {e}"))?,
            reasoning_style: self.model.reasoning_style.clone(),
        };
        if let Some(want) = name {
            if let Some(p) = self.preset.iter().find(|p| p.name == want) {
                base.name = p.name.clone();
                if let Some(v) = &p.provider {
                    // An empty preset provider inherits the [model] provider.
                    if !v.trim().is_empty() {
                        base.provider = v.clone();
                        base.provider_name = v.trim().to_string();
                    }
                }
                if let Some(v) = &p.model {
                    base.model = v.clone();
                }
                if let Some(v) = &p.base_url {
                    base.base_url = v.clone();
                }
                if let Some(v) = &p.api_key {
                    base.api_key = v.clone();
                } else if p.api_key_env.is_some() {
                    // Explicit env key on a preset must not be shadowed by the default key.
                    base.api_key.clear();
                }
                if let Some(v) = &p.api_key_env {
                    base.api_key_env = v.clone();
                }
                if let Some(v) = &p.reasoning {
                    base.reasoning =
                        crate::reasoning::parse_opt(v).map_err(|e| anyhow!("preset `{}`: {e}", p.name))?;
                }
                if let Some(v) = &p.reasoning_style {
                    base.reasoning_style = v.clone();
                }
            } else if want.contains('/') || !want.is_empty() {
                base.name = want.to_string();
                base.model = want.to_string();
            }
        }
        base.apply_provider(self)?;
        base.api_key = base.key();
        Ok(base)
    }

    /// Look up a `[[custom_providers]]` entry by name.
    pub fn custom_provider(&self, name: &str) -> Option<&CustomProvider> {
        self.custom_providers.iter().find(|c| c.name == name)
    }

    /// All names a `provider` field may take: built-ins plus the custom entries.
    pub fn provider_names(&self) -> Vec<String> {
        let mut out: Vec<String> = BUILTIN_PROVIDERS.iter().map(|s| s.to_string()).collect();
        for c in &self.custom_providers {
            out.push(c.name.clone());
        }
        out
    }

    /// Insert or replace a `[[custom_providers]]` entry (validates name/dialect).
    pub fn set_custom_provider(&mut self, entry: &CustomProvider) -> Result<()> {
        let others: Vec<CustomProvider> = self
            .custom_providers
            .iter()
            .filter(|c| c.name != entry.name)
            .cloned()
            .collect();
        entry.validate(&others)?;
        match self.custom_providers.iter_mut().find(|c| c.name == entry.name) {
            Some(slot) => *slot = entry.clone(),
            None => self.custom_providers.push(entry.clone()),
        }
        Ok(())
    }

    /// Remove a `[[custom_providers]]` entry. Any `[model]` or `[[preset]]`
    /// that points at it would fail to resolve with the standard error.
    pub fn remove_custom_provider(&mut self, name: &str) -> Result<()> {
        if BUILTIN_PROVIDERS.contains(&name) {
            bail!("`{name}` is a built-in provider and cannot be removed");
        }
        let before = self.custom_providers.len();
        self.custom_providers.retain(|c| c.name != name);
        if self.custom_providers.len() == before {
            bail!("no custom provider named `{name}` (run `hx providers` to list them)");
        }
        Ok(())
    }

    pub fn telegram_token(&self) -> Result<String> {
        if !self.telegram.bot_token.is_empty() {
            return Ok(self.telegram.bot_token.clone());
        }
        let env = if self.telegram.bot_token_env.is_empty() { "HX_TELEGRAM_TOKEN" } else { &self.telegram.bot_token_env };
        std::env::var(env).map_err(|_| anyhow!("telegram token missing: set telegram.bot_token or ${env}"))
    }

    pub fn slack_bot_token(&self) -> Result<String> {
        if !self.slack.bot_token.is_empty() {
            return Ok(self.slack.bot_token.clone());
        }
        let env = if self.slack.bot_token_env.is_empty() { "HX_SLACK_BOT_TOKEN" } else { &self.slack.bot_token_env };
        std::env::var(env).map_err(|_| anyhow!("slack bot token missing: set slack.bot_token or ${env}"))
    }

    pub fn slack_app_token(&self) -> Result<String> {
        if !self.slack.app_token.is_empty() {
            return Ok(self.slack.app_token.clone());
        }
        let env = if self.slack.app_token_env.is_empty() { "HX_SLACK_APP_TOKEN" } else { &self.slack.app_token_env };
        std::env::var(env).map_err(|_| anyhow!("slack app token missing: set slack.app_token or ${env}"))
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedModel {
    pub name: String,
    /// Wire dialect: `openai_compat` or `anthropic`. All dispatch sites use this.
    pub provider: String,
    /// The configured provider string: a built-in name, or the
    /// `[[custom_providers]]` name that `provider` was resolved from.
    pub provider_name: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub api_key_env: String,
    pub stream_usage: bool,
    /// Requested reasoning level; `None` sends nothing (provider default).
    pub reasoning: Option<crate::reasoning::Level>,
    /// Raw `reasoning_style` from the config (`auto`/empty = detect).
    pub reasoning_style: String,
}

impl ResolvedModel {
    /// Turn the configured provider into a dispatchable dialect. A name that is
    /// not built-in must be a `[[custom_providers]]` entry; it supplies the
    /// dialect, and the base url / key for any field left empty here.
    fn apply_provider(&mut self, cfg: &Config) -> Result<()> {
        let want = self.provider.trim().to_string();
        if want.is_empty() {
            self.provider = "openai_compat".into();
            self.provider_name = "openai_compat".into();
            return Ok(());
        }
        if let Some(d) = builtin_dialect(&want) {
            self.provider = d.to_string();
            return Ok(());
        }
        let cp = cfg.custom_provider(&want).ok_or_else(|| {
            let names = cfg.provider_names().iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
            anyhow!("unknown provider `{want}` — expected one of {names}; add one with a [[custom_providers]] entry or `hx providers add`")
        })?;
        let dialect = match builtin_dialect(&cp.dialect) {
            Some(d) => d,
            None if cp.dialect.trim().is_empty() => "openai_compat",
            None => bail!(
                "provider `{want}` has unknown dialect `{}` (use openai_compat or anthropic)",
                cp.dialect
            ),
        };
        if self.base_url.trim().is_empty() {
            self.base_url = cp.base_url.clone();
        }
        if self.api_key.trim().is_empty() && self.api_key_env.trim().is_empty() {
            self.api_key = cp.api_key.clone();
        }
        if self.api_key_env.trim().is_empty() {
            self.api_key_env = cp.api_key_env.clone();
        }
        // include_usage is a property of the endpoint, so the entry decides it.
        self.stream_usage = cp.stream_usage;
        self.provider = dialect.to_string();
        Ok(())
    }

    fn key(&self) -> String {
        if !self.api_key.is_empty() {
            return self.api_key.clone();
        }
        let env = if !self.api_key_env.is_empty() {
            self.api_key_env.clone()
        } else if self.provider == "anthropic" {
            "ANTHROPIC_API_KEY".to_string()
        } else {
            "OPENAI_API_KEY".to_string()
        };
        std::env::var(env).unwrap_or_default()
    }

    /// Subscription (OAuth) login instead of an API key.
    pub fn is_subscription(&self) -> bool {
        matches!(self.provider.as_str(), "claude_subscription" | "codex")
    }

    /// Whether requests can authenticate: an API key, or a stored login.
    pub fn has_credentials(&self) -> bool {
        match self.provider.as_str() {
            "claude_subscription" => crate::oauth::get(crate::oauth::Kind::Claude).is_some(),
            "codex" => crate::oauth::get(crate::oauth::Kind::Codex).is_some(),
            _ => !self.api_key.is_empty(),
        }
    }

    /// `ok` / `missing`, or the login state for subscription providers.
    pub fn auth_label(&self) -> String {
        let kind = match self.provider.as_str() {
            "claude_subscription" => Some(crate::oauth::Kind::Claude),
            "codex" => Some(crate::oauth::Kind::Codex),
            _ => None,
        };
        match kind {
            Some(k) => match crate::oauth::describe(k) {
                Some(who) => format!("subscription ({who})"),
                None => "subscription (not logged in — run `hx init`)".into(),
            },
            None if self.api_key.is_empty() => "missing".into(),
            None => "ok".into(),
        }
    }

    /// The wire encoding used for this model's reasoning level.
    pub fn reasoning_style(&self) -> crate::reasoning::Style {
        crate::reasoning::Style::resolve(&self.reasoning_style, &self.model)
    }

    /// Short label like `high (deepseek)` or `default`.
    pub fn reasoning_label(&self) -> String {
        match self.reasoning {
            Some(l) => format!("{l} ({})", self.reasoning_style().as_str()),
            None => "default".into(),
        }
    }

    pub fn describe(&self) -> String {
        let provider = if self.provider_name.is_empty() || self.provider_name == self.provider {
            self.provider.clone()
        } else {
            format!("{} → {}", self.provider_name, self.provider)
        };
        format!("{} ({}, {} @ {})", self.name, provider, self.model, self.base_url)
    }

    /// Same provider/base/key, different raw model id (e.g. picked from /models).
    pub fn with_model(&self, model: &str) -> Self {
        let mut next = self.clone();
        next.name = model.to_string();
        next.model = model.to_string();
        next
    }

    /// `/models <arg>`: a preset name, else a raw model id on this provider.
    /// The session's reasoning level carries over unless the preset sets one.
    pub fn switch(&self, cfg: &Config, arg: &str) -> Result<Self> {
        let mut next = if cfg.preset.iter().any(|p| p.name == arg) {
            cfg.resolve(Some(arg))?
        } else {
            self.with_model(arg)
        };
        if next.reasoning.is_none() {
            next.reasoning = self.reasoning;
        }
        Ok(next)
    }

    /// `/reasoning <arg>`. Returns a note when the provider rounds the level.
    pub fn set_reasoning(&mut self, arg: &str) -> std::result::Result<Option<String>, String> {
        if matches!(arg, "default" | "reset" | "auto") {
            self.reasoning = None;
            return Ok(None);
        }
        let level = arg.parse::<crate::reasoning::Level>()?;
        self.reasoning = Some(level);
        let style = self.reasoning_style();
        Ok((!style.levels().contains(&level))
            .then(|| format!("note: {} has no `{level}` level; it is rounded to the nearest one", style.as_str())))
    }
}

fn read_doc(path: &Path) -> Result<toml_edit::DocumentMut> {
    let raw = std::fs::read_to_string(path)?;
    raw.parse().map_err(|e| anyhow!("invalid config {}: {e}", path.display()))
}

fn mcp_servers_mut<'a>(doc: &'a mut toml_edit::DocumentMut, path: &Path) -> Result<&'a mut toml_edit::ArrayOfTables> {
    doc.get_mut("mcp")
        .and_then(|m| m.as_table_like_mut())
        .and_then(|m| m.get_mut("servers"))
        .and_then(|s| s.as_array_of_tables_mut())
        .ok_or_else(|| anyhow!("no [[mcp.servers]] in {}", path.display()))
}

fn write_private(path: &Path, contents: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    std::fs::write(path, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub fn hx_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".hx")
}

pub fn state_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("HX_STATE_DB") {
        return PathBuf::from(p);
    }
    hx_dir().join("state.db")
}

/// Per-session chat settings, so `hx chat --resume <name>` comes back with the
/// model and permission mode that session was last left in instead of the
/// global default. Written to a small JSON file next to the config
/// (`~/.hx/session_settings.json`, or `$HX_SESSION_SETTINGS`), keyed by the
/// full session key — the state DB schema is not touched.
///
/// No credentials are stored: only the model/preset name, the provider dialect
/// and base url needed to rebuild a [`ResolvedModel`]. The api key is resolved
/// again from the config every time the settings are applied.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionSettings {
    /// Preset name or raw model id used in the session.
    #[serde(default)]
    pub model: String,
    /// Provider the model was reached through (`anthropic`, `openai_compat`, …).
    #[serde(default)]
    pub provider: String,
    /// Endpoint of that provider.
    #[serde(default)]
    pub base_url: String,
    /// Permission mode label: `plan` / `ask` / `yolo`.
    #[serde(default)]
    pub mode: String,
    /// Reasoning level picked with `/reasoning` (empty = config default).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reasoning: String,
}

impl SessionSettings {
    /// Snapshot of the live model + permission mode for one session.
    pub fn from_resolved(model: &ResolvedModel, mode: &str) -> Self {
        SessionSettings {
            model: model.name.clone(),
            provider: model.provider.clone(),
            base_url: model.base_url.clone(),
            mode: mode.to_string(),
            reasoning: model.reasoning.map(|l| l.to_string()).unwrap_or_default(),
        }
    }

    /// Rebuild the resolved model this session used. A stored name that still
    /// matches a preset wins (the preset carries its own key/env), so renaming
    /// a provider's key in the config keeps working. Anything else is layered
    /// onto the default resolution with the session's own provider/endpoint.
    /// `Err` when the config has no model at all to fall back on.
    pub fn resolve(&self, cfg: &Config) -> Result<ResolvedModel> {
        let mut base = if !self.model.is_empty() && cfg.preset.iter().any(|p| p.name == self.model) {
            cfg.resolve(Some(&self.model))?
        } else {
            // Start from the preset that owns this endpoint, when one does: a
            // raw model id picked there needs that preset's key, not the default's.
            let mut base = cfg.resolve(None)?;
            let owns = |r: &ResolvedModel| r.provider == self.provider && r.base_url == self.base_url;
            if !self.base_url.is_empty() && !owns(&base) {
                if let Some(r) = cfg.preset.iter().filter_map(|p| cfg.resolve(Some(&p.name)).ok()).find(owns) {
                    base = r;
                }
            }
            if !self.model.is_empty() {
                base.name = self.model.clone();
                base.model = self.model.clone();
            }
            if !self.provider.is_empty() {
                base.provider = self.provider.clone();
            }
            if !self.base_url.is_empty() {
                base.base_url = self.base_url.clone();
            }
            base.api_key = base.key();
            base
        };
        base.api_key = base.key();
        if let Ok(Some(l)) = crate::reasoning::parse_opt(&self.reasoning) {
            base.reasoning = Some(l);
        }
        Ok(base)
    }

    /// Nothing worth writing (e.g. an untouched brand-new session).
    pub fn is_empty(&self) -> bool {
        self.model.is_empty() && self.mode.is_empty()
    }

    /// True when this differs from what a fresh session would have started
    /// with, i.e. the config default model and guardrail mode. Sessions left on
    /// the defaults store nothing, so the sidecar only holds real overrides.
    pub fn differs_from_defaults(&self, cfg: &Config) -> bool {
        let Ok(def) = cfg.resolve(None) else {
            return !self.is_empty();
        };
        let default_mode = cfg.guardrails.mode.to_string();
        (!self.model.is_empty() && self.model != def.name)
            || (!self.provider.is_empty() && self.provider != def.provider)
            || (!self.base_url.is_empty() && self.base_url != def.base_url)
            || (!self.mode.is_empty() && self.mode != default_mode)
    }
}

/// Path of the per-session settings file.
pub fn session_settings_path() -> PathBuf {
    if let Ok(p) = std::env::var("HX_SESSION_SETTINGS") {
        return PathBuf::from(p);
    }
    hx_dir().join("session_settings.json")
}

/// `hx serve` handles chats concurrently, and they share one settings file.
fn settings_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// All stored per-session settings. A missing or corrupt file is an empty map,
/// never an error: losing remembered settings must not stop a chat from
/// starting.
pub fn read_session_settings() -> std::collections::HashMap<String, SessionSettings> {
    let raw = match std::fs::read_to_string(session_settings_path()) {
        Ok(s) => s,
        Err(_) => return std::collections::HashMap::new(),
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// The settings a session was last left in, if any.
pub fn load_session_settings(key: &str) -> Option<SessionSettings> {
    let _guard = settings_lock();
    let all = read_session_settings();
    let s = all.get(key)?;
    if s.is_empty() {
        return None;
    }
    Some(s.clone())
}

/// Remember the settings for one session. The file is tiny, so the whole map is
/// rewritten under [`settings_lock`]. Another process can still lose one write.
pub fn save_session_settings(key: &str, settings: &SessionSettings) -> Result<()> {
    let _guard = settings_lock();
    let path = session_settings_path();
    let mut all = read_session_settings();
    if settings.is_empty() {
        all.remove(key);
    } else {
        all.insert(key.to_string(), settings.clone());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_private(&path, &serde_json::to_string_pretty(&all)?)?;
    Ok(())
}

/// Drop a session's remembered settings (`/session delete`).
pub fn forget_session_settings(key: &str) -> Result<()> {
    let _guard = settings_lock();
    let mut all = read_session_settings();
    if all.remove(key).is_none() {
        return Ok(());
    }
    let path = session_settings_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_private(&path, &serde_json::to_string_pretty(&all)?)?;
    Ok(())
}

/// Follow a session key through a rename (`/session rename`).
pub fn move_session_settings(from: &str, to: &str) -> Result<()> {
    let _guard = settings_lock();
    let mut all = read_session_settings();
    let Some(s) = all.remove(from) else { return Ok(()) };
    all.insert(to.to_string(), s);
    let path = session_settings_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_private(&path, &serde_json::to_string_pretty(&all)?)?;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_template_parses() {
        let c: Config = toml::from_str(DEFAULT_CONFIG).expect("default template must parse");
        assert_eq!(c.model.provider, "openai_compat");
        assert!(c.limits.context_budget > 0);
    }

    #[test]
    fn context_limit_prefers_the_window_then_the_budget() {
        let mut l = Limits::default();
        assert_eq!(l.context_window, 0, "default leaves the window unset");
        assert_eq!(l.context_limit(), l.context_budget, "falls back to the budget");
        l.context_window = 128_000;
        assert_eq!(l.context_limit(), 128_000, "an explicit window wins");
        let c: Config = toml::from_str("[limits]\ncontext_window = 200000\n").unwrap();
        assert_eq!(c.limits.context_limit(), 200_000);
    }

    #[test]
    fn default_config_matches_template_defaults() {
        let c = Config::default();
        assert_eq!(c.telegram.bot_token_env, "HX_TELEGRAM_TOKEN");
        assert_eq!(c.slack.app_token_env, "HX_SLACK_APP_TOKEN");
        assert!(c.slack.require_mention);
        assert_eq!(c.tools.enabled.len(), 5);
        assert!(c.skills.enabled);
        assert!(c.skills.extra_dirs.is_empty());
        assert!(c.mcp.servers.is_empty());
        assert_eq!(c.guardrails.mode, PermissionMode::Plan);
        assert_eq!(c.limits.bash_timeout_secs, 180);
        let template: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert_eq!(template.limits.bash_timeout_secs, 180);
    }

    #[test]
    fn guardrail_ask_timeout_defaults_and_overrides() {
        // Defaults: 30 seconds, deny on no answer.
        let c: Config = toml::from_str("[guardrails]\nmode = \"yolo\"\n").unwrap();
        assert_eq!(c.guardrails.ask_timeout_secs, 30);
        assert!(!c.guardrails.ask_default.is_allow());
        // The shipped template parses and carries both keys.
        let template: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert_eq!(template.guardrails.ask_timeout_secs, 30);
        assert_eq!(template.guardrails.ask_default, AskDefault::Deny);
        // Explicit values, both spellings of the default.
        let c: Config = toml::from_str(
            "[guardrails]\nmode = \"yolo\"\nask_timeout_secs = 5\nask_default = \"allow\"\n",
        )
        .unwrap();
        assert_eq!(c.guardrails.ask_timeout_secs, 5);
        assert!(c.guardrails.ask_default.is_allow());
        let c: Config = toml::from_str("[guardrails]\nask_timeout_secs = 0\n").unwrap();
        assert_eq!(c.guardrails.ask_timeout_secs, 0);
        assert!(toml::from_str::<Config>("[guardrails]\nask_default = \"maybe\"\n").is_err());
        // The timeout policy the guard sees.
        let off: Config = toml::from_str("[guardrails]\nask_timeout_secs = 0\n").unwrap();
        let t = crate::guard::ApprovalTimeout::from_cfg(&off.guardrails);
        assert_eq!(t.secs, 0);
        assert!(!t.default_allow);
    }

    #[test]
    fn parses_guardrails_mode() {
        let c: Config = toml::from_str("[guardrails]\nmode = \"plan\"\n").unwrap();
        assert_eq!(c.guardrails.mode, PermissionMode::Plan);
        let c: Config = toml::from_str("[guardrails]\nmode = \"full-access\"\n").unwrap();
        assert_eq!(c.guardrails.mode, PermissionMode::FullAccess);
        let c: Config = toml::from_str("").unwrap();
        assert_eq!(c.guardrails.mode, PermissionMode::Plan);
        assert!(toml::from_str::<Config>("[guardrails]\nmode = \"bogus\"\n").is_err());
    }

    #[test]
    fn parses_new_guardrails_mode_names() {
        let c: Config = toml::from_str("[guardrails]\nmode = \"ask\"\n").unwrap();
        assert_eq!(c.guardrails.mode, PermissionMode::Permission);
        let c: Config = toml::from_str("[guardrails]\nmode = \"yolo\"\n").unwrap();
        assert_eq!(c.guardrails.mode, PermissionMode::FullAccess);
        // legacy names still parse
        let c: Config = toml::from_str("[guardrails]\nmode = \"permission\"\n").unwrap();
        assert_eq!(c.guardrails.mode, PermissionMode::Permission);
    }

    #[test]
    fn parses_skills_and_mcp_config() {
        let raw = r#"
[skills]
enabled = false
extra_dirs = ["/tmp/skills"]

[[mcp.servers]]
name = "fs"
transport = "stdio"
command = "npx"
args = ["-y", "pkg"]
env = { TOKEN = "x" }
enabled_tools = ["read"]
disabled_tools = ["write"]
timeout_secs = 12

[[mcp.servers]]
name = "remote"
transport = "http"
url = "https://example.com/mcp"
headers = { Authorization = "Bearer x" }
enabled = false
"#;
        let c: Config = toml::from_str(raw).unwrap();
        assert!(!c.skills.enabled);
        assert_eq!(c.skills.extra_dirs, vec!["/tmp/skills"]);
        assert_eq!(c.mcp.servers.len(), 2);
        let fs = &c.mcp.servers[0];
        assert_eq!(fs.name, "fs");
        assert!(fs.enabled);
        assert_eq!(fs.timeout_secs, 12);
        assert_eq!(fs.args.len(), 2);
        assert_eq!(fs.env.get("TOKEN").map(String::as_str), Some("x"));
        assert_eq!(fs.enabled_tools, vec!["read"]);
        assert_eq!(fs.disabled_tools, vec!["write"]);
        let remote = &c.mcp.servers[1];
        assert_eq!(remote.transport, "http");
        assert!(!remote.enabled);
        assert_eq!(remote.headers.get("Authorization").map(String::as_str), Some("Bearer x"));
    }

    #[test]
    fn resolve_preset_and_raw_model() {
        let c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let r = c.resolve(None).unwrap();
        assert_eq!(r.model, "claude-opus-5-5");
        let r = c.resolve(Some("gpt-5")).unwrap();
        assert_eq!(r.model, "gpt-5");
    }

    #[test]
    fn preset_env_key_overrides_default_api_key() {
        let mut c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        c.model.api_key = "default-secret".into();
        c.preset.push(Preset {
            name: "other".into(),
            provider: Some("openai_compat".into()),
            model: Some("m2".into()),
            base_url: Some("http://other/v1".into()),
            api_key: None,
            api_key_env: Some("HX_TEST_PRESET_KEY".into()),
            ..Default::default()
        });
        std::env::set_var("HX_TEST_PRESET_KEY", "preset-secret");
        let r = c.resolve(Some("other")).unwrap();
        assert_eq!(r.api_key, "preset-secret");
    }

    #[cfg(unix)]
    #[test]
    fn write_default_sets_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("hx-cfg-{}.toml", uuid::Uuid::new_v4()));
        let written = Config::write_default(Some(&path), false).unwrap();
        assert_eq!(written, path);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn set_bool_keeps_comments_and_other_values() {
        let dir = std::env::temp_dir().join(format!("hx-setbool-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("config.toml");
        let raw = "# top comment\n[model]\napi_key = \"sk-x\"\n\n[limits]\n# about compaction\nauto_compact = true                  # summarise\nmax_steps = 12\n";
        write_private(&path, raw).unwrap();
        Config::set_bool(&path, "limits", "auto_compact", false).unwrap();
        let out = std::fs::read_to_string(&path).unwrap();
        for kept in ["# top comment\n", "api_key = \"sk-x\"", "# about compaction\n", "# summarise\n", "max_steps = 12\n"] {
            assert!(out.contains(kept), "lost {kept:?} in:\n{out}");
        }
        assert!(out.contains("auto_compact = false "), "{out}");
        let c: Config = toml::from_str(&out).unwrap();
        assert!(!c.limits.auto_compact);
        assert_eq!(c.limits.max_steps, 12);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // A missing key or section is added.
        write_private(&path, "# only a comment\n").unwrap();
        Config::set_bool(&path, "limits", "auto_compact", true).unwrap();
        let out = std::fs::read_to_string(&path).unwrap();
        assert!(out.contains("# only a comment\n"), "{out}");
        assert!(toml::from_str::<Config>(&out).unwrap().limits.auto_compact);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn in_chat_editors_toggle_and_remove_without_reformatting() {
        let raw = "# top comment\n[skills]\nenabled = true # keep me\n\n\
                   # agentmemory server\n[[mcp.servers]]\nname = \"a\"\ncommand = \"x\"\n\n\
                   # second\n[[mcp.servers]]\nname = \"b\"\ncommand = \"y\"\nenabled = true # trailing\n";
        let path = std::env::temp_dir().join(format!("hx-edit-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, raw).unwrap();

        Config::set_skills_disabled(&path, &["pdf".into(), "tdd".into()]).unwrap();
        Config::set_mcp_enabled(&path, "a", false).unwrap();
        Config::set_mcp_enabled(&path, "b", false).unwrap();
        let c: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(c.skills.disabled, vec!["pdf", "tdd"]);
        assert!(!c.mcp.servers[0].enabled && !c.mcp.servers[1].enabled);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# top comment") && text.contains("# keep me") && text.contains("# trailing"));

        Config::remove_mcp_server(&path, "a").unwrap();
        Config::set_skills_disabled(&path, &[]).unwrap();
        let c: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(c.mcp.servers.len(), 1);
        assert_eq!(c.mcp.servers[0].name, "b");
        assert!(c.skills.disabled.is_empty());
        assert!(Config::remove_mcp_server(&path, "nope").is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_roundtrips_model_and_presets() {
        let mut c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        c.model.provider = "anthropic".into();
        c.model.model = "claude-sonnet-4-5".into();
        c.model.base_url = "https://api.anthropic.com".into();
        c.model.api_key = "sk-ant-test".into();
        c.preset.push(Preset {
            name: "fast".into(),
            provider: Some("openai_compat".into()),
            model: Some("gpt-5-mini".into()),
            base_url: Some("https://api.openai.com/v1".into()),
            api_key: None,
            api_key_env: Some("OPENAI_API_KEY".into()),
            ..Default::default()
        });
        let path = std::env::temp_dir().join(format!("hx-save-{}.toml", uuid::Uuid::new_v4()));
        Config::save(&path, &c).unwrap();
        let loaded = Config::load(Some(&path)).unwrap();
        assert_eq!(loaded.model.provider, "anthropic");
        assert_eq!(loaded.model.model, "claude-sonnet-4-5");
        assert_eq!(loaded.model.api_key, "sk-ant-test");
        assert_eq!(loaded.preset.len(), 1);
        assert_eq!(loaded.preset[0].name, "fast");
        let _ = std::fs::remove_file(&path);
    }

    fn config_with_aswap_custom_provider() -> Config {
        toml::from_str(
            r#"
[model]
provider = "aswap"
model = "round-robin"
base_url = ""
api_key = ""
api_key_env = ""

[[custom_providers]]
name = "aswap"
dialect = "anthropic"
base_url = "http://127.0.0.1:8787/v1"
api_key = "literal-key"
api_key_env = "HX_TEST_ASWAP_KEY"
models = ["round-robin"]
stream_usage = false
"#,
        )
        .unwrap()
    }

    #[test]
    fn resolve_custom_provider_supplies_dialect_base_and_key() {
        let c = config_with_aswap_custom_provider();
        let r = c.resolve(None).unwrap();
        assert_eq!(r.provider, "anthropic", "the dialect comes from the entry");
        assert_eq!(r.provider_name, "aswap");
        assert_eq!(r.base_url, "http://127.0.0.1:8787/v1");
        assert_eq!(r.api_key, "literal-key");
        assert!(!r.stream_usage, "stream_usage comes from the entry");
        assert!(r.describe().contains("aswap"));
    }

    #[test]
    fn custom_provider_key_env_is_used_when_literal_is_empty() {
        let mut c = config_with_aswap_custom_provider();
        c.custom_providers[0].api_key.clear();
        std::env::set_var("HX_TEST_ASWAP_KEY", "env-key");
        let r = c.resolve(None).unwrap();
        assert_eq!(r.api_key, "env-key");
    }

    #[test]
    fn custom_provider_fields_do_not_override_explicit_model_values() {
        // Non-empty [model].base_url / api_key win over the entry (by the rule).
        let mut c = config_with_aswap_custom_provider();
        c.model.base_url = "http://other/v1".into();
        c.model.api_key = "model-key".into();
        let r = c.resolve(None).unwrap();
        assert_eq!(r.base_url, "http://other/v1");
        assert_eq!(r.api_key, "model-key");
    }

    #[test]
    fn unknown_provider_lists_builtins_and_custom_names() {
        let mut c = config_with_aswap_custom_provider();
        c.model.provider = "nope".into();
        let err = c.resolve(None).unwrap_err().to_string();
        assert!(err.contains("`nope`"), "{err}");
        assert!(err.contains("`openai_compat`"), "{err}");
        assert!(err.contains("`anthropic`"), "{err}");
        assert!(err.contains("`aswap`"), "{err}");
        assert!(err.contains("custom_providers"), "{err}");
    }

    #[test]
    fn preset_can_point_at_a_custom_provider() {
        let c: Config = toml::from_str(
            r#"
[model]
provider = "openai_compat"
model = "default-model"
base_url = ""
api_key = ""

[[custom_providers]]
name = "myco"
dialect = "anthropic"
base_url = "https://myco.example"

[[preset]]
name = "myco-fast"
provider = "myco"
model = "fast-1"
"#,
        )
        .unwrap();
        let r = c.resolve(Some("myco-fast")).unwrap();
        assert_eq!(r.provider, "anthropic");
        assert_eq!(r.provider_name, "myco");
        assert_eq!(r.base_url, "https://myco.example");
        assert_eq!(r.model, "fast-1");
        // The default model still resolves via the built-in.
        let r2 = c.resolve(None).unwrap();
        assert_eq!(r2.provider, "openai_compat");
    }

    #[test]
    fn legacy_provider_aliases_still_resolve() {
        let c: Config = toml::from_str(
            r#"[model]
provider = "custom"
model = "m"
base_url = "http://x/v1"
"#,
        )
        .unwrap();
        let r = c.resolve(None).unwrap();
        assert_eq!(r.provider, "openai_compat");
        assert_eq!(r.provider_name, "custom");
    }

    #[test]
    fn save_roundtrips_custom_providers() {
        let mut c = config_with_aswap_custom_provider();
        c.custom_providers[0].models = vec!["a".into(), "b".into()];
        c.custom_providers[0].stream_usage = false;
        let path = std::env::temp_dir().join(format!("hx-cp-{}.toml", uuid::Uuid::new_v4()));
        Config::save(&path, &c).unwrap();
        let loaded = Config::load(Some(&path)).unwrap();
        assert_eq!(loaded.custom_providers.len(), 1);
        let e = &loaded.custom_providers[0];
        assert_eq!(e.name, "aswap");
        assert_eq!(e.dialect, "anthropic");
        assert_eq!(e.base_url, "http://127.0.0.1:8787/v1");
        assert_eq!(e.api_key, "literal-key");
        assert_eq!(e.api_key_env, "HX_TEST_ASWAP_KEY");
        assert_eq!(e.models, vec!["a".to_string(), "b".to_string()]);
        assert!(!e.stream_usage);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn custom_provider_defaults_are_sane() {
        let c: Config = toml::from_str(
            r#"
[[custom_providers]]
name = "z"
base_url = "http://z"
"#,
        )
        .unwrap();
        let e = &c.custom_providers[0];
        assert_eq!(e.dialect, "openai_compat", "default dialect");
        assert!(e.stream_usage, "default stream_usage");
        assert!(e.api_key.is_empty());
        assert!(e.api_key_env.is_empty());
    }

    #[test]
    fn set_and_remove_custom_provider_validate() {
        let mut c = Config::default();
        let mut p = CustomProvider {
            name: "aswap".into(),
            dialect: "anthropic".into(),
            base_url: "http://u".into(),
            ..Default::default()
        };
        c.set_custom_provider(&p).unwrap();
        assert_eq!(c.custom_providers.len(), 1);
        // same name = update, not a duplicate
        p.api_key = "new-key".into();
        c.set_custom_provider(&p).unwrap();
        assert_eq!(c.custom_providers.len(), 1);
        assert_eq!(c.custom_providers[0].api_key, "new-key");
        // validate() rejects a name that already exists
        assert!(p.validate(&c.custom_providers).is_err());
        // reserved / built-in name rejected
        p.name = "anthropic".into();
        assert!(c.set_custom_provider(&p).is_err());
        // bad chars rejected
        p.name = "Bad Name".into();
        assert!(c.set_custom_provider(&p).is_err());
        // unknown dialect rejected
        p.name = "ok".into();
        p.dialect = "bogus".into();
        assert!(c.set_custom_provider(&p).is_err());
        // remove works
        assert!(c.remove_custom_provider("aswap").is_ok());
        assert!(c.custom_providers.is_empty());
        // removing a built-in is rejected
        assert!(c.remove_custom_provider("anthropic").is_err());
        // removing a missing custom provider is rejected
        assert!(c.remove_custom_provider("ghost").is_err());
    }

    #[test]
    fn preset_reasoning_overrides_model_section() {
        let mut c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        c.model.reasoning = "low".into();
        c.preset.push(Preset { name: "deep".into(), reasoning: Some("max".into()), ..Default::default() });
        assert_eq!(c.resolve(None).unwrap().reasoning, Some(crate::reasoning::Level::Low));
        assert_eq!(c.resolve(Some("deep")).unwrap().reasoning, Some(crate::reasoning::Level::Max));
        c.preset.push(Preset { name: "bad".into(), reasoning: Some("turbo".into()), ..Default::default() });
        assert!(c.resolve(Some("bad")).is_err());
    }


    #[test]
    fn a_model_id_picked_on_a_preset_endpoint_keeps_that_presets_key() {
        let mut c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        c.model.base_url = "http://default/v1".into();
        c.model.api_key = "default-key".into();
        c.preset = vec![toml::from_str(
            "name = \"p\"\nprovider = \"openai_compat\"\nmodel = \"m\"\nbase_url = \"http://other/v1\"\napi_key = \"other-key\"",
        )
        .unwrap()];
        let picked = c.resolve(Some("p")).unwrap().with_model("m2");
        let back = SessionSettings::from_resolved(&picked, "").resolve(&c).unwrap();
        assert_eq!((back.model.as_str(), back.api_key.as_str()), ("m2", "other-key"));
    }
}
