use crate::guard::{self, Approver, Decision, PermissionMode};
use crate::model::{estimate_tokens, Message, Part, Request, Role, StreamEvent, Usage};
use crate::provider::Provider;
use crate::tools::{ToolRegistry, ToolResult};
use anyhow::Result;
use futures_util::StreamExt;
use std::sync::Arc;
use std::time::Instant;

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
}

#[derive(Clone, Debug, PartialEq)]
pub enum AgentEvent {
    TextDelta(String),
    ToolStart { name: String },
    ToolEnd { name: String, ok: bool, preview: String },
}

#[derive(Debug)]
pub struct TurnOutcome {
    pub usage: Usage,
    pub steps: usize,
    pub elapsed: std::time::Duration,
}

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
        Agent { provider, model, system, tools, allow_shell, mode: PermissionMode::Permission, max_steps, max_tokens, context_budget }
    }

    pub fn with_mode(mut self, mode: PermissionMode) -> Self {
        self.mode = mode;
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
        let started = Instant::now();
        history.push(Message::user_text(user_input));
        let mut usage = Usage::default();
        let mut steps = 0;
        let mut finished = false;

        for step in 0..self.max_steps.max(1) {
            steps = step + 1;
            prune_history(history, self.context_budget);
            let mut specs = self.tools.specs(self.allow_shell);
            if self.mode == PermissionMode::Plan {
                specs.retain(|s| matches!(s.name.as_str(), "read_file" | "web_fetch"));
            }
            let (assistant_parts, round_usage) = self.request_round(history, specs, emit).await?;
            usage.add(&round_usage);
            if assistant_parts.is_empty() {
                return Err(anyhow::anyhow!("provider returned an empty response"));
            }
            if assistant_parts.iter().all(|p| matches!(p, Part::Text { .. })) {
                finished = true;
                break;
            }
            // execute tools
            let mut results: Vec<Part> = Vec::new();
            for p in &assistant_parts {
                let Part::ToolUse { id, name, input } = p else { continue };
                emit(AgentEvent::ToolStart { name: name.clone() });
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
                                    "guardrail: {what} for `{name}` was not approved (permission mode). Ask the user to approve interactively or use `--mode full-access`."
                                ),
                                is_error: true,
                            }
                        }
                    }
                };
                let preview = crate::tools::clip(&res.content, 160).replace('\n', " ");
                emit(AgentEvent::ToolEnd { name: name.clone(), ok: !res.is_error, preview });
                results.push(Part::ToolResult { id: id.clone(), content: res.content, is_error: res.is_error });
            }
            history.push(Message { role: Role::User, parts: results });
        }
        if !finished {
            // Tool-round budget exhausted: ask for one final summary with tools disabled.
            steps += 1;
            history.push(Message::user_text("[hx] tool step limit reached. Do not call tools; summarize what you found and finish."));
            prune_history(history, self.context_budget);
            let (assistant_parts, round_usage) = self.request_round(history, Vec::new(), emit).await?;
            usage.add(&round_usage);
            if assistant_parts.is_empty() {
                return Err(anyhow::anyhow!("provider returned an empty summary after max steps"));
            }
        }
        Ok(TurnOutcome { usage, steps, elapsed: started.elapsed() })
    }

    /// Request one model round, push its assistant message if non-empty, and return its parts.
    /// When `tool_specs` is empty, stray tool calls from the provider are dropped.
    async fn request_round(
        &self,
        history: &mut Vec<Message>,
        tool_specs: Vec<crate::model::ToolSpec>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<(Vec<Part>, Usage)> {
        let allow_tools = !tool_specs.is_empty();
        let req = Request {
            model: self.model.clone(),
            system: self.system.clone(),
            messages: history.clone(),
            tools: tool_specs,
            max_tokens: self.max_tokens,
        };
        let mut stream = self.provider.stream(req);
        let mut assistant_parts: Vec<Part> = Vec::new();
        let mut text_buf = String::new();
        let mut usage = Usage::default();
        loop {
            match stream.next().await {
                Some(Ok(StreamEvent::Text(t))) => {
                    text_buf.push_str(&t);
                    emit(AgentEvent::TextDelta(t));
                }
                Some(Ok(StreamEvent::ToolUse { id, name, input })) => {
                    assistant_parts.push(Part::ToolUse { id, name, input });
                }
                Some(Ok(StreamEvent::Done(u))) => {
                    usage.add(&u);
                    break;
                }
                Some(Err(e)) => {
                    if text_buf.is_empty() {
                        return Err(e);
                    }
                    eprintln!("stream interrupted after partial reply: {e}");
                    break;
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
        if !assistant_parts.is_empty() {
            history.push(Message { role: Role::Assistant, parts: assistant_parts.clone() });
        }
        Ok((assistant_parts, usage))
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
        rounds: Mutex<VecDeque<Vec<StreamEvent>>>,
    }

    impl MockProvider {
        fn new(rounds: Vec<Vec<StreamEvent>>) -> Self {
            MockProvider { calls: Mutex::new(Vec::new()), rounds: Mutex::new(rounds.into()) }
        }
    }

    impl Provider for MockProvider {
        fn stream(&self, req: Request) -> crate::provider::EventStream {
            self.calls.lock().unwrap().push(req);
            let events = self.rounds.lock().unwrap().pop_front().unwrap_or_default();
            Box::pin(futures_util::stream::iter(events.into_iter().map(Ok)))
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
    fn prune_noop_under_budget() {
        let mut history = vec![Message::user_text("hi")];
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
        assert!(!dir.join("out.txt").exists(), "plan mode must not write");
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
                assert!(req.reason.contains("permission mode"));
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
}
