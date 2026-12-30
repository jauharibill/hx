//! Minimal full-screen terminal UI for `hx chat`.
//!
//! A bordered log box keeps its own scroll offset (mouse wheel, PgUp/PgDn,
//! arrows, End) so long output never relies on the terminal's scrollback. The
//! box redraws on a tick, which is also where the "working" spinner lives, and
//! approval prompts are answered inline in a box above the input line. The
//! input is a small multi-line editor: ←/→/↑/↓, Home/End, Ctrl-A/E, Delete,
//! Shift/Alt+Enter or Ctrl-J for a line break, and bracketed paste.
//!
//! Built on crossterm only — no ratatui, no extra runtime.

use crate::cancel::Cancel;
use anyhow::Result;
use base64::Engine as _;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
    PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::style::Print;
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use futures_util::StreamExt;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

const SPINNER: [&str; 6] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴"];
const TICK: Duration = Duration::from_millis(90);
/// Frame interval while streamed text is being typed out.
const TYPE_TICK: Duration = Duration::from_millis(30);
/// Rows of the slash-command popup that are visible at once.
const POPUP_ROWS: usize = 6;
/// Rows a list picker (`/skills`, `/mcp`, models, sessions) may use — the
/// completion popup stays at `POPUP_ROWS`, but a real list should fill more of
/// a tall terminal before it starts scrolling.
const LIST_POPUP_ROWS: usize = 16;
/// Rows reserved below the input box for the live context/model footer. The
/// key hints live at the bottom of the side panel, the spinner in the log.
pub const FOOTER_ROWS: usize = 1;
/// Hint shown beside `⠋ calculating…` while a prompt runs.
pub const ESC_INTERRUPT_HINT: &str = "esc 2x to interrupt";

/// What a fresh `Esc` press during a running turn means: the first one
/// interrupts, a second one while it is still running force-stops it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InterruptAction {
    Interrupt,
    ForceStop,
}

fn interrupt_action(already_interrupting: bool) -> InterruptAction {
    if already_interrupting {
        InterruptAction::ForceStop
    } else {
        InterruptAction::Interrupt
    }
}
/// Rows the input box's own frame costs: its top and bottom border.
pub const INPUT_FRAME_ROWS: usize = 2;

/// Blank rows inside the input box above and below the text, so the prompt
/// breathes. Dropped on short terminals (see [`input_pad_rows`]).
const INPUT_PAD_ROWS: usize = 1;

/// Padding rows actually used on a `rows`-tall terminal: none below 24 rows,
/// where every line goes to the log.
fn input_pad_rows(rows: usize) -> usize {
    if rows >= 24 { INPUT_PAD_ROWS } else { 0 }
}

/// One slash command, shown in `/help` and in the completion popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: &'static str,
    pub args: &'static str,
    pub desc: &'static str,
}

impl SlashCommand {
    /// The command as typed, e.g. `/image <path>`.
    pub fn signature(&self) -> String {
        if self.args.is_empty() {
            format!("/{}", self.name)
        } else {
            format!("/{} {}", self.name, self.args)
        }
    }

    /// The command with no placeholder arguments: `/model`. Used when the user
    /// confirms a completion with Enter, so a bare command is never submitted
    /// with its literal `[name]` placeholder.
    pub fn command(&self) -> String {
        format!("/{}", self.name)
    }

    /// What Tab fills into the input: the bare command plus a trailing space
    /// when it takes arguments, so the user types the real value.
    pub fn fill(&self) -> String {
        if self.args.is_empty() {
            self.command()
        } else {
            format!("{} ", self.command())
        }
    }
}

/// Every command the chat prompt understands. Single source of truth for the
/// popup, `/help`, and tests.
pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand { name: "menu", args: "", desc: "interactive menu (switch model, stats, update, ...)" },
    SlashCommand { name: "model", args: "[name]", desc: "pick a model interactively, or switch by preset/model id" },
    SlashCommand { name: "models", args: "", desc: "pick a model interactively (presets + provider models)" },
    SlashCommand { name: "connect", args: "", desc: "connect a provider interactively (api key, base url, model)" },
    SlashCommand { name: "providers", args: "", desc: "list providers: switch to another model, show details, or delete one" },
    SlashCommand {
        name: "permissions",
        args: "[plan|ask|yolo]",
        desc: "show or switch the permission (plan | ask | yolo)",
    },
    SlashCommand {
        name: "reasoning",
        args: "[off|low|medium|high|max|default]",
        desc: "show or set the reasoning (thinking) level for this session",
    },
    SlashCommand { name: "sessions", args: "", desc: "list sessions and resume one" },
    SlashCommand { name: "session", args: "[name|rename <new>|delete [name]]", desc: "show, switch, rename or delete a session" },
    SlashCommand { name: "history", args: "[n|all]", desc: "show the stored history of this session" },
    SlashCommand { name: "title", args: "[auto|clear|<text>]", desc: "show, set or auto-derive the session title from the conversation" },
    SlashCommand { name: "new", args: "[name]", desc: "start a new session and clear the log" },
    SlashCommand { name: "clear", args: "", desc: "clear this session's history and the log" },
    SlashCommand { name: "queue", args: "[show|clear|drop]", desc: "messages typed while the agent works (Enter queues them)" },
    SlashCommand { name: "steer", args: "<text>", desc: "add an instruction to the turn in flight at its next round" },
    SlashCommand { name: "image", args: "<path>", desc: "attach an image (png/jpeg/gif/webp) to the next message" },
    SlashCommand { name: "skills", args: "", desc: "pick a skill from a searchable list (starts a turn with it)" },
    SlashCommand { name: "memory", args: "[note]", desc: "show loaded memory files, or append a note with `hx memory <note>`" },
    SlashCommand { name: "mcp", args: "", desc: "pick an MCP server from a searchable list (state, error, tools)" },
    SlashCommand { name: "reload", args: "", desc: "reload config, skills, memory files and MCP servers (also automatic on change)" },
    SlashCommand { name: "stats", args: "", desc: "session token usage" },
    SlashCommand { name: "compact", args: "", desc: "summarise older messages now to free up context" },
    SlashCommand { name: "autocompact", args: "[on|off]", desc: "show or toggle automatic context compaction" },
    SlashCommand { name: "update", args: "[check]", desc: "check and install the latest hx release" },
    SlashCommand { name: "status", args: "", desc: "show session, provider, base URL, and model" },
    SlashCommand { name: "help", args: "", desc: "show this help" },
    SlashCommand { name: "quit", args: "", desc: "exit" },
];

/// Commands matching what the user typed after `/`.
/// Empty unless the input is a bare `/command` prefix (no space yet).
pub fn matching_commands(input: &str) -> Vec<&'static SlashCommand> {
    let Some(rest) = input.strip_prefix('/') else {
        return Vec::new();
    };
    if rest.contains(char::is_whitespace) {
        return Vec::new();
    }
    let needle = rest.to_ascii_lowercase();
    // A complete command name wins outright: typing `/model` must not highlight
    // (and run) `/models` just because it also contains "model".
    if let Some(exact) = SLASH_COMMANDS.iter().find(|c| c.name == needle) {
        return vec![exact];
    }
    SLASH_COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(&needle) || c.name.contains(&needle))
        .collect()
}


/// Visual scope of a transcript entry. Drives colour, gutter and label so the
/// prompt, the answer, tool logs and system notes are told apart at a glance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// What the user typed.
    User,
    /// The agent's answer (streamed).
    Assistant,
    /// Tool execution logs.
    Tool,
    /// Fenced code blocks from the model.
    Code,
    /// System notes: banner, usage footer, warnings.
    System,
    /// Failures.
    Error,
    /// A tool call that failed.
    ToolFail,
    /// The end-of-turn marker (model, time, speed).
    Done,
    /// A message the user queued while a turn was running.
    Queued,
}

impl Scope {
    /// Gutter character printed before every line of this scope.
    pub fn gutter(self) -> &'static str {
        match self {
            Scope::User => "▸",
            Scope::Assistant => " ",
            Scope::Tool => "│",
            Scope::System => "·",
            Scope::Code => "⎘",
            Scope::Error => "✗",
            Scope::ToolFail => "✗",
            Scope::Done => "■",
            Scope::Queued => "⌛",
        }
    }

    /// Short label shown in the left column (fixed width, so scopes line up).
    pub fn label(self) -> &'static str {
        match self {
            Scope::User => "you",
            Scope::Assistant => "hx",
            Scope::Tool => "tool",
            Scope::System => "sys",
            Scope::Code => "code",
            Scope::Error => "err",
            Scope::ToolFail => "tool",
            Scope::Done => "done",
            Scope::Queued => "queue",
        }
    }

    /// SGR code for the gutter + label.
    pub fn sgr(self) -> &'static str {
        match self {
            Scope::User => "1;36",
            Scope::Assistant => "",
            Scope::Tool => "32",
            Scope::System => "2",
            Scope::Code => "36",
            Scope::Error => "1;31",
            Scope::ToolFail => "1;31",
            Scope::Done => "1;32",
            Scope::Queued => "1;35",
        }
    }

    /// SGR code for the body text.
    pub fn body_sgr(self) -> &'static str {
        match self {
            Scope::User => "1",
            Scope::Assistant => "",
            Scope::Tool => "32",
            Scope::System => "2",
            Scope::Code => "36",
            Scope::Error => "31",
            Scope::ToolFail => "31",
            Scope::Done => "2",
            Scope::Queued => "35",
        }
    }
}

/// An entry in the transcript: body text plus its scope.
#[derive(Clone, Debug, PartialEq)]
pub struct LogLine {
    pub text: String,
    pub scope: Scope,
    /// True when this row continues the previous one (no gutter/label).
    pub continuation: bool,
    /// True while a tool call is still running (painted yellow).
    pub running: bool,
    /// Structured tool call behind this line, so the log can show it
    /// collapsed (a summary) or expanded (command + output).
    pub tool: Option<ToolCall>,
}

/// A tool call as recorded in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub name: String,
    /// The command / path / URL the call acted on.
    pub detail: String,
    /// `None` while running.
    pub ok: Option<bool>,
    pub preview: String,
    pub output: String,
    /// When the call started / finished, for the elapsed counter.
    pub started: Instant,
    pub ended: Option<Instant>,
}

impl LogLine {
    pub fn new(text: impl Into<String>, scope: Scope) -> Self {
        LogLine { text: text.into(), scope, continuation: false, running: false, tool: None }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub text: String,
    pub scope: Scope,
    pub continuation: bool,
    /// A tool call still in flight: painted yellow instead of green.
    pub running: bool,
    /// A markdown heading in the reply: painted bold.
    pub heading: bool,
    /// `(start, len)` in chars of a `Label:` prefix painted in the accent colour.
    pub accent: Option<(usize, usize)>,
    /// A line of a tool's output in the expanded view: plain dim text, no fill.
    pub output: bool,
    /// The step in progress (running tool, reply being streamed, or the
    /// `thinking…` placeholder): its label column shows the spinner.
    pub live: bool,
    /// Time spent in the step in progress (the placeholder or a running
    /// tool call); drawn after the text as a live counter.
    pub elapsed: Option<Duration>,
}

#[derive(Debug, Default, Clone)]
pub struct Snapshot {
    pub rows: Vec<Row>,
    /// Rows scrolled up from the bottom (0 = pinned to newest output).
    pub scroll: usize,
}

/// True if the visible log row `idx` belongs to a tool block (summary header,
/// wrapped command or output line): clicking it folds/unfolds the batch.
pub fn tool_row_toggle(rows: &[Row], idx: usize) -> bool {
    rows.get(idx).is_some_and(|r| matches!(r.scope, Scope::Tool | Scope::ToolFail))
}

/// Live facts shown in the right-hand panel: provider/model and permission,
/// plus how full the context window is (tokens used vs the model's limit).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Status {
    pub model: String,
    pub provider: String,
    pub mode: String,
    /// Working directory the chat was started in (shown in the panel).
    pub dir: String,
    /// Session title shown in the panel (the current store key).
    pub session: String,
    /// Tokens the next request would carry (history estimate).
    pub context_used: usize,
    /// The model's context window in tokens (0 = unknown).
    pub context_max: usize,
    /// Configured MCP servers and their last health check (panel "mcp").
    pub mcp: Vec<McpLine>,
    /// Share of the last turn's input served from the prompt cache.
    pub cache_pct: Option<f64>,
    /// Output tokens per second of the last turn.
    pub tok_per_sec: Option<f64>,
    /// One-line preview of the newest Ctrl+S instruction ("" while none waits).
    pub steer_preview: String,
}

/// One MCP server row in the side panel.
#[derive(Debug, Clone, PartialEq)]
pub struct McpLine {
    pub name: String,
    pub state: McpState,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum McpState {
    /// No check has finished yet.
    Checking,
    /// Loaded and answering.
    Connected,
    /// Answering now, but failed to load at startup (tools not available).
    Reachable,
    /// Not answering.
    Down,
    /// `enabled = false`.
    Disabled,
}

impl McpState {
    /// Marker cell shown before the server name; the renderer colours it.
    pub fn marker(self) -> char {
        match self {
            McpState::Connected => '●',
            McpState::Reachable => '◐',
            McpState::Checking => '◌',
            McpState::Down => '○',
            McpState::Disabled => '–',
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            McpState::Connected => "connected",
            McpState::Reachable => "reachable",
            McpState::Checking => "checking",
            McpState::Down => "disconnected",
            McpState::Disabled => "disabled",
        }
    }
}

impl Status {
    /// `42%` of the window, clamped to 100. `None` when the window is unknown.
    pub fn context_pct(&self) -> Option<usize> {
        if self.context_max == 0 {
            return None;
        }
        Some((self.context_used * 100 / self.context_max).min(100))
    }
}

/// `12345` → `12k`, `1200000` → `1.2M`. Short enough for a 24-cell panel.
pub fn compact_tokens(n: usize) -> String {
    if n >= 1_000_000 {
        let m = n as f64 / 1_000_000.0;
        if (m - m.round()).abs() < 0.05 {
            format!("{}M", m.round() as usize)
        } else {
            format!("{m:.1}M")
        }
    } else if n >= 1_000 {
        let k = n as f64 / 1_000.0;
        if k >= 100.0 {
            format!("{}k", k.round() as usize)
        } else if (k - k.round()).abs() < 0.05 {
            format!("{}k", k.round() as usize)
        } else {
            format!("{k:.1}k")
        }
    } else {
        n.to_string()
    }
}

#[derive(Default)]
struct Inner {
    lines: Vec<LogLine>,
    /// Line currently being streamed (no trailing newline yet).
    partial: String,
    /// Scope of the streamed line.
    partial_scope: Option<Scope>,
    /// True while inside a fenced code block.
    in_code: bool,
    scroll: usize,
    content_rows: usize,
    /// Bumped on every mutation of `lines`/`partial`.
    rev: u64,
    /// Wrapped rows cached for `(width, rev)`; a long session with a static
    /// transcript no longer re-wraps every line on every keypress/tick.
    cache: Option<(usize, u64, Vec<Row>)>,
    busy: bool,
    /// Streamed reply text not yet revealed by the typing animation.
    pending: String,
    /// Model + permission shown by the side panel.
    status: Status,
    /// Bumped when a background writer (the MCP health loop) changes
    /// `status`, so an idle prompt knows to repaint.
    status_rev: u64,
    /// Tool calls shown with their command and output (Ctrl-O) instead of
    /// folded into one summary row.
    tools_expanded: bool,
    /// The side panel's key-hint block is open (Ctrl+P); hidden by default.
    keys_shown: bool,
    /// Start of the current step (waiting for the model, or a tool call),
    /// for the elapsed counter on the live row.
    step_since: Option<Instant>,
    /// Permission picked with Shift+Tab, waiting for the REPL to arm it.
    mode_request: Option<crate::guard::PermissionMode>,
    /// Prompts typed with Enter while a turn runs. The REPL pops them FIFO
    /// after each turn; Ctrl+S lines go to the turn's `Steer` mailbox instead.
    queued: VecDeque<String>,
    /// How many Ctrl+S lines are sitting in the running turn's mailbox, waiting
    /// to be read at its next round. Display only — the mailbox is authoritative.
    steer_pending: usize,
}

/// Shared transcript between the agent turn (writer) and the renderer (reader).
#[derive(Clone, Default)]
pub struct Transcript {
    inner: Arc<Mutex<Inner>>,
}

impl Transcript {
    pub fn new() -> Self {
        Transcript::default()
    }

    /// Append one logical line (wrapped later at render width) and re-pin to the bottom.
    pub fn push(&self, text: impl Into<String>, scope: Scope) {
        let mut g = self.inner.lock().unwrap();
        flush_pending(&mut g);
        g.lines.push(LogLine::new(text, scope));
        g.rev += 1;
    }


    /// Record a tool call that just started: shown yellow ("→ bash  cmd")
    /// until its result arrives.
    pub fn tool_started(&self, name: &str, detail: &str) {
        let mut g = self.inner.lock().unwrap();
        flush_pending(&mut g);
        g.lines.push(LogLine {
            text: format!("→ {name}"),
            scope: Scope::Tool,
            continuation: false,
            running: true,
            tool: Some(ToolCall {
                name: name.to_string(),
                detail: detail.to_string(),
                ok: None,
                preview: String::new(),
                output: String::new(),
                started: Instant::now(),
                ended: None,
            }),
        });
        g.rev += 1;
        if g.busy {
            g.step_since = Some(Instant::now());
        }
    }

    /// Complete the newest running call to `name`, turning the row green (or
    /// red on failure) with its result preview. Falls back to appending a new
    /// row when the start was not recorded in this transcript.
    pub fn tool_finished(&self, name: &str, ok: bool, preview: &str, output: &str) {
        let mark = if ok { "✓" } else { "✗" };
        let text = format!("{mark} {name}  {preview}");
        let scope = if ok { Scope::Tool } else { Scope::ToolFail };
        let mut g = self.inner.lock().unwrap();
        flush_pending(&mut g);
        if g.busy {
            g.step_since = Some(Instant::now());
        }
        if let Some(line) = g
            .lines
            .iter_mut()
            .rev()
            .find(|l| l.running && l.scope == Scope::Tool && l.text == format!("→ {name}"))
        {
            line.text = text;
            line.scope = scope;
            line.running = false;
            if let Some(t) = line.tool.as_mut() {
                t.ok = Some(ok);
                t.preview = preview.to_string();
                t.output = output.to_string();
                t.ended = Some(Instant::now());
            }
            g.rev += 1;
            return;
        }
        let mut line = LogLine::new(text, scope);
        line.tool = Some(ToolCall {
            name: name.to_string(),
            detail: String::new(),
            ok: Some(ok),
            preview: preview.to_string(),
            output: output.to_string(),
            started: Instant::now(),
            ended: Some(Instant::now()),
        });
        g.lines.push(line);
        g.rev += 1;
    }

    /// Flip between folded tool calls (one summary row per run of calls)
    /// and the expanded view (each call with its command and output).
    pub fn toggle_tools_expanded(&self) -> bool {
        let mut g = self.inner.lock().unwrap();
        g.tools_expanded = !g.tools_expanded;
        g.rev += 1;
        g.tools_expanded
    }

    pub fn tools_expanded(&self) -> bool {
        self.inner.lock().unwrap().tools_expanded
    }

    /// Show or hide the side panel's key hints (Ctrl+P).
    pub fn toggle_keys(&self) -> bool {
        let mut g = self.inner.lock().unwrap();
        g.keys_shown = !g.keys_shown;
        g.rev += 1;
        g.status_rev += 1;
        g.keys_shown
    }

    pub fn keys_shown(&self) -> bool {
        self.inner.lock().unwrap().keys_shown
    }

    /// Feed streamed text: complete rows become log lines, the tail stays as a
    /// partial row until a newline (or `finish_partial`) arrives.
    pub fn push_text(&self, chunk: &str) {
        self.push_text_scoped(chunk, Scope::Assistant);
    }

    /// Like [`Transcript::push_text`] but with an explicit scope.
    ///
    /// Fenced code blocks are split into their own scope so they render as a
    /// separate block instead of being mixed into the prose.
    pub fn push_text_scoped(&self, chunk: &str, scope: Scope) {
        let mut g = self.inner.lock().unwrap();
        flush_pending(&mut g);
        feed(&mut g, chunk, scope);
    }

    /// Queue streamed reply text for the typing animation; [`Self::advance`]
    /// reveals it word by word. Any other write flushes the queue first, so
    /// ordering against tool rows and notes is kept.
    pub fn stream_text(&self, chunk: &str) {
        self.inner.lock().unwrap().pending.push_str(chunk);
    }

    pub fn has_pending(&self) -> bool {
        !self.inner.lock().unwrap().pending.is_empty()
    }

    /// Reveal the next slice of queued text, ending on a word boundary. The
    /// slice grows with the backlog, so a fast model never leaves the log far
    /// behind the stream.
    pub fn advance(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.pending.is_empty() {
            return;
        }
        let want = (g.pending.chars().count() / 6).max(4);
        let mut end = g.pending.len();
        let mut seen = 0usize;
        for (i, c) in g.pending.char_indices() {
            if seen >= want && c.is_whitespace() {
                end = i + c.len_utf8();
                break;
            }
            seen += 1;
        }
        let chunk: String = g.pending.drain(..end).collect();
        feed(&mut g, &chunk, Scope::Assistant);
    }

    /// Reveal all queued text at once.
    pub fn flush_stream(&self) {
        flush_pending(&mut self.inner.lock().unwrap());
    }
}

/// Reveal any queued streamed text before another write lands.
fn flush_pending(g: &mut Inner) {
    if !g.pending.is_empty() {
        let chunk = std::mem::take(&mut g.pending);
        feed(g, &chunk, Scope::Assistant);
    }
}

/// Append streamed text to the transcript (see [`Transcript::push_text_scoped`]).
fn feed(g: &mut Inner, chunk: &str, scope: Scope) {
    {
        if g.partial_scope.is_none() {
            g.partial_scope = Some(scope);
        }
        let mut in_code = g.in_code;

        let mut lines = chunk.split('\n').peekable();
        while let Some(raw_line) = lines.next() {
            // A line may open and/or close a fence; process it segment by segment.
            let mut seg = raw_line;
            loop {
                let fence = seg.find("```");
                let (before, after) = match fence {
                    Some(p) => (&seg[..p], Some(&seg[p + 3..])),
                    None => (seg, None),
                };

                if !before.is_empty() {
                    g.partial.push_str(before);
                }

                let Some(rest) = after else { break };

                if in_code {
                    // closing fence: end of the code block
                    let done = std::mem::take(&mut g.partial);
                    if !done.trim().is_empty() {
                        g.lines.push(LogLine::new(done, Scope::Code));
                    }
                    in_code = false;
                    g.partial_scope = Some(scope);
                } else {
                    // opening fence: prose ends, code starts
                    let done = std::mem::take(&mut g.partial);
                    if !done.trim().is_empty() {
                        let sc = g.partial_scope.unwrap_or(scope);
                        g.lines.push(LogLine::new(done, sc));
                    }
                    in_code = true;
                    g.partial_scope = Some(Scope::Code);
                }

                seg = rest;
                if seg.is_empty() {
                    break;
                }
            }

            // The newline after this line terminates the row.
            if lines.peek().is_some() {
                let done = std::mem::take(&mut g.partial);
                let sc = g.partial_scope.unwrap_or(scope);
                g.lines.push(LogLine::new(done, sc));
            }
        }
        g.in_code = in_code;
        g.rev += 1;
    }
}

impl Transcript {
    /// Flush a pending partial row into a normal line.
    pub fn finish_partial(&self) {
        let mut g = self.inner.lock().unwrap();
        flush_pending(&mut g);
        if !g.partial.is_empty() {
            let done = std::mem::take(&mut g.partial);
            let sc = g.partial_scope.take().unwrap_or(Scope::Assistant);
            g.lines.push(LogLine::new(done, sc));
        } else {
            g.partial_scope = None;
        }
        g.rev += 1;
    }

    /// Drop every log line: used when the chat moves to a brand-new session
    /// (`/new`, `/clear`) so the screen starts clean. Streamed partials and the scroll
    /// offset go with them; the side-panel status is kept, since the model,
    /// mode and location are re-pushed by the caller.
    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.lines.clear();
        g.partial.clear();
        g.pending.clear();
        // A clean screen means a clean queue: prompts typed for the session
        // being left behind must not run in the new one.
        g.queued.clear();
        g.steer_pending = 0;
        g.status.steer_preview.clear();
        g.scroll = 0;
        g.rev += 1;
    }

    pub fn set_busy(&self, busy: bool) {
        let mut g = self.inner.lock().unwrap();
        g.busy = busy;
        g.step_since = busy.then(Instant::now);
        if busy {
            // Whatever the previous turn's mailbox showed is history now.
            g.steer_pending = 0;
            g.status.steer_preview.clear();
        }
    }

    pub fn is_busy(&self) -> bool {
        self.inner.lock().unwrap().busy
    }

    /// The current "working" verb (Thinking…, Running…) for the agent-status
    /// report, or `None` when idle. Reuses the same elapsed timer the live row
    /// shows so the tab word and the on-screen word agree.
    pub fn working_word(&self) -> Option<String> {
        let g = self.inner.lock().unwrap();
        if !g.busy {
            return None;
        }
        let waited = g.step_since.map(|t| t.elapsed()).unwrap_or_default();
        Some(format!("{}…", thinking_word(waited)))
    }

    /// Update the side-panel facts (model + provider + permission) without
    /// touching the context meter, which is fed separately by [`Self::set_context`].
    pub fn set_status(&self, model: &str, provider: &str, mode: &str) {
        let mut g = self.inner.lock().unwrap();
        g.status.model = model.into();
        g.status.provider = provider.into();
        g.status.mode = mode.into();
    }

    /// Shift+Tab: switch the shown permission to the next one (plan → ask → yolo)
    /// and leave it for the REPL to arm via [`Self::take_mode_request`].
    pub fn cycle_mode(&self) -> crate::guard::PermissionMode {
        let mut g = self.inner.lock().unwrap();
        let current = g.status.mode.parse().unwrap_or_default();
        let next = crate::guard::PermissionMode::next(current);
        g.status.mode = next.label().into();
        g.mode_request = Some(next);
        next
    }

    /// The permission chosen with Shift+Tab since the last call, if any.
    pub fn take_mode_request(&self) -> Option<crate::guard::PermissionMode> {
        self.inner.lock().unwrap().mode_request.take()
    }

    /// Queue a prompt typed with Enter while a turn runs.
    pub fn push_queued(&self, text: String) {
        let mut g = self.inner.lock().unwrap();
        g.queued.push_back(text);
        g.rev += 1;
        g.status_rev += 1;
    }

