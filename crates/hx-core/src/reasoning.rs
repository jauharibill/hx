//! Reasoning level ("thinking effort") and how each provider family spells it.
//!
//! The user picks one portable level; a small per-family adapter turns it into
//! the wire fields that family understands. Families differ in two ways:
//! which knobs exist (an on/off toggle, a discrete effort, both) and what the
//! fields are called. See docs/plans/reasoning-level.md §8.

use serde_json::{json, Value};
use std::fmt;
use std::str::FromStr;

/// Portable reasoning level. `Off` asks the model not to think where the
/// provider allows it; providers with forced thinking simply ignore it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Off,
    Low,
    Medium,
    High,
    Max,
}

impl Level {
    pub const ALL: [Level; 5] = [Level::Off, Level::Low, Level::Medium, Level::High, Level::Max];

    pub fn as_str(self) -> &'static str {
        match self {
            Level::Off => "off",
            Level::Low => "low",
            Level::Medium => "medium",
            Level::High => "high",
            Level::Max => "max",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Level {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" | "0" => Ok(Level::Off),
            "low" | "minimal" => Ok(Level::Low),
            "medium" | "med" | "mid" => Ok(Level::Medium),
            "high" => Ok(Level::High),
            "max" | "xhigh" => Ok(Level::Max),
            other => Err(format!("unknown reasoning level `{other}` (use off | low | medium | high | max)")),
        }
    }
}

/// Parse an optional config/CLI value: empty means "not set".
pub fn parse_opt(s: &str) -> Result<Option<Level>, String> {
    if s.trim().is_empty() {
        Ok(None)
    } else {
        s.parse().map(Some)
    }
}

/// How a provider family encodes reasoning on the OpenAI-compatible wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// OpenAI: `reasoning_effort` low/medium/high (+ none/xhigh on newer models).
    OpenAi,
    /// DeepSeek: `thinking{type}` toggle + `reasoning_effort` low/high/max.
    DeepSeek,
    /// Qwen / DashScope: `enable_thinking` toggle + `reasoning_effort`.
    Qwen,
    /// Z.ai GLM: `thinking{type}` toggle only, no levels.
    Zai,
    /// Unknown family: plain `reasoning_effort` (the de-facto standard);
    /// `off` sends nothing.
    Generic,
}

impl Style {
    pub fn as_str(self) -> &'static str {
        match self {
            Style::OpenAi => "openai",
            Style::DeepSeek => "deepseek",
            Style::Qwen => "qwen",
            Style::Zai => "zai",
            Style::Generic => "generic",
        }
    }

    /// Explicit config value, or `None` for auto-detection.
    pub fn parse(s: &str) -> Result<Option<Style>, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(None),
            "openai" => Ok(Some(Style::OpenAi)),
            "deepseek" => Ok(Some(Style::DeepSeek)),
            "qwen" | "dashscope" => Ok(Some(Style::Qwen)),
            "zai" | "z.ai" | "glm" | "zhipu" => Ok(Some(Style::Zai)),
            "generic" => Ok(Some(Style::Generic)),
            other => Err(format!(
                "unknown reasoning_style `{other}` (use auto | openai | deepseek | qwen | zai | generic)"
            )),
        }
    }

    /// Guess the family from the model id (proxies prefix it, e.g.
    /// `sumopod/deepseek-v4-flash`, so only the last segment is looked at).
    pub fn detect(model: &str) -> Style {
        let m = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
        if m.starts_with("deepseek") {
            Style::DeepSeek
        } else if m.starts_with("qwen") || m.starts_with("qwq") {
            Style::Qwen
        } else if m.starts_with("glm") {
            Style::Zai
        } else if m.starts_with("gpt-") || m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") {
            Style::OpenAi
        } else {
            Style::Generic
        }
    }

    pub fn resolve(explicit: &str, model: &str) -> Style {
        Style::parse(explicit).ok().flatten().unwrap_or_else(|| Style::detect(model))
    }

    /// Levels that actually change something for this family.
    pub fn levels(self) -> &'static [Level] {
        match self {
            Style::Zai => &[Level::Off, Level::High],
            Style::DeepSeek => &[Level::Off, Level::Low, Level::High, Level::Max],
            _ => &[Level::Off, Level::Low, Level::Medium, Level::High, Level::Max],
        }
    }
}

