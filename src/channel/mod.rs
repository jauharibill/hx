pub mod commands;
pub mod format;
pub mod slack;
pub mod telegram;

use crate::agent::AgentEvent;
use crate::engine::Engine;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Serialize processing per session key so channel messages don't interleave.
pub struct KeyLocks {
    map: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl KeyLocks {
    pub fn new() -> Self {
        KeyLocks { map: Mutex::new(HashMap::new()) }
    }

    pub async fn lock(&self, key: &str) -> OwnedMutexGuard<()> {
        let arc = self
            .map
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone();
        arc.lock_owned().await
    }

    /// True while someone holds the lock for `key`.
    pub fn is_busy(&self, key: &str) -> bool {
        self.map.lock().unwrap().get(key).is_some_and(|l| l.try_lock().is_err())
    }
}

impl Default for KeyLocks {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared plumbing for channel handlers.
pub struct ChannelKit {
    /// Turns take a read lock (they run concurrently); a reload takes the
    /// write lock, so it waits for in-flight turns and never cuts one off.
    pub engine: tokio::sync::RwLock<Engine>,
    pub locks: Arc<KeyLocks>,
    /// `Engine::fingerprint` at the last (re)load.
    stamp: std::sync::Mutex<u64>,
    /// Open button menus of messaging chats.
    pickers: commands::Pickers,
}

impl ChannelKit {
    pub fn new(engine: Engine) -> Self {
        let stamp = engine.fingerprint();
        ChannelKit {
            engine: tokio::sync::RwLock::new(engine),
            locks: Arc::new(KeyLocks::new()),
            stamp: std::sync::Mutex::new(stamp),
            pickers: Default::default(),
        }
    }

    /// Before each inbound message: when config.toml, a skill or a memory file
    /// changed on disk, reload the engine in place (no gateway restart). A
    /// broken config keeps the running one.
    pub async fn reload_if_changed(&self) {
        let now = self.engine.read().await.fingerprint();
        if now == *self.stamp.lock().unwrap() {
            return;
        }
        let mut engine = self.engine.write().await;
        // Another message may have reloaded while we waited for the lock.
        let now = engine.fingerprint();
        if now == *self.stamp.lock().unwrap() {
            return;
        }
        match crate::config::Config::load(engine.cfg_path.as_deref()) {
            Ok(cfg) => {
                let r = engine.reload(cfg);
                eprintln!(
                    "[hx] config changed, reloaded: skills {}→{}, memory files {}→{}, presets {}, mcp {}{}",
                    r.skills.0,
                    r.skills.1,
                    r.agents_files.0,
                    r.agents_files.1,
                    r.presets,
                    r.mcp_servers,
                    if r.mcp_reconnected { " (reconnecting)" } else { "" }
                );
            }
            Err(e) => eprintln!("[hx] reload failed, keeping the running config: {e:#}"),
        }
        *self.stamp.lock().unwrap() = engine.fingerprint();
    }

    /// Handle one inbound user message that carries image attachments.
    ///
    /// Used by the channels when a message includes a photo (Telegram) or a
    /// file upload (Slack). The images are inlined into the turn, so the agent
    /// can look at them and act on what it sees.
    pub async fn handle_with_images(
        &self,
        session_key: &str,
        model_name: Option<&str>,
        text: &str,
        images: Vec<crate::model::Part>,
    ) -> Vec<String> {
        if images.is_empty() {
            return self.handle(session_key, model_name, text).await;
        }
        self.reload_if_changed().await;
        let _guard = self.locks.lock(session_key).await;
        let mut reply = String::new();
        let engine = self.engine.read().await;
        let outcome = engine
            .turn_with_images(session_key, model_name, text, images, &mut |ev| {
                if let AgentEvent::TextDelta(t) = ev {
                    reply.push_str(&t);
                }
            })
            .await;
        match outcome {
            Ok(o) => {
                let mut r = reply.trim().to_string();
                if r.is_empty() {
                    r = "(empty reply)".into();
                }
                let u = &o.usage;
                let cache_pct = if u.input == 0 { 0.0 } else { u.cache_read as f64 / u.input as f64 * 100.0 };
                r.push_str(&format!(
                    "\n\n· {}s · {} steps · in {}/out {} tokens · cache {:.0}%",
                    o.elapsed.as_secs_f32().max(0.1),
                    o.steps,
                    u.input,
                    u.output,
                    cache_pct as u32
                ));
                vec![r]
            }
            Err(e) => vec![format!("error: {e}")],
        }
    }

    /// Handle one inbound user message: run the agent turn and return reply chunks.
    pub async fn handle(&self, session_key: &str, model_name: Option<&str>, text: &str) -> Vec<String> {
        self.reload_if_changed().await;
        let _guard = self.locks.lock(session_key).await;
        let mut reply = String::new();
        let engine = self.engine.read().await;
        let outcome = engine
            .turn(session_key, model_name, text, &mut |ev| {
                if let AgentEvent::TextDelta(t) = ev {
                    reply.push_str(&t);
                }
            })
            .await;
        render_turn(&reply, outcome)
    }
}

/// Reply chunks for a finished turn: the text plus a usage footer.
fn render_turn(reply: &str, outcome: anyhow::Result<crate::agent::TurnOutcome>) -> Vec<String> {
    let reply = match outcome {
        Ok(o) => {
            let mut r = reply.trim().to_string();
            if r.is_empty() {
                r = "(empty reply)".into();
            }
            let u = &o.usage;
            let cache_pct = if u.input == 0 { 0.0 } else { u.cache_read as f64 / u.input as f64 * 100.0 };
            r.push_str(&format!(
                "\n\n· {}s · {} steps · in {}/out {} tokens · cache {:.0}%",
                o.elapsed.as_secs_f32().max(0.1),
                o.steps,
                u.input,
                u.output,
                cache_pct
            ));
            if o.step_limit_hit {
                r.push_str("\n\n[hx] step limit reached — the job may be unfinished. Reply \"lanjut\" to continue.");
            }
            r
        }
        Err(e) => format!("hx error: {e:#}"),
    };
    chunk_text(&reply, 4000)
}

pub fn chunk_text(s: &str, size: usize) -> Vec<String> {
    let size = size.max(1);
    if s.len() <= size {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let mut n = size.min(rest.len());
        while n > 0 && !rest.is_char_boundary(n) {
            n -= 1;
        }
        // prefer splitting at a newline
        let cut = rest[..n].rfind('\n').map(|i| i + 1).filter(|i| *i > size / 2).unwrap_or(n);
        out.push(rest[..cut].trim_end().to_string());
        rest = &rest[cut..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_short() {
        let v = chunk_text("hi", 10);
        assert_eq!(v, vec!["hi".to_string()]);
    }

    #[test]
    fn chunk_splits_and_keeps_all_text() {
        let s = "alpha\nbeta\ngamma\ndelta";
        let v = chunk_text(s, 6);
        assert!(v.len() > 1);
        assert!(v.iter().all(|c| c.len() <= 6));
        let joined: String = v.join("
");
        for word in ["alpha", "beta", "gamma", "delta"] {
            assert!(joined.contains(word), "missing {word} in {joined}");
        }
    }
}
