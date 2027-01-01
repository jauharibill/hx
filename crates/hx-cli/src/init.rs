//! `hx init` — guided onboarding.
//!
//! Steps, each with "back to the previous menu":
//!   1. model: API key provider, or a Claude / ChatGPT subscription login,
//!      verified with a real request before moving on;
//!   2. channels: Telegram, Slack, both, or skip — tokens verified, then the
//!      gateway is started and checked;
//!   3. save. Existing values (API key, bot tokens, logins) are offered as
//!      "keep current / replace" instead of being asked again.

use crate::config::Config;
use crate::oauth::{self, Kind};
use crate::provider::Provider;
use crate::setup::{self, choose_on_failure, confirm, is_back, prompt_line, prompt_with_default, Back, Recover, Section};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use std::path::Path;
use std::time::Duration;

/// Fallback only: the wizard lists the account's models live from `/v1/models`.
const CLAUDE_MODELS: &[&str] = &["claude-sonnet-4-6", "claude-opus-4-6", "claude-haiku-4-5-20251001"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Model,
    Channels,
    Save,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ChannelChoice {
    Telegram,
    Slack,
    Both,
    Skip,
}

pub async fn run_init(cfg_arg: Option<&Path>, template: bool, force: bool) -> Result<()> {
    if template {
        let path = Config::write_default(cfg_arg, force)?;
        println!("wrote {}", path.display());
        println!("edit it, then `hx doctor`; or run `hx init` for the guided setup");
        return Ok(());
    }
    let path = Config::path(cfg_arg);
    let existed = path.exists();
    let mut cfg = if existed { Config::load(cfg_arg)? } else { Config::default() };

    println!("Helix setup — {}", path.display());
    println!("steps: 1) model  2) channels  3) save   (pick `Back` in any menu to return)\n");
    if existed {
        println!("existing config found — current values are offered as `keep` at each step.\n");
    }

    let mut step = Step::Model;
    let mut channels: Vec<Section> = Vec::new();
    loop {
        match step {
            Step::Model => match model_step(&mut cfg, existed).await {
                Ok(()) => step = Step::Channels,
                Err(e) if is_back(&e) => {
                    if confirm("Quit setup without saving?", false)? {
                        println!("cancelled — nothing saved");
                        return Ok(());
                    }
                }
                Err(e) => return Err(e),
            },
            Step::Channels => match channel_step(&mut cfg).await {
                Ok(list) => {
                    channels = list;
                    step = Step::Save;
                }
                Err(e) if is_back(&e) => step = Step::Model,
                Err(e) => return Err(e),
            },
            Step::Save => {
                println!();
                setup::print_summary(&cfg, true, !channels.is_empty());
                println!("  1) save");
                println!("  2) back to channels");
                println!("  3) back to model");
                println!("  0) quit without saving");
                match prompt_with_default("Choose", "1")?.as_str() {
                    "1" | "s" | "save" => break,
                    "2" => step = Step::Channels,
                    "3" => step = Step::Model,
                    "0" | "q" => {
                        println!("cancelled — nothing saved");
                        return Ok(());
                    }
                    _ => println!("choose 0 to 3"),
                }
            }
        }
    }

    Config::save(&path, &cfg)?;
    println!("saved {}", path.display());
    if channels.is_empty() {
        println!("\nnext: `hx chat` (or `hx run \"say hi\"`); add channels later with `hx setup`");
        return Ok(());
    }
    if cfg.guardrails.mode == crate::guard::PermissionMode::Permission {
        println!("note: channels have no interactive approval; `ask` mode denies tool asks.");
        println!("      set `[guardrails] mode` to `plan` or `yolo` for channels.");
    }
    let channel = setup::serve_channel(&channels);
    loop {
        println!();
        if setup::start_gateway(cfg_arg, &cfg, channel).await {
            println!("\ngateway running — message your bot to try it. `hx serve status` shows its state.");
            return Ok(());
        }
        println!("gateway is not running; last log lines:");
        print_log_tail(8);
        println!("  1) retry starting the gateway");
        println!("  2) finish now (start later with `hx serve daemon`)");
        match prompt_with_default("Choose", "1")?.as_str() {
            "2" => return Ok(()),
            _ => continue,
        }
    }
}

fn print_log_tail(n: usize) {
    let log = crate::service::log_path();
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    for l in lines.iter().skip(lines.len().saturating_sub(n)) {
        println!("  | {l}");
    }
    println!("  log: {}", log.display());
}

// ------------------------------------------------------------------ model

async fn model_step(cfg: &mut Config, existed: bool) -> Result<()> {
    if existed {
        if let Ok(r) = cfg.resolve(None) {
            if r.has_credentials() {
                println!("Step 1/3 — model");
                println!("current: {}  ·  auth: {}", r.describe(), r.auth_label());
                println!("  1) keep the current model");
                println!("  2) connect a different model");
                println!("  0) Back");
                loop {
                    match prompt_with_default("Choose", "1")?.as_str() {
                        "1" | "k" | "keep" => return Ok(()),
                        "2" => break,
                        "0" | "b" | "back" => return Err(Back.into()),
                        _ => println!("choose 0, 1 or 2"),
                    }
                }
                println!();
            }
        }
    }
    loop {
        match configure_model(cfg).await {
            Ok(()) => {}
            Err(e) => return Err(e),
        }
        match verify_model(cfg).await? {
            Recover::Retry | Recover::Back => continue, // pick again
            Recover::UseAnyway => return Ok(()),
        }
    }
}

/// Auth mode menu → API key wizard or a subscription login. Back bubbles up.
pub async fn configure_model(cfg: &mut Config) -> Result<()> {
    loop {
        println!("Step 1/3 — connect a model\n");
        println!("How do you want to connect?");
        println!("  1) API key (Anthropic, OpenAI, OpenRouter, DeepSeek, Groq, Ollama, custom…)");
        println!("  2) Claude subscription (Pro/Max) — log in with your claude.ai account");
        println!("  3) ChatGPT subscription (Plus/Pro) — log in like the Codex CLI");
        println!("  0) Back");
        let pick = prompt_with_default("Choose", "1")?;
        println!();
        let res = match pick.as_str() {
            "1" | "key" | "api" => setup::configure_provider(cfg).await,
            "2" | "claude" => subscription(cfg, Kind::Claude).await,
            "3" | "chatgpt" | "codex" => subscription(cfg, Kind::Codex).await,
            "0" | "b" | "back" => return Err(Back.into()),
            _ => {
                println!("choose 0 to 3");
                continue;
            }
        };
        match res {
            Err(e) if is_back(&e) => {
                println!();
                continue;
            }
            other => return other,
        }
    }
}

async fn subscription(cfg: &mut Config, kind: Kind) -> Result<()> {
    println!("{}", kind.label());
    let mut login_needed = true;
    if let Some(who) = oauth::describe(kind) {
        if setup::keep_or_replace(&format!("already logged in ({who})"))? {
            login_needed = false;
        }
    }
    while login_needed {
        let res = match kind {
            Kind::Claude => login_claude().await,
            Kind::Codex => login_codex().await,
        };
        match res {
            Ok(who) => {
                println!("logged in: {who}");
                login_needed = false;
            }
            Err(e) if is_back(&e) => return Err(e),
            Err(e) => {
                println!("login failed: {e:#}");
                println!("  1) try again");
                println!("  2) back to the previous menu");
                if prompt_with_default("Choose", "1")? == "2" {
                    return Err(Back.into());
                }
            }
        }
    }
    let (provider, base, fallback) = match kind {
        Kind::Claude => ("claude_subscription", "https://api.anthropic.com", CLAUDE_MODELS),
        Kind::Codex => ("codex", crate::provider::codex::CODEX_BASE, crate::provider::codex::CODEX_MODELS),
    };
    let list: Vec<String> = match setup::list_models(provider, base, "").await {
        Ok(live) if !live.is_empty() => live,
        Ok(_) => {
            println!("the account returned no models; showing the built-in list");
            fallback.iter().map(|s| s.to_string()).collect()
        }
        Err(e) => {
            println!("could not fetch the account's models ({e:#}); showing the built-in list");
            fallback.iter().map(|s| s.to_string()).collect()
        }
    };
    let model = setup::choose_model(&list)?;
    cfg.model.provider = provider.into();
    cfg.model.base_url = base.into();
    cfg.model.model = model;
    cfg.model.api_key.clear();
    cfg.model.stream_usage = true;
    Ok(())
}

async fn login_claude() -> Result<String> {
    let login = oauth::claude_begin();
    println!("\nOpen this URL and approve (opening your browser):\n\n  {}\n", login.url);
    oauth::open_browser(&login.url);
    println!("After approving, claude.ai shows a code like `abc…#xyz…`.");
    let pasted = prompt_line("Paste the code here (empty = back): ")?;
    if pasted.is_empty() {
        return Err(Back.into());
    }
    let tok = oauth::claude_finish(&login, &pasted).await?;
    Ok(if tok.email.is_empty() { "Claude account".into() } else { tok.email })
}

async fn login_codex() -> Result<String> {
    let login = oauth::codex_begin();
    println!("\nOpen this URL and sign in to ChatGPT (opening your browser):\n\n  {}\n", login.url);
    oauth::open_browser(&login.url);
    println!("waiting for the browser on http://localhost:1455 (up to 5 min)…");
    println!("on a remote/headless machine: after login, copy the address of the failed");
    println!("`localhost:1455/...` page and paste it at the prompt that follows a timeout.");
    let code = match oauth::codex_wait_callback(&login, Duration::from_secs(300)).await {
        Ok(code) => code,
        Err(e) => {
            println!("{e:#}");
            let pasted = prompt_line("Paste the redirect URL or code (empty = back): ")?;
            if pasted.is_empty() {
                return Err(Back.into());
            }
            oauth::codex_code_from_paste(&login, &pasted)?
        }
    };
    let tok = oauth::codex_finish(&login, &code).await?;
    Ok(if tok.email.is_empty() { "ChatGPT account".into() } else { tok.email })
}

/// Send one tiny request with the chosen model. UseAnyway = move on.
async fn verify_model(cfg: &Config) -> Result<Recover> {
    let r = cfg.resolve(None)?;
    println!("\nchecking {} …", r.describe());
    match probe(cfg).await {
        Ok(reply) => {
            println!("model works ✓  (replied: {})", one_line(&reply));
            Ok(Recover::UseAnyway)
        }
        Err(e) => {
            println!("model check failed: {e:#}");
            println!("  1) connect again (pick provider / key / model)");
            println!("  2) keep it anyway and continue");
            loop {
                match prompt_with_default("Choose", "1")?.as_str() {
                    "1" => return Ok(Recover::Retry),
                    "2" => return Ok(Recover::UseAnyway),
                    _ => println!("choose 1 or 2"),
                }
            }
        }
    }
}

fn one_line(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::provider::truncate(&flat, 60)
}

async fn probe(cfg: &Config) -> Result<String> {
    use crate::model::{Message, Request, StreamEvent};
    let r = cfg.resolve(None)?;
    let p: Box<dyn Provider> = match r.provider.as_str() {
        "anthropic" => Box::new(crate::provider::anthropic::Anthropic::new(&r.base_url, &r.api_key)),
        "claude_subscription" => Box::new(crate::provider::anthropic::Anthropic::subscription(&r.base_url)),
        "codex" => Box::new(crate::provider::codex::Codex::new(&r.base_url)),
        _ => Box::new(crate::provider::openai::OpenAiCompat::new(&r.base_url, &r.api_key, false)),
    };
    let req = Request {
        model: r.model.clone(),
        system: "Reply with one short word.".into(),
        messages: vec![Message::user_text("Say ok.")],
        tools: Vec::new(),
        max_tokens: 64,
        reasoning: None,
    };
    let fut = async {
        let mut s = p.stream(req);
        let mut text = String::new();
        while let Some(ev) = s.next().await {
            match ev? {
                StreamEvent::Text(t) => text.push_str(&t),
                StreamEvent::Done(_) => break,
                _ => {}
            }
        }
        Ok::<_, anyhow::Error>(text)
    };
    let text = tokio::time::timeout(Duration::from_secs(60), fut).await.context("timed out after 60s")??;
    Ok(if text.trim().is_empty() { "(empty reply)".into() } else { text })
}

// --------------------------------------------------------------- channels

async fn channel_step(cfg: &mut Config) -> Result<Vec<Section>> {
    loop {
        println!("\nStep 2/3 — chat channels");
        let state = |on: bool| if on { "enabled" } else { "off" };
        println!("  1) Telegram   (currently {})", state(cfg.telegram.enabled));
        println!("  2) Slack      (currently {})", state(cfg.slack.enabled));
        println!("  3) Telegram + Slack");
        println!("  4) Skip — CLI only for now");
        println!("  0) Back to model");
        let choice = match prompt_with_default("Choose", "1")?.as_str() {
            "1" | "telegram" | "tg" => ChannelChoice::Telegram,
            "2" | "slack" => ChannelChoice::Slack,
            "3" | "both" | "all" => ChannelChoice::Both,
            "4" | "skip" | "none" => ChannelChoice::Skip,
            "0" | "b" | "back" => return Err(Back.into()),
            _ => {
                println!("choose 0 to 4");
                continue;
            }
        };
        let sections = match choice {
            ChannelChoice::Telegram => vec![Section::Telegram],
            ChannelChoice::Slack => vec![Section::Slack],
            ChannelChoice::Both => vec![Section::Telegram, Section::Slack],
            ChannelChoice::Skip => return Ok(Vec::new()),
        };
        // Work on a copy so `Back` discards a half-finished channel.
        let mut draft = cfg.clone();
        let mut ok = true;
        for s in &sections {
            println!();
            let res = match s {
                Section::Telegram => setup::configure_telegram(&mut draft).await,
                Section::Slack => setup::configure_slack(&mut draft).await,
                Section::Provider => Ok(()),
            };
            match res {
                Ok(()) => {}
                Err(e) if is_back(&e) => {
                    ok = false;
                    break;
                }
                Err(e) => {
                    println!("channel setup failed: {e:#}");
                    if choose_on_failure("value")? != Recover::UseAnyway {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok {
            *cfg = draft;
            return Ok(sections);
        }
        // Back from a channel → this channel menu again.
    }
}
