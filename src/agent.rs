use crate::guard::{self, Approver, Decision, PermissionMode};
use crate::model::{estimate_tokens, Message, Part, Request, Role, StreamEvent, Usage};
use crate::provider::Provider;
use crate::tools::{ToolRegistry, ToolResult};
use anyhow::Result;
use futures_util::StreamExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Agent {
    provider: Arc<dyn Provider>,
    model: String,
    system: String,
    tools: ToolRegistry,
    allow_shell: bool,
    mode: PermissionMode,
    max_steps: usize,
    max_tokens: u32,
    context_budget: usize,
    image_history_keep: usize,
    /// Summarise the history instead of dropping it when it grows too big.
    auto_compact: bool,
    /// Fraction of the budget that triggers a compaction.
    compact_threshold: f64,
    /// How many recent messages survive a compaction untouched.
    compact_keep_recent: usize,
}

/// One-line summary of what a tool call does, shown next to its name in the
/// log: the shell command, the file path, the URL, ... Falls back to the
/// compact JSON input for tools without a known key (MCP tools).
pub fn tool_detail(name: &str, input: &serde_json::Value) -> String {
    let s = |k: &str| input.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let d = match name {
        "bash" => s("command"),
        "read_file" | "write_file" | "edit_file" => s("path"),
        "web_fetch" => s("url"),
        "remember" => s("note"),
        _ => None,
    };
    let d = d.unwrap_or_else(|| match input {
        serde_json::Value::Object(m) if m.is_empty() => String::new(),
        serde_json::Value::Null => String::new(),
        v => v.to_string(),
    });
    let flat = d.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::session::clip_chars(&flat, 200)
}

#[derive(Clone, Debug, PartialEq)]
pub enum AgentEvent {
    TextDelta(String),
    ToolStart { name: String, detail: String },
    /// `preview` is a one-line clip of the result; `output` keeps the
    /// (clipped) multi-line result for the expanded log view.
    ToolEnd { name: String, ok: bool, preview: String, output: String },
    /// Live context estimate while a turn is running: the token count the
    /// next provider request would carry. No text — the renderer just
    /// repaints the meter from it. The REPL maps `used` against the window.
    ContextUpdate { used: usize },
    /// Non-fatal notice for the user (step limit reached, reply truncated, ...).
    Warning(String),
}

#[derive(Debug)]
pub struct TurnOutcome {
    pub usage: Usage,
    pub steps: usize,
    pub elapsed: std::time::Duration,
    /// The tool-round budget ran out before the model stopped calling tools,
    /// so the turn ended with a forced summary instead of finished work.
    pub step_limit_hit: bool,
    /// At least one provider round was cut off at `max_tokens`.
    pub truncated: bool,
}

/// Injected as a user message when `max_steps` is exhausted: one last round, tools off.
const STEP_LIMIT_PROMPT: &str =
    "[hx] tool step limit reached. Do not call tools; summarize what you found and finish.";

/// Injected as a user message when the provider cut a reply off at `max_tokens`.
const TRUNCATION_CONTINUE_PROMPT: &str =
    "[hx] your previous reply was cut off at max_tokens. Continue exactly where you stopped; \
     do not repeat what you already wrote.";

/// Give up after this many truncated rounds in a row instead of burning the whole step budget.
const MAX_CONSECUTIVE_TRUNCATIONS: usize = 3;

