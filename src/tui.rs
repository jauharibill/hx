//! Minimal full-screen terminal UI for `hx chat`: state and input.
//!
//! [`Transcript`] is the log the agent writes to, with its own scroll offset
//! (mouse wheel, PgUp/PgDn, End) so long output never relies on the terminal's
//! scrollback. [`Live`] owns the terminal: it reads keys, runs a turn while the
//! prompt stays editable, and asks for approvals. What the screen looks like
//! lives in `frame.rs`. The input is a small multi-line editor: ←/→/↑/↓,
//! Home/End, Ctrl-A/E, Delete, Shift/Alt+Enter or Ctrl-J for a line break, and
//! bracketed paste.
//!
//! Built on crossterm only — no ratatui, no extra runtime.

use crate::diff::{DiffRow, FileDiff};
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

const TICK: Duration = Duration::from_millis(90);
/// Frame interval while streamed text is being typed out.
const TYPE_TICK: Duration = Duration::from_millis(30);
/// Frames a tool call's command may take to type out (~6 s at [`TYPE_TICK`]):
/// an ordinary command reads one character a frame, and a very long one
/// speeds up instead of keeping the turn waiting.
const TOOL_TYPE_FRAMES: usize = 200;
/// Rows of the slash-command popup that are visible at once.
const POPUP_ROWS: usize = crate::frame::LIST_ROWS;
/// Rows a list picker (`/skills`, `/mcp`, models, sessions) may use — the
/// completion popup stays at `POPUP_ROWS`, but a real list should fill more of
/// a tall terminal before it starts scrolling.
const LIST_POPUP_ROWS: usize = 16;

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

/// Blank rows inside the input box above and below the text, so the prompt
/// breathes. Dropped on short terminals (see [`input_pad_rows`]).
const INPUT_PAD_ROWS: usize = 1;

/// How long the keyboard must rest before a letter answers an approval.
const ANSWER_PAUSE: Duration = Duration::from_millis(600);

/// Padding rows actually used on a `rows`-tall terminal: none below 24 rows,
/// where every line goes to the log.
pub fn input_pad_rows(rows: usize) -> usize {
    if rows >= 24 { INPUT_PAD_ROWS } else { 0 }
}

/// One slash command, shown in `/help` and in the completion popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashCommand {
    /// Which [`SLASH_GROUPS`] column it sits in.
    pub group: &'static str,
    pub name: &'static str,
    pub args: &'static str,
    pub desc: &'static str,
    /// Whether messaging channels offer it too.
    pub remote: Remote,
}

/// Availability of a [`SlashCommand`] in messaging channels (Telegram).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remote {
    /// Prompt only: needs the terminal, or is not safe to run from a chat.
    No,
    /// Offered with the same description.
    Same,
    /// Offered with less than the prompt does, so described differently.
    As(&'static str),
}

impl SlashCommand {
    /// Description shown in a messaging channel, None when not offered there.
    pub fn remote_desc(&self) -> Option<&'static str> {
        match self.remote {
            Remote::No => None,
            Remote::Same => Some(self.desc),
            Remote::As(desc) => Some(desc),
        }
    }

    /// The command as typed, e.g. `/image <path>`.
    pub fn signature(&self) -> String {
        if self.args.is_empty() {
            format!("/{}", self.name)
        } else {
            format!("/{} {}", self.name, self.args)
        }
    }

    /// The command with no placeholder arguments: `/models`. Used when the user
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

/// Column headings of the command menu, in order.
pub const SLASH_GROUPS: [&str; 5] = ["Model", "Session", "This turn", "Context", "Helix"];

/// Every command the chat prompt understands. Single source of truth for the
/// popup, `/help`, and tests.
pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand { group: "Model", name: "models", args: "[name]", desc: "pick a model, or switch by preset or model id", remote: Remote::Same },
    SlashCommand { group: "Model", name: "connect", args: "", desc: "connect a provider: key, base URL, model", remote: Remote::No },
    SlashCommand { group: "Model", name: "providers", args: "", desc: "switch, inspect or delete a provider", remote: Remote::No },
    SlashCommand { group: "Model", name: "reasoning", args: "[off|low|medium|high|max|default]", desc: "set how long the model thinks in this session", remote: Remote::Same },
    SlashCommand { group: "Session", name: "sessions", args: "", desc: "list sessions and resume one", remote: Remote::Same },
    SlashCommand { group: "Session", name: "session", args: "[name|rename <new>|delete [name]]", desc: "show, switch, rename or delete a session", remote: Remote::Same },
    SlashCommand { group: "Session", name: "new", args: "[name]", desc: "start a new session", remote: Remote::Same },
    SlashCommand { group: "Session", name: "title", args: "[auto|clear|<text>]", desc: "show or set the session title", remote: Remote::Same },
    SlashCommand { group: "Session", name: "history", args: "[n|all]", desc: "show the stored history of this session", remote: Remote::Same },
    SlashCommand { group: "Session", name: "clear", args: "", desc: "clear this session's history and the log", remote: Remote::Same },
    SlashCommand { group: "This turn", name: "queue", args: "[show|clear|drop]", desc: "messages waiting behind the running turn", remote: Remote::No },
    SlashCommand { group: "This turn", name: "steer", args: "<text>", desc: "add an instruction to the turn that is running", remote: Remote::No },
    SlashCommand { group: "This turn", name: "image", args: "<path>", desc: "attach an image to the next message", remote: Remote::No },
    SlashCommand { group: "This turn", name: "skills", args: "", desc: "pick a skill and start a turn with it", remote: Remote::Same },
    SlashCommand { group: "Context", name: "compact", args: "", desc: "summarise older messages now to free up context", remote: Remote::Same },
    SlashCommand { group: "Context", name: "autocompact", args: "[on|off]", desc: "show or switch automatic summarising", remote: Remote::No },
    SlashCommand { group: "Context", name: "memory", args: "[note]", desc: "show the memory files, or add a note", remote: Remote::As("show the memory files") },
    SlashCommand { group: "Context", name: "stats", args: "", desc: "token usage of this session", remote: Remote::Same },
    SlashCommand { group: "Context", name: "status", args: "", desc: "session, provider, base URL and model", remote: Remote::Same },
    SlashCommand { group: "Helix", name: "permissions", args: "[plan|ask|yolo]", desc: "show or switch the permission", remote: Remote::No },
    SlashCommand { group: "Helix", name: "mouse", args: "[on|off]", desc: "mouse capture: wheel scroll vs. selecting text (F2)", remote: Remote::No },
    SlashCommand { group: "Helix", name: "mcp", args: "", desc: "MCP servers: state, error, tools", remote: Remote::Same },
    SlashCommand { group: "Helix", name: "reload", args: "", desc: "reload config, skills, memory files and MCP servers", remote: Remote::No },
    SlashCommand { group: "Helix", name: "update", args: "[check]", desc: "check for and install the latest hx", remote: Remote::No },
    SlashCommand { group: "Helix", name: "menu", args: "", desc: "open the menu: model, stats, update and more", remote: Remote::No },
    SlashCommand { group: "Helix", name: "help", args: "", desc: "list every command", remote: Remote::Same },
    SlashCommand { group: "Helix", name: "quit", args: "", desc: "leave the chat", remote: Remote::No },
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
    // A complete command name wins outright: typing `/session` must not highlight
    // (and run) `/sessions` just because it also contains "session".
    if let Some(exact) = SLASH_COMMANDS.iter().find(|c| c.name == needle) {
        return vec![exact];
    }
    SLASH_COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(&needle) || c.name.contains(&needle))
        .collect()
}


/// Visual scope of a transcript entry. Drives colour and label so the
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
    /// System notes: banner, notices, warnings.
    System,
    /// Failures.
    Error,
    /// A tool call that failed.
    ToolFail,
    /// The end-of-turn marker (model, time, speed).
    Done,
}

impl Scope {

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
        }
    }

}

/// An entry in the transcript: body text plus its scope.
#[derive(Clone, Debug, PartialEq)]
pub struct LogLine {
    pub text: String,
    pub scope: Scope,
    /// True when this row continues the previous one.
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
    /// What a file write changed; shown under the call.
    pub diff: Option<DiffView>,
    /// When the call started / finished, for the elapsed counter.
    pub started: Instant,
    pub ended: Option<Instant>,
    /// Characters of `detail` the typing animation has revealed so far
    /// (`detail.chars().count()` means the whole command is shown).
    pub revealed: usize,
}

/// A diff with its screen rows. A finished diff never changes, so it is laid
/// out once per width instead of on every repaint of a streaming reply.
#[derive(Clone, Debug, PartialEq)]
pub struct DiffView {
    diff: FileDiff,
    /// `(width, expanded)` that `rows` and `left` were made for.
    made_for: Option<(usize, bool)>,
    rows: Vec<Arc<DiffRow>>,
    /// Lines that did not fit.
    left: usize,
}

impl DiffView {
    fn new(diff: FileDiff) -> Self {
        DiffView { diff, made_for: None, rows: Vec::new(), left: 0 }
    }

