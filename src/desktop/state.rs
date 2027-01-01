//! Shared state of one `hx desktop` window: the engine (through
//! [`ChannelKit`]), the running turns with their cancel tokens and open
//! approvals, and the event log the SSE stream replays from.
//!
//! Cancel tokens and approvals live here, outside the engine lock: a turn
//! holds `engine.read()` for its whole life, so `/api/stop` must not need it.

use super::wire::{Approval, Envelope, ToolIds, TurnEnd, UiEvent};
use crate::cancel::{Cancel, Steer};
use crate::channel::ChannelKit;
use crate::guard::{ApprovalRequest, Approver};
use crate::session::Store;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, oneshot, watch, Mutex as AsyncMutex};

/// Events kept for replay after a reconnect.
const LOG_CAP: usize = 20_000;

pub struct ActiveTurn {
    pub turn_id: String,
    pub cancel: Cancel,
    /// Seq of the turn's `turn_start`, so a reloaded page can replay it.
    pub start_seq: u64,
    pub pending: HashMap<String, (Approval, oneshot::Sender<bool>)>,
}

pub struct DesktopState {
    pub kit: Arc<ChannelKit>,
    /// Same store the engine uses; cloned out so routes never wait on the engine lock.
    pub store: Arc<AsyncMutex<Store>>,
    pub token: String,
    pub workdir: String,
    pub default_model: Option<String>,
    pub max_image_bytes: usize,
    active: Mutex<HashMap<String, ActiveTurn>>,
    log: Mutex<(u64, VecDeque<Envelope>)>,
    subs: broadcast::Sender<Envelope>,
    pub shutdown: watch::Sender<bool>,
    /// Held while an update downloads, so two windows cannot install at once.
    pub updating: AsyncMutex<()>,
    /// Version and path of an update installed by this process, which itself
    /// still runs the old one.
    pub installed: Mutex<Option<(String, std::path::PathBuf)>>,
    /// Shut down, then start the installed binary in place of this one.
    pub restart: tokio::sync::Notify,
}

/// Why a turn could not start.
#[derive(Debug, PartialEq, Eq)]
pub enum StartError {
    Busy,
}

impl DesktopState {
    pub fn new(kit: Arc<ChannelKit>, store: Arc<AsyncMutex<Store>>, token: String, workdir: String, default_model: Option<String>, max_image_bytes: usize) -> Self {
        let (subs, _) = broadcast::channel(4096);
        let (shutdown, _) = watch::channel(false);
        DesktopState {
            kit,
            store,
            token,
            workdir,
            default_model,
            max_image_bytes,
            active: Mutex::new(HashMap::new()),
            log: Mutex::new((0, VecDeque::new())),
            subs,
            shutdown,
            updating: AsyncMutex::new(()),
            installed: Mutex::new(None),
            restart: tokio::sync::Notify::new(),
        }
    }

    /// Record an event and send it to every open stream.
    pub fn publish(&self, session: &str, event: UiEvent) -> u64 {
        let env = {
            let mut log = self.log.lock().unwrap();
            log.0 += 1;
            let env = Envelope { seq: log.0, session: session.to_string(), event };
            if log.1.len() >= LOG_CAP {
                log.1.pop_front();
            }
            log.1.push_back(env.clone());
            env
        };
        let seq = env.seq;
        let _ = self.subs.send(env);
        seq
    }

    pub fn seq(&self) -> u64 {
        self.log.lock().unwrap().0
    }

    /// Subscribe, then take the logged events after `since`. Subscribing
    /// first means nothing published in between is lost; the stream drops
    /// live events whose seq it already replayed. The flag says the log no
    /// longer reaches back to `since` (the client should reload history).
    pub fn subscribe(&self, since: u64) -> (broadcast::Receiver<Envelope>, Vec<Envelope>, bool) {
        let rx = self.subs.subscribe();
        let log = self.log.lock().unwrap();
        let gap = log.1.front().is_some_and(|e| e.seq > since + 1) && since < log.0;
        let replay = log.1.iter().filter(|e| e.seq > since).cloned().collect();
        (rx, replay, gap)
    }

