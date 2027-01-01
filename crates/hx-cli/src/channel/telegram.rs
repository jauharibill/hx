use super::commands::{self, Parsed, Press, Reply};
use super::ChannelKit;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const TELEGRAM: &str = "https://api.telegram.org";

/// One bot on the Bot API. Every error it returns has the token removed.
#[derive(Clone)]
struct Bot {
    client: reqwest::Client,
    api: String,
    token: String,
}

impl Bot {
    async fn call(&self, method: &str, body: Value) -> Result<Value> {
        let url = format!("{}/bot{}/{method}", self.api, self.token);
        let res: reqwest::Result<Value> = async { self.client.post(url).json(&body).send().await?.json().await }.await;
        let mut v = res.map_err(|e| anyhow!("{method}: {}", scrub(&e.to_string(), &self.token)))?;
        if !v["ok"].as_bool().unwrap_or(false) {
            let why = v["description"].as_str().unwrap_or("unknown");
            return Err(anyhow!("{method}: {}", scrub(why, &self.token)));
        }
        Ok(v["result"].take())
    }

    /// Publish the slash commands as the bot's menu. Replaces the previous one.
    async fn register_menu(&self) -> Result<()> {
        let list: Vec<Value> =
            commands::menu().iter().map(|(name, desc)| json!({"command": name, "description": desc})).collect();
        self.call("setMyCommands", json!({ "commands": list })).await.map(|_| ())
    }

    /// Not awaited: a slow request here would let a later message of the same
    /// chat overtake this one on the way to the chat lock.
    fn typing(&self, chat_id: i64) {
        let bot = self.clone();
        tokio::spawn(async move {
            let _ = bot.call("sendChatAction", json!({"chat_id": chat_id, "action": "typing"})).await;
        });
    }

    async fn send(&self, chat_id: i64, text: &str, buttons: &[Vec<(String, String)>]) -> Result<()> {
        let mut body = json!({"chat_id": chat_id, "text": text, "disable_web_page_preview": true});
        if !buttons.is_empty() {
            body["reply_markup"] = keyboard(buttons);
        }
        self.call("sendMessage", body).await.map(|_| ())
    }

    async fn send_reply(&self, chat_id: i64, reply: &Reply) {
        let chunks = commands::chunks(reply);
        for (i, chunk) in chunks.iter().enumerate() {
            let buttons: &[_] = if i + 1 == chunks.len() { &reply.buttons } else { &[] };
            if let Err(e) = self.send(chat_id, chunk, buttons).await {
                tracing::warn!("telegram: {e:#}");
                break;
            }
        }
    }

    /// Send model output: Markdown rendered as Telegram HTML. If Telegram
    /// rejects the markup (or the rendered text is too long), the chunk is
    /// sent again as plain text so the reply is never lost.
    async fn send_formatted(&self, chat_id: i64, md: &str) -> Result<()> {
        let html = super::format::telegram_html(md);
        if html.chars().count() <= 4096 {
            let body = json!({
                "chat_id": chat_id,
                "text": html,
                "parse_mode": "HTML",
                "disable_web_page_preview": true,
            });
            match self.call("sendMessage", body).await {
                Ok(_) => return Ok(()),
                Err(e) => tracing::warn!("telegram: formatted send failed, sending plain: {e:#}"),
            }
        }
        self.send(chat_id, md, &[]).await
    }

    async fn send_chunks(&self, chat_id: i64, chunks: Vec<String>) {
        for chunk in super::format::balance_fences(chunks) {
            if let Err(e) = self.send_formatted(chat_id, &chunk).await {
                tracing::warn!("telegram: {e:#}");
                break;
            }
        }
    }
}

fn keyboard(buttons: &[Vec<(String, String)>]) -> Value {
    let rows: Vec<Vec<Value>> = buttons
        .iter()
        .map(|row| row.iter().map(|(label, data)| json!({"text": label, "callback_data": data})).collect())
        .collect();
    json!({ "inline_keyboard": rows })
}

/// Register the bot's command menu (used by `hx setup telegram`).
pub async fn register_menu(client: &reqwest::Client, token: &str) -> Result<()> {
    Bot { client: client.clone(), api: TELEGRAM.into(), token: token.into() }.register_menu().await
}

pub async fn run(
    kit: Arc<ChannelKit>,
    token: String,
    allow_users: Vec<i64>,
    model: Option<String>,
    max_image_bytes: usize,
) -> Result<()> {
    run_at(TELEGRAM, kit, token, allow_users, model, max_image_bytes).await
}

