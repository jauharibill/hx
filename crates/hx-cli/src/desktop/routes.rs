//! HTTP routes of `hx desktop`. Every route, the page itself included, needs
//! the launch token; session keys (`cli:x`) go in JSON bodies or the query.

use super::assets;
use super::auth;
use super::state::{DesktopState, StartError};
use super::wire::{MessageDto, ModelDto, SessionDto, UiEvent};
use crate::cancel::Cancel;
use crate::guard::PermissionMode;
use crate::session::{clip_chars, cli_key};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::Arc;

type St = State<Arc<DesktopState>>;

/// Most images one prompt may carry.
const MAX_IMAGES: usize = 8;

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

/// The desktop mirrors `hx chat`: it only touches terminal (`cli:`) sessions,
/// never Telegram, Slack or one-shot ones.
fn cli_only(key: &str) -> Result<(), ApiError> {
    if key.starts_with("cli:") {
        Ok(())
    } else {
        Err(bad("desktop only works with terminal sessions (`cli:name`)"))
    }
}

fn busy() -> ApiError {
    ApiError(StatusCode::CONFLICT, "a turn is running in this session; stop it first".into())
}

type ApiResult = Result<Json<Value>, ApiError>;

pub fn router(state: Arc<DesktopState>) -> Router {
    // Base64 grows data by 4/3; leave room for the JSON around it.
    let turn_limit = state.max_image_bytes.max(1 << 20) * 4 / 3 * MAX_IMAGES + (1 << 20);
    Router::new()
        .route("/", get(index))
        .route("/app.css", get(css))
        .route("/app.js", get(js))
        .route("/helix.svg", get(helix_svg))
        .route("/fonts/:name", get(font))
        .route("/api/state", get(get_state))
        .route("/api/sessions", get(list_sessions).post(create_session).delete(delete_session))
        .route("/api/sessions/select", post(select_session))
        .route("/api/sessions/title", post(title_session))
        .route("/api/sessions/reset", post(reset_session))
        .route("/api/history", get(history))
        .route("/api/models", get(models))
        .route("/api/model", post(set_model))
        .route("/api/reasoning", post(set_reasoning))
        .route("/api/turn", post(turn).layer(DefaultBodyLimit::max(turn_limit)))
        .route("/api/mode", post(set_mode))
        .route("/api/compact", post(compact))
        .route("/api/approve", post(approve))
        .route("/api/stop", post(stop))
        .route("/api/events", get(events))
        .route("/api/update", get(check_update).post(install_update))
        .route("/api/restart", post(restart))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

/// Token check plus the response headers every answer carries.
async fn guard(State(st): St, req: Request, next: Next) -> Response {
    let mut res = if auth::authorized(&st.token, req.headers(), req.uri()) {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, "unauthorized: open the URL `hx desktop` printed\n").into_response()
    };
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data: blob:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res
}

async fn index(State(st): St) -> Response {
    let html = assets::INDEX_HTML.replace("__TOKEN__", &st.token);
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

async fn css(State(st): St) -> Response {
    // Fonts and images the stylesheet loads need the token too.
    let css = assets::APP_CSS.replace("__TOKEN__", &st.token);
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], css).into_response()
}

async fn helix_svg() -> Response {
    ([(header::CONTENT_TYPE, "image/svg+xml")], assets::HELIX_SVG).into_response()
}

async fn font(Path(name): Path<String>) -> Response {
    match assets::font(&name) {
        Some(bytes) => ([(header::CONTENT_TYPE, "font/woff2")], bytes).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn js() -> Response {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], assets::APP_JS).into_response()
}

async fn get_state(State(st): St) -> ApiResult {
    let (mode, budget) = {
        let engine = st.kit.engine.read().await;
        (engine.mode().label(), engine.cfg.limits.context_budget)
    };
    let turns: Vec<Value> = st
        .active_turns()
        .into_iter()
        .map(|(session, turn_id, start_seq)| json!({ "session": session, "turn_id": turn_id, "start_seq": start_seq }))
        .collect();
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "workdir": st.workdir,
        "mode": mode,
        "context_budget": budget,
        "seq": st.seq(),
        "turns": turns,
        "installed": st.installed.lock().unwrap().as_ref().map(|(v, _)| v.clone()),
    })))
}

async fn list_sessions(State(st): St) -> ApiResult {
    let store = st.store.lock().await;
    let mut out = Vec::new();
    // Desktop mirrors `hx chat`: only terminal (`cli:`) sessions. Telegram,
    // Slack and one-shot `run:` sessions stay with their own channels.
    for r in store.list()?.into_iter().filter(|r| r.key.starts_with("cli:")) {
        let preview = store.preview(&r.id, 80)?.unwrap_or_default();
        out.push(SessionDto {
            busy: st.is_busy(&r.key),
            key: r.key,
            title: r.title,
            preview,
            model: r.model,
            updated: r.updated,
            messages: r.messages,
            turns: r.turns,
            input: r.input,
            output: r.output,
        });
    }
    Ok(Json(json!({ "sessions": out })))
}

