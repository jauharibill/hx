use crate::config::Config;
use crate::provider;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

const TELEGRAM_API: &str = "https://api.telegram.org";
const SLACK_API: &str = "https://slack.com/api";

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ConnectTarget {
    Provider,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SetupTarget {
    Telegram,
    Slack,
    Channels,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Provider,
    Telegram,
    Slack,
}

struct ProviderChoice {
    label: &'static str,
    provider: &'static str,
    base_url: &'static str,
    key_required: bool,
}

const PROVIDERS: &[ProviderChoice] = &[
    ProviderChoice {
        label: "Anthropic (Claude API key)",
        provider: "anthropic",
        base_url: "https://api.anthropic.com",
        key_required: true,
    },
    ProviderChoice {
        label: "OpenAI",
        provider: "openai_compat",
        base_url: "https://api.openai.com/v1",
        key_required: true,
    },
    ProviderChoice {
        label: "OpenRouter",
        provider: "openai_compat",
        base_url: "https://openrouter.ai/api/v1",
        key_required: true,
    },
    ProviderChoice {
        label: "DeepSeek",
        provider: "openai_compat",
        base_url: "https://api.deepseek.com/v1",
        key_required: true,
    },
    ProviderChoice {
        label: "Groq",
        provider: "openai_compat",
        base_url: "https://api.groq.com/openai/v1",
        key_required: true,
    },
    ProviderChoice {
        label: "Ollama (local, no key needed)",
        provider: "openai_compat",
        base_url: "http://127.0.0.1:11434/v1",
        key_required: false,
    },
    ProviderChoice {
        label: "LiteLLM / aswap proxy (local)",
        provider: "openai_compat",
        base_url: "http://127.0.0.1:8787/v1",
        key_required: false,
    },
    ProviderChoice {
        label: "Custom OpenAI-compatible endpoint",
        provider: "openai_compat",
        base_url: "",
        key_required: false,
    },
];

/// Interactive provider/model/API-key wizard (`hx connect`).
pub async fn run_connect(cfg_arg: Option<&Path>, force: bool) -> Result<()> {
    run_sections(cfg_arg, vec![Section::Provider], force).await
}

/// Interactive Telegram/Slack channel setup (`hx setup`).
pub async fn run_setup(cfg_arg: Option<&Path>, target: Option<SetupTarget>, force: bool) -> Result<()> {
    let target = match target {
        Some(t) => t,
        None => match choose_setup_target()? {
            Some(t) => t,
            None => {
                println!("cancelled");
                return Ok(());
            }
        },
    };
    let sections = match target {
        SetupTarget::Telegram => vec![Section::Telegram],
        SetupTarget::Slack => vec![Section::Slack],
        SetupTarget::Channels => vec![Section::Telegram, Section::Slack],
    };
    run_sections(cfg_arg, sections, force).await
}

async fn run_sections(cfg_arg: Option<&Path>, sections: Vec<Section>, force: bool) -> Result<()> {
    let path = Config::path(cfg_arg);
    let existed = path.exists();
    let mut cfg = if existed { Config::load(cfg_arg)? } else { Config::default() };
    if existed && !force && !confirm(&format!("Update existing config {}?", path.display()), true)? {
        println!("cancelled");
        return Ok(());
    }

    for (i, section) in sections.iter().enumerate() {
        if i > 0 {
            println!();
        }
        match section {
            Section::Provider => configure_provider(&mut cfg).await?,
            Section::Telegram => configure_telegram(&mut cfg).await?,
            Section::Slack => configure_slack(&mut cfg).await?,
        }
    }

    let has_provider = sections.contains(&Section::Provider);
    let has_channels = sections.iter().any(|s| matches!(s, Section::Telegram | Section::Slack));

    println!();
    print_summary(&cfg, has_provider, has_channels);
    if !confirm(&format!("Save to {}?", path.display()), true)? {
        println!("cancelled");
        return Ok(());
    }
    Config::save(&path, &cfg)?;
    println!("saved {}", path.display());
    if has_provider && !has_channels {
        println!("next: `hx doctor` then `hx run \"say hi\"`");
    } else {
        let hint = if cfg.telegram.enabled && cfg.slack.enabled {
            "all"
        } else if cfg.slack.enabled {
            "slack"
        } else {
            "telegram"
        };
        println!("next: `hx doctor`, then `hx serve --channel {hint}`");
        if cfg.guardrails.mode == crate::guard::PermissionMode::Permission {
            println!("note: `hx serve` has no interactive approval prompt; `permission` mode denies tool asks.");
            println!("      use `hx --mode plan serve ...` (read-only) or `hx --mode full-access serve ...` (tools allowed).");
        }
    }
    Ok(())
}

fn choose_setup_target() -> Result<Option<SetupTarget>> {
    println!("hx setup — Telegram / Slack channel setup\n");
    println!("  1) Telegram channel");
    println!("  2) Slack channel");
    println!("  3) Telegram + Slack channels");
    println!("  0) Cancel");
    loop {
        let input = prompt_with_default("Choose", "1")?;
        match input.to_lowercase().as_str() {
            "1" | "telegram" | "tg" => return Ok(Some(SetupTarget::Telegram)),
            "2" | "slack" => return Ok(Some(SetupTarget::Slack)),
            "3" | "channels" | "all" => return Ok(Some(SetupTarget::Channels)),
            "0" | "q" | "cancel" => return Ok(None),
            _ => println!("choose a number from 0 to 3"),
        }
    }
}

async fn configure_provider(cfg: &mut Config) -> Result<()> {
    println!("Provider & model (API key auth; no subscription/OAuth login)\n");
    let choice = choose_provider()?;
    println!();

    let base_default = if choice.base_url.is_empty() { None } else { Some(choice.base_url) };
    let base_url = match base_default {
        Some(default) => loop {
            let raw = prompt_with_default("Base URL", default)?;
            if is_http_url(&raw) {
                break canonical_base(choice.provider, &raw);
            }
            println!("Base URL must start with http:// or https://");
        },
        None => loop {
            let raw = prompt_required("Base URL (e.g. https://api.openai.com/v1): ")?;
            if is_http_url(&raw) {
                break canonical_base(choice.provider, &raw);
            }
            println!("Base URL must start with http:// or https://");
        },
    };

    let existing_key = if cfg.model.provider == choice.provider
        && !cfg.model.api_key.is_empty()
        && canonical_base(choice.provider, &cfg.model.base_url) == base_url
    {
        cfg.model.api_key.clone()
    } else {
        String::new()
    };
    let key_label = if choice.key_required { "API key" } else { "API key (optional, Enter to skip)" };
    let mut api_key = if existing_key.is_empty() {
        read_secret(&format!("{key_label}: "))?
    } else {
        let input = read_secret(&format!("{key_label} [Enter keeps current key]: "))?;
        if input.is_empty() { existing_key } else { input }
    };
    while choice.key_required && api_key.is_empty() {
        println!("API key is required for {}.", choice.label);
        api_key = read_secret("API key: ")?;
    }

    let model = match list_models(choice.provider, &base_url, &api_key).await {
        Ok(models) if !models.is_empty() => {
            println!("connected: {} model(s) available", models.len());
            choose_model(&models)?
        }
        Ok(_) => {
            println!("connected: provider returned no models");
            prompt_required("Model id: ")?
        }
        Err(e) => {
            println!("warning: could not list models: {e:#}");
            prompt_required("Model id: ")?
        }
    };

    cfg.model.provider = choice.provider.to_string();
    cfg.model.model = model;
    cfg.model.base_url = base_url;
    cfg.model.api_key = api_key;
    if cfg.model.api_key_env.is_empty() {
        cfg.model.api_key_env = "HX_API_KEY".to_string();
    }

    println!();
    println!("provider : {}", cfg.model.provider);
    println!("base url : {}", cfg.model.base_url);
    println!("model    : {}", cfg.model.model);
    println!("api key  : {}", if cfg.model.api_key.is_empty() { "not set" } else { "set (hidden)" });
    Ok(())
}

#[derive(Clone, Copy)]
enum TokenKind {
    TelegramBot,
    SlackApp,
    SlackBot,
}

fn default_token_env(kind: TokenKind) -> &'static str {
    match kind {
        TokenKind::TelegramBot => "HX_TELEGRAM_TOKEN",
        TokenKind::SlackApp => "HX_SLACK_APP_TOKEN",
        TokenKind::SlackBot => "HX_SLACK_BOT_TOKEN",
    }
}

