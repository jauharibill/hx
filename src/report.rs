//! Text of the read-only slash commands, shared by the chat prompt and the
//! messaging channels so both report the same thing.

use crate::config::{McpServerConfig, ResolvedModel};
use crate::engine::{CompactReport, Engine};
use crate::mcp::{Health, McpManager};
use crate::session::SessionRow;

pub fn fmt_count(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// One clean line for picker rows. Em/en-dashes become `-`, because the
/// picker treats ` — ` rows as section headers.
pub fn one_line(s: &str) -> String {
    s.replace(['—', '–'], "-").split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn mcp_name(c: &McpServerConfig) -> String {
    let n = c.name.trim();
    if n.is_empty() { "<unnamed>".into() } else { n.into() }
}

/// `/status`; `used` is the estimated size of the stored context in tokens.
pub fn status_lines(engine: &Engine, key: &str, current: &ResolvedModel, used: usize) -> Vec<String> {
    let limit = engine.cfg.limits.context_limit();
    let (used_k, limit_k) = (crate::tui::compact_tokens(used), crate::tui::compact_tokens(limit));
    let summary = format!("{}% · {used_k} / {limit_k}", used * 100 / limit.max(1));
    vec![
        format!("session  : {key}"),
        format!("provider : {}", current.provider),
        format!("base url : {}", current.base_url),
        format!("model    : {}", current.model),
        format!("name     : {}", current.name),
        format!("api key  : {}", if current.api_key.is_empty() { "missing" } else { "set" }),
        format!("permission: {}", engine.mode()),
        format!("reasoning: {}", current.reasoning_label()),
        format!("context  : {} ({}, limit {} tokens)", summary, fmt_count(used as i64), fmt_count(limit as i64)),
        format!("presets  : {}", engine.cfg.preset.len()),
    ]
}

/// `/stats`.
pub fn stats_lines(s: &SessionRow) -> Vec<String> {
    vec![
        format!("session : {}", s.key),
        format!("turns   : {}", fmt_count(s.turns)),
        format!(
            "input   : {} tokens (cache read {}, cache write {})",
            fmt_count(s.input),
            fmt_count(s.cache_read),
            fmt_count(s.cache_write)
        ),
        format!("output  : {} tokens", fmt_count(s.output)),
        format!("cache   : {:.0}%", s.cache_hit_pct()),
        format!("messages: {}", s.messages),
    ]
}

/// `/memory` without a note.
pub fn memory_lines(engine: &Engine) -> Vec<String> {
    if !engine.cfg.agents.enabled {
        return vec!["agents memory disabled in config ([agents] enabled = false)".into()];
    }
    if engine.agents_files.is_empty() {
        return vec![format!(
            "no memory file (create AGENTS.md in {}, or ~/.hx/AGENTS.md or ~/AGENTS.md)",
            engine.workdir.display()
        )];
    }
    let mut out = Vec::new();
    for f in &engine.agents_files {
        out.push(format!("{}: {} bytes{}", f.display, f.bytes, if f.truncated { " (clipped)" } else { "" }));
        out.extend(f.content.lines().map(str::to_string));
    }
    out
}

/// Live probe of one MCP server plus the tools it registered.
pub async fn mcp_lines(manager: &McpManager, c: &McpServerConfig) -> Vec<String> {
    let name = mcp_name(c);
    let health = manager.check(std::slice::from_ref(c)).await.pop().map(|h| h.health).unwrap_or(Health::Disabled);
    let mut out = vec![match health {
        Health::Connected => format!("{name}: connected"),
        Health::Reachable => {
            format!("{name}: answers now but was not loaded at startup — /reload or restart to use its tools")
        }
        Health::Down(e) => format!("{name}: down — {e}"),
        Health::Disabled => format!("{name}: disabled in config"),
    }];
    let tools: Vec<_> = manager.tools().iter().filter(|t| t.server == name).collect();
    if tools.is_empty() {
        out.push("  no tools registered".into());
    } else {
        out.push("  tools:".into());
        out.extend(tools.iter().map(|t| format!("    {}  ·  {}", t.name, one_line(&t.description))));
    }
    out
}

/// Outcome line of `/compact`; `keep` is how many recent messages always stay.
pub fn compact_line(r: &CompactReport, keep: usize) -> String {
    if r.compacted {
        format!(
            "compacted · {} → {} messages · ~{} → ~{} tokens",
            r.before,
            r.after,
            fmt_count(r.tokens_before as i64),
            fmt_count(r.tokens_after as i64)
        )
    } else {
        format!("nothing to compact ({} messages; the last {keep} are always kept)", r.before)
    }
}
