//! What goes over the wire to the web UI. Only these DTOs are serialized:
//! never `ResolvedModel` (it carries the api key) or `Config`.

use crate::agent::AgentEvent;
use crate::diff::{FileDiff, Kind};
use crate::guard::ApprovalRequest;
use crate::model::{Message, Part, Role, Usage};
use serde::Serialize;

/// One event of a running turn, as the UI sees it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiEvent {
    TurnStart { turn_id: String, prompt: String, images: usize },
    TextDelta { text: String },
    /// `id` is per turn: `AgentEvent` carries none, so the runner numbers them.
    ToolStart { id: u64, name: String, detail: String },
    ToolEnd { id: u64, name: String, ok: bool, preview: String, output: String, diff: Option<WireDiff> },
    Context { used: usize },
    Warning { message: String },
    Steered { text: String },
    Title { title: String },
    /// The permission mode changed (it applies to every session of this window).
    Mode { mode: &'static str },
    /// A manual compaction ended; `message` is its one-line report or error.
    Compacted { ok: bool, message: String },
    Approval(Approval),
    /// `allow` is None when the agent stopped waiting (guardrail timeout).
    ApprovalResolved { id: String, allow: Option<bool> },
    TurnEnd(TurnEnd),
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Approval {
    pub id: String,
    pub tool: String,
    pub summary: String,
    pub reason: String,
    pub detail: String,
    pub credential: bool,
    pub guardrail: bool,
    pub timeout_secs: u64,
    pub default_allow: bool,
    pub diff: Option<WireDiff>,
}

impl Approval {
    pub fn from_request(id: String, req: &ApprovalRequest) -> Self {
        Approval {
            id,
            tool: req.tool.clone(),
            summary: req.summary.clone(),
            reason: req.reason.clone(),
            detail: req.detail.clone(),
            credential: req.credential,
            guardrail: req.guardrail,
            timeout_secs: req.timeout_secs,
            default_allow: req.default_allow,
            diff: req.diff.as_ref().map(WireDiff::from),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TurnEnd {
    pub turn_id: String,
    pub ok: bool,
    pub cancelled: bool,
    pub error: Option<String>,
    pub usage: Option<Usage>,
    pub steps: usize,
    pub elapsed_ms: u64,
    pub step_limit_hit: bool,
    pub truncated: bool,
}

// `Usage` has no PartialEq; compare by fields for tests.
impl PartialEq for Usage {
    fn eq(&self, o: &Self) -> bool {
        (self.input, self.output, self.cache_read, self.cache_write) == (o.input, o.output, o.cache_read, o.cache_write)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WireDiff {
    pub created: bool,
    pub added: usize,
    pub removed: usize,
    pub lines: Vec<WireLine>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WireLine {
    pub no: usize,
    pub kind: &'static str,
    pub text: String,
}

impl From<&FileDiff> for WireDiff {
    fn from(d: &FileDiff) -> Self {
        WireDiff {
            created: d.created,
            added: d.added,
            removed: d.removed,
            lines: d
                .lines
                .iter()
                .map(|l| WireLine {
                    no: l.no,
                    kind: match l.kind {
                        Kind::Same => "same",
                        Kind::Add => "add",
                        Kind::Del => "del",
                        Kind::Gap => "gap",
                    },
                    text: l.text.clone(),
                })
                .collect(),
        }
    }
}

/// An event tagged with its session and its place in the stream.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Envelope {
    pub seq: u64,
    pub session: String,
    #[serde(flatten)]
    pub event: UiEvent,
}

/// Numbers tool calls within one turn. Tools run one at a time, but a
/// `ToolEnd` is matched to the oldest open call of the same name anyway.
#[derive(Default)]
pub struct ToolIds {
    next: u64,
    open: Vec<(u64, String)>,
}

impl ToolIds {
    pub fn map(&mut self, ev: AgentEvent) -> UiEvent {
        match ev {
            AgentEvent::TextDelta(text) => UiEvent::TextDelta { text },
            AgentEvent::ToolStart { name, detail } => {
                self.next += 1;
                self.open.push((self.next, name.clone()));
                UiEvent::ToolStart { id: self.next, name, detail }
            }
            AgentEvent::ToolEnd { name, ok, preview, output, diff } => {
                let id = match self.open.iter().position(|(_, n)| *n == name) {
                    Some(i) => self.open.remove(i).0,
                    None => {
                        self.next += 1;
                        self.next
                    }
                };
                UiEvent::ToolEnd { id, name, ok, preview, output, diff: diff.as_ref().map(WireDiff::from) }
            }
            AgentEvent::ContextUpdate { used } => UiEvent::Context { used },
            AgentEvent::Warning(message) => UiEvent::Warning { message },
            AgentEvent::Steered { text } => UiEvent::Steered { text },
            AgentEvent::Title(title) => UiEvent::Title { title },
        }
    }
}

/// A session row for the sidebar.
#[derive(Clone, Debug, Serialize)]
pub struct SessionDto {
    pub key: String,
    pub title: String,
    pub preview: String,
    pub model: String,
    pub updated: i64,
    pub messages: i64,
    pub turns: i64,
    pub input: i64,
    pub output: i64,
    pub busy: bool,
}

/// A stored message, trimmed for display: image bytes are left out.
#[derive(Clone, Debug, Serialize)]
pub struct MessageDto {
    pub role: &'static str,
    pub parts: Vec<PartDto>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PartDto {
    Text { text: String },
    ToolUse { id: String, name: String, input: String },
    ToolResult { id: String, content: String, is_error: bool },
    Image { media_type: String },
}

/// Longest tool result sent with the history.
const MAX_RESULT: usize = 20_000;

impl From<&Message> for MessageDto {
    fn from(m: &Message) -> Self {
        MessageDto {
            role: match m.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            },
            parts: m
                .parts
                .iter()
                .map(|p| match p {
                    Part::Text { text } => PartDto::Text { text: text.clone() },
                    Part::ToolUse { id, name, input } => PartDto::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        input: serde_json::to_string_pretty(input).unwrap_or_default(),
                    },
                    Part::ToolResult { id, content, is_error } => PartDto::ToolResult {
                        id: id.clone(),
                        content: crate::session::clip_chars(content, MAX_RESULT),
                        is_error: *is_error,
                    },
                    Part::Image { media_type, .. } => PartDto::Image { media_type: media_type.clone() },
                })
                .collect(),
        }
    }
}

/// One entry of the model picker.
#[derive(Clone, Debug, Serialize)]
pub struct ModelDto {
    pub label: String,
    pub preset: String,
    pub model: String,
    pub provider: String,
    pub current: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(event: UiEvent) -> serde_json::Value {
        serde_json::to_value(Envelope { seq: 7, session: "cli:a".into(), event }).unwrap()
    }

    #[test]
    fn events_serialize_flat_with_a_type_tag() {
        assert_eq!(
            env(UiEvent::TextDelta { text: "hi".into() }),
            json!({"seq": 7, "session": "cli:a", "type": "text_delta", "text": "hi"})
        );
        assert_eq!(
            env(UiEvent::TurnStart { turn_id: "t".into(), prompt: "p".into(), images: 1 }),
            json!({"seq": 7, "session": "cli:a", "type": "turn_start", "turn_id": "t", "prompt": "p", "images": 1})
        );
        assert_eq!(
            env(UiEvent::ToolStart { id: 1, name: "bash".into(), detail: "ls".into() }),
            json!({"seq": 7, "session": "cli:a", "type": "tool_start", "id": 1, "name": "bash", "detail": "ls"})
        );
        assert_eq!(
            env(UiEvent::ToolEnd { id: 1, name: "bash".into(), ok: true, preview: "a".into(), output: "a\nb".into(), diff: None }),
            json!({"seq": 7, "session": "cli:a", "type": "tool_end", "id": 1, "name": "bash", "ok": true, "preview": "a", "output": "a\nb", "diff": null})
        );
        assert_eq!(env(UiEvent::Context { used: 5 })["type"], "context");
        assert_eq!(env(UiEvent::Warning { message: "w".into() })["message"], "w");
        assert_eq!(env(UiEvent::Steered { text: "s".into() })["type"], "steered");
        assert_eq!(env(UiEvent::Title { title: "T".into() })["title"], "T");
        assert_eq!(
            env(UiEvent::ApprovalResolved { id: "x".into(), allow: None }),
            json!({"seq": 7, "session": "cli:a", "type": "approval_resolved", "id": "x", "allow": null})
        );
    }

    #[test]
    fn approval_and_turn_end_serialize_their_fields() {
        let req = ApprovalRequest {
            tool: "bash".into(),
            summary: "rm x".into(),
            reason: "shell".into(),
            credential: false,
            guardrail: true,
            timeout_secs: 30,
            default_allow: false,
            detail: "rm x".into(),
            diff: None,
        };
        let v = env(UiEvent::Approval(Approval::from_request("a1".into(), &req)));
        assert_eq!(v["type"], "approval");
        assert_eq!(v["id"], "a1");
        assert_eq!(v["tool"], "bash");
        assert_eq!(v["guardrail"], true);
        assert_eq!(v["timeout_secs"], 30);
        assert_eq!(v["diff"], serde_json::Value::Null);

        let end = TurnEnd {
            turn_id: "t".into(),
            ok: true,
            cancelled: false,
            error: None,
            usage: Some(Usage { input: 10, output: 2, cache_read: 5, cache_write: 0 }),
            steps: 1,
            elapsed_ms: 1500,
            step_limit_hit: false,
            truncated: false,
        };
        let v = env(UiEvent::TurnEnd(end));
        assert_eq!(v["type"], "turn_end");
        assert_eq!(v["usage"]["input"], 10);
        assert_eq!(v["usage"]["cache_read"], 5);
        assert_eq!(v["elapsed_ms"], 1500);
    }

    #[test]
    fn agent_events_map_and_tool_ids_pair_up() {
        let mut ids = ToolIds::default();
        assert_eq!(ids.map(AgentEvent::TextDelta("x".into())), UiEvent::TextDelta { text: "x".into() });
        let s1 = ids.map(AgentEvent::ToolStart { name: "read_file".into(), detail: "a".into() });
        let s2 = ids.map(AgentEvent::ToolStart { name: "bash".into(), detail: "ls".into() });
        assert!(matches!(s1, UiEvent::ToolStart { id: 1, .. }));
        assert!(matches!(s2, UiEvent::ToolStart { id: 2, .. }));
        let e = ids.map(AgentEvent::ToolEnd { name: "bash".into(), ok: true, preview: String::new(), output: String::new(), diff: None });
        assert!(matches!(e, UiEvent::ToolEnd { id: 2, .. }));
        let e = ids.map(AgentEvent::ToolEnd { name: "read_file".into(), ok: false, preview: String::new(), output: String::new(), diff: None });
        assert!(matches!(e, UiEvent::ToolEnd { id: 1, ok: false, .. }));
        assert_eq!(ids.map(AgentEvent::ContextUpdate { used: 3 }), UiEvent::Context { used: 3 });
        assert_eq!(ids.map(AgentEvent::Warning("w".into())), UiEvent::Warning { message: "w".into() });
        assert_eq!(ids.map(AgentEvent::Title("t".into())), UiEvent::Title { title: "t".into() });
    }

    #[test]
    fn history_leaves_image_bytes_out() {
        let m = Message::user_with_images("look", vec![Part::Image { media_type: "image/png".into(), data: "AAAA".into() }]);
        let v = serde_json::to_value(MessageDto::from(&m)).unwrap();
        assert_eq!(v, json!({"role": "user", "parts": [{"type": "text", "text": "look"}, {"type": "image", "media_type": "image/png"}]}));
    }
}
