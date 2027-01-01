use super::{openai_base, sse_lines, EventStream, Provider};
use crate::model::{Part, Request, Role, StreamEvent, Usage};
use anyhow::anyhow;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub struct OpenAiCompat {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    stream_usage: bool,
}

impl OpenAiCompat {
    pub fn new(base_url: &str, api_key: &str, stream_usage: bool) -> Self {
        OpenAiCompat {
            client: reqwest::Client::new(),
            base_url: openai_base(base_url),
            api_key: api_key.to_string(),
            stream_usage,
        }
    }
}

impl Provider for OpenAiCompat {
    fn stream(&self, req: Request) -> EventStream {
        let client = self.client.clone();
        let url = format!("{}/chat/completions", self.base_url);
        let key = self.api_key.clone();
        let stream_usage = self.stream_usage;
        Box::pin(async_stream::stream! {
            let body = build_body(&req, stream_usage);
            let mut rb = client
                .post(&url)
                .header("content-type", "application/json")
                .json(&body);
            if !key.is_empty() {
                rb = rb.header("authorization", format!("Bearer {key}"));
            }
            let resp = match rb.send().await {
                Ok(r) => r,
                Err(e) => {
                    yield Err(anyhow!("request failed: {e}"));
                    return;
                }
            };
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                yield Err(anyhow!("provider error {status}: {}", super::truncate(&text, 600)));
                return;
            }
            let mut lines = Box::pin(sse_lines(resp));
            let mut usage = Usage::default();
            let mut truncated = false;
            // index -> (id, name, args)
            let mut tool_acc: BTreeMap<u64, (String, String, String)> = BTreeMap::new();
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
                if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
                    let prompt = u["prompt_tokens"].as_u64().unwrap_or(usage.input);
                    let output = u["completion_tokens"].as_u64().unwrap_or(usage.output);
                    if prompt != usage.input || output != usage.output {
                        // The provider reports usage mid-stream (or in the
                        // final chunk); follow it so the meter is live.
                        yield Ok(StreamEvent::Usage {
                            prompt,
                            output,
                        });
                    }
                    usage.input = prompt;
                    usage.output = output;
                    if let Some(c) = u["prompt_tokens_details"]["cached_tokens"].as_u64() {
                        usage.cache_read = c;
                    }
                }
                if let Some(choice) = v["choices"].get(0) {
                    if super::openai_finish_truncated(choice) {
                        truncated = true;
                    }
                    let delta = &choice["delta"];
                    if let Some(c) = delta["content"].as_str() {
                        if !c.is_empty() {
                            yield Ok(StreamEvent::Text(c.to_string()));
                        }
                    }
                    if let Some(calls) = delta["tool_calls"].as_array() {
                        for tc in calls {
                            let idx = tc["index"].as_u64().unwrap_or(0);
                            let e = tool_acc.entry(idx).or_insert_with(|| (String::new(), String::new(), String::new()));
                            if let Some(id) = tc["id"].as_str() {
                                if !id.is_empty() {
                                    e.0 = id.to_string();
                                }
                            }
                            if let Some(n) = tc["function"]["name"].as_str() {
                                if e.1.is_empty() && !n.is_empty() {
                                    e.1 = n.to_string();
                                }
                            }
                            if let Some(a) = tc["function"]["arguments"].as_str() {
                                e.2.push_str(a);
                            }
                        }
                    }
                }
            }
            for (idx, (id, name, args)) in tool_acc {
                if name.is_empty() {
                    continue;
                }
                let input = if args.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&args).unwrap_or_else(|_| json!({}))
                };
                let id = if id.is_empty() { format!("call_{idx}") } else { id };
                yield Ok(StreamEvent::ToolUse { id, name, input });
            }
            if truncated {
                yield Ok(StreamEvent::Truncated);
            }
            yield Ok(StreamEvent::Done(usage));
        })
    }
}

fn flush_user_message(messages: &mut Vec<Value>, texts: &mut Vec<String>, images: &mut Vec<Value>) {
    if texts.is_empty() && images.is_empty() {
        return;
    }
    let joined = texts.join("\n\n");
    let msg = if images.is_empty() {
        json!({"role": "user", "content": joined})
    } else {
        let mut blocks: Vec<Value> = Vec::new();
        if !joined.is_empty() {
            blocks.push(json!({"type": "text", "text": joined}));
        }
        blocks.append(images);
        json!({"role": "user", "content": blocks})
    };
    messages.push(msg);
    texts.clear();
    images.clear();
}