    fn lay_out(&mut self, width: usize, expanded: bool) {
        if self.made_for != Some((width, expanded)) {
            let (rows, left) = self.diff.rows(width, if expanded { DIFF_ROWS_EXPANDED } else { DIFF_ROWS });
            self.rows = rows.into_iter().map(Arc::new).collect();
            self.left = left;
            self.made_for = Some((width, expanded));
        }
    }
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
    /// A tool call still in flight.
    pub running: bool,
    /// A markdown heading in the reply: painted bold.
    pub heading: bool,
    /// `text` with its styles.
    pub spans: Vec<Span>,
    /// A line of a tool's output in the expanded view.
    pub output: bool,
    /// Set on rows of the tool table; `text` then only repeats the cells.
    pub tool: Option<ToolCells>,
    /// Set on rows of a diff; `text` then only repeats it.
    pub diff: Option<Arc<DiffRow>>,
}

impl Row {
    fn plain(text: String, scope: Scope) -> Row {
        Row { spans: vec![Span::Plain(text.clone())], text, scope, running: false, heading: false, output: false, tool: None, diff: None }
    }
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

/// Live facts around the log: provider/model and permission,
/// plus how full the context window is (tokens used vs the model's limit).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Status {
    pub model: String,
    pub provider: String,
    pub mode: String,
    /// Working directory the chat was started in (shown in the header).
    pub dir: String,
    /// Session title shown in the header (the current store key).
    pub session: String,
    /// Tokens the next request would carry (history estimate).
    pub context_used: usize,
    /// The model's context window in tokens (0 = unknown).
    pub context_max: usize,
    /// Configured MCP servers and their last health check.
    pub mcp: Vec<McpLine>,
    /// Tokens at which older messages get summarised (0 = never).
    pub compact_at: usize,
    /// Another session worth resuming, for the start screen: `(key, title)`.
    pub recent: Option<(String, String)>,
    /// One-line preview of the newest Ctrl+S instruction ("" while none waits).
    pub steer_preview: String,
}

/// One MCP server and its state.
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

/// `12345` → `12k`, `1200000` → `1.2M`.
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
    /// Facts shown around the log.
    status: Status,
    /// Bumped when a background writer (the MCP health loop) changes
    /// `status`, so an idle prompt knows to repaint.
    status_rev: u64,
    /// Tool calls shown with their command and output (Ctrl-O) instead of
    /// folded into one summary row.
    tools_expanded: bool,
    /// The key list is open (Ctrl+P); hidden by default.
    keys_shown: bool,
    /// Start of the current step (waiting for the model, or a tool call),
    /// for the elapsed counter on the live row.
    step_since: Option<Instant>,
    /// Start of the turn, for the working row.
    turn_since: Option<Instant>,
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
                diff: None,
                started: Instant::now(),
                ended: None,
                // The command types out from nothing: the tick loop reveals it.
                revealed: 0,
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
    pub fn tool_finished(&self, name: &str, ok: bool, preview: &str, output: &str, diff: Option<FileDiff>) {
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
                t.diff = diff.map(DiffView::new);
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
            diff: diff.map(DiffView::new),
            started: Instant::now(),
            ended: Some(Instant::now()),
            revealed: 0,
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

    /// Show or hide the key list (Ctrl+P).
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

    /// True while any tool call's command is still typing out.
    pub fn has_pending_tools(&self) -> bool {
        self.inner.lock().unwrap().lines.iter().any(|l| l.tool.as_ref().is_some_and(|c| c.revealed < c.detail.chars().count()))
    }

    /// Reveal the next characters of every tool command still typing out, so
    /// a run reads as it happens. Returns true if any row changed, so the
    /// tick that called this knows to repaint.
    pub fn advance_tools(&self) -> bool {
        let mut g = self.inner.lock().unwrap();
        let mut changed = false;
        for line in g.lines.iter_mut() {
            let Some(c) = line.tool.as_mut() else { continue };
            let total = c.detail.chars().count();
            if c.revealed >= total {
                continue;
            }
            // An ordinary command types one character a frame; a very long
            // one speeds up so it never outlasts [`TOOL_TYPE_FRAMES`].
            let step = total.div_ceil(TOOL_TYPE_FRAMES).max(1);
            c.revealed = (c.revealed + step).min(total);
            changed = true;
        }
        if changed {
            g.rev += 1;
        }
        changed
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
    /// offset go with them; the status is kept, since the model,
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
        g.turn_since = busy.then(Instant::now);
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

    /// Update the facts (model + provider + permission) without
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

    /// Update the working directory and session title shown in the header.
    pub fn set_location(&self, dir: &str, session: &str) {
        let mut g = self.inner.lock().unwrap();
        g.status.dir = dir.into();
        g.status.session = session.into();
    }

    /// Update the context meter: tokens the next request would carry and the
    /// window they have to fit in (0 = unknown, so no percentage is shown).
    pub fn set_context(&self, used: usize, max: usize, compact_at: usize) {
        let mut g = self.inner.lock().unwrap();
        g.status.context_used = used;
        g.status.context_max = max;
        g.status.compact_at = compact_at;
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

    /// Replace the MCP rows (from the health loop). Only the
    /// server states are shown — no timestamp of the last check.
    pub fn set_mcp(&self, rows: Vec<McpLine>) {
        let mut g = self.inner.lock().unwrap();
        if g.status.mcp != rows {
            g.status.mcp = rows;
            g.status_rev += 1;
        }
    }

    /// Changes whenever a background writer updated the status.
    pub fn status_rev(&self) -> u64 {
        self.inner.lock().unwrap().status_rev
    }

    /// Current facts.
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
            let expanded = g.tools_expanded;
            for d in g.lines.iter_mut().filter_map(|l| l.tool.as_mut()?.diff.as_mut()) {
                d.lay_out(width, expanded);
            }
            let mut entries = tool_entries(&g.lines, g.tools_expanded, width);
            if !g.partial.is_empty() {
                let mut e = Entry::plain(g.partial.clone(), g.partial_scope.unwrap_or(Scope::Assistant));
                e.live = true;
                entries.push(e);
            }
            let entries = render_tables(entries, width);
            let mut prev_kind: Option<Scope> = None;
            for Entry { text, scope, continuation, running, output, tool, diff, .. } in entries {
                let text = text.as_str();
                // One blank row between runs of different kinds (hx vs tool)
                // and before every prompt, never between same-kind neighbours.
                // Tool/ToolFail are one kind, and Code belongs to the reply
                // that produced it.
                if !continuation {
                    let kind = match scope {
                        Scope::ToolFail => Scope::Tool,
                        Scope::Code => Scope::Assistant,
                        s => s,
                    };
                    let apart = prev_kind.is_some_and(|prev| prev != kind || kind == Scope::User);
                    if apart && rows.last().is_some_and(|r| r.scope == Scope::User || !r.text.trim().is_empty()) {
                        rows.push(Row::plain(String::new(), Scope::System));
                    }
                    prev_kind = Some(kind);
                }
                if tool.is_some() || diff.is_some() {
                    rows.push(Row { running, tool, diff, ..Row::plain(text.to_string(), scope) });
                    continue;
                }
                let p = pretty_reply_line(text, scope, width, &mut in_list);
                let grid = p.text.starts_with(['┌', '│', '├', '└']);
                // Code, tables and tool output keep every space they came
                // with; what you typed stays as you typed it.
                let rich = !(grid || output || matches!(scope, Scope::Code | Scope::User));
                let parts: Vec<Vec<Span>> = if rich {
                    let mut styled: Vec<(char, Look)> = Vec::new();
                    for s in parse_spans(&sanitize_for_box(&p.text)) {
                        let look = match s {
                            Span::Plain(_) => Look::Plain,
                            Span::Bold(_) => Look::Bold,
                            Span::Code(_) => Look::Code,
                        };
                        styled.extend(s.text().chars().map(|c| (c, look)));
                    }
                    if let Some((start, len)) = p.accent {
                        styled.iter_mut().skip(start).take(len).for_each(|c| c.1 = Look::Bold);
                    }
                    wrap_styled(&styled, width, p.hang).iter().map(|r| join_looks(r)).collect()
                } else {
                    let rows = if scope == Scope::User { wrap_words(&p.text, width, 0) } else { wrap_line(&p.text, width) };
                    rows.into_iter().map(|r| vec![Span::Plain(r)]).collect()
                };
                for spans in parts {
                    rows.push(Row {
                        running,
                        heading: p.heading,
                        output,
                        spans: spans.clone(),
                        ..Row::plain(spans_plain(&spans), scope)
                    });
                }
            }
            let rows = pad_prompts(rows);
            g.cache = Some((width, g.rev, rows));
        }
        let total = g.cache.as_ref().unwrap().2.len();
        g.content_rows = total;
        g.scroll = g.scroll.min(total.saturating_sub(height));
        let scroll = g.scroll;
        let end = total - scroll;
        let rows = g.cache.as_ref().unwrap().2[end.saturating_sub(height)..end].to_vec();
        Snapshot { rows, scroll }
    }

    /// Nothing said yet: the chat shows its start screen.
    pub fn is_empty(&self) -> bool {
        let g = self.inner.lock().unwrap();
        g.lines.is_empty() && g.partial.is_empty() && g.pending.is_empty()
    }

    pub fn has_tools(&self) -> bool {
        self.inner.lock().unwrap().lines.iter().any(|l| l.tool.is_some())
    }

    /// What the turn is doing, and how long it has been running.
    pub fn working_now(&self) -> (String, String) {
        let g = self.inner.lock().unwrap();
        let step = g.step_since.map(|t| t.elapsed()).unwrap_or_default();
        let turn = g.turn_since.map(|t| t.elapsed()).unwrap_or_default();
        let running = g.lines.iter().rev().take(20).filter_map(|l| l.tool.as_ref()).find(|c| c.ok.is_none());
        let word = match running {
            Some(c) => {
                let file = c.detail.rsplit('/').next().unwrap_or("");
                match c.name.as_str() {
                    "bash" => "Running a command".to_string(),
                    "read_file" => format!("Reading {file}"),
                    "write_file" => format!("Writing {file}"),
                    "edit_file" => format!("Editing {file}"),
                    "web_fetch" => "Fetching a page".to_string(),
                    "remember" => "Saving a note".to_string(),
                    _ => "Using a tool".to_string(),
                }
            }
            None => thinking_word(step).to_string(),
        };
        (word, if turn.as_secs() == 0 { String::new() } else { fmt_elapsed(turn) })
    }

    /// The session to offer on the start screen: `(key, title)`.
    pub fn set_recent(&self, recent: Option<(String, String)>) {
        let mut g = self.inner.lock().unwrap();
        g.status.recent = recent;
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
pub fn fmt_elapsed(d: Duration) -> String {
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
    tool: Option<ToolCells>,
    diff: Option<Arc<DiffRow>>,
}

impl Entry {
    fn plain(text: String, scope: Scope) -> Self {
        Entry { text, scope, continuation: false, running: false, output: false, live: false, tool: None, diff: None }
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
                tool: None,
                diff: None,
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
        tool: e.tool.clone(),
        diff: e.diff.clone(),
    }
}

/// Output lines shown per call in the expanded view before a "… more" note.
const TOOL_OUTPUT_LINES: usize = 40;
/// Diff rows shown under a file write, folded and expanded.
const DIFF_ROWS: usize = 24;
const DIFF_ROWS_EXPANDED: usize = 400;

/// The key that folds/unfolds tool calls. Ctrl-O works everywhere; Cmd-O only
/// reaches the app in terminals speaking the kitty keyboard protocol (reported
/// as SUPER) — Terminal.app and iTerm2 keep Cmd-O for File → Open. Both are
/// accepted wherever a binding is checked; this only picks the hint shown.
pub fn tools_key_label() -> &'static str {
    let term = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let kitty = std::env::var_os("KITTY_WINDOW_ID").is_some();
    tools_key_label_for(cfg!(target_os = "macos"), &term, kitty)
}

fn tools_key_label_for(macos: bool, term_program: &str, kitty: bool) -> &'static str {
    let forwards_cmd = kitty || matches!(term_program.to_ascii_lowercase().as_str(), "wezterm" | "ghostty" | "kitty");
    if macos && forwards_cmd { "cmd+o" } else { "ctrl+o" }
}

