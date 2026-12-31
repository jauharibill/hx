//! Slash commands for messaging chats: the `remote` subset of
//! [`crate::tui::SLASH_COMMANDS`], with pickers as inline buttons.
//!
//! A chat (`tg:42`) owns the sessions `tg:42` and `tg:42:<name>` and sees no
//! others. Anything that changes the chat takes the chat's lock, so it waits
//! for a running turn; read-only commands answer right away.

use super::{chunk_text, render_turn, ChannelKit};
use crate::agent::AgentEvent;
use crate::config::{ResolvedModel, SessionSettings};
use crate::connect;
use crate::engine::Engine;
use crate::report;
use crate::session::{clip_chars, in_chat};
use crate::tui::SLASH_COMMANDS;
use anyhow::{bail, Result};
use std::collections::VecDeque;

const PAGE: usize = 8;
const MAX_PICKERS: usize = 100;
/// Longest text one command may send, about three messages.
const MAX_REPLY: usize = 12_000;

/// What to send back: text, plus rows of `(label, callback data)` buttons.
#[derive(Debug, Default)]
pub struct Reply {
    pub text: String,
    pub buttons: Vec<Vec<(String, String)>>,
}

impl Reply {
    fn text(s: impl Into<String>) -> Self {
        Reply { text: s.into(), buttons: Vec::new() }
    }
}

/// Result of a button press.
#[derive(Debug)]
pub enum Press {
    /// Replace the message that carried the buttons.
    Edit(Reply),
    /// Replace it, then run a turn with this prompt.
    Turn { note: String, prompt: String },
    /// The picker is gone (used, evicted, or from before a restart).
    Expired,
}

#[derive(Clone, Debug)]
enum Action {
    Model(SessionSettings),
    Reasoning(String),
    Switch(String),
    Skill { name: String, prompt: String },
    Clear(String),
    Delete(String),
    Cancel,
}

struct Picker {
    id: String,
    chat: String,
    title: String,
    items: Vec<(String, Action)>,
}

impl Picker {
    fn page(&self, page: usize) -> Reply {
        let pages = self.items.len().div_ceil(PAGE).max(1);
        let page = page.min(pages - 1);
        let mut buttons: Vec<Vec<(String, String)>> = self
            .items
            .iter()
            .enumerate()
            .skip(page * PAGE)
            .take(PAGE)
            .map(|(i, (label, _))| vec![(clip_chars(label, 60), format!("{}:{i}", self.id))])
            .collect();
        let mut text = self.title.clone();
        if pages > 1 {
            text.push_str(&format!("\npage {} of {pages}", page + 1));
            let mut nav = Vec::new();
            if page > 0 {
                nav.push(("‹ prev".to_string(), format!("{}:p{}", self.id, page - 1)));
            }
            if page + 1 < pages {
                nav.push(("next ›".to_string(), format!("{}:p{}", self.id, page + 1)));
            }
            buttons.push(nav);
        }
        Reply { text, buttons }
    }
}

/// Open pickers, oldest first. Buttons carry only an id and an index because
/// Telegram limits callback data to 64 bytes.
#[derive(Default)]
pub struct Pickers(std::sync::Mutex<VecDeque<Picker>>);

impl Pickers {
    fn open(&self, chat: &str, title: String, items: Vec<(String, Action)>) -> Reply {
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let picker = Picker { id, chat: chat.to_string(), title, items };
        let reply = picker.page(0);
        let mut open = self.0.lock().unwrap();
        if open.len() >= MAX_PICKERS {
            open.pop_front();
        }
        open.push_back(picker);
        reply
    }
}

/// A slash command as typed in a chat.
#[derive(Debug, PartialEq, Eq)]
pub enum Parsed<'a> {
    /// Ordinary text (including paths such as `/Users/me/x`): goes to the model.
    Text,
    /// `/cmd@another_bot`: not for us.
    NotOurs,
    Command { name: String, arg: &'a str },
}

