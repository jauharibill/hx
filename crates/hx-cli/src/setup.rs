use crate::config::{self, Config};
use crate::connect;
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

/// Raised by a step when the user picks "back to the previous menu".
#[derive(Debug)]
pub struct Back;

impl std::fmt::Display for Back {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("back")
    }
}

impl std::error::Error for Back {}

pub fn is_back(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Back>().is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Section {
    Provider,
    Telegram,
    Slack,
}


/// Interactive provider/model/API-key wizard (`hx connect`).
pub async fn run_connect(cfg_arg: Option<&Path>, force: bool) -> Result<()> {
    match run_sections(cfg_arg, vec![Section::Provider], force).await {
        Err(e) if is_back(&e) => {
            println!("cancelled");
            Ok(())
        }
        other => other,
    }
}

/// Interactive Telegram/Slack channel setup (`hx setup`).
pub async fn run_setup(cfg_arg: Option<&Path>, target: Option<SetupTarget>, force: bool) -> Result<()> {
    let from_menu = target.is_none();
    let mut target = target;
    loop {
        let t = match target.take() {
            Some(t) => t,
            None => match choose_setup_target()? {
                Some(t) => t,
                None => {
                    println!("cancelled");
                    return Ok(());
                }
            },
        };
        let sections = match t {
            SetupTarget::Telegram => vec![Section::Telegram],
            SetupTarget::Slack => vec![Section::Slack],
            SetupTarget::Channels => vec![Section::Telegram, Section::Slack],
        };
        match run_sections(cfg_arg, sections, force).await {
            Err(e) if is_back(&e) && from_menu => println!(),
            Err(e) if is_back(&e) => {
                println!("cancelled");
                return Ok(());
            }
            other => return other,
        }
    }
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
            Section::Provider => crate::init::configure_model(&mut cfg).await?,
            Section::Telegram => configure_telegram(&mut cfg).await?,
            Section::Slack => configure_slack(&mut cfg).await?,
        }
    }

    finish(cfg_arg, &cfg, &sections).await
}

/// Summary → save → (for channels) install/start the gateway.
async fn finish(cfg_arg: Option<&Path>, cfg: &Config, sections: &[Section]) -> Result<()> {
    let path = Config::path(cfg_arg);
    let has_provider = sections.contains(&Section::Provider);
    let has_channels = sections.iter().any(|s| matches!(s, Section::Telegram | Section::Slack));

    println!();
    print_summary(cfg, has_provider, has_channels);
    if !confirm(&format!("Save to {}?", path.display()), true)? {
        println!("cancelled");
        return Ok(());
    }
    Config::save(&path, cfg)?;
    println!("saved {}", path.display());
    if has_provider && !has_channels {
        println!("next: `hx doctor` then `hx run \"say hi\"`");
        return Ok(());
    }
    // Serve exactly the channels this run set up, so a half-configured
    // channel elsewhere in the file cannot take the gateway down.
    start_gateway(cfg_arg, cfg, serve_channel(sections)).await;
    Ok(())
}

/// Install/start `hx serve --channel <channel>`. Returns true when a gateway
/// process is confirmed running afterwards.
pub(crate) async fn start_gateway(cfg_arg: Option<&Path>, cfg: &Config, channel: &str) -> bool {
    if cfg.guardrails.mode == crate::guard::PermissionMode::Permission {
        println!("note: `hx serve` has no interactive approval prompt; the `ask` permission denies tool asks.");
        println!("      set `[guardrails] mode` to `plan` (read-only) or `yolo` (tools allowed) for channels.");
    }
    // A gateway an earlier setup started by hand would poll the same bot.
    stop_detached_serve().await;
    match crate::service::install(cfg_arg, &cfg, channel) {
        Ok(svc) => {
            println!("started: `hx serve --channel {channel}` as a {} (starts at login/boot, restarts if it exits)", svc.kind);
            println!("service: {}", svc.file.display());
            println!("log    : {}", crate::service::log_path().display());
            println!("stop   : `hx service uninstall`");
            if let Some(note) = svc.note {
                println!("note   : {note}");
            }
            let ok = gateway_alive().await;
            println!("status : {}", crate::service::status());
            return ok;
        }
        Err(e) => println!("could not install the autostart service: {e:#}"),
    }
    match start_background_serve(cfg_arg, channel).await {
        Ok(started) => {
            println!("{}: `hx serve --channel {channel}` (pid {}, not restarted after reboot)", started.verb, started.pid);
            println!("log : {}", started.log.display());
            println!("stop: kill {}", started.pid);
            gateway_alive().await
        }
        Err(e) => {
            println!("could not start the gateway in the background: {e:#}");
            println!("run it yourself: `hx serve --channel {channel}`");
            false
        }
    }
}