fn build_body(req: &Request, stream_usage: bool) -> Value {
    let mut messages: Vec<Value> = vec![json!({"role": "system", "content": req.system})];
    for m in &req.messages {
        match m.role {
            Role::User => {
                // Text-only user messages keep the plain string content; any
                // image part switches the message to multimodal content blocks.
                let mut texts: Vec<String> = Vec::new();
                let mut images: Vec<Value> = Vec::new();
                for p in &m.parts {
                    match p {
                        Part::Text { text } => {
                            if !text.is_empty() {
                                texts.push(text.clone());
                            }
                        }
                        Part::Image { media_type, data } => {
                            images.push(json!({
                                "type": "image_url",
                                "image_url": {"url": crate::image::data_url(media_type, data)}
                            }));
                        }
                        Part::ToolResult { id, content, .. } => {
                            flush_user_message(&mut messages, &mut texts, &mut images);
                            messages.push(json!({"role": "tool", "tool_call_id": id, "content": content}));
                        }
                        _ => {}
                    }
                }
                flush_user_message(&mut messages, &mut texts, &mut images);
            }
            Role::Assistant => {
                let mut text = String::new();
                let mut calls: Vec<Value> = Vec::new();
                for p in &m.parts {
                    match p {
                        Part::Text { text: t } => text.push_str(t),
                        Part::ToolUse { id, name, input } => calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": input.to_string()}
                        })),
                        _ => {}
                    }
                }
                let mut msg = json!({
                    "role": "assistant",
                    "content": if text.is_empty() { Value::Null } else { json!(text) }
                        });
                if !calls.is_empty() {
                    msg["tool_calls"] = json!(calls);
                }
                messages.push(msg);
            }
        }
    }
    let mut body = json!({
        "model": req.model,
        "stream": true,
        "messages": messages,
        "max_tokens": req.max_tokens,
            });
    if stream_usage {
        body["stream_options"] = json!({"include_usage": true});
    }
    if let Some((level, style)) = req.reasoning {
        crate::reasoning::apply_openai(&mut body, style, level);
    }
    if !req.tools.is_empty() {
        body["tools"] = json!(req
            .tools
            .iter()
            .map(|t| json!({
                "type": "function",
                "function": {"name": t.name, "description": t.description, "parameters": t.schema}
            }))
            .collect::<Vec<_>>());
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Message;

    fn spec() -> Vec<crate::model::ToolSpec> {
        vec![crate::model::ToolSpec { name: "bash".into(), description: "run".into(), schema: json!({"type": "object"}) }]
    }

    #[test]
    fn build_body_sends_image_parts_as_image_url_blocks() {
        let req = Request {
            model: "m".into(),
            system: "sys".into(),
            messages: vec![Message::user_with_images(
                "what is this?",
                vec![Part::Image { media_type: "image/png".into(), data: "aGVsbG8=".into() }],
            )],
            tools: Vec::new(),
            max_tokens: 100,
            reasoning: None,
        };
        let v = build_body(&req, false);
        let msgs = v["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        let content = msgs[1]["content"].as_array().expect("multimodal content array");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "what is this?");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,aGVsbG8=");
    }

    #[test]
    fn build_body_keeps_text_only_user_content_as_string() {
        let req = Request {
            model: "m".into(),
            system: "sys".into(),
            messages: vec![Message::user_text("plain")],
            tools: Vec::new(),
            max_tokens: 100,
            reasoning: None,
        };
        let v = build_body(&req, false);
        assert_eq!(v["messages"][1]["content"], "plain");
    }

    #[test]
    fn build_body_shapes_roles() {
        let req = Request {
            model: "m".into(),
            system: "sys".into(),
            messages: vec![
                Message { role: Role::User, parts: vec![Part::Text { text: "do it".into() }, Part::ToolResult { id: "c1".into(), content: "done".into(), is_error: false }] },
                Message { role: Role::Assistant, parts: vec![Part::Text { text: "ok".into() }, Part::ToolUse { id: "c1".into(), name: "bash".into(), input: json!({"command": "ls"}) }] },
            ],
            tools: spec(),
            max_tokens: 100,
            reasoning: None,
        };
        let v = build_body(&req, false);
        let msgs = v["messages"].as_array().unwrap();
        // system + user text + tool result + assistant text/tool_calls
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["tool_call_id"], "c1");
        assert_eq!(msgs[3]["role"], "assistant");
        assert_eq!(msgs[3]["tool_calls"][0]["function"]["name"], "bash");
        assert_eq!(v["tools"][0]["type"], "function");
    }

    #[test]
    fn build_body_carries_reasoning_for_the_detected_family() {
        let req = Request {
            model: "deepseek-v4-flash".into(),
            system: "s".into(),
            messages: vec![Message::user_text("hi")],
            tools: vec![],
            max_tokens: 100,
            reasoning: Some((crate::reasoning::Level::High, crate::reasoning::Style::DeepSeek)),
        };
        let b = build_body(&req, false);
        assert_eq!(b["thinking"]["type"], "enabled");
        assert_eq!(b["reasoning_effort"], "high");
    }

}