    /// Prompts waiting behind the current turn.
    pub fn queued_count(&self) -> usize {
        self.inner.lock().unwrap().queued.len()
    }

    /// Note a Ctrl+S line handed to the turn's mailbox, so the input strip can
    /// show it before the agent actually reads it.
    pub fn note_steer(&self, text: &str) {
        let mut g = self.inner.lock().unwrap();
        g.steer_pending += 1;
        g.status.steer_preview = truncate_display(text, 40);
        g.rev += 1;
        g.status_rev += 1;
    }

    /// The mailbox was drained: the instruction is in the conversation now.
    pub fn clear_steer_pending(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.steer_pending != 0 {
            g.steer_pending = 0;
            g.status.steer_preview.clear();
            g.rev += 1;
            g.status_rev += 1;
        }
    }

    pub fn steer_pending(&self) -> usize {
        self.inner.lock().unwrap().steer_pending
    }

    /// Pop the oldest queued prompt; the REPL runs queued prompts strictly
    /// one at a time.
    pub fn take_next_queued(&self) -> Option<String> {
        let mut g = self.inner.lock().unwrap();
        let item = g.queued.pop_front();
        if item.is_some() {
            g.rev += 1;
            g.status_rev += 1;
        }
        item
    }

    /// The prompts waiting behind the turn, oldest first (`/queue show`).
    pub fn queued_list(&self) -> Vec<String> {
        self.inner.lock().unwrap().queued.iter().cloned().collect()
    }

    /// Drop the queued prompt that will run next (`/queue drop`). False when empty.
    pub fn drop_last_queued(&self) -> Option<String> {
        let mut g = self.inner.lock().unwrap();
        let item = g.queued.pop_back();
        if item.is_some() {
            g.rev += 1;
            g.status_rev += 1;
        }
        item
    }

    /// Drop every queued prompt (`/queue clear`, session switches, exit).
    /// Returns how many were waiting so the caller can say so.
    pub fn clear_queue(&self) -> usize {
        let mut g = self.inner.lock().unwrap();
        let n = g.queued.len();
        g.queued.clear();
        g.steer_pending = 0;
        if n > 0 {
            g.rev += 1;
            g.status_rev += 1;
        }
        n
    }

    /// Last turn's prompt-cache hit share and output speed (sidebar).
    pub fn set_turn_stats(&self, cache_pct: f64, tok_per_sec: f64) {
        let mut g = self.inner.lock().unwrap();
        g.status.cache_pct = Some(cache_pct);
        g.status.tok_per_sec = Some(tok_per_sec);
        g.status_rev += 1;
    }

    /// Forget the last prompt's cache/speed numbers: a new prompt is starting
    /// (the footer shows "calculating…" until it ends) or the session changed,
    /// so the old figures no longer describe anything on screen.
    pub fn clear_turn_stats(&self) {
        let mut g = self.inner.lock().unwrap();
        g.status.cache_pct = None;
        g.status.tok_per_sec = None;
        g.status_rev += 1;
    }

    /// Update the working directory and session title shown in the side panel.
    pub fn set_location(&self, dir: &str, session: &str) {
        let mut g = self.inner.lock().unwrap();
        g.status.dir = dir.into();
        g.status.session = session.into();
    }

    /// Update the context meter: tokens the next request would carry and the
    /// window they have to fit in (0 = unknown, so no percentage is shown).
    pub fn set_context(&self, used: usize, max: usize) {
        let mut g = self.inner.lock().unwrap();
        g.status.context_used = used;
        g.status.context_max = max;
    }

    /// Feed the meter from a running turn: only the token count changes, the
    /// window stays the one the config/model established. Repainted by the
    /// spinner tick, so the percentage moves while the answer streams.
    pub fn set_context_used(&self, used: usize) {
        let mut g = self.inner.lock().unwrap();
        if g.status.context_used != used {
            g.status.context_used = used;
            g.status_rev += 1;
        }
    }

    /// Replace the MCP rows in the side panel (from the health loop). Only the
    /// server states are shown — no timestamp of the last check.
    pub fn set_mcp(&self, rows: Vec<McpLine>) {
        let mut g = self.inner.lock().unwrap();
        if g.status.mcp != rows {
            g.status.mcp = rows;
            g.status_rev += 1;
        }
    }

    /// Changes whenever a background writer updated the panel facts.
    pub fn status_rev(&self) -> u64 {
        self.inner.lock().unwrap().status_rev
    }

    /// Current side-panel facts.
    pub fn status(&self) -> Status {
        self.inner.lock().unwrap().status.clone()
    }

    pub fn scroll_up(&self, n: usize) {
        let mut g = self.inner.lock().unwrap();
        g.scroll += n;
        let max = g.content_rows.saturating_sub(1);
        if g.scroll > max {
            g.scroll = max;
        }
    }

    pub fn scroll_down(&self, n: usize) {
        let mut g = self.inner.lock().unwrap();
        g.scroll = g.scroll.saturating_sub(n);
    }

    pub fn scroll_to_bottom(&self) {
        self.inner.lock().unwrap().scroll = 0;
    }

    #[allow(dead_code)]
    pub fn scroll(&self) -> usize {
        self.inner.lock().unwrap().scroll
    }

    /// Wrap the transcript at `width` and return the visible slice.
    pub fn snapshot(&self, width: usize, height: usize) -> Snapshot {
        let mut g = self.inner.lock().unwrap();
        let stale = match &g.cache {
            Some((w, rev, _)) => *w != width || *rev != g.rev,
            None => true,
        };
        if stale {
            let mut rows: Vec<Row> = Vec::new();
            let mut in_list = false;
            let mut entries = tool_entries(&g.lines, g.tools_expanded);
            if !g.partial.is_empty() {
                let mut e = Entry::plain(g.partial.clone(), g.partial_scope.unwrap_or(Scope::Assistant));
                e.live = true;
                entries.push(e);
            }
            let entries = render_tables(entries, width.saturating_sub(REPLY_INDENT));
            let mut prev_kind: Option<Scope> = None;
            for Entry { text, scope, continuation, running, output, live } in entries {
                let text = text.as_str();
                // A blank spacer row between runs of different kinds (hx vs
                // tool), never between same-kind neighbours. Tool/ToolFail are
                // one kind, and Code belongs to the reply that produced it.
                if !continuation {
                    let kind = match scope {
                        Scope::ToolFail => Scope::Tool,
                        Scope::Code => Scope::Assistant,
                        s => s,
                    };
                    let gap = match prev_kind {
                        Some(prev) => prev != kind && !rows.last().map(|r| r.text.trim().is_empty()).unwrap_or(true),
                        None => false,
                    };
                    if gap {
                        rows.push(Row {
                            text: String::new(),
                            scope: Scope::System,
                            continuation: true,
                            running: false,
                            heading: false,
                            accent: None,
                            output: false,
                            live: false,
                            elapsed: None,
                        });
                    }
                    prev_kind = Some(kind);
                }
                let p = pretty_reply_line(text, scope, width, &mut in_list);
                // Tool rows are plain text now; a running one leaves room for
                // its spinner + counter.
                let wrap_w = match scope {
                    Scope::Tool | Scope::ToolFail if running => {
                        width.saturating_sub(LIVE_RESERVE + REPLY_INDENT).max(1)
                    }
                    Scope::Tool | Scope::ToolFail => width.saturating_sub(REPLY_INDENT).max(1),
                    // The prompt band keeps the same padding on the right.
                    Scope::User => width.saturating_sub(USER_PAD_X + 2 * USER_MARGIN_X).max(1),
                    _ => width,
                };
                // The answer (and the code blocks inside it) sits a couple of
                // cells right of the prompt, so the two never read as one
                // block even though the label column is gone.
                let indent = match scope {
                    Scope::Assistant | Scope::Code => REPLY_INDENT,
                    Scope::User => USER_PAD_X,
                    _ => 0,
                };
                let indented;
                let pretty = if indent > 0 && !p.text.trim().is_empty() {
                    indented = format!("{}{}", " ".repeat(indent), p.text);
                    indented.as_str()
                } else {
                    p.text.as_str()
                };
                for (i, part) in wrap_hanging(pretty, wrap_w, p.hang + indent).into_iter().enumerate() {
                    rows.push(Row {
                        text: part,
                        scope,
                        // only the first row of an entry carries the gutter/label
                        continuation: continuation || i > 0,
                        // the whole entry keeps the running flag so every
                        // wrapped row is painted the same
                        running,
                        heading: p.heading,
                        accent: if i == 0 { p.accent.map(|(s, l)| (s + indent, l)) } else { None },
                        output,
                        // only the labelled row carries the spinner
                        live: (live || running) && !continuation && i == 0,
                        elapsed: None,
                    });
                }
            }
            let rows = pad_user_bands(rows);
            g.cache = Some((width, g.rev, rows));
        }
        // While a prompt runs and no tool call is in flight, a status row at
        // the bottom carries the spinner and the elapsed counter: waiting for
        // the model, between steps, and also while a reply streams in (the
        // counter used to vanish as soon as the first text arrived).
        let cached = g.cache.as_ref().unwrap().2.len();
        let placeholder = g.busy && !g.cache.as_ref().unwrap().2.iter().any(|r| r.running);
        let total = cached + placeholder as usize;
        g.content_rows = total;
        let max_scroll = total.saturating_sub(height);
        if g.scroll > max_scroll {
            g.scroll = max_scroll;
        }
        let scroll = g.scroll;
        let end = total.saturating_sub(scroll);
        let start = end.saturating_sub(height);
        let rows = &g.cache.as_ref().unwrap().2;
        let mut visible = rows[start.min(cached)..end.min(cached)].to_vec();
        if placeholder {
            // One spinner only: the status row owns it, not the streamed reply.
            for r in visible.iter_mut() {
                r.live = false;
            }
        }
        if placeholder && end > cached {
            let waited = g.step_since.map(|t| t.elapsed()).unwrap_or_default();
            // Blank rows above and below so the live step breathes.
            let blank = || Row {
                text: String::new(),
                scope: Scope::System,
                continuation: true,
                running: false,
                heading: false,
                accent: None,
                output: false,
                live: false,
                elapsed: None,
            };
            if !visible.last().map(|r| r.text.trim().is_empty()).unwrap_or(true) {
                visible.push(blank());
            }
            visible.push(Row {
                text: format!("{}…", thinking_word(waited)),
                scope: Scope::Assistant,
                continuation: false,
                running: true,
                heading: false,
                accent: None,
                output: false,
                live: true,
                elapsed: Some(waited),
            });
            visible.push(blank());
        }
        // A running tool call counts its own time too.
        if let Some(since) = g.step_since {
            let tagged = visible.iter_mut().any(|r| {
                if r.live && r.running && r.elapsed.is_none() {
                    r.elapsed = Some(since.elapsed());
                    true
                } else {
                    false
                }
            });
            // A long command wraps: its labelled row (the one carrying the
            // spinner + counter) can scroll above a full window. Move the
            // counter onto the last visible row of the tool group instead
            // of losing the loading status entirely.
            if !tagged && rows[..end.min(cached)].iter().any(|r| r.running) {
                if let Some(r) = visible.iter_mut().rev().find(|r| matches!(r.scope, Scope::Tool | Scope::ToolFail)) {
                    r.live = true;
                    r.elapsed = Some(since.elapsed());
                }
            }
        }
        // The placeholder and its blank margins are appended past the cached
        // rows, so a full box would push the live row off the bottom (the
        // renderer only paints `height` rows). Keep the newest rows instead.
        if visible.len() > height {
            visible.drain(0..visible.len() - height);
        }
        Snapshot { rows: visible, scroll }
    }
}

/// Words cycled on the waiting row, one every [`THINKING_WORD_EVERY`],
/// the way Claude's CLI keeps a long wait visibly alive.
const THINKING_WORDS: [&str; 12] = [
    "Thinking",
    "Pondering",
    "Reasoning",
    "Mulling",
    "Cogitating",
    "Ruminating",
    "Brewing",
    "Percolating",
    "Noodling",
    "Synthesizing",
    "Crafting",
    "Conjuring",
];
const THINKING_WORD_EVERY: Duration = Duration::from_secs(3);

/// The verb shown after waiting `elapsed` for the model.
fn thinking_word(elapsed: Duration) -> &'static str {
    let i = (elapsed.as_secs() / THINKING_WORD_EVERY.as_secs()) as usize;
    THINKING_WORDS[i % THINKING_WORDS.len()]
}

/// `7s`, `1m 05s`, `1h 02m`: the live step counter.
fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s == 0 {
        // Sub-second work still has to look real: a green row that reads
        // "0s" right after a 25s "Thinking…" count looks like a broken
        // timer, even when the commands themselves were instant.
        format!("{:.1}s", d.as_secs_f64())
    } else if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// Cells kept free on a running tool row for the spinner and the counter.
const LIVE_RESERVE: usize = 12;

/// One logical line fed to the wrapper in [`Transcript::snapshot`].
struct Entry {
    text: String,
    scope: Scope,
    continuation: bool,
    running: bool,
    /// Tool output line in the expanded view.
    output: bool,
    /// The streamed reply row still being written.
    live: bool,
}

impl Entry {
    fn plain(text: String, scope: Scope) -> Self {
        Entry { text, scope, continuation: false, running: false, output: false, live: false }
    }
}

/// A markdown table row: `| a | b |` (outer pipes required).
fn table_cells(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    if t.len() < 2 || !t.starts_with('|') || !t.ends_with('|') {
        return None;
    }
    Some(t[1..t.len() - 1].split('|').map(|c| c.trim().to_string()).collect())
}

/// `|---|:--:|` — the header separator; returns per-column right alignment.
fn table_separator(cells: &[String]) -> Option<Vec<bool>> {
    cells
        .iter()
        .map(|c| {
            let core = c.trim_matches(':');
            (!core.is_empty() && core.chars().all(|ch| ch == '-'))
                .then(|| c.ends_with(':') && !c.starts_with(':'))
        })
        .collect()
}

/// Clip `s` to `w` cells, marking the cut with `…`.
fn clip_cell(s: &str, w: usize) -> String {
    if display_width(s) <= w {
        return s.to_string();
    }
    let mut out = truncate_display(s, w.saturating_sub(1));
    out.push('…');
    out
}

/// Draw markdown tables in the reply as aligned box-drawn grids. A table is a
/// header row, a `|---|` separator and its body rows; columns are sized to
/// their widest cell (markdown markers stripped) and shrunk, widest first,
/// until the grid fits `width`. The row still being streamed is left alone.
fn render_tables(entries: Vec<Entry>, width: usize) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::with_capacity(entries.len());
    let mut i = 0;
    while i < entries.len() {
        let is_row = |e: &Entry| e.scope == Scope::Assistant && !e.live && table_cells(&e.text).is_some();
        let sep = entries
            .get(i + 1)
            .filter(|e| is_row(e))
            .and_then(|e| table_separator(&table_cells(&e.text)?));
        let (true, Some(right)) = (is_row(&entries[i]), sep) else {
            out.push(clone_entry(&entries[i]));
            i += 1;
            continue;
        };
        let mut end = i + 2;
        while end < entries.len() && is_row(&entries[end]) {
            end += 1;
        }
        let cols = right.len();
        let rows: Vec<Vec<String>> = std::iter::once(i)
            .chain(i + 2..end)
            .map(|k| {
                let mut cells: Vec<String> = table_cells(&entries[k].text)
                    .unwrap_or_default()
                    .iter()
                    .map(|c| spans_plain(&parse_spans(c)))
                    .collect();
                cells.resize(cols, String::new());
                cells.truncate(cols);
                cells
            })
            .collect();
        let mut widths: Vec<usize> =
            (0..cols).map(|c| rows.iter().map(|r| display_width(&r[c])).max().unwrap_or(0).max(1)).collect();
        // Grid width: one border per column plus the closing one, and a space
        // either side of every cell.
        let grid = |w: &[usize]| w.iter().sum::<usize>() + 3 * w.len() + 1;
        while grid(&widths) > width {
            let (at, &max) = widths.iter().enumerate().max_by_key(|(_, w)| **w).unwrap();
            if max <= 3 {
                break;
            }
            widths[at] = max - 1;
        }
        let line = |l: char, m: char, r: char| {
            let mid: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            format!("{l}{}{r}", mid.join(&m.to_string()))
        };
        let cells = |r: &[String]| {
            let parts: Vec<String> = r
                .iter()
                .zip(&widths)
                .zip(&right)
                .map(|((c, &w), &ra)| {
                    let c = clip_cell(c, w);
                    let pad = " ".repeat(w.saturating_sub(display_width(&c)));
                    if ra { format!(" {pad}{c} ") } else { format!(" {c}{pad} ") }
                })
                .collect();
            format!("│{}│", parts.join("│"))
        };
        let first = &entries[i];
        let mut push = |text: String, cont: bool| {
            out.push(Entry {
                text,
                scope: Scope::Assistant,
                continuation: cont,
                running: false,
                output: false,
                live: false,
            });
        };
        push(line('┌', '┬', '┐'), first.continuation);
        push(cells(&rows[0]), true);
        push(line('├', '┼', '┤'), true);
        for r in &rows[1..] {
            push(cells(r), true);
        }
        push(line('└', '┴', '┘'), true);
        i = end;
    }
    out
}

fn clone_entry(e: &Entry) -> Entry {
    Entry {
        text: e.text.clone(),
        scope: e.scope,
        continuation: e.continuation,
        running: e.running,
        output: e.output,
        live: e.live,
    }
}

/// Output lines shown per call in the expanded view before a "… more" note.
const TOOL_OUTPUT_LINES: usize = 40;

/// Turn the transcript into wrapper entries. Folded (the default), each run
/// of consecutive tool calls becomes one summary row such as
/// `✓ 3 commands, 1 read, 1 edit` (a running call adds its command).
/// Expanded, every call shows `✓ bash  <command>` followed by its output.
fn tool_entries(lines: &[LogLine], expanded: bool) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = &lines[i];
        let Some(_) = &l.tool else {
            out.push(Entry {
                text: l.text.clone(),
                scope: l.scope,
                continuation: l.continuation,
                running: l.running,
                output: false,
                live: false,
            });
            i += 1;
            continue;
        };
        let start = i;
        while i < lines.len() && lines[i].tool.is_some() {
            i += 1;
        }
        let calls: Vec<&ToolCall> = lines[start..i].iter().filter_map(|l| l.tool.as_ref()).collect();
        if expanded {
            for c in calls {
                out.extend(expanded_call(c));
            }
        } else {
            out.push(folded_calls(&calls));
        }
    }
    out
}

fn expanded_call(c: &ToolCall) -> Vec<Entry> {
    let (mark, scope, running) = match c.ok {
        None => ("→", Scope::Tool, true),
        Some(true) => ("✓", Scope::Tool, false),
        Some(false) => ("✗", Scope::ToolFail, false),
    };
    let mut head = if c.detail.is_empty() { format!("{mark} {}", c.name) } else { format!("{mark} {}  {}", c.name, c.detail) };
    // A finished call keeps how long it took.
    if let Some(end) = c.ended {
        head.push_str(&format!(" · {}", fmt_elapsed(end - c.started)));
    }
    let mut v = vec![Entry { text: head, scope, continuation: false, running, output: false, live: false }];
    let body = if c.output.is_empty() { c.preview.as_str() } else { c.output.as_str() };
    let body_lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
    for line in body_lines.iter().take(TOOL_OUTPUT_LINES) {
        v.push(Entry {
            text: format!("  {}", line.replace('\t', "    ")),
            scope,
            continuation: true,
            running: false,
            output: true,
            live: false,
        });
    }
    if body_lines.len() > TOOL_OUTPUT_LINES {
        v.push(Entry {
            text: format!("  … {} more lines", body_lines.len() - TOOL_OUTPUT_LINES),
            scope,
            continuation: true,
            running: false,
            output: true,
            live: false,
        });
    }
    v
}

/// The key that folds/unfolds tool calls. macOS terminals hand Ctrl-O to the
/// shell, so there it is Cmd-O (the kitty protocol reports it as SUPER);
/// elsewhere Ctrl-O. Both are accepted wherever a binding is checked.
pub fn tools_key_label() -> &'static str {
    if cfg!(target_os = "macos") { "cmd-o" } else { "ctrl-o" }
}

/// True for the expand/collapse key press (Ctrl-O or Cmd/Meta-O).
fn tools_key_hit(code: KeyCode, m: KeyModifiers) -> bool {
    code == KeyCode::Char('o')
        && m.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::META)
}

/// `bash` → ("command", "commands"), ... for the folded summary.
fn tool_noun(name: &str) -> (&'static str, &'static str) {
    match name {
        "bash" => ("command", "commands"),
        "read_file" => ("read", "reads"),
        "write_file" => ("write", "writes"),
        "edit_file" => ("edit", "edits"),
        "web_fetch" => ("fetch", "fetches"),
        "remember" => ("note", "notes"),
        _ => ("tool call", "tool calls"),
    }
}

fn folded_calls(calls: &[&ToolCall]) -> Entry {
    let mut counts: Vec<((&str, &str), usize)> = Vec::new();
    for c in calls {
        let noun = tool_noun(&c.name);
        match counts.iter_mut().find(|(n, _)| *n == noun) {
            Some((_, k)) => *k += 1,
            None => counts.push((noun, 1)),
        }
    }
    let summary = counts
        .iter()
        .map(|((one, many), k)| format!("{k} {}", if *k == 1 { one } else { many }))
        .collect::<Vec<_>>()
        .join(", ");
    let failed = calls.iter().filter(|c| c.ok == Some(false)).count();
    let running = calls.iter().rev().find(|c| c.ok.is_none());
    let mut text = match running {
        // While a call runs, the row shows its full command (wrapped, not
        // clipped) so what is happening is readable at a glance.
        Some(c) => {
            let what = if c.detail.is_empty() { c.name.clone() } else { format!("{}  {}", c.name, c.detail) };
            format!("→ {what}")
        }
        None if failed > 0 => format!("✗ {summary} · {failed} failed"),
        None => format!("✓ {summary}"),
    };
    // A finished batch keeps how long the whole run took.
    let done: Vec<_> = calls.iter().filter_map(|c| c.ended).collect();
    if done.len() == calls.len() && !done.is_empty() {
        let start = calls.iter().map(|c| c.started).min().unwrap();
        let end = done.into_iter().max().unwrap();
        text.push_str(&format!(" · {}", fmt_elapsed(end - start)));
    }
    if running.is_none() {
        text.push_str(&format!("  (click or {} expand)", tools_key_label()));
    }
    Entry {
        text,
        scope: if failed > 0 { Scope::ToolFail } else { Scope::Tool },
        continuation: false,
        running: running.is_some(),
        output: false,
        live: false,
    }
}

/// One reply line after [`pretty_reply_line`].
struct Pretty {
    text: String,
    heading: bool,
    /// Indent of wrapped continuation rows (aligns them under the item text).
    hang: usize,
    accent: Option<(usize, usize)>,
}

/// Indent of list items in a reply, so points stand out from the prose.
const LIST_INDENT: usize = 2;

/// Answers (and their code blocks) start this many cells right of the user
/// prompt, so the two kinds of rows never read as one block.
const REPLY_INDENT: usize = 2;

// Colours follow the Monokai theme (the same values as opencode's `monokai`):
// a warm, low-contrast dark background instead of the terminal's own black.

/// Screen background (#272822) and default text (#F8F8F2).
const SCREEN_BG: &str = "48;2;39;40;34";
const SCREEN_FG: &str = "38;2;248;248;242";

/// Background band behind the user's prompt rows (#3E3D32).
const USER_BG: &str = "\x1b[48;2;62;61;50m";

/// Side panel background (#1E1F1C): the panel is set apart by colour, not lines.
const PANEL_BG: &str = "\x1b[48;2;30;31;28m";

/// Input box and approval box background (#3E3D32).
const INPUT_BG: &str = "\x1b[48;2;62;61;50m";

/// Cells between the main column's edges and its boxes (opencode: 2).
const MAIN_PAD_X: usize = 2;

/// Inner padding of the input box, right of its accent bar and at its right
/// edge (opencode: 2).
const INPUT_PAD_X: usize = 2;

/// Remap one SGR parameter list to the Monokai palette. Plain ANSI colours
/// become their Monokai truecolour, dim becomes the muted comment colour (so
/// it reads the same on every terminal), and every reset falls back to the
/// Monokai screen colours instead of the terminal's own.
fn monokai_sgr(params: &str) -> String {
    let parts: Vec<&str> = if params.is_empty() { vec!["0"] } else { params.split(';').collect() };
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < parts.len() {
        let p = parts[i];
        match p {
            // extended colour: pass `38;2;r;g;b` / `38;5;n` through untouched
            "38" | "48" => {
                let n = match parts.get(i + 1) {
                    Some(&"2") => 5,
                    Some(&"5") => 3,
                    _ => 1,
                };
                out.extend(parts[i..(i + n).min(parts.len())].iter().map(|s| s.to_string()));
                i += n;
                continue;
            }
            "" | "0" => out.push(format!("0;{SCREEN_FG};{SCREEN_BG}")),
            "2" => out.push("38;2;117;113;94".into()),
            "22" => out.push(format!("22;{SCREEN_FG}")),
            "39" => out.push(SCREEN_FG.into()),
            "49" => out.push(SCREEN_BG.into()),
            "30" | "90" => out.push("38;2;117;113;94".into()),
            "31" | "91" => out.push("38;2;249;38;114".into()),
            "32" | "92" => out.push("38;2;166;226;46".into()),
            "33" | "93" => out.push("38;2;230;219;116".into()),
            "34" | "94" => out.push("38;2;102;217;239".into()),
            "35" | "95" => out.push("38;2;174;129;255".into()),
            "36" | "96" => out.push("38;2;102;217;239".into()),
            "37" | "97" => out.push(SCREEN_FG.into()),
            _ => out.push(p.to_string()),
        }
        i += 1;
    }
    out.join(";")
}

/// Rewrite every SGR sequence of a composed frame through [`monokai_sgr`] and
/// start the frame on the Monokai screen colours, so blank cells, cleared
/// rows and text after a reset all sit on the theme background.
fn monokai_frame(frame: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(frame.len() + frame.len() / 4 + 32);
    out.extend_from_slice(format!("\x1b[0;{SCREEN_FG};{SCREEN_BG}m").as_bytes());
    let mut i = 0;
    while i < frame.len() {
        if frame[i] == 0x1b && frame.get(i + 1) == Some(&b'[') {
            let start = i + 2;
            let mut j = start;
            while j < frame.len() && (frame[j].is_ascii_digit() || frame[j] == b';') {
                j += 1;
            }
            if frame.get(j) == Some(&b'm') {
                let params = std::str::from_utf8(&frame[start..j]).unwrap_or("");
                out.extend_from_slice(format!("\x1b[{}m", monokai_sgr(params)).as_bytes());
                i = j + 1;
                continue;
            }
        }
        out.push(frame[i]);
        i += 1;
    }
    out
}