/// Give the gateway a few seconds to crash on a bad config before calling it up.
async fn gateway_alive() -> bool {
    tokio::time::sleep(Duration::from_secs(3)).await;
    !crate::service::serve_processes().is_empty()
}

/// Stop a gateway an earlier setup spawned directly (pid in ~/.hx/serve.pid).
async fn stop_detached_serve() {
    let pid_path = serve_pid_path();
    if let Some(old) = std::fs::read_to_string(&pid_path).ok().and_then(|s| s.trim().parse::<u32>().ok()) {
        if process_alive(old) {
            terminate(old);
            for _ in 0..30 {
                if !process_alive(old) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    let _ = std::fs::remove_file(&pid_path);
}

pub(crate) fn serve_channel(sections: &[Section]) -> &'static str {
    let tg = sections.contains(&Section::Telegram);
    let slack = sections.contains(&Section::Slack);
    match (tg, slack) {
        (true, true) => "all",
        (false, true) => "slack",
        _ => "telegram",
    }
}

struct Started {
    pid: u32,
    log: std::path::PathBuf,
    verb: &'static str,
}

fn serve_pid_path() -> std::path::PathBuf {
    config::hx_dir().join("serve.pid")
}

/// Start `hx serve --channel <channel>` detached from this terminal, replacing
/// a gateway an earlier setup started so it picks up the new tokens.
async fn start_background_serve(cfg_arg: Option<&Path>, channel: &str) -> Result<Started> {
    let dir = config::hx_dir();
    std::fs::create_dir_all(dir.join("logs")).context("create ~/.hx/logs")?;
    let log = dir.join("logs").join("serve.log");
    let pid_path = serve_pid_path();

    let mut verb = "started";
    if let Some(old) = std::fs::read_to_string(&pid_path).ok().and_then(|s| s.trim().parse::<u32>().ok()) {
        if process_alive(old) {
            terminate(old);
            for _ in 0..30 {
                if !process_alive(old) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            verb = "restarted";
        }
    }

    let exe = std::env::current_exe().context("locate hx binary")?;
    let out = std::fs::OpenOptions::new().create(true).append(true).open(&log).context("open serve log")?;
    let err = out.try_clone()?;
    let mut cmd = std::process::Command::new(exe);
    if let Some(p) = cfg_arg {
        cmd.arg("--config").arg(p);
    }
    cmd.args(["serve", "--channel", channel])
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group: ctrl-c in this terminal must not reach the gateway.
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().context("spawn hx serve")?;
    let pid = child.id();

    // A bad token or config fails fast; report it instead of a dead pid.
    tokio::time::sleep(Duration::from_secs(2)).await;
    if let Some(status) = child.try_wait()? {
        let _ = std::fs::remove_file(&pid_path);
        let tail = std::fs::read_to_string(&log).unwrap_or_default();
        let tail: Vec<&str> = tail.lines().rev().take(5).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        bail!("hx serve exited ({status}):\n{}", tail.join("\n"));
    }
    std::fs::write(&pid_path, pid.to_string()).context("write serve.pid")?;
    Ok(Started { pid, log, verb })
}

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    pid > 0 && pid <= i32::MAX as u32 && unsafe { kill(pid as i32, 0) } == 0
}

#[cfg(unix)]
fn terminate(pid: u32) {
    if pid > 0 && pid <= i32::MAX as u32 {
        unsafe {
            kill(pid as i32, 15);
        }
    }
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}

#[cfg(not(unix))]
fn terminate(_pid: u32) {}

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

pub(crate) async fn configure_provider(cfg: &mut Config) -> Result<()> {
    println!("Provider & model (API key)\n");
    let items = connect::catalog(cfg);
    let choice = match choose_provider(&items)? {
        Some(c) => c,
        None => return Err(Back.into()),
    };
    println!();
    let is_custom = choice.custom || choice.creates;
    // A custom row owns the dialect, url and key; prefill from the entry.
    let stored = if choice.custom { cfg.custom_provider(&choice.provider).cloned() } else { None };
    let mut dialect = stored.as_ref().map(|c| c.dialect.clone()).unwrap_or_else(|| choice.provider.clone());
    if choice.creates {
        dialect = choose_dialect()?;
    }

    let default_base = stored.as_ref().map(|c| c.base_url.clone()).unwrap_or_else(|| choice.base_url.clone());
    let base_url = loop {
        let raw = if default_base.is_empty() {
            prompt_required("Base URL (e.g. https://api.openai.com/v1): ")?
        } else {
            prompt_with_default("Base URL", &default_base)?
        };
        if is_http_url(&raw) {
            break canonical_base(&dialect, &raw);
        }
        println!("Base URL must start with http:// or https://");
    };

    let name = match &stored {
        Some(c) => c.name.clone(),
        None if choice.creates => prompt_provider_name(cfg, &base_url)?,
        None => String::new(),
    };

    // Offer to keep a literal key already stored for this target.
    let keep = if is_custom {
        stored.as_ref().map(|c| c.api_key.clone()).unwrap_or_default()
    } else if cfg.model.provider == choice.provider
        && !cfg.model.api_key.is_empty()
        && canonical_base(&choice.provider, &cfg.model.base_url) == base_url
    {
        cfg.model.api_key.clone()
    } else {
        String::new()
    };
    let key_label = if choice.key_required { "API key" } else { "API key (optional, Enter to skip)" };
    let mut use_existing = !keep.is_empty()
        && keep_or_replace(&format!("API key already set for this provider ({})", mask(&keep)))?;
    let (api_key, api_key_env, mut available) = loop {
        let mut api_key = if use_existing { keep.clone() } else { read_secret(&format!("{key_label}: "))? };
        while choice.key_required && api_key.is_empty() {
            println!("API key is required for {}.", choice.label);
            api_key = read_secret("API key: ")?;
        }
        // A named provider can read its key from an env var instead of the file.
        let mut api_key_env = String::new();
        if choice.creates && api_key.is_empty() {
            api_key_env = prompt_line("API key env var (optional, Enter to skip): ")?.to_ascii_uppercase();
        }
        let probe_key =
            if api_key.is_empty() { stored.as_ref().map(|c| c.key()).unwrap_or_default() } else { api_key.clone() };
        match list_models(&dialect, &base_url, &probe_key).await {
            Ok(models) if !models.is_empty() => {
                println!("connected: {} model(s) available", models.len());
                break (api_key, api_key_env, models);
            }
            Ok(_) => {
                println!("connected: provider returned no models");
                break (api_key, api_key_env, Vec::new());
            }
            Err(e) => {
                println!("connection check failed: {e:#}");
                match choose_on_failure("API key")? {
                    Recover::Retry => use_existing = false,
                    Recover::UseAnyway => break (api_key, api_key_env, Vec::new()),
                    Recover::Back => return Err(Back.into()),
                }
            }
        }
    };
    if available.is_empty() {
        let hint = stored.as_ref().map(|c| c.models.clone()).unwrap_or_default();
        if !hint.is_empty() {
            println!("using the {} model(s) saved with this provider", hint.len());
            available = hint;
        }
    }
    let model = if available.is_empty() { prompt_required("Model id: ")? } else { choose_model(&available)? };

    if is_custom {
        let mut entry = stored.unwrap_or_default();
        entry.name = name;
        entry.dialect = dialect.clone();
        entry.base_url = base_url.clone();
        if !api_key.is_empty() {
            entry.api_key = api_key;
            entry.api_key_env.clear();
        }
        if !api_key_env.is_empty() {
            entry.api_key_env = api_key_env;
            entry.api_key.clear();
        }
        connect::use_custom_provider(cfg, &entry, &model)?;
    } else {
        cfg.model.provider = dialect.clone();
        cfg.model.model = model.clone();
        cfg.model.base_url = base_url.clone();
        cfg.model.api_key = api_key.clone();
        if cfg.model.api_key_env.is_empty() {
            cfg.model.api_key_env = "HX_API_KEY".to_string();
        }
    }

    // Show what was resolved: for a named provider the url/key live in the entry.
    let r = cfg.resolve(None)?;
    println!();
    println!("provider : {}", r.provider_name);
    println!("base url : {}", r.base_url);
    println!("model    : {}", r.model);
    println!("api key  : {}", if r.api_key.is_empty() { "not set" } else { "set (hidden)" });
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

/// Returns the token when it was verified, None when saved unverified.
async fn prompt_verified_token(
    label: &str,
    current_inline: &mut String,
    env_name: &str,
    kind: TokenKind,
    client: &reqwest::Client,
) -> Result<Option<String>> {
    let env_name = if env_name.is_empty() { default_token_env(kind) } else { env_name };
    let existing = if !current_inline.is_empty() {
        current_inline.clone()
    } else {
        std::env::var(env_name).ok().filter(|v| !v.is_empty()).unwrap_or_default()
    };
    let source = if !current_inline.is_empty() { "config".to_string() } else { format!("env {env_name}") };
    let mut keep = !existing.is_empty()
        && keep_or_replace(&format!("{label} already set ({source}, {})", mask(&existing)))?;
    loop {
        let input = if keep { String::new() } else { read_secret(&format!("{label}: "))? };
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
                return Ok(Some(candidate));
            }
            Err(e) => {
                println!("verification failed: {e:#}");
                match choose_on_failure("token")? {
                    Recover::Retry => keep = false,
                    Recover::UseAnyway => {
                        if !input.is_empty() {
                            *current_inline = input;
                        }
                        println!("token saved unverified");
                        return Ok(None);
                    }
                    Recover::Back => return Err(Back.into()),
                }
                println!();
            }
        }
    }
}

/// What to do after a failed check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recover {
    Retry,
    UseAnyway,
    Back,
}