/// `me` is this bot's username; until it is known every mention is accepted.
pub fn parse<'a>(text: &'a str, me: Option<&str>) -> Parsed<'a> {
    let Some(rest) = text.trim_start().strip_prefix('/') else { return Parsed::Text };
    let (head, arg) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let (name, bot) = head.split_once('@').map_or((head, None), |(n, b)| (n, Some(b)));
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Parsed::Text;
    }
    if let (Some(bot), Some(me)) = (bot, me) {
        if !bot.eq_ignore_ascii_case(me) {
            return Parsed::NotOurs;
        }
    }
    Parsed::Command { name: name.to_ascii_lowercase(), arg: arg.trim() }
}

/// Commands to register as the bot's menu: `(name, description)`.
pub fn menu() -> Vec<(&'static str, &'static str)> {
    SLASH_COMMANDS.iter().filter_map(|c| Some((c.name, c.remote_desc()?))).collect()
}

fn help() -> String {
    let mut out = String::from("Send a message to talk to Helix, or use a command:\n");
    for (name, desc) in menu() {
        out.push_str(&format!("\n/{name} - {desc}"));
    }
    out
}

fn session_key(chat: &str, name: &str) -> Result<String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join("-");
    if name.is_empty() || name.chars().count() > 40 || !name.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c)) {
        bail!("session names use letters, digits, `-`, `_` and `.`, up to 40 characters");
    }
    Ok(format!("{chat}:{name}"))
}

/// Short name of a session inside its chat; the first one is `main`.
fn short<'a>(chat: &str, key: &'a str) -> &'a str {
    key.strip_prefix(chat).and_then(|r| r.strip_prefix(':')).unwrap_or("main")
}

/// Key for a name typed by the user (`main` is the chat's first session).
fn named_key(chat: &str, name: &str) -> Result<String> {
    if name == "main" { Ok(chat.to_string()) } else { session_key(chat, name) }
}

/// The model a session uses: what `/models` or `/reasoning` left, else the
/// `serve --model` default. The stored permission is never applied: a chat
/// must not raise the one `hx serve` was started with.
pub(crate) fn session_model(engine: &Engine, key: &str, default: Option<&str>) -> Result<ResolvedModel> {
    let stored = crate::config::load_session_settings(key).filter(|s| !s.model.is_empty());
    let mut model = match stored {
        Some(s) => s.resolve(&engine.cfg)?,
        None => engine.cfg.resolve(default)?,
    };
    if engine.reasoning_override.is_some() {
        model.reasoning = engine.reasoning_override;
    }
    Ok(model)
}

/// Store the model choice, leaving the permission `hx chat` recorded alone.
pub(crate) fn save_model(key: &str, model: &ResolvedModel) -> Result<()> {
    let mode = crate::config::load_session_settings(key).map(|s| s.mode).unwrap_or_default();
    crate::config::save_session_settings(key, &SessionSettings::from_resolved(model, &mode))
}

fn cap(text: String) -> String {
    if text.chars().count() <= MAX_REPLY { text } else { clip_chars(&text, MAX_REPLY) }
}

impl ChannelKit {
    /// True when `name` has to wait for a turn that is running in this chat.
    pub fn must_wait(&self, chat: &str, name: &str, arg: &str) -> bool {
        let changes = match name {
            "new" | "compact" => true,
            "models" | "reasoning" | "session" | "title" => !arg.is_empty(),
            _ => false,
        };
        changes && self.locks.is_busy(chat)
    }

    /// Run a turn on the chat's active session and return the reply chunks.
    pub async fn chat_turn(
        &self,
        chat: &str,
        default_model: Option<&str>,
        text: &str,
        images: Vec<crate::model::Part>,
    ) -> Vec<String> {
        self.reload_if_changed().await;
        let _guard = self.locks.lock(chat).await;
        let engine = self.engine.read().await;
        let mut reply = String::new();
        let outcome = async {
            let key = engine.store.lock().await.active_key(chat)?;
            let model = session_model(&engine, &key, default_model)?;
            engine
                .turn_resolved(&key, &model, text, images, &mut |ev| {
                    if let AgentEvent::TextDelta(t) = ev {
                        reply.push_str(&t);
                    }
                })
                .await
        }
        .await;
        render_turn(&reply, outcome)
    }

