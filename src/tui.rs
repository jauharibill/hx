//! Minimal full-screen terminal UI for `hx chat`.
//!
//! A bordered log box keeps its own scroll offset (mouse wheel, PgUp/PgDn,
//! arrows, End) so long output never relies on the terminal's scrollback. The
//! box redraws on a tick, which is also where the "working" spinner lives, and
//! approval prompts are answered inline in a box above the input line.
//!
//! Built on crossterm only — no ratatui, no extra runtime.

use anyhow::Result;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use crossterm::style::Print;
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use futures_util::StreamExt;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

const SPINNER: [&str; 6] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴"];
const TICK: Duration = Duration::from_millis(90);
/// Rows of the slash-command popup that are visible at once.
const POPUP_ROWS: usize = 6;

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
}

/// Every command the chat prompt understands. Single source of truth for the
/// popup, `/help`, and tests.
pub const SLASH_COMMANDS: &[SlashCommand] = &[
    SlashCommand { name: "menu", args: "", desc: "interactive menu (switch model, stats, update, ...)" },
    SlashCommand { name: "model", args: "[name]", desc: "pick a model interactively, or switch by preset/model id" },
    SlashCommand { name: "models", args: "", desc: "list current model and configured presets" },
    SlashCommand { name: "mode", args: "[name]", desc: "show or switch guardrail mode (plan | permission | full-access)" },
    SlashCommand { name: "image", args: "<path>", desc: "attach an image (png/jpeg/gif/webp) to the next message" },
    SlashCommand { name: "skills", args: "", desc: "list discovered skills" },
    SlashCommand { name: "mcp", args: "", desc: "list connected MCP servers and tools" },
    SlashCommand { name: "stats", args: "", desc: "session token usage" },
    SlashCommand { name: "new", args: "", desc: "clear session history" },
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
    SLASH_COMMANDS
        .iter()
        .filter(|c| c.name.starts_with(&needle) || c.name.contains(&needle))
        .collect()
}


/// An entry in the transcript: plain text plus an optional SGR style code.
#[derive(Clone, Debug, PartialEq)]
pub struct LogLine {
    pub text: String,
    pub style: Option<String>,
}