/// Effort string for families with a discrete effort knob.
fn effort(style: Style, level: Level) -> &'static str {
    match (style, level) {
        // DeepSeek has no medium; round up so "medium" is never weaker than asked.
        (Style::DeepSeek, Level::Medium) => "high",
        (Style::OpenAi | Style::Generic, Level::Max) => "high",
        (_, l) => l.as_str(),
    }
}

/// Add the reasoning fields for `level` to an OpenAI-compatible request body.
pub fn apply_openai(body: &mut Value, style: Style, level: Level) {
    match style {
        Style::OpenAi | Style::Generic => {
            if level != Level::Off {
                body["reasoning_effort"] = json!(effort(style, level));
            }
        }
        Style::DeepSeek => {
            if level == Level::Off {
                body["thinking"] = json!({"type": "disabled"});
            } else {
                body["thinking"] = json!({"type": "enabled"});
                body["reasoning_effort"] = json!(effort(style, level));
            }
        }
        Style::Qwen => {
            body["enable_thinking"] = json!(level != Level::Off);
            if level != Level::Off {
                body["reasoning_effort"] = json!(effort(style, level));
            }
        }
        Style::Zai => {
            let t = if level == Level::Off { "disabled" } else { "enabled" };
            body["thinking"] = json!({"type": t});
        }
    }
    if level != Level::Off && matches!(style, Style::DeepSeek | Style::OpenAi) {
        // Thinking mode rejects sampling knobs on these families.
        if let Some(o) = body.as_object_mut() {
            o.remove("temperature");
            o.remove("top_p");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body() -> Value {
        json!({"model": "m", "messages": []})
    }

    #[test]
    fn parses_levels_and_aliases() {
        assert_eq!("HIGH".parse::<Level>().unwrap(), Level::High);
        assert_eq!("none".parse::<Level>().unwrap(), Level::Off);
        assert_eq!("xhigh".parse::<Level>().unwrap(), Level::Max);
        assert!("turbo".parse::<Level>().is_err());
        assert_eq!(parse_opt("").unwrap(), None);
    }

    #[test]
    fn detects_family_through_proxy_prefixes() {
        assert_eq!(Style::detect("sumopod/deepseek-v4-flash"), Style::DeepSeek);
        assert_eq!(Style::detect("Qwen/Qwen3.7-Max"), Style::Qwen);
        assert_eq!(Style::detect("glm-5.4"), Style::Zai);
        assert_eq!(Style::detect("gpt-5.4"), Style::OpenAi);
        assert_eq!(Style::detect("claude-sonnet-5"), Style::Generic);
        assert_eq!(Style::resolve("zai", "whatever"), Style::Zai);
    }

    #[test]
    fn openai_effort_only_when_on() {
        let mut b = body();
        apply_openai(&mut b, Style::OpenAi, Level::Off);
        assert!(b.get("reasoning_effort").is_none());
        apply_openai(&mut b, Style::OpenAi, Level::Max);
        assert_eq!(b["reasoning_effort"], "high");
    }

    #[test]
    fn deepseek_toggle_and_effort() {
        let mut b = body();
        b["temperature"] = json!(0.2);
        apply_openai(&mut b, Style::DeepSeek, Level::Medium);
        assert_eq!(b["thinking"]["type"], "enabled");
        assert_eq!(b["reasoning_effort"], "high");
        assert!(b.get("temperature").is_none());
        let mut b = body();
        apply_openai(&mut b, Style::DeepSeek, Level::Off);
        assert_eq!(b["thinking"]["type"], "disabled");
        assert!(b.get("reasoning_effort").is_none());
    }

    #[test]
    fn qwen_and_zai() {
        let mut b = body();
        apply_openai(&mut b, Style::Qwen, Level::Low);
        assert_eq!(b["enable_thinking"], true);
        assert_eq!(b["reasoning_effort"], "low");
        let mut b = body();
        apply_openai(&mut b, Style::Zai, Level::Low);
        assert_eq!(b["thinking"]["type"], "enabled");
        assert!(b.get("reasoning_effort").is_none());
        apply_openai(&mut b, Style::Zai, Level::Off);
        assert_eq!(b["thinking"]["type"], "disabled");
    }
}