    pub async fn command(&self, chat: &str, default_model: Option<&str>, name: &str, arg: &str) -> Reply {
        if matches!(name, "start" | "help") {
            return Reply::text(help());
        }
        match SLASH_COMMANDS.iter().find(|c| c.name == name) {
            None => return Reply::text(format!("unknown command /{name} (try /help)")),
            Some(c) if c.remote_desc().is_none() => {
                return Reply::text(format!("/{name} works only in `hx chat` on the computer"));
            }
            Some(_) => {}
        }
        self.reload_if_changed().await;
        let res = self.run_command(chat, default_model, name, arg).await;
        let mut reply = res.unwrap_or_else(|e| Reply::text(format!("/{name} failed: {e:#}")));
        reply.text = cap(reply.text);
        if reply.text.trim().is_empty() {
            reply.text = "(nothing to show)".into();
        }
        reply
    }

    async fn run_command(&self, chat: &str, default_model: Option<&str>, name: &str, arg: &str) -> Result<Reply> {
        let changes = matches!(name, "new" | "compact") || (!arg.is_empty() && name != "history");
        let _guard = if changes { Some(self.locks.lock(chat).await) } else { None };
        let engine = self.engine.read().await;
        let key = engine.store.lock().await.active_key(chat)?;

        Ok(match name {
            "models" => {
                let current = session_model(&engine, &key, default_model)?;
                if !arg.is_empty() {
                    let next = current.switch(&engine.cfg, arg)?;
                    save_model(&key, &next)?;
                    return Ok(Reply::text(format!("model → {}", next.describe())));
                }
                let mut title = format!("model: {}\nPick a model:", current.describe());
                let mut items: Vec<(String, Action)> = Vec::new();
                for e in connect::model_entries(&engine.cfg, &current).into_iter().filter(|e| !e.current) {
                    if let Ok(m) = engine.cfg.resolve(Some(&e.preset)) {
                        items.push((e.label, Action::Model(SessionSettings::from_resolved(&m, ""))));
                    }
                }
                match crate::setup::list_models(&current.provider, &current.base_url, &current.api_key).await {
                    Ok(ids) => items.extend(ids.into_iter().filter(|id| *id != current.model).map(|id| {
                        let s = SessionSettings::from_resolved(&current.with_model(&id), "");
                        (id, Action::Model(s))
                    })),
                    Err(e) => title.push_str(&format!("\n(could not list the provider's models: {e:#})")),
                }
                self.pickers.open(chat, title, items)
            }
            "reasoning" => {
                let mut current = session_model(&engine, &key, default_model)?;
                if !arg.is_empty() {
                    let note = current.set_reasoning(arg).map_err(anyhow::Error::msg)?;
                    save_model(&key, &current)?;
                    let done = format!("reasoning → {}", current.reasoning_label());
                    return Ok(Reply::text(note.map(|n| format!("{n}\n{done}")).unwrap_or(done)));
                }
                let mut title = format!("reasoning: {}", current.reasoning_label());
                if current.provider == "anthropic" {
                    title.push_str("\nnote: not sent on the anthropic dialect yet");
                }
                let levels = current.reasoning_style().levels().iter().map(|l| l.as_str()).chain(["default"]);
                let items = levels.map(|l| (l.to_string(), Action::Reasoning(l.to_string()))).collect();
                self.pickers.open(chat, title, items)
            }
            "sessions" => {
                let store = engine.store.lock().await;
                let mut items = Vec::new();
                for row in store.list_chat(chat)? {
                    let mark = if row.key == key { "● " } else { "" };
                    let about = if row.title.is_empty() {
                        store.preview(&row.id, 40)?.unwrap_or_else(|| "empty".into())
                    } else {
                        row.title.clone()
                    };
                    items.push((format!("{mark}{} · {about}", short(chat, &row.key)), Action::Switch(row.key)));
                }
                if items.is_empty() {
                    return Ok(Reply::text("no sessions yet; send a message to start one"));
                }
                self.pickers.open(chat, "Pick a session to resume:".into(), items)
            }
            "session" => return self.session_command(&engine, chat, &key, arg).await,
            "new" => {
                let mut store = engine.store.lock().await;
                let next = if arg.is_empty() {
                    if store.find(&key)?.map_or(true, |r| r.messages == 0) {
                        return Ok(Reply::text(format!("session {} is already empty", short(chat, &key))));
                    }
                    let mut n = 2;
                    while store.exists(&format!("{chat}:chat-{n}"))? {
                        n += 1;
                    }
                    format!("{chat}:chat-{n}")
                } else {
                    named_key(chat, arg)?
                };
                if store.exists(&next)? {
                    bail!("session {} already exists; /sessions to resume it", short(chat, &next));
                }
                let model = session_model(&engine, &key, default_model)?;
                if crate::config::load_session_settings(&key).is_some_and(|s| !s.model.is_empty()) {
                    save_model(&next, &model)?;
                }
                store.session_id(&next, &model.name)?;
                store.set_active_key(chat, &next)?;
                Reply::text(format!(
                    "new session {} · was {}, /sessions to resume it",
                    short(chat, &next),
                    short(chat, &key)
                ))
            }
            "title" => match arg {
                "" => {
                    let title = engine.store.lock().await.title(&key)?;
                    Reply::text(match title {
                        Some(t) => format!("title: {t}"),
                        None => "no title yet. /title auto derives one, /title <text> sets it".into(),
                    })
                }
                "auto" => {
                    let model = session_model(&engine, &key, default_model)?;
                    Reply::text(match engine.auto_title_session(&key, &model).await? {
                        Some(t) => format!("session titled: {t}"),
                        None => "not enough conversation to derive a title yet".into(),
                    })
                }
                _ => {
                    let title = if matches!(arg, "clear" | "none") { "" } else { arg };
                    let model = session_model(&engine, &key, default_model)?;
                    let mut store = engine.store.lock().await;
                    store.session_id(&key, &model.name)?;
                    store.set_title(&key, title)?;
                    Reply::text(if title.is_empty() { "title cleared".into() } else { format!("session titled: {title}") })
                }
            },
            "history" => {
                let limit = match arg {
                    "" => 20,
                    "all" => usize::MAX,
                    n => match n.parse::<usize>() {
                        Ok(n) if n > 0 => n,
                        _ => bail!("usage: /history [n|all]"),
                    },
                };
                let store = engine.store.lock().await;
                let mut rows = match store.find(&key)? {
                    Some(row) => store.load_with_ts(&row.id)?,
                    None => Vec::new(),
                };
                if rows.is_empty() {
                    return Ok(Reply::text("no history in this session yet"));
                }
                let total = rows.len();
                rows.drain(..total.saturating_sub(limit));
                let lines: Vec<String> = crate::repl::format_history(&rows)
                    .into_iter()
                    .map(|(scope, line)| if scope == crate::tui::Scope::User { format!("> {line}") } else { line })
                    .collect();
                let body = lines.join("\n");
                // Over the cap, keep the newest end.
                let skip = body.chars().count().saturating_sub(MAX_REPLY - 200);
                let cut = if skip > 0 { "…" } else { "" };
                let body: String = body.chars().skip(skip).collect();
                Reply::text(format!("last {} of {total} messages\n\n{cut}{body}", rows.len()))
            }
            "clear" => self.pickers.open(
                chat,
                format!("Delete all messages of session {}?", short(chat, &key)),
                vec![("Clear".into(), Action::Clear(key)), ("Cancel".into(), Action::Cancel)],
            ),
            "skills" => {
                if !engine.cfg.skills.enabled {
                    return Ok(Reply::text("skills disabled in config ([skills] enabled = false)"));
                }
                let off = &engine.cfg.skills.disabled;
                let items: Vec<_> = engine
                    .skills
                    .iter()
                    .filter(|s| !off.iter().any(|d| d.eq_ignore_ascii_case(&s.name)))
                    .map(|s| {
                        let prompt = crate::repl::skill_prompt(s);
                        (format!("{} · {}", s.name, s.description), Action::Skill { name: s.name.clone(), prompt })
                    })
                    .collect();
                if items.is_empty() {
                    return Ok(Reply::text("no skills available"));
                }
                self.pickers.open(chat, "Pick a skill to start a turn with it:".into(), items)
            }
            "compact" => {
                let model = session_model(&engine, &key, default_model)?;
                let r = engine.compact_session_resolved(&key, &model).await?;
                Reply::text(report::compact_line(&r, engine.cfg.limits.compact_keep_recent))
            }
            "memory" if !arg.is_empty() => {
                Reply::text("notes are added from `hx chat` on the computer; here /memory only shows the files")
            }
            "memory" => Reply::text(report::memory_lines(&engine).join("\n")),
            "stats" => {
                let row = engine.store.lock().await.find(&key)?;
                Reply::text(row.map_or("no stats yet".into(), |r| report::stats_lines(&r).join("\n")))
            }
            "status" => {
                let model = session_model(&engine, &key, default_model)?;
                let store = engine.store.lock().await;
                let used = match store.find(&key)? {
                    Some(row) => crate::model::estimate_tokens(&store.load(&row.id)?),
                    None => 0,
                };
                drop(store);
                Reply::text(report::status_lines(&engine, &key, &model, used).join("\n"))
            }
            "mcp" => {
                let servers = &engine.cfg.mcp.servers;
                if servers.is_empty() {
                    return Ok(Reply::text("no MCP servers configured"));
                }
                let manager = engine.mcp().await;
                let mut out = Vec::new();
                for c in servers {
                    out.extend(report::mcp_lines(&manager, c).await);
                }
                Reply::text(out.join("\n"))
            }
            other => bail!("/{other} has no chat handler"),
        })
    }

