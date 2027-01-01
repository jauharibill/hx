//! `hx desktop`: a local web UI over the same engine, sessions and config.
//!
//! A server on 127.0.0.1 serves a page embedded in the binary; every request
//! needs a random token made at launch. Turns run detached from the request
//! that started them and stream to the page over one SSE connection.

pub(crate) mod assets;
pub(crate) mod auth;
mod open;
mod routes;
pub(crate) mod state;
pub(crate) mod wire;

use crate::channel::ChannelKit;
use crate::engine::Engine;
use crate::guard::PermissionMode;
use anyhow::{bail, Context, Result};
use state::DesktopState;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct Options {
    pub port: u16,
    pub no_open: bool,
    pub default_model: Option<String>,
}

/// Hands a window over to the updated binary: `port token mode`.
const RESUME: &str = "HX_DESKTOP_RESUME";

fn parse_resume(v: &str) -> Option<(u16, String, PermissionMode)> {
    let mut parts = v.split(' ');
    let (port, token, mode) = (parts.next()?.parse().ok()?, parts.next()?, parts.next()?.parse().ok()?);
    (token.len() >= 32 && token.chars().all(|c| c.is_ascii_hexdigit())).then(|| (port, token.to_string(), mode))
}

pub async fn run(mut engine: Engine, mut opts: Options) -> Result<()> {
    let resume = std::env::var(RESUME).ok();
    // It holds the token: the agent's shell must not inherit it.
    std::env::remove_var(RESUME);
    let resume = resume.as_deref().and_then(parse_resume);
    let token = match resume {
        // The open page reloads by itself, so no new window.
        Some((port, token, mode)) => {
            opts.port = port;
            opts.no_open = true;
            engine.set_mode(mode);
            token
        }
        None => auth::new_token(),
    };
    // Fail on a bad --model now rather than on the first message.
    engine.cfg.resolve(opts.default_model.as_deref())?;
    let workdir = engine.workdir.display().to_string();
    let max_image_bytes = engine.cfg.limits.image_max_bytes;
    let store = engine.store.clone();
    let kit = Arc::new(ChannelKit::new(engine));
    let state = Arc::new(DesktopState::new(kit, store, token.clone(), workdir.clone(), opts.default_model, max_image_bytes));

    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, opts.port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            bail!("port {} is already in use — pass --port <N>", opts.port)
        }
        Err(e) => return Err(e).with_context(|| format!("bind {addr}")),
    };
    let port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{port}/?token={token}");
    println!("Helix desktop on {url}");
    println!("workdir {workdir}");
    println!("Ctrl+C to quit");
    if !opts.no_open {
        if let Err(e) = open::window(&url) {
            eprintln!("[hx] could not open a window ({e:#}); open the URL above in a browser");
        }
    }

    let app = routes::router(state.clone());
    let st = state.clone();
    let restart = Arc::new(AtomicBool::new(false));
    let restarting = restart.clone();
    let shutdown = async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => eprintln!("\n[hx] shutting down"),
            _ = st.restart.notified() => {
                restarting.store(true, Ordering::SeqCst);
                eprintln!("[hx] restarting into the update");
            }
        }
        st.stop_all();
        // Open event streams would otherwise keep graceful shutdown waiting.
        let _ = st.shutdown.send(true);
    };
    let server = axum::serve(listener, app).with_graceful_shutdown(shutdown);
    let mut done = state.shutdown.subscribe();
    tokio::select! {
        r = server => r.context("desktop server")?,
        _ = async {
            let _ = done.changed().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        } => eprintln!("[hx] shutdown deadline hit, exiting"),
    }
    if restart.load(Ordering::SeqCst) {
        let installed = state.installed.lock().unwrap().clone();
        let mode = state.kit.engine.read().await.mode().label();
        drop(state);
        if let Some((_, exe)) = installed {
            return start_updated(&exe, &format!("{port} {token} {mode}"));
        }
    }
    Ok(())
}

/// Become the updated binary, with the same arguments in the same terminal.
/// Only returns when that failed.
fn start_updated(exe: &std::path::Path, resume: &str) -> Result<()> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(std::env::args_os().skip(1)).env(RESUME, resume);
    #[cfg(unix)]
    let res = Err(std::os::unix::process::CommandExt::exec(&mut cmd));
    #[cfg(not(unix))]
    let res = cmd.status().map(|_| ());
    res.with_context(|| format!("start {}; run `hx desktop` again", exe.display()))
}

#[cfg(test)]
mod tests;