async fn run_at(
    api: &str,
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
    let bot = Bot { client, api: api.into(), token };
    let mut me: Option<String> = None;
    let mut offset: i64 = 0;
    tracing::info!("telegram: polling started");

    loop {
        // Retried until it works: the service often starts before the network.
        if me.is_none() {
            match bot.call("getMe", json!({})).await {
                Ok(v) => {
                    me = Some(v["username"].as_str().unwrap_or_default().to_string());
                    if let Err(e) = bot.register_menu().await {
                        tracing::warn!("telegram: command menu not registered: {e:#}");
                    }
                }
                Err(e) => tracing::warn!("telegram: {e:#}"),
            }
        }
        let poll = json!({"timeout": 30, "offset": offset, "allowed_updates": ["message", "callback_query"]});
        let updates = match bot.call("getUpdates", poll).await {
            Ok(v) => v.as_array().cloned().unwrap_or_default(),
            Err(e) => {
                tracing::warn!("telegram: {e:#}");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };
        for upd in updates {
            offset = upd["update_id"].as_i64().unwrap_or(0) + 1;
            // For a button press the sender is on the query itself; the message
            // under it was sent by the bot.
            let query = upd.get("callback_query");
            let Some(event) = query.or_else(|| upd.get("message")) else { continue };
            let from = &event["from"];
            if from["is_bot"].as_bool().unwrap_or(false) {
                continue;
            }
            let user_id = from["id"].as_i64().unwrap_or(0);
            if !allow_users.is_empty() && !allow_users.contains(&user_id) {
                tracing::info!("telegram: ignoring user {user_id} (not allowlisted)");
                continue;
            }
            let msg = if query.is_some() { &event["message"] } else { event };
            let Some(chat_id) = msg["chat"]["id"].as_i64() else { continue };
            let (kit, bot, model) = (kit.clone(), bot.clone(), model.clone());

            if query.is_some() {
                let event = event.clone();
                tokio::spawn(async move { on_press(&kit, &bot, model.as_deref(), chat_id, &event).await });
                continue;
            }

            // A message may carry text, a photo, an image document, or a caption
            // next to either of them.
            let mut text = msg["text"].as_str().or(msg["caption"].as_str()).unwrap_or_default().to_string();
            let chat = format!("tg:{chat_id}");

            let photo = photo_file_id(msg);
            if photo.is_none() {
                match commands::parse(&text, me.as_deref().filter(|m| !m.is_empty())) {
                    Parsed::Text => {}
                    Parsed::NotOurs => continue,
                    Parsed::Command { name, arg } => {
                        let arg = arg.to_string();
                        tokio::spawn(async move {
                            if kit.must_wait(&chat, &name, &arg) {
                                let wait = format!("/{name} runs when the current turn is done");
                                let bot = bot.clone();
                                tokio::spawn(async move { bot.send_chunks(chat_id, vec![wait]).await });
                            } else {
                                bot.typing(chat_id);
                            }
                            let reply = kit.command(&chat, model.as_deref(), &name, &arg).await;
                            bot.send_reply(chat_id, &reply).await;
                        });
                        continue;
                    }
                }
            }

            // Download any attached image (photo or image document).
            let mut images: Vec<crate::model::Part> = Vec::new();
            if let Some(file_id) = photo {
                match download_image(&bot, &file_id, max_image_bytes).await {
                    Ok(part) => images.push(part),
                    Err(e) => {
                        tracing::warn!("telegram: image download failed: {}", scrub(&format!("{e:#}"), &bot.token));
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

            tokio::spawn(async move {
                bot.typing(chat_id);
                let chunks = kit.chat_turn(&chat, model.as_deref(), &text, images).await;
                bot.send_chunks(chat_id, chunks).await;
            });
        }
    }
}

/// A tap on an inline button: replace the menu with the outcome.
async fn on_press(kit: &ChannelKit, bot: &Bot, model: Option<&str>, chat_id: i64, query: &Value) {
    // Answered first: Telegram drops the query when a running turn delays it.
    if let Err(e) = bot.call("answerCallbackQuery", json!({"callback_query_id": query["id"]})).await {
        tracing::warn!("telegram: {e:#}");
    }
    let chat = format!("tg:{chat_id}");
    let press = kit.press(&chat, model, query["data"].as_str().unwrap_or_default()).await;
    let (reply, prompt) = match press {
        Press::Edit(reply) => (reply, None),
        Press::Turn { note, prompt } => (Reply { text: note, ..Default::default() }, Some(prompt)),
        Press::Expired => {
            let text = "this menu has expired, send the command again".into();
            (Reply { text, ..Default::default() }, None)
        }
    };
    let edit = json!({
        "chat_id": chat_id,
        "message_id": query["message"]["message_id"],
        "text": reply.text,
        "reply_markup": keyboard(&reply.buttons),
    });
    match bot.call("editMessageText", edit).await {
        Ok(_) => {}
        // The same page tapped twice.
        Err(e) if e.to_string().contains("not modified") => {}
        Err(e) => {
            tracing::warn!("telegram: {e:#}");
            bot.send_reply(chat_id, &reply).await;
        }
    }
    if let Some(prompt) = prompt {
        bot.typing(chat_id);
        let chunks = kit.chat_turn(&chat, model, &prompt, Vec::new()).await;
        bot.send_chunks(chat_id, chunks).await;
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
async fn download_image(bot: &Bot, file_id: &str, max_bytes: usize) -> Result<crate::model::Part> {
    let file = bot.call("getFile", json!({"file_id": file_id})).await?;
    let path = file["file_path"].as_str().ok_or_else(|| anyhow!("getFile returned no file_path"))?;
    let url = format!("{}/file/bot{}/{path}", bot.api, bot.token);
    let resp = bot.client.get(url).send().await?;
    if !resp.status().is_success() {
        return Err(anyhow!("file download failed with {}", resp.status()));
    }
    let bytes = resp.bytes().await?;
    if bytes.len() > max_bytes {
        return Err(anyhow!("image is {} bytes, over the {} byte limit", bytes.len(), max_bytes));
    }
    crate::image::from_bytes(&bytes, max_bytes)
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

    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Local stand-in for the Bot API and an OpenAI-compatible provider.
    #[derive(Default)]
    struct Mock {
        updates: Mutex<Vec<Value>>,
        calls: Mutex<Vec<(String, Value)>>,
        /// While set, model answers are held back.
        hold: std::sync::atomic::AtomicBool,
    }

    impl Mock {
        async fn answer(&self, path: &str, body: Value) -> String {
            let method = path.rsplit('/').next().unwrap().to_string();
            if method != "getUpdates" {
                self.calls.lock().unwrap().push((method.clone(), body.clone()));
            }
            match method.as_str() {
                "getUpdates" => {
                    let from = body["offset"].as_i64().unwrap();
                    let all = self.updates.lock().unwrap().clone();
                    let new: Vec<_> = all.into_iter().filter(|u| u["update_id"].as_i64().unwrap() >= from).collect();
                    if new.is_empty() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    json!({"ok": true, "result": new}).to_string()
                }
                "getMe" => json!({"ok": true, "result": {"username": "helix_bot"}}).to_string(),
                "models" => {
                    let ids: Vec<_> = (0..20).map(|i| json!({"id": format!("model-{i:02}")})).collect();
                    json!({ "data": ids }).to_string()
                }
                "completions" => {
                    while self.hold.load(std::sync::atomic::Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    let d = json!({"choices": [{"index": 0, "delta": {"content": "pong"}, "finish_reason": "stop"}]});
                    format!("data: {d}\n\ndata: [DONE]\n\n")
                }
                _ => json!({"ok": true, "result": {}}).to_string(),
            }
        }

        async fn serve(self: Arc<Self>) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let mock = self.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 8192];
                        let (head, body) = loop {
                            let n = sock.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                            let head = String::from_utf8_lossy(&buf[..at]).to_ascii_lowercase();
                            let len = head.lines().find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok());
                            if buf.len() >= at + 4 + len.unwrap_or(0) {
                                let path = String::from_utf8_lossy(&buf[..at]).split(' ').nth(1).unwrap().to_string();
                                break (path, serde_json::from_slice(&buf[at + 4..]).unwrap_or(Value::Null));
                            }
                        };
                        let kind = if head.ends_with("completions") { "text/event-stream" } else { "application/json" };
                        let out = mock.answer(&head, body).await;
                        let res = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}",
                            out.len()
                        );
                        let _ = sock.write_all(res.as_bytes()).await;
                    });
                }
            });
            format!("http://{addr}")
        }

        fn push(&self, mut update: Value) {
            let mut all = self.updates.lock().unwrap();
            update["update_id"] = json!(all.len() as i64 + 1);
            all.push(update);
        }

        fn say(&self, chat: i64, user: i64, text: &str) {
            self.push(json!({"message": {"from": {"id": user}, "chat": {"id": chat}, "text": text}}));
        }

        fn tap(&self, chat: i64, user: i64, data: &str) {
            self.push(json!({"callback_query": {
                "id": "q", "from": {"id": user}, "data": data,
                "message": {"message_id": 9, "from": {"id": 1, "is_bot": true}, "chat": {"id": chat}}
            }}));
        }

        fn count(&self, method: &str) -> usize {
            self.calls.lock().unwrap().iter().filter(|c| c.0 == method).count()
        }

        /// The `n`th (from 0) call of a method, waiting for it to arrive.
        async fn nth(&self, method: &str, n: usize) -> Value {
            for _ in 0..1000 {
                if let Some(c) = self.calls.lock().unwrap().iter().filter(|c| c.0 == method).nth(n) {
                    return c.1.clone();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("no call #{n} of {method}: {:?}", self.calls.lock().unwrap());
        }
    }

    async fn start(allow: Vec<i64>) -> (Arc<Mock>, Arc<ChannelKit>) {
        let dir = std::env::temp_dir().join(format!("hx-tg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // One settings file for the test process: never the user's own.
        static SETTINGS: std::sync::Once = std::sync::Once::new();
        SETTINGS.call_once(|| std::env::set_var("HX_SESSION_SETTINGS", dir.join("settings.json")));
        let mock = Arc::new(Mock::default());
        let api = mock.clone().serve().await;
        let mut cfg: crate::config::Config = toml::from_str(crate::config::DEFAULT_CONFIG).unwrap();
        cfg.model.provider = "openai_compat".into();
        cfg.model.base_url = format!("{api}/v1");
        cfg.model.model = "base-model".into();
        cfg.model.api_key = "k".into();
        cfg.limits.auto_title = false;
        cfg.skills.enabled = false;
        cfg.agents.enabled = false;
        cfg.mcp.servers.clear();
        let store = crate::session::Store::open(&dir.join("state.db")).unwrap();
        let kit = Arc::new(ChannelKit::new(crate::engine::Engine::new(cfg, store, Some(dir), false)));
        let k = kit.clone();
        tokio::spawn(async move { run_at(&api, k, "123:SECRET".into(), allow, None, 1000).await });
        (mock, kit)
    }

    fn text(v: &Value) -> &str {
        v["text"].as_str().unwrap()
    }

    fn button(v: &Value, label: &str) -> String {
        let rows = v["reply_markup"]["inline_keyboard"].as_array().unwrap();
        rows.iter()
            .flat_map(|r| r.as_array().unwrap())
            .find(|b| b["text"].as_str().unwrap().contains(label))
            .unwrap_or_else(|| panic!("no button {label} in {v}"))["callback_data"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn registers_the_menu_and_keeps_commands_away_from_the_model() {
        let (mock, _) = start(vec![7]).await;
        let menu = mock.nth("setMyCommands", 0).await;
        let names: Vec<_> = menu["commands"].as_array().unwrap().iter().map(|c| c["command"].as_str().unwrap()).collect();
        assert!(names.contains(&"models") && names.contains(&"help"));
        assert!(!names.contains(&"connect") && !names.contains(&"permissions"));

        mock.say(101, 7, "/status@helix_bot");
        assert!(text(&mock.nth("sendMessage", 0).await).contains("model    : base-model"));
        mock.say(101, 7, "/connect sk-very-secret");
        assert!(text(&mock.nth("sendMessage", 1).await).contains("only in `hx chat`"));
        mock.say(101, 7, "/status@other_bot");
        mock.say(101, 99, "/status");
        assert_eq!(mock.count("completions"), 0);

        // A path is not a command.
        mock.say(101, 7, "/Users/bill/x fix this");
        assert!(text(&mock.nth("sendMessage", 2).await).starts_with("pong"));
        assert_eq!(mock.count("completions"), 1);
        assert_eq!(mock.count("sendMessage"), 3, "other bots and strangers get no answer");
    }

    #[tokio::test]
    async fn model_picker_pages_applies_once_and_checks_who_taps() {
        let (mock, _) = start(vec![7]).await;
        mock.say(102, 7, "/models");
        let menu = mock.nth("sendMessage", 0).await;
        let next = button(&menu, "next");
        assert!(next.len() <= 64);
        mock.tap(102, 99, &next);
        mock.tap(102, 7, &next);
        let page = mock.nth("editMessageText", 0).await;
        assert!(text(&page).contains("page 2 of 3"));
        assert_eq!(mock.count("answerCallbackQuery"), 1, "a stranger's tap is ignored");

        let pick = button(&page, "model-09");
        mock.tap(103, 7, &pick);
        assert!(text(&mock.nth("editMessageText", 1).await).contains("expired"), "another chat's button");
        mock.tap(102, 7, &pick);
        assert!(text(&mock.nth("editMessageText", 2).await).contains("model → model-09"));
        mock.tap(102, 7, &pick);
        assert!(text(&mock.nth("editMessageText", 3).await).contains("expired"));

        mock.say(102, 7, "hi");
        assert_eq!(mock.nth("completions", 0).await["model"], "model-09");
        mock.say(103, 7, "hi");
        assert_eq!(mock.nth("completions", 1).await["model"], "base-model", "other chats keep theirs");
    }

    #[tokio::test]
    async fn sessions_switch_and_stay_inside_their_chat() {
        let (mock, kit) = start(vec![]).await;
        mock.say(1040, 7, "neighbour");
        mock.nth("sendMessage", 0).await;
        mock.say(104, 7, "first");
        mock.nth("sendMessage", 1).await;
        mock.say(104, 7, "/new work");
        assert!(text(&mock.nth("sendMessage", 2).await).contains("new session work"));
        mock.say(104, 7, "second");
        mock.nth("sendMessage", 3).await;
        let sent = mock.nth("completions", 2).await["messages"].to_string();
        assert!(sent.contains("second") && !sent.contains("first"), "a new session starts empty");

        mock.say(104, 7, "/sessions");
        let list = mock.nth("sendMessage", 4).await;
        assert!(!list.to_string().contains("neighbour"));
        mock.tap(104, 7, &button(&list, "main"));
        assert!(text(&mock.nth("editMessageText", 0).await).contains("session → main"));
        mock.say(104, 7, "/history");
        assert!(text(&mock.nth("sendMessage", 5).await).contains("> first"));

        // Clearing asks first.
        mock.say(104, 7, "/clear");
        let ask = mock.nth("sendMessage", 6).await;
        let rows = |k: &'static str| {
            let kit = kit.clone();
            async move { kit.engine.read().await.store.lock().await.find(k).unwrap().map(|r| r.messages) }
        };
        assert_eq!(rows("tg:104").await, Some(2));
        mock.tap(104, 7, &button(&ask, "Clear"));
        mock.nth("editMessageText", 1).await;
        assert_eq!(rows("tg:104").await, Some(0));
        assert_eq!(rows("tg:104:work").await, Some(2));
    }

    #[tokio::test]
    async fn main_always_means_the_first_session() {
        let (mock, kit) = start(vec![]).await;
        mock.say(107, 7, "first");
        mock.nth("sendMessage", 0).await;
        for (i, cmd) in ["/new main", "/new work", "/session rename main"].iter().enumerate() {
            let reply = kit.command("tg:107", None, cmd[1..].split(' ').next().unwrap(), cmd.split_once(' ').unwrap().1).await;
            assert_eq!(reply.text.contains("already exists"), i != 1, "{cmd}: {}", reply.text);
        }
        assert!(!kit.engine.read().await.store.lock().await.exists("tg:107:main").unwrap());
    }

    #[tokio::test]
    async fn status_answers_during_a_turn_and_changes_wait_for_it() {
        let (mock, _) = start(vec![]).await;
        mock.hold.store(true, std::sync::atomic::Ordering::SeqCst);
        mock.say(105, 7, "long job");
        mock.nth("completions", 0).await;
        mock.say(105, 7, "/status");
        assert!(text(&mock.nth("sendMessage", 0).await).contains("session  : tg:105"));
        mock.say(105, 7, "/new later");
        assert!(text(&mock.nth("sendMessage", 1).await).contains("runs when the current turn is done"));
        mock.hold.store(false, std::sync::atomic::Ordering::SeqCst);
        let rest = [mock.nth("sendMessage", 2).await, mock.nth("sendMessage", 3).await];
        assert!(rest.iter().any(|m| text(m).starts_with("pong")));
        assert!(rest.iter().any(|m| text(m).contains("new session later")));
    }

    #[tokio::test]
    async fn request_errors_do_not_carry_the_token() {
        let bot = Bot { client: reqwest::Client::new(), api: "http://127.0.0.1:1".into(), token: "123:SECRET".into() };
        let e = format!("{:#}", bot.register_menu().await.unwrap_err());
        assert!(e.contains("setMyCommands") && !e.contains("SECRET"), "{e}");
    }

    /// Every menu entry has a handler, and Telegram accepts its name and text.
    #[tokio::test]
    async fn every_menu_command_is_valid_and_handled() {
        let (_, kit) = start(vec![]).await;
        for (name, desc) in commands::menu() {
            assert!(name.len() <= 32 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'));
            assert!((1..=256).contains(&desc.chars().count()));
            let reply = kit.command("tg:106", None, name, "").await;
            assert!(!reply.text.contains("no chat handler"), "/{name}: {}", reply.text);
        }
    }
}