#[derive(Deserialize)]
struct NewSession {
    #[serde(default)]
    name: String,
}

async fn create_session(State(st): St, Json(b): Json<NewSession>) -> ApiResult {
    let name = b.name.trim();
    if name.chars().count() > 80 {
        return Err(bad("session names are up to 80 characters"));
    }
    let model = {
        let engine = st.kit.engine.read().await;
        engine.cfg.resolve(st.default_model.as_deref()).map(|m| m.name).unwrap_or_default()
    };
    let mut store = st.store.lock().await;
    let key = if name.is_empty() { store.new_chat_key(None)? } else { cli_key(name) };
    if store.exists(&key)? {
        return Err(ApiError(StatusCode::CONFLICT, format!("session `{key}` already exists")));
    }
    store.session_id(&key, &model)?;
    Ok(Json(json!({ "key": key })))
}

#[derive(Deserialize)]
struct KeyBody {
    key: String,
}

async fn delete_session(State(st): St, Json(b): Json<KeyBody>) -> ApiResult {
    cli_only(&b.key)?;
    if st.is_busy(&b.key) {
        return Err(busy());
    }
    let deleted = st.store.lock().await.delete(&b.key)?;
    if !deleted {
        return Err(ApiError(StatusCode::NOT_FOUND, format!("no session `{}`", b.key)));
    }
    crate::config::forget_session_settings(&b.key)?;
    Ok(Json(json!({ "deleted": b.key })))
}

async fn select_session(State(st): St, Json(b): Json<KeyBody>) -> ApiResult {
    cli_only(&b.key)?;
    let store = st.store.lock().await;
    if !store.exists(&b.key)? {
        return Err(ApiError(StatusCode::NOT_FOUND, format!("no session `{}`", b.key)));
    }
    Ok(Json(json!({ "key": b.key, "busy": st.is_busy(&b.key) })))
}

#[derive(Deserialize)]
struct TitleBody {
    key: String,
    title: String,
}

async fn title_session(State(st): St, Json(b): Json<TitleBody>) -> ApiResult {
    cli_only(&b.key)?;
    let title = clip_chars(b.title.trim(), 120);
    st.store.lock().await.set_title(&b.key, &title).map_err(|e| ApiError(StatusCode::NOT_FOUND, format!("{e:#}")))?;
    Ok(Json(json!({ "key": b.key, "title": title })))
}

async fn reset_session(State(st): St, Json(b): Json<KeyBody>) -> ApiResult {
    cli_only(&b.key)?;
    if st.is_busy(&b.key) {
        return Err(busy());
    }
    let n = st.store.lock().await.reset(&b.key)?;
    Ok(Json(json!({ "key": b.key, "removed": n })))
}

#[derive(Deserialize)]
struct KeyQuery {
    key: String,
}

async fn history(State(st): St, Query(q): Query<KeyQuery>) -> ApiResult {
    cli_only(&q.key)?;
    let store = st.store.lock().await;
    let Some(row) = store.find(&q.key)? else {
        return Ok(Json(json!({ "key": q.key, "title": "", "messages": [], "context": 0 })));
    };
    let stored = store.load(&row.id)?;
    let context = crate::model::estimate_tokens(&stored);
    let messages: Vec<MessageDto> = stored.iter().map(MessageDto::from).collect();
    Ok(Json(json!({ "key": q.key, "title": row.title, "messages": messages, "context": context, "seq": st.seq() })))
}

async fn models(State(st): St, Query(q): Query<KeyQuery>) -> ApiResult {
    cli_only(&q.key)?;
    let engine = st.kit.engine.read().await;
    let current = crate::channel::commands::session_model(&engine, &q.key, st.default_model.as_deref())?;
    let list: Vec<ModelDto> = crate::connect::model_entries(&engine.cfg, &current)
        .into_iter()
        .map(|e| ModelDto { label: e.label, preset: e.preset, model: e.model, provider: e.provider, current: e.current })
        .collect();
    // `describe` names provider, model and base url; never the key.
    Ok(Json(json!({ "current": current.describe(), "models": list, "reasoning": reasoning_dto(&current) })))
}

/// The session's reasoning level and the levels its provider family accepts.
fn reasoning_dto(m: &crate::config::ResolvedModel) -> Value {
    let levels: Vec<&str> = m.reasoning_style().levels().iter().map(|l| l.as_str()).collect();
    json!({
        "level": m.reasoning.map(|l| l.as_str()).unwrap_or("default"),
        "levels": levels,
        "style": m.reasoning_style().as_str(),
    })
}