impl Agent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn Provider>,
        model: String,
        system: String,
        tools: ToolRegistry,
        allow_shell: bool,
        max_steps: usize,
        max_tokens: u32,
        context_budget: usize,
    ) -> Self {
        Agent {
            provider,
            model,
            system,
            tools,
            allow_shell,
            mode: PermissionMode::Plan,
            max_steps,
            max_tokens,
            context_budget,
            image_history_keep: 2,
            auto_compact: true,
            compact_threshold: 0.8,
            compact_keep_recent: 6,
        }
    }

    /// Enable automatic context compaction.
    pub fn with_auto_compact(mut self, enabled: bool, threshold: f64, keep_recent: usize) -> Self {
        self.auto_compact = enabled;
        self.compact_threshold = threshold.clamp(0.1, 1.0);
        self.compact_keep_recent = keep_recent.max(1);
        self
    }

    pub fn with_mode(mut self, mode: PermissionMode) -> Self {
        self.mode = mode;
        self
    }

    /// How many recent images stay inline in history (older ones are dropped).
    pub fn with_image_history_keep(mut self, keep: usize) -> Self {
        self.image_history_keep = keep;
        self
    }

    /// Run one user turn without an interactive approver (permission asks are denied).
    #[allow(dead_code)]
    pub async fn turn(&self, history: &mut Vec<Message>, user_input: &str, emit: &mut (dyn FnMut(AgentEvent) + Send)) -> Result<TurnOutcome> {
        self.turn_with(history, user_input, emit, None).await
    }

    /// Run one user turn with optional interactive approval for guarded tool calls.
    pub async fn turn_with(
        &self,
        history: &mut Vec<Message>,
        user_input: &str,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Option<&Approver>,
    ) -> Result<TurnOutcome> {
        self.run_turn(history, Message::user_text(user_input), user_input, emit, approver).await
    }

    /// Same as [`Agent::turn_with`], but the user message carries image parts.
    pub async fn turn_with_images(
        &self,
        history: &mut Vec<Message>,
        user_input: &str,
        images: Vec<Part>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Option<&Approver>,
    ) -> Result<TurnOutcome> {
        let msg = if images.is_empty() {
            Message::user_text(user_input)
        } else {
            Message::user_with_images(user_input, images)
        };
        self.run_turn(history, msg, user_input, emit, approver).await
    }

    /// Compact the history when it grows past the configured share of the budget.
    ///
    /// Returns true when a compaction happened. The old messages are replaced
    /// by a summary, so the conversation continues instead of being cut off.
    async fn compact_if_needed(
        &self,
        history: &mut Vec<Message>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<bool> {
        self.compact_history(history, emit, false).await
    }

    /// Compact the history now, ignoring the auto-compact flag and the
    /// threshold (used by the `/compact` command).
    pub async fn compact_now(
        &self,
        history: &mut Vec<Message>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<bool> {
        self.compact_history(history, emit, true).await
    }

    async fn compact_history(
        &self,
        history: &mut Vec<Message>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        force: bool,
    ) -> Result<bool> {
        if !force {
            if !self.auto_compact {
                return Ok(false);
            }
            let budget = self.context_budget;
            if budget == 0 {
                return Ok(false);
            }
            let trigger = (budget as f64 * self.compact_threshold) as usize;
            if estimate_tokens(history) <= trigger {
                return Ok(false);
            }
        }
        // Nothing to compact: the tail alone already fills the budget.
        let keep = self.compact_keep_recent;
        if history.len() <= keep {
            return Ok(false);
        }
        // Measured on the whole history, as the trigger above is.
        let pct = if self.context_budget > 0 {
            (estimate_tokens(history) * 100 / self.context_budget).min(999)
        } else {
            0
        };
        let split = history.len() - keep;
        let older: Vec<Message> = history[..split].to_vec();
        let recent = history.split_off(split);
        emit(AgentEvent::Warning(if force {
            format!("compacting {split} older messages into a summary")
        } else {
            format!("context at {pct}% of the budget — compacting {split} older messages")
        }));

        match self.summarize(&older).await {
            Some(summary) if !summary.trim().is_empty() => {
                let mut compacted = Vec::new();
                compacted.push(Message {
                    role: Role::User,
                    parts: vec![Part::Text { text: format!("[conversation summary]
{summary}") }],
                });
                compacted.extend(recent);
                *history = compacted;
                emit(AgentEvent::ContextUpdate { used: self.estimate_used(history) });
                Ok(true)
            }
            _ => {
                // The summary failed: keep the tail and drop the rest rather
                // than sending a request that is guaranteed to fail.
                let mut compacted = Vec::new();
                compacted.push(Message {
                    role: Role::User,
                    parts: vec![Part::Text {
                        text: format!("[earlier conversation omitted: {} messages]", split),
                    }],
                });
                compacted.extend(recent);
                *history = compacted;
                emit(AgentEvent::ContextUpdate { used: self.estimate_used(history) });
                Ok(true)
            }
        }
    }

    /// Ask the model for a compact summary of the given messages.
    async fn summarize(&self, messages: &[Message]) -> Option<String> {
        let transcript = render_transcript(messages);
        if transcript.trim().is_empty() {
            return None;
        }
        let system = "You compress conversation context. Write a dense summary that lets the \
                      assistant continue the work: decisions taken, facts learned, files touched, \
                      commands run, and what is still open. Keep concrete names, paths and values. \
                      No preamble, no questions, at most 400 words.";
        let req = Request {
            model: self.model.clone(),
            system: system.to_string(),
            messages: vec![Message::user_text(transcript)],
            tools: Vec::new(),
            max_tokens: self.max_tokens.min(2048),
        };
        let mut stream = self.provider.stream(req);
        let mut buf = String::new();
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(StreamEvent::Text(t)) => buf.push_str(&t),
                Ok(StreamEvent::Done(_)) | Err(_) => break,
                _ => {}
            }
        }
        let buf = buf.trim().to_string();
        if buf.is_empty() {
            None
        } else {
            Some(buf)
        }
    }

    /// Local estimate of how many tokens the current history + system prompt
    /// occupy: the context meter reads this before the provider has reported
    /// its own count.
    fn estimate_used(&self, history: &[Message]) -> usize {
        estimate_tokens(history) + estimate_tokens(&[Message::user_text(self.system.as_str())])
    }

    async fn run_turn(
        &self,
        history: &mut Vec<Message>,
        user_message: Message,
        user_input: &str,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Option<&Approver>,
    ) -> Result<TurnOutcome> {
        let started = Instant::now();
        history.push(user_message);
        let mut usage = Usage::default();
        let mut steps = 0;
        let mut finished = false;
        let mut step_limit_hit = false;
        let mut truncated = false;
        let mut consecutive_truncations = 0usize;

        // The context meter is fed while the turn runs, not only after it:
        // a local estimate before each provider round, and the count the
        // provider actually charged as soon as a round reports it.
        for step in 0..self.max_steps.max(1) {
            steps = step + 1;
            // Keep the context inside the budget: summarise the older part
            // first, and only drop old tool output when that is not enough.
            self.compact_if_needed(history, emit).await?;
            prune_history(history, self.context_budget);
            prune_images(history, self.image_history_keep);
            // The history may just have shrunk (compaction/pruning); let the
            // meter follow before the round goes out.
            emit(AgentEvent::ContextUpdate { used: self.estimate_used(history) });
            let mut specs = self.tools.specs(self.allow_shell);
            if self.mode == PermissionMode::Plan {
                specs.retain(|s| matches!(s.name.as_str(), "read_file" | "web_fetch"));
            }
            let (mut assistant_parts, round_usage, round_truncated) =
                self.request_round(history.as_slice(), specs, emit).await?;
            usage.add(&round_usage);
            if round_truncated {
                truncated = true;
                consecutive_truncations += 1;
                // Partial round: tool arguments may be cut mid-JSON, so keep only the text
                // and ask the model to continue instead of executing a half-formed call.
                assistant_parts.retain(|p| matches!(p, Part::Text { .. }));
                if assistant_parts.is_empty() {
                    return Err(anyhow::anyhow!(
                        "provider hit max_tokens={} before returning any content; raise [limits] max_tokens",
                        self.max_tokens
                    ));
                }
                if consecutive_truncations >= MAX_CONSECUTIVE_TRUNCATIONS {
                    return Err(anyhow::anyhow!(
                        "provider reply truncated at max_tokens={} {consecutive_truncations} rounds in a row; \
                         raise [limits] max_tokens",
                        self.max_tokens
                    ));
                }
                history.push(Message { role: Role::Assistant, parts: assistant_parts });
                history.push(Message::user_text(TRUNCATION_CONTINUE_PROMPT));
                emit(AgentEvent::Warning(format!(
                    "reply cut off at max_tokens={}; continuing",
                    self.max_tokens
                )));
                continue;
            }
            consecutive_truncations = 0;
            if assistant_parts.is_empty() {
                return Err(anyhow::anyhow!("provider returned an empty response"));
            }
            history.push(Message { role: Role::Assistant, parts: assistant_parts.clone() });
            if assistant_parts.iter().all(|p| matches!(p, Part::Text { .. })) {
                finished = true;
                break;
            }
            // execute tools
            let mut results: Vec<Part> = Vec::new();
            for p in &assistant_parts {
                let Part::ToolUse { id, name, input } = p else { continue };
                emit(AgentEvent::ToolStart { name: name.clone(), detail: tool_detail(name, input) });
                let res = match guard::check(self.mode, &self.tools.workdir, name, input, user_input) {
                    Decision::Allow => self.tools.execute(name, input, self.allow_shell).await,
                    Decision::Deny(reason) => ToolResult {
                        content: format!("guardrail: {reason}"),
                        is_error: true,
                    },
                    Decision::Ask(req) => {
                        let approved = match approver {
                            Some(approver) => approver(req.clone()).await,
                            None => false,
                        };
                        if approved {
                            self.tools.execute(name, input, self.allow_shell).await
                        } else {
                            let what = if req.credential { "credential access" } else { "tool access" };
                            ToolResult {
                                content: format!(
                                    "guardrail: {what} for `{name}` was not approved (ask permission). Ask the user to approve it, or to switch to yolo permission (`/permissions yolo` in chat, `--mode yolo` on the command line)."
                                ),
                                is_error: true,
                            }
                        }
                    }
                };
                let preview = crate::tools::clip(&res.content, 160).replace('\n', " ");
                let output = crate::tools::clip(&res.content, 4000);
                emit(AgentEvent::ToolEnd { name: name.clone(), ok: !res.is_error, preview, output });
                results.push(Part::ToolResult { id: id.clone(), content: res.content, is_error: res.is_error });
            }
            history.push(Message { role: Role::User, parts: results });
        }
        if !finished {
            // Tool-round budget exhausted: ask for one final summary with tools disabled.
            step_limit_hit = true;
            emit(AgentEvent::Warning(format!(
                "step limit reached after {steps} rounds ([limits] max_steps={}); the job may be incomplete",
                self.max_steps
            )));
            steps += 1;
            history.push(Message::user_text(STEP_LIMIT_PROMPT));
            prune_history(history, self.context_budget);
            prune_images(history, self.image_history_keep);
            let (assistant_parts, round_usage, _) = self.request_round(history.as_slice(), Vec::new(), emit).await?;
            usage.add(&round_usage);
            if assistant_parts.is_empty() {
                return Err(anyhow::anyhow!("provider returned an empty summary after max steps"));
            }
            history.push(Message { role: Role::Assistant, parts: assistant_parts });
        }
        Ok(TurnOutcome { usage, steps, elapsed: started.elapsed(), step_limit_hit, truncated })
    }

    /// Request one model round and return (parts, usage, truncated).
    /// `truncated` is true when the provider cut the reply off at `max_tokens`.
    /// Does not touch `history`; the caller decides what to keep.
    /// When `tool_specs` is empty, stray tool calls from the provider are dropped.
    async fn request_round(
        &self,
        history: &[Message],
        tool_specs: Vec<crate::model::ToolSpec>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<(Vec<Part>, Usage, bool)> {
        let allow_tools = !tool_specs.is_empty();
        let req = Request {
            model: self.model.clone(),
            system: self.system.clone(),
            messages: history.to_vec(),
            tools: tool_specs,
            max_tokens: self.max_tokens,
        };
        let mut stream = self.provider.stream(req);
        let mut assistant_parts: Vec<Part> = Vec::new();
        let mut text_buf = String::new();
        let mut usage = Usage::default();
        let mut truncated = false;
        // What the request already carries (system + history), estimated locally.
        // Until the provider reports its own count, the streamed reply grows
        // that estimate; a push is throttled so a fast stream does not spam
        // the transcript with a repaint per chunk.
        let base = self.estimate_used(history);
        let mut streamed: usize = 0;
        let mut reported: Option<usize> = None;
        let mut last_push = Instant::now();
        let mut push = |emit: &mut (dyn FnMut(AgentEvent) + Send), used: usize, force: bool| {
            if used == 0 {
                return;
            }
            if !force && last_push.elapsed() < Duration::from_millis(250) {
                return;
            }
            last_push = Instant::now();
            emit(AgentEvent::ContextUpdate { used });
        };
        loop {
            match stream.next().await {
                Some(Ok(StreamEvent::Text(t))) => {
                    text_buf.push_str(&t);
                    streamed += t.chars().count() / 4;
                    push(emit, base + streamed, false);
                    emit(AgentEvent::TextDelta(t));
                }
                Some(Ok(StreamEvent::ToolUse { id, name, input })) => {
                    streamed += (name.len() + input.to_string().len()) / 4;
                    push(emit, base + streamed, false);
                    assistant_parts.push(Part::ToolUse { id, name, input });
                }
                // The provider's own count for this round: prompt tokens are the
                // window as it stands, output is what has been written so far.
                Some(Ok(StreamEvent::Usage { prompt, output })) => {
                    reported = Some((prompt + output) as usize);
                    push(emit, reported.unwrap(), true);
                }
                Some(Ok(StreamEvent::Truncated)) => truncated = true,
                Some(Ok(StreamEvent::Done(u))) => {
                    usage.add(&u);
                    if let Some(reported) = reported {
                        push(emit, reported, true);
                    } else if u.input + u.output > 0 {
                        push(emit, (u.input + u.output) as usize, true);
                    } else {
                        push(emit, base + streamed, true);
                    }
                    break;
                }
                Some(Err(e)) => {
                    // A partial reply must not look like a finished turn.
                    return Err(if text_buf.is_empty() {
                        e
                    } else {
                        anyhow::anyhow!("stream interrupted after partial reply: {e}")
                    });
                }
                None => break,
            }
        }
        if !allow_tools {
            assistant_parts.retain(|p| matches!(p, Part::Text { .. }));
        }
        if !text_buf.is_empty() {
            assistant_parts.insert(0, Part::Text { text: text_buf });
        }
        Ok((assistant_parts, usage, truncated))
    }
}

/// Render a message list as plain text, used as input for the summariser.
pub fn render_transcript(messages: &[Message]) -> String {
    let mut out = String::new();
    for m in messages {
        let who = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        for p in &m.parts {
            let text = match p {
                Part::Text { text } => text.clone(),
                Part::ToolUse { name, input, .. } => format!("[tool {name}] {input}"),
                Part::ToolResult { content, is_error, .. } => {
                    if *is_error {
                        format!("[tool error] {content}")
                    } else {
                        format!("[tool result] {content}")
                    }
                }
                Part::Image { media_type, .. } => format!("[image {media_type}]"),
            };
            out.push_str(who);
            out.push_str(": ");
            out.push_str(&text);
            out.push('\n');
        }
    }
    out
}

/// Replace all but the `keep` most recent inline images with a text marker.
/// Keeps base64 payloads out of every following request (and prompt cache stable).
pub fn prune_images(history: &mut [Message], keep: usize) {
    let mut seen = 0usize;
    for m in history.iter_mut().rev() {
        for p in m.parts.iter_mut() {
            if let Part::Image { media_type, .. } = p {
                if seen < keep {
                    seen += 1;
                    continue;
                }
                let kind = media_type.clone();
                *p = Part::Text { text: format!("[hx earlier image omitted: {kind}]") };
            }
        }
    }
}

/// Cheap local context pruning: collapse old tool results first (no LLM call).
pub fn prune_history(history: &mut [Message], budget_tokens: usize) {
    if estimate_tokens(history) <= budget_tokens {
        return;
    }
    let keep_recent = 4;
    let mut indices: Vec<(usize, usize)> = Vec::new();
    for (mi, m) in history.iter().enumerate() {
        for (pi, p) in m.parts.iter().enumerate() {
            if matches!(p, Part::ToolResult { .. }) {
                indices.push((mi, pi));
            }
        }
    }
    if indices.len() <= keep_recent {
        return;
    }
    let prunable = &indices[..indices.len() - keep_recent];
    for &(mi, pi) in prunable {
        if estimate_tokens(history) <= budget_tokens {
            break;
        }
        if let Part::ToolResult { content, .. } = &mut history[mi].parts[pi] {
            if content.len() > 200 {
                let old = content.len();
                *content = format!("[hx pruned {old} chars of earlier tool output]");
            }
        }
    }
}

/// Build a compact system prompt. Stable per (workdir, platform) so prompt cache hits.
pub fn default_system(workdir: &str) -> String {
    format!(
        "You are hx, a fast local CLI agent. Working directory: {workdir}. Platform: {}.\n\
         Be concise. Use tools when the task needs the filesystem, shell, or the web; \
         prefer reading before writing. Answer in the user's language."
        , std::env::consts::OS
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Part, Role};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    fn tool_result(id: &str, chars: usize) -> Part {
        Part::ToolResult { id: id.into(), content: "x".repeat(chars), is_error: false }
    }

    struct MockProvider {
        calls: Mutex<Vec<Request>>,
        rounds: Mutex<VecDeque<Vec<Result<StreamEvent>>>>,
    }

    impl MockProvider {
        fn new(rounds: Vec<Vec<StreamEvent>>) -> Self {
            MockProvider {
                calls: Mutex::new(Vec::new()),
                rounds: Mutex::new(rounds.into_iter().map(|r| r.into_iter().map(Ok).collect()).collect()),
            }
        }

        /// Rounds with per-event results, so a round can error mid-stream.
        fn with_results(rounds: Vec<Vec<Result<StreamEvent>>>) -> Self {
            MockProvider {
                calls: Mutex::new(Vec::new()),
                rounds: Mutex::new(rounds.into()),
            }
        }
    }

    impl Provider for MockProvider {
        fn stream(&self, req: Request) -> crate::provider::EventStream {
            self.calls.lock().unwrap().push(req);
            let events = self.rounds.lock().unwrap().pop_front().unwrap_or_default();
            Box::pin(futures_util::stream::iter(events))
        }
    }

    #[test]
    fn prune_keeps_recent_tool_results() {
        let budget = 200;
        let mut history: Vec<Message> = vec![Message { role: Role::User, parts: vec![Part::Text { text: "do it".into() }] }];
        for id in ["a", "b", "c", "d", "e", "f"] {
            history.push(Message { role: Role::User, parts: vec![tool_result(id, 10_000)] });
        }
        prune_history(&mut history, budget);
        // oldest 2 pruned, last 4 kept
        let first = match &history[1].parts[0] { Part::ToolResult { content, .. } => content, _ => unreachable!() };
        let last = match &history[6].parts[0] { Part::ToolResult { content, .. } => content, _ => unreachable!() };
        assert!(first.contains("pruned"), "old tool result should be pruned");
        assert_eq!(last.as_str(), "x".repeat(10_000));
    }

    #[test]
    fn prune_images_keeps_recent_and_marks_old() {
        let img = |mt: &str| Part::Image { media_type: mt.into(), data: "aGVsbG8=".into() };
        let mut history = vec![
            Message::user_with_images("one", vec![img("image/png")]),
            Message::user_with_images("two", vec![img("image/png")]),
            Message::user_with_images("three", vec![img("image/jpeg")]),
        ];
        prune_images(&mut history, 2);
        assert!(
            matches!(&history[0].parts[1], Part::Text { text } if text.contains("omitted")),
            "oldest image should be replaced by a marker"
        );
        assert!(matches!(&history[1].parts[1], Part::Image { .. }));
        assert!(matches!(&history[2].parts[1], Part::Image { .. }));
    }

    #[test]
    fn prune_images_noop_when_keep_zero_images() {
        let mut history = vec![Message::user_text("no images here")];
        prune_images(&mut history, 2);
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn render_transcript_labels_roles_and_parts() {
        let history = vec![
            Message::user_text("do the thing"),
            Message {
                role: Role::Assistant,
                parts: vec![
                    Part::Text { text: "on it".into() },
                    Part::ToolUse { id: "t1".into(), name: "bash".into(), input: "{}".into() },
                ],
            },
            Message {
                role: Role::User,
                parts: vec![Part::ToolResult { id: "t1".into(), content: "ok".into(), is_error: false }],
            },
        ];
        let text = render_transcript(&history);
        assert!(text.contains("user: do the thing"), "{text}");
        assert!(text.contains("assistant: on it"), "{text}");
        assert!(text.contains("[tool bash]"), "{text}");
        assert!(text.contains("[tool result] ok"), "{text}");
    }

    #[test]
    fn render_transcript_marks_images() {
        let history = vec![Message::user_with_images(
            "look",
            vec![Part::Image { media_type: "image/png".into(), data: "aGk=".into() }],
        )];
        let text = render_transcript(&history);
        assert!(text.contains("[image image/png]"), "{text}");
        assert!(!text.contains("aGk="), "base64 must not leak into the summary prompt");
    }

    #[test]
    fn prune_noop_under_budget() {        let mut history = vec![Message::user_text("hi")];
        prune_history(&mut history, 1000);
        assert_eq!(history.len(), 1);
    }

    #[tokio::test]
    async fn max_steps_runs_final_tools_disabled_summary() {
        let dir = std::env::temp_dir().join(format!("hx-agent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        let tools = ToolRegistry::new(
            vec!["read_file".into()],
            dir.clone(),
            crate::config::Limits::default(),
        );
        let provider = Arc::new(MockProvider::new(vec![
            vec![
                StreamEvent::ToolUse { id: "c1".into(), name: "read_file".into(), input: serde_json::json!({"path": "a.txt"}) },
                StreamEvent::Done(Usage::default()),
            ],
            vec![StreamEvent::Text("summary".into()), StreamEvent::Done(Usage::default())],
        ]));
        let agent = Agent::new(provider.clone(), "m".into(), "sys".into(), tools, false, 1, 100, 80_000)
            .with_mode(PermissionMode::FullAccess);
        let mut history = Vec::new();
        let outcome = agent.turn(&mut history, "read a.txt", &mut |_| {}).await.unwrap();
        assert_eq!(outcome.steps, 2);
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].tools.len(), 1);
        assert_eq!(calls[1].tools.len(), 0);
        drop(calls);
        assert!(history.iter().any(|m| matches!(&m.parts[0], Part::Text { text } if text.contains("summarize"))));
        match &history.last().unwrap().parts[0] {
            Part::Text { text } => assert_eq!(text, "summary"),
            other => panic!("unexpected last part: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn empty_provider_response_is_an_error() {
        let tools = ToolRegistry::new(Vec::new(), std::env::temp_dir(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::new(vec![vec![StreamEvent::Done(Usage::default())]]));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 3, 100, 80_000);
        let mut history = Vec::new();
        let err = agent.turn(&mut history, "hi", &mut |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("empty response"));
    }

    #[tokio::test]
    async fn truncated_round_continues_instead_of_finishing() {
        let dir = std::env::temp_dir().join(format!("hx-trunc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        let tools = ToolRegistry::new(vec!["read_file".into()], dir.clone(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::new(vec![
            // cut off mid-round: partial text plus a half-formed tool call
            vec![
                StreamEvent::Text("reading ".into()),
                StreamEvent::ToolUse { id: "c0".into(), name: "read_file".into(), input: serde_json::json!({}) },
                StreamEvent::Truncated,
                StreamEvent::Done(Usage::default()),
            ],
            // resumed round does the real work
            vec![
                StreamEvent::ToolUse { id: "c1".into(), name: "read_file".into(), input: serde_json::json!({"path": "a.txt"}) },
                StreamEvent::Done(Usage::default()),
            ],
            vec![StreamEvent::Text("done".into()), StreamEvent::Done(Usage::default())],
        ]));
        let agent = Agent::new(provider.clone(), "m".into(), "sys".into(), tools, false, 5, 64, 80_000)
            .with_mode(PermissionMode::FullAccess);
        let mut history = Vec::new();
        let outcome = agent.turn(&mut history, "read a.txt", &mut |_| {}).await.unwrap();
        assert!(outcome.truncated, "turn should report truncation");
        assert!(!outcome.step_limit_hit);
        // The half-formed call from the truncated round must not run: exactly one tool result.
        let results = history
            .iter()
            .flat_map(|m| m.parts.iter())
            .filter(|p| matches!(p, Part::ToolResult { .. }))
            .count();
        assert_eq!(results, 1);
        assert!(history
            .iter()
            .any(|m| matches!(&m.parts[0], Part::Text { text } if text.contains("cut off at max_tokens"))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn repeated_truncation_fails_fast() {
        let tools = ToolRegistry::new(Vec::new(), std::env::temp_dir(), crate::config::Limits::default());
        let cut = || vec![StreamEvent::Text("x".into()), StreamEvent::Truncated, StreamEvent::Done(Usage::default())];
        let provider = Arc::new(MockProvider::new(vec![cut(), cut(), cut(), cut()]));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 10, 64, 80_000);
        let mut history = Vec::new();
        let err = agent.turn(&mut history, "hi", &mut |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("in a row"), "{err}");
    }

    #[tokio::test]
    async fn truncated_round_without_content_is_an_error() {
        let tools = ToolRegistry::new(Vec::new(), std::env::temp_dir(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::new(vec![vec![
            StreamEvent::ToolUse { id: "c0".into(), name: "bash".into(), input: serde_json::json!({}) },
            StreamEvent::Truncated,
            StreamEvent::Done(Usage::default()),
        ]]));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 3, 64, 80_000);
        let mut history = Vec::new();
        let err = agent.turn(&mut history, "hi", &mut |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("max_tokens"), "{err}");
    }

    #[tokio::test]
    async fn stream_error_after_partial_text_is_propagated() {
        let tools = ToolRegistry::new(Vec::new(), std::env::temp_dir(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::with_results(vec![vec![
            Ok(StreamEvent::Text("partial".into())),
            Err(anyhow::anyhow!("connection reset")),
        ]]));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 3, 64, 80_000);
        let mut history = Vec::new();
        let err = agent.turn(&mut history, "hi", &mut |_| {}).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("stream interrupted after partial reply"), "{msg}");
        assert!(msg.contains("connection reset"), "{msg}");
    }

    #[tokio::test]
    async fn step_limit_reports_warning_and_flag() {
        let dir = std::env::temp_dir().join(format!("hx-steplimit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        let tools = ToolRegistry::new(vec!["read_file".into()], dir.clone(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::new(vec![
            vec![
                StreamEvent::ToolUse { id: "c1".into(), name: "read_file".into(), input: serde_json::json!({"path": "a.txt"}) },
                StreamEvent::Done(Usage::default()),
            ],
            vec![StreamEvent::Text("summary".into()), StreamEvent::Done(Usage::default())],
        ]));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 1, 64, 80_000)
            .with_mode(PermissionMode::FullAccess);
        let mut warnings: Vec<String> = Vec::new();
        let mut emit = |ev: AgentEvent| {
            if let AgentEvent::Warning(w) = ev {
                warnings.push(w);
            }
        };
        let mut history = Vec::new();
        let outcome = agent.turn(&mut history, "read a.txt", &mut emit).await.unwrap();
        assert!(outcome.step_limit_hit, "step limit must be reported");
        assert!(!outcome.truncated);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("step limit"), "{warnings:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn plan_mode_blocks_write_and_permission_uses_approver() {
        let dir = std::env::temp_dir().join(format!("hx-agent-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_round = || {
            vec![
                vec![
                    StreamEvent::ToolUse {
                        id: "c1".into(),
                        name: "write_file".into(),
                        input: serde_json::json!({"path": "out.txt", "content": "hello"}),
                    },
                    StreamEvent::Done(Usage::default()),
                ],
                vec![StreamEvent::Text("done".into()), StreamEvent::Done(Usage::default())],
            ]
        };
        let tools = ToolRegistry::new(
            vec!["read_file".into(), "write_file".into()],
            dir.clone(),
            crate::config::Limits::default(),
        );
        let provider = Arc::new(MockProvider::new(write_round()));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 2, 100, 80_000)
            .with_mode(PermissionMode::Plan);
        let mut history = Vec::new();
        agent.turn(&mut history, "write out.txt", &mut |_| {}).await.unwrap();
        assert!(!dir.join("out.txt").exists(), "the plan permission must not write");
        assert!(history.iter().any(|m| m.parts.iter().any(|p| matches!(
            p,
            Part::ToolResult { content, is_error: true, .. } if content.contains("guardrail")
        ))));

        let tools = ToolRegistry::new(
            vec!["read_file".into(), "write_file".into()],
            dir.clone(),
            crate::config::Limits::default(),
        );
        let provider = Arc::new(MockProvider::new(write_round()));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 2, 100, 80_000)
            .with_mode(PermissionMode::Permission);
        let approver: Approver = Arc::new(|req| {
            Box::pin(async move {
                assert!(req.reason.contains("permission: ask"));
                true
            })
        });
        let mut history = Vec::new();
        agent
            .turn_with(&mut history, "write out.txt", &mut |_| {}, Some(&approver))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("out.txt")).unwrap(), "hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn compact_now_ignores_threshold_and_auto_flag() {
        let tools = ToolRegistry::new(Vec::new(), std::env::temp_dir(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::new(vec![vec![
            StreamEvent::Text("we fixed the parser".into()),
            StreamEvent::Done(Usage::default()),
        ]]));
        // auto-compact off and a huge budget: only a forced compaction may run.
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 1, 100, 1_000_000)
            .with_auto_compact(false, 0.8, 2);
        let mut history: Vec<Message> = (0..6).map(|i| Message::user_text(format!("msg {i}"))).collect();
        assert!(!agent.compact_if_needed(&mut history, &mut |_| {}).await.unwrap());
        assert_eq!(history.len(), 6, "auto path stays off");

        assert!(agent.compact_now(&mut history, &mut |_| {}).await.unwrap());
        assert_eq!(history.len(), 3, "summary + the 2 kept messages");
        let Part::Text { text } = &history[0].parts[0] else { panic!("summary is text") };
        assert!(text.contains("[conversation summary]") && text.contains("parser"));
        let Part::Text { text } = &history[2].parts[0] else { panic!() };
        assert_eq!(text, "msg 5", "newest message kept verbatim");
    }

    #[tokio::test]
    async fn auto_compact_warning_reports_whole_history_share() {
        let tools = ToolRegistry::new(Vec::new(), std::env::temp_dir(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::new(vec![vec![
            StreamEvent::Text("summary".into()),
            StreamEvent::Done(Usage::default()),
        ]]));
        let mut history: Vec<Message> = (0..6).map(|i| Message::user_text(format!("message {i} {}", "word ".repeat(40)))).collect();
        let total = estimate_tokens(&history);
        // Budget sized so the whole history is ~90% of it: above the 80% trigger.
        let budget = total * 10 / 9;
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 1, 100, budget)
            .with_auto_compact(true, 0.8, 2);
        let mut warnings = Vec::new();
        assert!(agent
            .compact_if_needed(&mut history, &mut |ev| {
                if let AgentEvent::Warning(w) = ev {
                    warnings.push(w);
                }
            })
            .await
            .unwrap());
        let want = format!("context at {}% of the budget", total * 100 / budget);
        assert!(warnings.iter().any(|w| w.contains(&want)), "{warnings:?} should contain {want:?}");
    }

    #[tokio::test]
    async fn compact_now_noop_on_short_history() {
        let tools = ToolRegistry::new(Vec::new(), std::env::temp_dir(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::new(Vec::new()));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 1, 100, 80_000)
            .with_auto_compact(true, 0.8, 6);
        let mut history = vec![Message::user_text("hi")];
        assert!(!agent.compact_now(&mut history, &mut |_| {}).await.unwrap());
        assert_eq!(history.len(), 1);
    }

    #[tokio::test]
    async fn context_updates_stream_during_the_turn_and_end_with_provider_usage() {
        let tools = ToolRegistry::new(Vec::new(), std::env::temp_dir(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::new(vec![vec![
            StreamEvent::Text("first".into()),
            StreamEvent::Text("more output grows the history".into()),
            StreamEvent::Usage {
                prompt: 5000,
                output: 120,
            },
            StreamEvent::Done(Usage::default()),
        ]]));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 1, 100, 80_000);
        let mut history = vec![Message::user_text("hi")];
        let mut used: Vec<usize> = Vec::new();
        agent
            .turn(&mut history, "hi", &mut |ev| {
                if let AgentEvent::ContextUpdate { used: u } = ev {
                    used.push(u);
                }
            })
            .await
            .unwrap();
        // Mid-turn estimate, then the provider-reported usage (prompt tokens).
        assert!(used.len() >= 2, "expected throttled + final updates, got {used:?}");
        assert_eq!(*used.last().unwrap(), 5000 + 120, "final meter must use the provider usage");
    }

    #[tokio::test]
    async fn context_update_after_compaction_reflects_shrunk_history() {
        let tools = ToolRegistry::new(Vec::new(), std::env::temp_dir(), crate::config::Limits::default());
        let provider = Arc::new(MockProvider::new(vec![vec![
            StreamEvent::Text("summary".into()),
            StreamEvent::Done(Usage::default()),
            StreamEvent::Text("final".into()),
            StreamEvent::Done(Usage::default()),
        ]]));
        let mut history: Vec<Message> =
            (0..6).map(|i| Message::user_text(format!("msg {i} {}", "word ".repeat(60)))).collect();
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 2, 100, 80_000)
            .with_auto_compact(true, 0.8, 2);
        let before = estimate_tokens(&history);
        let mut updates: Vec<usize> = Vec::new();
        agent
            .compact_now(&mut history, &mut |ev| {
                if let AgentEvent::ContextUpdate { used } = ev {
                    updates.push(used);
                }
            })
            .await
            .unwrap();
        let after = agent.estimate_used(&history);
        assert_eq!(updates, vec![after], "compaction must refresh the meter");
        assert!(after < before, "compaction must shrink the meter: {before} -> {after}");
    }
}
