pub mod anthropic;
pub mod openai;

use crate::model::{Request, StreamEvent};
use anyhow::Result;
use futures_util::Stream;
use std::pin::Pin;

pub type EventStream = Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>;

pub trait Provider: Send + Sync {
    fn stream(&self, req: Request) -> EventStream;
}

/// Normalize an OpenAI-compatible base URL to an endpoint path.
/// `https://api.openai.com` -> `https://api.openai.com/v1`
pub fn openai_base(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    if u.ends_with("/v1") {
        u.to_string()
    } else {
        format!("{u}/v1")
    }
}

/// Normalize an Anthropic base URL: `https://api.anthropic.com` -> `.../v1`.
pub fn anthropic_base(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    if u.ends_with("/v1") {
        u.to_string()
    } else {
        format!("{u}/v1")
    }
}

/// Stream SSE `data:` payloads out of an HTTP response body.
pub fn sse_lines(resp: reqwest::Response) -> impl Stream<Item = Result<String>> + Send {
    async_stream::stream! {
        use futures_util::StreamExt;
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    yield Err(anyhow::anyhow!("stream error: {e}"));
                    return;
                }
            };
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end_matches('\r').trim();
                if line.is_empty() {
                    continue;
                }
                if let Some(payload) = line.strip_prefix("data:") {
                    yield Ok(payload.trim().to_string());
                }
                // event: / :comment / other headers are irrelevant for SSE JSON
            }
        }
    }
}

pub fn truncate(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_string();
    }
    if limit == 0 {
        return String::new();
    }
    // keep head/tail, cutting only on char boundaries
    let head = (limit * 2 / 3).max(1).min(limit);
    let tail = limit - head;
    let head_cut = char_boundary(s, head.min(s.len()));
    let tail_cut = char_boundary(s, s.len() - tail.min(s.len()));
    if tail_cut <= head_cut {
        return s.chars().take(limit).collect();
    }
    format!(
        "{}\n…[truncated {} chars]…\n{}",
        &s[..head_cut],
        s.len() - head_cut - (s.len() - tail_cut),
        &s[tail_cut..]
    )
}

fn char_boundary(s: &str, i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    let mut i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}