#[cfg(test)]
mod tools_key_tests {
    use super::tools_key_label_for;

    #[test]
    fn label_follows_terminal() {
        assert_eq!(tools_key_label_for(true, "Apple_Terminal", false), "ctrl+o");
        assert_eq!(tools_key_label_for(true, "iTerm.app", false), "ctrl+o");
        assert_eq!(tools_key_label_for(true, "WezTerm", false), "cmd+o");
        assert_eq!(tools_key_label_for(true, "ghostty", false), "cmd+o");
        assert_eq!(tools_key_label_for(true, "", true), "cmd+o");
        assert_eq!(tools_key_label_for(false, "WezTerm", false), "ctrl+o");
    }
}

/// True for the expand/collapse key press (Ctrl-O or Cmd/Meta-O).
fn tools_key_hit(code: KeyCode, m: KeyModifiers) -> bool {
    code == KeyCode::Char('o')
        && m.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::META)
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

/// One blank band row above and below every prompt, so its text does not touch
/// the edge of the band.
fn pad_prompts(rows: Vec<Row>) -> Vec<Row> {
    let pad = || Row::plain(String::new(), Scope::User);
    let mut out: Vec<Row> = Vec::with_capacity(rows.len() + 8);
    let mut in_band = false;
    for r in rows {
        let user = r.scope == Scope::User;
        if user != in_band {
            out.push(pad());
        }
        in_band = user;
        out.push(r);
    }
    if in_band {
        out.push(pad());
    }
    out
}

/// Cells of the verb column in the tool table.
const TOOL_VERB: usize = 8;
/// Rows a finished run of tool calls takes in the log; older ones fold into
/// one row on top (Ctrl-O shows them all, with their output).
const TOOL_FOLD: usize = 5;

/// Column widths of the tool table. The gaps between them are two cells.
pub struct ToolColumns {
    pub verb: usize,
    pub target: usize,
    /// 0 on terminals too narrow for a result.
    pub result: usize,
    pub time: usize,
}

pub fn tool_columns(width: usize) -> ToolColumns {
    let (time, result) = (6, if width >= 50 { 12 } else { 0 });
    let right = 2 + time + if result > 0 { result + 2 } else { 0 };
    ToolColumns { verb: TOOL_VERB, target: width.saturating_sub(TOOL_VERB + right).max(8), result, time }
}

/// One row of the tool table.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCells {
    pub verb: String,
    pub target: String,
    pub result: String,
    pub time: String,
    /// Set while the call runs: the time column counts from here.
    pub started: Option<Instant>,
    /// The call changed something, as opposed to only looking.
    pub changes: bool,
}

fn tool_verb(c: &ToolCall) -> (String, String) {
    let verb = match c.name.as_str() {
        "bash" => "bash",
        "read_file" => "read",
        "write_file" => "write",
        "edit_file" => "edit",
        "web_fetch" => "fetch",
        "remember" => "note",
        other => {
            let name = other.strip_prefix("mcp__").unwrap_or(other).replace("__", " ");
            return ("mcp".into(), format!("{name}  {}", c.detail).trim_end().to_string());
        }
    };
    (verb.into(), c.detail.clone())
}

/// The result column: short facts only, the full output is one key away.
fn tool_result(c: &ToolCall) -> String {
    let Some(ok) = c.ok else { return "running".into() };
    let body = if c.output.is_empty() { c.preview.as_str() } else { c.output.as_str() };
    let lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
    if !ok {
        if body.starts_with("guardrail:") {
            return "denied".into();
        }
        return match lines.last().and_then(|l| l.trim().strip_prefix("(exit ")).and_then(|l| l.strip_suffix(')')) {
            Some(code) => format!("exit {code}"),
            None => "failed".into(),
        };
    }
    match c.name.as_str() {
        "write_file" | "edit_file" | "remember" => "done".into(),
        "bash" if body.trim() == "(exit 0)" => "done".into(),
        "bash" if lines.len() == 1 && display_width(lines[0].trim()) <= 12 => lines[0].trim().to_string(),
        // The log keeps a clipped copy, so a long result has no exact count.
        _ if c.output.len() >= 3900 => "long".into(),
        _ => crate::frame::plural(lines.len(), "line"),
    }
}

/// Turn the transcript into wrapper entries. Each tool call is one row of a
/// table; a run longer than [`TOOL_FOLD`] keeps its newest rows and every
/// file write, whose diff stays readable after the work moved on. Expanded,
/// every call is shown, followed by its output.
fn tool_entries(lines: &[LogLine], expanded: bool, width: usize) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = &lines[i];
        if l.tool.is_none() {
            out.push(Entry { continuation: l.continuation, running: l.running, ..Entry::plain(l.text.clone(), l.scope) });
            i += 1;
            continue;
        }
        let start = i;
        while i < lines.len() && lines[i].tool.is_some() {
            i += 1;
        }
        let calls: Vec<&ToolCall> = lines[start..i].iter().filter_map(|l| l.tool.as_ref()).collect();
        let hide = if expanded || calls.len() <= TOOL_FOLD { 0 } else { calls.len() - TOOL_FOLD + 1 };
        let (kept, folded): (Vec<&ToolCall>, Vec<&ToolCall>) = calls[..hide].iter().partition(|c| c.diff.is_some());
        if !folded.is_empty() {
            let failed = folded.iter().filter(|c| c.ok == Some(false)).count();
            let mut text = format!("{} earlier step{}", folded.len(), if folded.len() == 1 { "" } else { "s" });
            if failed > 0 {
                text.push_str(&format!(", {failed} failed"));
            }
            let cells = ToolCells {
                verb: String::new(),
                target: text.clone(),
                result: String::new(),
                time: String::new(),
                started: None,
                changes: false,
            };
            out.push(Entry { tool: Some(cells), ..Entry::plain(text, Scope::Tool) });
        }
        for c in kept.iter().chain(&calls[hide..]) {
            out.extend(tool_rows(c, expanded, width));
        }
    }
    out
}

