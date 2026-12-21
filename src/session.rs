use crate::model::{Message, Usage};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub struct Store {
    conn: Connection,
}

#[derive(Clone, Debug)]
pub struct SessionRow {
    #[allow(dead_code)]
    pub id: String,
    pub key: String,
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
            "#,
        )?;
        Ok(Store { conn })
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
        let mut stmt = self.conn.prepare("SELECT parts FROM messages WHERE session_id = ?1 ORDER BY id ASC")?;
        let rows = stmt.query_map(params![session_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row?;
            if let Ok(msg) = serde_json::from_str::<Message>(&raw) {
                out.push(msg);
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
            "SELECT s.id, s.key, s.model, s.created, s.updated, s.turns, s.input_tokens, s.output_tokens,
                    s.cache_read, s.cache_write,
                    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id)
             FROM sessions s ORDER BY s.updated DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SessionRow {
                id: r.get(0)?,
                key: r.get(1)?,
                model: r.get(2)?,
                created: r.get(3)?,
                updated: r.get(4)?,
                turns: r.get(5)?,
                input: r.get(6)?,
                output: r.get(7)?,
                cache_read: r.get(8)?,
                cache_write: r.get(9)?,
                messages: r.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn find(&self, key: &str) -> Result<Option<SessionRow>> {
        Ok(self.list()?.into_iter().find(|s| s.key == key))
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
