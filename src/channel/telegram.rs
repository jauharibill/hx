use super::ChannelKit;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const TELEGRAM: &str = "https://api.telegram.org";

pub async fn run(kit: Arc<ChannelKit>, token: String, allow_users: Vec<i64>, model: Option<String>) -> Result<()> {
    if token.is_empty() {
        return Err(anyhow!("telegram bot token is empty"));
    }
    let client = reqwest::Client::builder().timeout(Duration::from_secs(60)).build()?;
    let base = format!("{TELEGRAM}/bot{token}");
    let mut offset: i64 = 0;
    tracing::info!("telegram: polling started");

    loop {
        let resp = client
            .get(format!("{base}/getUpdates"))
            .query(&[("timeout", "30"), ("offset", &offset.to_string()), ("allowed_updates", "[\"message\"]")])
            .send()
            .await;
        let body: Value = match resp {
            Ok(r) => match r.json().await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("telegram: bad json: {e}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            },
            Err(e) => {
                tracing::warn!("telegram: getUpdates failed: {e}");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };
        if !body["ok"].as_bool().unwrap_or(false) {
            tracing::warn!("telegram: api error: {}", body["description"].as_str().unwrap_or("unknown"));
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        }
        let updates = body["result"].as_array().cloned().unwrap_or_default();
        for upd in updates {
            offset = upd["update_id"].as_i64().unwrap_or(0) + 1;
            let Some(msg) = upd.get("message") else { continue };
            let Some(text) = msg["text"].as_str().map(str::to_string) else { continue };
            let from = &msg["from"];
            if from["is_bot"].as_bool().unwrap_or(false) {
                continue;
            }
            let user_id = from["id"].as_i64().unwrap_or(0);
            if !allow_users.is_empty() && !allow_users.contains(&user_id) {
                tracing::info!("telegram: ignoring user {user_id} (not allowlisted)");
                continue;
            }
            let Some(chat_id) = msg["chat"]["id"].as_i64() else { continue };
            let key = format!("tg:{chat_id}");
            let kit = kit.clone();
            let client = client.clone();
            let base = base.clone();
            let model = model.clone();
            tokio::spawn(async move {
                let _ = typing(&client, &base, chat_id).await;
                let chunks = kit.handle(&key, model.as_deref(), &text).await;
                for chunk in chunks {
                    if let Err(e) = send_message(&client, &base, chat_id, &chunk).await {
                        tracing::warn!("telegram: send failed: {e:#}");
                        break;
                    }
                }
            });
        }
    }
}

async fn typing(client: &reqwest::Client, base: &str, chat_id: i64) -> Result<()> {
    client
        .post(format!("{base}/sendChatAction"))
        .json(&json!({"chat_id": chat_id, "action": "typing"}))
        .send()
        .await?;
    Ok(())
}

async fn send_message(client: &reqwest::Client, base: &str, chat_id: i64, text: &str) -> Result<()> {
    let resp = client
        .post(format!("{base}/sendMessage"))
        .json(&json!({
            "chat_id": chat_id,
            "text": text,
            "disable_web_page_preview": true
        }))
        .send()
        .await?;
    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow!("sendMessage failed: {}", super::super::provider::truncate(&body, 300)));
    }
    Ok(())
}