#[derive(Deserialize)]
struct ReasoningBody {
    key: String,
    /// off | low | medium | high | max | default
    level: String,
}

/// Same setting `/reasoning` changes in `hx chat`.
async fn set_reasoning(State(st): St, Json(b): Json<ReasoningBody>) -> ApiResult {
    cli_only(&b.key)?;
    if st.is_busy(&b.key) {
        return Err(busy());
    }
    let engine = st.kit.engine.read().await;
    let mut current = crate::channel::commands::session_model(&engine, &b.key, st.default_model.as_deref())?;
    let note = current.set_reasoning(b.level.trim()).map_err(bad)?;
    crate::channel::commands::save_model(&b.key, &current)?;
    Ok(Json(json!({ "reasoning": reasoning_dto(&current), "note": note })))
}

#[derive(Deserialize)]
struct ModelBody {
    key: String,
    /// A preset name, or a raw model id on the session's current provider.
    model: String,
}

async fn set_model(State(st): St, Json(b): Json<ModelBody>) -> ApiResult {
    cli_only(&b.key)?;
    if b.model.trim().is_empty() {
        return Err(bad("pick a model"));
    }
    if st.is_busy(&b.key) {
        return Err(busy());
    }
    let engine = st.kit.engine.read().await;
    let current = crate::channel::commands::session_model(&engine, &b.key, st.default_model.as_deref())?;
    let next = current.switch(&engine.cfg, b.model.trim()).map_err(|e| bad(format!("{e:#}")))?;
    crate::channel::commands::save_model(&b.key, &next)?;
    Ok(Json(json!({ "current": next.describe() })))
}

#[derive(Deserialize)]
struct ModeBody {
    mode: String,
}

/// Switch the permission mode of this window, like `/permissions` in the
/// terminal UI. It is not written to the config. Refused while a turn
/// runs: the turn holds the engine and keeps the mode it started with.
async fn set_mode(State(st): St, Json(b): Json<ModeBody>) -> ApiResult {
    let mode: PermissionMode = b.mode.parse().map_err(|_| bad("mode is plan, ask or yolo"))?;
    let taken = || ApiError(StatusCode::CONFLICT, "a turn is running; stop it before changing the mode".into());
    if !st.active_turns().is_empty() {
        return Err(taken());
    }
    // A turn may start in between; a queued writer would block every reader
    // for as long as it runs, so give up quickly.
    let engine = tokio::time::timeout(std::time::Duration::from_millis(500), st.kit.engine.write()).await;
    let mut engine = engine.map_err(|_| taken())?;
    engine.set_mode(mode);
    drop(engine);
    st.publish("", UiEvent::Mode { mode: mode.label() });
    Ok(Json(json!({ "mode": mode.label() })))
}

/// Start a compaction; its result arrives as a `compacted` event.
async fn compact(State(st): St, Json(b): Json<KeyBody>) -> Result<(StatusCode, Json<Value>), ApiError> {
    cli_only(&b.key)?;
    if !st.store.lock().await.exists(&b.key)? {
        return Err(ApiError(StatusCode::NOT_FOUND, format!("no session `{}`", b.key)));
    }
    let cancel = Cancel::new();
    st.claim(&b.key, "compact", cancel.clone()).map_err(|_| busy())?;
    tokio::spawn(st.clone().run_compact(b.key.clone(), cancel));
    Ok((StatusCode::ACCEPTED, Json(json!({ "key": b.key }))))
}

#[derive(Deserialize)]
struct ImageIn {
    /// Base64 bytes, with or without a `data:...;base64,` prefix.
    data: String,
}

#[derive(Deserialize)]
struct TurnBody {
    key: String,
    prompt: String,
    #[serde(default)]
    images: Vec<ImageIn>,
}

async fn turn(State(st): St, Json(b): Json<TurnBody>) -> Result<(StatusCode, Json<Value>), ApiError> {
    let prompt = b.prompt.trim().to_string();
    if prompt.is_empty() && b.images.is_empty() {
        return Err(bad("empty prompt"));
    }
    if b.images.len() > MAX_IMAGES {
        return Err(bad(format!("at most {MAX_IMAGES} images per message")));
    }
    cli_only(&b.key)?;
    let mut images = Vec::new();
    for img in &b.images {
        let raw = img.data.split_once("base64,").map_or(img.data.as_str(), |(_, d)| d);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(raw.trim())
            .map_err(|_| bad("an attached image is not valid base64"))?;
        images.push(crate::image::from_bytes(&bytes, st.max_image_bytes).map_err(|e| bad(format!("{e:#}")))?);
    }
    let prompt = if prompt.is_empty() { "Look at the attached image.".to_string() } else { prompt };
    let turn_id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    let cancel = Cancel::new();
    let idle = match st.claim(&b.key, &turn_id, cancel.clone()) {
        Ok(idle) => idle,
        Err(StartError::Busy) => return Err(busy()),
    };
    let state = st.clone();
    tokio::spawn(state.run_turn(b.key.clone(), turn_id.clone(), prompt, images, cancel, idle));
    Ok((StatusCode::ACCEPTED, Json(json!({ "turn_id": turn_id, "key": b.key }))))
}

