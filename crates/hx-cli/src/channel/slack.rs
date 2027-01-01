use super::ChannelKit;
use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const SLACK_API: &str = "https://slack.com/api";

pub async fn run(
    kit: Arc<ChannelKit>,
    app_token: String,
    bot_token: String,
    allow_users: Vec<String>,
    require_mention: bool,
    model: Option<String>,
    max_image_bytes: usize,
) -> Result<()> {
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
        match connect_once(&kit, &client, &app_token, &bot_token, &bot_user_id, bot_name, &allow_users, require_mention, model.clone(), max_image_bytes).await {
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
    max_image_bytes: usize,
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
            tracing::info!("slack: hello url_timeout={}s", v["url_timeout"].as_u64().unwrap_or(0));
            continue;
        }
        if kind == "disconnect" {
            tracing::info!("slack: server requested reconnect");
            return Ok(());
        }
        if !event_envelope(kind) {
            tracing::debug!("slack: envelope kind={kind} envelope_id={}", v["envelope_id"].as_str().unwrap_or("-"));
            continue;
        }
        let event_dbg = v["payload"]["event"].clone();
        tracing::debug!(
            "slack: event type={} user={} channel={} subtype={:?} bot_id={:?}",
            event_dbg["type"].as_str().unwrap_or("?"),
            event_dbg["user"].as_str().unwrap_or("-"),
            event_dbg["channel"].as_str().unwrap_or("-"),
            event_dbg.get("subtype"),
            event_dbg.get("bot_id")
        );
        let envelope_id = v["envelope_id"].as_str().unwrap_or("").to_string();
        // ack immediately
        if let Err(e) = sender.send(tokio_tungstenite::tungstenite::Message::text(json!({"envelope_id": envelope_id}).to_string())).await {
            tracing::warn!("slack: ack failed: {e}");
        }
        let event = &v["payload"]["event"];
        if event["type"].as_str().unwrap_or("") != "message" {
            continue;
        }
        let event_id = v["payload"]["event_id"]
            .as_str()
            .or_else(|| event["event_id"].as_str())
            .unwrap_or("")
            .to_string();
        if !event_id.is_empty() {
            if !seen.insert(event_id) {
                continue;
            }
            if seen.len() > 2000 {
                seen.clear();
            }
        }
        if event.get("bot_id").is_some() || event.get("subtype").is_some() {
            tracing::debug!("slack: skip bot/subtype message");
            continue;
        }
        // A message may have no text but carry a file upload (an image).
        let text = event["text"].as_str().map(str::to_string).unwrap_or_default();
        let user = event["user"].as_str().unwrap_or("").to_string();
        if !allow_users.is_empty() && !allow_users.iter().any(|u| u == &user) {
            tracing::debug!("slack: skip user {user} (not in allowlist of {})", allow_users.len());
            continue;
        }
        let channel = event["channel"].as_str().unwrap_or("");
        let is_dm = channel.starts_with('D');
        let mut clean = text.clone();
        let needs_mention = !is_dm && require_mention;
        if needs_mention {
            let mention = format!("<@{bot_user_id}>");
            let mention_named = format!("<@{bot_user_id}|");
            if !clean.contains(&mention) && !clean.contains(&mention_named) {
                tracing::debug!("slack: skip channel message without mention");
                continue;
            }
        }
        if !is_dm {
            clean = strip_mention(&clean, bot_user_id);
        }
        if clean.trim().is_empty() {
            continue;
        }
        let msg_ts = event["ts"].as_str().unwrap_or("");
        let thread_ts = event["thread_ts"]
            .as_str()
            .filter(|t| !t.is_empty())
            .or(if msg_ts.is_empty() { None } else { Some(msg_ts) })
            .map(str::to_string);
        let key = session_key(channel, is_dm, thread_ts.as_deref());

        tracing::info!("slack: message from {user} on {channel} ({bot_name})");
        let kit = kit.clone();
        let client = client.clone();
        let bot_token = bot_token.to_string();
        let channel = channel.to_string();
        // Download attached image files (Slack uploads carry a private url).
        let mut images: Vec<crate::model::Part> = Vec::new();
        if let Some(files) = event["files"].as_array() {
            for f in files {
                let mime = f["mimetype"].as_str().unwrap_or("");
                if !mime.starts_with("image/") {
                    continue;
                }
                let url = f["url_private"].as_str().unwrap_or("");
                if url.is_empty() {
                    continue;
                }
                match download_slack_image(&client, &bot_token, url, max_image_bytes).await {
                    Ok(part) => images.push(part),
                    Err(e) => tracing::warn!("slack: image download failed: {e:#}"),
                }
            }
        }
        if images.is_empty() && clean.trim().is_empty() {
            continue;
        }
        let mut clean = clean;
        if images.len() == 1 && clean.trim().is_empty() {
            clean = "Describe this image and act on what it shows.".into();
        }

        let thread = thread_ts.clone();
        let model = model.clone();
        let clean = clean.to_string();
        tokio::spawn(async move {
            let chunks = kit.handle_with_images(&key, model.as_deref(), &clean, images).await;
            for chunk in super::format::balance_fences(chunks) {
                let text = super::format::slack_mrkdwn(&chunk);
                if let Err(e) = send_slack_message(&client, &bot_token, &channel, &text, thread.as_deref()).await {
                    tracing::warn!("slack: {e:#}");
                }
            }
        });
    }
    Ok(())
}