fn tool_rows(c: &ToolCall, expanded: bool, width: usize) -> Vec<Entry> {
    let running = c.ok.is_none();
    let scope = if c.ok == Some(false) { Scope::ToolFail } else { Scope::Tool };
    let (verb, target_full) = tool_verb(c);
    // The typing animation: only what `revealed` has seen of the command.
    // A finished call keeps typing until the whole command has read out.
    let target = if c.revealed < target_full.chars().count() {
        target_full.chars().take(c.revealed).collect()
    } else {
        target_full
    };
    let cells = ToolCells {
        verb,
        target: target.clone(),
        result: tool_result(c),
        time: c.ended.map(|end| fmt_elapsed(end - c.started)).unwrap_or_default(),
        started: running.then_some(c.started),
        changes: matches!(c.name.as_str(), "write_file" | "edit_file" | "bash" | "remember") || c.name.starts_with("mcp__"),
    };
    // A running or expanded call shows its whole command, wrapped under itself.
    let parts =
        if running || expanded { wrap_words(&target, tool_columns(width).target, 0) } else { vec![sanitize_for_box(&target)] };
    let mut v = Vec::new();
    for (i, part) in parts.into_iter().enumerate() {
        let cells = if i == 0 {
            ToolCells { target: part, ..cells.clone() }
        } else {
            ToolCells { verb: String::new(), target: part, result: String::new(), time: String::new(), started: None, changes: false }
        };
        let text = [&cells.verb, &cells.target, &cells.result, &cells.time]
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("  ");
        v.push(Entry { continuation: i > 0, running, tool: Some(cells), ..Entry::plain(text, scope) });
    }
    if let Some(d) = &c.diff {
        let left = d.left;
        v.extend(d.rows.iter().map(|r| Entry { continuation: true, diff: Some(r.clone()), ..Entry::plain(r.text(), scope) }));
        if left > 0 {
            let key = if expanded { String::new() } else { format!("  ({} to show)", tools_key_label()) };
            let text = format!("   \u{2026} +{left} line{}{key}", if left == 1 { "" } else { "s" });
            v.push(Entry { continuation: true, output: true, ..Entry::plain(text, scope) });
        }
    } else if expanded && !running {
        let body = if c.output.is_empty() { c.preview.as_str() } else { c.output.as_str() };
        let body: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
        let pad = " ".repeat(TOOL_VERB);
        let mut shown: Vec<String> =
            body.iter().take(TOOL_OUTPUT_LINES).map(|l| format!("{pad}{}", l.replace('\t', "    "))).collect();
        if body.len() > TOOL_OUTPUT_LINES {
            shown.push(format!("{pad}{} more lines", body.len() - TOOL_OUTPUT_LINES));
        }
        v.extend(shown.into_iter().map(|t| Entry { continuation: true, output: true, ..Entry::plain(t, scope) }));
    }
    v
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    Plain,
    Bold,
    Code,
}

/// Wrap prose between words, with continuation rows indented by `hang` cells
/// so a list item lines up under its first word. A word longer than a row is
/// split; the spaces a row breaks at are dropped. It works on styled text, so
/// markdown markers take no room and a style can run across rows.
fn wrap_styled(text: &[(char, Look)], width: usize, hang: usize) -> Vec<Vec<(char, Look)>> {
    let width = width.max(8);
    let hang = if width <= hang + 8 { 0 } else { hang };
    let trim_end = |mut row: Vec<(char, Look)>| {
        while row.last().is_some_and(|(c, _)| *c == ' ') {
            row.pop();
        }
        row
    };
    let mut out = Vec::new();
    for raw in text.split(|(c, _)| *c == '\n') {
        let mut cur: Vec<(char, Look)> = Vec::new();
        let mut cells = 0;
        // Index in `cur` right after the last space, once there is a word
        // before it to break behind.
        let mut brk: Option<usize> = None;
        for &(ch, look) in raw {
            let w = ch.width().unwrap_or(1);
            if cells + w > width {
                if ch == ' ' {
                    // The space would only hang over the edge.
                    brk = Some(cur.len());
                    continue;
                }
                let rest = cur.split_off(brk.unwrap_or(cur.len()));
                out.push(trim_end(std::mem::take(&mut cur)));
                cur = vec![(' ', Look::Plain); hang];
                cur.extend(rest.into_iter().skip_while(|(c, _)| *c == ' '));
                cells = cur.iter().map(|(c, _)| c.width().unwrap_or(1)).sum();
                brk = None;
            }
            cur.push((ch, look));
            cells += w;
            if ch == ' ' && cur.iter().any(|(c, _)| *c != ' ') {
                brk = Some(cur.len());
            }
        }
        out.push(cur);
    }
    out
}

fn wrap_words(text: &str, width: usize, hang: usize) -> Vec<String> {
    let text: Vec<_> = sanitize_for_box(text).chars().map(|c| (c, Look::Plain)).collect();
    wrap_styled(&text, width, hang).into_iter().map(|row| row.into_iter().map(|(c, _)| c).collect()).collect()
}

/// Neighbouring characters of one look, joined.
fn join_looks(row: &[(char, Look)]) -> Vec<Span> {
    row.chunk_by(|a, b| a.1 == b.1)
        .map(|run| {
            let text = run.iter().map(|(c, _)| *c).collect();
            match run[0].1 {
                Look::Plain => Span::Plain(text),
                Look::Bold => Span::Bold(text),
                Look::Code => Span::Code(text),
            }
        })
        .collect()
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
pub fn sanitize_for_box(text: &str) -> String {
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

/// Rows available for the list picker in a terminal `rows` tall. The frame
/// keeps the status line and the input line (2 rows), plus the popup borders
/// and the search row: 1 status + 1 input + 2 box borders + 2 picker borders
/// + 1 search row = 7. With 178 skills to choose from, six rows would waste a
/// 40-row terminal, so the list picker gets the taller budget.
pub fn list_picker_rows_for(rows: usize, want: usize) -> usize {
    let cap = rows.saturating_sub(7).min(LIST_POPUP_ROWS);
    want.min(cap)
}

/// True for the mouse-capture toggle (F2).
fn mouse_key_hit(code: KeyCode, _m: KeyModifiers) -> bool {
    code == KeyCode::F(2)
}

/// `/mouse` argument: `None` = invalid, `Some(None)` = show status,
/// `Some(Some(on))` = switch to `on`.
pub fn parse_mouse_arg(arg: &str, current: bool) -> Option<Option<bool>> {
    match arg.trim().to_ascii_lowercase().as_str() {
        "" | "status" => Some(None),
        "on" | "true" | "yes" | "1" | "enable" => Some(Some(true)),
        "off" | "false" | "no" | "0" | "disable" => Some(Some(false)),
        "toggle" => Some(Some(!current)),
        _ => None,
    }
}

/// True for the key-hint toggle (Ctrl+P).
fn keys_key_hit(code: KeyCode, m: KeyModifiers) -> bool {
    code == KeyCode::Char('p') && m.contains(KeyModifiers::CONTROL)
}

/// What the busy input box does with a submitted line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusyAction {
    /// Plain Enter: run as its own turn after the current one.
    Queue(String),
    /// Ctrl+S: add to the running turn's history at its next round.
    Steer(String),
}

/// Read-only facts the busy input box needs to answer slash commands while a
/// turn runs, without touching the REPL (which is awaiting the turn).
#[derive(Clone, Debug, Default)]
pub struct BusyInfo {
    /// `(name, description, enabled)` for every discovered skill.
    pub skills: Vec<(String, String, bool)>,
    /// `(server, tool names)` for every MCP server the manager loaded.
    pub mcp_tools: Vec<(String, Vec<String>)>,
}

/// How a slash command typed into the busy box is handled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusySlash {
    /// Answered on the spot from read-only state.
    Instant { cmd: String, arg: String },
    /// Needs the REPL (a picker, a config or session change): runs after the turn.
    Deferred(String),
    /// Not a slash command: queue it as a prompt.
    NotSlash,
}

/// Commands the busy box can answer without waiting for the turn.
pub const BUSY_INSTANT: &[&str] = &["help", "h", "?", "skills", "mcp", "queue", "steer", "mouse"];

