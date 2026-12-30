use crate::model::{Message, Usage};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub struct Store {
    conn: Connection,
}

#[derive(Clone, Debug)]
pub struct SessionRow {
    pub id: String,
    pub key: String,
    /// Human-written session title (a `/title` / auto-titled one). Empty until
    /// set; the lists then fall back to `preview()`.
    pub title: String,
    pub model: String,
    #[allow(dead_code)]
    pub created: i64,
    pub updated: i64,
    pub messages: i64,
    pub turns: i64,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

fn row_to_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: r.get(0)?,
        key: r.get(1)?,
        title: r.get(2)?,
        model: r.get(3)?,
        created: r.get(4)?,
        updated: r.get(5)?,
        turns: r.get(6)?,
        input: r.get(7)?,
        output: r.get(8)?,
        cache_read: r.get(9)?,
        cache_write: r.get(10)?,
        messages: r.get(11)?,
    })
}

/// Whether a session key belongs to a chat: `tg:42` itself or `tg:42:<name>`,
/// never `tg:421`.
pub fn in_chat(chat: &str, key: &str) -> bool {
    key.strip_prefix(chat).is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

pub fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

impl SessionRow {
    pub fn cache_hit_pct(&self) -> f64 {
        if self.input <= 0 {
            return 0.0;
        }
        (self.cache_read as f64 / self.input as f64) * 100.0
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                key TEXT UNIQUE NOT NULL,
                title TEXT NOT NULL DEFAULT '',
                model TEXT NOT NULL,
                created INTEGER NOT NULL,
                updated INTEGER NOT NULL,
                turns INTEGER NOT NULL DEFAULT 0,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read INTEGER NOT NULL DEFAULT 0,
                cache_write INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                parts TEXT NOT NULL,
                ts INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS messages_session ON messages(session_id, id);
            CREATE TABLE IF NOT EXISTS chat_active (
                chat TEXT PRIMARY KEY,
                key TEXT NOT NULL
            );
            "#,
        )?;
        // `title` was added after the first releases: older databases get the
        // column instead of being rejected, so `hx sessions` keeps working.
        if Self::column(&conn, "sessions", "title")?.is_none() {
            conn.execute("ALTER TABLE sessions ADD COLUMN title TEXT NOT NULL DEFAULT ''", [])?;
        }
        Ok(Store { conn })
    }

    /// Type of a column, or None when the table does not have it yet.
    fn column(conn: &Connection, table: &str, column: &str) -> Result<Option<String>> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
        for row in rows {
            let (name, ty) = row?;
            if name == column {
                return Ok(Some(ty));
            }
        }
        Ok(None)
    }

    pub fn session_id(&mut self, key: &str, model: &str) -> Result<String> {
        let now = now_ts();
        if let Some((id, _)) = self
            .conn
            .query_row("SELECT id, model FROM sessions WHERE key = ?1", params![key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        {
            return Ok(id);
        }
        let id = format!("ses_{}", &uuid::Uuid::new_v4().simple().to_string()[..20]);
        self.conn.execute(
            "INSERT INTO sessions (id, key, model, created, updated) VALUES (?1, ?2, ?3, ?4, ?4)",
            params![id, key, model, now],
        )?;
        Ok(id)
    }

    /// A `cli:chat-N` key that is not in the store yet: the lowest free number,
    /// never returning `exclude` (the session being left) so a deleted session
    /// is not handed straight back.
    pub fn new_chat_key(&self, exclude: Option<&str>) -> Result<String> {
        let mut n = 1usize;
        loop {
            let cand = format!("cli:chat-{n}");
            if exclude != Some(cand.as_str()) && !self.exists(&cand)? {
                return Ok(cand);
            }
            n += 1;
        }
    }

    pub fn model_for(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT model FROM sessions WHERE id = ?1", params![session_id], |r| r.get(0))
            .optional()?)
    }

    pub fn set_model(&mut self, session_id: &str, model: &str) -> Result<()> {
        self.conn.execute("UPDATE sessions SET model = ?1, updated = ?2 WHERE id = ?3", params![model, now_ts(), session_id])?;
        Ok(())
    }

    pub fn load(&self, session_id: &str) -> Result<Vec<Message>> {
        Ok(self.load_with_ts(session_id)?.into_iter().map(|(m, _)| m).collect())
    }

    /// Like [`Store::load`] but keeps each message's stored timestamp,
    /// so `/history` and `hx history` can show when a line was written.
    pub fn load_with_ts(&self, session_id: &str) -> Result<Vec<(Message, i64)>> {
        let mut stmt = self.conn.prepare("SELECT parts, ts FROM messages WHERE session_id = ?1 ORDER BY id ASC")?;
        let rows = stmt.query_map(params![session_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (raw, ts) = row?;
            if let Ok(msg) = serde_json::from_str::<Message>(&raw) {
                out.push((msg, ts));
            }
        }
        Ok(out)
    }

    pub fn append(&mut self, session_id: &str, msg: &Message) -> Result<()> {
        let parts = serde_json::to_string(msg)?;
        let role = match msg.role {
            crate::model::Role::User => "user",
            crate::model::Role::Assistant => "assistant",
        };
        self.conn.execute(
            "INSERT INTO messages (session_id, role, parts, ts) VALUES (?1, ?2, ?3, ?4)",
            params![session_id, role, parts, now_ts()],
        )?;
        self.conn.execute("UPDATE sessions SET updated = ?1 WHERE id = ?2", params![now_ts(), session_id])?;
        Ok(())
    }

    /// Atomically replace the whole stored history of a session.
    /// Used after a context compaction rewrote the messages.
    pub fn replace_messages(&mut self, session_id: &str, messages: &[Message]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM messages WHERE session_id = ?1", params![session_id])?;
        for msg in messages {
            let parts = serde_json::to_string(msg)?;
            let role = match msg.role {
                crate::model::Role::User => "user",
                crate::model::Role::Assistant => "assistant",
            };
            tx.execute(
                "INSERT INTO messages (session_id, role, parts, ts) VALUES (?1, ?2, ?3, ?4)",
                params![session_id, role, parts, now_ts()],
            )?;
        }
        tx.execute("UPDATE sessions SET updated = ?1 WHERE id = ?2", params![now_ts(), session_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn add_usage(&mut self, session_id: &str, u: &Usage) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET turns = turns + 1, input_tokens = input_tokens + ?1, output_tokens = output_tokens + ?2,
             cache_read = cache_read + ?3, cache_write = cache_write + ?4, updated = ?5 WHERE id = ?6",
            params![u.input as i64, u.output as i64, u.cache_read as i64, u.cache_write as i64, now_ts(), session_id],
        )?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<SessionRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.key, s.title, s.model, s.created, s.updated, s.turns, s.input_tokens, s.output_tokens,
                    s.cache_read, s.cache_write,
                    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
             FROM sessions s ORDER BY s.updated DESC",
        )?;
        let rows = stmt.query_map([], row_to_session)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn find(&self, key: &str) -> Result<Option<SessionRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT s.id, s.key, s.title, s.model, s.created, s.updated, s.turns, s.input_tokens, s.output_tokens,
                        s.cache_read, s.cache_write,
                        (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
                 FROM sessions s WHERE s.key = ?1",
                params![key],
                row_to_session,
            )
            .optional()?)
    }

    /// True when a session with this exact key exists.
    pub fn exists(&self, key: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT 1 FROM sessions WHERE key = ?1", params![key], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// First line of the most recent user message, clipped to `max` chars.
    /// Used as the one-line preview in session lists.
    pub fn preview(&self, session_id: &str, max: usize) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT parts FROM messages WHERE session_id = ?1 AND role = 'user' ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![session_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            let raw = row?;
            let Ok(msg) = serde_json::from_str::<Message>(&raw) else { continue };
            for part in msg.parts {
                if let crate::model::Part::Text { text } = part {
                    let line = text
                        .lines()
                        .map(|l| l.trim())
                        .find(|l| !l.is_empty())
                        .unwrap_or("");
                    if line.is_empty() {
                        continue;
                    }
                    return Ok(Some(clip_chars(line, max)));
                }
            }
        }
        Ok(None)
    }

    /// Set or clear the session's title (a short human-written label, e.g. the
    /// auto-title the agent proposes from the conversation summary). An empty
    /// string clears it and the lists fall back to `preview()`.
    pub fn set_title(&mut self, key: &str, title: &str) -> Result<()> {
        let Some(row) = self.find(key)? else {
            anyhow::bail!("no session `{key}`");
        };
        self.conn
            .execute("UPDATE sessions SET title = ?1, updated = ?2 WHERE id = ?3", params![title.trim(), now_ts(), row.id])?;
        Ok(())
    }

    /// The session's stored title, or None when it has no (cleared) title.
    pub fn title(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT title FROM sessions WHERE key = ?1", params![key], |r| {
                let t: String = r.get(0)?;
                if t.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(t))
                }
            })
            .optional()?
            .flatten())
    }

    /// The session a messaging chat is on. `chat` (e.g. `tg:42`) is itself the
    /// key of its first session, used until the chat switches to another one.
    pub fn active_key(&self, chat: &str) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT key FROM chat_active WHERE chat = ?1", params![chat], |r| r.get(0))
            .optional()?
            // `hx chat` can rename the session out of this chat.
            .filter(|key: &String| in_chat(chat, key))
            .unwrap_or_else(|| chat.to_string()))
    }

    pub fn set_active_key(&mut self, chat: &str, key: &str) -> Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO chat_active (chat, key) VALUES (?1, ?2)", params![chat, key])?;
        Ok(())
    }

    /// Sessions belonging to one messaging chat, newest first.
    pub fn list_chat(&self, chat: &str) -> Result<Vec<SessionRow>> {
        Ok(self.list()?.into_iter().filter(|r| in_chat(chat, &r.key)).collect())
    }

    /// Rename a session key. Refuses to overwrite an existing key.
    pub fn rename(&mut self, from_key: &str, to_key: &str) -> Result<()> {
        if from_key == to_key {
            return Ok(());
        }
        let Some(row) = self.find(from_key)? else {
            anyhow::bail!("no session `{from_key}`");
        };
        if self.exists(to_key)? {
            anyhow::bail!("session `{to_key}` already exists");
        }
        let tx = self.conn.transaction()?;
        tx.execute("UPDATE sessions SET key = ?1, updated = ?2 WHERE id = ?3", params![to_key, now_ts(), row.id])?;
        tx.execute("UPDATE chat_active SET key = ?1 WHERE key = ?2", params![to_key, from_key])?;
        tx.commit()?;
        Ok(())
    }

    /// Delete a session and its messages. Returns false when the key is unknown.
    pub fn delete(&mut self, key: &str) -> Result<bool> {
        let Some(row) = self.find(key)? else {
            return Ok(false);
        };
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM messages WHERE session_id = ?1", params![row.id])?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![row.id])?;
        tx.execute("DELETE FROM chat_active WHERE key = ?1", params![key])?;
        tx.commit()?;
        Ok(true)
    }

    /// Map a user-typed session name to its stored key. `hx run/chat
    /// --session S` store under `cli:S`, while `hx sessions` prints full keys
    /// (`cli:S`, `tg:123`, ...): an exact key wins, a bare name falls back to
    /// `cli:`, and an unknown name is returned unchanged.
    pub fn resolve_key(&self, name: &str) -> Result<String> {
        if self.find(name)?.is_some() {
            return Ok(name.to_string());
        }
        let cli = format!("cli:{name}");
        if self.find(&cli)?.is_some() {
            return Ok(cli);
        }
        Ok(name.to_string())
    }

    pub fn reset(&mut self, key: &str) -> Result<usize> {
        let Some(id) = self
            .conn
            .query_row("SELECT id FROM sessions WHERE key = ?1", params![key], |r| r.get::<_, String>(0))
            .optional()?
        else {
            return Ok(0);
        };
        let n = self.conn.execute("DELETE FROM messages WHERE session_id = ?1", params![id])?;
        self.conn.execute(
            "UPDATE sessions SET turns = 0, input_tokens = 0, output_tokens = 0, cache_read = 0, cache_write = 0 WHERE id = ?1",
            params![id],
        )?;
        Ok(n)
    }
}

