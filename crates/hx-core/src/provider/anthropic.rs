use super::{anthropic_base, sse_lines, EventStream, Provider};
use crate::model::{Message, Part, Request, Role, StreamEvent, Usage};
use anyhow::anyhow;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;

pub struct Anthropic {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    /// Claude subscription login (OAuth bearer from ~/.hx/auth.json).
    oauth: bool,
}

/// System block the Claude subscription endpoint requires first.
pub const CLAUDE_CODE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

impl Anthropic {
    pub fn new(base_url: &str, api_key: &str) -> Self {
        Anthropic {
            client: reqwest::Client::new(),
            base_url: anthropic_base(base_url),
            api_key: api_key.to_string(),
            oauth: false,
        }
    }

    /// Claude Pro/Max subscription: bearer token refreshed per request.
    pub fn subscription(base_url: &str) -> Self {
        Anthropic { oauth: true, ..Anthropic::new(base_url, "") }
    }
}

impl Provider for Anthropic {
    fn stream(&self, req: Request) -> EventStream {
        let client = self.client.clone();
        let url = format!("{}/messages", self.base_url);
        let key = self.api_key.clone();
        let oauth = self.oauth;
        Box::pin(async_stream::stream! {
            let mut body = build_body(&req);
            let mut rb = client.post(&url);
            if oauth {
                let token = match crate::oauth::claude_access_token().await {
                    Ok(t) => t,
                    Err(e) => {
                        yield Err(e);
                        return;
                    }
                };
                body["system"] = oauth_system(&body["system"]);
                rb = rb
                    .bearer_auth(token)
                    .header("anthropic-beta", "oauth-2025-04-20");
            } else {
                if key.is_empty() {
                    yield Err(anyhow!("anthropic api key missing (set api_key or api_key_env)"));
                    return;
                }
                rb = rb.header("x-api-key", &key);
            }
            let resp = rb
                .header("anthropic-version", "2023-06-01")
                .header("content-type", "application/json")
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
                yield Err(anyhow!("anthropic error {status}: {}", super::truncate(&text, 600)));
                return;
            }
            let mut lines = Box::pin(sse_lines(resp));
            let mut usage = Usage::default();
            let mut truncated = false;
            // index -> (id, name, json args)
            let mut tool_acc: HashMap<usize, (String, String, String)> = HashMap::new();
            while let Some(line) = lines.next().await {
                let line = match line {
                    Ok(l) => l,
                    Err(e) => {
                        yield Err(e);
                        return;
                    }
                };
                if line == "[DONE]" {
                    continue;
                }
                let v: Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match v["type"].as_str().unwrap_or("") {
                    "message_start" => {
                        usage = usage_from_start(&v["message"]["usage"]);
                        // Anthropic reports the prompt cost before any output,
                        // so the meter can follow the request as it lands.
                        yield Ok(StreamEvent::Usage {
                            prompt: usage.input,
                            output: usage.output,
                        });
                    }
                    "content_block_start" => {
                        let idx = v["index"].as_u64().unwrap_or(0) as usize;
                        let cb = &v["content_block"];
                        match cb["type"].as_str().unwrap_or("") {
                            "tool_use" => {
                                tool_acc.insert(
                                    idx,
                                    (
                                        cb["id"].as_str().unwrap_or("").to_string(),
                                        cb["name"].as_str().unwrap_or("").to_string(),
                                        String::new(),
                                    ),
                                );
                            }
                            "text" => {
                                if let Some(t) = cb["text"].as_str() {
                                    if !t.is_empty() {
                                        yield Ok(StreamEvent::Text(t.to_string()));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    "content_block_delta" => {
                        let idx = v["index"].as_u64().unwrap_or(0) as usize;
                        let d = &v["delta"];
                        match d["type"].as_str().unwrap_or("") {
                            "text_delta" => {
                                if let Some(t) = d["text"].as_str() {
                                    yield Ok(StreamEvent::Text(t.to_string()));
                                }
                            }
                            "input_json_delta" => {
                                if let Some(t) = d["partial_json"].as_str() {
                                    if let Some(e) = tool_acc.get_mut(&idx) {
                                        e.2.push_str(t);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    "content_block_stop" => {
                        let idx = v["index"].as_u64().unwrap_or(0) as usize;
                        if let Some((id, name, args)) = tool_acc.remove(&idx) {
                            let input = if args.trim().is_empty() {
                                json!({})
                            } else {
                                serde_json::from_str(&args).unwrap_or_else(|_| json!({}))
                            };
                            yield Ok(StreamEvent::ToolUse { id, name, input });
                        }
                    }
                    "message_delta" => {
                        if super::anthropic_stop_truncated(&v["delta"]) {
                            truncated = true;
                        }
                        if let Some(o) = v["usage"]["output_tokens"].as_u64() {
                            usage.output = o;
                            yield Ok(StreamEvent::Usage {
                                prompt: usage.input,
                                output: usage.output,
                            });
                        }
                    }
                    "error" => {
                        let msg = v["error"]["message"].as_str().unwrap_or("unknown error");
                        yield Err(anyhow!("anthropic stream error: {msg}"));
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

/// Prepend the Claude Code identity block the subscription endpoint expects.
fn oauth_system(system: &Value) -> Value {
    let mut blocks = vec![json!({"type": "text", "text": CLAUDE_CODE_SYSTEM})];
    if let Some(arr) = system.as_array() {
        blocks.extend(arr.iter().filter(|b| b["text"].as_str().map(|t| !t.is_empty()).unwrap_or(false)).cloned());
    }
    Value::Array(blocks)
}

/// Anthropic reports uncached input separately from cache read/write tokens.
/// Normalize `input` to total prompt tokens, matching OpenAI prompt_tokens accounting.
fn usage_from_start(u: &Value) -> Usage {
    let uncached = u["input_tokens"].as_u64().unwrap_or(0);
    let cache_read = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
    let cache_write = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
    Usage { input: uncached + cache_read + cache_write, output: 0, cache_read, cache_write }
}

fn build_body(req: &Request) -> Value {
    // Stable prefix: system -> tools -> messages. Cache breakpoints on each.
    let system = json!([{
        "type": "text",
        "text": req.system,
        "cache_control": {"type": "ephemeral"}
    }]);
    let mut tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.schema}))
        .collect();
    if let Some(last) = tools.last_mut() {
        last["cache_control"] = json!({"type": "ephemeral"});
    }
    let mut messages = convert_messages(&req.messages);
    if let Some(last) = messages.last_mut() {
        if let Some(arr) = last["content"].as_array_mut() {
            if let Some(block) = arr.last_mut() {
                block["cache_control"] = json!({"type": "ephemeral"});
            }
        }
    }
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "stream": true,
        "system": system,
        "messages": messages,
            });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    body
}

fn convert_messages(msgs: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in msgs {
        let mut blocks: Vec<Value> = Vec::new();
        for p in &m.parts {
            match p {
                Part::Text { text } => {
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                }
                Part::ToolUse { id, name, input } => {
                    blocks.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
                }
                Part::ToolResult { id, content, is_error } => {
                    blocks.push(json!({
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": content,
                        "is_error": is_error
                    }));
                }
                Part::Image { media_type, data } => {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": media_type,
                            "data": data
                        }
                    }));
                }
            }
        }
        if blocks.is_empty() {
            continue;
        }
        let role = match m.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        // merge consecutive same-role messages
        if let Some(last) = out.last_mut() {
            if last["role"] == role {
                if let Some(arr) = last["content"].as_array_mut() {
                    arr.extend(blocks);
                    continue;
                }
            }
        }
        out.push(json!({"role": role, "content": blocks}));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_system_puts_claude_code_block_first() {
        let sys = json!([{"type": "text", "text": "be brief", "cache_control": {"type": "ephemeral"}}]);
        let out = oauth_system(&sys);
        assert_eq!(out[0]["text"], CLAUDE_CODE_SYSTEM);
        assert_eq!(out[1]["text"], "be brief");
        assert_eq!(oauth_system(&json!([{"type": "text", "text": ""}])).as_array().unwrap().len(), 1);
    }

    #[test]
    fn convert_maps_image_parts_to_base64_blocks() {
        use crate::model::Message as Msg;
        let msgs = vec![Msg::user_with_images(
            "read this log",
            vec![Part::Image { media_type: "image/jpeg".into(), data: "aGVsbG8=".into() }],
        )];
        let out = convert_messages(&msgs);
        let content = out[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/jpeg");
        assert_eq!(content[1]["source"]["data"], "aGVsbG8=");
    }

    #[test]
    fn convert_merges_same_role_and_adds_tool_blocks() {
        let msgs = vec![
            Message { role: Role::User, parts: vec![Part::Text { text: "hi".into() }] },
            Message { role: Role::User, parts: vec![Part::ToolResult { id: "1".into(), content: "ok".into(), is_error: false }] },
            Message { role: Role::Assistant, parts: vec![Part::ToolUse { id: "1".into(), name: "bash".into(), input: json!({"command": "ls"}) }] },
        ];
        let out = convert_messages(&msgs);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["role"], "user");
        assert_eq!(out[0]["content"].as_array().unwrap().len(), 2);
        assert_eq!(out[1]["content"][0]["type"], "tool_use");
    }

    #[test]
    fn usage_start_counts_total_input_tokens() {
        let u = usage_from_start(&json!({
            "input_tokens": 10,
            "cache_read_input_tokens": 80,
            "cache_creation_input_tokens": 5
        }));
        assert_eq!(u.input, 95);
        assert_eq!(u.cache_read, 80);
        assert_eq!(u.cache_write, 5);
    }
}