/// Classify a busy-box line. A pasted absolute path (`/Users/...`) has a `/`
/// in its name part and is not a command.
pub fn busy_slash(line: &str) -> BusySlash {
    let text = line.trim();
    let Some(rest) = text.strip_prefix('/') else { return BusySlash::NotSlash };
    let (cmd, arg) = rest
        .split_once(char::is_whitespace)
        .map(|(a, b)| (a, b.trim()))
        .unwrap_or((rest, ""));
    if cmd.is_empty() || cmd.contains('/') || cmd.contains('.') {
        return BusySlash::NotSlash;
    }
    let lc = cmd.to_ascii_lowercase();
    if BUSY_INSTANT.contains(&lc.as_str()) {
        BusySlash::Instant { cmd: lc, arg: arg.to_string() }
    } else {
        BusySlash::Deferred(text.to_string())
    }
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

/// The permission shown in the prompt; `plan` until one is set.
pub fn mode_label(status: &Status) -> &str {
    if status.mode.is_empty() { "plan" } else { &status.mode }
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

/// A styled span of text. Code is told apart by colour, not weight: a terminal
/// font without a bold face smears bold letters into each other.
#[derive(Clone, Debug, PartialEq)]
pub enum Span {
    Plain(String),
    Bold(String),
    Code(String),
}

impl Span {
    pub fn text(&self) -> &str {
        match self {
            Span::Plain(t) | Span::Bold(t) | Span::Code(t) => t,
        }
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
                    // `**`path`**` is code first.
                    spans.push(match inner.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
                        Some(code) if !code.is_empty() && !code.contains('`') => Span::Code(code.to_string()),
                        _ => Span::Bold(inner),
                    });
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
                    spans.push(Span::Code(inner));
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
            // `/s` should offer a command that starts with "s" first.
            let typed = input.trim_start_matches('/').to_ascii_lowercase();
            self.selected = items.iter().position(|c| c.name.starts_with(&typed)).unwrap_or(0);
            self.offset = 0;
            self.items = items;
            self.ensure_visible();
            return;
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

    /// Move to the nearest match in the next group of the menu, wrapping.
    pub fn move_group(&mut self, delta: isize) {
        let Some(cur) = self.current() else { return };
        let row_of = |c: &SlashCommand| SLASH_COMMANDS.iter().filter(|s| s.group == c.group).position(|s| s.name == c.name);
        let (n, here) = (SLASH_GROUPS.len() as isize, SLASH_GROUPS.iter().position(|g| *g == cur.group).unwrap_or(0));
        let row = row_of(cur).unwrap_or(0);
        for step in 1..n {
            let group = SLASH_GROUPS[(here as isize + delta * step).rem_euclid(n) as usize];
            let near = (0..self.items.len())
                .filter(|&i| self.items[i].group == group)
                .min_by_key(|&i| row_of(self.items[i]).unwrap_or(0).abs_diff(row));
            if let Some(i) = near {
                self.selected = i;
                self.ensure_visible();
                return;
            }
        }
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

/// Terminal mode guard: raw mode, alt screen, hidden cursor, and mouse
/// capture when switched on (off by default so the terminal's own text
/// selection works; F2 or `/mouse on` captures the wheel and clicks).
pub struct Screen {
    active: bool,
    mouse: bool,
}

impl Screen {
    pub fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let mut out = std::io::stdout();
        execute!(out, EnterAlternateScreen, EnableBracketedPaste, Hide)?;
        // Ask for unambiguous key codes so Shift+Enter differs from Enter
        // (kitty, WezTerm, Ghostty, foot, recent iTerm2). Terminals without
        // the protocol ignore the sequence; Alt+Enter and Ctrl+J still work.
        let _ = execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
        out.flush()?;
        Ok(Screen { active: true, mouse: false })
    }

    /// Capture the mouse (wheel scroll, click to fold tools) or hand it back
    /// to the terminal so text can be selected and copied.
    pub fn set_mouse(&mut self, on: bool) -> Result<()> {
        if !self.active || self.mouse == on {
            self.mouse = on;
            return Ok(());
        }
        let mut out = std::io::stdout();
        if on {
            execute!(out, EnableMouseCapture)?;
        } else {
            execute!(out, DisableMouseCapture)?;
        }
        self.mouse = on;
        Ok(())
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
    theme: Theme,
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
    /// Snapshot for slash commands answered while a turn runs.
    busy_info: BusyInfo,
    /// The rows the last frame painted inside the log box (top to bottom), so
    /// a click can be mapped back to the transcript row under it.
    log_rows: Vec<Row>,
    /// Screen row of the first of them.
    log_top: usize,
    /// The grouped command menu is on screen, so ←/→ move between groups.
    grid_menu: bool,
    /// How far the open approval can scroll (0 = all of it is visible).
    ask_scroll_max: usize,
    /// Esc was pressed and the running turn is winding down.
    stopping: bool,
    /// The last frame and its size: a repaint only writes rows that changed.
    last_lines: Vec<String>,
    last_size: (u16, u16),
}


impl Live {
    pub fn start(transcript: Transcript, color: bool, title: String) -> Result<Self> {
        Ok(Live {
            screen: Screen::enter()?,
            transcript,
            theme: Theme::detect(color),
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
            busy_info: BusyInfo::default(),
            log_rows: Vec::new(),
            log_top: 0,
            grid_menu: false,
            ask_scroll_max: 0,
            stopping: false,
            last_lines: Vec::new(),
            last_size: (0, 0),
        })
    }

    /// Mouse capture is on (wheel/click go to hx, not to text selection).
    pub fn mouse(&self) -> bool {
        self.screen.mouse
    }

    /// Switch mouse capture and tell the log what changed.
    pub fn set_mouse(&mut self, on: bool) {
        let msg = match self.screen.set_mouse(on) {
            Ok(()) if on => "mouse → on · wheel scrolls the log, click folds tools (F2 or /mouse off to select text)".to_string(),
            Ok(()) => "mouse → off · drag to select text (F2 or /mouse on for wheel scroll)".to_string(),
            Err(e) => format!("mouse: could not switch: {e}"),
        };
        self.transcript.push(msg, Scope::System);
    }

    /// `/mouse [on|off|toggle]`.
    pub fn mouse_command(&mut self, arg: &str) {
        match parse_mouse_arg(arg, self.mouse()) {
            Some(Some(on)) => self.set_mouse(on),
            Some(None) => self.transcript.push(
                format!("mouse {} · switch: /mouse on | /mouse off | F2", if self.mouse() { "on" } else { "off" }),
                Scope::System,
            ),
            None => self.transcript.push(format!("unknown value `{}` (use on or off)", arg.trim()), Scope::Error),
        }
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

    /// Repaint: compose the whole frame, then write only the rows that differ
    /// from the last one, in a single synchronized update. Over ssh a tick of
    /// the working row costs one line instead of a full screen.
    fn draw(&mut self, prompt: &str, ask: Option<&Ask>) -> Result<()> {
        let (cols, rows) = terminal::size()?;
        let frame = crate::frame::compose(
            &crate::frame::View {
                transcript: &self.transcript,
                theme: &self.theme,
                input: &self.input,
                secret: self.secret_input,
                completion: &self.completion,
                picker: self.picker_state.as_ref(),
                prompt,
                ask,
                tick: self.spinner,
                stopping: self.stopping,
            },
            cols as usize,
            rows as usize,
        );
        let mut out: Vec<u8> = Vec::with_capacity(4 * 1024);
        queue!(out, terminal::BeginSynchronizedUpdate, Hide)?;
        self.sync_tab_title(&mut out);
        let waiting = ask.map(|a| a.question.clone());
        self.sync_agent_status(&mut out, waiting.as_deref());
        if self.last_size != (cols, rows) {
            queue!(out, Clear(ClearType::All))?;
            self.last_lines.clear();
            self.last_size = (cols, rows);
        }
        for (y, line) in frame.lines.iter().take(rows as usize).enumerate() {
            if self.last_lines.get(y) != Some(line) {
                queue!(out, MoveTo(0, y as u16), Print(line))?;
            }
        }
        if let Some((x, y)) = frame.cursor {
            queue!(out, MoveTo(x, y), Show)?;
        }
        queue!(out, terminal::EndSynchronizedUpdate)?;
        self.last_lines = frame.lines;
        self.log_rows = frame.log;
        self.log_top = frame.log_top;
        self.grid_menu = frame.grid_menu;
        self.ask_scroll_max = frame.ask_scroll_max;

        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()?;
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
                (KeyCode::Left | KeyCode::Right, KeyModifiers::NONE) if self.grid_menu => {
                    self.completion.move_group(if code == KeyCode::Left { -1 } else { 1 });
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
            (code, m) if mouse_key_hit(code, m) => {
                let on = !self.mouse();
                self.set_mouse(on);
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
                        let line = cmd.command();
                        self.input = InputState::default();
                        self.completion = Completion::default();
                        self.submit_busy(line, false);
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
        if !steer {
            match busy_slash(&line) {
                BusySlash::Instant { cmd, arg } => {
                    self.transcript.flush_stream();
                    self.busy_command(&cmd, &arg);
                    return;
                }
                BusySlash::Deferred(text) => {
                    self.transcript.flush_stream();
                    self.transcript.push(
                        format!("{} needs the prompt — it opens after this turn (esc stops the turn)", truncate_display(&text, 40)),
                        Scope::System,
                    );
                    self.transcript.push_queued(text);
                    return;
                }
                BusySlash::NotSlash => {}
            }
        }
        let text = match action {
            BusyAction::Steer(t) => t,
            BusyAction::Queue(t) => t,
        };
        if steer {
            // The agent shows a `you` row when it injects the instruction, and
            // the row above the gauge lists it until then. An instruction that
            // arrives after the turn's last round falls back to the queue (see
            // the return path below), so it is never lost.
            self.turn_steer.push(&text);
            self.transcript.note_steer(&text);
        } else {
            self.transcript.flush_stream();
            // Listed above the prompt until its own turn starts.
            self.transcript.push_queued(text);
        }
    }

    /// Facts the busy box uses to answer `/skills`, `/mcp` while a turn runs.
    pub fn set_busy_info(&mut self, info: BusyInfo) {
        self.busy_info = info;
    }

    /// Answer a read-only slash command in the log without waiting for the turn.
    fn busy_command(&mut self, cmd: &str, arg: &str) {
        let say = |t: &Transcript, line: String| t.push(line, Scope::System);
        let t = self.transcript.clone();
        match cmd {
            "help" | "h" | "?" => {
                say(&t, "Commands (while a turn runs: /help /skills /mcp /queue /steer answer now; the rest open after it)".into());
                for c in SLASH_COMMANDS {
                    let sig = c.signature();
                    let pad = 18usize.saturating_sub(display_width(&sig));
                    say(&t, format!("  {}{}{}", sig, " ".repeat(pad), c.desc));
                }
            }
            "skills" => {
                let skills = &self.busy_info.skills;
                if skills.is_empty() {
                    say(&t, "no skills found".into());
                    return;
                }
                let needle = arg.to_ascii_lowercase();
                let shown: Vec<_> = skills
                    .iter()
                    .filter(|(n, d, _)| needle.is_empty() || n.to_ascii_lowercase().contains(&needle) || d.to_ascii_lowercase().contains(&needle))
                    .collect();
                say(&t, format!("{} skill(s){}:", shown.len(), if needle.is_empty() { String::new() } else { format!(" matching \"{arg}\"") }));
                for (name, desc, on) in shown {
                    say(&t, format!("  {}  {}  ·  {}", if *on { "●" } else { "○" }, name, truncate_display(desc, 70)));
                }
                say(&t, "/skills <filter> narrows it · the picker (use, enable, delete) opens with /skills when idle".into());
            }
            "mcp" => {
                let status = t.status();
                if status.mcp.is_empty() {
                    say(&t, "no MCP servers configured".into());
                    return;
                }
                for m in &status.mcp {
                    let tools = self.busy_info.mcp_tools.iter().find(|(s, _)| *s == m.name).map(|(_, v)| v.as_slice()).unwrap_or(&[]);
                    say(&t, format!("  {}  ·  {}  ·  {} tool(s)", m.name, m.state.word(), tools.len()));
                    if !arg.is_empty() && m.name.eq_ignore_ascii_case(arg) {
                        for tool in tools {
                            say(&t, format!("      {tool}"));
                        }
                    }
                }
                say(&t, "/mcp <server> lists its tools · connect/disconnect/delete via /mcp when idle".into());
            }
            "queue" => match arg.to_ascii_lowercase().as_str() {
                "" | "show" => {
                    let items = t.queued_list();
                    if items.is_empty() {
                        say(&t, "nothing queued".into());
                    } else {
                        say(&t, format!("{} queued:", items.len()));
                        for (i, q) in items.iter().enumerate() {
                            say(&t, format!("  {}. {}", i + 1, truncate_display(q, 100)));
                        }
                    }
                }
                "clear" => {
                    let n = t.clear_queue();
                    say(&t, if n == 0 { "nothing queued".into() } else { format!("cleared {n} queued message(s)") });
                }
                "drop" => match t.drop_last_queued() {
                    Some(q) => say(&t, format!("dropped: {}", truncate_display(&q, 80))),
                    None => say(&t, "nothing queued".into()),
                },
                other => t.push(format!("unknown /queue {other} (show | clear | drop)"), Scope::Error),
            },
            "mouse" => self.mouse_command(arg),
            "steer" => {
                if arg.is_empty() {
                    say(&t, "usage: /steer <instruction>  (or Ctrl+S)".into());
                } else {
                    self.push_steer(arg);
                }
            }
            _ => {}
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
            MouseEventKind::Down(MouseButton::Left) if self.tool_hit(m.row) => {
                self.transcript.toggle_tools_expanded();
            }
            _ => {}
        }
    }

    /// True when a click on screen row `row` lands on a tool row inside the log box.
    fn tool_hit(&self, row: u16) -> bool {
        (row as usize).checked_sub(self.log_top).is_some_and(|i| tool_row_toggle(&self.log_rows, i))
    }

    /// Next terminal event, replaying keys and mouse events that arrived while
    /// a turn was running and were kept for the prompt.
    async fn next_event(&mut self) -> Option<std::io::Result<Event>> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Some(Ok(ev));
        }
        self.events.next().await
    }

    /// Read a submitted line.
    /// Ctrl-C yields `Interrupted` (caller decides), Ctrl-D on empty yields `Eof`.
    pub async fn read_line(&mut self, prompt: &str) -> Result<PromptResult> {
        if prompt == "›" {
            return self.read_line_inner(prompt).await;
        }
        // A question from a command: a draft typed meanwhile is not its answer.
        let draft = std::mem::take(&mut self.input);
        let res = self.read_line_inner(prompt).await;
        self.input = draft;
        res
    }

    /// Starts from whatever is in the prompt, so a message half typed while a
    /// turn ran is still there when it ends.
    async fn read_line_inner(&mut self, prompt: &str) -> Result<PromptResult> {
        self.history.reset();
        self.completion = Completion::default();
        self.draw(prompt, None)?;
        self.last_tick = Instant::now();
        loop {
            // Faster frames while a command is still typing out, so it reads
            // at the same pace as during a turn.
            let tick = if self.transcript.has_pending_tools() { TYPE_TICK } else { TICK };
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
                                        self.draw(prompt, None)?;
                                        continue;
                                    }
                                    (KeyCode::Down, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                                        self.completion.move_by(1);
                                        self.draw(prompt, None)?;
                                        continue;
                                    }
                                    (KeyCode::Left | KeyCode::Right, KeyModifiers::NONE) if self.grid_menu => {
                                        self.completion.move_group(if code == KeyCode::Left { -1 } else { 1 });
                                        self.draw(prompt, None)?;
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
                                        self.draw(prompt, None)?;
                                        continue;
                                    }
                                    (KeyCode::Esc, _) => {
                                        self.completion = Completion::default();
                                        self.draw(prompt, None)?;
                                        continue;
                                    }
                                    _ => {}
                                }
                            }
                            if self.input.edit_key(code, modifiers) {
                                self.completion.refresh(&self.input.buf);
                                self.draw(prompt, None)?;
                                continue;
                            }
                            match (code, modifiers) {
                                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                    self.input = InputState::default();
                                    self.draw(prompt, None)?;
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
                                // Ctrl+P shows/hides the key list.
                                (code, m) if keys_key_hit(code, m) => {
                                    self.transcript.toggle_keys();
                                }
                                // F2 hands the mouse to hx or back to the terminal.
                                (code, m) if mouse_key_hit(code, m) => {
                                    let on = !self.mouse();
                                    self.set_mouse(on);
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
                                            self.draw(prompt, None)?;
                                            return Ok(PromptResult::Line(line));
                                        }
                                    }
                                    let line = std::mem::take(&mut self.input.buf);
                                    self.history.push(&line);
                                    self.input = InputState::default();
                                    self.completion = Completion::default();
                                    self.draw(prompt, None)?;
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
                            self.draw(prompt, None)?;
                        }
                        Event::Paste(text) => {
                            // Bracketed paste: keep line breaks instead of
                            // submitting at the first one.
                            self.input.insert_str(&text);
                            self.completion.refresh(&self.input.buf);
                            self.draw(prompt, None)?;
                        }
                        Event::Mouse(m) => {
                            self.handle_mouse(m);
                            self.draw(prompt, None)?;
                        }
                        Event::Resize(_, _) => self.draw(prompt, None)?,
                        _ => {}
                    }
                }
                // Idle prompt: no spinner is running, so repainting on every
                // tick only burned CPU and made typing feel laggy in long
                // sessions. Key/mouse/resize events already trigger a draw;
                // a background status update (MCP health) repaints once; a
                // command still typing out repaints as it reads on.
                _ = tokio::time::sleep(tick) => {
                    let rev = self.transcript.status_rev();
                    let typed = self.transcript.advance_tools();
                    if rev != self.drawn_status_rev || typed {
                        self.drawn_status_rev = rev;
                        self.draw(prompt, None)?;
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
        let draft = std::mem::take(&mut self.input);
        self.secret_input = true;
        let res = self.read_line_inner(prompt).await;
        self.secret_input = false;
        self.input = draft;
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
                                    self.draw_picker(prompt, &picker)?;
                                    return Ok(None);
                                }
                                (KeyCode::Esc, _) => {
                                    self.draw_picker(prompt, &picker)?;
                                    return Ok(None);
                                }
                                (KeyCode::Enter, _) => {
                                    // An index into `items`, not into the filtered rows.
                                    let Some(idx) = picker.chosen() else { continue };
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
                                    query.pop();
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
        // shows up immediately, and a draft outlives the turn.
        self.completion = Completion::default();
        let mut result: Option<T> = None;
        self.stopping = false;
        let mut fut = Box::pin(turn(approver, cancel.clone(), steer.clone()));
        loop {
            let tick = if self.transcript.has_pending() || self.transcript.has_pending_tools() { TYPE_TICK } else { TICK };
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
                        Event::Key(KeyEvent { code, modifiers, kind, .. })
                            if *kind != KeyEventKind::Release && mouse_key_hit(*code, *modifiers) =>
                        {
                            let on = !self.mouse();
                            self.set_mouse(on);
                            self.draw("›", None)?;
                            continue;
                        }
                        Event::Mouse(m)
                            if m.kind == MouseEventKind::Down(MouseButton::Left)
                                && self.tool_hit(m.row) =>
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
                                match interrupt_action(self.stopping) {
                                    InterruptAction::Interrupt => {
                                        self.stopping = true;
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
                    // The question must not hide reply text still being typed out.
                    self.transcript.flush_stream();
                    let approved = self.read_approval(Ask::new(&req)).await?;
                    let _ = rtx.send(approved);
                }
                _ = tokio::time::sleep(tick) => {
                    self.transcript.advance();
                    self.transcript.advance_tools();
                }
            }
            // Finish typing out the reply and the commands still reading out
            // before handing back to the caller, unless the turn was
            // interrupted (then return promptly).
            if result.is_some()
                && ((!self.transcript.has_pending() && !self.transcript.has_pending_tools())
                    || cancel.is_cancelled())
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
                    self.transcript.push_queued(line);
                }
                return Ok(result.take().unwrap());
            }
            if self.transcript.is_busy() {
                self.spinner += 1;
                self.draw("›", None)?;
            }
        }
    }

    /// Wait for a yes or no while a turn is in flight. One key answers; Enter
    /// alone takes the safe default. The prompt can appear while the user is
    /// typing, so letters only count as an answer after a short pause; until
    /// then they land in the draft, where they were headed.
    async fn read_approval(&mut self, mut ask: Ask) -> Result<bool> {
        let mut quiet = Instant::now();
        let answer = loop {
            self.draw("›", Some(&ask))?;
            tokio::select! {
                ev = self.next_event() => {
                    let Some(ev) = ev else { break false };
                    let (code, modifiers) = match ev? {
                        Event::Key(KeyEvent { code, modifiers, kind, .. }) if kind != KeyEventKind::Release => (code, modifiers),
                        Event::Mouse(m) => {
                            self.handle_mouse(m);
                            continue;
                        }
                        Event::Paste(text) => {
                            self.input.insert_str(&text);
                            quiet = Instant::now();
                            continue;
                        }
                        _ => continue,
                    };
                    let typing = quiet.elapsed() < ANSWER_PAUSE;
                    match (code, modifiers) {
                        (KeyCode::Char('c'), KeyModifiers::CONTROL) | (KeyCode::Esc, _) => break false,
                        (KeyCode::PageUp, _) if self.ask_scroll_max > 0 => ask.scroll = ask.scroll.saturating_sub(5),
                        (KeyCode::PageDown, _) if self.ask_scroll_max > 0 => {
                            ask.scroll = (ask.scroll + 5).min(self.ask_scroll_max)
                        }
                        (KeyCode::PageUp | KeyCode::PageDown, _) => self.handle_scroll_key(code, modifiers),
                        (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) if typing => {
                            self.input.insert(ch);
                            quiet = Instant::now();
                        }
                        (KeyCode::Backspace, _) if typing => {
                            self.input.backspace();
                            quiet = Instant::now();
                        }
                        (KeyCode::Enter, _) if typing => quiet = Instant::now(),
                        (KeyCode::Char('y' | 'Y'), KeyModifiers::NONE | KeyModifiers::SHIFT) => break true,
                        (KeyCode::Char('n' | 'N'), KeyModifiers::NONE | KeyModifiers::SHIFT) => break false,
                        (KeyCode::Enter, _) => break ask.deadline.is_some() && ask.default_allow,
                        _ => {}
                    }
                }
                _ = tokio::time::sleep(TICK) => {
                    self.spinner += 1;
                    // A command from the previous step may still be typing out.
                    self.transcript.advance_tools();
                },
            }
            if ask.deadline.is_some_and(|(at, _)| Instant::now() >= at) {
                // Nobody answered in time: the configured default wins.
                break ask.default_allow;
            }
        };
        self.draw("›", None)?;
        Ok(answer)
    }
}

