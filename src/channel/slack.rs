use super::ChannelKit;
use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const SLACK_API: &str = "https://slack.com/api";

pub async fn run(kit: Arc<ChannelKit>, app_token: String, bot_token: String, allow_users: Vec<String>, require_mention: bool, model: Option<String>) -> Result<()> {
    if app_token.is_empty() || bot_token.is_empty() {
        return Err(anyhow!("slack app/bot tokens are empty"));
    }
    let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?;

    // Bot identity (for mention stripping).
    let bot = client
        .get(format!("{SLACK_API}/auth.test"))
        .bearer_auth(&bot_token)
        .send()
        .await?
        .json::<Value>()
        .await;
    let bot = match bot {
        Ok(v) if v["ok"].as_bool().unwrap_or(false) => v,
        _ => return Err(anyhow!("slack auth.test failed (check bot token)")),
    };
    let bot_user_id = bot["user_id"].as_str().unwrap_or("").to_string();
    let bot_name = bot["user"].as_str().unwrap_or("bot");

    let mut backoff = 1;
    loop {
        match connect_once(&kit, &client, &app_token, &bot_token, &bot_user_id, bot_name, &allow_users, require_mention, model.clone()).await {
            Ok(()) => backoff = 1,
            Err(e) => {
                tracing::warn!("slack: connection error: {e:#}");
            }
        }
        tracing::info!("slack: reconnecting in {backoff}s");
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

async fn connect_once(
    kit: &Arc<ChannelKit>,
    client: &reqwest::Client,
    app_token: &str,
    bot_token: &str,
    bot_user_id: &str,
    bot_name: &str,
    allow_users: &[String],
    require_mention: bool,
    model: Option<String>,
) -> Result<()> {
    let open = client
        .post(format!("{SLACK_API}/apps.connections.open"))
        .bearer_auth(app_token)
        .header("content-type", "application/x-www-form-urlencoded")
        .send()
        .await?;
    let open = open.json::<Value>().await?;
    if !open["ok"].as_bool().unwrap_or(false) {
        return Err(anyhow!("apps.connections.open failed: {}", open["error"].as_str().unwrap_or("unknown")));
    }
    let url = open["url"].as_str().ok_or_else(|| anyhow!("no socket url in response"))?.to_string();
    let ws = tokio_tungstenite::connect_async(url.as_str()).await?.0;
    tracing::info!("slack: socket mode connected");

    let mut seen: HashSet<String> = HashSet::new();
    let (mut sender, mut receiver) = ws.split();

    while let Some(frame) = receiver.next().await {
        let frame = match frame {
            Ok(f) => f,
            Err(e) => return Err(anyhow!("socket error: {e}")),
        };
        let text = match frame {
            tokio_tungstenite::tungstenite::Message::Text(t) => t,
            tokio_tungstenite::tungstenite::Message::Close(_) => return Ok(()),
            _ => continue,
        };
        let v: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let kind = v["type"].as_str().unwrap_or("");
        if kind == "hello" {
            tracing::debug!("slack: {}", v["url_timeout"].as_u64().unwrap_or(0));
            continue;
        }
        if kind == "disconnect" {
            tracing::info!("slack: server requested reconnect");
            return Ok(());
        }
        if kind != "events" {
            continue;
        }
        let envelope_id = v["envelope_id"].as_str().unwrap_or("").to_string();
        // ack immediately
        if let Err(e) = sender.send(tokio_tungstenite::tungstenite::Message::text(json!({"envelope_id": envelope_id}).to_string())).await {
            tracing::warn!("slack: ack failed: {e}");
        }
        let event = &v["payload"]["event"];
        if event["type"].as_str().unwrap_or("") != "message" {
            continue;
        }
        let event_id = event["event_id"].as_str().unwrap_or("").to_string();
        if !event_id.is_empty() {
            if !seen.insert(event_id) {
                continue;
            }
            if seen.len() > 2000 {
                seen.clear();
            }
        }
        if event.get("bot_id").is_some() || event.get("subtype").is_some() {
            continue;
        }
        let Some(text) = event["text"].as_str().map(str::to_string) else { continue };
        let user = event["user"].as_str().unwrap_or("").to_string();
        if !allow_users.is_empty() && !allow_users.iter().any(|u| u == &user) {
            continue;
        }
        let channel = event["channel"].as_str().unwrap_or("");
        let is_dm = channel.starts_with('D') || channel.starts_with("D");
        let mut clean = text.clone();
        let needs_mention = !is_dm && require_mention;
        if needs_mention {
            let mention = format!("<@{bot_user_id}>");
            if !clean.contains(&mention) {
                continue;
            }
            clean = clean.replace(&mention, "").trim().to_string();
        }
        let key = if is_dm {
            format!("slack:{channel}")
        } else if let Some(ts) = event["thread_ts"].as_str().filter(|t| !t.is_empty()) {
            format!("slack:{channel}:{ts}")
        } else {
            format!("slack:{channel}")
        };
        let thread_ts = event["thread_ts"].as_str().map(str::to_string).or_else(|| event["ts"].as_str().map(str::to_string));

        tracing::info!("slack: message from {user} on {channel} ({bot_name})");
        let kit = kit.clone();
        let client = client.clone();
        let bot_token = bot_token.to_string();
        let channel = channel.to_string();
        let thread = thread_ts.clone();
        let model = model.clone();
        let clean = clean.to_string();
        tokio::spawn(async move {
            let chunks = kit.handle(&key, model.as_deref(), &clean).await;
            for chunk in &chunks {
                let _ = send_slack_message(&client, &bot_token, &channel, chunk, thread.as_deref()).await;
            }
        });
    }
    Ok(())
}

async fn send_slack_message(client: &reqwest::Client, bot_token: &str, channel: &str, text: &str, thread_ts: Option<&str>) -> Result<()> {
    let mut body = json!({
        "channel": channel,
        "text": text,
        "mrkdwn": true
    });
    if let Some(ts) = thread_ts {
        body["thread_ts"] = json!(ts);
    }
    let resp = client
        .post(format!("{SLACK_API}/chat.postMessage"))
        .bearer_auth(bot_token)
        .json(&body)
        .send()
        .await?;
    let v: Value = resp.json().await?;
    if !v["ok"].as_bool().unwrap_or(false) {
        return Err(anyhow!("chat.postMessage failed: {}", v["error"].as_str().unwrap_or("unknown")));
    }
    Ok(())
}
