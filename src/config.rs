use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG: &str = r#"# hx — lean multi-model agent harness
# Default model. Any OpenAI-compatible endpoint works (LiteLLM, OpenRouter,
# DeepSeek, Groq, Ollama, aswap proxy, ...).
[model]
provider = "openai_compat"          # openai_compat | anthropic
model = "claude-opus-5-5"
base_url = "http://127.0.0.1:8787/v1"
api_key = ""
api_key_env = "HX_API_KEY"
stream_usage = true                 # send stream_options.include_usage

[limits]
context_budget = 80000              # tokens; older tool output is pruned locally
tool_output_limit = 8000            # chars per tool result
max_steps = 12                      # tool-call rounds per turn
max_tokens = 4096                   # assistant reply cap
bash_timeout_secs = 60

[tools]
enabled = ["bash", "read_file", "write_file", "edit_file", "web_fetch"]
allow_shell = true                  # shell in `hx chat` / `hx run`
allow_shell_in_serve = false        # shell when driven from Telegram/Slack
workdir = ""                        # empty = current dir at start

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

# Named models: `hx run --model opus`, `/model opus` in chat.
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
"#;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub model: ModelSection,
    pub limits: Limits,
    pub tools: ToolsSection,
    pub telegram: TelegramSection,
    pub slack: SlackSection,
    pub preset: Vec<Preset>,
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
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub context_budget: usize,
    pub tool_output_limit: usize,
    pub max_steps: usize,
    pub max_tokens: u32,
    pub bash_timeout_secs: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsSection {
    pub enabled: Vec<String>,
    pub allow_shell: bool,
    pub allow_shell_in_serve: bool,
    pub workdir: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramSection {
    pub enabled: bool,
    pub bot_token: String,
    pub bot_token_env: String,
    pub allow_users: Vec<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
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

impl Default for ModelSection {
    fn default() -> Self {
        ModelSection {
            provider: "openai_compat".into(),
            model: "claude-opus-5-5".into(),
            base_url: "http://127.0.0.1:8787/v1".into(),
            api_key: String::new(),
            api_key_env: "HX_API_KEY".into(),
            stream_usage: true,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits { context_budget: 80_000, tool_output_limit: 8_000, max_steps: 12, max_tokens: 4096, bash_timeout_secs: 60 }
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
            bail!("no config at {} — run `hx init` first", path.display());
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
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, DEFAULT_CONFIG)?;
        Ok(path)
    }

    /// Resolve the effective model: `name` may be a preset name or a raw model id.
    pub fn resolve(&self, name: Option<&str>) -> Result<ResolvedModel> {
        let mut base = ResolvedModel {
            name: self.model.model.clone(),
            provider: self.model.provider.clone(),
            model: self.model.model.clone(),
            base_url: self.model.base_url.clone(),
            api_key: self.model.api_key.clone(),
            api_key_env: self.model.api_key_env.clone(),
            stream_usage: self.model.stream_usage,
        };
        if let Some(want) = name {
            if let Some(p) = self.preset.iter().find(|p| p.name == want) {
                base.name = p.name.clone();
                if let Some(v) = &p.provider {
                    base.provider = v.clone();
                }
                if let Some(v) = &p.model {
                    base.model = v.clone();
                }
                if let Some(v) = &p.base_url {
                    base.base_url = v.clone();
                }
                if let Some(v) = &p.api_key {
                    base.api_key = v.clone();
                }
                if let Some(v) = &p.api_key_env {
                    base.api_key_env = v.clone();
                }
            } else if want.contains('/') || !want.is_empty() {
                base.name = want.to_string();
                base.model = want.to_string();
            }
        }
        base.api_key = base.key();
        Ok(base)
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
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub api_key_env: String,
    pub stream_usage: bool,
}

impl ResolvedModel {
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

    pub fn describe(&self) -> String {
        format!("{} ({}, {} @ {})", self.name, self.provider, self.model, self.base_url)
    }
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
    fn resolve_preset_and_raw_model() {
        let c: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let r = c.resolve(None).unwrap();
        assert_eq!(r.model, "claude-opus-5-5");
        let r = c.resolve(Some("gpt-5")).unwrap();
        assert_eq!(r.model, "gpt-5");
    }
}
