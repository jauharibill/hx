//! What the chat log shows, built from stored history and live [`UiEvent`]s.
//! A straight port of `renderHistory()` / `apply()` in `assets/desktop/app.js`,
//! kept free of GPUI so it can be unit-tested.

use crate::desktop::wire::{Approval, TurnEnd, UiEvent, WireDiff};
use crate::model::{Message, Part, Role};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub enum ToolState {
    Running,
    Done(String),
    Failed,
    NoResult,
}

#[derive(Clone, Debug)]
pub struct DiffLine {
    pub kind: &'static str,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Tool {
    pub name: String,
    pub detail: String,
    pub state: ToolState,
    pub output: String,
    pub diff: Option<Vec<DiffLine>>,
    pub open: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NoteKind {
    Plain,
    Warn,
    Err,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ApprovalState {
    Pending,
    Done(&'static str),
}

#[derive(Clone, Debug)]
pub struct Card {
    pub approval: Approval,
    pub state: ApprovalState,
    pub shown_at: std::time::Instant,
}

#[derive(Clone, Debug)]
pub enum Item {
    You { text: String, images: usize },
    Hx { text: String },
    Tool(Tool),
    Note { text: String, kind: NoteKind },
    Usage(String),
    Approval(Card),
}

/// The log of one open session.
#[derive(Default)]
pub struct Log {
    pub items: Vec<Item>,
    /// Index of the assistant text a `text_delta` appends to.
    text: Option<usize>,
    /// Live tool id -> item index.
    tools: HashMap<u64, usize>,
    pub context: usize,
    pub title: Option<String>,
}

fn diff_lines(d: &WireDiff) -> Vec<DiffLine> {
    let mut out = Vec::new();
    if d.created {
        out.push(DiffLine { kind: "gap", text: "new file".into() });
    }
    for l in &d.lines {
        let sign = match l.kind {
            "add" => "+",
            "del" => "-",
            _ => " ",
        };
        let text = if l.kind == "gap" { "…".to_string() } else { format!("{sign}{}", l.text) };
        out.push(DiffLine { kind: l.kind, text });
    }
    out
}

fn line_count(s: &str) -> usize {
    if s.is_empty() {
        0
    } else {
        s.trim_end_matches('\n').split('\n').count()
    }
}

fn finish(t: &mut Tool, ok: bool, output: &str, diff: Option<Vec<DiffLine>>, added_removed: Option<(usize, usize)>) {
    t.state = if !ok {
        ToolState::Failed
    } else if let Some((a, r)) = added_removed {
        ToolState::Done(format!("+{a} \u{2212}{r}"))
    } else {
        match line_count(output) {
            0 => ToolState::Done("done".into()),
            1 => ToolState::Done("1 line".into()),
            n => ToolState::Done(format!("{n} lines")),
        }
    };
    if diff.is_some() {
        t.open = true;
        t.diff = diff;
    } else {
        t.output = output.to_string();
    }
}

pub fn usage_line(end: &TurnEnd) -> Option<String> {
    let u = end.usage.as_ref()?;
    let cache = if u.input > 0 { (u.cache_read as f64 / u.input as f64 * 100.0).round() as u64 } else { 0 };
    let secs = (end.elapsed_ms as f64 / 1000.0).max(0.1);
    let mut s = format!(
        "{secs:.1}s · {} step{} · in {} / out {} tokens · cache {cache}%",
        end.steps,
        if end.steps == 1 { "" } else { "s" },
        u.input,
        u.output
    );
    if end.truncated {
        s.push_str(" · truncated");
    }
    Some(s)
}

impl Log {
    pub fn clear(&mut self) {
        *self = Log::default();
    }

    /// Rebuild the log from stored messages.
    pub fn load(&mut self, messages: &[Message], context: usize) {
        self.clear();
        self.context = context;
        let mut calls: HashMap<String, usize> = HashMap::new();
        for m in messages {
            match m.role {
                Role::User => {
                    let mut texts = Vec::new();
                    let mut imgs = 0;
                    for p in &m.parts {
                        match p {
                            Part::Text { text } => texts.push(text.clone()),
                            Part::Image { .. } => imgs += 1,
                            Part::ToolResult { id, content, is_error } => {
                                if let Some(&i) = calls.get(id) {
                                    if let Item::Tool(t) = &mut self.items[i] {
                                        let pending = t.diff.take();
                                        let ar = pending.as_ref().map(|d| {
                                            (d.iter().filter(|l| l.kind == "add").count(), d.iter().filter(|l| l.kind == "del").count())
                                        });
                                        let content = crate::session::clip_chars(content, 20_000);
                                        if *is_error {
                                            finish(t, false, &content, None, None);
                                        } else {
                                            finish(t, true, &content, pending, ar);
                                        }
                                        t.open = false;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if !texts.is_empty() || imgs > 0 {
                        self.items.push(Item::You { text: texts.join("\n"), images: imgs });
                    }
                }
                Role::Assistant => {
                    for p in &m.parts {
                        match p {
                            Part::Text { text } if !text.trim().is_empty() => self.items.push(Item::Hx { text: text.clone() }),
                            Part::ToolUse { id, name, input } => {
                                calls.insert(id.clone(), self.items.len());
                                self.items.push(Item::Tool(stored_tool(name, input)));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        for it in &mut self.items {
            if let Item::Tool(t) = it {
                if t.state == ToolState::Running {
                    t.state = ToolState::NoResult;
                }
            }
        }
    }

    /// Apply one live event. Returns true when the log should scroll down.
    pub fn apply(&mut self, ev: &UiEvent) -> bool {
        match ev {
            UiEvent::TurnStart { prompt, images, .. } => {
                self.items.push(Item::You { text: prompt.clone(), images: *images });
                self.text = None;
                self.tools.clear();
            }
            UiEvent::TextDelta { text } => {
                match self.text.and_then(|i| self.items.get_mut(i)) {
                    Some(Item::Hx { text: buf }) => buf.push_str(text),
                    _ => {
                        self.text = Some(self.items.len());
                        self.items.push(Item::Hx { text: text.clone() });
                    }
                }
            }
            UiEvent::ToolStart { id, name, detail } => {
                self.text = None;
                self.tools.insert(*id, self.items.len());
                self.items.push(Item::Tool(Tool {
                    name: name.clone(),
                    detail: detail.clone(),
                    state: ToolState::Running,
                    output: String::new(),
                    diff: None,
                    open: false,
                }));
            }
            UiEvent::ToolEnd { id, name, ok, preview, output, diff } => {
                let i = match self.tools.get(id) {
                    Some(&i) => i,
                    None => {
                        self.items.push(Item::Tool(Tool {
                            name: name.clone(),
                            detail: String::new(),
                            state: ToolState::Running,
                            output: String::new(),
                            diff: None,
                            open: false,
                        }));
                        self.items.len() - 1
                    }
                };
                if let Some(Item::Tool(t)) = self.items.get_mut(i) {
                    let out = if output.is_empty() { preview } else { output };
                    let ar = diff.as_ref().map(|d| (d.added, d.removed));
                    finish(t, *ok, out, diff.as_ref().map(diff_lines), ar);
                }
            }
            UiEvent::Context { used } => {
                self.context = *used;
                return false;
            }
            UiEvent::Warning { message } => self.items.push(Item::Note { text: message.clone(), kind: NoteKind::Warn }),
            UiEvent::Steered { text } => self.items.push(Item::You { text: text.clone(), images: 0 }),
            UiEvent::Title { title } => {
                self.title = Some(title.clone());
                return false;
            }
            UiEvent::Mode { .. } => return false,
            UiEvent::Compacted { ok, message } => self.items.push(Item::Note {
                text: message.clone(),
                kind: if *ok { NoteKind::Plain } else { NoteKind::Err },
            }),
            UiEvent::Approval(a) => {
                let known = self.items.iter().any(|it| matches!(it, Item::Approval(c) if c.approval.id == a.id));
                if !known {
                    self.items.push(Item::Approval(Card { approval: a.clone(), state: ApprovalState::Pending, shown_at: std::time::Instant::now() }));
                }
            }
            UiEvent::ApprovalResolved { id, allow } => {
                for it in &mut self.items {
                    if let Item::Approval(c) = it {
                        if &c.approval.id == id {
                            c.state = ApprovalState::Done(match allow {
                                Some(true) => "Allowed",
                                Some(false) => "Denied",
                                None => "Timed out",
                            });
                        }
                    }
                }
                return false;
            }
            UiEvent::TurnEnd(end) => {
                self.text = None;
                if let Some(e) = &end.error {
                    if end.cancelled {
                        self.items.push(Item::Note { text: format!("Stopped ({e})"), kind: NoteKind::Plain });
                    } else {
                        self.items.push(Item::Note { text: format!("Error: {e}"), kind: NoteKind::Err });
                    }
                }
                if let Some(u) = usage_line(end) {
                    self.items.push(Item::Usage(u));
                }
                if end.step_limit_hit {
                    self.items.push(Item::Note {
                        text: "Step limit reached. The job may be unfinished; send \u{201c}continue\u{201d} to go on.".into(),
                        kind: NoteKind::Warn,
                    });
                }
                for it in &mut self.items {
                    if let Item::Approval(c) = it {
                        if c.state == ApprovalState::Pending {
                            c.state = ApprovalState::Done("Expired");
                        }
                    }
                }
            }
        }
        true
    }

    pub fn pending_approval(&self) -> bool {
        self.items.iter().any(|it| matches!(it, Item::Approval(c) if c.state == ApprovalState::Pending))
    }
}

/// A stored tool call: name what it acted on; show an edit as a diff.
fn stored_tool(name: &str, input: &serde_json::Value) -> Tool {
    let o = input.as_object();
    let main = ["command", "path", "url", "note"]
        .iter()
        .find_map(|k| o.and_then(|o| o.get(*k)).and_then(|v| v.as_str()));
    let detail = main.map(|m| m.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default();
    let mut t = Tool { name: name.to_string(), detail, state: ToolState::Running, output: String::new(), diff: None, open: false };
    let s = |k: &str| o.and_then(|o| o.get(k)).and_then(|v| v.as_str());
    if let (true, Some(old), Some(new)) = (name == "edit_file", s("old_text"), s("new_text")) {
        let rows = |t: &str, kind: &'static str| -> Vec<DiffLine> {
            if t.is_empty() {
                return vec![];
            }
            t.trim_end_matches('\n').split('\n').map(|l| DiffLine { kind, text: l.to_string() }).collect()
        };
        let mut d = rows(old, "del");
        d.extend(rows(new, "add"));
        for l in &mut d {
            l.text = format!("{}{}", if l.kind == "add" { "+" } else { "-" }, l.text);
        }
        t.diff = Some(d);
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_text_then_tools() {
        let mut log = Log::default();
        log.apply(&UiEvent::TurnStart { turn_id: "t".into(), prompt: "hi".into(), images: 0 });
        log.apply(&UiEvent::TextDelta { text: "Hel".into() });
        log.apply(&UiEvent::TextDelta { text: "lo".into() });
        log.apply(&UiEvent::ToolStart { id: 1, name: "bash".into(), detail: "ls".into() });
        log.apply(&UiEvent::ToolEnd { id: 1, name: "bash".into(), ok: true, preview: String::new(), output: "a\nb\n".into(), diff: None });
        log.apply(&UiEvent::TextDelta { text: "done".into() });
        assert_eq!(log.items.len(), 4);
        assert!(matches!(&log.items[1], Item::Hx { text } if text == "Hello"));
        assert!(matches!(&log.items[2], Item::Tool(t) if t.state == ToolState::Done("2 lines".into())));
        assert!(matches!(&log.items[3], Item::Hx { text } if text == "done"));
    }

    #[test]
    fn stored_edit_becomes_a_diff() {
        let t = stored_tool("edit_file", &serde_json::json!({"path": "a.rs", "old_text": "x\n", "new_text": "y\nz"}));
        assert_eq!(t.detail, "a.rs");
        let d = t.diff.unwrap();
        assert_eq!(d.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["-x", "+y", "+z"]);
    }
}