/// Cells of band padding left and right of the prompt text. A terminal row is
/// about twice as tall as a cell is wide, so one blank band row above and
/// below makes the vertical padding a little bigger than the horizontal one.
const USER_PAD_X: usize = 2;

/// Cells of plain margin between the log box border and the prompt band.
const USER_MARGIN_X: usize = 2;

/// Wrap every run of prompt rows in one blank band row above and below.
fn pad_user_bands(rows: Vec<Row>) -> Vec<Row> {
    let pad = || Row {
        text: String::new(),
        scope: Scope::User,
        continuation: true,
        running: false,
        heading: false,
        accent: None,
        output: false,
        live: false,
        elapsed: None,
    };
    // Outside the band: a plain blank row, so the band never touches the
    // text above/below it (or the live status row under the last prompt).
    let margin = || Row { scope: Scope::System, ..pad() };
    let blank = |r: Option<&Row>| r.is_none_or(|r| r.scope != Scope::User && r.text.trim().is_empty());
    let mut out = Vec::with_capacity(rows.len() + 8);
    let mut in_band = false;
    for r in rows {
        let user = r.scope == Scope::User;
        if user && !in_band {
            if !blank(out.last()) {
                out.push(margin());
            }
            out.push(pad());
        } else if !user && in_band {
            out.push(pad());
            if !r.text.trim().is_empty() {
                out.push(margin());
            }
        }
        in_band = user;
        out.push(r);
    }
    if in_band {
        out.push(pad());
        out.push(margin());
    }
    out
}

/// Section titles in an answer cycle through this palette, so each heading
/// stands apart from the prose and from its neighbours. The colour is picked
/// from the title's own text: the same heading keeps the same colour, and it
/// does not shift while scrolling.
fn heading_sgr(text: &str) -> &'static str {
    const PALETTE: [&str; 6] = ["1;35", "1;94", "1;33", "1;96", "1;32", "1;95"];
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    // Final mix (splitmix64-style): the raw hash clusters mod a small count.
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 29;
    PALETTE[(h % PALETTE.len() as u64) as usize]
}

/// Tidy one line of the model's markdown reply for the log:
/// - `## Title` becomes a bold `Title`; `---` draws a rule;
/// - `-`/`*`/`+` bullets become `•` and numbered items keep their number, both
///   indented with wrapped rows hanging under the item text;
/// - plain lines right after a `Label:` line are listed as bullets until a
///   blank line, so "Changes:" followed by points reads as a list;
/// - a leading `Label:` (also `**Label:**`) is marked for the accent colour.
///
/// `in_list` carries the "after a `Label:` line" state across lines. Other
/// scopes are returned unchanged.
fn pretty_reply_line(text: &str, scope: Scope, width: usize, in_list: &mut bool) -> Pretty {
    let plain = |t: String| Pretty { text: t, heading: false, hang: 0, accent: None };
    if scope != Scope::Assistant {
        *in_list = false;
        return plain(text.to_string());
    }
    let trimmed = text.trim_start();
    let indent = text.len() - trimmed.len();
    if trimmed.is_empty() {
        *in_list = false;
        return plain(String::new());
    }
    // A grid drawn by `render_tables`: never bulleted, never re-styled.
    if trimmed.starts_with(['┌', '│', '├', '└']) {
        *in_list = false;
        return plain(text.to_string());
    }
    let hashes = trimmed.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
        let title = trimmed[hashes..].trim();
        *in_list = title.ends_with(':');
        return Pretty { text: title.to_string(), heading: true, hang: 0, accent: None };
    }
    if trimmed.len() >= 3 && trimmed.chars().all(|c| c == '-') {
        *in_list = false;
        return plain("─".repeat(width.min(40)));
    }

    // List marker: bullet, number, or implied by a preceding `Label:` line.
    let pad = " ".repeat(LIST_INDENT + indent);
    let (marker, body) = if let Some(rest) = ["- ", "* ", "+ "].iter().find_map(|b| trimmed.strip_prefix(b)) {
        ("• ".to_string(), rest)
    } else if let Some((num, rest)) = numbered_item(trimmed) {
        (num, rest)
    } else if *in_list {
        ("• ".to_string(), trimmed)
    } else {
        // Plain prose: a `Label:` line opens an implied list below it.
        let (body, accent) = label_prefix(trimmed);
        *in_list = body.trim_end().ends_with(':');
        return Pretty { text: body, heading: false, hang: 0, accent };
    };
    let (body, accent) = label_prefix(body);
    let lead = format!("{pad}{marker}");
    let lead_len = lead.chars().count();
    Pretty {
        text: format!("{lead}{body}"),
        heading: false,
        hang: display_width(&lead),
        accent: accent.map(|(s, l)| (s + lead_len, l)),
    }
}

/// `1. text` / `12) text` → (`"1. "`, `"text"`).
fn numbered_item(s: &str) -> Option<(String, &str)> {
    let digits = s.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let rest = &s[digits..];
    let body = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))?;
    Some((format!("{} ", &s[..digits + 1]), body))
}

/// Split a short leading `Label:` off `s` for the accent colour. Bold markers
/// around it (`**Push:**`, `**Push**:`) are dropped. URLs, times and long
/// sentences that merely contain a colon are left alone.
fn label_prefix(s: &str) -> (String, Option<(usize, usize)>) {
    let (inner, bolded) = match s.strip_prefix("**") {
        Some(rest) => (rest, true),
        None => (s, false),
    };
    let Some(colon) = inner.find(':') else {
        return (s.to_string(), None);
    };
    let label = inner[..colon].trim_end_matches("**");
    let after = &inner[colon + 1..];
    let after = if bolded { after.strip_prefix("**").unwrap_or(after) } else { after };
    let ok = !label.is_empty()
        && label.chars().count() <= 32
        && label.split_whitespace().count() <= 4
        && label.chars().next().is_some_and(|c| c.is_alphabetic())
        && !label.contains(['`', '*', '(', '[', '/'])
        && (after.is_empty() || after.starts_with(' '));
    if !ok {
        return (s.to_string(), None);
    }
    let text = format!("{label}:{after}");
    (text, Some((0, label.chars().count() + 1)))
}

/// Wrap like [`wrap_line`], but indent continuation rows by `hang` cells so a
/// list item's wrapped text lines up under its first word.
fn wrap_hanging(text: &str, width: usize, hang: usize) -> Vec<String> {
    let rows = wrap_line(text, width);
    if hang == 0 || rows.len() < 2 || width <= hang + 8 {
        return rows;
    }
    let mut out = vec![rows[0].clone()];
    let rest: String = rows[1..].concat();
    for part in wrap_line(rest.trim_start(), width - hang) {
        out.push(format!("{}{part}", " ".repeat(hang)));
    }
    out
}

/// Wrap text at `width` display cells, splitting on `\n` first.
pub fn wrap_line(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let text = sanitize_for_box(text);
    let mut out: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let mut cells = 0usize;
        let mut cur = String::new();
        for ch in raw.chars() {
            let w = ch.width().unwrap_or(1);
            if cells + w > width && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                cells = 0;
            }
            cur.push(ch);
            cells += w;
        }
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Make tool/model output safe to paint inside a box: ANSI escapes and control
/// characters (`\r`, backspace, …) move the terminal cursor and tabs jump to a
/// tab stop, so any of them would push the right border out of line. Tabs
/// become spaces, newlines are kept, everything else is dropped.
fn sanitize_for_box(text: &str) -> String {
    let text = strip_ansi(text);
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Vertical budget of one frame: `(log box height, approval lines to show)`.
///
/// The log box, the approval box and the status + input lines all
/// have to fit; the approval question is clipped before it can push the input
/// line off a short terminal, and the log box drops to zero rows only when
/// there is no room left for its borders. (The session title lives in the
/// terminal tab, not in a header row.)
#[cfg(test)]
fn frame_layout(cols: usize, rows: usize, approval: Option<&str>) -> (usize, Vec<String>) {
    frame_layout_with_popup(cols, rows, approval, 0)
}

/// Rows available for the list picker in a terminal `rows` tall. The frame
/// keeps the status line and the input line (2 rows), plus the popup borders
/// and the search row: 1 status + 1 input + 2 box borders + 2 picker borders
/// + 1 search row = 7. With 178 skills to choose from, six rows would waste a
/// 40-row terminal, so the list picker gets the taller budget.
fn list_picker_rows_for(rows: usize, want: usize) -> usize {
    let cap = rows.saturating_sub(7).min(LIST_POPUP_ROWS);
    want.min(cap)
}

/// Same as [`frame_layout`], but reserving `popup_h` rows for the completion
/// popup above the input line.
fn frame_layout_with_popup(
    cols: usize,
    rows: usize,
    approval: Option<&str>,
    popup_h: usize,
) -> (usize, Vec<String>) {
    let inner_w = cols.saturating_sub(4).max(8);
    let mut lines = approval.map(|a| wrap_line(a, inner_w)).unwrap_or_default();
    // Keep four rows for the log box when the terminal allows it.
    let room = rows.saturating_sub(2 + 4 + popup_h).max(1);
    lines.truncate(room);
    let approval_h = if approval.is_some() { lines.len() + 2 } else { 0 };
    let box_h = rows.saturating_sub(2 + approval_h + popup_h);
    let box_h = if box_h < 2 { 0 } else { box_h };
    (box_h, lines)
}

/// Width reserved for the right-hand status panel (0 when the terminal is too
/// narrow to share the frame with it).
/// Placeholder shown in the empty input box.
fn input_hint(busy: bool) -> &'static str {
    if busy {
        "Queue a follow-up… (enter queues, ctrl+s steers now)"
    } else {
        "Ask anything… \"What is the tech stack of this project?\""
    }
}

/// Cells of padding between the status panel's edges and its text
/// (opencode: 2 left/right, 1 top/bottom).
const PANEL_PAD: usize = 2;

pub fn panel_width(cols: usize) -> usize {
    // opencode's session sidebar is 42 cells; it docks once the chat keeps
    // its preferred 64 cells beside it.
    if cols >= 42 + 64 {
        42
    } else if cols >= 80 {
        30
    } else if cols >= 60 {
        24
    } else {
        0
    }
}

/// A small `████░░░░` bar for the context window. Ten cells wide, clipped for
/// callers with less room.
fn context_bar(status: &Status) -> String {
    const CELLS: usize = 10;
    let filled = match status.context_pct() {
        Some(pct) => (pct * CELLS + 50) / 100,
        None => 0,
    };
    let filled = filled.min(CELLS);
    format!("{}{}", "█".repeat(filled), "░".repeat(CELLS - filled))
}

/// `42% · 53.8k / 128k` — the percentage of the window plus the raw numbers.
pub fn context_detail(status: &Status) -> String {
    let used = compact_tokens(status.context_used);
    match status.context_pct() {
        Some(pct) => format!("{pct}% · {used} / {}", compact_tokens(status.context_max)),
        None => format!("{used} tokens"),
    }
}

/// Colour of a permission mode: plan yellow, ask blue, yolo red.
pub fn mode_sgr(mode: &str) -> &'static str {
    match mode {
        "yolo" | "full-access" => "1;31",
        "ask" | "permission" => "1;34",
        _ => "1;33",
    }
}

/// Sidebar value under "mcp" when no MCP server is configured.
const NO_MCP: &str = "<no mcp connection>";

/// Text rows for the right-hand panel interior, clipped to `width` cells and
/// `height` rows. "session", "folder" and "commands" are section labels the
/// renderer paints dim. Live model/permission/context facts live in the footer
/// below the input instead, so the prompt box sits a little higher.
pub fn sidebar_lines(
    status: &Status,
    width: usize,
    height: usize,
    tools_expanded: bool,
    keys_shown: bool,
) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    rows.push("session".to_string());
    for part in wrap_line(&status.session, width.saturating_sub(1).max(8)) {
        rows.push(format!(" {part}"));
    }
    rows.push(String::new());
    rows.push("folder".to_string());
    for part in wrap_line(&status.dir, width.saturating_sub(1).max(8)) {
        rows.push(format!(" {part}"));
    }
    rows.push(String::new());
    rows.push("mcp".to_string());
    if status.mcp.is_empty() {
        for part in wrap_line(NO_MCP, width.saturating_sub(1).max(8)) {
            rows.push(format!(" {part}"));
        }
    } else {
        for m in &status.mcp {
            // ` ● name   connected` — a long name is clipped so the state
            // word stays whole; a very narrow panel keeps only the marker.
            let head = format!(" {} {}", m.state.marker(), m.name);
            let word = m.state.word();
            let line = if word.len() + 5 <= width {
                justify_row(&head, word, width)
            } else {
                head
            };
            rows.push(line);
        }
    }
    rows.push(String::new());
    rows.push("permission".to_string());
    rows.push(format!(" {}", mode_label(status)));
    // Key hints pinned to the bottom of the panel, below a blank gap; dropped
    // when the panel is too short to show them under the content.
    let keys = if keys_shown {
        sidebar_keys(width, tools_expanded)
    } else {
        vec![justify_row(KEYS_HINT, "show keys", width)]
    };
    if rows.len() + 1 + keys.len() <= height {
        rows.resize(height - keys.len(), String::new());
        rows.extend(keys);
    }
    rows.iter()
        .map(|l| truncate_display(l, width))
        .take(height)
        .collect()
}

/// The key that opens/closes the panel's key hints.
const KEYS_HINT: &str = " ctrl+p";

/// True for the key-hint toggle (Ctrl+P).
fn keys_key_hit(code: KeyCode, m: KeyModifiers) -> bool {
    code == KeyCode::Char('p') && m.contains(KeyModifiers::CONTROL)
}

/// The `keys` block at the bottom of the side panel: key on the left,
/// action flush right.
pub fn sidebar_keys(width: usize, tools_expanded: bool) -> Vec<String> {
    let tools = if tools_expanded { "collapse tools" } else { "expand tools" };
    let mut rows = vec!["keys".to_string()];
    for (key, what) in [
        (" shift+tab".to_string(), "permission"),
        (" shift/alt+enter".to_string(), "newline"),
        (" pgup/pgdn".to_string(), "scroll"),
        (" opt+←/→".to_string(), "jump word"),
        (" ctrl+u".to_string(), "clear input"),
        (format!(" {}", tools_key_label()), tools),
        (" click tool".to_string(), tools),
        (" enter".to_string(), "queue"),
        (" ctrl+s".to_string(), "steer now"),
        (" ctrl-c".to_string(), "interrupt"),
        (KEYS_HINT.to_string(), "hide keys"),
    ] {
        rows.push(justify_row(&key, what, width));
    }
    rows
}

/// What the busy input box does with a submitted line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusyAction {
    /// Plain Enter: run as its own turn after the current one.
    Queue(String),
    /// Ctrl+S: add to the running turn's history at its next round.
    Steer(String),
}

/// The busy box's submit decision: trim, ignore an empty line, and route to the
/// queue or the steering mailbox.
pub fn busy_submission(line: &str, steer: bool) -> Option<BusyAction> {
    let text = line.trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(if steer { BusyAction::Steer(text) } else { BusyAction::Queue(text) })
}

/// The line drawn above the input box while a turn runs and something is
/// waiting: `⌛ 2 queued · 1 to steer (next: "add tests")`. Empty when the
/// queue is idle, so a plain running turn keeps the frame it always had.
pub fn pending_strip(queued: usize, steer_pending: usize, steer_preview: &str, width: usize) -> String {
    if queued == 0 && steer_pending == 0 {
        return String::new();
    }
    let mut parts = Vec::new();
    if queued > 0 {
        parts.push(format!("{queued} queued"));
    }
    if steer_pending > 0 {
        let word = if steer_pending == 1 { "to steer".to_string() } else { format!("{steer_pending} to steer") };
        parts.push(word);
    }
    let mut line = format!("⌛ {}", parts.join(" · "));
    if !steer_preview.is_empty() {
        line.push_str(&format!(" (next: \u{201c}{steer_preview}\u{201d})"));
    }
    truncate_display(&line, width)
}

/// The permission shown in the panel; `plan` until one is set.
pub fn mode_label(status: &Status) -> &str {
    if status.mode.is_empty() { "plan" } else { &status.mode }
}

/// `cache 82% · 41 tok/s` for the last prompt ("" before the first one).
/// The numbers are per prompt — that prompt's own usage, not session totals.
pub fn turn_stats(status: &Status) -> String {
    let mut parts = Vec::new();
    if let Some(c) = status.cache_pct {
        parts.push(format!("cache {c:.0}%"));
    }
    if let Some(t) = status.tok_per_sec {
        parts.push(format!("{t:.0} tok/s"));
    }
    parts.join(" · ")
}

/// The row shown *below* the input box: the context meter and the last
/// prompt's cache/speed on the left, model + provider pushed to the right
/// edge. The key hints moved to the bottom of the side panel and the spinner
/// to the log's label column.
#[cfg_attr(not(test), allow(dead_code))]
pub fn footer_lines(status: &Status, width: usize) -> Vec<String> {
    footer_lines_with(status, width, None)
}

/// [`footer_lines`] while a prompt runs: `spinner` is the current frame, and
/// the cache/speed slot shows `⠋ calculating…` instead of numbers — they are
/// only known once the prompt finishes.
pub fn footer_lines_with(status: &Status, width: usize, spinner: Option<&str>) -> Vec<String> {
    let model = format!("{} ({})", status.model, status.provider);
    if let Some(frame) = spinner {
        let context = format!("{} {}", context_bar(status), context_detail(status));
        let indicator = format!("{frame} calculating… · {ESC_INTERRUPT_HINT}");
        // Keep the running indicator + Esc hint whole: on narrow terminals
        // shorten the context prefix before it rather than clipping the hint.
        let right_w = display_width(&truncate_display(&model, width));
        let left_room = width.saturating_sub(right_w + 1);
        let sep = " · ";
        let left = if display_width(&context) + display_width(sep) + display_width(&indicator) <= left_room {
            format!("{context}{sep}{indicator}")
        } else if display_width(&indicator) <= left_room {
            let room = left_room.saturating_sub(display_width(&indicator) + display_width(sep));
            let prefix = truncate_display(&context, room);
            if prefix.is_empty() {
                indicator
            } else {
                format!("{prefix}{sep}{indicator}")
            }
        } else {
            truncate_display(&indicator, left_room)
        };
        return vec![justify_row(&left, &model, width)];
    }
    let mut facts = format!("{} {}", context_bar(status), context_detail(status));
    let stats = turn_stats(status);
    if !stats.is_empty() {
        facts.push_str(" · ");
        facts.push_str(&stats);
    }
    vec![justify_row(&facts, &model, width)]
}

/// Lay out one footer row: `left` at the margin, `right` flush to the right
/// edge. When both cannot fit, `left` is clipped so the facts on the right
/// (model, hints) stay whole.
pub fn justify_row(left: &str, right: &str, width: usize) -> String {
    let right = truncate_display(right, width);
    let right_w = display_width(&right);
    let left_room = width.saturating_sub(right_w + 1);
    let left = truncate_display(left, left_room);
    let gap = width.saturating_sub(display_width(&left) + right_w);
    if left.is_empty() {
        return format!("{}{right}", " ".repeat(gap));
    }
    if right.is_empty() {
        return left;
    }
    format!("{left}{}{right}", " ".repeat(gap.max(1)))
}


/// Display width in terminal cells (ANSI escapes count as zero).
pub fn display_width(s: &str) -> usize {
    let mut w = 0usize;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            if it.peek() == Some(&'[') {
                it.next();
                for n in it.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\t' {
            w += 4;
            continue;
        }
        w += c.width().unwrap_or(1);
    }
    w
}

/// Remove ANSI escape sequences from a string.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            if it.peek() == Some(&'[') {
                it.next();
                for n in it.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Cut `s` to at most `width` display cells, ending with an ellipsis when cut.
pub fn truncate_display(s: &str, width: usize) -> String {
    if display_width(s) <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(1);
        if w + cw + 1 > width {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// A styled span of text: either plain or bold.
#[derive(Clone, Debug, PartialEq)]
pub enum Span {
    Plain(String),
    Bold(String),
}

impl Span {
    pub fn text(&self) -> &str {
        match self {
            Span::Plain(t) | Span::Bold(t) => t,
        }
    }

    #[allow(dead_code)]
    pub fn is_bold(&self) -> bool {
        matches!(self, Span::Bold(_))
    }
}

/// Parse lightweight markdown into spans.
///
/// Supported: `**bold**`, `*italic*`, `` `code` ``. Everything else stays
/// literal, so a lone `*` or a stray backtick never eats the rest of a line.
pub fn parse_spans(text: &str) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let mut plain = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        // bold: **text**
        if c == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if let Some(end) = find_close(&chars, i + 2, &['*', '*']) {
                let inner: String = chars[i + 2..end].iter().collect();
                if !inner.is_empty() && !inner.contains('*') {
                    if !plain.is_empty() {
                        spans.push(Span::Plain(std::mem::take(&mut plain)));
                    }
                    spans.push(Span::Bold(inner));
                    i = end + 2;
                    continue;
                }
            }
        }
        // italic: *text*  (only when the pair is on the same line and the
        // content has no spaces-only/marker leftovers)
        if c == '*' {
            if let Some(end) = find_close(&chars, i + 1, &['*']) {
                let inner: String = chars[i + 1..end].iter().collect();
                // Italic is only recognised for a single word without spaces:
                // `*italic*` yes, but `2 * 3 = 6` must stay literal.
                let sane = !inner.is_empty()
                    && !inner.contains('*')
                    && !inner.contains('\n')
                    && !inner.contains(' ');
                if sane {
                    if !plain.is_empty() {
                        spans.push(Span::Plain(std::mem::take(&mut plain)));
                    }
                    spans.push(Span::Bold(inner));
                    i = end + 1;
                    continue;
                }
            }
        }
        // code: `text`
        if c == '`' {
            if let Some(end) = find_close(&chars, i + 1, &['`']) {
                let inner: String = chars[i + 1..end].iter().collect();
                if !inner.is_empty() {
                    if !plain.is_empty() {
                        spans.push(Span::Plain(std::mem::take(&mut plain)));
                    }
                    spans.push(Span::Bold(inner));
                    i = end + 1;
                    continue;
                }
            }
        }
        plain.push(c);
        i += 1;
    }
    if !plain.is_empty() {
        spans.push(Span::Plain(plain));
    }
    if spans.is_empty() {
        spans.push(Span::Plain(String::new()));
    }
    spans
}

/// Index of the closing marker sequence, honouring backslash escapes.
fn find_close(chars: &[char], from: usize, close: &[char]) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if close.len() == 1 && chars[i] == close[0] {
            return Some(i);
        }
        if close.len() == 2 && i + 1 < chars.len() && chars[i] == close[0] && chars[i + 1] == close[1] {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Render spans to a plain string (used for piped output, no ANSI).
pub fn spans_plain(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text()).collect()
}

/// Render spans to ANSI text; `base` is the SGR code applied to plain spans.
pub fn spans_ansi(spans: &[Span], base: &str) -> String {
    let mut out = String::new();
    for s in spans {
        match s {
            Span::Plain(t) => {
                if base.is_empty() {
                    out.push_str(t);
                } else {
                    out.push_str(&format!("\x1b[{base}m{t}\x1b[0m"));
                }
            }
            Span::Bold(t) => {
                if t.is_empty() {
                    continue;
                }
                out.push_str(&format!("\x1b[1m{t}\x1b[0m"));
            }
        }
    }
    out
}

/// Trim a span list to `width` visible cells, keeping bold/plain structure.
pub fn trim_spans(spans: &[Span], width: usize) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut used = 0usize;
    for span in spans {
        if used >= width {
            break;
        }
        let mut kept = String::new();
        for ch in span.text().chars() {
            let w = ch.width().unwrap_or(1);
            if used + w > width {
                break;
            }
            used += w;
            kept.push(ch);
        }
        if !kept.is_empty() {
            match span {
                Span::Plain(_) => out.push(Span::Plain(kept)),
                Span::Bold(_) => out.push(Span::Bold(kept)),
            }
        }
    }
    out
}

