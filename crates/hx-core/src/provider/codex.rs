//! ChatGPT subscription (Codex) provider: OpenAI Responses API on the
//! ChatGPT backend, authenticated with the OAuth login in ~/.hx/auth.json.

use super::{sse_lines, EventStream, Provider};
use crate::model::{Message, Part, Request, Role, StreamEvent, Usage};
use anyhow::anyhow;
use futures_util::StreamExt;
use serde_json::{json, Value};

pub const CODEX_BASE: &str = "https://chatgpt.com/backend-api/codex";

/// Fallback when the live model list cannot be fetched; the wizard also accepts any id.
pub const CODEX_MODELS: &[&str] = &["gpt-5.2-codex", "gpt-5.2", "gpt-5.1-codex-max", "gpt-5.1-codex", "gpt-5.1-codex-mini", "gpt-5-codex"];

/// Sent as `client_version` to `/models`: the backend hides models whose
/// minimal client version is above it, so keep it high.
pub const CLIENT_VERSION: &str = "1.0.0";

pub struct Codex {
    client: reqwest::Client,
    base_url: String,
    session: String,
}

impl Codex {
    pub fn new(base_url: &str) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        Codex {
            client: reqwest::Client::new(),
            base_url: if base.is_empty() { CODEX_BASE.to_string() } else { base.to_string() },
            session: uuid::Uuid::new_v4().to_string(),
        }
    }
}

impl Provider for Codex {
    fn stream(&self, req: Request) -> EventStream {
        let client = self.client.clone();
        let url = format!("{}/responses", self.base_url);
        let session = self.session.clone();
        Box::pin(async_stream::stream! {
            let (token, account) = match crate::oauth::codex_access().await {
                Ok(v) => v,
                Err(e) => {
                    yield Err(e);
                    return;
                }
            };
            let body = build_body(&req);
            let resp = client
                .post(&url)
                .bearer_auth(token)
                .header("chatgpt-account-id", account)
                .header("OpenAI-Beta", "responses=experimental")
                .header("originator", "codex_cli_rs")
                .header("session_id", &session)
                .header("accept", "text/event-stream")
                .json(&body)
                .send()
                .await;
            let resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    yield Err(anyhow!("request failed: {e}"));
                    return;
                }
            };
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                yield Err(anyhow!("chatgpt error {status}: {}", super::truncate(&text, 600)));
                return;
            }
            let mut lines = Box::pin(sse_lines(resp));
            let mut usage = Usage::default();
            let mut truncated = false;
            while let Some(line) = lines.next().await {
                let line = match line {
                    Ok(l) => l,
                    Err(e) => {
                        yield Err(e);
                        return;
                    }
                };
                if line == "[DONE]" {
                    break;
                }
                let v: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match v["type"].as_str().unwrap_or("") {
                    "response.output_text.delta" => {
                        if let Some(t) = v["delta"].as_str() {
                            if !t.is_empty() {
                                yield Ok(StreamEvent::Text(t.to_string()));
                            }
                        }
                    }
                    "response.output_item.done" => {
                        let item = &v["item"];
                        if item["type"] == "function_call" {
                            let args = item["arguments"].as_str().unwrap_or("");
                            let input = if args.trim().is_empty() {
                                json!({})
                            } else {
                                serde_json::from_str(args).unwrap_or_else(|_| json!({}))
                            };
                            let id = item["call_id"].as_str().or_else(|| item["id"].as_str()).unwrap_or("call_0");
                            yield Ok(StreamEvent::ToolUse {
                                id: id.to_string(),
                                name: item["name"].as_str().unwrap_or("").to_string(),
                                input,
                            });
                        }
                    }
                    "response.completed" | "response.incomplete" => {
                        if v["type"] == "response.incomplete" {
                            truncated = true;
                        }
                        usage = usage_of(&v["response"]["usage"]);
                        yield Ok(StreamEvent::Usage { prompt: usage.input, output: usage.output });
                    }
                    "response.failed" | "error" => {
                        let msg = v["response"]["error"]["message"]
                            .as_str()
                            .or_else(|| v["error"]["message"].as_str())
                            .or_else(|| v["message"].as_str())
                            .unwrap_or("unknown error");
                        yield Err(anyhow!("chatgpt stream error: {msg}"));
                        return;
                    }
                    _ => {}
                }
            }
            if truncated {
                yield Ok(StreamEvent::Truncated);
            }
            yield Ok(StreamEvent::Done(usage));
        })
    }
}