    /// `/session [name | rename <new> | delete [name]]`, chat lock held.
    async fn session_command(&self, engine: &Engine, chat: &str, key: &str, arg: &str) -> Result<Reply> {
        let (verb, rest) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
        let rest = rest.trim();
        let mut store = engine.store.lock().await;
        match verb {
            "" => Ok(Reply::text(format!("session: {}\n/sessions lists all of them", short(chat, key)))),
            "rename" => {
                if rest.is_empty() {
                    bail!("usage: /session rename <new>");
                }
                let to = named_key(chat, rest)?;
                store.rename(key, &to)?;
                store.set_active_key(chat, &to)?;
                crate::config::move_session_settings(key, &to)?;
                Ok(Reply::text(format!("session renamed → {}", short(chat, &to))))
            }
            "delete" => {
                let target = if rest.is_empty() { key.to_string() } else { named_key(chat, rest)? };
                if !store.exists(&target)? {
                    bail!("no session {}", short(chat, &target));
                }
                Ok(self.pickers.open(
                    chat,
                    format!("Delete session {} and its messages?", short(chat, &target)),
                    vec![("Delete".into(), Action::Delete(target)), ("Cancel".into(), Action::Cancel)],
                ))
            }
            _ => {
                let target = named_key(chat, arg)?;
                if !store.exists(&target)? {
                    bail!("no session {}; /new {} creates it", short(chat, &target), short(chat, &target));
                }
                store.set_active_key(chat, &target)?;
                Ok(Reply::text(format!("session → {}", short(chat, &target))))
            }
        }
    }