pub fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Session key for a CLI chat session name: `cli:<name>`.
/// A key that already carries a channel prefix (`cli:`, `tg:`, `slack:`)
/// is kept as typed so `/session tg:42` resumes a channel session.
pub fn cli_key(name: &str) -> String {
    let name = name.trim();
    if name.contains(':') {
        name.to_string()
    } else {
        format!("cli:{name}")
    }
}

/// The bare session name of a key: `cli:demo` → `demo`,
/// `tg:42` → `42`.
#[allow(dead_code)]
pub fn bare_name(key: &str) -> &str {
    key.split_once(':').map(|(_, n)| n).unwrap_or(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_messages_rewrites_history() {
        let db = std::env::temp_dir().join(format!("hx-session-{}.db", uuid::Uuid::new_v4()));
        let mut store = Store::open(&db).unwrap();
        let sid = store.session_id("cli:t", "m").unwrap();
        for i in 0..5 {
            store.append(&sid, &Message::user_text(format!("m{i}"))).unwrap();
        }
        let compacted = vec![Message::user_text("[conversation summary]\nx"), Message::user_text("m4")];
        store.replace_messages(&sid, &compacted).unwrap();
        let loaded = store.load(&sid).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(serde_json::to_string(&loaded).unwrap(), serde_json::to_string(&compacted).unwrap());
        drop(store);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn new_chat_key_hands_out_the_lowest_free_key() {
        let db = std::env::temp_dir().join(format!("hx-session-{}.db", uuid::Uuid::new_v4()));
        let mut store = Store::open(&db).unwrap();
        assert_eq!(store.new_chat_key(None).unwrap(), "cli:chat-1");
        store.session_id("cli:chat-1", "m").unwrap();
        assert_eq!(store.new_chat_key(None).unwrap(), "cli:chat-2");
        store.session_id("cli:chat-2", "m").unwrap();
        store.session_id("cli:chat-3", "m").unwrap();
        // a freed number is reused, so keys stay short
        store.delete("cli:chat-2").unwrap();
        assert_eq!(store.new_chat_key(None).unwrap(), "cli:chat-2");
        // the session being left is never handed straight back
        assert_eq!(store.new_chat_key(Some("cli:chat-2")).unwrap(), "cli:chat-4");
        drop(store);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn preview_uses_first_line_of_last_user_message() {
        let db = std::env::temp_dir().join(format!("hx-session-{}.db", uuid::Uuid::new_v4()));
        let mut store = Store::open(&db).unwrap();
        let sid = store.session_id("cli:p", "m").unwrap();
        assert_eq!(store.preview(&sid, 40).unwrap(), None);
        store.append(&sid, &Message::user_text("older question")).unwrap();
        store
            .append(
                &sid,
                &Message::user_text("\n  fix the build\nsecond line that must not show\n"),
            )
            .unwrap();
        assert_eq!(store.preview(&sid, 40).unwrap().as_deref(), Some("fix the build"));
        let long = "x".repeat(80);
        store.append(&sid, &Message::user_text(&long)).unwrap();
        let p = store.preview(&sid, 10).unwrap().unwrap();
        assert_eq!(p.chars().count(), 10);
        assert!(p.ends_with('…'));
        drop(store);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn load_with_ts_keeps_order_and_timestamps() {
        let db = std::env::temp_dir().join(format!("hx-session-{}.db", uuid::Uuid::new_v4()));
        let mut store = Store::open(&db).unwrap();
        let sid = store.session_id("cli:ts", "m").unwrap();
        for i in 0..3 {
            store.append(&sid, &Message::user_text(format!("m{i}"))).unwrap();
        }
        let rows = store.load_with_ts(&sid).unwrap();
        assert_eq!(rows.len(), 3);
        for (i, (msg, ts)) in rows.iter().enumerate() {
            let crate::model::Part::Text { text } = &msg.parts[0] else { panic!("text part") };
            assert_eq!(text, &format!("m{i}"));
            assert!(*ts > 0);
        }
        drop(store);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn rename_and_delete_session() {
        let db = std::env::temp_dir().join(format!("hx-session-{}.db", uuid::Uuid::new_v4()));
        let mut store = Store::open(&db).unwrap();
        let sid = store.session_id("cli:a", "m").unwrap();
        store.append(&sid, &Message::user_text("hi")).unwrap();
        store.session_id("cli:b", "m").unwrap();

        // an existing key cannot be overwritten
        assert!(store.rename("cli:a", "cli:b").is_err());
        assert_eq!(store.find("cli:a").unwrap().unwrap().messages, 1);
        // an unknown key cannot be renamed
        assert!(store.rename("cli:missing", "cli:c").is_err());
        // renaming to itself is a no-op
        store.rename("cli:a", "cli:a").unwrap();

        store.rename("cli:a", "cli:renamed").unwrap();
        assert!(store.find("cli:a").unwrap().is_none());
        let row = store.find("cli:renamed").unwrap().unwrap();
        assert_eq!(row.messages, 1);
        assert_eq!(store.load(&row.id).unwrap().len(), 1);

        assert!(store.delete("cli:renamed").unwrap());
        assert!(!store.delete("cli:renamed").unwrap());
        assert!(store.find("cli:renamed").unwrap().is_none());
        assert_eq!(store.load(&row.id).unwrap().len(), 0);
        assert!(store.exists("cli:b").unwrap());
        assert!(!store.exists("cli:renamed").unwrap());
        drop(store);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn title_set_clear_and_read_back() {
        let db = std::env::temp_dir().join(format!("hx-session-{}.db", uuid::Uuid::new_v4()));
        let mut store = Store::open(&db).unwrap();
        store.session_id("cli:ti", "m").unwrap();
        // no title until one is set
        assert_eq!(store.title("cli:ti").unwrap(), None);
        assert_eq!(store.find("cli:ti").unwrap().unwrap().title, "");

        store.set_title("cli:ti", "  fix the build  ").unwrap();
        assert_eq!(store.title("cli:ti").unwrap().as_deref(), Some("fix the build"));
        assert_eq!(store.find("cli:ti").unwrap().unwrap().title, "fix the build");
        assert_eq!(store.list().unwrap()[0].title, "fix the build");

        // clearing stores the empty string back
        store.set_title("cli:ti", "").unwrap();
        assert_eq!(store.title("cli:ti").unwrap(), None);
        // unknown session keys fail, they never create one
        assert!(store.set_title("cli:missing", "x").is_err());

        drop(store);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn resolve_key_prefers_exact_then_cli_prefix() {
        let db = std::env::temp_dir().join(format!("hx-session-{}.db", uuid::Uuid::new_v4()));
        let mut store = Store::open(&db).unwrap();
        store.session_id("cli:s1", "m").unwrap();
        store.session_id("tg:42", "m").unwrap();
        assert_eq!(store.resolve_key("s1").unwrap(), "cli:s1");
        assert_eq!(store.resolve_key("cli:s1").unwrap(), "cli:s1");
        assert_eq!(store.resolve_key("tg:42").unwrap(), "tg:42");
        assert_eq!(store.resolve_key("nope").unwrap(), "nope");
        drop(store);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn active_session_follows_rename_and_delete() {
        let db = std::env::temp_dir().join(format!("hx-session-{}.db", uuid::Uuid::new_v4()));
        let mut store = Store::open(&db).unwrap();
        assert_eq!(store.active_key("tg:1").unwrap(), "tg:1");
        store.session_id("tg:1:a", "m").unwrap();
        store.set_active_key("tg:1", "tg:1:a").unwrap();
        store.rename("tg:1:a", "tg:1:b").unwrap();
        assert_eq!(store.active_key("tg:1").unwrap(), "tg:1:b");
        store.delete("tg:1:b").unwrap();
        assert_eq!(store.active_key("tg:1").unwrap(), "tg:1");
        store.session_id("tg:1:c", "m").unwrap();
        store.set_active_key("tg:1", "tg:1:c").unwrap();
        store.rename("tg:1:c", "cli:c").unwrap();
        assert_eq!(store.active_key("tg:1").unwrap(), "tg:1", "never a session outside the chat");
        let _ = std::fs::remove_file(&db);
    }
}
