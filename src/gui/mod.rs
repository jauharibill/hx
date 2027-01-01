//! `hx gui`: the desktop window drawn natively with GPUI instead of a web
//! page. Same engine, sessions, approvals and event stream as `hx desktop`
//! ([`DesktopState`]); only the surface changes. Layout, colors, type and
//! copy follow `assets/desktop/` so both look the same.
//!
//! Threads: GPUI owns the main thread; the engine runs on the tokio runtime
//! `main` already built. Calls into the engine go through `rt.spawn`, and
//! events come back over the same broadcast channel the web UI's SSE reads.

mod icons;
mod log;
mod theme;
mod view;

use crate::channel::ChannelKit;
use crate::desktop::state::DesktopState;
use crate::engine::Engine;
use anyhow::Result;
use gpui_kit::*;
use std::sync::Arc;

pub struct Options {
    pub default_model: Option<String>,
}

/// Open the window and block until it is closed. Must run on the main
/// thread, outside `block_on`: GPUI drives its own event loop there.
pub fn run(engine: Engine, opts: Options, rt: tokio::runtime::Handle) -> Result<()> {
    engine.cfg.resolve(opts.default_model.as_deref())?;
    let workdir = engine.workdir.display().to_string();
    let max_image_bytes = engine.cfg.limits.image_max_bytes;
    let budget = engine.cfg.limits.context_budget;
    let mode = engine.mode();
    let store = engine.store.clone();
    let kit = Arc::new(ChannelKit::new(engine));
    // No HTTP server here, so the token is never checked; keep one anyway
    // so the state stays identical to the web window's.
    let token = crate::desktop::auth::new_token();
    let state = Arc::new(DesktopState::new(kit, store, token, workdir, opts.default_model, max_image_bytes));

    gpui_kit::application().with_assets(icons::Assets).run(move |cx: &mut App| {
        gpui_kit::init(cx);
        if let Err(e) = cx.text_system().add_fonts(theme::font_bytes()) {
            eprintln!("[hx] could not load the bundled fonts: {e:#}");
        }
        let bounds = Bounds::centered(None, size(px(1240.), px(820.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("Helix".into()), ..Default::default() }),
            window_min_size: Some(size(px(720.), px(480.))),
            ..Default::default()
        };
        let st = state.clone();
        let rt = rt.clone();
        gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| view::Helix::new(st, rt, budget, mode, window, cx))
        })
        .detach_and_log_err(cx);
        // Closing the window ends the app, as closing the tab ends `hx desktop`.
        let st = state.clone();
        cx.on_window_closed(move |cx, _| {
            st.stop_all();
            cx.quit();
        })
        .detach();
        cx.activate(true);
    });
    Ok(())
}