pub(crate) fn choose_on_failure(what: &str) -> Result<Recover> {
    println!("  1) enter a new {what} and try again");
    println!("  2) use it anyway (save unverified)");
    println!("  3) back to the previous menu");
    loop {
        match prompt_with_default("Choose", "1")?.as_str() {
            "1" | "r" | "retry" => return Ok(Recover::Retry),
            "2" | "u" | "use" => return Ok(Recover::UseAnyway),
            "3" | "b" | "back" | "0" => return Ok(Recover::Back),
            _ => println!("choose 1, 2 or 3"),
        }
    }
}

/// Ask whether to keep an already configured secret. True = keep.
pub(crate) fn keep_or_replace(what: &str) -> Result<bool> {
    println!("{what}");
    println!("  1) keep the current value");
    println!("  2) replace it with a new value");
    loop {
        match prompt_with_default("Choose", "1")?.as_str() {
            "1" | "k" | "keep" => return Ok(true),
            "2" | "r" | "replace" | "new" => return Ok(false),
            _ => println!("choose 1 or 2"),
        }
    }
}

/// `sk-a…wxyz` — enough to recognise a secret without revealing it.
pub(crate) fn mask(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        return "****".into();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

pub(crate) async fn configure_telegram(cfg: &mut Config) -> Result<()> {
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
    let token = prompt_verified_token(
        "Telegram bot token",
        &mut cfg.telegram.bot_token,
        &cfg.telegram.bot_token_env,
        TokenKind::TelegramBot,
        &client,
    )
    .await?;
    if let Some(token) = token {
        match crate::channel::telegram::register_menu(&client, &token).await {
            Ok(()) => println!("command menu registered (type / in the chat)"),
            Err(e) => println!("command menu not registered yet, `hx serve` will retry: {e:#}"),
        }
    }
    cfg.telegram.allow_users = prompt_telegram_users(&cfg.telegram.allow_users)?;
    cfg.telegram.enabled = true;
    println!();
    println!(
        "telegram : enabled, allow_users: {}",
        describe_telegram_allow(&cfg.telegram.allow_users)
    );
    Ok(())
}

pub(crate) async fn configure_slack(cfg: &mut Config) -> Result<()> {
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

pub(crate) fn print_summary(cfg: &Config, show_model: bool, show_channels: bool) {
    println!("summary:");
    if show_model {
        println!("  model   : {} / {} @ {}", cfg.model.provider, cfg.model.model, cfg.model.base_url);
        println!(
            "  api key : {}",
            match cfg.resolve(None) {
                Ok(m) if m.has_credentials() => m.auth_label(),
                _ => "missing (run `hx init` or set env)".to_string(),
            }
        );
    }
    if show_channels {
        if !show_model && cfg.resolve(None).map(|m| !m.has_credentials()).unwrap_or(true) {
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

/// None = back.
fn choose_provider(items: &[connect::CatalogItem]) -> Result<Option<connect::CatalogItem>> {
    println!("Provider (API key auth):");
    for (i, p) in items.iter().enumerate() {
        println!("  {:>2}) {}", i + 1, p.label);
    }
    println!("   0) Back");
    loop {
        let input = prompt_with_default("Choose provider", "1")?;
        match input.parse::<usize>() {
            Ok(0) => return Ok(None),
            Ok(n) if n >= 1 && n <= items.len() => return Ok(Some(items[n - 1].clone())),
            _ => println!("choose a number from 0 to {}", items.len()),
        }
    }
}

/// Wire protocol picker for a new named provider.
fn choose_dialect() -> Result<String> {
    println!("Wire protocol for the new provider:");
    println!("  1) openai_compat — OpenAI Chat Completions");
    println!("  2) anthropic — Claude Messages API");
    loop {
        let input = prompt_with_default("Choose", "1")?;
        match input.to_lowercase().as_str() {
            "1" | "openai_compat" => return Ok("openai_compat".into()),
            "2" | "anthropic" => return Ok("anthropic".into()),
            _ => println!("choose 1 or 2"),
        }
    }
}

/// Ask for the name of a new `[[custom_providers]]` entry until it is valid.
fn prompt_provider_name(cfg: &Config, base_url: &str) -> Result<String> {
    let default = connect::unique_provider_name(cfg, base_url);
    loop {
        let v = prompt_with_default("Provider name", &default)?.to_lowercase();
        if v.is_empty() {
            println!("a name is required ([a-z0-9_-]+)");
            continue;
        }
        let probe = config::CustomProvider { name: v.clone(), ..Default::default() };
        match probe.validate(&cfg.custom_providers) {
            Ok(()) => return Ok(v),
            Err(e) => println!("{e}"),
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

/// Models the provider serves to these credentials, fetched live so new
/// releases show up without a new hx build.
///
/// - `anthropic` / `claude_subscription`: `GET /v1/models` (paged), newest
///   first as Anthropic returns them; the subscription uses the OAuth bearer.
/// - `codex`: the ChatGPT backend's model list for the logged-in plan.
/// - anything else: OpenAI-compatible `GET /v1/models`, sorted by id.
pub async fn list_models(provider_kind: &str, base_url: &str, api_key: &str) -> Result<Vec<String>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("build http client")?;
    match provider_kind {
        "anthropic" => list_anthropic(&client, base_url, Auth::Key(api_key)).await,
        "claude_subscription" => {
            let token = crate::oauth::claude_access_token().await?;
            let base = if base_url.trim().is_empty() { "https://api.anthropic.com" } else { base_url };
            list_anthropic(&client, base, Auth::ClaudeOauth(&token)).await
        }
        "codex" => list_codex(&client, base_url).await,
        _ => {
            let url = format!("{}/models", provider::openai_base(base_url));
            let mut req = client.get(&url);
            if !api_key.is_empty() {
                req = req.bearer_auth(api_key);
            }
            let v = get_json(req).await?;
            let mut ids = model_ids(&v);
            ids.sort_by_key(|s| s.to_lowercase());
            ids.dedup();
            Ok(ids)
        }
    }
}

enum Auth<'a> {
    Key(&'a str),
    ClaudeOauth(&'a str),
}

async fn get_json(req: reqwest::RequestBuilder) -> Result<Value> {
    let resp = req.send().await.context("request failed")?;
    let status = resp.status();
    let body = resp.text().await.context("read response failed")?;
    if !status.is_success() {
        bail!("HTTP {status}: {}", provider::truncate(&body, 300));
    }
    serde_json::from_str(&body).context("invalid JSON response")
}

async fn list_anthropic(client: &reqwest::Client, base_url: &str, auth: Auth<'_>) -> Result<Vec<String>> {
    let base = provider::anthropic_base(base_url);
    let mut ids: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    // Anthropic pages with has_more/last_id; a few pages is plenty.
    for _ in 0..10 {
        let mut url = format!("{base}/models?limit=1000");
        if let Some(a) = &after {
            url.push_str(&format!("&after_id={a}"));
        }
        let mut req = client.get(&url).header("anthropic-version", "2023-06-01");
        req = match auth {
            Auth::Key(k) if !k.is_empty() => req.header("x-api-key", k),
            Auth::Key(_) => req,
            Auth::ClaudeOauth(t) => req.bearer_auth(t).header("anthropic-beta", "oauth-2025-04-20"),
        };
        let v = get_json(req).await?;
        for id in model_ids(&v) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        match (v["has_more"].as_bool(), v["last_id"].as_str()) {
            (Some(true), Some(last)) if after.as_deref() != Some(last) => after = Some(last.to_string()),
            _ => break,
        }
    }
    Ok(ids)
}

async fn list_codex(client: &reqwest::Client, base_url: &str) -> Result<Vec<String>> {
    let (token, account) = crate::oauth::codex_access().await?;
    let base = base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() { provider::codex::CODEX_BASE } else { base };
    let req = client
        .get(format!("{base}/models?client_version={}", provider::codex::CLIENT_VERSION))
        .bearer_auth(token)
        .header("chatgpt-account-id", account)
        .header("originator", "codex_cli_rs");
    let v = get_json(req).await?;
    Ok(codex_model_ids(&v))
}

/// `{"data":[{"id":…}]}` (OpenAI / Anthropic) or a bare array, in server order.
fn model_ids(v: &Value) -> Vec<String> {
    let Some(arr) = v["data"].as_array().or_else(|| v.as_array()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = Vec::new();
    for id in arr.iter().filter_map(|e| e["id"].as_str()) {
        if !ids.iter().any(|x| x == id) {
            ids.push(id.to_string());
        }
    }
    ids
}

/// ChatGPT backend: `{"models":[{"slug":…,"visibility":"list"|"hide",…}]}`.
fn codex_model_ids(v: &Value) -> Vec<String> {
    let Some(arr) = v["models"].as_array().or_else(|| v["data"].as_array()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = Vec::new();
    for e in arr {
        if e["visibility"].as_str() == Some("hide") {
            continue;
        }
        if let Some(id) = e["slug"].as_str().or_else(|| e["id"].as_str()) {
            if !ids.iter().any(|x| x == id) {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

pub(crate) fn choose_model(models: &[String]) -> Result<String> {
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

pub(crate) fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    let n = std::io::stdin().read_line(&mut s)?;
    if n == 0 {
        bail!("cancelled (end of input)");
    }
    Ok(s.trim().to_string())
}

pub(crate) fn prompt_with_default(label: &str, default: &str) -> Result<String> {
    let v = prompt_line(&format!("{label} [{default}]: "))?;
    if v.is_empty() { Ok(default.to_string()) } else { Ok(v) }
}

pub(crate) fn prompt_required(label: &str) -> Result<String> {
    loop {
        let v = prompt_line(label)?;
        if !v.is_empty() {
            return Ok(v);
        }
        println!("value required");
    }
}

pub(crate) fn confirm(question: &str, default_yes: bool) -> Result<bool> {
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

pub(crate) fn read_secret(prompt: &str) -> Result<String> {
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
        assert_eq!(model_ids(&openai), vec!["gpt-b".to_string(), "gpt-a".to_string()], "server order, deduped");
        let anthropic = json!({"data": [{"type": "model", "id": "claude-new"}, {"type": "model", "id": "claude-old"}]});
        assert_eq!(model_ids(&anthropic), vec!["claude-new".to_string(), "claude-old".to_string()]);
        assert!(model_ids(&json!({"data": []})).is_empty());
    }

    #[test]
    fn codex_model_ids_reads_slugs_and_skips_hidden() {
        let v = json!({"models": [
            {"slug": "gpt-6-codex", "visibility": "list"},
            {"slug": "internal", "visibility": "hide"},
            {"slug": "gpt-6"},
            {"slug": "gpt-6"}
        ]});
        assert_eq!(codex_model_ids(&v), vec!["gpt-6-codex".to_string(), "gpt-6".to_string()]);
        assert!(codex_model_ids(&json!({})).is_empty());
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
    fn serve_targets_only_the_channels_just_set_up() {
        assert_eq!(serve_channel(&[Section::Telegram]), "telegram");
        assert_eq!(serve_channel(&[Section::Slack]), "slack");
        assert_eq!(serve_channel(&[Section::Telegram, Section::Slack]), "all");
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
        let builtins = connect::catalog(&Config::default());
        assert!(builtins.len() >= 5);
        assert!(builtins.iter().any(|p| p.provider == "anthropic" && p.key_required));
        assert!(builtins.iter().any(|p| p.provider == "openai_compat" && p.key_required));
        assert!(builtins.iter().any(|p| p.creates), "the custom-endpoint row exists");
    }

    #[test]
    fn custom_providers_appear_in_the_cli_catalog() {
        let mut cfg = Config::default();
        cfg.custom_providers.push(config::CustomProvider {
            name: "myco".into(),
            dialect: "anthropic".into(),
            base_url: "https://myco.example/v1".into(),
            ..Default::default()
        });
        let items = connect::catalog(&cfg);
        let mine = items.iter().find(|i| i.custom).expect("custom row listed");
        assert_eq!(mine.label, "myco (custom)");
        assert_eq!(mine.provider, "myco");
        assert_eq!(mine.base_url, "https://myco.example/v1");
        // the create row still comes last
        assert!(items.last().map(|i| i.creates).unwrap_or(false));
    }
}