fn net_error(e: reqwest::Error, secret: &str) -> anyhow::Error {
    let mut msg = e.to_string();
    if !secret.is_empty() {
        msg = msg.replace(secret, "***");
    }
    anyhow::anyhow!("network error: {msg}")
}

async fn verify_token(kind: TokenKind, client: &reqwest::Client, token: &str) -> Result<String> {
    match kind {
        TokenKind::TelegramBot => {
            let url = format!("{TELEGRAM_API}/bot{token}/getMe");
            let resp = client.get(&url).send().await.map_err(|e| net_error(e, token))?;
            let v: Value = resp.json().await.map_err(|e| net_error(e, token))?;
            if !v["ok"].as_bool().unwrap_or(false) {
                bail!(
                    "Telegram API: {}",
                    v["description"].as_str().unwrap_or("invalid bot token")
                );
            }
            let username = v["result"]["username"].as_str().filter(|s| !s.is_empty()).unwrap_or("bot");
            Ok(format!("@{username}"))
        }
        TokenKind::SlackApp => {
            let resp = client
                .post(format!("{SLACK_API}/apps.connections.open"))
                .bearer_auth(token)
                .header("content-type", "application/x-www-form-urlencoded")
                .send()
                .await
                .map_err(|e| net_error(e, token))?;
            let v: Value = resp.json().await.map_err(|e| net_error(e, token))?;
            if !v["ok"].as_bool().unwrap_or(false) {
                bail!("Slack API: {}", v["error"].as_str().unwrap_or("invalid app token"));
            }
            if v["url"].as_str().unwrap_or("").is_empty() {
                bail!("Slack API: no Socket Mode URL returned");
            }
            Ok("Socket Mode app token (connections:write)".into())
        }
        TokenKind::SlackBot => {
            let resp = client
                .get(format!("{SLACK_API}/auth.test"))
                .bearer_auth(token)
                .send()
                .await
                .map_err(|e| net_error(e, token))?;
            let v: Value = resp.json().await.map_err(|e| net_error(e, token))?;
            if !v["ok"].as_bool().unwrap_or(false) {
                bail!("Slack API: {}", v["error"].as_str().unwrap_or("invalid bot token"));
            }
            let user = v["user"].as_str().filter(|s| !s.is_empty()).unwrap_or("bot");
            let team = v["team"].as_str().filter(|s| !s.is_empty()).unwrap_or("workspace");
            Ok(format!("@{user} ({team})"))
        }
    }
}