use crate::frame::{Ask, Theme};
type Approver = crate::guard::Approver;
use crate::guard::ApprovalRequest;

/// Outcome of reading one line from the chat prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptResult {
    Line(String),
    Interrupted,
    Eof,
}

/// Interior rows the input box can be given on a `rows`-tall terminal: the
/// log box at its minimum height, the gap row, the box's own frame
/// and the footer under it all have to fit alongside it.
pub fn input_max_rows(rows: usize) -> usize {
    // four rows for the header and the log, one each for gauge and hints
    rows.saturating_sub(4 + 2 + 2 * input_pad_rows(rows)).max(1)
}

/// Wrap the input at `width` cells (breaking on `\n` too) and return the rows
/// plus the cursor's `(row, col)`. The cursor may sit one cell past the last
/// character of a row; callers leave that cell free.
pub fn input_rows(input: &InputState, width: usize) -> (Vec<String>, usize, usize) {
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
pub fn input_window_start(total: usize, cursor_row: usize, max: usize) -> usize {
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
        assert_eq!(snap.rows.last().unwrap().text, "line 19");
        t.scroll_up(3);
        let snap = t.snapshot(40, 5);
        assert_eq!(snap.scroll, 3);
        assert_eq!(snap.rows.last().unwrap().text, "line 16");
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
        assert!(spans.iter().any(|s| *s == Span::Bold("bold".into())));

        let spans = parse_spans("a `code` b");
        assert_eq!(spans_plain(&spans), "a code b");
        assert!(spans.iter().any(|s| *s == Span::Code("code".into())));

        let spans = parse_spans("*italic*");
        assert_eq!(spans_plain(&spans), "italic");

        // unmatched markers stay literal
        let spans = parse_spans("2 * 3 = 6 and ** unmatched");
        assert_eq!(spans_plain(&spans), "2 * 3 = 6 and ** unmatched");
        assert!(spans.iter().all(|s| matches!(s, Span::Plain(_))));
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
    fn no_double_spacer_when_a_blank_row_already_separates() {
        let t = Transcript::new();
        t.push("reply", Scope::Assistant);
        t.push("", Scope::Assistant);
        t.push("tool output", Scope::Tool);
        let snap = t.snapshot(40, 30);
        let texts: Vec<&str> = snap.rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, vec!["reply", "", "tool output"]);
    }

    #[test]
    fn clicking_a_tool_row_is_the_toggle_target() {
        let t = Transcript::new();
        t.push("reply", Scope::Assistant);
        t.tool_started("bash", "ls");
        t.tool_finished("bash", true, "ok", "ok", None);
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
        assert_eq!(first, vec!["alpha ".to_string()], "one word per frame on a short backlog");
        // A tool row flushes the rest first, so the reply stays above it.
        t.tool_started("bash", "ls");
        assert!(!t.has_pending());
        while t.advance_tools() {}
        let rows: Vec<String> = t.snapshot(80, 5).rows.iter().map(|r| r.text.clone()).collect();
        assert_eq!(rows[0], "alpha beta gamma delta epsilon");
        assert_eq!(rows.last().unwrap(), "bash  ls  running");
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
    fn reply_markdown_headings_and_bullets_are_tidied() {
        let t = Transcript::new();
        t.push_text("## Selesai\n- fixed the CSP\n  * nested\n---\n");
        let snap = t.snapshot(80, 10);
        let texts: Vec<&str> = snap.rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts[0], "Selesai");
        assert!(snap.rows[0].heading);
        assert_eq!(texts[1], "  • fixed the CSP");
        assert_eq!(texts[2], "    • nested");
        assert!(texts[3].starts_with("───"));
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
        let snap = t.snapshot(30, 20);
        let texts: Vec<&str> = snap.rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts[0], "Catatan kecil:");
        assert_eq!(snap.rows[0].spans, [Span::Bold("Catatan kecil:".into())], "label before the colon is accented");
        assert_eq!(texts[1], "  • first point here");
        assert_eq!(texts[2].trim_end(), "  • second point that is long");
        assert_eq!(texts[3], "    enough to wrap", "wrapped row hangs under the item text");
        assert_eq!(texts[4], "", "blank line ends the implied list");
        assert_eq!(texts[5], "Push: done to origin", "bold markers around the label are dropped");
        assert_eq!(snap.rows[5].spans[0], Span::Bold("Push:".into()));
        assert_eq!(texts[6], "  1. one");
        assert!(texts[7].starts_with("see https"), "{texts:?}");
        assert!(matches!(snap.rows[7].spans[..], [Span::Plain(_)]), "a colon in a URL/time is not a label");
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
        assert_eq!(snap.rows.len(), 5, "100 cells / 20 per row");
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
        assert!(names.contains(&"models"), "{names:?}");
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
        // `/session` must select session, not sessions that also contain "session".
        let items = matching_commands("/session");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "session");
    }

    #[test]
    fn completion_actions_never_carry_placeholder_arguments() {
        let model = SLASH_COMMANDS.iter().find(|c| c.name == "models").unwrap();
        assert_eq!(model.command(), "/models", "Enter runs the bare command");
        assert_eq!(model.fill(), "/models ", "Tab leaves room for the real argument");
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
    fn shift_tab_cycles_the_permission() {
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
    fn first_escape_interrupts_and_a_second_while_running_force_stops() {
        assert_eq!(interrupt_action(false), InterruptAction::Interrupt);
        assert_eq!(interrupt_action(true), InterruptAction::ForceStop);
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
        t.set_context(4_000, 80_000, 64_000);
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
        assert_eq!(t.queued_list().len(), 0);
        assert!(t.take_next_queued().is_none());
        t.push_queued("first".into());
        t.push_queued("second".into());
        t.push_queued("third".into());
        assert_eq!(t.queued_list().len(), 3);
        assert_eq!(t.queued_list(), vec!["first", "second", "third"]);
        // The REPL pops one at a time, oldest first.
        assert_eq!(t.take_next_queued().as_deref(), Some("first"));
        assert_eq!(t.queued_list().len(), 2);
        // `/queue drop` removes the one that would run last.
        assert_eq!(t.drop_last_queued().as_deref(), Some("third"));
        assert_eq!(t.clear_queue(), 1);
        assert_eq!(t.queued_list().len(), 0);
        assert_eq!(t.clear_queue(), 0, "clearing an empty queue says so");
    }

    #[test]
    fn transcript_clear_drops_the_queue_too() {
        let t = Transcript::new();
        t.push_queued("doomed".into());
        t.note_steer("also doomed");
        t.clear();
        assert_eq!(t.queued_list().len(), 0, "a clean screen starts with no queue");
        assert_eq!(t.steer_pending(), 0);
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
    fn busy_slash_answers_read_only_commands_and_defers_the_rest() {
        assert_eq!(busy_slash("/skills"), BusySlash::Instant { cmd: "skills".into(), arg: "".into() });
        assert_eq!(busy_slash(" /MCP rea "), BusySlash::Instant { cmd: "mcp".into(), arg: "rea".into() });
        assert_eq!(busy_slash("/steer use sqlite"), BusySlash::Instant { cmd: "steer".into(), arg: "use sqlite".into() });
        assert_eq!(busy_slash("/models"), BusySlash::Deferred("/models".into()));
        assert_eq!(busy_slash("/Users/bill/a.png"), BusySlash::NotSlash, "a pasted path is not a command");
        assert_eq!(busy_slash("fix the bug"), BusySlash::NotSlash);
    }

    #[test]
    fn mouse_arg_parses_on_off_toggle_and_status() {
        assert_eq!(parse_mouse_arg("", false), Some(None));
        assert_eq!(parse_mouse_arg(" ON ", false), Some(Some(true)));
        assert_eq!(parse_mouse_arg("off", true), Some(Some(false)));
        assert_eq!(parse_mouse_arg("toggle", false), Some(Some(true)));
        assert_eq!(parse_mouse_arg("toggle", true), Some(Some(false)));
        assert_eq!(parse_mouse_arg("maybe", false), None);
        assert_eq!(busy_slash("/mouse on"), BusySlash::Instant { cmd: "mouse".into(), arg: "on".into() });
        assert!(mouse_key_hit(KeyCode::F(2), KeyModifiers::NONE));
        assert!(!mouse_key_hit(KeyCode::F(3), KeyModifiers::NONE));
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
    fn a_command_is_typed_out_over_frames_like_the_reply() {
        let t = Transcript::new();
        let cmd = "cd ~/Project/hx && git status";
        t.tool_started("bash", cmd);
        assert!(t.has_pending_tools(), "nothing has been read out yet");
        let target = |t: &Transcript| t.snapshot(80, 9).rows.last().unwrap().tool.clone().unwrap().target;
        assert_eq!(target(&t), "", "the first frame is still empty");
        assert!(t.advance_tools());
        assert_eq!(target(&t), "c", "one character a frame for an ordinary command");
        // A finished call does not skip the rest: the typing reads on.
        t.tool_finished("bash", true, "ok", "ok", None);
        while t.advance_tools() {}
        assert!(!t.has_pending_tools());
        assert!(!t.advance_tools(), "nothing left to type");
        assert_eq!(target(&t), cmd, "the row ends with the whole command");
    }

    #[test]
    fn a_very_long_command_types_out_within_the_frame_cap() {
        let t = Transcript::new();
        let cmd = "x".repeat(1000);
        t.tool_started("bash", &cmd);
        let mut frames = 0;
        while t.advance_tools() {
            frames += 1;
        }
        assert_eq!(frames, TOOL_TYPE_FRAMES, "capped, not one char a frame: {frames}");
    }

    #[test]
    fn each_call_is_a_row_and_a_long_run_folds_its_oldest() {
        let t = Transcript::new();
        t.push("reply", Scope::Assistant);
        t.tool_started("read_file", "a.txt");
        while t.advance_tools() {}
        let row = t.snapshot(80, 9).rows.last().unwrap().clone();
        assert!(row.running && row.text.contains("a.txt"));
        t.tool_finished("read_file", true, "x y", "x\ny\n", None);
        t.tool_started("bash", "false");
        t.tool_finished("bash", false, "", "boom\n(exit 3)", None);
        let rows = t.snapshot(80, 9).rows;
        let cells = |r: &Row| r.tool.clone().unwrap();
        assert_eq!(rows.len(), 4, "reply, gap, two calls: {rows:?}");
        assert_eq!((cells(&rows[2]).verb.as_str(), cells(&rows[2]).result.as_str()), ("read", "2 lines"));
        assert_eq!((rows[3].scope, cells(&rows[3]).result.as_str()), (Scope::ToolFail, "exit 3"));
        for i in 0..8 {
            t.tool_started("bash", &format!("echo {i}"));
            t.tool_finished("bash", true, "", "ok", None);
        }
        let rows = t.snapshot(80, 20).rows;
        assert_eq!(rows.len(), 2 + TOOL_FOLD);
        assert_eq!(rows[2].text, "6 earlier steps, 1 failed", "a hidden failure is still counted");
        assert!(tool_row_toggle(&rows, 2), "clicking it unfolds");
    }

    #[test]
    fn a_file_write_keeps_its_diff_under_the_call() {
        let t = Transcript::new();
        t.tool_started("write_file", "a.rs");
        let d = crate::diff::diff("", &"x\n".repeat(30));
        t.tool_finished("write_file", true, "ok", "ok", Some(d));
        let rows = t.snapshot(80, 100).rows;
        assert_eq!(rows.iter().filter(|r| r.diff.is_some()).count(), DIFF_ROWS);
        assert!(rows.last().unwrap().text.contains("+6 lines"), "{rows:?}");
        assert!(tool_row_toggle(&rows, 3), "clicking the diff unfolds it");
        for _ in 0..8 {
            t.tool_started("bash", "true");
            t.tool_finished("bash", true, "", "ok", None);
        }
        let rows = t.snapshot(80, 100).rows;
        assert_eq!(rows[0].text, "4 earlier steps", "the write is not one of the folded steps");
        assert_eq!(rows.iter().filter(|r| r.diff.is_some()).count(), DIFF_ROWS);
        t.toggle_tools_expanded();
        assert_eq!(t.snapshot(80, 100).rows.iter().filter(|r| r.diff.is_some()).count(), 30);
    }

    #[test]
    fn expanded_calls_show_the_whole_command_and_capped_output() {
        let t = Transcript::new();
        let long: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let cmd = "cd ~/Project/aswap && go test ./... 2>&1 | tail -20 ".repeat(3);
        t.tool_started("bash", &cmd);
        while t.advance_tools() {}
        let joined: String = t.snapshot(70, 30).rows.iter().map(|r| r.text.clone()).collect();
        assert_eq!(joined.matches("tail -20").count(), 3, "a running command is never clipped");
        t.tool_finished("bash", true, "", &long, None);
        assert_eq!(t.snapshot(70, 30).rows.len(), 1, "one row once done");
        t.toggle_tools_expanded();
        let rows = t.snapshot(70, 200).rows;
        assert_eq!(rows.iter().filter(|r| r.output).count(), TOOL_OUTPUT_LINES + 1);
        assert_eq!(rows.last().unwrap().text.trim(), "60 more lines");
    }

    #[test]
    fn prompts_are_set_apart_and_the_log_uses_the_full_width() {
        let t = Transcript::new();
        t.push("one", Scope::User);
        t.push("two", Scope::User);
        t.push("word ".repeat(60), Scope::Assistant);
        let rows = t.snapshot(160, 30).rows;
        let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(&texts[..8], &["", "one", "", "", "", "two", "", ""], "a band row on both sides, a gap between");
        let band: Vec<bool> = rows[..8].iter().map(|r| r.scope == Scope::User).collect();
        assert_eq!(band, [true, true, true, false, true, true, true, false]);
        let widest = texts.iter().map(|l| display_width(l)).max().unwrap();
        assert!((150..=160).contains(&widest), "prose reaches the right edge: {widest}");
        let c = tool_columns(280);
        assert_eq!(c.verb + c.target + 2 + c.result + 2 + c.time, 280, "so does the tool table");
    }

    #[test]
    fn markers_take_no_room_and_styles_run_across_rows() {
        let t = Transcript::new();
        t.push("- a `code` b `more` c **bold words here** end", Scope::Assistant);
        let rows = t.snapshot(24, 9).rows;
        let texts: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["  • a code b more c bold", "    words here end"], "each row is as full as it looks");
        assert!(rows[0].spans.contains(&Span::Code("code".into())));
        assert_eq!(rows[0].spans.last(), Some(&Span::Bold("bold".into())));
        assert!(rows[1].spans.contains(&Span::Bold("words here".into())), "{:?}", rows[1].spans);
        t.push("ketik **apa** adanya", Scope::User);
        assert!(t.snapshot(60, 20).rows.iter().any(|r| r.text == "ketik **apa** adanya"));
    }

    #[test]
    fn prose_wraps_between_words() {
        assert_eq!(wrap_words("the quick brown fox", 10, 0), ["the quick", "brown fox"]);
        assert_eq!(wrap_words("  * alpha beta gamma", 14, 4), ["  * alpha beta", "    gamma"]);
        assert_eq!(wrap_words("abcdefghijkl", 8, 0), ["abcdefgh", "ijkl"], "a long word is split");
        assert_eq!(wrap_words("exactly8 more", 8, 0), ["exactly8", "more"]);
        assert_eq!(wrap_words("", 8, 0), [""]);
        assert_eq!(wrap_words("a\n\nb", 8, 0), ["a", "", "b"]);
        for w in 8..40 {
            let text = "日本語 mixed kata-kata panjangsekaliuntuksatubaris dan   spasi ".repeat(4);
            let rows = wrap_words(&text, w, 2);
            assert!(rows.iter().all(|r| display_width(r) <= w), "{w}: {rows:?}");
            let squash = |s: &str| s.split_whitespace().collect::<String>();
            assert_eq!(squash(&rows.concat()), squash(&text), "nothing is lost at {w}");
        }
    }

    #[test]
    fn menu_moves_between_groups_and_prefers_a_prefix() {
        let mut c = Completion::default();
        c.refresh("/");
        assert_eq!(c.current().unwrap().name, "models");
        c.move_group(1);
        assert_eq!(c.current().unwrap().group, "Session");
        c.move_group(-1);
        c.move_group(-1);
        assert_eq!(c.current().unwrap().group, "Helix", "wraps");
        c.refresh("/s");
        assert_eq!(c.current().unwrap().name, "sessions", "not /models");
        c.refresh("/re");
        c.move_group(1);
        assert_eq!(c.current().unwrap().name, "reload", "skips groups without a match");
    }
}