/// Strip markdown markers from text for plain output.
///
/// Streaming splits the reply into chunks, so a `*` may arrive in one chunk
/// and its partner in the next. This removes the markers without pairing them.
pub fn strip_markdown(text: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '`' {
            // drop the backticks, keep the content
            i += 1;
            continue;
        }
        if chars[i] == '*' {
            // collapse runs of '*' (2 = bold, 1 = italic) into nothing
            while i < chars.len() && chars[i] == '*' {
                i += 1;
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Format one line for plain (non-TUI) output: `label │ body`.
/// Keeps the piped mode readable without any ANSI escapes.
pub fn scope_prefix(scope: Scope, text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let label = scope.label();
    format!("{label} │ {}", strip_markdown(text))
}

/// Input buffer (may span several lines) with a byte cursor.
#[derive(Default, Debug, Clone)]
pub struct InputState {
    pub buf: String,
    pub cursor: usize,
}

impl InputState {
    fn insert(&mut self, ch: char) {
        self.buf.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    /// Insert pasted text at the cursor. `\r\n` and lone `\r` become `\n`;
    /// other control characters are dropped so they cannot move the cursor.
    fn insert_str(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        for ch in text.chars() {
            match ch {
                '\n' => self.insert('\n'),
                '\t' => self.insert(' '),
                c if c.is_control() => {}
                c => self.insert(c),
            }
        }
    }

    /// Delete the character under the cursor.
    fn delete(&mut self) {
        if let Some(ch) = self.buf[self.cursor..].chars().next() {
            self.buf.replace_range(self.cursor..self.cursor + ch.len_utf8(), "");
        }
    }

    /// Byte range `(start, end)` of the logical line holding byte `at`.
    fn line_bounds(&self, at: usize) -> (usize, usize) {
        let start = self.buf[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let end = self.buf[at..].find('\n').map(|i| at + i).unwrap_or(self.buf.len());
        (start, end)
    }

    fn line_start(&mut self) {
        self.cursor = self.line_bounds(self.cursor).0;
    }

    fn line_end(&mut self) {
        self.cursor = self.line_bounds(self.cursor).1;
    }

    /// Put the cursor `col` characters into the line `start..end` (clamped).
    fn goto_col(&mut self, start: usize, end: usize, col: usize) {
        self.cursor = self.buf[start..end]
            .char_indices()
            .nth(col)
            .map(|(i, _)| start + i)
            .unwrap_or(end);
    }

    /// Move to the same column on the previous line. False on the first line.
    fn up(&mut self) -> bool {
        let (start, _) = self.line_bounds(self.cursor);
        if start == 0 {
            return false;
        }
        let col = self.buf[start..self.cursor].chars().count();
        let (prev_start, prev_end) = self.line_bounds(start - 1);
        self.goto_col(prev_start, prev_end, col);
        true
    }

    /// Move to the same column on the next line. False on the last line.
    fn down(&mut self) -> bool {
        let (start, end) = self.line_bounds(self.cursor);
        if end == self.buf.len() {
            return false;
        }
        let col = self.buf[start..self.cursor].chars().count();
        let (next_start, next_end) = self.line_bounds(end + 1);
        self.goto_col(next_start, next_end, col);
        true
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.buf[..self.cursor].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
        self.buf.replace_range(prev..self.cursor, "");
        self.cursor = prev;
    }

    fn left(&mut self) {
        if let Some((i, _)) = self.buf[..self.cursor].char_indices().next_back() {
            self.cursor = i;
        }
    }

    fn right(&mut self) {
        if let Some(ch) = self.buf[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn kill_to_start(&mut self) {
        self.buf.drain(..self.cursor);
        self.cursor = 0;
    }

    /// Byte offset of the start of the word before the cursor (skipping
    /// any whitespace first), like Option+Left in a macOS text field.
    fn word_left_at(&self) -> usize {
        let before = &self.buf[..self.cursor];
        let trimmed = before.trim_end_matches(char::is_whitespace);
        trimmed
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0)
    }

    /// Byte offset just past the end of the word after the cursor.
    fn word_right_at(&self) -> usize {
        let after = &self.buf[self.cursor..];
        let lead = after.len() - after.trim_start_matches(char::is_whitespace).len();
        let rest = &after[lead..];
        let word = rest.find(char::is_whitespace).unwrap_or(rest.len());
        self.cursor + lead + word
    }

    fn word_left(&mut self) {
        self.cursor = self.word_left_at();
    }

    fn word_right(&mut self) {
        self.cursor = self.word_right_at();
    }

    /// Delete the word before the cursor (Option+Backspace / Ctrl+W).
    fn delete_word_left(&mut self) {
        let at = self.word_left_at();
        self.buf.replace_range(at..self.cursor, "");
        self.cursor = at;
    }

    /// Delete the word after the cursor (Option+Delete / Alt+D).
    fn delete_word_right(&mut self) {
        let at = self.word_right_at();
        self.buf.replace_range(self.cursor..at, "");
    }

    /// Delete from the cursor to the end of its line (Ctrl+K).
    fn kill_to_end(&mut self) {
        let end = self.line_bounds(self.cursor).1;
        self.buf.replace_range(self.cursor..end, "");
    }

    /// Empty the whole box, every line (Ctrl+U / Cmd+Backspace).
    fn clear(&mut self) {
        self.buf.clear();
        self.cursor = 0;
    }

    /// Editing shortcuts shared by the idle and busy input boxes. Returns
    /// true when the key was one of them. Covers both encodings terminals
    /// use for Option/Alt: modified arrows (`ESC[1;3D`) and Meta letters
    /// (`ESC b`), and Cmd+arrows/backspace where the terminal passes them.
    fn edit_key(&mut self, code: KeyCode, m: KeyModifiers) -> bool {
        let alt = m.intersects(KeyModifiers::ALT | KeyModifiers::META);
        let ctrl = m.contains(KeyModifiers::CONTROL);
        let cmd = m.contains(KeyModifiers::SUPER);
        match code {
            KeyCode::Left if cmd => self.line_start(),
            KeyCode::Right if cmd => self.line_end(),
            KeyCode::Left if alt || ctrl => self.word_left(),
            KeyCode::Right if alt || ctrl => self.word_right(),
            KeyCode::Char('b') if alt => self.word_left(),
            KeyCode::Char('f') if alt => self.word_right(),
            KeyCode::Backspace if cmd => self.clear(),
            KeyCode::Backspace if alt || ctrl => self.delete_word_left(),
            KeyCode::Char('w') if ctrl => self.delete_word_left(),
            KeyCode::Char('h') if ctrl && alt => self.delete_word_left(),
            KeyCode::Delete if alt || ctrl => self.delete_word_right(),
            KeyCode::Char('d') if alt => self.delete_word_right(),
            KeyCode::Char('u') if ctrl => self.clear(),
            KeyCode::Char('k') if ctrl => self.kill_to_end(),
            _ => return false,
        }
        true
    }
}

/// Submitted-prompt history for ↑/↓ recall in the chat prompt.
#[derive(Default, Debug, Clone)]
pub struct InputHistory {
    entries: Vec<String>,
    /// Index into `entries` while browsing; `None` when editing a fresh line.
    pos: Option<usize>,
    /// The in-progress line saved when browsing starts, restored on the way back.
    draft: String,
}

impl InputHistory {
    /// Record a submitted line. Empty lines and an immediate repeat are skipped.
    pub fn push(&mut self, line: &str) {
        self.pos = None;
        self.draft.clear();
        if line.trim().is_empty() {
            return;
        }
        if self.entries.last().map(String::as_str) == Some(line) {
            return;
        }
        self.entries.push(line.to_string());
    }

    /// Older prompt into `buf`. False when there is nothing older to show.
    pub fn prev(&mut self, buf: &mut String) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        match self.pos {
            None => {
                self.draft = buf.clone();
                self.pos = Some(self.entries.len() - 1);
            }
            Some(0) => return false,
            Some(i) => self.pos = Some(i - 1),
        }
        *buf = self.entries[self.pos.unwrap()].clone();
        true
    }

    /// Newer prompt into `buf`, restoring the draft after the newest entry.
    /// False when not browsing history.
    pub fn next(&mut self, buf: &mut String) -> bool {
        let Some(i) = self.pos else {
            return false;
        };
        if i + 1 < self.entries.len() {
            self.pos = Some(i + 1);
            *buf = self.entries[i + 1].clone();
        } else {
            self.pos = None;
            *buf = std::mem::take(&mut self.draft);
        }
        true
    }

    pub fn reset(&mut self) {
        self.pos = None;
        self.draft.clear();
    }
}

/// A generic interactive list picker: ↑/↓ to move, Enter to pick, Esc to
/// cancel, and typing filters the entries.
#[derive(Debug, Default, Clone)]
pub struct Picker {
    /// Rows currently shown (the entries matching `query`).
    pub items: Vec<String>,
    /// Index of the highlighted row in `items`.
    pub selected: usize,
    /// Scroll offset of the visible window.
    pub offset: usize,
    /// Filter text typed by the user.
    pub query: String,
    /// Every entry, in the caller's order.
    all: Vec<String>,
    /// For each row in `items`, its index in `all`.
    shown: Vec<usize>,
}

impl Picker {
    pub fn new(items: Vec<String>) -> Self {
        let shown = (0..items.len()).collect();
        Picker { items: items.clone(), selected: 0, offset: 0, query: String::new(), all: items, shown }
    }

    /// Show only the entries containing `query` (case-insensitive) and
    /// highlight the first of them.
    pub fn set_query(&mut self, query: String) {
        let q = query.to_lowercase();
        self.shown = (0..self.all.len())
            .filter(|&i| q.is_empty() || self.all[i].to_lowercase().contains(&q))
            .collect();
        self.items = self.shown.iter().map(|&i| self.all[i].clone()).collect();
        self.query = query;
        self.selected = 0;
        self.offset = 0;
        self.ensure_visible();
    }

    /// The highlighted entry as an index into the caller's list, or `None`
    /// when the filter matches nothing.
    pub fn chosen(&self) -> Option<usize> {
        self.shown.get(self.selected).copied()
    }


    pub fn move_by(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
        self.ensure_visible();
    }

    fn ensure_visible(&mut self) {
        if self.items.is_empty() {
            self.offset = 0;
            return;
        }
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + LIST_POPUP_ROWS {
            self.offset = self.selected + 1 - LIST_POPUP_ROWS;
        }
        let max_offset = self.items.len().saturating_sub(LIST_POPUP_ROWS);
        if self.offset > max_offset {
            self.offset = max_offset;
        }
    }

    /// Rows to draw: (text, is_selected), at most `max`.
    #[cfg(test)]
    pub fn visible(&self) -> Vec<(String, bool)> {
        self.visible_in(POPUP_ROWS)
    }

    /// Rows to draw when the popup can be at most `max` rows tall. The window
    /// is shifted so the highlight stays in view even when the terminal is
    /// shorter than [`POPUP_ROWS`].
    pub fn visible_in(&self, max: usize) -> Vec<(String, bool)> {
        if max == 0 || self.items.is_empty() {
            return Vec::new();
        }
        let mut offset = self.offset;
        if self.selected < offset {
            offset = self.selected;
        } else if self.selected >= offset + max {
            offset = self.selected + 1 - max;
        }
        let max_offset = self.items.len().saturating_sub(max);
        if offset > max_offset {
            offset = max_offset;
        }
        self.items
            .iter()
            .enumerate()
            .skip(offset)
            .take(max)
            .map(|(i, t)| (t.clone(), i == self.selected))
            .collect()
    }
}

/// Slash-command completion state for the input line.
#[derive(Debug, Default, Clone)]
pub struct Completion {
    /// Commands matching the current input.
    pub items: Vec<&'static SlashCommand>,
    /// Index of the highlighted item.
    pub selected: usize,
    /// Scroll offset of the popup window.
    pub offset: usize,
}

impl Completion {
    /// Recompute the item list for `input`; keeps the selection when possible.
    pub fn refresh(&mut self, input: &str) {
        let items = matching_commands(input);
        if items.len() != self.items.len() {
            self.selected = 0;
            self.offset = 0;
        } else if self.selected >= items.len() {
            self.selected = items.len().saturating_sub(1);
        }
        self.items = items;
    }

    pub fn is_open(&self) -> bool {
        !self.items.is_empty()
    }

    pub fn current(&self) -> Option<&'static SlashCommand> {
        self.items.get(self.selected).copied()
    }

    /// Move the highlight by `delta`, wrapping around.
    pub fn move_by(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len() as isize;
        let next = (self.selected as isize + delta).rem_euclid(n) as usize;
        self.selected = next;
        self.ensure_visible();
    }

    /// Keep the selected row inside the visible window.
    pub fn ensure_visible(&mut self) {
        if self.items.is_empty() {
            self.offset = 0;
            return;
        }
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + POPUP_ROWS {
            self.offset = self.selected + 1 - POPUP_ROWS;
        }
        let max_offset = self.items.len().saturating_sub(POPUP_ROWS);
        if self.offset > max_offset {
            self.offset = max_offset;
        }
    }

    /// Rows to draw: (command, is_selected).
    pub fn visible(&self) -> Vec<(&'static SlashCommand, bool)> {
        self.items
            .iter()
            .enumerate()
            .skip(self.offset)
            .take(POPUP_ROWS)
            .map(|(i, c)| (*c, i == self.selected))
            .collect()
    }
}

/// Terminal mode guard: raw mode, alt screen, mouse capture, hidden cursor.
pub struct Screen {
    active: bool,
}

impl Screen {
    pub fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = std::io::stdout();
        execute!(out, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste, Hide)?;
        // Ask for unambiguous key codes so Shift+Enter differs from Enter
        // (kitty, WezTerm, Ghostty, foot, recent iTerm2). Terminals without
        // the protocol ignore the sequence; Alt+Enter and Ctrl+J still work.
        let _ = execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
        out.flush()?;
        Ok(Screen { active: true })
    }

    pub fn leave(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut out = std::io::stdout();
        let _ = execute!(
            out,
            PopKeyboardEnhancementFlags,
            Show,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
        let _ = out.flush();
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.leave();
    }
}

/// OSC 7501 payloads must be control-char-free text; collapse to one short
/// line for the agent list.
fn scrub_word(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect()
}

/// Standard base64, as the Herdr core decodes `title=` and `msg=` fields.
fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
}

/// Build the terminal tab title from the header title (`hx chat · <label>`),
/// the busy flag, and the current spinner frame.
fn tab_title_for(header: &str) -> String {
    let label: String = header
        .strip_prefix("hx chat · ")
        .unwrap_or(header)
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if label.is_empty() { "⌬ HX".to_string() } else { format!("⌬ HX | {label}") }
}

/// Full-screen chat UI.
pub struct Live {
    screen: Screen,
    pub transcript: Transcript,
    color: bool,
    title: String,
    events: EventStream,
    input: InputState,
    /// Previously submitted prompts (↑/↓ recall).
    history: InputHistory,
    /// Slash-command completion popup state.
    completion: Completion,
    /// When true, typed characters are not echoed (secrets like API keys).
    secret_input: bool,
    /// Picker popup state, when a list selection is in progress.
    picker_state: Option<Picker>,
    spinner: usize,
    last_tick: Instant,
    /// `Transcript::status_rev` at the last idle repaint.
    drawn_status_rev: u64,
    /// Last terminal tab title written (OSC 2), so it is only sent when it
    /// changes.
    last_tab: Option<String>,
    /// Last Herdr agent-status report written (OSC 7501), so it is only sent
    /// when the state/word changes.
    last_report: Option<(String, String, String, String)>,
    /// Keys/mouse events seen while a turn ran that were not handled there,
    /// kept for the next prompt instead of being swallowed.
    pending_events: VecDeque<Event>,
    /// Mailbox of the turn currently running (`run_turn` arms it, the busy
    /// input writes Ctrl+S lines into it). Idle: an unused empty mailbox.
    turn_steer: crate::cancel::Steer,
    /// The rows the last frame painted inside the log box (top to bottom), so
    /// a click can be mapped back to the transcript row under it.
    log_rows: Vec<Row>,
    /// Width of the log box (the area left of the status panel).
    log_w: usize,
    /// Geometry of the last frame. A frame with the same geometry overwrites
    /// every cell in place instead of clearing the screen first: terminals
    /// without synchronized-update support (Terminal.app, Herdr) otherwise
    /// show the blank screen for a moment on every streamed frame.
    last_geometry: Option<FrameGeometry>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FrameGeometry {
    cols: usize,
    rows: usize,
    box_h: usize,
    approval_rows: usize,
    below_h: usize,
}

impl Live {
    pub fn start(transcript: Transcript, color: bool, title: String) -> Result<Self> {
        Ok(Live {
            screen: Screen::enter()?,
            transcript,
            color,
            title,
            events: EventStream::new(),
            input: InputState::default(),
            history: InputHistory::default(),
            completion: Completion::default(),
            secret_input: false,
            picker_state: None,
            spinner: 0,
            last_tick: Instant::now(),
            drawn_status_rev: 0,
            last_tab: None,
            last_report: None,
            pending_events: VecDeque::new(),
            turn_steer: crate::cancel::Steer::default(),
            log_rows: Vec::new(),
            log_w: 0,
            last_geometry: None,
        })
    }

    fn sgr(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn dim(&self, text: &str) -> String {
        self.sgr("2", text)
    }

    /// Paint `text` on a background colour that survives the SGR resets
    /// inside it (every `\x1b[0m` re-applies the background).
    fn on_bg(&self, bg: &str, text: &str) -> String {
        if !self.color {
            return text.to_string();
        }
        format!("{bg}{}\x1b[0m", text.replace("\x1b[0m", &format!("\x1b[0m{bg}")))
    }

    /// `inner` painted on `bg`, with MAIN_PAD_X blank cells on each side so
    /// the filled block stands off its neighbours; `width` is the full slot.
    fn boxed(&self, bg: &str, inner: &str, width: usize) -> String {
        let margin = " ".repeat(MAIN_PAD_X.min(width / 2));
        format!("{margin}{}{margin}", self.on_bg(bg, inner))
    }

    /// A borderless title row: ` label` padded with spaces to `width`.
    fn title_row(&self, label: &str, width: usize) -> String {
        let label = truncate_display(label.trim(), width.saturating_sub(2));
        let pad = width.saturating_sub(display_width(&label) + 1);
        if label.is_empty() {
            " ".repeat(width)
        } else {
            format!(" {}{}", self.dim(&label), " ".repeat(pad))
        }
    }

    /// Colour the status marker and word of an MCP panel row (green =
    /// connected, yellow = checking/reachable, red = down, dim = disabled);
    /// other rows pass through untouched.
    fn paint_mcp_row(&self, line: &str) -> String {
        let mut chars = line.chars();
        let (Some(' '), Some(marker)) = (chars.next(), chars.next()) else {
            return line.to_string();
        };
        let code = match marker {
            '●' => "32",
            '◐' | '◌' => "33",
            '○' => "31",
            '–' => "2",
            _ => {
                if line.trim_start().starts_with('<') {
                    return self.dim(line);
                }
                return line.to_string();
            }
        };
        let rest: String = chars.collect();
        let (name, word) = match rest.rfind(' ') {
            Some(i) if matches!(rest[i + 1..].trim(), "connected" | "reachable" | "checking" | "disconnected" | "disabled") => {
                (rest[..=i].to_string(), rest[i + 1..].to_string())
            }
            _ => (rest, String::new()),
        };
        format!(" {}{}{}", self.sgr(code, &marker.to_string()), name, self.sgr(code, &word))
    }

    pub fn shutdown(&mut self) {
        self.screen.leave();
        let want = self.tab_title();
        let mut out = std::io::stdout();
        let _ = queue!(out, Print(format!("\x1b]0;{want}\x07\x1b]2;{want}\x07")));
        let _ = out.flush();
    }

    /// The terminal tab title: `⌬ HX | <session title>`. No spinner: the
    /// terminal already shows its own busy indicator (OSC 7501 status).
    fn tab_title(&self) -> String {
        tab_title_for(&self.title)
    }

    /// Push the tab title to the terminal, only when it changed. OSC 0 sets
    /// icon + title (what most terminals, incl. Helix's, actually honour);
    /// OSC 2 follows for terminals that only implement the window title.
    fn sync_tab_title(&mut self, out: &mut Vec<u8>) {
        let want = self.tab_title();
        if self.last_tab.as_deref() != Some(want.as_str()) {
            let _ = queue!(out, Print(format!("\x1b]0;{want}\x07\x1b]2;{want}\x07")));
            self.last_tab = Some(want);
        }
    }

    /// Push a Herdr agent-status report (OSC 7501) so the terminal counts as
    /// an agent: the tab gets a working/blocked/idle dot (and a spinner), and
    /// hx appears in the agents sidebar and mobile clients. `app=hx-agent`
    /// avoids Herdr's built-in `hx` entry, which belongs to the Helix editor.
    /// Sent only when the reported words actually change.
    fn sync_agent_status(&mut self, out: &mut Vec<u8>, approval: Option<&str>) {
        let (state, kind, msg) = match approval {
            Some(q) => ("blocked", Some("permission"), scrub_word(q.lines().next().unwrap_or(""))),
            None => match self.transcript.working_word() {
                Some(w) => ("working", None, w),
                None => ("idle", None, String::new()),
            },
        };
        let title = scrub_word(self.title.strip_prefix("hx chat · ").unwrap_or(&self.title));
        let key = (state.to_string(), kind.unwrap_or("").to_string(), msg.clone(), title.clone());
        if self.last_report.as_ref() == Some(&key) {
            return;
        }
        let mut fields = format!("state={state}:app=hx-agent");
        if let Some(k) = kind {
            fields.push_str(&format!(":kind={k}"));
        }
        if !title.is_empty() {
            fields.push_str(&format!(":title={}", b64(&title)));
        }
        if !msg.is_empty() {
            fields.push_str(&format!(":msg={}", b64(&msg)));
        }
        let _ = queue!(out, Print(format!("\x1b]7501;{fields}\x1b\\")));
        self.last_report = Some(key);
    }

    /// Replace the header title (used when `/session` or `/new` switches session).
    pub fn set_title(&mut self, title: String) {
        self.title = title;
    }

    /// Draw one idle frame (used before leaving the alt screen so the last
    /// lines, e.g. "bye", are visible in the scrollback-free transcript).
    pub fn draw_once(&mut self, prompt: &str) -> Result<()> {
        self.draw(prompt, None)
    }

    /// Number of rows the slash-command popup needs (0 when closed).
    fn completion_popup_h(&self) -> usize {
        if self.completion.is_open() {
            // border + visible rows + border
            self.completion.visible().len() + 2
        } else {
            0
        }
    }

    /// Item rows the list picker can show in a terminal `rows` tall (0 when
    /// closed). Reserved in the frame layout, or the picker paints over the
    /// status/input lines and the screen looks empty while it is open. An
    /// open picker always keeps at least one row (the no-match notice).
    fn picker_rows(&self, rows: usize) -> usize {
        match &self.picker_state {
            Some(p) => list_picker_rows_for(rows, p.items.len().max(1)),
            None => 0,
        }
    }

    /// Number of rows the picker popup needs: borders, the search row and
    /// the item rows.
    fn picker_popup_h(&self, rows: usize) -> usize {
        match self.picker_rows(rows) {
            0 => 0,
            n => n + 3,
        }
    }

    /// Draw the list picker popup (model / provider selection).
    fn draw_picker_popup(
        &self,
        out: &mut Vec<u8>,
        top: u16,
        cols: usize,
        max: usize,
    ) -> Result<()> {
        let Some(picker) = &self.picker_state else { return Ok(()) };
        if max == 0 {
            return Ok(());
        }
        let title = if picker.items.is_empty() {
            let suffix = if picker.query.is_empty() { String::new() } else { format!(" for `{}`", picker.query) };
            format!(" no match{suffix} ")
        } else {
            format!(
                " select · {} of {} · type to filter · Enter pick · Esc cancel ",
                picker.selected + 1,
                picker.items.len()
            )
        };
        queue!(out, MoveTo(0, top), Print(self.title_row(&title, cols)))?;
        // ---- search row: the filter text with a fake cursor, so typing is
        // visible instead of happening invisibly against the list.
        queue!(out, MoveTo(0, top + 1), Clear(ClearType::CurrentLine))?;
        let search = format!(" ⌕ {}▏", picker.query);
        queue!(out, MoveTo(1, top + 1), Print(self.sgr("36", &truncate_display(&search, cols.saturating_sub(3)))))?;
        let shown: Vec<(String, bool)> = if picker.items.is_empty() {
            vec![(format!("no entries match `{}` — keep typing, Backspace to widen, Esc to cancel", picker.query), false)]
        } else {
            picker.visible_in(max)
        };
        for (i, (text, selected)) in shown.iter().enumerate() {
            let y = top + 2 + i as u16;
            queue!(out, MoveTo(0, y), Clear(ClearType::CurrentLine))?;
            if picker.items.is_empty() {
                queue!(out, MoveTo(1, y), Print(self.dim(text)))?;
                continue;
            }
            let marker = if *selected { "▸" } else { " " };
            let line = format!("{marker} {text}");
            let clipped = truncate_display(&line, cols.saturating_sub(3));
            if *selected {
                let plain = strip_ansi(&clipped);
                queue!(out, MoveTo(1, y), Print(self.sgr("7", &plain)))?;
                let w = display_width(&plain);
                if w < cols.saturating_sub(2) {
                    queue!(out, MoveTo(1 + w as u16, y), Print(self.sgr("7", &" ".repeat(cols.saturating_sub(2) - w))))?;
                }
            } else {
                queue!(out, MoveTo(1, y), Print(&clipped))?;
            }
        }
        let rows = shown.len();
        let bottom = top + rows as u16 + 2;
        queue!(
            out,
            MoveTo(0, bottom),
            Print(" ".repeat(cols))
        )?;
        Ok(())
    }

    fn draw_completion(&self, out: &mut Vec<u8>, top: u16, cols: usize) -> Result<()> {
        let rows = self.completion.visible();
        if rows.is_empty() {
            return Ok(());
        }
        let title = if self.completion.items.len() > POPUP_ROWS {
            format!(" commands · {} matches · ↑↓ select · Tab/Enter run · Esc close ", self.completion.items.len())
        } else {
            " commands · ↑↓ select · Tab/Enter run · Esc close ".to_string()
        };
        queue!(out, MoveTo(0, top), Print(self.title_row(&title, cols)))?;
        for (i, (cmd, selected)) in rows.iter().enumerate() {
            let y = top + 1 + i as u16;
            queue!(out, MoveTo(0, y), Clear(ClearType::CurrentLine))?;
            let marker = if *selected { "▸" } else { " " };
            let sig = cmd.signature();
            let desc = cmd.desc;
            let desc_w = desc.len();
            let sig_w = display_width(&sig);
            let avail = cols.saturating_sub(4);
            let text = format!("{marker} {sig}");
            let pad = avail.saturating_sub(sig_w + 2 + desc_w);
            let line = format!("{text}{}{}", " ".repeat(pad), desc);
            let clipped = truncate_display(&line, avail);
            if *selected {
                // highlight the whole row
                let plain = strip_ansi(&clipped);
                queue!(out, MoveTo(1, y), Print(self.sgr("7", &plain)))?;
                let w = display_width(&plain);
                if w < cols.saturating_sub(2) {
                    queue!(out, MoveTo(1 + w as u16, y), Print(self.sgr("7", &" ".repeat(cols.saturating_sub(2) - w))))?;
                }
            } else {
                queue!(out, MoveTo(1, y), Print(&clipped))?;
            }
        }
        let bottom = top + rows.len() as u16 + 1;
        queue!(out, MoveTo(0, bottom), Print(" ".repeat(cols)))?;
        Ok(())
    }

    /// Repaint everything: log box, optional approval box, status, input.
    fn draw(&mut self, prompt: &str, approval: Option<&str>) -> Result<()> {
        let (cols, rows) = terminal::size()?;
        let cols = cols.max(28) as usize;
        let rows = rows.max(10) as usize;
        let panel_w = panel_width(cols);
        let main_w = cols - panel_w;
        // Compose the whole frame in memory and hand it to the terminal in one
        // write, wrapped in a synchronized update with the cursor hidden.
        // Writing straight to stdout flushed partial frames (LineWriter spills
        // every ~1 KiB), so the cleared screen and a jumping cursor flashed
        // mid-repaint while the agent streamed.
        let mut out: Vec<u8> = Vec::with_capacity(16 * 1024);
        queue!(out, terminal::BeginSynchronizedUpdate, Hide)?;

        // ---- input box geometry: the frame costs one cell on each side, the
        // prompt label sits inside it, and the wrapped buffer fills the rest.
        // One cell next to the last character stays free for the cursor.
        let prompt_label = format!("{prompt} ");
        let prompt_w = display_width(&prompt_label);
        let box_inner = main_w.saturating_sub(2);
        // MAIN_PAD_X margin each side, the accent bar, INPUT_PAD_X inside on
        // each side, and one free cell for the cursor.
        let _ = box_inner;
        let text_w = main_w
            .saturating_sub(2 * MAIN_PAD_X + 1 + 2 * INPUT_PAD_X + prompt_w + 1)
            .max(8);
        let shown_input = if self.secret_input {
            // never echo a secret: show stars instead
            let n = self.input.buf.chars().count();
            let at = self.input.buf[..self.input.cursor.min(self.input.buf.len())].chars().count();
            InputState { buf: "*".repeat(n), cursor: at }
        } else {
            self.input.clone()
        };
        let (input_lines, cur_row, cur_col) = input_rows(&shown_input, text_w);
        let input_h = input_lines.len().min(INPUT_MAX_ROWS).min(input_max_rows(rows));
        let input_top = input_window_start(input_lines.len(), cur_row, input_h);
        let in_pad = input_pad_rows(rows);

        // While a turn runs and messages are waiting, one strip row above the
        // box says so (`⌛ 2 queued · 1 to steer`).
        let strip = pending_strip(
            self.transcript.queued_count(),
            self.transcript.steer_pending(),
            &self.transcript.status().steer_preview,
            main_w.saturating_sub(2),
        );
        let strip_h = if strip.is_empty() { 0 } else { 1 };
        let (box_h, approval_lines) = frame_layout_with_popup(
            main_w,
            rows,
            approval,
            self.completion_popup_h()
                + self.picker_popup_h(rows)
                + strip_h
                + (input_h - 1)
                + 2 * in_pad
                + INPUT_FRAME_ROWS
                + FOOTER_ROWS,
        );

        let inner_w = main_w.saturating_sub(2);
        let inner_h = box_h.saturating_sub(2);

        // Every region below paints its full width, so a frame with the same
        // layout simply overwrites the previous one. Clearing first is only
        // needed when the layout moved (resize, popup, input growth) or an
        // approval box (unpadded text) is shown.
        let below_h = self.completion_popup_h()
            + self.picker_popup_h(rows)
            + strip_h
            + input_h
            + 2 * in_pad;
        let geometry = FrameGeometry { cols, rows, box_h, approval_rows: approval_lines.len(), below_h };
        if approval.is_some() || self.last_geometry != Some(geometry) {
            queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;
        }
        self.last_geometry = Some(geometry);

        // ---- log box (the session title lives in the terminal tab now)
        // One box, no label column: every scope is already told apart by its
        // colour, so the body gets the full interior width and each row is
        // exactly as wide as the box.
        let frame = SPINNER[self.spinner % SPINNER.len()];
        self.sync_tab_title(&mut out);
        self.sync_agent_status(&mut out, approval);
        // one cell of padding on each side of the body
        let body_w = inner_w.saturating_sub(2);
        let snap = self.transcript.snapshot(body_w, inner_h);
        self.log_rows = snap.rows.clone();
        self.log_w = main_w;
        let box_title = if snap.scroll > 0 {
            format!(" log · {}↑ scrolled · End to bottom ", snap.scroll)
        } else {
            " log ".to_string()
        };
        if box_h >= 2 {
            // No border: the top row only carries the scroll notice.
            let top_label = if snap.scroll > 0 { box_title.as_str() } else { "" };
            queue!(out, MoveTo(0, 0), Print(self.title_row(top_label, main_w)))?;
            for r in 0..inner_h {
                let y = 1 + r as u16;
                let row = snap.rows.get(r);
                let (text, scope, _cont, running, heading, live) = match row {
                    Some(row) => (row.text.as_str(), row.scope, row.continuation, row.running, row.heading, row.live),
                    None => ("", Scope::System, true, false, false, false),
                };
                let accent = row.and_then(|r| r.accent);
                let elapsed = row.and_then(|r| r.elapsed);
                // `⠋ 12s` drawn beside a live step.
                let live_tag = elapsed.map(|d| format!("{frame} {}", fmt_elapsed(d)));
                let output_row = row.map(|r| r.output).unwrap_or(false);
                queue!(out, MoveTo(0, y), Print("  "))?;
                // A reply being streamed keeps the spinner inline with its
                // text; without the label column there is nowhere else for it.
                let text_owned;
                let text = if live && elapsed.is_none() && !text.trim().is_empty() {
                    text_owned = format!("{frame} {text}");
                    text_owned.as_str()
                } else {
                    text
                };
                // Tool calls: coloured text only, no background fill. Yellow
                // while running, green when done, red on failure. A running
                // call keeps its spinner + elapsed counter at the row's right
                // edge.
                if matches!(scope, Scope::Tool | Scope::ToolFail) && !output_row {
                    let code = if running { "33" } else { scope.body_sgr() };
                    let tag = live_tag.as_deref().map(|t| format!("  {t}")).unwrap_or_default();
                    let tag_w = display_width(&tag);
                    // The ✓/✗ icon lines up with the answer text above it.
                    queue!(out, Print(" ".repeat(REPLY_INDENT)))?;
                    let text_w = body_w.saturating_sub(tag_w + REPLY_INDENT);
                    let spans = parse_spans(text);
                    let trimmed = trim_spans(&spans, text_w.max(1));
                    let body = if self.color {
                        spans_ansi(&trimmed, code)
                    } else {
                        spans_plain(&trimmed)
                    };
                    let w = display_width(&spans_plain(&trimmed));
                    let pad = " ".repeat(text_w.saturating_sub(w));
                    queue!(
                        out,
                        Print(body),
                        Print(pad),
                        Print(if tag.is_empty() { String::new() } else { self.sgr("2", &tag) }),
                        Print("  ")
                    )?;
                    continue;
                }
                // The waiting row: `⠋ Pondering…  12s`, all in the live colour.
                if live_tag.is_some() && scope == Scope::Assistant {
                    let d = fmt_elapsed(elapsed.unwrap_or_default());
                    let shown = truncate_display(&format!("{frame} {text}  {d}"), body_w.saturating_sub(REPLY_INDENT));
                    let pad = body_w.saturating_sub(display_width(&shown) + REPLY_INDENT);
                    queue!(
                        out,
                        Print(" ".repeat(REPLY_INDENT)),
                        Print(self.sgr("33", &shown)),
                        Print(" ".repeat(pad)),
                        Print("  ")
                    )?;
                    continue;
                }
                // Body: light markdown (bold/italic/code) with the scope colour
                // as the base style; padding is measured on visible width so the
                // right border always lines up.
                // A `Label:` prefix is painted in the accent colour, the rest as usual.
                let (lead, label, text) = match accent {
                    Some((start, len)) => {
                        let a = text.char_indices().nth(start).map_or(text.len(), |(i, _)| i);
                        let b = text.char_indices().nth(start + len).map_or(text.len(), |(i, _)| i);
                        (&text[..a], &text[a..b], &text[b..])
                    }
                    None => ("", "", text),
                };
                let pre_w = display_width(lead) + display_width(label);
                let body_w = body_w.saturating_sub(pre_w);
                if accent.is_some() {
                    queue!(out, Print(lead), Print(self.sgr("1;36", label)))?;
                }
                // Tool output is shown verbatim: `*` and backticks are data there.
                let spans = if output_row { vec![Span::Plain(text.to_string())] } else { parse_spans(text) };
                let plain = spans_plain(&spans);
                let clipped = truncate_display(&plain, body_w);
                let body_code = if output_row {
                    "2"
                } else if running {
                    "33"
                } else if heading {
                    heading_sgr(text)
                } else {
                    scope.body_sgr()
                };
                let painted = if self.color && !clipped.is_empty() {
                    let styled = spans_ansi(&spans, body_code);
                    // re-apply the clip on the styled string by trimming spans
                    let trimmed: Vec<Span> = trim_spans(&spans, body_w);
                    let _ = styled;
                    spans_ansi(&trimmed, body_code)
                } else {
                    clipped.clone()
                };
                let w = display_width(&clipped);
                let pad = " ".repeat(body_w.saturating_sub(w));
                if scope == Scope::User {
                    // The prompt sits on its own background band, inset from
                    // the box border by a plain margin, so it never blends
                    // into hx's answer. Every span reset re-applies the band.
                    let margin = " ".repeat(USER_MARGIN_X);
                    let band_w = body_w.saturating_sub(2 * USER_MARGIN_X);
                    let text_pad = " ".repeat(band_w.saturating_sub(w));
                    let band = if self.color {
                        let inner = painted.replace("\x1b[0m", &format!("\x1b[0m{USER_BG}"));
                        format!("{USER_BG}{inner}{text_pad}\x1b[0m")
                    } else {
                        format!("{painted}{text_pad}")
                    };
                    let used = USER_MARGIN_X + band_w.max(w);
                    queue!(
                        out,
                        Print(&margin),
                        Print(band),
                        Print(" ".repeat(body_w.saturating_sub(used))),
                        Print("  ")
                    )?;
                    continue;
                }
                queue!(out, Print(painted), Print(pad), Print("  "))?;
            }
            let bottom_y = box_h as u16 - 1;
            queue!(out, MoveTo(0, bottom_y), Print(" ".repeat(main_w)))?;
        }

        // ---- approval box, above the status/input lines
        let mut y = box_h as u16;
        if approval.is_some() {
            // Same background as the input box, title in yellow.
            let fill_w = main_w.saturating_sub(2 * MAIN_PAD_X);
            let pad = " ".repeat(INPUT_PAD_X);
            let label = truncate_display("approval required", fill_w.saturating_sub(2 * INPUT_PAD_X));
            let head = format!("{pad}{}{}", self.sgr("1;33", &label), " ".repeat(fill_w.saturating_sub(display_width(&label) + INPUT_PAD_X)));
            queue!(out, MoveTo(0, y), Print(self.boxed(INPUT_BG, &head, main_w)))?;
            for (i, line) in approval_lines.iter().enumerate() {
                let text = truncate_display(line, fill_w.saturating_sub(2 * INPUT_PAD_X));
                let row = format!("{pad}{text}{}", " ".repeat(fill_w.saturating_sub(display_width(&text) + INPUT_PAD_X)));
                queue!(out, MoveTo(0, y + 1 + i as u16), Print(self.boxed(INPUT_BG, &row, main_w)))?;
            }
            queue!(out, MoveTo(0, y + approval_lines.len() as u16 + 1), Print(self.boxed(INPUT_BG, &" ".repeat(fill_w), main_w)))?;
            y += approval_lines.len() as u16 + 2;
        }

        // ---- rows under the log box: the input box (frame + interior) and the
        // one-row footer below it. The spinner rides inline with the live row
        // and the key hints sit at the bottom of the side panel.
        let spinning = self.transcript.is_busy();

        // ---- slash-command popup (above the input box)
        if self.completion.is_open() {
            self.draw_completion(&mut out, y, main_w)?;
            y += self.completion_popup_h() as u16;
        }

        // ---- list picker popup (model / provider selection). Drawn even when
        // the filter matches nothing, so the no-match notice stays visible.
        if self.picker_state.is_some() {
            self.draw_picker_popup(&mut out, y, main_w, self.picker_rows(rows))?;
            y += self.picker_popup_h(rows) as u16;
        }

        // ---- right-hand panel: live model, permission mode, command options.
        // Painted before the input so the terminal cursor ends up in the input.
        if panel_w > 0 {
            self.draw_panel(&mut out, main_w as u16, panel_w, rows)?;
        }

        // ---- waiting strip: what Enter / Ctrl+S typed during this turn will do.
        if !strip.is_empty() {
            // Pad to the main column instead of clearing the line, which
            // would also wipe the status panel painted above.
            let strip_w = display_width(&strip);
            queue!(out, MoveTo(0, y), Print(" "), Print(self.sgr("1;35", &strip)))?;
            queue!(out, Print(" ".repeat(main_w.saturating_sub(strip_w + 1))))?;
            y += 1;
        }

        // ---- input box: the prompt and the wrapped buffer inside a frame, so
        // the editable area has a visible edge (grows up to INPUT_MAX_ROWS,
        // then scrolls with the cursor).
        // Borderless, like opencode's prompt: a filled INPUT_BG block with a
        // cyan accent bar on its left edge, INPUT_PAD_X cells of padding inside
        // and MAIN_PAD_X cells of margin outside. The rows the old frame took
        // are the top and bottom margin, so the geometry is unchanged.
        let fill_w = main_w.saturating_sub(2 * MAIN_PAD_X);
        let margin_row = " ".repeat(main_w);
        let bar = self.sgr("36", "┃");
        let blank = self.boxed(INPUT_BG, &format!("{bar}{}", " ".repeat(fill_w.saturating_sub(1))), main_w);
        queue!(out, MoveTo(0, y), Print(&margin_row))?;
        for p in 0..in_pad {
            for row_y in [y + 1 + p as u16, y + 1 + (in_pad + input_h + p) as u16] {
                queue!(out, MoveTo(0, row_y), Print(&blank))?;
            }
        }
        for r in 0..input_h {
            let row_y = y + 1 + (in_pad + r) as u16;
            let mut line = format!("{bar}{}", " ".repeat(INPUT_PAD_X));
            if r == 0 {
                line.push_str(&self.sgr("36", &prompt_label));
            } else {
                line.push_str(&" ".repeat(prompt_w));
            }
            let text = input_lines.get(input_top + r).map(String::as_str).unwrap_or("");
            // Empty box: a dim hint where the text will go (the cursor sits
            // on its first cell). It is never part of the buffer.
            let shown = if r == 0 && self.input.buf.is_empty() && !self.secret_input && approval.is_none() {
                let hint = truncate_display(input_hint(self.transcript.is_busy()), text_w);
                line.push_str(&self.dim(&hint));
                hint
            } else {
                line.push_str(text);
                text.to_string()
            };
            let used = 1 + INPUT_PAD_X + prompt_w + display_width(&shown);
            line.push_str(&" ".repeat(fill_w.saturating_sub(used)));
            queue!(out, MoveTo(0, row_y), Print(self.boxed(INPUT_BG, &line, main_w)))?;
        }
        let bottom_y = y + 1 + (input_h + 2 * in_pad) as u16;
        if (bottom_y as usize) < rows {
            queue!(out, MoveTo(0, bottom_y), Print(&margin_row))?;
        }

        // ---- footer under the input box: context + prompt stats on the left,
        // the model on the right.
        let footer_rows = footer_lines_with(&self.transcript.status(), main_w, spinning.then_some(frame));
        for (i, line) in footer_rows.iter().enumerate() {
            let row_y = bottom_y + 1 + i as u16;
            if row_y as usize >= rows {
                break;
            }
            // Clear only the main column: a full-line clear would also wipe
            // the status panel's borders on the right.
            let line = truncate_display(line, main_w.saturating_sub(2 * MAIN_PAD_X));
            let pad = main_w.saturating_sub(display_width(&line) + MAIN_PAD_X);
            queue!(
                out,
                MoveTo(0, row_y),
                Print(" ".repeat(MAIN_PAD_X)),
                Print(self.dim(&line)),
                Print(" ".repeat(pad))
            )?;
        }

        // Rows left under the footer: paint them so they carry the theme
        // background (some terminals clear to their own default colour).
        for row_y in (bottom_y as usize + 1 + footer_rows.len())..rows {
            queue!(out, MoveTo(0, row_y as u16), Print(" ".repeat(main_w)))?;
        }

        let cx = (MAIN_PAD_X + 1 + INPUT_PAD_X + prompt_w + cur_col).min(main_w.saturating_sub(MAIN_PAD_X + 1));
        let cy = y + 1 + (in_pad + cur_row.saturating_sub(input_top)) as u16;
        queue!(out, MoveTo(cx as u16, cy), Show, terminal::EndSynchronizedUpdate)?;

        let out = if self.color { monokai_frame(&out) } else { out };
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()?;
        Ok(())
    }

    /// Paint the right-hand panel (model / permission / commands).
    fn draw_panel(
        &self,
        out: &mut Vec<u8>,
        x: u16,
        width: usize,
        height: usize,
    ) -> Result<()> {
        // Like opencode's sidebar: a full-height PANEL_BG column against the
        // right edge, PANEL_PAD cells of padding left and right, one row top
        // and bottom. The title sits on the first content row.
        let text_w = width.saturating_sub(2 * PANEL_PAD);
        let interior_h = height.saturating_sub(3);
        let status = self.transcript.status();
        let lines = sidebar_lines(
            &status,
            text_w,
            interior_h,
            self.transcript.tools_expanded(),
            self.transcript.keys_shown(),
        );
        let keys_row = lines.iter().position(|l| l == "keys");
        let mode_row = lines.iter().position(|l| l == "permission").map(|i| i + 1);
        let pad = " ".repeat(PANEL_PAD);
        let blank = self.on_bg(PANEL_BG, &" ".repeat(width));
        let row_of = |painted: String, shown_w: usize| -> String {
            self.on_bg(PANEL_BG, &format!("{pad}{painted}{}", " ".repeat(width.saturating_sub(PANEL_PAD + shown_w))))
        };
        queue!(out, MoveTo(x, 0), Print(&blank))?;
        if height > 1 {
            let title = truncate_display("status", text_w);
            let w = display_width(&title);
            queue!(out, MoveTo(x, 1), Print(row_of(self.sgr("1", &title), w)))?;
        }
        for i in 0..interior_h {
            let y = 2 + i as u16;
            let line = lines.get(i).map(String::as_str).unwrap_or("");
            let label = matches!(line, "session" | "folder" | "mcp" | "permission" | "keys");
            let painted = if label {
                self.dim(line)
            } else if Some(i) == mode_row {
                format!(" {}", self.sgr(mode_sgr(mode_label(&status)), line.trim_start()))
            } else if keys_row.is_some_and(|k| i > k) || line.starts_with(KEYS_HINT) {
                self.dim(line)
            } else {
                self.paint_mcp_row(line)
            };
            queue!(out, MoveTo(x, y), Print(row_of(painted, display_width(line))))?;
        }
        for y in (2 + interior_h)..height {
            queue!(out, MoveTo(x, y as u16), Print(&blank))?;
        }
        Ok(())
    }

    /// One key press at the busy input box. Same editing rules as the idle
    /// prompt (cursor, history-free, completion popup), plus the two queue
    /// submits: Enter waits its turn, Ctrl+S (`/steer` also works) goes into
    /// the running turn at its next round.
    fn busy_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        // The completion popup owns the arrows while it is open.
        if self.completion.is_open() {
            match (code, modifiers) {
                (KeyCode::Up, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                    self.completion.move_by(-1);
                    return;
                }
                (KeyCode::Down, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                    self.completion.move_by(1);
                    return;
                }
                (KeyCode::Tab, _) => {
                    if let Some(cmd) = self.completion.current() {
                        self.input.buf = cmd.fill();
                        self.input.cursor = self.input.buf.len();
                        self.completion.refresh(&self.input.buf);
                    }
                    return;
                }
                (KeyCode::Esc, _) => {
                    self.completion = Completion::default();
                    return;
                }
                _ => {}
            }
        }
        if self.input.edit_key(code, modifiers) {
            self.completion.refresh(&self.input.buf);
            return;
        }
        match (code, modifiers) {
            // Shift+Tab cycles permission even mid-turn; it lands when armed.
            (KeyCode::BackTab, _) => {
                self.transcript.cycle_mode();
            }
            (code, m) if tools_key_hit(code, m) => {
                self.transcript.toggle_tools_expanded();
            }
            (code, m) if keys_key_hit(code, m) => {
                self.transcript.toggle_keys();
            }
            // Ctrl+C only interrupts when the draft is empty (the caller checked);
            // here it means "throw the half-written prompt away".
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                self.input = InputState::default();
                self.completion = Completion::default();
            }
            // Enter with a completion highlighted runs that bare command now —
            // slash commands are cheap and never wait behind the turn.
            (KeyCode::Enter, m) if !m.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                if self.completion.is_open() {
                    if let Some(cmd) = self.completion.current() {
                        self.transcript.push_queued(cmd.command());
                        self.input = InputState::default();
                        self.completion = Completion::default();
                        return;
                    }
                }
                let line = std::mem::take(&mut self.input.buf);
                self.input.cursor = 0;
                self.submit_busy(line, false);
                self.completion = Completion::default();
            }
            // Ctrl+S: steer the turn in flight instead of waiting for it.
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                let line = std::mem::take(&mut self.input.buf);
                self.input.cursor = 0;
                self.submit_busy(line, true);
                self.completion = Completion::default();
            }
            (KeyCode::Enter, _) => {
                // Shift/Alt+Enter insert a newline, exactly like the idle box.
                self.input.insert('\n');
                self.completion.refresh(&self.input.buf);
            }
            (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                self.input.insert('\n');
                self.completion.refresh(&self.input.buf);
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                self.input.kill_to_start();
                self.completion.refresh(&self.input.buf);
            }
            (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.input.insert(ch);
                self.completion.refresh(&self.input.buf);
            }
            (KeyCode::Backspace, _) => {
                self.input.backspace();
                self.completion.refresh(&self.input.buf);
            }
            (KeyCode::Delete, _) => {
                self.input.delete();
                self.completion.refresh(&self.input.buf);
            }
            (KeyCode::Left, _) => self.input.left(),
            (KeyCode::Right, _) => self.input.right(),
            (KeyCode::Char('a'), KeyModifiers::CONTROL) => self.input.line_start(),
            (KeyCode::Char('e'), KeyModifiers::CONTROL) => self.input.line_end(),
            (KeyCode::Home, KeyModifiers::NONE) if !self.input.buf.is_empty() => self.input.line_start(),
            (KeyCode::End, KeyModifiers::NONE) if !self.input.buf.is_empty() => self.input.line_end(),
            (KeyCode::Up | KeyCode::Down, KeyModifiers::NONE) => {
                self.handle_scroll_key(code, modifiers);
            }
            (KeyCode::PageUp | KeyCode::PageDown, _) => {
                self.handle_scroll_key(code, modifiers);
            }
            _ => {}
        }
    }

    /// Hand a busy-box submission to its destination: the steering mailbox of
    /// the running turn, or the FIFO queue the REPL pops after it.
    fn submit_busy(&mut self, line: String, steer: bool) {
        let Some(action) = busy_submission(&line, steer) else { return };
        self.history.push(&line);
        let text = match action {
            BusyAction::Steer(t) => t,
            BusyAction::Queue(t) => t,
        };
        if steer {
            // The agent shows a `you` row when it injects the instruction, and
            // the strip above the box counts it until then. An instruction that
            // arrives after the turn's last round falls back to the queue (see
            // the return path below), so it is never lost.
            self.turn_steer.push(&text);
            self.transcript.note_steer(&text);
        } else {
            self.transcript.flush_stream();
            // A row in the log so the user sees the message was taken, plus the
            // strip above the box while it waits.
            self.transcript.push_queued(text.clone());
            self.transcript.push(text, Scope::Queued);
        }
    }

    /// `/steer <text>`: hand an instruction to the turn in flight.
    pub fn push_steer(&mut self, text: &str) {
        self.turn_steer.push(text);
        self.transcript.note_steer(text);
    }

    fn handle_scroll_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        match (code, modifiers) {
            (KeyCode::PageUp, _) => self.transcript.scroll_up(10),
            (KeyCode::PageDown, _) => self.transcript.scroll_down(10),
            (KeyCode::Up, KeyModifiers::SHIFT) => self.transcript.scroll_up(1),
            (KeyCode::Down, KeyModifiers::SHIFT) => self.transcript.scroll_down(1),
            (KeyCode::Home, _) => self.transcript.scroll_to_bottom(),
            (KeyCode::End, _) => self.transcript.scroll_to_bottom(),
            _ => {}
        }
    }

    fn handle_mouse(&mut self, m: MouseEvent) {
        match m.kind {
            MouseEventKind::ScrollUp => self.transcript.scroll_up(3),
            MouseEventKind::ScrollDown => self.transcript.scroll_down(3),
            // A left click on a tool row folds/unfolds that batch.
            MouseEventKind::Down(MouseButton::Left) if self.tool_hit(m.column, m.row) => {
                self.transcript.toggle_tools_expanded();
            }
            _ => {}
        }
    }

    /// True when a click at (col, row) lands on a tool row inside the log box.
    fn tool_hit(&self, col: u16, row: u16) -> bool {
        row >= 1 && (col as usize) < self.log_w && tool_row_toggle(&self.log_rows, (row - 1) as usize)
    }

    /// Next terminal event, replaying keys and mouse events that arrived while
    /// a turn was running and were kept for the prompt.
    async fn next_event(&mut self) -> Option<std::io::Result<Event>> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Some(Ok(ev));
        }
        self.events.next().await
    }

    /// Read a submitted line. `approval` shows a question box above the input.
    /// Ctrl-C yields `Interrupted` (caller decides), Ctrl-D on empty yields `Eof`.
    pub async fn read_line(&mut self, prompt: &str, approval: Option<&str>) -> Result<PromptResult> {
        self.read_line_inner(prompt, approval).await
    }

    async fn read_line_inner(&mut self, prompt: &str, approval: Option<&str>) -> Result<PromptResult> {
        self.input = InputState::default();
        self.history.reset();
        self.completion = Completion::default();
        self.draw(prompt, approval)?;
        self.last_tick = Instant::now();
        loop {
            tokio::select! {
                ev = self.next_event() => {
                    let Some(ev) = ev else { return Ok(PromptResult::Eof) };
                    match ev? {
                        Event::Key(KeyEvent { code, modifiers, kind, .. }) => {
                            if kind == KeyEventKind::Release {
                                continue;
                            }
                            // Slash-command popup owns the arrow keys while it is open.
                            if self.completion.is_open() {
                                match (code, modifiers) {
                                    (KeyCode::Up, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                                        self.completion.move_by(-1);
                                        self.draw(prompt, approval)?;
                                        continue;
                                    }
                                    (KeyCode::Down, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                                        self.completion.move_by(1);
                                        self.draw(prompt, approval)?;
                                        continue;
                                    }
                                    (KeyCode::Tab, _) => {
                                        // Fill the input with the highlighted command (no
                                        // placeholder arguments: the user types those).
                                        if let Some(cmd) = self.completion.current() {
                                            self.input.buf = cmd.fill();
                                            self.input.cursor = self.input.buf.len();
                                            self.completion.refresh(&self.input.buf);
                                        }
                                        self.draw(prompt, approval)?;
                                        continue;
                                    }
                                    (KeyCode::Esc, _) => {
                                        self.completion = Completion::default();
                                        self.draw(prompt, approval)?;
                                        continue;
                                    }
                                    _ => {}
                                }
                            }
                            if self.input.edit_key(code, modifiers) {
                                self.completion.refresh(&self.input.buf);
                                self.draw(prompt, approval)?;
                                continue;
                            }
                            match (code, modifiers) {
                                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                    self.input = InputState::default();
                                    self.draw(prompt, approval)?;
                                    return Ok(PromptResult::Interrupted);
                                }
                                (KeyCode::Char('d'), KeyModifiers::CONTROL) if self.input.buf.is_empty() => {
                                    return Ok(PromptResult::Eof);
                                }
                                // Shift+Tab cycles the permission mode.
                                (KeyCode::BackTab, _) => {
                                    self.transcript.cycle_mode();
                                }
                                // Cmd-O (macOS) / Ctrl-O folds tool calls in the log.
                                (code, m) if tools_key_hit(code, m) => {
                                    self.transcript.toggle_tools_expanded();
                                }
                                // Ctrl+P shows/hides the panel's key hints.
                                (code, m) if keys_key_hit(code, m) => {
                                    self.transcript.toggle_keys();
                                }
                                // Shift+Enter (terminals with the kitty keyboard
                                // protocol), Alt+Enter and Ctrl+J add a line break.
                                (KeyCode::Enter, m) if m.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                                    self.input.insert('\n');
                                    self.completion.refresh(&self.input.buf);
                                }
                                (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                                    self.input.insert('\n');
                                    self.completion.refresh(&self.input.buf);
                                }
                                (KeyCode::Enter, _) => {
                                    // Enter runs the highlighted command by bare name: the
                                    // `[name]`/`<path>` placeholders are hints, not arguments.
                                    if self.completion.is_open() {
                                        if let Some(cmd) = self.completion.current() {
                                            let line = cmd.command();
                                            self.history.push(&line);
                                            self.input = InputState::default();
                                            self.completion = Completion::default();
                                            self.draw(prompt, approval)?;
                                            return Ok(PromptResult::Line(line));
                                        }
                                    }
                                    let line = std::mem::take(&mut self.input.buf);
                                    self.history.push(&line);
                                    self.input = InputState::default();
                                    self.completion = Completion::default();
                                    self.draw(prompt, approval)?;
                                    return Ok(PromptResult::Line(line));
                                }
                                (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                                    self.input.kill_to_start();
                                    self.completion.refresh(&self.input.buf);
                                }
                                (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                                    self.input.insert(ch);
                                    self.completion.refresh(&self.input.buf);
                                }
                                (KeyCode::Backspace, _) => {
                                    self.input.backspace();
                                    self.completion.refresh(&self.input.buf);
                                }
                                (KeyCode::Delete, _) => {
                                    self.input.delete();
                                    self.completion.refresh(&self.input.buf);
                                }
                                (KeyCode::Left, _) => self.input.left(),
                                (KeyCode::Right, _) => self.input.right(),
                                (KeyCode::Char('a'), KeyModifiers::CONTROL) => self.input.line_start(),
                                (KeyCode::Char('e'), KeyModifiers::CONTROL) => self.input.line_end(),
                                // Home/End move within the typed text; on an empty
                                // input they keep their scroll meaning.
                                (KeyCode::Home, KeyModifiers::NONE) if !self.input.buf.is_empty() => {
                                    self.input.line_start()
                                }
                                (KeyCode::End, KeyModifiers::NONE) if !self.input.buf.is_empty() => {
                                    self.input.line_end()
                                }
                                // Plain ↑/↓ move between input lines; at the first/last
                                // line they recall older/newer prompts, and only on
                                // one-line input with no history left they scroll the log.
                                (KeyCode::Up, KeyModifiers::NONE) => {
                                    if !self.input.up() {
                                        if self.history.prev(&mut self.input.buf) {
                                            self.input.cursor = self.input.buf.len();
                                            // History lines are complete prompts; no completion popup.
                                            self.completion = Completion::default();
                                        } else {
                                            self.handle_scroll_key(code, modifiers);
                                        }
                                    }
                                }
                                (KeyCode::Down, KeyModifiers::NONE) => {
                                    if !self.input.down() {
                                        if self.history.next(&mut self.input.buf) {
                                            self.input.cursor = self.input.buf.len();
                                            self.completion = Completion::default();
                                        } else {
                                            self.handle_scroll_key(code, modifiers);
                                        }
                                    }
                                }
                                (KeyCode::PageUp | KeyCode::PageDown | KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End, _) => {
                                    self.handle_scroll_key(code, modifiers);
                                }
                                _ => {}
                            }
                            self.draw(prompt, approval)?;
                        }
                        Event::Paste(text) => {
                            // Bracketed paste: keep line breaks instead of
                            // submitting at the first one.
                            self.input.insert_str(&text);
                            self.completion.refresh(&self.input.buf);
                            self.draw(prompt, approval)?;
                        }
                        Event::Mouse(m) => {
                            self.handle_mouse(m);
                            self.draw(prompt, approval)?;
                        }
                        Event::Resize(_, _) => self.draw(prompt, approval)?,
                        _ => {}
                    }
                }
                // Idle prompt: no spinner is running, so repainting on every
                // tick only burned CPU and made typing feel laggy in long
                // sessions. Key/mouse/resize events already trigger a draw;
                // a background panel update (MCP health) repaints once.
                _ = tokio::time::sleep(TICK) => {
                    let rev = self.transcript.status_rev();
                    if rev != self.drawn_status_rev {
                        self.drawn_status_rev = rev;
                        self.draw(prompt, approval)?;
                    }
                }
            }
        }
    }

    /// Read a secret line without echoing it.
    ///
    /// The characters are not shown; only a mask of dots is drawn so the user
    /// can see that something was typed.
    pub async fn read_secret(&mut self, prompt: &str) -> Result<PromptResult> {
        self.secret_input = true;
        let res = self.read_line_inner(prompt, None).await;
        self.secret_input = false;
        res
    }

    /// Interactive list picker.
    ///
    /// Shows `items` in a popup above the input line. ↑/↓ move, Enter picks,
    /// Esc cancels, and typing filters the list.
    pub async fn choose(&mut self, prompt: &str, items: &[String]) -> Result<Option<usize>> {
        if items.is_empty() {
            return Ok(None);
        }
        let mut picker = Picker::new(items.to_vec());
        self.draw_picker(prompt, &picker)?;
        loop {
            tokio::select! {
                ev = self.events.next() => {
                    let Some(ev) = ev else { return Ok(None) };
                    match ev? {
                        Event::Key(KeyEvent { code, modifiers, kind, .. }) => {
                            if kind == KeyEventKind::Release {
                                continue;
                            }
                            match (code, modifiers) {
                                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                    self.input = InputState::default();
                                    self.draw_picker(prompt, &picker)?;
                                    return Ok(None);
                                }
                                (KeyCode::Esc, _) => {
                                    self.input = InputState::default();
                                    self.draw_picker(prompt, &picker)?;
                                    return Ok(None);
                                }
                                (KeyCode::Enter, _) => {
                                    // An index into `items`, not into the filtered rows.
                                    let Some(idx) = picker.chosen() else { continue };
                                    self.input = InputState::default();
                                    self.draw_prompt_only(prompt)?;
                                    return Ok(Some(idx));
                                }
                                (KeyCode::Up, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                                    picker.move_by(-1);
                                    self.draw_picker(prompt, &picker)?;
                                    continue;
                                }
                                (KeyCode::Down, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                                    picker.move_by(1);
                                    self.draw_picker(prompt, &picker)?;
                                    continue;
                                }
                                (KeyCode::Backspace, _) => {
                                    let mut query = picker.query.clone();
                                    if query.pop().is_none() && !self.input.buf.is_empty() {
                                        self.input.backspace();
                                    }
                                    picker.set_query(query);
                                    self.draw_picker(prompt, &picker)?;
                                    continue;
                                }
                                (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                                    let mut query = picker.query.clone();
                                    query.push(ch);
                                    picker.set_query(query);
                                    self.draw_picker(prompt, &picker)?;
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        Event::Resize(_, _) => self.draw_picker(prompt, &picker)?,
                        _ => {}
                    }
                }
                _ = tokio::time::sleep(TICK) => {
                    self.spinner += 1;
                }
            }
        }
    }

    /// Draw the picker popup plus the filter line.
    fn draw_picker(&mut self, prompt: &str, picker: &Picker) -> Result<()> {
        self.picker_state = Some(picker.clone());
        let r = self.draw(prompt, None);
        self.picker_state = None;
        r
    }

    fn draw_prompt_only(&mut self, prompt: &str) -> Result<()> {
        self.draw(prompt, None)
    }

    /// Drive one agent turn: repaint (spinner) while it streams, answer
    /// approval requests inline, and handle Esc (interrupt / force stop).
    pub async fn run_turn<T, F, Fut>(&mut self, turn: F) -> Result<T>
    where
        F: FnOnce(Approver, Cancel, crate::cancel::Steer) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        use tokio::sync::{mpsc, oneshot};
        let (tx, mut rx) = mpsc::unbounded_channel::<(ApprovalRequest, oneshot::Sender<bool>)>();
        let approver: Approver = Arc::new(move |req: ApprovalRequest| {
            let tx = tx.clone();
            Box::pin(async move {
                let (rtx, rrx) = oneshot::channel();
                if tx.send((req, rtx)).is_err() {
                    return false;
                }
                rrx.await.unwrap_or(false)
            })
        });
        let cancel = Cancel::new();
        self.transcript.set_busy(true);
        // The busy input box writes Ctrl+S lines here; `run_turn` in the agent
        // drains them before each provider round.
        let steer = crate::cancel::Steer::new();
        self.turn_steer = steer.clone();
        // The busy box edits the same state `draw()` renders, so what is typed
        // shows up immediately. Nothing else reads it while the turn runs, and
        // `read_line` resets it before the next idle prompt.
        self.input = InputState::default();
        self.completion = Completion::default();
        let mut result: Option<T> = None;
        let mut interrupting = false;
        let mut fut = Box::pin(turn(approver, cancel.clone(), steer.clone()));
        loop {
            let tick = if self.transcript.has_pending() { TYPE_TICK } else { TICK };
            tokio::select! {
                // The input box stays live while the turn runs: editing keys
                // drive `qinput`, Enter queues a follow-up prompt, Ctrl+S
                // steers the turn in flight. Keys nothing here understands are
                // deferred in `pending_events` for the next prompt instead of
                // being swallowed.
                ev = self.events.next(), if result.is_none() => {
                    let Some(ev) = ev else {
                        self.transcript.set_busy(false);
                        self.turn_steer = crate::cancel::Steer::default();
                        return Err(anyhow::anyhow!("terminal input closed"));
                    };
                    let ev = match ev {
                        Ok(ev) => ev,
                        Err(e) => {
                            self.transcript.set_busy(false);
                            self.turn_steer = crate::cancel::Steer::default();
                            return Err(e.into());
                        }
                    };
                    // The expand/collapse toggle works while the turn runs:
                    // both the key and a click on a tool row repaint at once.
                    match &ev {
                        Event::Key(KeyEvent { code, modifiers, kind, .. })
                            if *kind != KeyEventKind::Release && tools_key_hit(*code, *modifiers) =>
                        {
                            self.transcript.toggle_tools_expanded();
                            self.draw("›", None)?;
                            continue;
                        }
                        Event::Key(KeyEvent { code, modifiers, kind, .. })
                            if *kind != KeyEventKind::Release && keys_key_hit(*code, *modifiers) =>
                        {
                            self.transcript.toggle_keys();
                            self.draw("›", None)?;
                            continue;
                        }
                        Event::Mouse(m)
                            if m.kind == MouseEventKind::Down(MouseButton::Left)
                                && self.tool_hit(m.column, m.row) =>
                        {
                            self.transcript.toggle_tools_expanded();
                            self.draw("›", None)?;
                            continue;
                        }
                        _ => {}
                    }
                    match ev {
                        Event::Key(KeyEvent { code, modifiers, kind, .. })
                            if kind != KeyEventKind::Release =>
                        {
                            // Esc / Ctrl-C keep their interrupt meaning, but only
                            // when nothing is being typed: a lone Esc inside a
                            // half-written prompt should not stop the agent.
                            let interrupt = code == KeyCode::Esc
                                || (code == KeyCode::Char('c')
                                    && modifiers.contains(KeyModifiers::CONTROL));
                            if interrupt && self.input.buf.trim().is_empty() {
                                match interrupt_action(interrupting) {
                                    InterruptAction::Interrupt => {
                                        interrupting = true;
                                        cancel.interrupt();
                                    }
                                    InterruptAction::ForceStop => {
                                        cancel.force_stop();
                                        self.transcript.set_busy(false);
                                        self.turn_steer = crate::cancel::Steer::default();
                                        return Err(anyhow::anyhow!(crate::cancel::FORCE_STOPPED));
                                    }
                                }
                            } else {
                                self.busy_key(code, modifiers);
                            }
                        }
                        Event::Paste(text) => {
                            self.input.insert_str(&text);
                            self.completion.refresh(&self.input.buf);
                        }
                        Event::Mouse(m) => self.handle_mouse(m),
                        Event::Resize(_, _) => {}
                        _ => {}
                    }
                    self.draw("›", None)?;
                    continue;
                }
                out = &mut fut, if result.is_none() => {
                    result = Some(out);
                }
                Some((req, rtx)) = rx.recv() => {
                    let mut q = format!("tool: {}\nreason: {}", req.tool, req.reason);
                    if !req.summary.is_empty() {
                        q = format!("tool: {}\naction: {}\nreason: {}", req.tool, req.summary, req.reason);
                    }
                    if req.credential {
                        q.push_str("\nWARNING: this looks like credentials/secrets — approve only if you explicitly asked for it.");
                    }
                    if req.guardrail {
                        q.push_str("\nThis action hit a hard guardrail — it stays blocked unless you allow it here.");
                    }
                    // Guardrail prompts expire; the configured default decides.
                    let deadline = if req.guardrail && req.timeout_secs > 0 {
                        q.push_str(&format!(
                            "\nNo answer within {}s ⇒ {}.",
                            req.timeout_secs,
                            if req.default_allow { "allow" } else { "deny" }
                        ));
                        Some(Instant::now() + std::time::Duration::from_secs(req.timeout_secs))
                    } else {
                        None
                    };
                    // The question must not hide reply text still being typed out.
                    self.transcript.flush_stream();
                    let approved = self.read_approval(&q, deadline, req.default_allow).await?;
                    let _ = rtx.send(approved);
                }
                _ = tokio::time::sleep(tick) => {
                    self.transcript.advance();
                }
            }
            // Finish typing out the reply before handing back to the caller,
            // unless the turn was interrupted (then return promptly).
            if result.is_some()
                && (!self.transcript.has_pending() || cancel.is_cancelled())
            {
                self.transcript.set_busy(false);
                // Anything queued with Ctrl+S that no round got to read is not
                // lost: the REPL drains it as a follow-up prompt.
                self.turn_steer = crate::cancel::Steer::default();
                let leftover = steer.drain();
                if !leftover.is_empty() {
                    self.transcript.flush_stream();
                    self.transcript.clear_steer_pending();
                }
                for line in leftover {
                    self.transcript.push_queued(line.clone());
                    self.transcript.push(line, Scope::Queued);
                }
                return Ok(result.take().unwrap());
            }
            if self.transcript.is_busy() {
                self.spinner += 1;
                self.draw("›", None)?;
            }
        }
    }

    /// Minimal y/N line reader used while a turn is in flight. Keeps the
    /// approval question on screen and echoes what the user types next to the
    /// prompt; Enter with an empty buffer is the safe denial default.
    async fn read_approval(
        &mut self,
        question: &str,
        deadline: Option<Instant>,
        default_allow: bool,
    ) -> Result<bool> {
        let mut buf = String::new();
        self.draw(&approval_prompt(&buf, deadline), Some(question))?;
        loop {
            tokio::select! {
                ev = self.next_event() => {
                    let Some(ev) = ev else { return Ok(false) };
                    let Event::Key(KeyEvent { code, modifiers, kind, .. }) = ev? else {
                        continue;
                    };
                    if kind == KeyEventKind::Release {
                        continue;
                    }
                    match (code, modifiers) {
                        (KeyCode::Char('c'), KeyModifiers::CONTROL) => return Ok(false),
                        (KeyCode::Enter, _) => {
                            let a = buf.trim().to_ascii_lowercase();
                            // Empty Enter takes the configured default when
                            // this is a timed (guardrail) prompt.
                            let yes = if a.is_empty() && deadline.is_some() {
                                default_allow
                            } else {
                                matches!(a.as_str(), "y" | "yes" | "ya")
                            };
                            self.draw("›", None)?;
                            return Ok(yes);
                        }
                        (KeyCode::Esc, _) => {
                            self.draw("›", None)?;
                            return Ok(false);
                        }
                        (KeyCode::Backspace, _) => { buf.pop(); }
                        (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => buf.push(ch),
                        _ => {}
                    }
                    if deadline.is_some_and(|at| Instant::now() >= at) {
                        self.draw("›", None)?;
                        return Ok(default_allow);
                    }
                    self.draw(&approval_prompt(&buf, deadline), Some(question))?;
                }
                _ = tokio::time::sleep(TICK) => {
                    self.spinner += 1;
                    if let Some(at) = deadline {
                        if Instant::now() >= at {
                            // Nobody answered in time: configured default wins.
                            self.draw("›", None)?;
                            return Ok(default_allow);
                        }
                    }
                    self.draw(&approval_prompt(&buf, deadline), Some(question))?;
                }
            }
        }
    }
}

type Approver = crate::guard::Approver;
use crate::guard::ApprovalRequest;

/// Outcome of reading one line from the chat prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptResult {
    Line(String),
    Interrupted,
    Eof,
}

