use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
    /// Inline image attachment: base64 payload without the data-URL prefix.
    Image {
        media_type: String,
        data: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<Part>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Message { role: Role::User, parts: vec![Part::Text { text: text.into() }] }
    }

    /// User message with a text prompt plus one or more image parts.
    pub fn user_with_images(text: impl Into<String>, images: Vec<Part>) -> Self {
        let mut parts = vec![Part::Text { text: text.into() }];
        parts.extend(images);
        Message { role: Role::User, parts }
    }
}

#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
}

impl Usage {
    pub fn add(&mut self, o: &Usage) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
    }
}

#[derive(Clone, Debug)]
pub enum StreamEvent {
    Text(String),
    ToolUse { id: String, name: String, input: Value },
    /// The provider reported how much this round costs mid-stream.
    /// `prompt` is the whole window as the provider counts it (cached input
    /// included); cache detail is only reconciled on `Done`.
    Usage { prompt: u64, output: u64 },
    /// The provider reports the reply was cut off at `max_tokens`.
    /// May carry partial text or broken tool arguments; treat the round as incomplete.
    Truncated,
    Done(Usage),
}

#[derive(Clone, Debug)]
pub struct Request {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    /// Reasoning level and its wire encoding; `None` sends nothing.
    pub reasoning: Option<(crate::reasoning::Level, crate::reasoning::Style)>,
}

/// Rough token cost of one inline image (vision models bill roughly this).
pub const IMAGE_TOKEN_ESTIMATE: usize = 1_200;

/// Rough token estimate: ~4 chars per token.
pub fn estimate_tokens(messages: &[Message]) -> usize {
    let mut chars = 0usize;
    for m in messages {
        for p in &m.parts {
            chars += match p {
                Part::Text { text } => text.len(),
                Part::ToolUse { name, input, .. } => name.len() + input.to_string().len(),
                Part::ToolResult { content, .. } => content.len(),
                // Images are billed by the provider as a fixed per-image cost,
                // not by the length of their base64 payload.
                Part::Image { .. } => IMAGE_TOKEN_ESTIMATE * 4,
            };
        }
    }
    chars / 4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_tokens_charges_image_fixed_cost() {
        let big = vec![Part::Image { media_type: "image/png".into(), data: "A".repeat(400_000) }];
        let msgs = vec![Message::user_with_images("look", big)];
        let tokens = estimate_tokens(&msgs);
        // 1 text token-ish for "look" + fixed image cost, not 100k from base64 length.
        assert!(tokens >= IMAGE_TOKEN_ESTIMATE, "got {tokens}");
        assert!(tokens < IMAGE_TOKEN_ESTIMATE + 100, "base64 must not inflate the estimate: {tokens}");
    }

    #[test]
    fn user_with_images_puts_text_first() {
        let msg = Message::user_with_images(
            "hi",
            vec![Part::Image { media_type: "image/png".into(), data: "aGVsbG8=".into() }],
        );
        assert!(matches!(&msg.parts[0], Part::Text { text } if text == "hi"));
        assert!(matches!(&msg.parts[1], Part::Image { .. }));
    }
}