#[derive(Deserialize)]
struct ApproveBody {
    key: String,
    id: String,
    allow: bool,
}

async fn approve(State(st): St, Json(b): Json<ApproveBody>) -> ApiResult {
    if !st.approve(&b.key, &b.id, b.allow) {
        return Err(ApiError(StatusCode::NOT_FOUND, "that approval was already answered or has expired".into()));
    }
    Ok(Json(json!({ "id": b.id, "allow": b.allow })))
}

async fn stop(State(st): St, Json(b): Json<KeyBody>) -> ApiResult {
    match st.stop(&b.key) {
        Some(level) => Ok(Json(json!({ "key": b.key, "stop": level }))),
        None => Err(ApiError(StatusCode::NOT_FOUND, "no turn is running in this session".into())),
    }
}

fn update_failed(e: anyhow::Error) -> ApiError {
    ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}"))
}

/// Ask GitHub for the latest release. Only when the user opens the dialog:
/// the page never phones home by itself.
async fn check_update() -> ApiResult {
    let info = crate::update::check().await.map_err(update_failed)?;
    Ok(Json(json!({
        "current": info.current,
        "latest": info.latest,
        "up_to_date": info.up_to_date,
        "url": info.release_url,
        // What this platform would need, when the release does not ship it.
        "missing": info.asset.is_none().then_some(info.asset_name),
    })))
}

/// Install the latest release. Which one is decided here, never by the page.
/// Detached, so a closed window does not cut the download off.
async fn install_update(State(st): St) -> ApiResult {
    let task = tokio::spawn(async move {
        let Ok(_one) = st.updating.try_lock() else {
            return Err(ApiError(StatusCode::CONFLICT, "an update is already being installed".into()));
        };
        let info = crate::update::check().await.map_err(update_failed)?;
        if info.up_to_date {
            return Err(ApiError(StatusCode::CONFLICT, format!("hx {} is already the latest version", info.current)));
        }
        let path = crate::update::install(&info).await.map_err(update_failed)?;
        *st.installed.lock().unwrap() = Some((info.latest.clone(), path));
        Ok(Json(json!({ "installed": info.latest })))
    });
    task.await.map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("update stopped: {e}")))?
}

/// Restart into an installed update, on the same port and token.
async fn restart(State(st): St) -> ApiResult {
    if st.installed.lock().unwrap().is_none() {
        return Err(bad("no update is installed"));
    }
    if !st.active_turns().is_empty() {
        return Err(ApiError(StatusCode::CONFLICT, "a turn is running; wait for it or stop it first".into()));
    }
    st.restart.notify_one();
    Ok(Json(json!({ "restarting": true })))
}

#[derive(Deserialize)]
struct EventsQuery {
    #[serde(default)]
    since: Option<u64>,
}

fn sse_event(env: &super::wire::Envelope) -> Event {
    Event::default().id(env.seq.to_string()).data(serde_json::to_string(env).unwrap_or_default())
}

/// One stream per window carrying every session's events. A reconnect
/// (`Last-Event-ID`, or `?since=` on first connect) replays what it missed.
async fn events(State(st): St, headers: HeaderMap, Query(q): Query<EventsQuery>) -> impl IntoResponse {
    let last = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    let since = last.or(q.since).unwrap_or_else(|| st.seq());
    let (mut rx, replay, gap) = st.subscribe(since);
    let mut shutdown = st.shutdown.subscribe();
    let pending = if gap { st.pending_approvals() } else { Vec::new() };
    let stream = async_stream::stream! {
        let mut seen = since;
        if gap {
            yield Ok::<Event, Infallible>(Event::default().event("reset").data("{}"));
        }
        for env in replay {
            seen = env.seq;
            yield Ok(sse_event(&env));
        }
        // Cards whose `approval` event fell out of the log: without them
        // the turn would wait for an answer the UI cannot give.
        for (session, card) in pending {
            let env = super::wire::Envelope { seq: 0, session, event: UiEvent::Approval(card) };
            yield Ok(Event::default().data(serde_json::to_string(&env).unwrap_or_default()));
        }
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Ok(env) if env.seq > seen => {
                        seen = env.seq;
                        yield Ok(sse_event(&env));
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        yield Ok(Event::default().event("reset").data("{}"));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                _ = shutdown.changed() => break,
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
}
