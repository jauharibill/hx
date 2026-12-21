use crate::model::{estimate_tokens, Message, Part, Request, Role, StreamEvent, Usage};
use crate::provider::Provider;
use crate::tools::ToolRegistry;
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
        Agent { provider, model, system, tools, allow_shell, max_steps, max_tokens, context_budget }
    }

    /// Run one user turn. `history` is appended in place (user msg + assistant/tool rounds).
    pub async fn turn(&self, history: &mut Vec<Message>, user_input: &str, emit: &mut (dyn FnMut(AgentEvent) + Send)) -> Result<TurnOutcome> {
        let started = Instant::now();
        history.push(Message::user_text(user_input));
        let mut usage = Usage::default();
        let mut steps = 0;
        let mut finished = false;

        for step in 0..self.max_steps {
            steps = step + 1;
            prune_history(history, self.context_budget);
            let req = Request {
                model: self.model.clone(),
                system: self.system.clone(),
                messages: history.clone(),
                tools: self.tools.specs(self.allow_shell),
                max_tokens: self.max_tokens,
            };
            let mut stream = self.provider.stream(req);
            let mut assistant_parts: Vec<Part> = Vec::new();
            let mut text_buf = String::new();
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
            if !text_buf.is_empty() {
                assistant_parts.insert(0, Part::Text { text: text_buf.clone() });
            }
            if assistant_parts.is_empty() {
                // no reply at all: keep history consistent, stop
                break;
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
                emit(AgentEvent::ToolStart { name: name.clone() });
                let res = self.tools.execute(name, input, self.allow_shell).await;
                let preview = crate::tools::clip(&res.content, 160).replace('\n', " ");
                emit(AgentEvent::ToolEnd { name: name.clone(), ok: !res.is_error, preview });
                results.push(Part::ToolResult { id: id.clone(), content: res.content, is_error: res.is_error });
            }
            history.push(Message { role: Role::User, parts: results });
        }
        if !finished {
            history.push(Message::user_text("[hx] max tool steps reached; stop and summarize."));
        }
        Ok(TurnOutcome { usage, steps, elapsed: started.elapsed() })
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

    fn tool_result(id: &str, chars: usize) -> Part {
        Part::ToolResult { id: id.into(), content: "x".repeat(chars), is_error: false }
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
}