fn usage_of(u: &Value) -> Usage {
    Usage {
        input: u["input_tokens"].as_u64().unwrap_or(0),
        output: u["output_tokens"].as_u64().unwrap_or(0),
        cache_read: u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
        cache_write: 0,
    }
}

fn effort(level: crate::reasoning::Level) -> Option<&'static str> {
    use crate::reasoning::Level;
    match level {
        Level::Off => None,
        Level::Low => Some("low"),
        Level::Medium => Some("medium"),
        Level::High => Some("high"),
        Level::Max => Some("xhigh"),
    }
}

pub fn build_body(req: &Request) -> Value {
    let mut body = json!({
        "model": req.model,
        "instructions": req.system,
        "input": convert_input(&req.messages),
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "store": false,
        "stream": true,
    });
    if !req.tools.is_empty() {
        body["tools"] = json!(req
            .tools
            .iter()
            .map(|t| json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.schema,
                "strict": false
            }))
            .collect::<Vec<_>>());
    }
    if let Some((level, _)) = req.reasoning {
        if let Some(e) = effort(level) {
            body["reasoning"] = json!({"effort": e, "summary": "auto"});
        }
    }
    body
}

fn convert_input(msgs: &[Message]) -> Vec<Value> {
    let mut out = Vec::new();
    for m in msgs {
        let mut content: Vec<Value> = Vec::new();
        let flush = |content: &mut Vec<Value>, out: &mut Vec<Value>| {
            if !content.is_empty() {
                let role = if m.role == Role::User { "user" } else { "assistant" };
                out.push(json!({"type": "message", "role": role, "content": std::mem::take(content)}));
            }
        };
        for p in &m.parts {
            match p {
                Part::Text { text } if !text.is_empty() => {
                    let kind = if m.role == Role::User { "input_text" } else { "output_text" };
                    content.push(json!({"type": kind, "text": text}));
                }
                Part::Text { .. } => {}
                Part::Image { media_type, data } => {
                    content.push(json!({"type": "input_image", "image_url": crate::image::data_url(media_type, data)}));
                }
                Part::ToolUse { id, name, input } => {
                    flush(&mut content, &mut out);
                    out.push(json!({"type": "function_call", "call_id": id, "name": name, "arguments": input.to_string()}));
                }
                Part::ToolResult { id, content: c, .. } => {
                    flush(&mut content, &mut out);
                    out.push(json!({"type": "function_call_output", "call_id": id, "output": c}));
                }
            }
        }
        flush(&mut content, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ToolSpec;

    #[test]
    fn body_maps_history_to_responses_items() {
        let req = Request {
            model: "gpt-5.2-codex".into(),
            system: "sys".into(),
            messages: vec![
                Message::user_text("list files"),
                Message {
                    role: Role::Assistant,
                    parts: vec![
                        Part::Text { text: "ok".into() },
                        Part::ToolUse { id: "c1".into(), name: "bash".into(), input: json!({"command": "ls"}) },
                    ],
                },
                Message {
                    role: Role::User,
                    parts: vec![Part::ToolResult { id: "c1".into(), content: "a.txt".into(), is_error: false }],
                },
            ],
            tools: vec![ToolSpec { name: "bash".into(), description: "run".into(), schema: json!({"type": "object"}) }],
            max_tokens: 100,
            reasoning: Some((crate::reasoning::Level::Max, crate::reasoning::Style::OpenAi)),
        };
        let b = build_body(&req);
        assert_eq!(b["instructions"], "sys");
        assert_eq!(b["store"], false);
        let input = b["input"].as_array().unwrap();
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["arguments"], "{\"command\":\"ls\"}");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "c1");
        assert_eq!(b["tools"][0]["name"], "bash");
        assert_eq!(b["reasoning"]["effort"], "xhigh");
        assert!(b.get("max_tokens").is_none());
    }
}
