//! `hx desktop`: a local web UI over the same engine, sessions and config.
//!
//! A server on 127.0.0.1 serves a page embedded in the binary; every request
//! needs a random token made at launch. Turns run detached from the request
//! that started them and stream to the page over one SSE connection.

mod assets;
mod auth;
mod open;
mod routes;
mod state;
mod wire;

use crate::channel::ChannelKit;
use crate::engine::Engine;
use anyhow::{bail, Context, Result};
use state::DesktopState;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

pub struct Options {
    pub port: u16,
    pub no_open: bool,
    pub default_model: Option<String>,
}

pub async fn run(engine: Engine, opts: Options) -> Result<()> {
    // Fail on a bad --model now rather than on the first message.
    engine.cfg.resolve(opts.default_model.as_deref())?;
    let workdir = engine.workdir.display().to_string();
    let max_image_bytes = engine.cfg.limits.image_max_bytes;
    let store = engine.store.clone();
    let kit = Arc::new(ChannelKit::new(engine));
    let token = auth::new_token();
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
    let shutdown = async move {
        let _ = tokio::signal::ctrl_c().await;
        eprintln!("\n[hx] shutting down");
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
    Ok(())
}

#[cfg(test)]
mod tests;