/// Prompt line for an approval answer, echoing what has been typed so far.
fn approval_prompt(buf: &str, deadline: Option<Instant>) -> String {
    match deadline {
        Some(at) => {
            let left = at.saturating_duration_since(Instant::now()).as_secs();
            format!("Allow? [y/N] ({left}s) › {buf}")
        }
        None => format!("Allow? [y/N] › {buf}"),
    }
}

/// Most rows the input area grows to before it scrolls.
const INPUT_MAX_ROWS: usize = 8;

/// Interior rows the input box can be given on a `rows`-tall terminal: the
/// log box at its minimum height, the gap row, the box's own frame
/// and the footer under it all have to fit alongside it.
pub fn input_max_rows(rows: usize) -> usize {
    rows.saturating_sub(2 + 1 + INPUT_FRAME_ROWS + 2 * input_pad_rows(rows) + FOOTER_ROWS).max(1)
}

/// Wrap the input at `width` cells (breaking on `\n` too) and return the rows
/// plus the cursor's `(row, col)`. The cursor may sit one cell past the last
/// character of a row; callers leave that cell free.
fn input_rows(input: &InputState, width: usize) -> (Vec<String>, usize, usize) {
    let width = width.max(1);
    let cursor = input.cursor.min(input.buf.len());
    let mut rows = vec![String::new()];
    let mut cells = 0usize;
    let mut at = (0usize, 0usize);
    for (i, ch) in input.buf.char_indices() {
        if i == cursor {
            at = (rows.len() - 1, cells);
        }
        if ch == '\n' {
            rows.push(String::new());
            cells = 0;
            continue;
        }
        let w = ch.width().unwrap_or(1);
        if cells + w > width && cells > 0 {
            rows.push(String::new());
            cells = 0;
            if i == cursor {
                at = (rows.len() - 1, 0);
            }
        }
        rows.last_mut().unwrap().push(ch);
        cells += w;
    }
    if cursor >= input.buf.len() {
        at = (rows.len() - 1, cells);
    }
    (rows, at.0, at.1)
}