    /// Handle a button press. A choice closes its picker, so a double tap or
    /// an old button cannot run it twice.
    pub async fn press(&self, chat: &str, default_model: Option<&str>, data: &str) -> Press {
        let action = {
            let mut open = self.pickers.0.lock().unwrap();
            let Some((id, choice)) = data.split_once(':') else { return Press::Expired };
            let Some(at) = open.iter().position(|p| p.id == id && p.chat == chat) else { return Press::Expired };
            if let Some(page) = choice.strip_prefix('p') {
                return Press::Edit(open[at].page(page.parse().unwrap_or(0)));
            }
            let Some((_, action)) = choice.parse::<usize>().ok().and_then(|i| open[at].items.get(i)).cloned() else {
                return Press::Expired;
            };
            open.remove(at);
            action
        };
        if let Action::Skill { name, prompt } = action {
            return Press::Turn { note: format!("skill: {name}"), prompt };
        }
        let done = self.apply(chat, default_model, action).await;
        Press::Edit(Reply::text(done.unwrap_or_else(|e| format!("failed: {e:#}"))))
    }

    async fn apply(&self, chat: &str, default_model: Option<&str>, action: Action) -> Result<String> {
        let _guard = self.locks.lock(chat).await;
        let engine = self.engine.read().await;
        let mut store = engine.store.lock().await;
        let key = store.active_key(chat)?;
        Ok(match action {
            Action::Model(choice) => {
                let mut next = choice.resolve(&engine.cfg)?;
                if next.reasoning.is_none() {
                    next.reasoning = session_model(&engine, &key, default_model)?.reasoning;
                }
                save_model(&key, &next)?;
                format!("model → {}", next.describe())
            }
            Action::Reasoning(level) => {
                let mut model = session_model(&engine, &key, default_model)?;
                model.set_reasoning(&level).map_err(anyhow::Error::msg)?;
                save_model(&key, &model)?;
                format!("reasoning → {}", model.reasoning_label())
            }
            Action::Switch(to) => {
                if !in_chat(chat, &to) || !store.exists(&to)? {
                    bail!("that session no longer exists");
                }
                store.set_active_key(chat, &to)?;
                format!("session → {}", short(chat, &to))
            }
            Action::Clear(target) => {
                let n = store.reset(&target)?;
                format!("session {} cleared ({n} messages removed)", short(chat, &target))
            }
            Action::Delete(target) => {
                if !store.delete(&target)? {
                    bail!("that session no longer exists");
                }
                crate::config::forget_session_settings(&target)?;
                format!("deleted {} · now on {}", short(chat, &target), short(chat, &store.active_key(chat)?))
            }
            Action::Cancel => "cancelled".into(),
            Action::Skill { .. } => unreachable!("skills run as a turn"),
        })
    }
}

