//! Cooperative cancellation for one running turn.
//!
//! A single `Esc` asks the turn to stop politely (`interrupt`): the awaited
//! provider stream / tool is cancelled and a running shell gets SIGINT. A
//! second `Esc` before the turn unwinds escalates to `force_stop`, sending
//! SIGKILL to the shell's process group and aborting the turn at once.

use anyhow::{anyhow, Error};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// Error text used when a turn is interrupted with one `Esc`.
pub const INTERRUPTED: &str = "interrupted";
/// Error text used when a turn is force-stopped with a second `Esc`.
pub const FORCE_STOPPED: &str = "force-stopped";

const SIGNAL_INTERRUPT: u8 = 1;
const SIGNAL_FORCE: u8 = 2;

#[cfg(unix)]
const SIGINT: i32 = 2;
#[cfg(unix)]
const SIGKILL: i32 = 9;

#[derive(Clone)]
pub struct Cancel {
    inner: Arc<Inner>,
}

struct Inner {
    level: AtomicU8,
    tx: watch::Sender<u8>,
    /// Process group of the shell tool currently running, if any.
    process_group: Mutex<Option<u32>>,
}

impl Cancel {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(0);
        Cancel {
            inner: Arc::new(Inner {
                level: AtomicU8::new(0),
                tx,
                process_group: Mutex::new(None),
            }),
        }
    }

    pub fn level(&self) -> u8 {
        self.inner.level.load(Ordering::Acquire)
    }

    pub fn is_cancelled(&self) -> bool {
        self.level() != 0
    }

    /// First `Esc`: ask the running turn to stop gracefully.
    pub fn interrupt(&self) {
        self.escalate(SIGNAL_INTERRUPT);
    }

    /// Second `Esc`: stop the running process group now and abort the turn.
    pub fn force_stop(&self) {
        self.escalate(SIGNAL_FORCE);
    }

    /// The error a cancelled turn should return (`interrupted` / `force-stopped`).
    pub fn error(&self) -> Error {
        if self.level() >= SIGNAL_FORCE {
            anyhow!(FORCE_STOPPED)
        } else {
            anyhow!(INTERRUPTED)
        }
    }

    /// Resolves once either an interrupt or a force stop was requested.
    pub async fn cancelled(&self) {
        let mut rx = self.inner.tx.subscribe();
        if *rx.borrow() != 0 {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() != 0 {
                return;
            }
        }
    }

    /// Track the shell process group of this turn so a cancel can signal it.
    /// Signalling happens immediately if cancellation already started while
    /// the process was being spawned.
    pub fn register_process(&self, pid: u32) -> ProcessGuard {
        if pid > 0 {
            if let Ok(mut slot) = self.inner.process_group.lock() {
                *slot = Some(pid);
            }
            let level = self.level();
            if level != 0 {
                signal_group(pid, if level >= SIGNAL_FORCE { SIGKILL } else { SIGINT });
            }
        }
        ProcessGuard { cancel: self.clone(), pid }
    }

    /// SIGKILL the current shell process group without changing the cancel
    /// level (used when an interrupted process does not exit in time).
    pub fn kill_process_group(&self) {
        let pid = self
            .inner
            .process_group
            .lock()
            .ok()
            .and_then(|slot| *slot);
        if let Some(pid) = pid {
            signal_group(pid, SIGKILL);
        }
    }

    fn escalate(&self, level: u8) {
        let previous = self.inner.level.fetch_max(level, Ordering::AcqRel);
        if previous >= level {
            return;
        }
        let pid = self
            .inner
            .process_group
            .lock()
            .ok()
            .and_then(|slot| *slot);
        if let Some(pid) = pid {
            signal_group(pid, if level >= SIGNAL_FORCE { SIGKILL } else { SIGINT });
        }
        self.inner.tx.send_replace(level);
    }
}

impl Default for Cancel {
    fn default() -> Self {
        Self::new()
    }
}

/// Clears the registered process group when the shell call finishes.
pub struct ProcessGuard {
    cancel: Cancel,
    pid: u32,
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.cancel.inner.process_group.lock() {
            if *slot == Some(self.pid) {
                *slot = None;
            }
        }
    }
}

/// A mailbox of mid-turn user instructions ("steering").
///
/// The chat renderer pushes a line here when the user presses Ctrl+S while a
/// turn is running; [`crate::agent::Agent`] drains it before each provider
/// round and appends the instructions to the history as user messages. That
/// keeps the running work (and the reply streamed so far) intact instead of
/// cancelling it, so a late correction reads as new information rather than a
/// discarded turn.
///
/// A drain nobody performed — because the turn finished first — is not lost:
/// the transcript collects the leftovers and the REPL runs them as the next
/// prompt.
#[derive(Clone, Default)]
pub struct Steer {
    inner: Arc<Mutex<Vec<String>>>,
}

impl Steer {
    pub fn new() -> Self {
        Steer::default()
    }

    /// Queue one instruction for the running turn.
    pub fn push(&self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        if let Ok(mut q) = self.inner.lock() {
            q.push(text.to_string());
        }
    }

    /// Take every instruction waiting, in the order it was typed.
    pub fn drain(&self) -> Vec<String> {
        self.inner.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
    }
}

/// Map a cancellation error back to its user-facing message.
pub fn message(err: &Error) -> Option<&'static str> {
    match err.to_string().as_str() {
        INTERRUPTED => Some(INTERRUPTED),
        FORCE_STOPPED => Some(FORCE_STOPPED),
        _ => None,
    }
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if pid <= i32::MAX as u32 {
        // Negative pid targets the whole process group created by
        // `Command::process_group(0)`, so grandchildren stop too.
        unsafe {
            kill(-(pid as i32), signal);
        }
    }
}

#[cfg(not(unix))]
fn signal_group(_pid: u32, _signal: i32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_then_second_escape_escalates_to_force_stop() {
        let cancel = Cancel::new();
        assert_eq!(cancel.level(), 0);
        cancel.interrupt();
        assert_eq!(cancel.level(), SIGNAL_INTERRUPT);
        assert_eq!(cancel.error().to_string(), INTERRUPTED);
        cancel.force_stop();
        assert_eq!(cancel.level(), SIGNAL_FORCE);
        assert_eq!(cancel.error().to_string(), FORCE_STOPPED);
        // A later single interrupt never downgrades a force stop.
        cancel.interrupt();
        assert_eq!(cancel.level(), SIGNAL_FORCE);
    }

    #[tokio::test]
    async fn cancelled_wakes_on_interrupt() {
        let cancel = Cancel::new();
        let waiter = cancel.clone();
        let task = tokio::spawn(async move { waiter.cancelled().await });
        tokio::task::yield_now().await;
        cancel.interrupt();
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cancelled() wakes promptly")
            .unwrap();
    }
}
