mod agent;
mod agents;
mod cancel;
mod channel;
mod config;
mod connect;
mod desktop;
mod diff;
mod engine;
mod frame;
#[cfg(feature = "gui")]
mod gui;
mod guard;
mod herdr;
mod image;
mod init;
mod mcp;
mod model;
mod oauth;
mod provider;
mod reasoning;
mod repl;
mod report;
mod session;
mod service;
mod setup;
mod skills;
mod tools;
mod tui;
mod update;

use agent::AgentEvent;
use anyhow::{anyhow, bail, Result};
use clap::{Parser, Subcommand};
use config::{hx_dir, state_db_path, Config};
use engine::Engine;
use guard::PermissionMode;
use session::Store;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;

#[derive(Parser)]
#[command(name = "hx", version, about = "Helix — a Hermes alternative built in Rust (CLI + Telegram/Slack)")]
struct Cli {
    /// Path to config.toml (default: ~/.hx/config.toml or $HX_CONFIG)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Permission: plan | ask | yolo
    #[arg(long, global = true, value_enum)]
    mode: Option<PermissionMode>,    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Guided setup: connect a model (API key or Claude/ChatGPT subscription),
    /// then Telegram/Slack channels. `--template` writes the commented default config.
    Init {
        /// Write the commented default config instead of the guided setup
        #[arg(long)]
        template: bool,
        /// With --template: overwrite an existing config
        #[arg(long)]
        force: bool,
    },
    /// Connect a provider: pick provider, paste API key, choose model
    Connect {
        /// Target to connect (default: provider)
        #[arg(value_enum, default_value = "provider")]
        target: setup::ConnectTarget,
        #[arg(long)]
        force: bool,
    },
    /// List providers, or add/remove a named custom one
    Providers {
        #[command(subcommand)]
        action: Option<ProvidersAction>,
    },
    /// Set up chat channels: Telegram, Slack, or both
    Setup {
        /// What to set up (omit for a menu): telegram | slack | channels
        #[arg(value_enum)]
        target: Option<setup::SetupTarget>,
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
        /// Reasoning level: off | low | medium | high | max
        #[arg(long, value_name = "LEVEL")]
        reasoning: Option<String>,
        /// Attach an image file (png/jpeg/gif/webp); repeatable
        #[arg(long = "image", value_name = "PATH")]
        images: Vec<PathBuf>,
    },
    /// Interactive REPL (slash commands, /menu, /models picker)
    Chat {
        /// Resume an existing session (a name, e.g. fix-bug, or a full key).
        /// Without it, `hx chat` always starts a brand-new session.
        #[arg(long, value_name = "SESSION")]
        resume: Option<String>,
        /// Deprecated alias of --resume
        #[arg(long, hide = true)]
        session: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Reasoning level: off | low | medium | high | max
        #[arg(long, value_name = "LEVEL")]
        reasoning: Option<String>,
        /// Print to the normal terminal (selectable, copyable, in scrollback)
        /// instead of the full-screen UI. Also: HX_PLAIN=1
        #[arg(long)]
        plain: bool,
    },
    /// Check for and install the latest release from GitHub
    Update {
        #[arg(long)]
        check: bool,
        #[arg(long)]
        force: bool,
    },
    /// Run the chat-channel gateway (Telegram / Slack)
    Serve {
        #[arg(long, default_value = "all")]
        channel: String,
        #[arg(long)]
        model: Option<String>,
        /// Show whether a gateway is running (service or manual) and exit; exit code 1 if not
        #[arg(long)]
        status: bool,
        #[command(subcommand)]
        action: Option<ServeAction>,
    },
    /// Run `hx serve` as a login/boot service (launchd on macOS, systemd on Linux)
    Service {
        #[command(subcommand)]
        action: Option<ServiceAction>,
    },
    /// Local web UI (desktop window) over the same engine, sessions and config
    Desktop {
        /// Port on 127.0.0.1
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// Only print the URL; don't open a window
        #[arg(long)]
        no_open: bool,
        /// Working directory for the agent's tools (default: [tools] workdir, else the current dir)
        #[arg(long)]
        workdir: Option<PathBuf>,
        /// Default model for sessions that have none stored (preset or model id)
        #[arg(long)]
        model: Option<String>,
    },
    /// Native desktop window (GPUI) over the same engine, sessions and config.
    /// Build with `--features gui`.
    #[cfg(feature = "gui")]
    Gui {
        /// Working directory for the agent's tools (default: [tools] workdir, else the current dir)
        #[arg(long)]
        workdir: Option<PathBuf>,
        /// Default model for sessions that have none stored (preset or model id)
        #[arg(long)]
        model: Option<String>,
    },
    /// List configured models / presets
    Models,
    /// List discovered skills
    Skills,
    /// List MCP servers and their tools
    Mcp,
    /// Show or append the agent memory (AGENTS.md / AGENTS.local.md)
    Memory {
        /// Text to remember; appends `- text` to the memory file
        note: Vec<String>,
    },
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
    /// Show, set, or auto-derive a session's human title.
    /// `hx title demo` shows it; `hx title demo "My fix"` sets it;
    /// `hx title demo --auto` asks the model for one from the conversation.
    Title {
        /// Session key or name (e.g. cli:demo, demo, tg:42)
        session: String,
        /// New title; join all words (quote it when it has spaces)
        title: Vec<String>,
        /// Ask the model to derive the title from the conversation
        #[arg(long, conflicts_with = "title")]
        auto: bool,
    },
    /// Print the stored messages of a session
    History {
        /// Session key or name (e.g. cli:demo, demo, run, tg:42)
        session: String,
        /// How many messages to show, newest last (0 = all)
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// Check config, provider reachability, and state
    Doctor,
}

/// `hx service` actions.
#[derive(Clone, Debug, clap::Subcommand)]
enum ServiceAction {
    /// Show whether the gateway service is installed and running
    Status,
    /// Install (or refresh) the service and start it now
    Install {
        #[arg(long, default_value = "all")]
        channel: String,
    },
    /// Stop the service and remove it
    Uninstall,
}

/// `hx serve` actions. Without one, `hx serve` runs the gateway in the foreground.
#[derive(Clone, Debug, clap::Subcommand)]
enum ServeAction {
    /// Start the gateway in the background (log: ~/.hx/logs/serve.log)
    Daemon {
        #[arg(long, default_value = "all")]
        channel: String,
        #[arg(long)]
        model: Option<String>,
    },
    /// Restart the running gateway so config changes (models, presets, tokens…) apply
    Restart,
    /// Stop the running gateway (service or background process)
    Stop,
    /// Show whether a gateway is running; exit code 1 if not
    Status,
}

/// `hx providers` actions.
#[derive(Clone, Debug, clap::Subcommand)]
enum ProvidersAction {
    /// List built-in and custom providers, and where they are used
    List,
    /// Add or replace a `[[custom_providers]]` entry (non-interactive)
    Add {
        /// Provider name: [a-z0-9_-]+
        #[arg(long)]
        name: String,
        /// Endpoint, e.g. http://127.0.0.1:8787/v1
        #[arg(long)]
        base_url: String,
        /// Wire protocol: openai_compat | anthropic (default openai_compat)
        #[arg(long, default_value = "openai_compat")]
        dialect: String,
        /// Literal key (kept in the private config file)
        #[arg(long)]
        api_key: Option<String>,
        /// Env var holding the key (used when --api-key is empty)
        #[arg(long)]
        api_key_env: Option<String>,
        /// Model id to show in the pickers; repeatable
        #[arg(long = "model")]
        models: Vec<String>,
        /// Also point [model] at this provider
        #[arg(long = "use")]
        set_model: bool,
        /// Stop sending stream_options.include_usage
        #[arg(long)]
        no_stream_usage: bool,
    },
    /// Remove a `[[custom_providers]]` entry
    Remove {
        /// Provider name to remove
        name: String,
    },
}

fn main() -> Result<()> {
    exit_quietly_on_closed_stdout();
    let cli = Cli::parse();
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    // GPUI must own the main thread, so the window runs beside the runtime
    // rather than inside `block_on`.
    #[cfg(feature = "gui")]
    if let Cmd::Gui { workdir, model } = cli.cmd {
        let _enter = rt.enter();
        let engine = gui_engine(cli.config.as_deref(), workdir, cli.mode)?;
        return gui::run(engine, gui::Options { default_model: model }, rt.handle().clone());
    }
    rt.block_on(async_main(cli))
}

/// The engine `hx desktop` builds, for the native window.
#[cfg(feature = "gui")]
fn gui_engine(cfg_arg: Option<&std::path::Path>, workdir: Option<PathBuf>, mode: Option<PermissionMode>) -> Result<Engine> {
    let cfg = Config::load(cfg_arg)?;
    let allow_shell = cfg.tools.allow_shell;
    let workdir = match workdir {
        Some(w) => Some(std::fs::canonicalize(&w).map_err(|e| anyhow!("--workdir {}: {e}", w.display()))?),
        None if !cfg.tools.workdir.is_empty() => Some(PathBuf::from(&cfg.tools.workdir)),
        None => None,
    };
    let store = Store::open(&state_db_path())?;
    let mut engine = Engine::new(cfg, store, workdir, allow_shell).with_config_path(Some(Config::path(cfg_arg)));
    if let Some(mode) = mode {
        engine.set_mode(mode);
    }
    Ok(engine)
}

/// `hx doctor | head` closes stdout early. Rust ignores SIGPIPE, so the next
/// `println!` panics with "failed printing to stdout: Broken pipe". Exit
/// quietly with 141 (128 + SIGPIPE), as other Unix tools do. SIGPIPE itself
/// stays ignored: with the default action, writing to a dead MCP server's
/// stdin pipe would kill hx instead of returning an error.
fn exit_quietly_on_closed_stdout() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if is_closed_stdout_panic(info.payload()) {
            std::process::exit(141);
        }
        default(info);
    }));
}

