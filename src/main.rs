mod agent;
mod channel;
mod config;
mod engine;
mod model;
mod provider;
mod session;
mod setup;
mod tools;

use agent::AgentEvent;
use anyhow::{anyhow, bail, Result};
use clap::{Parser, Subcommand};
use config::{hx_dir, state_db_path, Config};
use engine::Engine;
use session::Store;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "hx", version, about = "hx — lean multi-model agent harness (CLI + Telegram/Slack)")]
struct Cli {
    /// Path to config.toml (default: ~/.hx/config.toml or $HX_CONFIG)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write the default config to ~/.hx/config.toml
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Interactive setup: choose provider, enter API key, choose model
    #[command(alias = "connect")]
    Setup {
        #[arg(long)]
        force: bool,
    },
    /// One-shot prompt
    Run {
        prompt: Vec<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        model: Option<String>,
    },
    /// Interactive REPL
    Chat {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        model: Option<String>,
    },
    /// Run the chat-channel gateway (Telegram / Slack)
    Serve {
        #[arg(long, default_value = "all")]
        channel: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// List configured models / presets
    Models,
    /// List sessions with token usage
    Sessions,
    /// Token usage stats (all sessions or one)
    Stats {
        #[arg(long)]
        session: Option<String>,
    },
    /// Clear a session's history
    Reset {
        #[arg(long)]
        session: String,
    },
    /// Check config, provider reachability, and state
    Doctor,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    rt.block_on(async_main(cli))
}

async fn async_main(cli: Cli) -> Result<()> {
    let cfg_arg = cli.config.as_deref();
    match cli.cmd {
        Cmd::Init { force } => {
            let path = Config::write_default(cfg_arg, force)?;
            println!("wrote {}", path.display());
            println!("next: run `hx setup` to connect a provider with an API key (or edit that file), then `hx doctor`");
            Ok(())
        }
        Cmd::Setup { force } => setup::run(cfg_arg, force).await,
        Cmd::Models => cmd_models(cfg_arg),
        Cmd::Sessions => cmd_sessions(),
        Cmd::Stats { session } => cmd_stats(session.as_deref()),
        Cmd::Reset { session } => cmd_reset(&session),
        Cmd::Doctor => cmd_doctor(cfg_arg).await,
        Cmd::Run { prompt, session, model } => cmd_run(cfg_arg, prompt.join(" "), session, model).await,
        Cmd::Chat { session, model } => cmd_chat(cfg_arg, session, model).await,
        Cmd::Serve { channel, model } => cmd_serve(cfg_arg, &channel, model).await,
    }
}

fn load_engine(cfg_arg: Option<&std::path::Path>, allow_shell: bool) -> Result<Engine> {
    let cfg = Config::load(cfg_arg)?;
    let store = Store::open(&state_db_path())?;
    let workdir = if cfg.tools.workdir.is_empty() { None } else { Some(PathBuf::from(&cfg.tools.workdir)) };
    Ok(Engine::new(cfg, store, workdir, allow_shell))
}

fn cmd_models(cfg_arg: Option<&std::path::Path>) -> Result<()> {
    let cfg = Config::load(cfg_arg)?;
    let def = cfg.resolve(None)?;
    println!("default  {}  key:{}", def.describe(), if def.api_key.is_empty() { "missing" } else { "ok" });
    for p in &cfg.preset {
        let r = cfg.resolve(Some(&p.name))?;
        println!("preset   {}  key:{}", r.describe(), if r.api_key.is_empty() { "missing" } else { "ok" });
    }
    println!("\nuse: hx run --model <preset|model-id> \"...\"  or  /model <name> in chat");
    Ok(())
}

fn fmt_num(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

fn cmd_sessions() -> Result<()> {
    let store = Store::open(&state_db_path())?;
    let rows = store.list()?;
    if rows.is_empty() {
        println!("no sessions yet");
        return Ok(());
    }
    println!("{:<28} {:<14} {:>6} {:>5} {:>10} {:>8} {:>6}  updated", "key", "model", "msgs", "turns", "in", "out", "cache%");
    for s in rows {
        let when = chrono::DateTime::from_timestamp(s.updated, 0).map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
        println!(
            "{:<28} {:<14} {:>6} {:>5} {:>10} {:>8} {:>5.0}%  {}",
            trunc(&s.key, 28),
            trunc(&s.model, 14),
            s.messages,
            s.turns,
            fmt_num(s.input),
            fmt_num(s.output),
            s.cache_hit_pct(),
            when
        );
    }
    Ok(())
}

fn cmd_stats(session: Option<&str>) -> Result<()> {
    let store = Store::open(&state_db_path())?;
    let rows: Vec<session::SessionRow> = match session {
        Some(key) => store.find(key)?.into_iter().collect(),
        None => store.list()?,
    };
    if rows.is_empty() {
        println!("no sessions yet");
        return Ok(());
    }
    let turns: i64 = rows.iter().map(|s| s.turns).sum();
    let input: i64 = rows.iter().map(|s| s.input).sum();
    let output: i64 = rows.iter().map(|s| s.output).sum();
    let cache_read: i64 = rows.iter().map(|s| s.cache_read).sum();
    let cache_write: i64 = rows.iter().map(|s| s.cache_write).sum();
    let pct = if input > 0 { cache_read as f64 / input as f64 * 100.0 } else { 0.0 };
    println!("sessions : {}", rows.len());
    println!("turns    : {}", fmt_num(turns));
    println!("input    : {} tokens (cache read {}, cache write {})", fmt_num(input), fmt_num(cache_read), fmt_num(cache_write));
    println!("output   : {} tokens", fmt_num(output));
    println!("cache hit: {:.1}%", pct);
    Ok(())
}

fn cmd_reset(session: &str) -> Result<()> {
    let mut store = Store::open(&state_db_path())?;
    let n = store.reset(session)?;
    println!("cleared {} messages for session `{}`", n, session);
    Ok(())
}

async fn cmd_doctor(cfg_arg: Option<&std::path::Path>) -> Result<()> {
    let path = Config::path(cfg_arg);
    println!("config   : {}{}", path.display(), if path.exists() { "" } else { "  (missing — run `hx init`)" });
    let cfg = Config::load(cfg_arg)?;
    let m = cfg.resolve(None)?;
    println!("model    : {}", m.describe());
    println!("api key  : {}", if m.api_key.is_empty() { "missing" } else { "ok" });
    println!("state db : {}", state_db_path().display());
    println!("telegram : {}", if cfg.telegram.enabled { "enabled" } else { "disabled" });
    println!("slack    : {}", if cfg.slack.enabled { "enabled" } else { "disabled" });

    // reachability probe
    let url = match m.provider.as_str() {
        "anthropic" => format!("{}/models", provider::anthropic_base(&m.base_url)),
        _ => format!("{}/models", provider::openai_base(&m.base_url)),
    };
    let client = reqwest::Client::builder().timeout(Duration::from_secs(8)).build()?;
    let mut rb = client.get(&url);
    if !m.api_key.is_empty() {
        if m.provider == "anthropic" {
            rb = rb.header("x-api-key", &m.api_key).header("anthropic-version", "2023-06-01");
        } else {
            rb = rb.bearer_auth(&m.api_key);
        }
    }
    match rb.send().await {
        Ok(r) if r.status().is_success() => println!("probe    : {} -> {}", url, r.status()),
        Ok(r) => println!("probe    : {} -> {} (reachable, but rejected — check api key)", url, r.status()),
        Err(e) => println!("probe    : {} -> unreachable ({e})", url),
    }
    Ok(())
}

async fn cmd_run(cfg_arg: Option<&std::path::Path>, prompt: String, session: Option<String>, model: Option<String>) -> Result<()> {
    if prompt.trim().is_empty() {
        bail!("prompt is empty");
    }
    let allow_shell = Config::load(cfg_arg)?.tools.allow_shell;
    let engine = load_engine(cfg_arg, allow_shell)?;
    let key = match &session {
        Some(s) => format!("cli:{s}"),
        None => format!("run:{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
    };
    let mut out = std::io::stdout();
    let outcome = engine
        .turn(&key, model.as_deref(), &prompt, &mut |ev| match ev {
            AgentEvent::TextDelta(t) => {
                let _ = out.write_all(t.as_bytes());
                let _ = out.flush();
            }
            AgentEvent::ToolStart { name } => eprintln!("\n[hx → {name}]"),
            AgentEvent::ToolEnd { name, ok, preview } => {
                eprintln!("[hx {} {name}] {preview}", if ok { "✓" } else { "✗" })
            }
        })
        .await;
    match outcome {
        Ok(o) => {
            println!();
            eprintln!(
                "[hx] {:.1}s · {} steps · in {} (cache {}) / out {} tokens",
                o.elapsed.as_secs_f32(), o.steps, o.usage.input, o.usage.cache_read, o.usage.output
            );
            Ok(())
        }
        Err(e) => Err(e),
    }
}

async fn cmd_chat(cfg_arg: Option<&std::path::Path>, session: Option<String>, model: Option<String>) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let allow_shell = Config::load(cfg_arg)?.tools.allow_shell;
    let engine = load_engine(cfg_arg, allow_shell)?;
    let key = format!("cli:{}", session.as_deref().unwrap_or("default"));
    let mut model_override = model;
    let resolved = engine.cfg.resolve(model_override.as_deref())?;
    println!("hx chat · session {key} · {} · /help", resolved.describe());
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("\n› ");
        std::io::stdout().flush()?;
        let Some(line) = lines.next_line().await? else { break };
        let input = line.trim().to_string();
        if input.is_empty() {
            continue;
        }
        if let Some(rest) = input.strip_prefix('/') {
            let (cmd, arg) = rest.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((rest, ""));
            match cmd {
                "quit" | "exit" | "q" => break,
                "help" => println!("/new  /model [name]  /stats  /quit"),
                "new" => {
                    let mut store = engine.store.lock().await;
                    store.reset(&key)?;
                    drop(store);
                    println!("session cleared");
                }
                "model" => {
                    if arg.is_empty() {
                        let cur = engine.cfg.resolve(model_override.as_deref())?;
                        println!("model: {}", cur.describe());
                    } else {
                        match engine.cfg.resolve(Some(arg)) {
                            Ok(m) => {
                                model_override = Some(arg.to_string());
                                println!("model → {}", m.describe());
                            }
                            Err(e) => println!("error: {e}"),
                        }
                    }
                }
                "stats" => {
                    let store = engine.store.lock().await;
                    match store.find(&key)? {
                        Some(s) => println!(
                            "turns {} · in {} (cache {} / {:.0}%) · out {}",
                            s.turns, fmt_num(s.input), fmt_num(s.cache_read), s.cache_hit_pct(), fmt_num(s.output)
                        ),
                        None => println!("no stats yet"),
                    }
                }
                other => println!("unknown command /{other} (try /help)"),
            }
            continue;
        }
        let mut out = std::io::stdout();
        let outcome = engine
            .turn(&key, model_override.as_deref(), &input, &mut |ev| match ev {
                AgentEvent::TextDelta(t) => {
                    let _ = out.write_all(t.as_bytes());
                    let _ = out.flush();
                }
                AgentEvent::ToolStart { name } => eprintln!("\n[hx → {name}]"),
                AgentEvent::ToolEnd { name, ok, preview } => eprintln!("[hx {} {name}] {preview}", if ok { "✓" } else { "✗" }),
            })
            .await;
        match outcome {
            Ok(o) => eprintln!(
                "\n[hx] {:.1}s · {} steps · in {} (cache {}) / out {} tokens",
                o.elapsed.as_secs_f32(), o.steps, o.usage.input, o.usage.cache_read, o.usage.output
            ),
            Err(e) => eprintln!("\nhx error: {e:#}"),
        }
    }
    Ok(())
}

async fn cmd_serve(cfg_arg: Option<&std::path::Path>, channel: &str, model: Option<String>) -> Result<()> {
    let cfg = Config::load(cfg_arg)?;
    let store = Store::open(&state_db_path())?;
    let workdir = if cfg.tools.workdir.is_empty() { None } else { Some(PathBuf::from(&cfg.tools.workdir)) };
    let allow_shell = cfg.tools.allow_shell_in_serve;
    let engine = Arc::new(Engine::new(cfg.clone(), store, workdir, allow_shell));
    let kit = Arc::new(channel::ChannelKit { engine, locks: Arc::new(channel::KeyLocks::new()) });
    let mut started = 0;

    let want_tg = channel == "all" || channel == "telegram";
    let want_slack = channel == "all" || channel == "slack";

    if want_tg && cfg.telegram.enabled {
        let token = cfg.telegram_token()?;
        let allow = cfg.telegram.allow_users.clone();
        let kit = kit.clone();
        let model = model.clone();
        tokio::spawn(async move {
            if let Err(e) = channel::telegram::run(kit, token, allow, model).await {
                eprintln!("telegram channel stopped: {e:#}");
            }
        });
        started += 1;
    }
    if want_slack && cfg.slack.enabled {
        let app = cfg.slack_app_token()?;
        let bot = cfg.slack_bot_token()?;
        let allow = cfg.slack.allow_users.clone();
        let require_mention = cfg.slack.require_mention;
        let kit = kit.clone();
        let model = model.clone();
        tokio::spawn(async move {
            if let Err(e) = channel::slack::run(kit, app, bot, allow, require_mention, model).await {
                eprintln!("slack channel stopped: {e:#}");
            }
        });
        started += 1;
    }
    if started == 0 {
        return Err(anyhow!(
            "no channel enabled for `{channel}` — set [telegram] enabled=true or [slack] enabled=true in {}",
            Config::path(cfg_arg).display()
        ));
    }
    tracing::info!("hx serve: {started} channel(s) running");
    println!("hx serve: {started} channel(s) running (ctrl-c to stop)");
    let _ = tokio::signal::ctrl_c().await;
    Ok(())
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let cut: String = s.chars().take(n.saturating_sub(1)).collect();
    format!("{cut}…")
}

#[allow(dead_code)]
fn _hx_dir() -> PathBuf {
    hx_dir()
}
