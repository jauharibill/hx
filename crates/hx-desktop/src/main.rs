//! Helix desktop: the native (GPUI) window over `hx-core`.

pub(crate) use hx_core::{cancel, guard, host, model, session, turns, wire};

mod icons;
mod log;
mod theme;
mod view;
mod window;

use anyhow::{anyhow, Result};
use clap::Parser;
use hx_core::config::{state_db_path, Config};
use hx_core::engine::Engine;
use hx_core::guard::PermissionMode;
use hx_core::session::Store;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "hx-desktop", version, about = "Helix desktop")]
struct Cli {
    /// Config file (default: ~/.hx/config.toml)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Permission mode: plan, ask or yolo
    #[arg(long)]
    mode: Option<PermissionMode>,
    /// Working directory for the agent's tools (default: [tools] workdir, else the current dir)
    #[arg(long)]
    workdir: Option<PathBuf>,
    /// Default model for sessions that have none stored (preset or model id)
    #[arg(long)]
    model: Option<String>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .init();

    // GPUI owns the main thread; the engine runs on this runtime beside it.
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let _enter = rt.enter();

    let cfg = Config::load(cli.config.as_deref())?;
    let allow_shell = cfg.tools.allow_shell;
    let workdir = match cli.workdir {
        Some(w) => Some(std::fs::canonicalize(&w).map_err(|e| anyhow!("--workdir {}: {e}", w.display()))?),
        None if !cfg.tools.workdir.is_empty() => Some(PathBuf::from(&cfg.tools.workdir)),
        // Opened from Finder the current directory is `/`: tools must not
        // work from the disk root, so start in the home folder.
        None if std::env::current_dir().is_ok_and(|d| d.parent().is_none()) => std::env::var_os("HOME").map(PathBuf::from),
        None => None,
    };
    let store = Store::open(&state_db_path())?;
    let mut engine = Engine::new(cfg, store, workdir, allow_shell).with_config_path(Some(Config::path(cli.config.as_deref())));
    if let Some(mode) = cli.mode {
        engine.set_mode(mode);
    }
    window::run(engine, window::Options { default_model: cli.model }, rt.handle().clone())
}