impl LogLine {
    pub fn new(text: impl Into<String>, style: Option<&str>) -> Self {
        LogLine { text: text.into(), style: style.map(str::to_string) }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub text: String,
    pub style: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct Snapshot {
    pub rows: Vec<Row>,
    /// Rows scrolled up from the bottom (0 = pinned to newest output).
    pub scroll: usize,
}

#[derive(Default)]
struct Inner {
    lines: Vec<LogLine>,
    /// Line currently being streamed (no trailing newline yet).
    partial: String,
    scroll: usize,
    content_rows: usize,
    busy: bool,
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
    pub fn push(&self, text: impl Into<String>, style: Option<&str>) {
        let mut g = self.inner.lock().unwrap();
        g.lines.push(LogLine::new(text, style));
    }

    /// Feed streamed text: complete rows become log lines, the tail stays as a
    /// partial row until a newline (or `finish_partial`) arrives.
    pub fn push_text(&self, chunk: &str) {
        let mut g = self.inner.lock().unwrap();
        for (i, part) in chunk.split('\n').enumerate() {
            if i > 0 {
                let done = std::mem::take(&mut g.partial);
                g.lines.push(LogLine::new(done, None));
            }
            g.partial.push_str(part);
        }
    }

    /// Flush a pending partial row into a normal line.
    pub fn finish_partial(&self) {
        let mut g = self.inner.lock().unwrap();
        if !g.partial.is_empty() {
            let done = std::mem::take(&mut g.partial);
            g.lines.push(LogLine::new(done, None));
        }
    }

    #[allow(dead_code)]
    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.lines.clear();
        g.partial.clear();
        g.scroll = 0;
    }

    pub fn set_busy(&self, busy: bool) {
        self.inner.lock().unwrap().busy = busy;
    }

    pub fn is_busy(&self) -> bool {
        self.inner.lock().unwrap().busy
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
        let mut rows: Vec<Row> = Vec::new();
        for line in &g.lines {
            for (i, part) in wrap_line(&line.text, width).into_iter().enumerate() {
                rows.push(Row {
                    text: part,
                    // continuation rows of a wrapped line stay unstyled
                    style: if i == 0 { line.style.clone() } else { None },
                });
            }
        }
        if !g.partial.is_empty() {
            for part in wrap_line(&g.partial, width) {
                rows.push(Row { text: part, style: None });
            }
        }
        g.content_rows = rows.len();
        let max_scroll = rows.len().saturating_sub(height);
        if g.scroll > max_scroll {
            g.scroll = max_scroll;
        }
        let scroll = g.scroll;
        let total = rows.len();
        let end = total.saturating_sub(scroll);
        let start = end.saturating_sub(height);
        let visible = rows[start..end].to_vec();
        Snapshot { rows: visible, scroll }
    }
}

/// Wrap text at `width` display cells, splitting on `\n` first.
pub fn wrap_line(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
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

/// Vertical budget of one frame: `(log box height, approval lines to show)`.
///
/// The header, the log box, the approval box and the status + input lines all
/// have to fit; the approval question is clipped before it can push the input
/// line off a short terminal, and the log box drops to zero rows only when
/// there is no room left for its borders.
#[cfg(test)]
fn frame_layout(cols: usize, rows: usize, approval: Option<&str>) -> (usize, Vec<String>) {
    frame_layout_with_popup(cols, rows, approval, 0)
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
    let room = rows.saturating_sub(3 + 4 + popup_h).max(1);
    lines.truncate(room);
    let approval_h = if approval.is_some() { lines.len() + 2 } else { 0 };
    let box_h = rows.saturating_sub(3 + approval_h + popup_h);
    let box_h = if box_h < 2 { 0 } else { box_h };
    (box_h, lines)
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

/// One-line input buffer with a byte cursor.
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
        execute!(out, EnterAlternateScreen, EnableMouseCapture, Hide)?;
        out.flush()?;
        Ok(Screen { active: true })
    }

    pub fn leave(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut out = std::io::stdout();
        let _ = execute!(out, Show, DisableMouseCapture, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
        let _ = out.flush();
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Full-screen chat UI.
pub struct Live {
    screen: Screen,
    pub transcript: Transcript,
    color: bool,
    title: String,
    events: EventStream,
    input: InputState,
    /// Slash-command completion popup state.
    completion: Completion,
    spinner: usize,
    last_tick: Instant,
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
            completion: Completion::default(),
            spinner: 0,
            last_tick: Instant::now(),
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

    pub fn shutdown(&mut self) {
        self.screen.leave();
    }

    /// Draw one idle frame (used before leaving the alt screen so the last
    /// lines, e.g. "bye", are visible in the scrollback-free transcript).
    pub fn draw_once(&mut self, prompt: &str) -> Result<()> {
        self.draw(prompt, None)
    }

    /// Number of rows the completion popup needs (0 when closed).
    fn completion_popup_h(&self) -> usize {
        if self.completion.is_open() {
            // border + visible rows + border
            self.completion.visible().len() + 2
        } else {
            0
        }
    }

    /// Draw the slash-command popup above the input line.
    fn draw_completion(&self, out: &mut std::io::Stdout, top: u16, cols: usize) -> Result<()> {
        let rows = self.completion.visible();
        if rows.is_empty() {
            return Ok(());
        }
        let title = if self.completion.items.len() > POPUP_ROWS {
            format!(" commands · {} matches · ↑↓ select · Tab/Enter run · Esc close ", self.completion.items.len())
        } else {
            " commands · ↑↓ select · Tab/Enter run · Esc close ".to_string()
        };
        let border = |label: &str| -> String {
            let inner = cols.saturating_sub(2);
            let label = truncate_display(label, inner.saturating_sub(2));
            let dashes = inner.saturating_sub(display_width(&label) + 1);
            format!("╭─{}{}╮", label, "─".repeat(dashes))
        };
        queue!(out, MoveTo(0, top), Print(self.dim(&border(&title))))?;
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
        queue!(out, MoveTo(0, bottom), Print(self.dim(&format!("╰{}╯", "─".repeat(cols.saturating_sub(2))))))?;
        Ok(())
    }

    /// Repaint everything: header, log box, optional approval box, status, input.
    fn draw(&mut self, prompt: &str, approval: Option<&str>) -> Result<()> {
        let (cols, rows) = terminal::size()?;
        let cols = cols.max(28) as usize;
        let rows = rows.max(10) as usize;
        let mut out = std::io::stdout();

        let (box_h, approval_lines) = frame_layout_with_popup(
            cols,
            rows,
            approval,
            self.completion_popup_h(),
        );
        let inner_w = cols.saturating_sub(2);
        let inner_h = box_h.saturating_sub(2);

        queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;

        // ---- header
        let title = truncate_display(&format!(" {} ", self.title), cols);
        queue!(out, MoveTo(0, 0), Print(self.sgr("1", &title)))?;
        let pad = cols.saturating_sub(display_width(&title));
        if pad > 0 {
            queue!(out, Print(" ".repeat(pad)))?;
        }

        // ---- log box
        let snap = self.transcript.snapshot(inner_w, inner_h);
        let box_title = if snap.scroll > 0 {
            format!(" log · {}↑ scrolled · End to bottom ", snap.scroll)
        } else {
            " log ".to_string()
        };
        let border = |label: &str| -> String {
            let inner = cols.saturating_sub(2);
            let label = truncate_display(label, inner.saturating_sub(2));
            let dashes = inner.saturating_sub(display_width(&label) + 1);
            format!("╭─{}{}╮", label, "─".repeat(dashes))
        };
        if box_h >= 2 {
            queue!(out, MoveTo(0, 1), Print(self.dim(&border(&box_title))))?;
            for r in 0..inner_h {
                let y = 2 + r as u16;
                queue!(out, MoveTo(0, y), Print(self.dim("│")))?;
                let (text, style) = match snap.rows.get(r) {
                    Some(row) => (row.text.as_str(), row.style.as_deref()),
                    None => ("", None),
                };
                let clipped = truncate_display(text, inner_w);
                let painted = match style {
                    Some(code) if self.color && !clipped.is_empty() => self.sgr(code, &clipped),
                    _ => clipped.clone(),
                };
                let w = display_width(&clipped);
                queue!(
                    out,
                    Print(painted),
                    Print(" ".repeat(inner_w.saturating_sub(w))),
                    Print(self.dim("│"))
                )?;
            }
            let bottom_y = box_h as u16;
            queue!(out, MoveTo(0, bottom_y), Print(self.dim(&format!("╰{}╯", "─".repeat(cols.saturating_sub(2))))))?;
        }

        // ---- approval box, above the status/input lines
        let mut y = box_h as u16 + 1;
        if approval.is_some() {
            queue!(out, MoveTo(0, y), Print(self.dim(&border(" approval required "))))?;
            for (i, line) in approval_lines.iter().enumerate() {
                queue!(out, MoveTo(2, y + 1 + i as u16), Print(truncate_display(line, cols.saturating_sub(4))))?;
            }
            queue!(out, MoveTo(0, y + approval_lines.len() as u16 + 1), Print(self.dim(&format!("╰{}╯", "─".repeat(cols.saturating_sub(2))))))?;
            y += approval_lines.len() as u16 + 2;
        }

        // ---- status line (spinner + scroll hint)
        let spinning = self.transcript.is_busy();
        let status = if spinning {
            format!("{} working…", SPINNER[self.spinner % SPINNER.len()])
        } else if snap.scroll > 0 {
            format!("↑ {} more lines above · End to bottom", snap.scroll)
        } else {
            String::new()
        };        queue!(out, MoveTo(0, y), Clear(ClearType::CurrentLine))?;
        queue!(out, Print(self.dim(&truncate_display(&status, cols))))?;
        let hint = if spinning { "" } else { "PgUp/PgDn scroll · /help · Ctrl-C" };
        let hint = truncate_display(hint, cols);
        let hint_x = cols.saturating_sub(display_width(&hint));
        if !hint.is_empty() {
            queue!(out, MoveTo(hint_x as u16, y), Print(self.dim(&hint)))?;
        }
        y += 1;

        // ---- slash-command popup (between status and input)
        if self.completion.is_open() {
            self.draw_completion(&mut out, y, cols)?;
            y += self.completion_popup_h() as u16;
        }

        // ---- input line
        queue!(out, MoveTo(0, y), Clear(ClearType::CurrentLine))?;
        let label = format!("{prompt} ");
        let label_w = display_width(&label);
        let avail = cols.saturating_sub(label_w + 1).max(8);
        let (shown, cursor_col) = visible_slice(&self.input, avail);
        queue!(out, Print(self.sgr("36", &label)), Print(&shown))?;
        let cx = (label_w + cursor_col).min(cols.saturating_sub(1));
        queue!(out, MoveTo(cx as u16, y), Show)?;
        out.flush()?;
        Ok(())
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

    fn handle_mouse(&mut self, kind: MouseEventKind) {
        match kind {
            MouseEventKind::ScrollUp => self.transcript.scroll_up(3),
            MouseEventKind::ScrollDown => self.transcript.scroll_down(3),
            _ => {}
        }
    }

    /// Read a submitted line. `approval` shows a question box above the input.
    /// Ctrl-C yields `Interrupted` (caller decides), Ctrl-D on empty yields `Eof`.
    pub async fn read_line(&mut self, prompt: &str, approval: Option<&str>) -> Result<PromptResult> {
        self.input = InputState::default();
        self.completion = Completion::default();
        self.draw(prompt, approval)?;
        self.last_tick = Instant::now();
        loop {
            tokio::select! {
                ev = self.events.next() => {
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
                                        // Fill the input with the highlighted command.
                                        if let Some(cmd) = self.completion.current() {
                                            let sig = cmd.signature();
                                            let suffix = if cmd.args.is_empty() { "".to_string() } else { " ".to_string() };
                                            self.input.buf = format!("{sig}{suffix}");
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
                            match (code, modifiers) {
                                (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                                    self.input = InputState::default();
                                    self.draw(prompt, approval)?;
                                    return Ok(PromptResult::Interrupted);
                                }
                                (KeyCode::Char('d'), KeyModifiers::CONTROL) if self.input.buf.is_empty() => {
                                    return Ok(PromptResult::Eof);
                                }
                                (KeyCode::Enter, _) => {
                                    // Enter runs the highlighted command when the popup is open.
                                    if self.completion.is_open() {
                                        if let Some(cmd) = self.completion.current() {
                                            let line = cmd.signature();
                                            self.input = InputState::default();
                                            self.completion = Completion::default();
                                            self.draw(prompt, approval)?;
                                            return Ok(PromptResult::Line(line));
                                        }
                                    }
                                    let line = std::mem::take(&mut self.input.buf);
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
                                (KeyCode::Left, _) => self.input.left(),
                                (KeyCode::Right, _) => self.input.right(),
                                (KeyCode::PageUp | KeyCode::PageDown | KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End, _) => {
                                    self.handle_scroll_key(code, modifiers);
                                }
                                _ => {}
                            }
                            self.draw(prompt, approval)?;
                        }
                        Event::Mouse(m) => {
                            self.handle_mouse(m.kind);
                            self.draw(prompt, approval)?;
                        }
                        Event::Resize(_, _) => self.draw(prompt, approval)?,
                        _ => {}
                    }
                }
                _ = tokio::time::sleep(TICK) => {
                    self.spinner += 1;
                    self.last_tick = Instant::now();
                    self.draw(prompt, approval)?;
                }
            }
        }
    }

    /// Drive one agent turn: repaint (spinner) while it streams, and answer
    /// approval requests inline instead of touching the raw terminal.
    pub async fn run_turn<T, F, Fut>(&mut self, turn: F) -> Result<T>
    where
        F: FnOnce(Approver) -> Fut,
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
        self.transcript.set_busy(true);
        let mut fut = Box::pin(turn(approver));
        let mut result: Option<T> = None;
        loop {
            tokio::select! {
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
                    let approved = self.read_approval(&q).await?;
                    let _ = rtx.send(approved);
                }
                _ = tokio::time::sleep(TICK) => {}
            }
            if let Some(out) = result.take() {
                self.transcript.set_busy(false);
                return Ok(out);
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
    async fn read_approval(&mut self, question: &str) -> Result<bool> {
        let mut buf = String::new();
        self.draw(&approval_prompt(&buf), Some(question))?;
        loop {
            tokio::select! {
                ev = self.events.next() => {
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
                            let yes = matches!(buf.trim().to_ascii_lowercase().as_str(), "y" | "yes" | "ya");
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
                    self.draw(&approval_prompt(&buf), Some(question))?;
                }
                _ = tokio::time::sleep(TICK) => {
                    self.spinner += 1;
                    self.draw(&approval_prompt(&buf), Some(question))?;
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
fn approval_prompt(buf: &str) -> String {
    format!("Allow? [y/N] › {buf}")
}

/// Slice of the input buffer that keeps the cursor on screen.
fn visible_slice(input: &InputState, avail: usize) -> (String, usize) {
    let buf = &input.buf;
    let cursor = input.cursor.min(buf.len());
    if display_width(buf) <= avail {
        return (buf.clone(), display_width(&buf[..cursor]));
    }
    let before = &buf[..cursor];
    // Walk backwards from the cursor to find the visible start.
    let mut start = before.len();
    let mut w = 0usize;
    for (i, ch) in before.char_indices().rev() {
        let cw = ch.width().unwrap_or(1);
        if w + cw > avail.saturating_sub(1) {
            break;
        }
        w += cw;
        start = i;
    }
    // Grow forward from the cursor while there is room.
    let mut end = cursor;
    let mut w2 = w;
    for (i, ch) in buf[cursor..].char_indices() {
        let cw = ch.width().unwrap_or(1);
        if w2 + cw > avail.saturating_sub(1) {
            break;
        }
        w2 += cw;
        end = cursor + i + ch.len_utf8();
    }
    let cursor_col = display_width(&buf[start..cursor]);
    (buf[start..end].to_string(), cursor_col)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn transcript_scrolls_within_content() {
        let t = Transcript::new();
        for i in 0..20 {
            t.push(format!("line {i}"), None);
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
    fn transcript_wraps_long_lines_before_scrolling() {
        let t = Transcript::new();
        t.push("x".repeat(100), None);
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
    fn strip_ansi_removes_escape_sequences() {
        assert_eq!(strip_ansi("\x1b[7mhello\x1b[0m"), "hello");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn frame_layout_reserves_popup_rows() {
        let (box_h, lines) = frame_layout_with_popup(80, 24, None, 8);
        assert!(box_h + 8 + 3 <= 24, "box={box_h}");
        assert!(lines.is_empty());
    }

    #[test]
    fn visible_slice_keeps_cursor_on_screen() {
        let mut s = InputState::default();
        for ch in "0123456789".chars() {
            s.insert(ch);
        }
        let (text, col) = visible_slice(&s, 5);
        assert!(display_width(&text) <= 5);
        assert_eq!(col, display_width(&text), "cursor at end of visible tail");
        assert!(text.ends_with('9'));
    }

    #[test]
    fn frame_layout_keeps_input_on_last_row() {
        // header(1) + log box(box_h) + approval(lines+2) + status(1) + input(1)
        for rows in 10..40usize {
            for question in [None, Some("one"), Some("tool: bash\nreason: rm -rf")] {
                let (box_h, lines) = frame_layout(80, rows, question);
                let approval_h = if question.is_some() { lines.len() + 2 } else { 0 };
                assert!(
                    box_h + approval_h + 3 <= rows,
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
        assert!(lines.len() <= 5, "question clipped to fit a 12-row terminal");
        assert!(box_h + lines.len() + 2 + 3 <= 12);
    }
}
