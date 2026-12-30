use super::ChannelKit;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const TELEGRAM: &str = "https://api.telegram.org";

pub async fn run(
    kit: Arc<ChannelKit>,
    token: String,
    allow_users: Vec<i64>,
    model: Option<String>,
    max_image_bytes: usize,
) -> Result<()> {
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
                    tracing::warn!("telegram: bad json: {}", scrub(&e.to_string(), &token));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            },
            Err(e) => {
                tracing::warn!("telegram: getUpdates failed: {}", scrub(&e.to_string(), &token));
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };
        if !body["ok"].as_bool().unwrap_or(false) {
            tracing::warn!("telegram: api error: {}", scrub(body["description"].as_str().unwrap_or("unknown"), &token));
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        }
        let updates = body["result"].as_array().cloned().unwrap_or_default();
        for upd in updates {
            offset = upd["update_id"].as_i64().unwrap_or(0) + 1;
            let Some(msg) = upd.get("message") else { continue };
            // A message may carry text, a photo, an image document, or a caption
            // next to either of them.
            let text = msg["text"].as_str().map(str::to_string).unwrap_or_default();
            let caption = msg["caption"].as_str().map(str::to_string).unwrap_or_default();
            let mut text = if text.is_empty() { caption } else { text };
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

            // Download any attached image (photo or image document).
            let mut images: Vec<crate::model::Part> = Vec::new();
            if let Some(file_id) = photo_file_id(msg) {
                match download_image(&client, &base, &file_id, max_image_bytes).await {
                    Ok(part) => images.push(part),
                    Err(e) => {
                        tracing::warn!("telegram: image download failed: {}", scrub(&format!("{e:#}"), &token));
                        if text.is_empty() {
                            text = "(the attached image could not be downloaded)".into();
                        }
                    }
                }
            }
            if images.is_empty() && text.is_empty() {
                continue;
            }
            if text.is_empty() {
                text = "Describe this image and act on what it shows.".into();
            }

            let key = format!("tg:{chat_id}");
            let kit = kit.clone();
            let client = client.clone();
            let base = base.clone();
            let model = model.clone();
            let token = token.clone();
            tokio::spawn(async move {
                let _ = typing(&client, &base, chat_id).await;
                let chunks = kit.handle_with_images(&key, model.as_deref(), &text, images).await;
                for chunk in chunks {
                    if let Err(e) = send_message(&client, &base, chat_id, &chunk).await {
                        tracing::warn!("telegram: send failed: {}", scrub(&format!("{e:#}"), &token));
                        break;
                    }
                }
            });
        }
    }
}

/// Remove the bot secret from text bound for the log. Request errors carry the
/// full URL (`.../bot<secret>/getUpdates`), which would leak it.
fn scrub(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "<redacted>")
}

/// The telegram file id of an attached photo or image document.
fn photo_file_id(msg: &Value) -> Option<String> {
    // photo: the last size is the largest one telegram offers
    if let Some(photos) = msg["photo"].as_array() {
        if let Some(last) = photos.last() {
            if let Some(id) = last["file_id"].as_str() {
                return Some(id.to_string());
            }
        }
    }
    // document: only when it really is an image
    if let Some(doc) = msg.get("document") {
        let mime = doc["mime_type"].as_str().unwrap_or("");
        if mime.starts_with("image/") {
            if let Some(id) = doc["file_id"].as_str() {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// Resolve a telegram file id and download its bytes.
async fn download_image(
    client: &reqwest::Client,
    base: &str,
    file_id: &str,
    max_bytes: usize,
) -> Result<crate::model::Part> {
    let resp = client.get(format!("{base}/getFile")).query(&[("file_id", file_id)]).send().await?;
    let body: Value = resp.json().await?;
    if !body["ok"].as_bool().unwrap_or(false) {
        return Err(anyhow!("getFile failed: {}", body["description"].as_str().unwrap_or("unknown")));
    }
    let path = body["result"]["file_path"].as_str().ok_or_else(|| anyhow!("getFile returned no file_path"))?;
    // `base` is "<api>/bot<token>", so the token is the last path segment.
    let token = base.rsplit('/').next().unwrap_or("");
    let url = format!("{TELEGRAM}/file/bot{token}/{path}");
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        return Err(anyhow!("file download failed with {}", resp.status()));
    }
    let bytes = resp.bytes().await?;
    if bytes.len() > max_bytes {
        return Err(anyhow!("image is {} bytes, over the {} byte limit", bytes.len(), max_bytes));
    }
    crate::image::from_bytes(&bytes, max_bytes)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_removes_the_secret_from_urls() {
        let msg = "error sending request for url (https://api.telegram.org/bot123:ABCdef/getUpdates?timeout=30)";
        let out = scrub(msg, "123:ABCdef");
        assert!(!out.contains("ABCdef"));
        assert!(out.contains("/bot<redacted>/getUpdates"));
        assert_eq!(scrub("plain", ""), "plain");
    }

    #[test]
    fn photo_file_id_picks_the_largest_photo() {
        let msg = serde_json::json!({
            "photo": [
                {"file_id": "small", "file_size": 100},
                {"file_id": "big", "file_size": 900}
            ]
        });
        assert_eq!(photo_file_id(&msg).as_deref(), Some("big"));
    }

    #[test]
    fn photo_file_id_accepts_image_documents_only() {
        let img = serde_json::json!({"document": {"file_id": "doc1", "mime_type": "image/png"}});
        assert_eq!(photo_file_id(&img).as_deref(), Some("doc1"));

        let pdf = serde_json::json!({"document": {"file_id": "doc2", "mime_type": "application/pdf"}});
        assert_eq!(photo_file_id(&pdf), None);

        let none = serde_json::json!({});
        assert_eq!(photo_file_id(&none), None);
    }
}