    /// Approvals still waiting for an answer, for a stream whose replay could
    /// not include them.
    pub fn pending_approvals(&self) -> Vec<(String, Approval)> {
        let active = self.active.lock().unwrap();
        active
            .iter()
            .flat_map(|(k, t)| t.pending.values().map(move |(a, _)| (k.clone(), a.clone())))
            .collect()
    }

    pub fn is_busy(&self, key: &str) -> bool {
        self.active.lock().unwrap().contains_key(key)
    }

    /// `(session, turn_id, start_seq)` of every running turn.
    pub fn active_turns(&self) -> Vec<(String, String, u64)> {
        let active = self.active.lock().unwrap();
        active.iter().map(|(k, t)| (k.clone(), t.turn_id.clone(), t.start_seq)).collect()
    }

    /// Claim `key` for a new turn. Returns whether no other turn was running
    /// (only then may the engine be reloaded: a reload takes the write lock).
    pub fn claim(&self, key: &str, turn_id: &str, cancel: Cancel) -> Result<bool, StartError> {
        let mut active = self.active.lock().unwrap();
        if active.contains_key(key) {
            return Err(StartError::Busy);
        }
        let idle = active.is_empty();
        active.insert(
            key.to_string(),
            ActiveTurn { turn_id: turn_id.to_string(), cancel, start_seq: 0, pending: HashMap::new() },
        );
        Ok(idle)
    }

    fn set_start_seq(&self, key: &str, seq: u64) {
        if let Some(t) = self.active.lock().unwrap().get_mut(key) {
            t.start_seq = seq;
        }
    }

    /// Release `key` and deny anything still pending.
    pub fn release(&self, key: &str) {
        let turn = self.active.lock().unwrap().remove(key);
        if let Some(turn) = turn {
            for (_, (_, tx)) in turn.pending {
                let _ = tx.send(false);
            }
        }
    }