async fn prompt_verified_token(
    label: &str,
    current_inline: &mut String,
    env_name: &str,
    kind: TokenKind,
    client: &reqwest::Client,
) -> Result<()> {
    let env_name = if env_name.is_empty() { default_token_env(kind) } else { env_name };
    let existing = if !current_inline.is_empty() {
        current_inline.clone()
    } else {
        std::env::var(env_name).ok().filter(|v| !v.is_empty()).unwrap_or_default()
    };
    let prompt = if existing.is_empty() {
        format!("{label}: ")
    } else {
        format!("{label} [Enter keeps current]: ")
    };
    loop {
        let input = read_secret(&prompt)?;
        let candidate = if input.is_empty() { existing.clone() } else { input.clone() };
        if candidate.is_empty() {
            println!("value required");
            continue;
        }
        match verify_token(kind, client, &candidate).await {
            Ok(info) => {
                if !input.is_empty() {
                    *current_inline = input;
                }
                println!("verified: {info}");
                return Ok(());
            }
            Err(e) => {
                println!("verification failed: {e:#}");
                if confirm("Use this token anyway?", false)? {
                    if !input.is_empty() {
                        *current_inline = input;
                    }
                    println!("token saved unverified");
                    return Ok(());
                }
                println!();
            }
        }
    }
}

