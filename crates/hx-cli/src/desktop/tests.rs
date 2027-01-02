//! Router tests over a temp store: nothing here touches `~/.hx`.

use super::routes::router;
use super::state::DesktopState;
use super::wire::UiEvent;
use crate::cancel::Cancel;
use crate::channel::EngineHost;
use crate::guard::ApprovalRequest;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn test_state() -> (Arc<DesktopState>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("hx-desktop-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    // One settings file for the test process: never the user's own.
    static SETTINGS: std::sync::Once = std::sync::Once::new();
    let settings = dir.join("settings.json");
    SETTINGS.call_once(|| {
        if std::env::var_os("HX_SESSION_SETTINGS").is_none() {
            std::env::set_var("HX_SESSION_SETTINGS", settings);
        }
    });
    let mut cfg: crate::config::Config = toml::from_str(crate::config::DEFAULT_CONFIG).unwrap();
    cfg.model.provider = "openai_compat".into();
    cfg.model.base_url = "http://127.0.0.1:9/v1".into();
    cfg.model.model = "base-model".into();
    cfg.model.api_key = "sk-SECRET-desktop-test".into();
    cfg.model.api_key_env = "HX_TEST_UNSET_KEY".into();
    cfg.skills.enabled = false;
    cfg.agents.enabled = false;
    cfg.mcp.servers.clear();
    let store = crate::session::Store::open(&dir.join("state.db")).unwrap();
    let engine = crate::engine::Engine::new(cfg, store, Some(dir.clone()), false);
    let store = engine.store.clone();
    let kit = Arc::new(EngineHost::new(engine));
    let st = Arc::new(DesktopState::new(kit, store, TOKEN.into(), dir.display().to_string(), None, 1 << 20));
    (st, dir)
}

async fn call(app: &Router, method: &str, uri: &str, auth: Option<&str>, body: Option<Value>) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = auth {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = match body {
        Some(b) => req.header(header::CONTENT_TYPE, "application/json").body(Body::from(b.to_string())).unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn j(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("not json ({e}): {s}"))
}

#[tokio::test]
async fn every_route_needs_the_token() {
    let (st, _dir) = test_state();
    let app = router(st);
    for (m, uri) in [("GET", "/"), ("GET", "/app.js"), ("GET", "/helix.svg"), ("GET", "/fonts/geist.woff2"), ("GET", "/api/state"), ("GET", "/api/sessions"), ("GET", "/api/events")] {
        assert_eq!(call(&app, m, uri, None, None).await.0, StatusCode::UNAUTHORIZED, "{m} {uri} without token");
        assert_eq!(call(&app, m, uri, Some("wrong"), None).await.0, StatusCode::UNAUTHORIZED, "{m} {uri} wrong token");
        let q = format!("{uri}?token=nope");
        assert_eq!(call(&app, m, &q, None, None).await.0, StatusCode::UNAUTHORIZED, "{m} {q}");
    }
    let (s, _) = call(&app, "POST", "/api/turn", None, Some(json!({"key": "cli:x", "prompt": "hi"}))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn index_is_served_with_the_token_and_strict_headers() {
    let (st, _dir) = test_state();
    let app = router(st);
    let req = Request::get(format!("/?token={TOKEN}")).body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let h = res.headers();
    assert!(h[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));
    assert!(h[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("script-src 'self'"));
    assert_eq!(h[header::REFERRER_POLICY], "no-referrer");
    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains(&format!("/app.js?token={TOKEN}")));
    assert!(!html.contains("__TOKEN__"));
    let (s, js) = call(&app, "GET", "/app.js", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!js.contains("innerHTML ="), "the UI must not render through innerHTML");
}

#[tokio::test]
async fn sessions_create_list_title_reset_delete() {
    let (st, _dir) = test_state();
    let app = router(st);
    let (s, b) = call(&app, "GET", "/api/sessions", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(j(&b)["sessions"], json!([]));

    let (s, b) = call(&app, "POST", "/api/sessions", Some(TOKEN), Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(j(&b)["key"], "cli:chat-1");
    let (s, b) = call(&app, "POST", "/api/sessions", Some(TOKEN), Some(json!({"name": "fix-bug"}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(j(&b)["key"], "cli:fix-bug");
    let (s, _) = call(&app, "POST", "/api/sessions", Some(TOKEN), Some(json!({"name": "fix-bug"}))).await;
    assert_eq!(s, StatusCode::CONFLICT);

    let (_, b) = call(&app, "GET", "/api/sessions", Some(TOKEN), None).await;
    let keys: Vec<String> = j(&b)["sessions"].as_array().unwrap().iter().map(|s| s["key"].as_str().unwrap().to_string()).collect();
    assert!(keys.contains(&"cli:chat-1".into()) && keys.contains(&"cli:fix-bug".into()), "{keys:?}");

    let (s, _) = call(&app, "POST", "/api/sessions/title", Some(TOKEN), Some(json!({"key": "cli:fix-bug", "title": "Fix the bug"}))).await;
    assert_eq!(s, StatusCode::OK);
    let (_, b) = call(&app, "GET", "/api/sessions", Some(TOKEN), None).await;
    let row = j(&b)["sessions"].as_array().unwrap().iter().find(|s| s["key"] == "cli:fix-bug").unwrap().clone();
    assert_eq!(row["title"], "Fix the bug");

    let (s, b) = call(&app, "GET", "/api/history?key=cli%3Afix-bug", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(j(&b)["messages"], json!([]));
    let (s, _) = call(&app, "POST", "/api/sessions/reset", Some(TOKEN), Some(json!({"key": "cli:fix-bug"}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(&app, "DELETE", "/api/sessions", Some(TOKEN), Some(json!({"key": "cli:fix-bug"}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(&app, "DELETE", "/api/sessions", Some(TOKEN), Some(json!({"key": "cli:fix-bug"}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn state_and_models_never_carry_the_api_key() {
    let (st, _dir) = test_state();
    let app = router(st);
    let (s, b) = call(&app, "GET", "/api/state", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(j(&b)["workdir"].is_string());
    let (s, b) = call(&app, "GET", "/api/models?key=cli%3Aa", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(!b.contains("SECRET"), "{b}");
    assert!(j(&b)["models"][0]["current"].as_bool().unwrap());
}

#[tokio::test]
async fn busy_session_refuses_a_second_turn_and_deletion() {
    let (st, _dir) = test_state();
    let app = router(st.clone());
    st.claim("cli:a", "t1", Cancel::new()).unwrap();
    let (s, _) = call(&app, "POST", "/api/turn", Some(TOKEN), Some(json!({"key": "cli:a", "prompt": "hi"}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = call(&app, "DELETE", "/api/sessions", Some(TOKEN), Some(json!({"key": "cli:a"}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    st.release("cli:a");
}

fn request() -> ApprovalRequest {
    ApprovalRequest {
        tool: "bash".into(),
        summary: "rm -rf build".into(),
        reason: "shell".into(),
        credential: false,
        guardrail: false,
        timeout_secs: 0,
        default_allow: false,
        detail: "rm -rf build".into(),
        diff: None,
    }
}

/// Wait for the approval card the approver publishes and return its id.
async fn card_id(st: &DesktopState) -> String {
    for _ in 0..200 {
        if let Some((_, a)) = st.pending_approvals().into_iter().next() {
            return a.id;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("no approval card");
}

#[tokio::test]
async fn approvals_round_trip_over_the_api() {
    let (st, _dir) = test_state();
    let app = router(st.clone());
    st.claim("cli:a", "t1", Cancel::new()).unwrap();
    let approver = st.approver("cli:a");

    let ask = tokio::spawn(approver(request()));
    let id = card_id(&st).await;
    let (s, _) = call(&app, "POST", "/api/approve", Some(TOKEN), Some(json!({"key": "cli:a", "id": id, "allow": true}))).await;
    assert_eq!(s, StatusCode::OK);
    assert!(ask.await.unwrap());
    // Answered once: a second answer is refused.
    let (s, _) = call(&app, "POST", "/api/approve", Some(TOKEN), Some(json!({"key": "cli:a", "id": id, "allow": true}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let ask = tokio::spawn(approver(request()));
    let id = card_id(&st).await;
    let (s, _) = call(&app, "POST", "/api/approve", Some(TOKEN), Some(json!({"key": "cli:a", "id": id, "allow": false}))).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!ask.await.unwrap());
    st.release("cli:a");
}

#[tokio::test]
async fn stop_interrupts_then_force_stops_and_denies_pending() {
    let (st, _dir) = test_state();
    let app = router(st.clone());
    let cancel = Cancel::new();
    st.claim("cli:a", "t1", cancel.clone()).unwrap();
    // A turn holding the engine's read lock must not block Stop.
    let _held = st.kit.engine.read().await;
    let ask = tokio::spawn(st.approver("cli:a")(request()));
    card_id(&st).await;

    let (s, b) = call(&app, "POST", "/api/stop", Some(TOKEN), Some(json!({"key": "cli:a"}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(j(&b)["stop"], "interrupted");
    assert!(cancel.is_cancelled());
    assert!(!ask.await.unwrap(), "a pending approval is denied on stop");
    let (_, b) = call(&app, "POST", "/api/stop", Some(TOKEN), Some(json!({"key": "cli:a"}))).await;
    assert_eq!(j(&b)["stop"], "force-stopped");
    st.release("cli:a");
    let (s, _) = call(&app, "POST", "/api/stop", Some(TOKEN), Some(json!({"key": "cli:a"}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_dropped_approval_is_withdrawn_from_the_ui() {
    let (st, _dir) = test_state();
    st.claim("cli:a", "t1", Cancel::new()).unwrap();
    let fut = st.approver("cli:a")(request());
    // The agent's guardrail timeout drops the future without an answer.
    let _ = tokio::time::timeout(std::time::Duration::from_millis(20), fut).await;
    assert!(st.pending_approvals().is_empty());
    let (_, replay, _) = st.subscribe(0);
    assert!(replay.iter().any(|e| matches!(&e.event, UiEvent::ApprovalResolved { allow: None, .. })));
    st.release("cli:a");
}

#[tokio::test]
async fn events_replay_after_a_reconnect() {
    let (st, _dir) = test_state();
    let app = router(st.clone());
    st.publish("cli:a", UiEvent::TextDelta { text: "one".into() });
    let mark = st.seq();
    st.publish("cli:a", UiEvent::TextDelta { text: "two".into() });
    let req = Request::get(format!("/api/events?since={mark}"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers()[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/event-stream"));
    use futures_util::StreamExt;
    let mut body = res.into_body().into_data_stream();
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), body.next()).await.unwrap().unwrap().unwrap();
    let text = String::from_utf8_lossy(&first);
    assert!(text.contains("\"two\""), "{text}");
    assert!(!text.contains("\"one\""), "{text}");
    assert!(text.contains(&format!("id: {}", mark + 1)), "{text}");
}

#[tokio::test]
async fn a_turn_without_a_provider_ends_with_an_error_event() {
    let (st, _dir) = test_state();
    let app = router(st.clone());
    let (s, b) = call(&app, "POST", "/api/turn", Some(TOKEN), Some(json!({"key": "cli:a", "prompt": "hi"}))).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    for _ in 0..400 {
        if !st.is_busy("cli:a") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!st.is_busy("cli:a"));
    let (_, log, _) = st.subscribe(0);
    assert!(matches!(log.first().map(|e| &e.event), Some(UiEvent::TurnStart { .. })));
    let end = log.iter().find_map(|e| match &e.event {
        UiEvent::TurnEnd(t) => Some(t.clone()),
        _ => None,
    });
    let end = end.expect("turn_end");
    assert!(!end.ok && end.error.is_some());
}

#[tokio::test]
async fn large_image_bodies_pass_the_body_limit() {
    let (st, _dir) = test_state();
    let app = router(st);
    // ~3 MB of base64: over axum's 2 MB default, under the turn route's limit.
    // It is not a valid image, so the handler (not the limit) rejects it.
    let data = "A".repeat(3 << 20);
    let (s, b) = call(&app, "POST", "/api/turn", Some(TOKEN), Some(json!({"key": "cli:a", "prompt": "x", "images": [{"data": data}]}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("image"), "{b}");
}

#[tokio::test]
async fn stylesheet_assets_load_with_the_token() {
    let (st, _dir) = test_state();
    let app = router(st);
    let (s, css) = call(&app, "GET", "/app.css", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!css.contains("__TOKEN__"));
    let urls: Vec<&str> = css.split("url(\"").skip(1).filter_map(|r| r.split('"').next()).collect();
    assert!(urls.len() >= 4, "{urls:?}");
    for url in urls {
        assert_eq!(call(&app, "GET", url, None, None).await.0, StatusCode::OK, "{url}");
    }
    let (s, _) = call(&app, "GET", "/fonts/nope.woff2", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn mode_switches_only_between_turns() {
    let (st, _dir) = test_state();
    let app = router(st.clone());
    let set = |m: &'static str| call(&app, "POST", "/api/mode", Some(TOKEN), Some(json!({ "mode": m })));
    assert_eq!(call(&app, "POST", "/api/mode", None, Some(json!({"mode": "yolo"}))).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(set("plan").await.0, StatusCode::OK);
    let (_, b) = call(&app, "GET", "/api/state", Some(TOKEN), None).await;
    assert_eq!(j(&b)["mode"], "plan");
    assert!(j(&b)["context_budget"].as_u64().unwrap() > 0);
    assert_eq!(set("root").await.0, StatusCode::BAD_REQUEST);

    st.claim("cli:a", "t1", Cancel::new()).unwrap();
    assert_eq!(set("yolo").await.0, StatusCode::CONFLICT);
    st.release("cli:a");
    assert_eq!(st.kit.engine.read().await.mode().label(), "plan");
    let (_, log, _) = st.subscribe(0);
    assert_eq!(log.iter().filter(|e| matches!(e.event, UiEvent::Mode { .. })).count(), 1);
}

#[tokio::test]
async fn compact_reports_over_the_event_stream() {
    let (st, _dir) = test_state();
    let app = router(st.clone());
    let compact = |k: &'static str| call(&app, "POST", "/api/compact", Some(TOKEN), Some(json!({ "key": k })));
    assert_eq!(compact("cli:none").await.0, StatusCode::NOT_FOUND);
    call(&app, "POST", "/api/sessions", Some(TOKEN), Some(json!({"name": "a"}))).await;
    st.claim("cli:a", "t1", Cancel::new()).unwrap();
    assert_eq!(compact("cli:a").await.0, StatusCode::CONFLICT);
    st.release("cli:a");
    assert_eq!(compact("cli:a").await.0, StatusCode::ACCEPTED);
    for _ in 0..200 {
        if !st.is_busy("cli:a") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(!st.is_busy("cli:a"));
    let (_, log, _) = st.subscribe(0);
    // Too short to compact: no provider call, and the report says so.
    assert!(
        log.iter().any(|e| matches!(&e.event, UiEvent::Compacted { ok: true, message } if message.contains("nothing to compact"))),
        "{log:?}"
    );
}

#[tokio::test]
async fn only_terminal_sessions_are_listed_or_touched() {
    let (st, _dir) = test_state();
    {
        let mut store = st.store.lock().await;
        store.session_id("cli:mine", "base-model").unwrap();
        store.session_id("tg:123", "base-model").unwrap();
        store.session_id("slack:C1", "base-model").unwrap();
        store.session_id("run:abc", "base-model").unwrap();
    }
    let app = router(st);
    let (_, b) = call(&app, "GET", "/api/sessions", Some(TOKEN), None).await;
    let keys: Vec<String> = j(&b)["sessions"].as_array().unwrap().iter().map(|s| s["key"].as_str().unwrap().to_string()).collect();
    assert_eq!(keys, vec!["cli:mine".to_string()]);

    let (s, _) = call(&app, "GET", "/api/history?key=tg%3A123", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(&app, "DELETE", "/api/sessions", Some(TOKEN), Some(json!({"key": "slack:C1"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(&app, "POST", "/api/turn", Some(TOKEN), Some(json!({"key": "tg:123", "prompt": "hi"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(&app, "POST", "/api/sessions/reset", Some(TOKEN), Some(json!({"key": "run:abc"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn reasoning_level_round_trips_through_the_session_settings() {
    let (st, _dir) = test_state();
    let app = router(st);
    let (s, b) = call(&app, "POST", "/api/sessions", Some(TOKEN), Some(json!({"name": "think"}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, b) = call(&app, "GET", "/api/models?key=cli%3Athink", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(j(&b)["reasoning"]["level"], "default");
    assert!(j(&b)["reasoning"]["levels"].as_array().unwrap().iter().any(|l| l == "high"));

    let (s, b) = call(&app, "POST", "/api/reasoning", Some(TOKEN), Some(json!({"key": "cli:think", "level": "high"}))).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(j(&b)["reasoning"]["level"], "high");
    let (_, b) = call(&app, "GET", "/api/models?key=cli%3Athink", Some(TOKEN), None).await;
    assert_eq!(j(&b)["reasoning"]["level"], "high");

    let (s, _) = call(&app, "POST", "/api/reasoning", Some(TOKEN), Some(json!({"key": "cli:think", "level": "bogus"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = call(&app, "POST", "/api/reasoning", Some(TOKEN), Some(json!({"key": "tg:1", "level": "high"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, b) = call(&app, "POST", "/api/reasoning", Some(TOKEN), Some(json!({"key": "cli:think", "level": "default"}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(j(&b)["reasoning"]["level"], "default");
}

#[tokio::test]
async fn restart_needs_an_installed_update_and_no_running_turn() {
    let (st, _dir) = test_state();
    let app = router(st.clone());
    for (m, uri) in [("GET", "/api/update"), ("POST", "/api/update"), ("POST", "/api/restart")] {
        assert_eq!(call(&app, m, uri, None, None).await.0, StatusCode::UNAUTHORIZED, "{m} {uri}");
    }
    let (s, _) = call(&app, "POST", "/api/restart", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "nothing to restart into");
    *st.installed.lock().unwrap() = Some(("9.9.9".into(), "/nowhere/hx".into()));
    let (_, b) = call(&app, "GET", "/api/state", Some(TOKEN), None).await;
    assert_eq!(j(&b)["installed"], "9.9.9", "a reloaded page still offers the restart");
    st.claim("cli:a", "t1", Cancel::new()).unwrap();
    let (s, _) = call(&app, "POST", "/api/restart", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::CONFLICT, "a running turn is not cut off");
    st.release("cli:a");
    let (s, _) = call(&app, "POST", "/api/restart", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::OK);
    st.restart.notified().await;
}

#[tokio::test]
async fn a_second_install_is_refused_while_one_runs() {
    let (st, _dir) = test_state();
    let app = router(st.clone());
    let _busy = st.updating.lock().await;
    let (s, b) = call(&app, "POST", "/api/update", Some(TOKEN), None).await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
}

#[test]
fn resume_takes_only_what_the_old_process_writes() {
    let (port, token, mode) = super::parse_resume(&format!("7878 {TOKEN} ask")).unwrap();
    assert_eq!((port, token.as_str(), mode.label()), (7878, TOKEN, "ask"));
    for bad in ["", "7878", "7878 short ask", "x 0123456789abcdef0123456789abcdef ask", "7878 0123456789abcdef0123456789abcdef root"] {
        assert!(super::parse_resume(bad).is_none(), "{bad}");
    }
}

#[test]
fn every_theme_and_font_on_offer_exists() {
    let (css, js, html) = (super::assets::APP_CSS, super::assets::APP_JS, super::assets::INDEX_HTML);
    for (kind, names) in [
        ("color", ["cobalt", "chlorophyll", "gel", "strands", "steel"]),
        ("font", ["atkinson", "spline", "chivo", "redhat", "geist"]),
    ] {
        for n in names {
            assert!(css.contains(&format!("[data-{kind}={n}]")), "css lacks {n}");
            assert!(js.contains(&format!("\"{n}\"")), "js lacks {n}");
            assert!(html.contains(&format!("name=\"{kind}\" value=\"{n}\"")), "the dialog lacks {n}");
        }
    }
    let mut faces = 0;
    for part in css.split("url(\"/fonts/").skip(1) {
        let name = part.split('?').next().unwrap();
        assert!(super::assets::font(name).is_some_and(|b| b.starts_with(b"wOF2")), "{name} is served");
        faces += 1;
    }
    assert_eq!(faces, 11);
}