/// Split a reply into messages; the buttons go under the last one.
pub fn chunks(reply: &Reply) -> Vec<String> {
    chunk_text(&reply.text, 4000).into_iter().filter(|c| !c.trim().is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands_but_not_paths() {
        let cmd = |name: &str, arg: &'static str| Parsed::Command { name: name.into(), arg };
        assert_eq!(parse("/models", None), cmd("models", ""));
        assert_eq!(parse("/Models@Helix_Bot  gpt 5 ", Some("helix_bot")), cmd("models", "gpt 5"));
        assert_eq!(parse("/models@other", Some("helix_bot")), Parsed::NotOurs);
        for t in ["hi /models", "/Users/me/x fix", "/", "/ x", "// note", "/a.b"] {
            assert_eq!(parse(t, None), Parsed::Text, "{t}");
        }
    }

    #[test]
    fn session_names_cannot_leave_the_chat() {
        assert_eq!(session_key("tg:4", "my work").unwrap(), "tg:4:my-work");
        assert!(session_key("tg:4", "a:b").is_err());
        assert!(session_key("tg:4", " ").is_err());
        assert!(in_chat("tg:4", "tg:4") && in_chat("tg:4", "tg:4:x"));
        assert!(!in_chat("tg:4", "tg:42") && !in_chat("tg:4", "cli:x"));
    }
}