async fn configure_telegram(cfg: &mut Config) -> Result<()> {
    println!("Telegram channel setup — Bot API long polling (no public IP needed)\n");
    println!("1. In Telegram, open @BotFather and send /newbot; copy the HTTP API token.");
    println!("2. For your numeric user id, message @userinfobot.\n");
    if cfg.telegram.bot_token_env.is_empty() {
        cfg.telegram.bot_token_env = "HX_TELEGRAM_TOKEN".into();
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("build http client")?;
    prompt_verified_token(
        "Telegram bot token",
        &mut cfg.telegram.bot_token,
        &cfg.telegram.bot_token_env,
        TokenKind::TelegramBot,
        &client,
    )
    .await?;
    cfg.telegram.allow_users = prompt_telegram_users(&cfg.telegram.allow_users)?;
    cfg.telegram.enabled = true;
    println!();
    println!(
        "telegram : enabled, allow_users: {}",
        describe_telegram_allow(&cfg.telegram.allow_users)
    );
    Ok(())
}

async fn configure_slack(cfg: &mut Config) -> Result<()> {
    println!("Slack channel setup — Socket Mode (no public URL needed)\n");
    println!("1. https://api.slack.com/apps -> Create New App -> From scratch");
    println!("2. OAuth & Permissions -> Bot Token Scopes:");
    println!("   chat:write, app_mentions:read, channels:history, groups:history, im:history, mpim:history");
    println!("3. Socket Mode -> Enable Socket Mode; make an App-Level Token with connections:write (xapp-...)");
    println!("4. Event Subscriptions -> Enable Events; bot events:");
    println!("   message.channels, message.groups, message.im, message.mpim");
    println!("5. Install App to workspace; copy Bot User OAuth Token (xoxb-...).\n");
    if cfg.slack.app_token_env.is_empty() {
        cfg.slack.app_token_env = "HX_SLACK_APP_TOKEN".into();
    }
    if cfg.slack.bot_token_env.is_empty() {
        cfg.slack.bot_token_env = "HX_SLACK_BOT_TOKEN".into();
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("build http client")?;
    prompt_verified_token(
        "Slack app-level token (xapp-...)",
        &mut cfg.slack.app_token,
        &cfg.slack.app_token_env,
        TokenKind::SlackApp,
        &client,
    )
    .await?;
    prompt_verified_token(
        "Slack bot token (xoxb-...)",
        &mut cfg.slack.bot_token,
        &cfg.slack.bot_token_env,
        TokenKind::SlackBot,
        &client,
    )
    .await?;
    cfg.slack.require_mention =
        confirm("Require @mention in channels (DMs always answered)?", cfg.slack.require_mention)?;
    cfg.slack.allow_users = prompt_slack_users(&cfg.slack.allow_users)?;
    cfg.slack.enabled = true;
    println!();
    println!(
        "slack    : enabled, require_mention: {}, allow_users: {}",
        cfg.slack.require_mention,
        describe_slack_allow(&cfg.slack.allow_users)
    );
    Ok(())
}

fn prompt_telegram_users(current: &[i64]) -> Result<Vec<i64>> {
    let cur = describe_telegram_allow(current);
    loop {
        let input = prompt_line(&format!(
            "Allowlist Telegram user IDs (comma-separated; empty keeps {cur}; `all` = anyone): "
        ))?;
        if input.is_empty() {
            return Ok(current.to_vec());
        }
        if matches!(input.to_lowercase().as_str(), "all" | "*" | "anyone") {
            return Ok(Vec::new());
        }
        match parse_telegram_users(&input) {
            Ok(ids) => return Ok(ids),
            Err(e) => println!("{e}"),
        }
    }
}

fn prompt_slack_users(current: &[String]) -> Result<Vec<String>> {
    let cur = describe_slack_allow(current);
    loop {
        let input = prompt_line(&format!(
            "Allowlist Slack member IDs (comma-separated, e.g. U01234567; empty keeps {cur}; `all` = anyone): "
        ))?;
        if input.is_empty() {
            return Ok(current.to_vec());
        }
        if matches!(input.to_lowercase().as_str(), "all" | "*" | "anyone") {
            return Ok(Vec::new());
        }
        match parse_slack_users(&input) {
            Ok(ids) => return Ok(ids),
            Err(e) => println!("{e}"),
        }
    }
}

fn parse_telegram_users(raw: &str) -> Result<Vec<i64>> {
    let mut ids = Vec::new();
    for part in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let id: i64 = part
            .parse()
            .map_err(|_| anyhow::anyhow!("`{part}` is not a numeric Telegram user id (use @userinfobot)"))?;
        if id <= 0 {
            bail!("Telegram user id must be positive: `{part}`");
        }
        ids.push(id);
    }
    if ids.is_empty() {
        bail!("no Telegram user ids found");
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

fn parse_slack_users(raw: &str) -> Result<Vec<String>> {
    let mut ids: Vec<String> = Vec::new();
    for part in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let part = part.trim().trim_start_matches('@');
        if part.is_empty() {
            continue;
        }
        let id = part.to_ascii_uppercase();
        if !(id.starts_with('U') || id.starts_with('W')) || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("`{part}` is not a Slack member ID (e.g. U01234567)");
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        bail!("no Slack member ids found");
    }
    Ok(ids)
}

fn describe_telegram_allow(users: &[i64]) -> String {
    if users.is_empty() {
        "anyone".into()
    } else {
        users.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(",")
    }
}

fn describe_slack_allow(users: &[String]) -> String {
    if users.is_empty() {
        "anyone".into()
    } else {
        users.join(",")
    }
}

fn token_state(inline: &str, env_name: &str) -> &'static str {
    if !inline.is_empty() {
        "set"
    } else {
        let env_name = if env_name.is_empty() { "env" } else { env_name };
        match std::env::var(env_name) {
            Ok(v) if !v.is_empty() => "from env",
            _ => "missing",
        }
    }
}

fn print_summary(cfg: &Config, show_model: bool, show_channels: bool) {
    println!("summary:");
    if show_model {
        println!("  model   : {} / {} @ {}", cfg.model.provider, cfg.model.model, cfg.model.base_url);
        println!(
            "  api key : {}",
            if cfg.resolve(None).map(|m| !m.api_key.is_empty()).unwrap_or(false) {
                "set"
            } else {
                "missing (run `hx connect provider` or set env)"
            }
        );
    }
    if show_channels {
        if !show_model && cfg.resolve(None).map(|m| m.api_key.is_empty()).unwrap_or(true) {
            println!("  warning : model API key missing; run `hx connect provider` before `hx serve`");
        }
        if cfg.telegram.enabled {
            println!(
                "  telegram: enabled (token: {}; allow_users: {})",
                token_state(&cfg.telegram.bot_token, &cfg.telegram.bot_token_env),
                describe_telegram_allow(&cfg.telegram.allow_users)
            );
        } else {
            println!("  telegram: disabled");
        }
        if cfg.slack.enabled {
            println!(
                "  slack   : enabled (app token: {}, bot token: {}; require_mention: {}, allow_users: {})",
                token_state(&cfg.slack.app_token, &cfg.slack.app_token_env),
                token_state(&cfg.slack.bot_token, &cfg.slack.bot_token_env),
                cfg.slack.require_mention,
                describe_slack_allow(&cfg.slack.allow_users)
            );
        } else {
            println!("  slack   : disabled");
        }
    }
}

fn choose_provider() -> Result<ProviderChoice> {
    println!("Provider (API key auth):");
    for (i, p) in PROVIDERS.iter().enumerate() {
        println!("  {:>2}) {}", i + 1, p.label);
    }
    loop {
        let input = prompt_with_default("Choose provider", "1")?;
        match input.parse::<usize>() {
            Ok(n) if n >= 1 && n <= PROVIDERS.len() => {
                let p = &PROVIDERS[n - 1];
                return Ok(ProviderChoice { label: p.label, provider: p.provider, base_url: p.base_url, key_required: p.key_required });
            }
            _ => println!("choose a number from 1 to {}", PROVIDERS.len()),
        }
    }
}

fn is_http_url(raw: &str) -> bool {
    raw.starts_with("http://") || raw.starts_with("https://")
}

fn canonical_base(provider_kind: &str, raw: &str) -> String {
    if provider_kind == "anthropic" {
        provider::anthropic_base(raw)
    } else {
        provider::openai_base(raw)
    }
}

pub async fn list_models(provider_kind: &str, base_url: &str, api_key: &str) -> Result<Vec<String>> {
    let url = if provider_kind == "anthropic" {
        format!("{}/models?limit=1000", provider::anthropic_base(base_url))
    } else {
        format!("{}/models", provider::openai_base(base_url))
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("build http client")?;
    let mut req = client.get(&url);
    if provider_kind == "anthropic" {
        if !api_key.is_empty() {
            req = req.header("x-api-key", api_key);
        }
        req = req.header("anthropic-version", "2023-06-01");
    } else if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = req.send().await.context("request failed")?;
    let status = resp.status();
    let body = resp.text().await.context("read response failed")?;
    if !status.is_success() {
        bail!("HTTP {status}: {}", provider::truncate(&body, 300));
    }
    let v: Value = serde_json::from_str(&body).context("invalid JSON response")?;
    Ok(model_ids(&v))
}

fn model_ids(v: &Value) -> Vec<String> {
    let Some(arr) = v["data"].as_array().or_else(|| v.as_array()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = arr
        .iter()
        .filter_map(|e| e["id"].as_str().map(str::to_string))
        .collect();
    ids.sort_by_key(|s| s.to_lowercase());
    ids.dedup();
    ids
}

fn choose_model(models: &[String]) -> Result<String> {
    let shown = models.len().min(60);
    println!("\nAvailable models ({}):", models.len());
    for (i, m) in models.iter().take(shown).enumerate() {
        println!("  {:>3}) {}", i + 1, m);
    }
    if models.len() > shown {
        println!("  ... and {} more; type an id or search text", models.len() - shown);
    }
    println!("Pick a number, or type an exact id / search text.");
    loop {
        let input = prompt_line("Model: ")?;
        if input.is_empty() {
            continue;
        }
        if let Ok(n) = input.parse::<usize>() {
            if n >= 1 && n <= models.len() {
                return Ok(models[n - 1].clone());
            }
            println!("number out of range (1..{})", models.len());
            continue;
        }
        if let Some(m) = models.iter().find(|m| m.eq_ignore_ascii_case(&input)) {
            return Ok(m.clone());
        }
        let lower = input.to_lowercase();
        let matches: Vec<&String> = models.iter().filter(|m| m.to_lowercase().contains(&lower)).collect();
        if matches.len() == 1 {
            return Ok(matches[0].clone());
        }
        if matches.len() > 1 {
            println!("Matches:");
            for m in matches.iter().take(30) {
                println!("  {m}");
            }
            if matches.len() > 30 {
                println!("  ... {} more", matches.len() - 30);
            }
            println!("Type a more specific id.");
            continue;
        }
        println!("using custom model id: {input}");
        return Ok(input);
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    let n = std::io::stdin().read_line(&mut s)?;
    if n == 0 {
        bail!("cancelled (end of input)");
    }
    Ok(s.trim().to_string())
}

fn prompt_with_default(label: &str, default: &str) -> Result<String> {
    let v = prompt_line(&format!("{label} [{default}]: "))?;
    if v.is_empty() { Ok(default.to_string()) } else { Ok(v) }
}

fn prompt_required(label: &str) -> Result<String> {
    loop {
        let v = prompt_line(label)?;
        if !v.is_empty() {
            return Ok(v);
        }
        println!("value required");
    }
}

fn confirm(question: &str, default_yes: bool) -> Result<bool> {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    loop {
        let v = prompt_line(&format!("{question} {hint}: "))?;
        if v.is_empty() {
            return Ok(default_yes);
        }
        match v.to_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("please answer y or n"),
        }
    }
}

fn read_secret(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    #[cfg(unix)]
    let guard = EchoGuard::new();
    let mut s = String::new();
    let read = std::io::stdin().read_line(&mut s);
    #[cfg(unix)]
    {
        let tty = guard.tty;
        drop(guard);
        if tty {
            println!();
        }
    }
    if read? == 0 {
        bail!("cancelled (end of input)");
    }
    Ok(s.trim().to_string())
}

/// Hide typed secrets on Unix terminals via `stty -echo`; restores echo on drop.
#[cfg(unix)]
struct EchoGuard {
    tty: bool,
    changed: bool,
}

#[cfg(unix)]
impl EchoGuard {
    fn new() -> Self {
        use std::io::IsTerminal;
        let tty = std::io::stdin().is_terminal();
        let changed = tty
            && std::process::Command::new("stty")
                .arg("-echo")
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        EchoGuard { tty, changed }
    }
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        if self.changed {
            let _ = std::process::Command::new("stty").arg("echo").status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_ids_accepts_openai_and_anthropic_shapes() {
        let openai = json!({"object": "list", "data": [{"id": "gpt-b"}, {"id": "gpt-a"}, {"id": "gpt-a"}]});
        assert_eq!(model_ids(&openai), vec!["gpt-a".to_string(), "gpt-b".to_string()]);
        let anthropic = json!({"data": [{"type": "model", "id": "claude-x"}]});
        assert_eq!(model_ids(&anthropic), vec!["claude-x".to_string()]);
        assert!(model_ids(&json!({"data": []})).is_empty());
    }

    #[test]
    fn canonical_base_has_single_v1() {
        assert_eq!(canonical_base("openai_compat", "https://api.openai.com"), "https://api.openai.com/v1");
        assert_eq!(canonical_base("openai_compat", "https://api.openai.com/v1/"), "https://api.openai.com/v1");
        assert_eq!(canonical_base("anthropic", "https://api.anthropic.com"), "https://api.anthropic.com/v1");
        assert_eq!(canonical_base("anthropic", "https://api.anthropic.com/v1/"), "https://api.anthropic.com/v1");
    }

    #[test]
    fn http_url_checks_scheme() {
        assert!(is_http_url("http://127.0.0.1:8787/v1"));
        assert!(is_http_url("https://api.openai.com/v1"));
        assert!(!is_http_url("api.openai.com"));
        assert!(!is_http_url(""));
    }

    #[test]
    fn parses_telegram_allowlist() {
        assert_eq!(parse_telegram_users("123, 456 123;789").unwrap(), vec![123, 456, 789]);
        assert!(parse_telegram_users("abc").is_err());
        assert!(parse_telegram_users("-5").is_err());
        assert!(parse_telegram_users(" , ").is_err());
    }

    #[test]
    fn parses_slack_allowlist() {
        assert_eq!(
            parse_slack_users("u01234567, @W0ABC U01234567").unwrap(),
            vec!["U01234567".to_string(), "W0ABC".to_string()]
        );
        assert!(parse_slack_users("C01234567").is_err());
        assert!(parse_slack_users("U01-x").is_err());
        assert!(parse_slack_users("").is_err());
    }

    #[test]
    fn allowlist_descriptions() {
        assert_eq!(describe_telegram_allow(&[]), "anyone");
        assert_eq!(describe_telegram_allow(&[1, 2]), "1,2");
        assert_eq!(describe_slack_allow(&[]), "anyone");
        assert_eq!(describe_slack_allow(&["U1".into()]), "U1");
    }

    #[test]
    fn token_state_prefers_inline_then_env() {
        assert_eq!(token_state("x", "HX_TEST_UNSET_TOKEN_ENV"), "set");
        std::env::remove_var("HX_TEST_UNSET_TOKEN_ENV");
        assert_eq!(token_state("", "HX_TEST_UNSET_TOKEN_ENV"), "missing");
        std::env::set_var("HX_TEST_SET_TOKEN_ENV", "v");
        assert_eq!(token_state("", "HX_TEST_SET_TOKEN_ENV"), "from env");
    }

    #[test]
    fn provider_catalog_has_expected_defaults() {
        assert!(PROVIDERS.len() >= 5);
        assert!(PROVIDERS.iter().any(|p| p.provider == "anthropic" && p.key_required));
        assert!(PROVIDERS.iter().any(|p| p.provider == "openai_compat" && p.key_required));
    }
}