/// First row of the `max`-row window that keeps `cursor_row` visible.
fn input_window_start(total: usize, cursor_row: usize, max: usize) -> usize {
    let max = max.max(1);
    if total <= max {
        0
    } else {
        cursor_row.saturating_sub(max - 1).min(total - max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::PermissionMode;

    #[test]
    fn wrap_line_breaks_on_width_and_newlines() {
        let rows = wrap_line("abcdefghijkl", 8);
        assert_eq!(rows, vec!["abcdefgh".to_string(), "ijkl".to_string()]);
        let rows = wrap_line("a\nb", 10);
        assert_eq!(rows, vec!["a".to_string(), "b".to_string()]);
        let rows = wrap_line("", 10);
        assert_eq!(rows, vec![String::new()]);
    }

    #[test]
    fn display_width_ignores_ansi_and_counts_wide_chars() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("\x1b[31mabc\x1b[0m"), 3);
        assert_eq!(display_width("日本"), 4);
    }

    #[test]
    fn truncate_display_adds_ellipsis() {
        assert_eq!(truncate_display("hello", 10), "hello");
        let t = truncate_display("hello world", 6);
        assert!(display_width(&t) <= 6, "{t}");
        assert!(t.ends_with('…'));
    }

    #[test]
    fn wrap_line_drops_cursor_moving_bytes_so_rows_keep_their_width() {
        let rows = wrap_line("a\tb\x1b[31mred\x1b[0m\rx\x08y", 40);
        assert_eq!(rows, vec!["a    bredxy".to_string()]);
        for row in wrap_line("compiling\r\x1b[2Kerror[E0277]: \tOption<String>", 12) {
            assert!(display_width(&row) <= 12, "{row:?}");
            assert!(!row.chars().any(|c| c.is_control()), "{row:?}");
        }
    }

    #[test]
    fn transcript_scrolls_within_content() {
        let t = Transcript::new();
        for i in 0..20 {
            t.push(format!("line {i}"), Scope::Assistant);
        }
        let snap = t.snapshot(40, 5);
        assert_eq!(snap.scroll, 0);
        assert_eq!(snap.rows.last().unwrap().text, "  line 19");
        t.scroll_up(3);
        let snap = t.snapshot(40, 5);
        assert_eq!(snap.scroll, 3);
        assert_eq!(snap.rows.last().unwrap().text, "  line 16");
        t.scroll_up(10_000);
        let snap = t.snapshot(40, 5);
        assert_eq!(snap.scroll, 15, "clamped to content height");
        t.scroll_to_bottom();
        assert_eq!(t.scroll(), 0);
    }

    #[test]
    fn picker_moves_and_wraps_around() {
        let mut p = Picker::new(vec!["a".into(), "b".into(), "c".into()]);
        assert_eq!(p.selected, 0);
        p.move_by(1);
        assert_eq!(p.selected, 1);
        p.move_by(-1);
        assert_eq!(p.selected, 0);
        p.move_by(-1);
        assert_eq!(p.selected, 2, "wraps to the end");
        p.move_by(1);
        assert_eq!(p.selected, 0, "wraps to the start");
    }

    #[test]
    fn picker_visible_window_follows_selection() {
        let items: Vec<String> = (0..20).map(|i| format!("item {i}")).collect();
        let mut p = Picker::new(items);
        for _ in 0..15 {
            p.move_by(1);
        }
        let visible = p.visible();
        assert!(visible.len() <= POPUP_ROWS);
        assert!(visible.iter().any(|(_, sel)| *sel), "selection is inside the window");
    }

    #[test]
    fn picker_choice_maps_filtered_rows_back_to_the_full_list() {
        let items: Vec<String> =
            ["mock-a  (current)", "b  ·  mock-b", "model  mock-a", "model  mock-b"].map(String::from).to_vec();
        let mut p = Picker::new(items);
        p.move_by(2);
        assert_eq!(p.chosen(), Some(2), "no filter: row index is the item index");
        p.set_query("MODEL  MOCK-B".into());
        assert_eq!(p.items, vec!["model  mock-b".to_string()]);
        assert_eq!(p.chosen(), Some(3), "filtered row maps to its original index");
        p.set_query("mock-b".into());
        p.move_by(1);
        assert_eq!(p.chosen(), Some(3), "second match of `mock-b`");
        p.set_query("zzz".into());
        assert_eq!(p.chosen(), None, "nothing matches: nothing to pick");
        p.set_query(String::new());
        assert_eq!(p.items.len(), 4, "clearing the filter shows everything again");
    }

    #[test]
    fn picker_ignores_moves_when_empty() {
        let mut p = Picker::new(Vec::new());
        p.move_by(1);
        assert_eq!(p.selected, 0);
        assert!(p.visible().is_empty());
    }

    #[test]
    fn parse_spans_handles_bold_italic_and_code() {
        let spans = parse_spans("plain **bold** text");
        assert_eq!(spans_plain(&spans), "plain bold text");
        assert!(spans.iter().any(|s| s.is_bold() && s.text() == "bold"));

        let spans = parse_spans("a `code` b");
        assert_eq!(spans_plain(&spans), "a code b");
        assert!(spans.iter().any(|s| s.is_bold() && s.text() == "code"));

        let spans = parse_spans("*italic*");
        assert_eq!(spans_plain(&spans), "italic");

        // unmatched markers stay literal
        let spans = parse_spans("2 * 3 = 6 and ** unmatched");
        assert_eq!(spans_plain(&spans), "2 * 3 = 6 and ** unmatched");
        assert!(!spans.iter().any(|s| s.is_bold()));
    }

    #[test]
    fn spans_ansi_marks_bold() {
        let spans = parse_spans("**hi**");
        let ansi = spans_ansi(&spans, "2");
        assert!(ansi.contains("\x1b[1mhi\x1b[0m"), "{ansi:?}");
    }

    #[test]
    fn trim_spans_respects_width() {
        let spans = parse_spans("**bold** tail");
        let trimmed = trim_spans(&spans, 4);
        assert_eq!(spans_plain(&trimmed), "bold");
    }

    #[test]
    fn strip_markdown_removes_markers_anywhere() {
        assert_eq!(strip_markdown("**bold** and *italic*"), "bold and italic");
        assert_eq!(strip_markdown("`code` here"), "code here");
        // markers split across chunks are still removed
        assert_eq!(strip_markdown("bo"), "bo");
        assert_eq!(strip_markdown("*ld*"), "ld");
        // arithmetic keeps its asterisks out of the way
        assert_eq!(strip_markdown("2 * 3 = 6"), "2  3 = 6");
    }

    #[test]
    fn scope_metadata_differs_per_scope() {
        assert_ne!(Scope::User.gutter(), Scope::Tool.gutter());
        assert_eq!(Scope::User.label(), "you");
        assert_eq!(Scope::Tool.label(), "tool");
        assert_eq!(Scope::Code.label(), "code");
        assert_ne!(Scope::Tool.sgr(), Scope::User.sgr());
        assert!(Scope::Error.sgr().contains("31"));
    }

    #[test]
    fn input_history_recalls_older_prompts_and_restores_the_draft() {
        let mut h = InputHistory::default();
        let mut buf = String::new();
        assert!(!h.prev(&mut buf), "nothing to recall yet");
        h.push("fix the login bug");
        h.push("fix the login bug");
        h.push("");
        h.push("now add tests");
        assert_eq!(h.entries.len(), 2, "duplicates and blanks are skipped");
        buf = "draft".into();
        assert!(h.prev(&mut buf));
        assert_eq!(buf, "now add tests");
        assert!(h.prev(&mut buf));
        assert_eq!(buf, "fix the login bug");
        assert!(!h.prev(&mut buf), "oldest entry reached");
        assert!(h.next(&mut buf));
        assert_eq!(buf, "now add tests");
        assert!(h.next(&mut buf));
        assert_eq!(buf, "draft", "draft restored after newest entry");
        assert!(!h.next(&mut buf));
        // A denied-tool prompt was pushed on submit, so it can be resent as-is.
        h.push("run the migration");
        buf.clear();
        assert!(h.prev(&mut buf));
        assert_eq!(buf, "run the migration");
    }

    #[test]
    fn clear_wipes_lines_partials_and_scroll() {
        let t = Transcript::new();
        t.push("old question", Scope::User);
        t.stream_text("streamed");
        t.push_text_scoped(" tail", Scope::Assistant);
        t.scroll_up(1);
        t.clear();
        assert!(t.snapshot(40, 10).rows.is_empty(), "log is empty after clear");
        assert_eq!(t.scroll(), 0, "scroll offset resets");
        // A new session can write again after the wipe.
        t.push("fresh start", Scope::System);
        let texts: Vec<String> = t
            .snapshot(40, 10)
            .rows
            .iter()
            .map(|r| r.text.clone())
            .collect();
        assert_eq!(texts, vec!["fresh start".to_string()]);
    }

    #[test]
    fn spacer_row_appears_only_between_different_kinds() {
        let t = Transcript::new();
        t.push("first reply", Scope::Assistant);
        t.push("second reply", Scope::Assistant);
        t.tool_started("bash", "ls");
        t.tool_finished("bash", true, "ok", "ok");
        t.push("plain tool row", Scope::Tool);
        t.push("back to reply", Scope::Assistant);
        let snap = t.snapshot(60, 30);
        let texts: Vec<&str> = snap.rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "  first reply",
                "  second reply",
                "",
                format!("✓ 1 command · 0.0s  (click or {} expand)", tools_key_label()).as_str(),
                "plain tool row",
                "",
                "  back to reply",
            ],
            "one blank row only where the kind changes"
        );
    }

    #[test]
    fn no_double_spacer_when_a_blank_row_already_separates() {
        let t = Transcript::new();
        t.push("reply", Scope::Assistant);
        t.push("", Scope::Assistant);
        t.push("tool output", Scope::Tool);
        let snap = t.snapshot(40, 30);
        let texts: Vec<&str> = snap.rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, vec!["  reply", "", "tool output"]);
    }

    #[test]
    fn tool_call_is_yellow_while_running_then_green_or_red() {
        let t = Transcript::new();
        t.tool_started("bash", "cargo test");
        let snap = t.snapshot(80, 5);
        let row = snap.rows.last().unwrap();
        assert!(row.running, "running call paints yellow");
        assert_eq!(row.text, "→ bash  cargo test", "a running call shows its full command");
        assert_eq!(row.scope, Scope::Tool);
        assert!(Scope::Tool.sgr().contains("32"), "done tool is green");
        t.tool_finished("bash", true, "ok", "ok");
        let snap = t.snapshot(80, 5);
        assert_eq!(snap.rows.len(), 1, "the running row is updated in place");
        let row = snap.rows.last().unwrap();
        assert!(!row.running);
        assert_eq!(row.text, format!("✓ 1 command · 0.0s  (click or {} expand)", tools_key_label()));
        assert_eq!(row.scope, Scope::Tool);
        t.tool_started("read_file", "a.png");
        t.tool_finished("read_file", false, "denied", "denied");
        let snap = t.snapshot(80, 5);
        assert_eq!(snap.rows.len(), 1, "consecutive calls fold into one row");
        let row = snap.rows.last().unwrap();
        assert_eq!(row.scope, Scope::ToolFail);
        assert!(Scope::ToolFail.sgr().contains("31"));
        assert_eq!(row.text, format!("✗ 1 command, 1 read · 1 failed · 0.0s  (click or {} expand)", tools_key_label()));
    }

    #[test]
    fn clicking_a_tool_row_is_the_toggle_target() {
        let t = Transcript::new();
        t.push("reply", Scope::Assistant);
        t.tool_started("bash", "ls");
        t.tool_finished("bash", true, "ok", "ok");
        let rows = t.snapshot(60, 10).rows;
        let tool_at = rows.iter().position(|r| r.scope == Scope::Tool).unwrap();
        assert!(tool_row_toggle(&rows, tool_at), "the summary row toggles");
        assert!(!tool_row_toggle(&rows, 0), "reply rows are not a toggle target");
        assert!(!tool_row_toggle(&rows, rows.len() + 5), "below the content: nothing");
        // Expanded: the call header and its output lines all toggle back.
        t.toggle_tools_expanded();
        let rows = t.snapshot(60, 10).rows;
        let out_at = rows.iter().position(|r| r.output).unwrap();
        assert!(tool_row_toggle(&rows, out_at));
    }

    #[test]
    fn a_running_command_shows_in_full_then_folds_back_when_done() {
        let t = Transcript::new();
        let long = "cd ~/Project/aswap && go test ./... 2>&1 | tail -20";
        t.tool_started("bash", long);
        let rows = t.snapshot(60, 10).rows;
        let head = rows.iter().rev().find(|r| !r.continuation).unwrap();
        assert!(head.text.starts_with("→ bash  cd ~/Project/aswap"), "{head:?}");
        let joined: String = rows.iter().map(|r| r.text.clone()).collect::<Vec<_>>().concat();
        assert!(joined.contains("| tail -20"), "the whole command wraps, never clips: {rows:?}");
        t.tool_finished("bash", true, "ok", "ok");
        let rows = t.snapshot(60, 10).rows;
        assert_eq!(
            rows.last().unwrap().text,
            format!("✓ 1 command · 0.0s  (click or {} expand)", tools_key_label()),
            "done: folded back to the green summary"
        );
    }

    #[test]
    fn expanded_tools_show_command_and_output_lines() {
        let t = Transcript::new();
        t.push("reply", Scope::Assistant);
        t.tool_started("bash", "git status");
        t.tool_finished("bash", true, "M a.rs M b.rs", "M a.rs\nM b.rs\n");
        t.tool_started("edit_file", "src/a.rs");
        t.tool_finished("edit_file", false, "not found", "not found");
        assert!(t.toggle_tools_expanded());
        let snap = t.snapshot(80, 20);
        let rows: Vec<(&str, bool, bool)> =
            snap.rows.iter().map(|r| (r.text.as_str(), r.continuation, r.output)).collect();
        assert_eq!(
            rows,
            vec![
                ("  reply", false, false),
                ("", true, false),
                ("✓ bash  git status · 0.0s", false, false),
                ("  M a.rs", true, true),
                ("  M b.rs", true, true),
                ("✗ edit_file  src/a.rs · 0.0s", false, false),
                ("  not found", true, true),
            ]
        );
        assert_eq!(snap.rows[5].scope, Scope::ToolFail);
        assert!(!t.toggle_tools_expanded());
        assert_eq!(t.snapshot(80, 20).rows.len(), 3, "collapsed again");
    }

    #[test]
    fn expanded_output_is_capped() {
        let t = Transcript::new();
        let long: String = (0..100).map(|i| format!("line {i}\n")).collect();
        t.tool_started("bash", "seq 100");
        t.tool_finished("bash", true, "", &long);
        t.toggle_tools_expanded();
        let snap = t.snapshot(60, 200);
        assert_eq!(snap.rows.len(), 1 + TOOL_OUTPUT_LINES + 1);
        assert_eq!(snap.rows.last().unwrap().text, "  … 60 more lines");
    }

    #[test]
    fn tool_detail_picks_the_useful_argument() {
        use serde_json::json;
        assert_eq!(crate::agent::tool_detail("bash", &json!({"command": "git  status\n-s"})), "git status -s");
        assert_eq!(crate::agent::tool_detail("read_file", &json!({"path": "src/a.rs"})), "src/a.rs");
        assert_eq!(crate::agent::tool_detail("mcp_x", &json!({"q": 1})), "{\"q\":1}");
        assert_eq!(crate::agent::tool_detail("mcp_x", &json!({})), "");
    }

    #[test]
    fn streamed_text_is_typed_out_word_by_word_and_keeps_order() {
        let t = Transcript::new();
        t.stream_text("alpha beta gamma delta epsilon\n");
        assert!(t.has_pending());
        t.advance();
        let first: Vec<String> = t.snapshot(80, 5).rows.iter().map(|r| r.text.clone()).collect();
        assert_eq!(first, vec!["  alpha ".to_string()], "one word per frame on a short backlog");
        // A tool row flushes the rest first, so the reply stays above it.
        t.tool_started("bash", "ls");
        assert!(!t.has_pending());
        let rows: Vec<String> = t.snapshot(80, 5).rows.iter().map(|r| r.text.clone()).collect();
        assert_eq!(rows[0], "  alpha beta gamma delta epsilon");
        assert_eq!(rows.last().unwrap(), "→ bash  ls");
    }

    #[test]
    fn markdown_tables_render_as_aligned_grids() {
        let t = Transcript::new();
        for l in [
            "Hasil:",
            "| Arah request | Parameter |",
            "|---|---:|",
            "| OpenAI → OpenAI | **ikut** |",
            "| Anthropic → OpenAI | `hilang` |",
            "",
            "after",
        ] {
            t.push(l, Scope::Assistant);
        }
        let texts: Vec<String> = t.snapshot(60, 20).rows.iter().map(|r| r.text.clone()).collect();
        let grid: Vec<&String> = texts.iter().filter(|r| r.trim_start().starts_with(['┌', '│', '├', '└'])).collect();
        assert_eq!(grid.len(), 6, "{texts:?}");
        assert!(grid.iter().all(|r| display_width(r) == display_width(grid[0])), "aligned: {texts:?}");
        assert!(grid[1].contains("│ Arah request       │"), "{texts:?}");
        assert!(grid[3].contains("│      ikut │"), "right-aligned, markers stripped: {texts:?}");
        assert!(!texts.iter().any(|r| r.contains("---")), "{texts:?}");
        // Too narrow: columns shrink and clip instead of wrapping the grid.
        let narrow: Vec<String> = t.snapshot(24, 20).rows.iter().map(|r| r.text.clone()).collect();
        let g: Vec<&String> = narrow.iter().filter(|r| r.trim_start().starts_with(['┌', '│'])).collect();
        assert!(g.iter().all(|r| display_width(r) <= 24), "{narrow:?}");
        assert!(narrow.iter().any(|r| r.contains('…')), "{narrow:?}");
    }

    #[test]
    fn prompt_band_is_padded_on_all_sides() {
        let t = Transcript::new();
        t.push("ok nice", Scope::User);
        t.push("reply", Scope::Assistant);
        let rows = t.snapshot(40, 10).rows;
        let view: Vec<(&str, Scope)> = rows.iter().map(|r| (r.text.as_str(), r.scope)).collect();
        assert_eq!(view[0], ("", Scope::User), "band row above: {view:?}");
        assert_eq!(view[1], ("  ok nice", Scope::User), "left padding: {view:?}");
        assert_eq!(view[2], ("", Scope::User), "band row below: {view:?}");
        assert_eq!(view[3].0, "", "spacer before the reply: {view:?}");
        assert_eq!(view[4].0, "  reply");
    }

    #[test]
    fn headings_cycle_through_the_palette_stably() {
        assert_eq!(heading_sgr("Selesai"), heading_sgr("Selesai"), "same title, same colour");
        let colors: std::collections::HashSet<&str> = [
            "Selesai", "Changes", "Root cause", "Next steps", "Details", "Summary", "Why",
        ]
        .iter()
        .map(|h| heading_sgr(h))
        .collect();
        assert!(colors.len() >= 4, "distinct titles get distinct colours: {colors:?}");
        assert!(colors.iter().all(|c| c.starts_with("1;")), "headings stay bold: {colors:?}");
    }

    #[test]
    fn reply_markdown_headings_and_bullets_are_tidied() {
        let t = Transcript::new();
        t.push_text("## Selesai\n- fixed the CSP\n  * nested\n---\n");
        let snap = t.snapshot(80, 10);
        let texts: Vec<&str> = snap.rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts[0], "  Selesai");
        assert!(snap.rows[0].heading);
        assert_eq!(texts[1], "    • fixed the CSP");
        assert_eq!(texts[2], "      • nested");
        assert!(texts[3].starts_with("  ───"));
        // Tool output is left untouched.
        t.push("- raw", Scope::Tool);
        assert_eq!(t.snapshot(80, 10).rows.last().unwrap().text, "- raw");
    }

    #[test]
    fn points_after_a_label_colon_are_listed_indented_and_labels_coloured() {
        let t = Transcript::new();
        t.push_text(
            "Catatan kecil:\nfirst point here\nsecond point that is long enough to wrap\n\n**Push:** done to origin\n1. one\nsee https://x.io/a:b and 10:30\n",
        );
        let snap = t.snapshot(32, 20);
        let texts: Vec<&str> = snap.rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts[0], "  Catatan kecil:");
        assert_eq!(snap.rows[0].accent, Some((2, 14)), "label before the colon is accented");
        assert_eq!(texts[1], "    • first point here");
        assert_eq!(texts[2].trim_end(), "    • second point that is long");
        assert_eq!(texts[3], "      enough to wrap", "wrapped row hangs under the item text");
        assert_eq!(texts[4], "", "blank line ends the implied list");
        assert_eq!(texts[5], "  Push: done to origin", "bold markers around the label are dropped");
        assert_eq!(snap.rows[5].accent, Some((2, 5)));
        assert_eq!(texts[6], "    1. one");
        assert!(texts[7].starts_with("  see https"), "{texts:?}");
        assert_eq!(snap.rows[7].accent, None, "a colon in a URL/time is not a label");
    }

    #[test]
    fn transcript_splits_code_blocks_into_own_scope() {
        let t = Transcript::new();
        t.push_text_scoped("before\n```\nlet x = 1;\n```\nafter\n", Scope::Assistant);
        let snap = t.snapshot(40, 10);
        let scopes: Vec<Scope> = snap.rows.iter().map(|r| r.scope).collect();
        assert!(scopes.contains(&Scope::Code), "{scopes:?}");
        assert!(scopes.contains(&Scope::Assistant), "{scopes:?}");
        let texts: Vec<&str> = snap.rows.iter().map(|r| r.text.as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("let x = 1;")), "{texts:?}");
    }

    #[test]
    fn transcript_wraps_long_lines_before_scrolling() {
        let t = Transcript::new();
        t.push("x".repeat(100), Scope::Assistant);
        let snap = t.snapshot(20, 10);
        assert_eq!(snap.rows.len(), 6, "2 indent + 100 cells / 20 per row");
    }

    #[test]
    fn input_editing_moves_cursor_and_backspaces() {
        let mut s = InputState::default();
        for ch in "abc".chars() {
            s.insert(ch);
        }
        s.left();
        s.insert('X');
        assert_eq!(s.buf, "abXc");
        s.backspace();
        assert_eq!(s.buf, "abc", "backspace removes the X before the cursor");
        s.insert('X');
        s.left();
        s.left();
        s.kill_to_start();
        assert_eq!(s.buf, "bXc");
        assert_eq!(s.cursor, 0);
    }

    #[test]
    fn matching_commands_filters_by_prefix_and_substring() {
        assert_eq!(matching_commands("").len(), 0);
        assert_eq!(matching_commands("hello").len(), 0);
        let all = matching_commands("/");
        assert_eq!(all.len(), SLASH_COMMANDS.len());
        let im = matching_commands("/im");
        assert_eq!(im.len(), 1);
        assert_eq!(im[0].name, "image");
        let m = matching_commands("/m");
        let names: Vec<&str> = m.iter().map(|c| c.name).collect();
        assert!(names.contains(&"menu"), "{names:?}");
        assert!(names.contains(&"model"), "{names:?}");
        assert!(names.contains(&"mcp"), "{names:?}");
        assert!(!names.contains(&"stats"), "{names:?}");
    }

    #[test]
    fn matching_commands_closes_after_space() {
        assert!(matching_commands("/image ").is_empty());
        assert!(matching_commands("/image /tmp/a.png").is_empty());
        assert!(matching_commands("/help").len() == 1);
    }

    #[test]
    fn permissions_command_is_the_primary_and_permission_is_an_alias() {
        let p = matching_commands("/permissions");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].name, "permissions");
        assert_eq!(p[0].args, "[plan|ask|yolo]");
        // `/permission` still completes, but the registry lists one primary entry.
        // `/permission` is no longer registered, but it still completes to the
        // plural command because it is a prefix of "permissions".
        let legacy = matching_commands("/permission");
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].name, "permissions");
        assert_eq!(SLASH_COMMANDS.iter().filter(|c| c.name == "permissions").count(), 1);
    }

    #[test]
    fn completion_moves_and_wraps() {
        let mut c = Completion::default();
        c.refresh("/m");
        assert!(c.is_open());
        assert_eq!(c.selected, 0);
        c.move_by(1);
        assert_eq!(c.selected, 1);
        c.move_by(-1);
        assert_eq!(c.selected, 0);
        c.move_by(-1);
        assert_eq!(c.selected, c.items.len() - 1, "wraps to the last item");
        c.move_by(1);
        assert_eq!(c.selected, 0, "wraps back to the first item");
    }

    #[test]
    fn completion_keeps_selection_window_in_view() {
        let mut c = Completion::default();
        c.refresh("/");
        assert_eq!(c.items.len(), SLASH_COMMANDS.len());
        for _ in 0..(SLASH_COMMANDS.len() + 2) {
            c.move_by(1);
        }
        let visible = c.visible();
        assert!(visible.len() <= POPUP_ROWS, "popup shows at most {POPUP_ROWS} rows");
        assert!(
            visible.iter().any(|(cmd, sel)| *sel && cmd.name == c.items[c.selected].name),
            "selected row is visible"
        );
        assert!(c.offset + POPUP_ROWS >= c.selected + 1);
    }

    #[test]
    fn completion_refresh_resets_when_list_changes() {
        let mut c = Completion::default();
        c.refresh("/");
        c.move_by(3);
        c.refresh("/im");
        assert_eq!(c.selected, 0);
        assert_eq!(c.items.len(), 1);
    }

    #[test]
    fn completion_closed_when_no_match() {
        let mut c = Completion::default();
        c.refresh("/zzz");
        assert!(!c.is_open());
        assert!(c.current().is_none());
    }

    #[test]
    fn completion_prefers_an_exact_command_name() {
        // `/model` must select model, not models that also contain "model".
        let items = matching_commands("/model");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "model");
    }

    #[test]
    fn completion_actions_never_carry_placeholder_arguments() {
        let model = SLASH_COMMANDS.iter().find(|c| c.name == "model").unwrap();
        assert_eq!(model.command(), "/model", "Enter runs the bare command");
        assert_eq!(model.fill(), "/model ", "Tab leaves room for the real argument");
        let quit = SLASH_COMMANDS.iter().find(|c| c.name == "quit").unwrap();
        assert_eq!(quit.command(), "/quit");
        assert_eq!(quit.fill(), "/quit");
    }

    #[test]
    fn strip_ansi_removes_escape_sequences() {
        assert_eq!(strip_ansi("\x1b[7mhello\x1b[0m"), "hello");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn frame_layout_reserves_popup_rows() {
        let (box_h, lines) = frame_layout_with_popup(80, 24, None, 8);
        assert!(box_h + 8 + 2 <= 24, "box={box_h}");
        assert!(lines.is_empty());
    }

    #[test]
    fn frame_layout_reserves_picker_rows() {
        // The list picker must fit above the input line together with the log
        // box, otherwise it is painted past the bottom of the screen.
        for rows in 10..40usize {
            for items in [1usize, 3, 6, 40, 178] {
                let picker_h = match list_picker_rows_for(rows, items) {
                    0 => 0,
                    n => n + 3,
                };
                let (box_h, _) = frame_layout_with_popup(80, rows, None, picker_h);
                assert!(
                    box_h + picker_h + 2 <= rows,
                    "rows={rows} items={items} box={box_h} picker={picker_h}"
                );
            }
        }
    }

    #[test]
    fn picker_rows_shrink_on_short_terminals() {
        // Never more than LIST_POPUP_ROWS, never negative, and always room for
        // the status/input plus a 2-row log box.
        assert_eq!(list_picker_rows_for(10, 40), 3);
        assert_eq!(list_picker_rows_for(24, 40), LIST_POPUP_ROWS);
        assert_eq!(list_picker_rows_for(24, 2), 2);
        assert_eq!(list_picker_rows_for(5, 40), 0);
        // `draw` never works below 10 rows, and there the picker always gets
        // at least one item row.
        for rows in 10..60usize {
            let n = list_picker_rows_for(rows, 40);
            assert!(n <= LIST_POPUP_ROWS);
            assert!(n >= 1, "rows={rows} n={n}");
            let picker_h = n + 3;
            let (box_h, _) = frame_layout_with_popup(80, rows, None, picker_h);
            assert!(box_h + picker_h + 2 <= rows, "rows={rows}");
        }
        assert_eq!(list_picker_rows_for(5, 40), 0);
    }

    #[test]
    fn picker_visible_in_keeps_highlight_in_view() {
        let items: Vec<String> = (0..20).map(|i| format!("item {i}")).collect();
        let mut p = Picker::new(items);
        p.selected = 19;
        let shown = p.visible_in(3);
        assert_eq!(shown.len(), 3);
        assert!(shown.iter().any(|(_, sel)| *sel), "highlight must be visible");
        assert!(p.visible_in(0).is_empty());
    }

    #[test]
    fn input_rows_wrap_and_track_the_cursor() {
        let mut s = InputState::default();
        s.insert_str("abcdef\r\nxy");
        assert_eq!(s.buf, "abcdef\nxy");
        let (rows, r, c) = input_rows(&s, 4);
        assert_eq!(rows, vec!["abcd", "ef", "xy"]);
        assert_eq!((r, c), (2, 2), "cursor after the last character");
        s.cursor = 4; // before 'e'
        let (_, r, c) = input_rows(&s, 4);
        assert_eq!((r, c), (1, 0));
        s.cursor = 6; // on the newline, end of "ef"
        let (_, r, c) = input_rows(&s, 4);
        assert_eq!((r, c), (1, 2));
        let (rows, r, c) = input_rows(&InputState::default(), 4);
        assert_eq!((rows, r, c), (vec![String::new()], 0, 0));
    }

    #[test]
    fn input_window_keeps_cursor_row_visible() {
        assert_eq!(input_window_start(3, 2, 8), 0);
        assert_eq!(input_window_start(20, 0, 8), 0);
        assert_eq!(input_window_start(20, 15, 8), 8);
        assert_eq!(input_window_start(20, 19, 8), 12);
    }

    #[test]
    fn input_moves_between_lines_keeping_the_column() {
        let mut s = InputState::default();
        s.insert_str("hello\nab\nworld");
        assert!(!s.down(), "already on the last line");
        assert!(s.up());
        assert_eq!(&s.buf[s.cursor..], "\nworld", "column clamped to the short line");
        assert!(s.up());
        assert_eq!(&s.buf[s.cursor..], "llo\nab\nworld", "column 2 kept on the long line");
        assert!(!s.up(), "first line");
        s.line_start();
        assert_eq!(s.cursor, 0);
        s.line_end();
        assert_eq!(s.cursor, 5);
        assert!(s.down());
        assert_eq!(s.cursor, 8, "end of \"ab\"");
        s.cursor = 0;
        s.delete();
        assert_eq!(s.buf, "ello\nab\nworld");
    }

    #[test]
    fn frame_layout_keeps_input_on_last_row() {
        // log box(box_h) + approval(lines+2) + status(1) + input(1)
        for rows in 10..40usize {
            for question in [None, Some("one"), Some("tool: bash\nreason: rm -rf")] {
                let (box_h, lines) = frame_layout(80, rows, question);
                let approval_h = if question.is_some() { lines.len() + 2 } else { 0 };
                assert!(
                    box_h + approval_h + 2 <= rows,
                    "rows={rows} box={box_h} approval={approval_h}"
                );
                if question.is_some() {
                    assert!(box_h >= 2, "log box keeps its borders when rows={rows}");
                }
            }
        }
    }

    #[test]
    fn frame_layout_truncates_long_questions_before_input() {
        let long = (0..40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let (box_h, lines) = frame_layout(40, 12, Some(&long));
        assert!(lines.len() <= 6, "question clipped to fit a 12-row terminal");
        assert!(box_h + lines.len() + 2 + 2 <= 12);
    }

    #[test]
    fn word_jumps_and_word_deletes_follow_macos_text_fields() {
        let mut i = InputState { buf: "fix the  parser now".into(), cursor: 0 };
        let alt = KeyModifiers::ALT;
        i.cursor = i.buf.len();
        assert!(i.edit_key(KeyCode::Left, alt));
        assert_eq!(&i.buf[i.cursor..], "now");
        assert!(i.edit_key(KeyCode::Left, alt));
        assert_eq!(&i.buf[i.cursor..], "parser now", "skips the double space");
        assert!(i.edit_key(KeyCode::Char('b'), alt), "Meta-b encoding works too");
        assert_eq!(&i.buf[i.cursor..], "the  parser now");
        assert!(i.edit_key(KeyCode::Right, alt));
        assert_eq!(&i.buf[..i.cursor], "fix the");
        assert!(i.edit_key(KeyCode::Char('f'), alt));
        assert_eq!(&i.buf[..i.cursor], "fix the  parser");
        // Option+Backspace drops one word, Ctrl+K the rest of the line.
        assert!(i.edit_key(KeyCode::Backspace, alt));
        assert_eq!((i.buf.as_str(), &i.buf[..i.cursor]), ("fix the   now", "fix the  "));
        assert!(i.edit_key(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(i.buf, "fix the  ");
        assert!(i.edit_key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(i.buf, "fix ");
        // Ctrl+U resets the whole box, every line, wherever the cursor is.
        let mut j = InputState { buf: "one\ntwo three".into(), cursor: 2 };
        assert!(j.edit_key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!((j.buf.as_str(), j.cursor), ("", 0));
        assert!(!j.edit_key(KeyCode::Char('x'), KeyModifiers::NONE), "plain keys are not edits");
        assert!(!j.edit_key(KeyCode::Left, KeyModifiers::NONE));
    }

    #[test]
    fn input_padding_only_on_tall_terminals() {
        assert_eq!(input_pad_rows(40), 1);
        assert_eq!(input_pad_rows(23), 0, "short terminals keep every row for the log");
    }

    #[test]
    fn input_hint_changes_while_a_turn_runs() {
        assert!(input_hint(false).starts_with("Ask anything…"));
        assert!(input_hint(true).contains("ctrl+s"));
    }

    #[test]
    fn panel_width_shrinks_then_hides() {
        assert_eq!(panel_width(40), 0, "narrow terminal hides the panel");
        assert_eq!(panel_width(60), 24);
        assert_eq!(panel_width(79), 24);
        assert_eq!(panel_width(80), 30, "wide terminal gets the wider panel");
        assert_eq!(panel_width(106), 42, "room for opencode's 42-cell sidebar");
    }

    #[test]
    fn sidebar_lists_mcp_servers_with_their_state() {
        let status = Status {
            session: "cli:x".into(),
            dir: "/tmp".into(),
            mcp: vec![
                McpLine { name: "filesystem".into(), state: McpState::Connected },
                McpLine { name: "a-very-long-server-name".into(), state: McpState::Down },
                McpLine { name: "off".into(), state: McpState::Disabled },
            ],
            ..Status::default()
        };
        let lines = sidebar_lines(&status, 24, 40, false, true);
        let at = lines.iter().position(|l| l == "mcp").expect("mcp label");
        assert!(at < lines.iter().position(|l| l == "permission").unwrap());
        assert!(lines[at + 1].starts_with(" ● filesystem") && lines[at + 1].ends_with("connected"), "{lines:?}");
        assert!(lines[at + 2].ends_with("disconnected"), "long name clipped, state kept: {lines:?}");
        assert!(lines[at + 2].contains('…'));
        assert!(lines[at + 3].ends_with("disabled"));
        // Only the server rows: no timestamp of the last health check.
        assert_eq!(lines[at + 4], "");
        assert!(!lines.iter().any(|l| l.contains("checked")), "no check time shown: {lines:?}");
        assert!(lines.iter().all(|l| display_width(l) <= 24));
    }

    #[test]
    fn sidebar_shows_placeholder_without_mcp_servers() {
        let lines = sidebar_lines(&Status::default(), 24, 40, false, true);
        let at = lines.iter().position(|l| l == "mcp").expect("mcp label");
        assert_eq!(lines[at + 1], " <no mcp connection>");
        assert!(lines.iter().all(|l| display_width(l) <= 24));
    }

    #[test]
    fn set_mcp_bumps_status_rev_only_on_change() {
        let t = Transcript::new();
        let rows = vec![McpLine { name: "fs".into(), state: McpState::Checking }];
        t.set_mcp(rows.clone());
        let r = t.status_rev();
        t.set_mcp(rows);
        assert_eq!(t.status_rev(), r, "same rows: no repaint");
        t.set_mcp(vec![McpLine { name: "fs".into(), state: McpState::Connected }]);
        assert!(t.status_rev() > r);
        assert_eq!(t.status().mcp[0].state, McpState::Connected);
    }

    #[test]
    fn sidebar_lines_show_session_folder_and_the_permission() {
        let status = Status {
            session: "cli:knowledgebase".into(),
            dir: "/Users/bill/Project".into(),
            mode: "yolo".into(),
            ..Status::default()
        };
        let lines = sidebar_lines(&status, 24, 30, false, true);
        assert!(lines.iter().any(|l| l == "session"), "session label: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("knowledgebase")), "session value: {lines:?}");
        assert!(lines.iter().any(|l| l == "folder"), "folder label: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("/Users/bill")), "folder value: {lines:?}");
        let at = lines.iter().position(|l| l == "permission").expect("permission label");
        assert_eq!(lines[at + 1], " yolo", "current permission: {lines:?}");
        // Key hints are pinned to the bottom of the panel.
        assert_eq!(lines.len(), 30, "padded to the panel height: {lines:?}");
        let keys = lines.iter().position(|l| l == "keys").expect("keys label");
        assert_eq!(keys, 30 - 12, "keys block ends on the last row: {lines:?}");
        assert!(lines[keys + 1].starts_with(" shift+tab") && lines[keys + 1].ends_with("permission"), "{lines:?}");
        assert!(lines[28].ends_with("interrupt"), "{lines:?}");
        assert!(lines[29].starts_with(" ctrl+p") && lines[29].ends_with("hide keys"), "{lines:?}");
        // Hidden (the default): one Ctrl+P hint row instead of the block.
        let hidden = sidebar_lines(&status, 24, 30, false, false);
        assert!(!hidden.iter().any(|l| l == "keys" || l.ends_with("interrupt")), "{hidden:?}");
        assert!(hidden[29].starts_with(" ctrl+p") && hidden[29].ends_with("show keys"), "{hidden:?}");
        let t = Transcript::new();
        assert!(!t.keys_shown(), "hidden by default");
        assert!(t.toggle_keys() && !t.toggle_keys());
        assert!(keys_key_hit(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert!(lines.iter().any(|l| l.ends_with("queue")), "enter queues: {lines:?}");
        assert!(lines.iter().any(|l| l.ends_with("steer now")), "ctrl+s steers: {lines:?}");
        assert!(lines.iter().any(|l| l.ends_with("expand tools")));
        assert!(sidebar_lines(&status, 24, 30, true, true).iter().any(|l| l.ends_with("collapse tools")));
        assert!(lines.iter().all(|l| display_width(l) <= 24));
        // Too short for content + hints: the hints are dropped, content kept.
        let short = sidebar_lines(&status, 24, at + 3, false, true);
        assert!(!short.iter().any(|l| l == "keys"), "{short:?}");
        // The command list was replaced by the permission label.
        assert!(!lines.iter().any(|l| l.contains("/help")));
        assert!(!lines.iter().any(|l| l == "context" || l == "mode"));
    }

    #[test]
    fn mode_colours_are_yellow_blue_red_and_cycle_with_shift_tab() {
        assert_eq!(mode_sgr("plan"), "1;33");
        assert_eq!(mode_sgr("ask"), "1;34");
        assert_eq!(mode_sgr("yolo"), "1;31");
        let t = Transcript::new();
        t.set_status("m", "p", "plan");
        assert_eq!(t.cycle_mode(), PermissionMode::Permission);
        assert_eq!(t.status().mode, "ask");
        assert_eq!(t.cycle_mode(), PermissionMode::FullAccess);
        assert_eq!(t.cycle_mode(), PermissionMode::Plan, "wraps around");
        // The picker only asks for the first switch: stale requests are overwritten.
        let mut seen = Vec::new();
        while let Some(m) = t.take_mode_request() {
            seen.push(m);
        }
        assert_eq!(seen, vec![PermissionMode::Plan]);
        assert!(t.take_mode_request().is_none());
    }

    #[test]
    fn footer_shows_cache_share_and_token_speed() {
        let status = Status {
            cache_pct: Some(82.4),
            tok_per_sec: Some(41.2),
            ..Status::default()
        };
        let lines = footer(&status, 120);
        assert!(lines[0].contains("cache 82%"), "{lines:?}");
        assert!(lines[0].contains("41 tok/s"), "{lines:?}");
        assert_eq!(turn_stats(&Status::default()), "", "nothing before the first turn");
        assert!(!footer(&Status::default(), 120)[0].contains("cache"));
    }

    #[test]
    fn footer_hides_stale_stats_and_shows_calculating_while_a_prompt_runs() {
        let status = Status { cache_pct: Some(82.4), tok_per_sec: Some(41.2), ..Status::default() };
        let lines = footer_lines_with(&status, 120, Some("⠙"));
        assert!(lines[0].contains("⠙ calculating…"), "{lines:?}");
        let calc = lines[0].find("calculating…").unwrap();
        let hint = lines[0].find(ESC_INTERRUPT_HINT).expect("interrupt hint next to calculating");
        assert!(hint > calc, "hint sits beside calculating: {lines:?}");
        assert!(lines[0].contains("esc 2x to interrupt"), "{lines:?}");
        assert!(!lines[0].contains("cache 82%"), "old prompt's numbers hidden: {lines:?}");
        assert!(!lines[0].contains("tok/s"), "{lines:?}");

        let t = Transcript::new();
        t.set_turn_stats(50.0, 10.0);
        t.clear_turn_stats();
        assert_eq!(turn_stats(&t.status()), "", "cleared for the next prompt");
    }

    #[test]
    fn footer_keeps_the_esc_hint_whole_on_a_narrow_terminal() {
        let status = Status {
            model: "claude-opus-5-5".into(),
            provider: "openai_compat".into(),
            context_used: 40_000,
            context_max: 128_000,
            ..Status::default()
        };
        let lines = footer_lines_with(&status, 80, Some("⠙"));
        assert!(lines[0].contains("⠙ calculating… · esc 2x to interrupt"), "{lines:?}");
        assert!(lines[0].ends_with("claude-opus-5-5 (openai_compat)"), "{lines:?}");
        assert!(display_width(&lines[0]) <= 80, "{lines:?}");
    }

    #[test]
    fn first_escape_interrupts_and_a_second_while_running_force_stops() {
        assert_eq!(interrupt_action(false), InterruptAction::Interrupt);
        assert_eq!(interrupt_action(true), InterruptAction::ForceStop);
    }

    fn footer(status: &Status, width: usize) -> Vec<String> {
        footer_lines(status, width)
    }

    #[test]
    fn footer_lines_show_model_permission_and_context() {
        let status = Status {
            model: "gpt-4o".into(),
            provider: "openai_compat".into(),
            mode: "yolo".into(),
            context_used: 40_000,
            context_max: 128_000,
            ..Status::default()
        };
        let lines = footer(&status, 120);
        assert_eq!(lines.len(), 1, "footer is one row: {lines:?}");
        // Row 1 carries the context meter, model + provider on the right.
        assert!(lines[0].starts_with('█') || lines[0].starts_with('░'), "meter first: {lines:?}");
        assert!(lines[0].contains('█') || lines[0].contains('░'), "context bar: {lines:?}");
        assert!(lines[0].contains("31%"), "context percentage: {lines:?}");
        assert!(lines[0].contains("gpt-4o"), "model on the right: {lines:?}");
        assert!(lines[0].contains("openai_compat"), "provider on the right: {lines:?}");
    }

    #[test]
    fn footer_lines_right_align_the_model_with_permission_and_context() {
        let status = Status {
            model: "gpt-4o".into(),
            provider: "openai_compat".into(),
            mode: "ask".into(),
            context_used: 40_000,
            context_max: 128_000,
            ..Status::default()
        };
        let lines = footer(&status, 100);
        let left = format!("{} {}", context_bar(&status), context_detail(&status));
        let right = format!("{} ({})", status.model, status.provider);
        assert!(lines[0].starts_with(&left), "left group: {:?}", lines[0]);
        assert!(lines[0].ends_with(&right), "right group: {:?}", lines[0]);
        // Right-aligned: the model ends exactly on the frame's inner width.
        assert_eq!(display_width(&lines[0]), 100);
    }

    #[test]
    fn footer_lines_keep_both_groups_on_one_row_at_minimum_width() {
        let status = Status {
            model: "gpt-4o".into(),
            provider: "anthropic".into(),
            mode: "ask".into(),
            context_used: 40_000,
            context_max: 128_000,
            ..Status::default()
        };
        let lines = footer(&status, 40);
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].is_empty(), "{lines:?}");
        assert!(lines[0].contains("gpt-4o"), "model still shown narrow: {lines:?}");
        assert!(display_width(&lines[0]) <= 40, "fits the frame: {:?}", lines[0]);
    }

    #[test]
    fn footer_is_one_row_without_key_hints_or_permission() {
        let status = Status { model: "gpt-4o".into(), provider: "openai".into(), mode: "yolo".into(), ..Status::default() };
        let lines = footer_lines(&status, 140);
        assert_eq!(lines.len(), FOOTER_ROWS, "{lines:?}");
        for l in &lines {
            assert!(!l.contains("Shift+Tab") && !l.contains("PgUp"), "hints live in the panel: {l:?}");
            assert!(!l.contains(" yolo") && !l.contains(" plan") && !l.contains(" ask"), "{l:?}");
        }
    }

    #[test]
    fn thinking_row_survives_a_full_box() {
        // A full log box: the placeholder and its blank margins must not push
        // the live row off the bottom, where the renderer would clip it.
        let t = Transcript::new();
        for i in 0..20 {
            t.push(format!("line {i}"), Scope::Assistant);
        }
        t.set_busy(true);
        let height = 6;
        let rows = t.snapshot(40, height).rows;
        assert!(rows.len() <= height, "never more rows than the box: {}", rows.len());
        assert!(
            rows.iter().any(|r| r.live && r.text.ends_with("Thinking…")),
            "the live thinking row stays visible: {rows:?}"
        );
    }

    #[test]
    fn running_tool_counter_survives_when_its_label_row_scrolls_away() {
        // A long command wraps past a full box: the labelled row (spinner +
        // counter) is trimmed off the top, but the loading status must
        // reappear on a visible row of the same tool group.
        let t = Transcript::new();
        for i in 0..20 {
            t.push(format!("line {i}"), Scope::Assistant);
        }
        t.set_busy(true);
        t.tool_started("bash", &"very long command ".repeat(30));
        let height = 4;
        let rows = t.snapshot(40, height).rows;
        assert!(rows.len() <= height, "never overflow the box");
        assert!(
            rows.iter().any(|r| r.elapsed.is_some()),
            "the counter stays visible: {rows:?}"
        );
    }

    #[test]
    fn tab_title_shows_session_and_a_spinner_while_busy() {
        assert_eq!(tab_title_for("hx chat · Fix the parser"), "⌬ HX | Fix the parser", "no spinner in the tab");
        assert_eq!(tab_title_for("hx chat · "), "⌬ HX", "no title yet");
        assert_eq!(tab_title_for("something else"), "⌬ HX | something else");
        assert_eq!(tab_title_for("hx chat · a\u{7}b\n"), "⌬ HX | a b", "control chars cannot steer the terminal");
    }

    #[test]
    fn thinking_word_changes_every_three_seconds_and_elapsed_formats() {
        assert_eq!(thinking_word(Duration::from_secs(0)), "Thinking");
        assert_eq!(thinking_word(Duration::from_millis(2900)), "Thinking");
        assert_eq!(thinking_word(Duration::from_secs(3)), "Pondering");
        assert_eq!(thinking_word(Duration::from_secs(7)), "Reasoning");
        assert_eq!(thinking_word(Duration::from_secs(3 * 12)), "Thinking", "cycles");
        assert_eq!(fmt_elapsed(Duration::from_secs(7)), "7s");
        assert_eq!(fmt_elapsed(Duration::from_secs(65)), "1m 05s");
        assert_eq!(fmt_elapsed(Duration::from_secs(3720)), "1h 02m");
    }

    #[test]
    fn spinner_marks_the_step_in_progress_in_the_label_column() {
        let t = Transcript::new();
        t.push("hi", Scope::User);
        t.set_busy(true);
        // Waiting for the model: a placeholder row carries the spinner, with a
        // blank row of margin above and below it.
        let rows = t.snapshot(60, 10).rows;
        let live = rows.iter().find(|r| r.live).unwrap();
        assert!(live.text == "Thinking…", "{rows:?}");
        assert!(live.elapsed.is_some(), "the waiting row counts its time");
        assert!(!rows[0].live, "the user row keeps its label");
        let i = rows.iter().position(|r| r.live).unwrap();
        assert!(rows[i - 1].text.trim().is_empty(), "blank margin above the live step");
        assert!(rows[i + 1].text.trim().is_empty(), "blank margin below the live step");
        // A running tool takes over; no placeholder.
        t.tool_started("bash", "ls");
        let rows = t.snapshot(60, 10).rows;
        assert_eq!(rows.iter().filter(|r| r.live).count(), 1, "{rows:?}");
        assert!(rows.last().unwrap().running && rows.last().unwrap().live);
        assert!(rows.last().unwrap().elapsed.is_some(), "a running tool counts its time");
        // Done: the tool row gets its label back, the next step spins again.
        t.tool_finished("bash", true, "ok", "ok");
        let rows = t.snapshot(60, 10).rows;
        assert!(!rows.iter().any(|r| r.live && r.scope == Scope::Tool), "{rows:?}");
        assert_eq!(rows.iter().find(|r| r.live).unwrap().text, "Thinking…");
        // Streaming a reply: the status row and its counter stay below it.
        t.stream_text("hello wor");
        t.flush_stream();
        let rows = t.snapshot(60, 10).rows;
        assert!(rows.iter().any(|r| r.text.starts_with("  hello") && !r.live), "{rows:?}");
        let live: Vec<_> = rows.iter().filter(|r| r.live).collect();
        assert_eq!(live.len(), 1, "{rows:?}");
        assert!(live[0].text == "Thinking…" && live[0].elapsed.is_some(), "{rows:?}");
        // Idle: nothing spins.
        t.finish_partial();
        t.set_busy(false);
        assert!(!t.snapshot(60, 10).rows.iter().any(|r| r.live));
    }

    #[test]
    fn footer_lines_show_the_context_meter() {
        let status = Status {
            model: "gpt-4o".into(),
            provider: "openai_compat".into(),
            mode: "ask".into(),
            context_used: 53_800,
            context_max: 128_000,
            ..Status::default()
        };
        let lines = footer(&status, 120);
        assert!(lines[0].contains("42%"), "percentage of the window: {lines:?}");
        assert!(lines[0].contains("53.8k / 128k"), "used / max in the footer: {lines:?}");
        assert!(
            lines[0].contains('█') && lines[0].contains('░'),
            "bar shows fill and remainder: {:?}",
            lines[0]
        );
    }

    #[test]
    fn context_meter_hides_the_percentage_when_no_window_is_known() {
        let status = Status { context_used: 8_200, context_max: 0, ..Default::default() };
        assert_eq!(status.context_pct(), None);
        assert_eq!(context_detail(&status), "8.2k tokens");
        let lines = footer(&status, 100);
        assert!(lines[0].contains("8.2k tokens"), "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains('%')), "no fake percentage: {lines:?}");
    }

    #[test]
    fn input_frame_reserves_rows_for_its_own_borders() {
        // With the input boxed, its two border rows must come out of what is
        // left for the input itself, never off the bottom of the screen.
        // Reserved: log box minimum 2 + gap 1 + input frame 2 +
        // footer 1 = 6 rows before any input interior, plus the two padding
        // rows on a tall terminal.
        assert_eq!(input_max_rows(100), 92);
        assert_eq!(input_max_rows(12), 6);
        assert_eq!(input_max_rows(6), 1, "never zero, never negative");
    }

    #[test]
    fn context_pct_clamps_to_one_hundred() {
        let status = Status { context_used: 300_000, context_max: 128_000, ..Default::default() };
        assert_eq!(status.context_pct(), Some(100), "over the window still reads 100%");
        assert_eq!(context_detail(&status), "100% · 300k / 128k");
    }

    #[test]
    fn compact_tokens_formats_thousands_and_millions() {
        assert_eq!(compact_tokens(0), "0");
        assert_eq!(compact_tokens(999), "999");
        assert_eq!(compact_tokens(8_000), "8k");
        assert_eq!(compact_tokens(53_800), "53.8k");
        assert_eq!(compact_tokens(128_000), "128k");
        assert_eq!(compact_tokens(1_200_000), "1.2M");
        assert_eq!(compact_tokens(2_000_000), "2M");
        for n in [1_000usize, 12_345, 999_999, 1_000_001] {
            let s = compact_tokens(n);
            assert!(display_width(&s) <= 6, "{n} -> {s:?} must fit a narrow panel");
        }
    }

    #[test]
    fn set_context_tracks_used_and_max() {
        let t = Transcript::new();
        t.set_status("gpt-4o", "openai_compat", "ask");
        assert_eq!(t.status().context_max, 0, "no window known yet");
        t.set_context(4_000, 80_000);
        assert_eq!(t.status().context_used, 4_000);
        assert_eq!(t.status().context_max, 80_000);
        // A later model/permission change must not wipe the meter.
        t.set_status("o3", "openai_compat", "yolo");
        assert_eq!(t.status().context_max, 80_000, "set_status leaves the meter alone");
        assert_eq!(t.status().model, "o3");
    }

    #[test]
    fn queue_is_fifo_and_reports_what_waits() {
        let t = Transcript::new();
        assert_eq!(t.queued_count(), 0);
        assert!(t.take_next_queued().is_none());
        t.push_queued("first".into());
        t.push_queued("second".into());
        t.push_queued("third".into());
        assert_eq!(t.queued_count(), 3);
        assert_eq!(t.queued_list(), vec!["first", "second", "third"]);
        // The REPL pops one at a time, oldest first.
        assert_eq!(t.take_next_queued().as_deref(), Some("first"));
        assert_eq!(t.queued_count(), 2);
        // `/queue drop` removes the one that would run last.
        assert_eq!(t.drop_last_queued().as_deref(), Some("third"));
        assert_eq!(t.clear_queue(), 1);
        assert_eq!(t.queued_count(), 0);
        assert_eq!(t.clear_queue(), 0, "clearing an empty queue says so");
    }

    #[test]
    fn transcript_clear_drops_the_queue_too() {
        let t = Transcript::new();
        t.push_queued("doomed".into());
        t.note_steer("also doomed");
        t.clear();
        assert_eq!(t.queued_count(), 0, "a clean screen starts with no queue");
        assert_eq!(t.steer_pending(), 0);
    }

    #[test]
    fn pending_strip_lists_queued_and_steer_lines() {
        assert_eq!(pending_strip(0, 0, "", 60), "", "nothing waiting: no strip row");
        let one = pending_strip(2, 0, "", 60);
        assert!(one.contains("2 queued"), "{one}");
        let both = pending_strip(1, 2, "use sqlite", 60);
        assert!(both.contains("1 queued"), "{both}");
        assert!(both.contains("2 to steer"), "{both}");
        assert!(both.contains("use sqlite"), "{both}");
        let narrow = pending_strip(9, 9, "a quite long steering instruction indeed", 20);
        assert!(display_width(&narrow) <= 20, "strip clips to the box: {narrow}");
    }

    #[test]
    fn note_steer_tracks_the_mailbox_until_the_agent_reads_it() {
        let t = Transcript::new();
        t.note_steer("focus on the parser");
        assert_eq!(t.steer_pending(), 1);
        assert_eq!(t.status().steer_preview, "focus on the parser");
        t.clear_steer_pending();
        assert_eq!(t.steer_pending(), 0);
        assert_eq!(t.status().steer_preview, "");
    }

    #[test]
    fn busy_submit_routes_enter_to_the_queue_and_ctrl_s_to_steer() {
        assert_eq!(busy_submission("  ", false), None, "an empty line submits nothing");
        assert_eq!(
            busy_submission("  add tests \n", false),
            Some(BusyAction::Queue("add tests".into()))
        );
        assert_eq!(
            busy_submission("use sqlite", true),
            Some(BusyAction::Steer("use sqlite".into()))
        );
    }

    #[test]
    fn queued_scope_has_its_own_gutter_label_and_colour() {
        assert_eq!(Scope::Queued.label(), "queue");
        assert_eq!(Scope::Queued.gutter(), "\u{231b}");
        assert_eq!(Scope::Queued.sgr(), "1;35");
    }

    #[test]
    fn sidebar_lines_clip_to_width_and_height() {
        let status = Status {
            session: "cli:some-very-long-session-name".into(),
            dir: "/Users/bill/Project/hx/src".into(),
            model: "some-very-long-model-id-that-wraps".into(),
            provider: "openai_compat".into(),
            mode: "ask".into(),
            context_used: 1_200_000,
            context_max: 2_000_000,
            ..Status::default()
        };
        let lines = sidebar_lines(&status, 10, 5, false, true);
        assert!(lines.len() <= 5, "panel clipped to the requested height");
        for l in &lines {
            assert!(display_width(l) <= 10, "panel row {l:?} fits the interior width");
        }
    }
}


#[cfg(test)]
mod elapsed_tests {
    use super::*;

    #[test]
    fn sub_second_elapsed_is_not_masked_as_zero() {
        // A green "0s" row right after a long "Thinking…" count reads as a
        // broken timer; sub-second runs must show decimals instead.
        assert_eq!(fmt_elapsed(std::time::Duration::from_millis(400)), "0.4s");
        assert_eq!(fmt_elapsed(std::time::Duration::ZERO), "0.0s");
        assert_eq!(fmt_elapsed(std::time::Duration::from_millis(1500)), "1s");
        assert_eq!(fmt_elapsed(std::time::Duration::from_secs(26)), "26s");
        assert_eq!(fmt_elapsed(std::time::Duration::from_secs(65)), "1m 05s");
    }

    #[test]
    fn folded_tool_rows_keep_their_real_duration() {
        let t = Transcript::new();
        t.set_busy(true);
        t.push("ok", Scope::User);
        t.tool_started("bash", "cmd1");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        t.tool_finished("bash", true, "A", "A");
        t.stream_text("Checking…\n");
        t.advance();
        t.tool_started("bash", "cmd2");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        t.tool_finished("bash", true, "B", "B");
        t.set_busy(false);
        let rows = t.snapshot(80, 30).rows;
        let folds: Vec<String> = rows
            .iter()
            .filter(|r| r.text.contains("command"))
            .map(|r| r.text.clone())
            .collect();
        assert_eq!(folds.len(), 2, "interleaved text splits the run: {folds:?}");
        for f in &folds {
            assert!(f.contains("1s"), "fold lost its duration: {f}");
        }
    }

    #[test]
    fn monokai_remaps_resets_dim_and_ansi_colours() {
        let got = String::from_utf8(monokai_frame(b"a\x1b[0mb\x1b[2mc\x1b[1;31md\x1b[48;2;1;2;3me\x1b[2K")).unwrap();
        assert!(got.starts_with("\x1b[0;38;2;248;248;242;48;2;39;40;34m"), "{got:?}");
        assert!(got.contains("a\x1b[0;38;2;248;248;242;48;2;39;40;34mb"), "reset keeps the theme bg: {got:?}");
        assert!(got.contains("\x1b[38;2;117;113;94mc"), "dim is the muted colour: {got:?}");
        assert!(got.contains("\x1b[1;38;2;249;38;114md"), "red is Monokai pink-red: {got:?}");
        assert!(got.contains("\x1b[48;2;1;2;3me"), "truecolour passes through: {got:?}");
        assert!(got.ends_with("\x1b[2K"), "non-SGR sequences are untouched: {got:?}");
    }
}