fn is_closed_stdout_panic(payload: &(dyn std::any::Any + Send)) -> bool {
    let msg = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    msg.starts_with("failed printing to stdout") && msg.contains("Broken pipe")
}

async fn async_main(cli: Cli) -> Result<()> {
    let cfg_arg = cli.config.as_deref();
    let mode = cli.mode;
    match cli.cmd {
        Cmd::Init { template, force } => init::run_init(cfg_arg, template, force).await,
        Cmd::Connect { force, .. } => setup::run_connect(cfg_arg, force).await,
        Cmd::Providers { action } => cmd_providers(cfg_arg, action.unwrap_or(ProvidersAction::List)),
        Cmd::Setup { target, force } => setup::run_setup(cfg_arg, target, force).await,
        Cmd::Models => cmd_models(cfg_arg),
        Cmd::Skills => cmd_skills(cfg_arg),
        Cmd::Mcp => cmd_mcp(cfg_arg).await,
        Cmd::Memory { note } => cmd_memory(cfg_arg, note.join(" ")),
        Cmd::Sessions => cmd_sessions(),
        Cmd::Stats { session } => cmd_stats(session.as_deref()),
        Cmd::Reset { session } => cmd_reset(&session),
        Cmd::Title {
            session,
            title,
            auto,
        } => cmd_title(session, title, auto).await,
        Cmd::History { session, limit } => cmd_history(&session, limit),
        Cmd::Doctor => cmd_doctor(cfg_arg).await,
        Cmd::Run { prompt, session, model, reasoning, images } => {
            let reasoning = parse_reasoning_flag(reasoning)?;
            cmd_run(cfg_arg, prompt.join(" "), session, model, reasoning, images, mode).await
        }
        Cmd::Chat { resume, session, model, reasoning, plain } => {
            let reasoning = parse_reasoning_flag(reasoning)?;
            cmd_chat(cfg_arg, resume.or(session), model, reasoning, mode, plain).await
        }
        Cmd::Update { check, force } => update::run(check, force).await,
        Cmd::Serve { action: Some(action), .. } => cmd_serve_action(cfg_arg, action, mode),
        Cmd::Serve { status: true, .. } => {
            let (report, running) = service::status_report();
            println!("{report}");
            if !running {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Serve { channel, model, .. } => cmd_serve(cfg_arg, &channel, model, mode).await,
        Cmd::Service { action } => cmd_service(cfg_arg, action.unwrap_or(ServiceAction::Status)),
        Cmd::Desktop { port, no_open, workdir, model } => cmd_desktop(cfg_arg, port, no_open, workdir, model, mode).await,
        #[cfg(feature = "gui")]
        Cmd::Gui { .. } => unreachable!("`hx gui` runs before the runtime starts"),
    }
}

fn cmd_serve_action(cfg_arg: Option<&std::path::Path>, action: ServeAction, mode: Option<PermissionMode>) -> Result<()> {
    use clap::ValueEnum;
    match action {
        ServeAction::Status => {
            let (report, running) = service::status_report();
            println!("{report}");
            if !running {
                std::process::exit(1);
            }
        }
        ServeAction::Daemon { channel, model } => {
            let mut extra: Vec<String> = Vec::new();
            if let Some(m) = mode {
                extra.push("--mode".into());
                extra.push(m.to_possible_value().map(|v| v.get_name().to_string()).unwrap_or_default());
            }
            if let Some(m) = model {
                extra.push("--model".into());
                extra.push(m);
            }
            println!("{}", service::daemon(cfg_arg, &channel, &extra)?);
        }
        ServeAction::Restart => println!("{}", service::restart(cfg_arg)?),
        ServeAction::Stop => println!("{}", service::stop()?),
    }
    Ok(())
}

fn cmd_service(cfg_arg: Option<&std::path::Path>, action: ServiceAction) -> Result<()> {
    match action {
        ServiceAction::Status => println!("{}", service::status_report().0),
        ServiceAction::Install { channel } => {
            let cfg = Config::load(cfg_arg)?;
            let svc = service::install(cfg_arg, &cfg, &channel)?;
            println!("installed {}: {}", svc.kind, svc.file.display());
            println!("log : {}", service::log_path().display());
            if let Some(note) = svc.note {
                println!("note: {note}");
            }
        }
        ServiceAction::Uninstall => {
            if service::uninstall()? {
                println!("service stopped and removed");
            } else {
                println!("no service installed");
            }
        }
    }
    Ok(())
}

fn parse_reasoning_flag(raw: Option<String>) -> Result<Option<crate::reasoning::Level>> {
    match raw {
        None => Ok(None),
        Some(s) => s.parse().map(Some).map_err(|e: String| anyhow::anyhow!("--reasoning: {e}")),
    }
}

fn load_engine(
    cfg_arg: Option<&std::path::Path>,
    allow_shell: bool,
    mode: Option<PermissionMode>,
) -> Result<Engine> {
    let cfg = Config::load(cfg_arg)?;
    let cfg_path = Some(Config::path(cfg_arg));
    let store = Store::open(&state_db_path())?;
    let workdir = if cfg.tools.workdir.is_empty() { None } else { Some(PathBuf::from(&cfg.tools.workdir)) };
    let mut engine = Engine::new(cfg, store, workdir, allow_shell).with_config_path(cfg_path);
    if let Some(mode) = mode {
        engine.set_mode(mode);
    }
    Ok(engine)
}

/// `hx providers` report: built-ins, custom entries, and what uses them.
/// API keys are never rendered, only where they come from.
fn provider_report(cfg: &Config) -> Vec<String> {
    let known = cfg.provider_names();
    let active = cfg.model.provider.trim().to_string();
    let mark = |name: &str| if name == active { "  (active)" } else { "" };
    let mut out = vec!["built-in:".to_string()];
    let pad = " ".repeat(18);
    for p in config::BUILTIN_PROVIDERS {
        out.push(format!("  {p:<18}{}", mark(p)));
    }
    out.push("custom:".to_string());
    if cfg.custom_providers.is_empty() {
        out.push("  (none — `hx providers add --name X --base-url Y`, or `hx connect`)".to_string());
    }
    for c in &cfg.custom_providers {
        out.push(format!("  {:<18}{}  {} · {} · key: {}", c.name, mark(&c.name), c.dialect, c.base_url, c.key_state()));
        if !c.models.is_empty() {
            out.push(format!("  {pad}  models: {}", c.models.join(", ")));
        }
    }
    out.push("used by:".to_string());
    let hint = |name: &str| if known.iter().any(|n| n == name) { "" } else { "  (unknown provider)" };
    out.push(format!("  [model]   provider = \"{active}\"{}", hint(&active)));
    for p in &cfg.preset {
        let name = p.provider.as_deref().unwrap_or("").trim();
        let name = if name.is_empty() { active.as_str() } else { name };
        out.push(format!("  preset \"{}\" provider = \"{name}\"{}", p.name, hint(name)));
    }
    out
}

/// `hx providers` — list built-in + custom providers, or add/remove a custom one.
fn cmd_providers(cfg_arg: Option<&std::path::Path>, action: ProvidersAction) -> Result<()> {
    let path = Config::path(cfg_arg);
    let mut cfg = Config::load(cfg_arg)?;
    match action {
        ProvidersAction::List => {
            for line in provider_report(&cfg) {
                println!("{line}");
            }
            println!("\nconfig: {}", path.display());
            Ok(())
        }
        ProvidersAction::Add { name, base_url, dialect, api_key, api_key_env, models, set_model, no_stream_usage } => {
            let url = connect::canonical_base(&dialect, &base_url);
            let entry = config::CustomProvider {
                name,
                dialect,
                base_url: url,
                api_key: api_key.unwrap_or_default(),
                api_key_env: api_key_env.unwrap_or_default(),
                models,
                stream_usage: !no_stream_usage,
            };
            if set_model {
                let model = entry.models.first().cloned().unwrap_or_default();
                connect::use_custom_provider(&mut cfg, &entry, &model)?;
            } else {
                cfg.set_custom_provider(&entry)?;
            }
            Config::save(&path, &cfg)?;
            println!("saved provider \"{}\" to {}", entry.name, path.display());
            if set_model {
                println!("[model] now uses it: provider = \"{}\"", entry.name);
            } else {
                println!("next: set [model].provider = \"{}\" or use it in a [[preset]]", entry.name);
            }
            Ok(())
        }
        ProvidersAction::Remove { name } => {
            cfg.remove_custom_provider(&name)?;
            Config::save(&path, &cfg)?;
            println!("removed \"{name}\" from {}", path.display());
            if cfg.model.provider.trim() == name {
                println!("note: [model].provider still points at \"{name}\" — run `hx connect` or edit it");
            }
            Ok(())
        }
    }
}

fn cmd_models(cfg_arg: Option<&std::path::Path>) -> Result<()> {
    let cfg = Config::load(cfg_arg)?;
    let def = cfg.resolve(None)?;
    println!("default  {}  key:{}", def.describe(), def.auth_label());
    for p in &cfg.preset {
        let r = cfg.resolve(Some(&p.name))?;
        println!("preset   {}  key:{}", r.describe(), r.auth_label());
    }
    println!("\nuse: hx run --model <preset|model-id> \"...\"  or  /models <name> in chat");
    Ok(())
}

fn cmd_skills(cfg_arg: Option<&std::path::Path>) -> Result<()> {
    let cfg = Config::load(cfg_arg)?;
    if !cfg.skills.enabled {
        println!("skills disabled in config ([skills] enabled = false)");
        return Ok(());
    }
    let workdir = if cfg.tools.workdir.is_empty() {
        std::env::current_dir()?
    } else {
        PathBuf::from(&cfg.tools.workdir)
    };
    let found = skills::discover(&workdir, &cfg.skills);
    if found.is_empty() {
        println!(
            "no skills found (put SKILL.md in ~/.hx/skills/<name>/ or {}/.hx/skills/<name>/)",
            workdir.display()
        );
        return Ok(());
    }
    for line in skills::table_lines(&found) {
        println!("{line}");
    }
    Ok(())
}

async fn cmd_mcp(cfg_arg: Option<&std::path::Path>) -> Result<()> {
    let cfg = Config::load(cfg_arg)?;
    let manager = mcp::McpManager::connect(&cfg.mcp.servers).await;
    for line in manager.summary_lines() {
        println!("{line}");
    }
    if !manager.tools().is_empty() {
        println!("tools:");
        for t in manager.tools() {
            println!("  {} <- {}/{}", t.name, t.server, t.raw_name);
        }
    }
    Ok(())
}

/// `hx memory` — show the loaded memory files, or append a note when given.
fn cmd_memory(cfg_arg: Option<&std::path::Path>, note: String) -> Result<()> {
    let cfg = Config::load(cfg_arg)?;
    let workdir = if cfg.tools.workdir.is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        PathBuf::from(&cfg.tools.workdir)
    };
    let memory_file = agents::memory_file(&workdir, &cfg.agents);
    let note = note.trim().to_string();
    if !note.is_empty() {
        match agents::append_note(&memory_file, "", &note, cfg.agents.max_file_bytes) {
            Ok(outcome) => {
                let path = match &outcome {
                    agents::NoteOutcome::Added { path } | agents::NoteOutcome::AlreadyThere { path } => path,
                };
                println!("{} {}", path.display(), if matches!(outcome, agents::NoteOutcome::AlreadyThere { .. }) { "(already remembered)" } else { "" });
            }
            Err(e) => bail!("{e}"),
        }
        return Ok(());
    }
    let files = agents::discover(&workdir, &cfg.agents);
    if files.is_empty() {
        println!("no memory file (create AGENTS.md in {}, or ~/.hx/AGENTS.md or ~/AGENTS.md)", workdir.display());
        return Ok(());
    }
    for f in &files {
        println!("{}: {} bytes{}", f.display, f.bytes, if f.truncated { " (clipped)" } else { "" });
        println!("{}", f.content);
    }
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
    println!("{:<28} {:<28} {:<14} {:>6} {:>5} {:>10} {:>8} {:>6}  updated", "key", "title", "model", "msgs", "turns", "in", "out", "cache%");
    for s in rows {
        let when = chrono::DateTime::from_timestamp(s.updated, 0).map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
        let preview = store.preview(&s.id, 48).unwrap_or_default().unwrap_or_default();
        // The title column shows the human title when set, else the preview.
        let title = if s.title.trim().is_empty() { preview } else { s.title.clone() };
        println!(
            "{:<28} {:<28} {:<14} {:>6} {:>5} {:>10} {:>8} {:>5.0}%  {}",
            trunc(&s.key, 28),
            trunc(&title, 28),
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
        Some(s) => store.find(&store.resolve_key(s)?)?.into_iter().collect(),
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
    let key = store.resolve_key(session)?;
    if store.find(&key)?.is_none() {
        bail!("no session `{session}` (see `hx sessions`)");
    }
    let n = store.reset(&key)?;
    println!("cleared {} messages for session `{}`", n, key);
    Ok(())
}

/// `hx title <session> [new title]` / `hx title <session> --auto` — show, set,
/// or auto-derive a session's human title.
async fn cmd_title(session: String, title: Vec<String>, auto: bool) -> Result<()> {
    let mut store = Store::open(&state_db_path())?;
    let key = store.resolve_key(&session)?;
    if store.find(&key)?.is_none() {
        bail!("no session `{session}` (see `hx sessions`)");
    }
    if auto {
        let cfg = Config::load(None)?;
        // Title the session with the model it was actually using.
        let resolved = match crate::config::load_session_settings(&key) {
            Some(s) => s.resolve(&cfg)?,
            None => cfg.resolve(None)?,
        };
        let engine = Engine::new(cfg, store, None, false)
            .with_config_path(Some(Config::path(None)));
        let t = engine.auto_title_session(&key, &resolved).await?;
        match t {
            Some(t) => println!("title: {t}"),
            None => bail!("no title derived (the session has no messages yet, or the model gave none)"),
        }
        return Ok(());
    }
    let new = title.join(" ");
    if new.is_empty() {
        let t = store.title(&key)?.unwrap_or_default();
        if t.is_empty() {
            println!("no title set (hx title {session} \"…\" to set one, or --auto to derive it)");
        } else {
            println!("title: {t}");
        }
        return Ok(());
    }
    store.set_title(&key, &new)?;
    println!("title: {new}");
    Ok(())
}

/// `hx history <session> [--limit N]` — print a session's stored messages as
/// plain text. The REPL's `/history` shows the same content with colours.
fn cmd_history(session: &str, limit: usize) -> Result<()> {
    use crate::model::{Part, Role};
    let store = Store::open(&state_db_path())?;
    let key = store.resolve_key(session)?;
    let Some(row) = store.find(&key)? else {
        bail!("no session `{session}` (see `hx sessions`)");
    };
    let mut rows = store.load_with_ts(&row.id)?;
    let total = rows.len();
    if total == 0 {
        println!("no history for {} yet", row.key);
        return Ok(());
    }
    if limit > 0 && total > limit {
        rows.drain(..total - limit);
    }
    println!(
        "history · {} · {} of {} messages{}{}",
        row.key,
        rows.len(),
        total,
        if rows.len() < total { " (newest)" } else { "" },
        rows.first()
            .map(|(_, ts)| format!(
                " · from {}",
                chrono::DateTime::from_timestamp(*ts, 0)
                    .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_default()
            ))
            .unwrap_or_default()
    );
    for (msg, ts) in &rows {
        let when = chrono::DateTime::from_timestamp(*ts, 0)
            .map(|d| d.format("%H:%M").to_string())
            .unwrap_or_default();
        let who = match msg.role {
            Role::User => "you",
            Role::Assistant => "hx",
        };
        for part in &msg.parts {
            match part {
                Part::Text { text } => {
                    for line in text.lines() {
                        if line.trim().is_empty() {
                            continue;
                        }
                        println!("{when} {who:>3} │ {line}");
                    }
                }
                Part::ToolUse { name, .. } => println!("{when}   → │ {name}"),
                Part::ToolResult { content, is_error, .. } => {
                    let flat = content.split_whitespace().collect::<Vec<_>>().join(" ");
                    println!(
                        "{when}  {} │ {}",
                        if *is_error { '✗' } else { '✓' },
                        session::clip_chars(&flat, 100)
                    );
                }
                Part::Image { media_type, .. } => println!("{when} {who:>3} │ [image {media_type}]"),
            }
        }
    }
    Ok(())
}

async fn cmd_doctor(cfg_arg: Option<&std::path::Path>) -> Result<()> {
    let path = Config::path(cfg_arg);
    println!("config   : {}{}", path.display(), if path.exists() { "" } else { "  (missing — run `hx init`)" });
    let cfg = Config::load(cfg_arg)?;
    let m = cfg.resolve(None)?;
    println!("model    : {}", m.describe());
    println!("api key  : {}", m.auth_label());
    println!("state db : {}", state_db_path().display());
    println!("permission: {} ({})", cfg.guardrails.mode, cfg.guardrails.mode.describe());
    println!("guardrail: credentials + database writes/drops blocked unless explicitly requested");
    println!("telegram : {}", if cfg.telegram.enabled { "enabled" } else { "disabled" });
    println!("slack    : {}", if cfg.slack.enabled { "enabled" } else { "disabled" });
    println!("service  : {}", service::status());
    println!("skills   : {}", if cfg.skills.enabled { "enabled" } else { "disabled" });
    let mcp_enabled = cfg.mcp.servers.iter().filter(|s| s.enabled).count();
    println!("mcp      : {} enabled server(s)", mcp_enabled);

    if m.is_subscription() {
        match setup::list_models(&m.provider, &m.base_url, "").await {
            Ok(ids) => {
                let ok = ids.iter().any(|id| *id == m.model);
                println!("probe    : subscription login ok, {} model(s) available", ids.len());
                if !ok && !ids.is_empty() {
                    println!("model    : `{}` is NOT offered to this account — pick one with /models", m.model);
                }
            }
            Err(e) => println!("probe    : subscription model list failed ({e:#})"),
        }
        return Ok(());
    }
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

async fn cmd_run(
    cfg_arg: Option<&std::path::Path>,
    prompt: String,
    session: Option<String>,
    model: Option<String>,
    reasoning: Option<crate::reasoning::Level>,
    image_paths: Vec<PathBuf>,
    mode: Option<PermissionMode>,
) -> Result<()> {
    if prompt.trim().is_empty() && image_paths.is_empty() {
        bail!("prompt is empty");
    }
    let cfg = Config::load(cfg_arg)?;
    let allow_shell = cfg.tools.allow_shell;
    let workdir = if cfg.tools.workdir.is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        PathBuf::from(&cfg.tools.workdir)
    };
    let max_bytes = cfg.limits.image_max_bytes;
    let mut images = Vec::new();
    for raw in &image_paths {
        let path = guard::resolve_path(&workdir, &raw.to_string_lossy());
        images.push(crate::image::load(&path, max_bytes)?);
    }
    let mut engine = load_engine(cfg_arg, allow_shell, mode)?;
    engine.reasoning_override = reasoning;
    let prompt = if prompt.trim().is_empty() {
        "Describe the attached image and act on what it shows.".to_string()
    } else {
        prompt
    };
    let lines = Arc::new(tokio::sync::Mutex::new(tokio::io::BufReader::new(tokio::io::stdin()).lines()));
    let approver = guard::interactive_approver(lines, false);
    let key = match &session {
        Some(s) => format!("cli:{s}"),
        None => format!("run:{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
    };
    let mut out = std::io::stdout();
    let mut on_event = |ev: AgentEvent| match ev {
        AgentEvent::TextDelta(t) => {
            let _ = out.write_all(t.as_bytes());
            let _ = out.flush();
        }
        AgentEvent::ToolStart { name, detail } => {
            if detail.is_empty() {
                eprintln!("\n[hx → {name}]")
            } else {
                eprintln!("\n[hx → {name}] {detail}")
            }
        }
        AgentEvent::ToolEnd { name, ok, preview, .. } => {
            eprintln!("[hx {} {name}] {preview}", if ok { "✓" } else { "✗" })
        }
        AgentEvent::Warning(w) => eprintln!("\n[hx] {w}"),
        // `hx run` has no steering input; the event cannot fire here.
        AgentEvent::Steered { .. } => {}
        // Titles are persisted by the engine; plain CLI output stays quiet.
        AgentEvent::Title(_) => {}
        // No renderer in plain CLI mode; the meter has nowhere to display.
        AgentEvent::ContextUpdate { .. } => {}
    };
    let outcome = if images.is_empty() {
        engine.turn_approved(&key, model.as_deref(), &prompt, &mut on_event, approver).await
    } else {
        engine
            .turn_approved_images(&key, model.as_deref(), &prompt, images, &mut on_event, approver)
            .await
    };
    match outcome {
        Ok(o) => {
            println!();
            eprintln!(
                "[hx] {:.1}s · {} steps · in {} (cache {}) / out {} tokens",
                o.elapsed.as_secs_f32(), o.steps, o.usage.input, o.usage.cache_read, o.usage.output
            );
            if o.truncated {
                eprintln!("[hx] a reply was cut off at max_tokens — raise [limits] max_tokens if this repeats");
            }
            if o.step_limit_hit {
                match &session {
                    Some(s) => eprintln!(
                        "[hx] step limit hit — the job may be unfinished. Continue with: \
                         hx run --session {s} \"lanjut\""
                    ),
                    None => eprintln!("[hx] step limit hit — the job may be unfinished."),
                }
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

async fn cmd_chat(
    cfg_arg: Option<&std::path::Path>,
    session: Option<String>,
    model: Option<String>,
    reasoning: Option<crate::reasoning::Level>,
    mode: Option<PermissionMode>,
    plain: bool,
) -> Result<()> {
    let allow_shell = Config::load(cfg_arg)?.tools.allow_shell;
    let engine = load_engine(cfg_arg, allow_shell, mode)?;
    repl::run(engine, session, model, reasoning, mode, plain).await
}

async fn cmd_desktop(
    cfg_arg: Option<&std::path::Path>,
    port: u16,
    no_open: bool,
    workdir: Option<PathBuf>,
    model: Option<String>,
    mode: Option<PermissionMode>,
) -> Result<()> {
    let cfg = Config::load(cfg_arg)?;
    // Same shell policy as `hx chat`: the person at the window approves.
    let allow_shell = cfg.tools.allow_shell;
    let workdir = match workdir {
        Some(w) => Some(std::fs::canonicalize(&w).map_err(|e| anyhow!("--workdir {}: {e}", w.display()))?),
        None if !cfg.tools.workdir.is_empty() => Some(PathBuf::from(&cfg.tools.workdir)),
        None => None,
    };
    let store = Store::open(&state_db_path())?;
    let mut engine = Engine::new(cfg, store, workdir, allow_shell).with_config_path(Some(Config::path(cfg_arg)));
    if let Some(mode) = mode {
        engine.set_mode(mode);
    }
    desktop::run(engine, desktop::Options { port, no_open, default_model: model }).await
}

async fn cmd_serve(
    cfg_arg: Option<&std::path::Path>,
    channel: &str,
    model: Option<String>,
    mode: Option<PermissionMode>,
) -> Result<()> {
    let cfg = Config::load(cfg_arg)?;
    let store = Store::open(&state_db_path())?;
    let workdir = if cfg.tools.workdir.is_empty() { None } else { Some(PathBuf::from(&cfg.tools.workdir)) };
    let allow_shell = cfg.tools.allow_shell_in_serve;
    let mut engine = Engine::new(cfg.clone(), store, workdir, allow_shell);
    if let Some(mode) = mode {
        engine.set_mode(mode);
    }
    let kit = Arc::new(channel::ChannelKit::new(engine));
    let mut started = 0;

    let want_tg = channel == "all" || channel == "telegram";
    let want_slack = channel == "all" || channel == "slack";

    if want_tg && cfg.telegram.enabled {
        let token = cfg.telegram_token()?;
        let allow = cfg.telegram.allow_users.clone();
        let kit = kit.clone();
        let model = model.clone();
        tokio::spawn(async move {
            let max_image_bytes = kit.engine.read().await.cfg.limits.image_max_bytes;
            if let Err(e) = channel::telegram::run(kit, token, allow, model, max_image_bytes).await {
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
            let max_image_bytes = kit.engine.read().await.cfg.limits.image_max_bytes;
            if let Err(e) = channel::slack::run(kit, app, bot, allow, require_mention, model, max_image_bytes).await {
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

#[cfg(test)]
mod tests {
    use super::{is_closed_stdout_panic, provider_report};
    use crate::config::{Config, CustomProvider, Preset};

    #[test]
    fn only_a_closed_stdout_panic_exits_quietly() {
        let closed: Box<dyn std::any::Any + Send> =
            Box::new("failed printing to stdout: Broken pipe (os error 32)".to_string());
        assert!(is_closed_stdout_panic(closed.as_ref()));
        let other: Box<dyn std::any::Any + Send> = Box::new("index out of bounds");
        assert!(!is_closed_stdout_panic(other.as_ref()));
        let stderr: Box<dyn std::any::Any + Send> =
            Box::new("failed printing to stderr: Broken pipe (os error 32)".to_string());
        assert!(!is_closed_stdout_panic(stderr.as_ref()));
    }

    #[test]
    fn provider_report_marks_active_and_never_shows_keys() {
        let mut cfg = Config::default();
        cfg.custom_providers.push(CustomProvider {
            name: "aswap".into(),
            dialect: "anthropic".into(),
            base_url: "http://127.0.0.1:8787/v1".into(),
            api_key: "super-secret-key".into(),
            ..Default::default()
        });
        cfg.model.provider = "aswap".into();
        cfg.preset.push(Preset {
            name: "fast".into(),
            provider: Some("aswap".into()),
            ..Default::default()
        });
        cfg.preset.push(Preset {
            name: "dangling".into(),
            provider: Some("ghost".into()),
            ..Default::default()
        });
        let out = provider_report(&cfg).join("\n");
        assert!(out.contains("(active)"), "{out}");
        assert!(!out.contains("super-secret-key"), "key values must never appear: {out}");
        assert!(out.contains("dangling") && out.contains("(unknown provider)"), "{out}");
    }
}
