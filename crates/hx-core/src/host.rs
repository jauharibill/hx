//! What every front end needs around the [`Engine`]: a reloadable lock,
//! per-session ordering, and the stored model choice of a session.

use crate::config::{ResolvedModel, SessionSettings};
use crate::engine::Engine;
use anyhow::Result;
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

pub struct EngineHost {
    /// Turns take a read lock (they run concurrently); a reload takes the
    /// write lock, so it waits for in-flight turns and never cuts one off.
    pub engine: tokio::sync::RwLock<Engine>,
    pub locks: Arc<KeyLocks>,
    /// `Engine::fingerprint` at the last (re)load.
    stamp: std::sync::Mutex<u64>,
}

impl EngineHost {
    pub fn new(engine: Engine) -> Self {
        let stamp = engine.fingerprint();
        EngineHost {
            engine: tokio::sync::RwLock::new(engine),
            locks: Arc::new(KeyLocks::new()),
            stamp: std::sync::Mutex::new(stamp),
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
}

/// The model a session uses: what `/models` or `/reasoning` left, else the
/// `serve --model` default. The stored permission is never applied: a chat
/// must not raise the one `hx serve` was started with.
pub fn session_model(engine: &Engine, key: &str, default: Option<&str>) -> Result<ResolvedModel> {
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
pub fn save_model(key: &str, model: &ResolvedModel) -> Result<()> {
    let mode = crate::config::load_session_settings(key).map(|s| s.mode).unwrap_or_default();
    crate::config::save_session_settings(key, &SessionSettings::from_resolved(model, &mode))
}