/// Socket Mode delivers event callbacks as `events_api` envelopes; `events` is
/// accepted too so older/alternate servers keep working.
fn event_envelope(kind: &str) -> bool {
    kind == "events_api" || kind == "events"
}

/// Channel threads use a session per thread root; top-level channel messages start
/// a new thread session keyed by their own `ts` so the reply and follow-ups share it.
fn session_key(channel: &str, is_dm: bool, thread_ts: Option<&str>) -> String {
    if is_dm || thread_ts.is_none() {
        format!("slack:{channel}")
    } else {
        format!("slack:{channel}:{}", thread_ts.unwrap())
    }
}

/// Remove `<@BOT>` / `<@BOT|name>` mentions of this bot from message text.
fn strip_mention(text: &str, bot_user_id: &str) -> String {
    if bot_user_id.is_empty() {
        return text.trim().to_string();
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("<@") {
        let candidate = &rest[i + 2..];
        if let Some(after) = candidate.strip_prefix(bot_user_id) {
            if let Some(after) = after.strip_prefix('>') {
                out.push_str(&rest[..i]);
                rest = after;
                continue;
            }
            if let Some(after) = after.strip_prefix('|') {
                if let Some(end) = after.find('>') {
                    out.push_str(&rest[..i]);
                    rest = &after[end + 1..];
                    continue;
                }
            }
        }
        out.push_str(&rest[..i + 2]);
        rest = &rest[i + 2..];
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Download a Slack file upload and turn it into an image part.
async fn download_slack_image(
    client: &reqwest::Client,
    bot_token: &str,
    url: &str,
    max_bytes: usize,
) -> Result<crate::model::Part> {
    let resp = client.get(url).bearer_auth(bot_token).send().await?;
    if !resp.status().is_success() {
        return Err(anyhow!("file download failed with {}", resp.status()));
    }
    if let Some(len) = resp.content_length() {
        if len as usize > max_bytes {
            return Err(anyhow!("image is {len} bytes, over the {max_bytes} byte limit"));
        }
    }
    let bytes = resp.bytes().await?;
    if bytes.len() > max_bytes {
        return Err(anyhow!("image is {} bytes, over the {max_bytes} byte limit", bytes.len()));
    }
    crate::image::from_bytes(&bytes, max_bytes)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_envelope_accepts_socket_mode_event_kinds() {
        assert!(event_envelope("events_api"));
        assert!(event_envelope("events"));
        assert!(!event_envelope("hello"));
        assert!(!event_envelope("disconnect"));
        assert!(!event_envelope(""));
    }

    #[test]
    fn top_level_message_and_thread_reply_share_session_key() {
        assert_eq!(session_key("C1", false, Some("100.1")), "slack:C1:100.1");
        assert_eq!(session_key("C1", false, Some("100.1")), "slack:C1:100.1");
        assert_eq!(session_key("D1", true, Some("100.1")), "slack:D1");
    }

    #[test]
    fn strip_mention_removes_bot_mention_variants() {
        assert_eq!(strip_mention("<@U1> hello", "U1"), "hello");
        assert_eq!(strip_mention("<@U1|hx> hi <@U2>", "U1"), "hi <@U2>");
        assert_eq!(strip_mention("no mention", "U1"), "no mention");
    }
}