    /// Stop the turn on `key`: the first call interrupts, a second force-stops.
    /// Pending approvals are denied so the turn can unwind. None = no turn.
    pub fn stop(&self, key: &str) -> Option<&'static str> {
        let (level, denied) = {
            let mut active = self.active.lock().unwrap();
            let turn = active.get_mut(key)?;
            let level = if turn.cancel.is_cancelled() {
                turn.cancel.force_stop();
                "force-stopped"
            } else {
                turn.cancel.interrupt();
                "interrupted"
            };
            let denied: Vec<_> = turn.pending.drain().collect();
            (level, denied)
        };
        for (id, (_, tx)) in denied {
            let _ = tx.send(false);
            self.publish(key, UiEvent::ApprovalResolved { id, allow: Some(false) });
        }
        Some(level)
    }

    /// Force-stop every running turn (window shutdown).
    pub fn stop_all(&self) {
        let keys: Vec<String> = self.active.lock().unwrap().keys().cloned().collect();
        for k in keys {
            let cancel = self.active.lock().unwrap().get(&k).map(|t| t.cancel.clone());
            if let Some(c) = cancel {
                c.force_stop();
            }
            self.release(&k);
        }
    }

    /// Answer an approval. False when it is unknown (answered, expired, gone).
    pub fn approve(&self, key: &str, id: &str, allow: bool) -> bool {
        let entry = self.active.lock().unwrap().get_mut(key).and_then(|t| t.pending.remove(id));
        let Some((_, tx)) = entry else { return false };
        let _ = tx.send(allow);
        self.publish(key, UiEvent::ApprovalResolved { id: id.to_string(), allow: Some(allow) });
        true
    }

    /// The approver of one turn: each request becomes an approval card and
    /// waits for `/api/approve`. A request the agent stops waiting for
    /// (guardrail timeout) is withdrawn from the UI when its future drops.
    pub fn approver(self: &Arc<Self>, key: &str) -> Approver {
        let state = self.clone();
        let key = key.to_string();
        Arc::new(move |req: ApprovalRequest| {
            let state = state.clone();
            let key = key.clone();
            Box::pin(async move {
                let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
                let card = Approval::from_request(id.clone(), &req);
                let (tx, rx) = oneshot::channel();
                {
                    let mut active = state.active.lock().unwrap();
                    let Some(turn) = active.get_mut(&key) else { return false };
                    turn.pending.insert(id.clone(), (card.clone(), tx));
                }
                state.publish(&key, UiEvent::Approval(card));
                let _withdraw = Withdraw { state: state.clone(), key: key.clone(), id };
                rx.await.unwrap_or(false)
            })
        })
    }

    /// Run one turn to the end. Spawned detached by `/api/turn`, so closing
    /// the window does not cut a tool off halfway.
    pub async fn run_turn(self: Arc<Self>, key: String, turn_id: String, prompt: String, images: Vec<crate::model::Part>, cancel: Cancel, reload: bool) {
        if reload {
            // No other turn was running when this one was claimed, so the
            // write lock is normally free. A turn claimed right after may
            // still grab `read()` first; a queued writer would then block
            // every reader for that whole turn, so give up quickly instead.
            let reload = self.kit.reload_if_changed();
            if tokio::time::timeout(std::time::Duration::from_millis(500), reload).await.is_err() {
                tracing::debug!("desktop: config reload skipped, a turn holds the engine");
            }
        }
        let start = self.publish(
            &key,
            UiEvent::TurnStart { turn_id: turn_id.clone(), prompt: prompt.clone(), images: images.len() },
        );
        self.set_start_seq(&key, start);
        let started = std::time::Instant::now();
        let outcome = {
            let _guard = self.kit.locks.lock(&key).await;
            let engine = self.kit.engine.read().await;
            match crate::channel::commands::session_model(&engine, &key, self.default_model.as_deref()) {
                Err(e) => Err(e),
                Ok(model) => {
                    let approver = self.approver(&key);
                    let st = self.clone();
                    let k = key.clone();
                    let mut ids = ToolIds::default();
                    let mut emit = move |ev| {
                        st.publish(&k, ids.map(ev));
                    };
                    engine
                        .turn_resolved_approved_images_with_cancel(
                            &key,
                            &model,
                            &prompt,
                            images,
                            &mut emit,
                            approver,
                            cancel.clone(),
                            Steer::default(),
                        )
                        .await
                }
            }
        };
        let end = match outcome {
            Ok(o) => TurnEnd {
                turn_id,
                ok: true,
                cancelled: false,
                error: None,
                usage: Some(o.usage),
                steps: o.steps,
                elapsed_ms: o.elapsed.as_millis() as u64,
                step_limit_hit: o.step_limit_hit,
                truncated: o.truncated,
            },
            Err(e) => {
                let cancelled = cancel.is_cancelled();
                if !cancelled {
                    tracing::warn!("desktop turn failed: {e:#}");
                }
                TurnEnd {
                    turn_id,
                    ok: false,
                    cancelled,
                    error: Some(format!("{e:#}")),
                    usage: None,
                    steps: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    step_limit_hit: false,
                    truncated: false,
                }
            }
        };
        // The engine lock is dropped by now: an empty `active` map means no
        // turn holds it, which is what makes a reload safe.
        self.release(&key);
        self.publish(&key, UiEvent::TurnEnd(end));
    }
}

impl DesktopState {
    /// Summarise `key`'s older messages now. Spawned detached like a turn and
    /// claimed like one, so it cannot race a turn and Stop cancels it.
    pub async fn run_compact(self: Arc<Self>, key: String, cancel: Cancel) {
        let outcome = {
            let _guard = self.kit.locks.lock(&key).await;
            let engine = self.kit.engine.read().await;
            match crate::channel::commands::session_model(&engine, &key, self.default_model.as_deref()) {
                Err(e) => Err(e),
                Ok(model) => engine
                    .compact_session_resolved_with_cancel(&key, &model, cancel)
                    .await
                    .map(|r| crate::report::compact_line(&r, engine.cfg.limits.compact_keep_recent)),
            }
        };
        let (ok, message) = match outcome {
            Ok(line) => (true, line),
            Err(e) => (false, format!("compact failed: {e:#}")),
        };
        self.release(&key);
        self.publish(&key, UiEvent::Compacted { ok, message });
    }
}

/// Withdraws an approval card when the agent stops waiting for it.
struct Withdraw {
    state: Arc<DesktopState>,
    key: String,
    id: String,
}

impl Drop for Withdraw {
    fn drop(&mut self) {
        let gone = self.state.active.lock().unwrap().get_mut(&self.key).and_then(|t| t.pending.remove(&self.id));
        if gone.is_some() {
            self.state.publish(&self.key, UiEvent::ApprovalResolved { id: self.id.clone(), allow: None });
        }
    }
}
