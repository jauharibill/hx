//! What `hx chat` looks like: composes one full screen as painted rows.
//!
//! Nothing here talks to the terminal. [`compose`] takes a [`View`] and a size
//! and returns exactly `rows` strings, each exactly `cols` cells wide, so the
//! layout can be tested at any size and `Live` only writes what changed.
//!
//! From top to bottom: a one-row header (session, folder, model), the log, an
//! optional block (approval, command menu, list, keys), the working row with
//! whatever waits behind it, the context gauge, the prompt and a hint row.
//! The gauge is the rule above the prompt: it thickens as the context fills,
//! and its tick marks where older messages get summarised.

use crate::diff::{DiffRow, FileDiff, Kind, Tok};
use crate::guard::ApprovalRequest;
use crate::tui::{
    compact_tokens, display_width, input_max_rows, input_pad_rows, input_rows, input_window_start,
    list_picker_rows_for, mode_label, sanitize_for_box, tools_key_label, 
    truncate_display, wrap_line, Completion, InputState, McpState, Picker, Row, Scope, Span, Status,
    Transcript, SLASH_COMMANDS, SLASH_GROUPS,
};
use std::path::Path;
use std::time::{Duration, Instant};

/// Blank cells left and right of everything.
const MARGIN: usize = 2;
/// Most rows the prompt grows to before it scrolls.
const INPUT_MAX_ROWS: usize = 8;
/// Rows of the command list on terminals too small for the grouped menu.
pub const LIST_ROWS: usize = 6;
/// Cells of the working strand.
const STRAND_CELLS: usize = 10;

// ---------------------------------------------------------------- colours

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    True,
    C256,
    C16,
}

type Rgb = (u8, u8, u8);

/// SGR codes for every role on screen. The terminal's own background is never
/// painted over, so a transparent or tinted window stays as it is.
#[derive(Clone, Debug)]
pub struct Theme {
    pub color: bool,
    pub dim: String,
    pub steel: String,
    pub line: String,
    /// Text that is there but does not match what was typed.
    faint: String,
    pub band: String,
    /// Inline code: names, paths, commands.
    code: String,
    pub ask: String,
    pub yolo: String,
    pub plan: String,
    pub ok: String,
    pub warn: String,
    pub err: String,
    on_ask: String,
    on_yolo: String,
    on_plan: String,
    select: String,
    key: String,
    /// Line number and sign of an added / removed line.
    add: String,
    del: String,
    /// Backgrounds of such a line: `(line, changed words)`. Empty with 16
    /// colours, where the line takes the colour of its sign instead.
    add_bg: (String, String),
    del_bg: (String, String),
    /// Code on those backgrounds.
    text: String,
    string: String,
    keyword: String,
    call: String,
    back: String,
    /// Helix half blocks: front strand over back strand, and the reverse.
    front_back: String,
    back_front: String,
}

impl Theme {
    pub fn detect(color: bool) -> Theme {
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        Theme::new(
            color,
            depth_from(&env("COLORTERM"), &env("TERM")),
            light_from(&env("HX_THEME"), &env("COLORFGBG")),
        )
    }

    pub fn new(color: bool, depth: Depth, light: bool) -> Theme {
        if depth == Depth::C16 {
            // Leave the exact shades to the terminal's own palette.
            let s = |v: &str| v.to_string();
            return Theme {
                color,
                dim: s("2"),
                steel: s(if light { "30" } else { "37" }),
                line: s("2"),
                faint: s("2"),
                band: s("1"),
                code: s(if light { "34" } else { "36" }),
                ask: s("34"),
                yolo: s("31"),
                plan: s("33"),
                ok: s("32"),
                warn: s("33"),
                err: s("31"),
                on_ask: s("1;37;44"),
                on_yolo: s("1;37;41"),
                on_plan: s("30;43"),
                select: s("7"),
                key: s("7"),
                add: s("32"),
                del: s("31"),
                add_bg: Default::default(),
                del_bg: Default::default(),
                text: String::new(),
                string: s("33"),
                keyword: s("35"),
                call: s("36"),
                back: s("90"),
                front_back: s(if light { "30;100" } else { "37;100" }),
                back_front: s(if light { "90;40" } else { "90;47" }),
            };
        }
        let fg = |c: Rgb| paint_code(38, c, depth);
        let on = |c: Rgb, b: Rgb| format!("{};{}", paint_code(38, c, depth), paint_code(48, b, depth));
        let (steel, dim, line, band, text, ink): (Rgb, Rgb, Rgb, Rgb, Rgb, Rgb);
        let (ask, yolo, plan, ok, back): (Rgb, Rgb, Rgb, Rgb, Rgb);
        let bg = |(line, word): (Rgb, Rgb)| (paint_code(48, line, depth), paint_code(48, word, depth));
        // `(sign, line background, changed words background)`
        let (mut add, mut del): ((Rgb, Rgb, Rgb), (Rgb, Rgb, Rgb));
        let (string, keyword, call): (Rgb, Rgb, Rgb);
        if light {
            (steel, dim, line) = ((51, 55, 62), (80, 85, 94), (154, 159, 167));
            (band, text, ink) = ((208, 212, 217), (21, 22, 26), (255, 255, 255));
            (ask, yolo, plan, ok) = ((29, 79, 145), (158, 42, 32), (107, 74, 0), (31, 94, 58));
            back = (165, 170, 178);
            add = ((20, 70, 42), (205, 232, 215), (148, 211, 170));
            del = ((120, 28, 20), (246, 214, 210), (238, 166, 158));
            (string, keyword, call) = ((92, 74, 0), (150, 24, 84), (24, 78, 120));
            if depth == Depth::C256 {
                // The palette has few pale tints: name them, or both turn grey.
                (add.1, add.2) = ((215, 255, 215), (135, 215, 135));
                (del.1, del.2) = ((255, 215, 215), (255, 175, 175));
            }
        } else {
            (steel, dim, line) = ((184, 188, 193), (143, 148, 156), (74, 78, 87));
            (band, text, ink) = ((38, 41, 48), (228, 230, 233), (21, 22, 26));
            (ask, yolo, plan, ok) = ((138, 184, 238), (244, 133, 122), (227, 191, 106), (143, 203, 165));
            back = (71, 75, 84);
            add = ((169, 221, 187), (30, 70, 38), (44, 112, 56));
            del = ((246, 169, 161), (84, 26, 24), (138, 44, 40));
            (string, keyword, call) = ((220, 214, 140), (255, 145, 175), (166, 220, 90));
            if depth == Depth::C256 {
                (add.1, add.2) = ((0, 95, 0), (0, 135, 0));
                (del.1, del.2) = ((95, 0, 0), (135, 0, 0));
            }
        }
        Theme {
            color,
            dim: fg(dim),
            steel: fg(steel),
            line: fg(line),
            faint: fg(if light { (112, 117, 126) } else { (118, 123, 132) }),
            band: on(text, band),
            code: fg(ask),
            ask: fg(ask),
            yolo: fg(yolo),
            plan: fg(plan),
            ok: fg(ok),
            warn: fg(plan),
            err: fg(yolo),
            on_ask: format!("1;{}", on(ink, ask)),
            on_yolo: format!("1;{}", on(ink, yolo)),
            on_plan: format!("1;{}", on(ink, plan)),
            select: format!("1;{}", on(ink, steel)),
            key: format!("1;{}", on(text, band)),
            add: on(add.0, add.1),
            del: on(del.0, del.1),
            add_bg: bg((add.1, add.2)),
            del_bg: bg((del.1, del.2)),
            text: fg(text),
            string: fg(string),
            keyword: fg(keyword),
            call: fg(call),
            back: fg(back),
            front_back: on(steel, back),
            back_front: on(back, steel),
        }
    }

    pub fn paint(&self, code: &str, text: &str) -> String {
        if !self.color || code.is_empty() || text.is_empty() {
            text.to_string()
        } else {
            format!("\x1b[{code}m{text}\x1b[0m")
        }
    }

    pub fn mode(&self, mode: &str) -> &str {
        match mode {
            "yolo" => &self.yolo,
            "ask" => &self.ask,
            _ => &self.plan,
        }
    }

    fn on_mode(&self, mode: &str) -> &str {
        match mode {
            "yolo" => &self.on_yolo,
            "ask" => &self.on_ask,
            _ => &self.on_plan,
        }
    }
}

/// Truecolor only where the terminal says so. `COLORTERM` does not survive ssh
/// but `TERM` does, so a VPS session usually lands on the 256-colour palette.
fn depth_from(colorterm: &str, term: &str) -> Depth {
    let named = ["kitty", "ghostty", "direct", "alacritty", "wezterm", "foot"];
    if colorterm == "truecolor" || colorterm == "24bit" || named.iter().any(|n| term.contains(n)) {
        Depth::True
    } else if term.contains("256color") {
        Depth::C256
    } else {
        Depth::C16
    }
}

/// `HX_THEME=light|dark` wins; otherwise `COLORFGBG` (`fg;bg`, set by iTerm2,
/// Konsole, rxvt) tells; otherwise dark.
fn light_from(theme: &str, colorfgbg: &str) -> bool {
    match theme.trim().to_ascii_lowercase().as_str() {
        "light" => true,
        "dark" => false,
        _ => matches!(colorfgbg.rsplit(';').next(), Some("7" | "15")),
    }
}

fn paint_code(layer: u8, (r, g, b): Rgb, depth: Depth) -> String {
    if depth == Depth::True {
        return format!("{layer};2;{r};{g};{b}");
    }
    // Nearest of the 6x6x6 cube and the 24 greys.
    const STEPS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let near = |v: u8| (0..6).min_by_key(|&i| (STEPS[i] - v as i32).abs()).unwrap();
    let dist = |c: [i32; 3]| (c[0] - r as i32).pow(2) + (c[1] - g as i32).pow(2) + (c[2] - b as i32).pow(2);
    let (ri, gi, bi) = (near(r), near(g), near(b));
    let grey = ((r as i32 + g as i32 + b as i32) / 3 - 3).clamp(0, 230) / 10;
    let level = 8 + 10 * grey;
    let code = if dist([level; 3]) < dist([STEPS[ri], STEPS[gi], STEPS[bi]]) {
        232 + grey as usize
    } else {
        16 + 36 * ri + 6 * gi + bi
    };
    format!("{layer};5;{code}")
}

// ---------------------------------------------------------------- one row

/// A row under construction: runs of text with their SGR code. Widths are
/// measured on the text, so painting can never break the layout.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ln(Vec<(String, String)>);

impl Ln {
    pub fn new() -> Ln {
        Ln::default()
    }

    fn of(code: &str, text: impl AsRef<str>) -> Ln {
        Ln::new().add(code, text)
    }

    fn add(mut self, code: &str, text: impl AsRef<str>) -> Ln {
        let text = sanitize_for_box(text.as_ref());
        if !text.is_empty() {
            self.0.push((code.to_string(), text));
        }
        self
    }

    fn join(mut self, other: Ln) -> Ln {
        self.0.extend(other.0);
        self
    }

    fn width(&self) -> usize {
        self.0.iter().map(|(_, t)| display_width(t)).sum()
    }

    fn pad(self, width: usize) -> Ln {
        let gap = width.saturating_sub(self.width());
        self.add("", " ".repeat(gap))
    }

    fn clip(self, width: usize) -> Ln {
        if self.width() <= width {
            return self;
        }
        let mut left = width;
        let mut out = Ln::new();
        for (code, text) in self.0 {
            let w = display_width(&text);
            if w < left {
                left -= w;
                out.0.push((code, text));
            } else {
                // Something follows or this run is too long: end on an ellipsis.
                let cut = if w == left { format!("{text}\u{2026}") } else { text };
                out.0.push((code, truncate_display(&cut, left)));
                break;
            }
        }
        out
    }

    /// `left` at the margin and `right` flush to the edge; `left` gives way.
    fn split(left: Ln, right: Ln, width: usize) -> Ln {
        let right = right.clip(width);
        if right.width() == 0 {
            return left.clip(width).pad(width);
        }
        let room = width.saturating_sub(right.width() + 2);
        let left = left.clip(room);
        let gap = width - left.width() - right.width();
        left.add("", " ".repeat(gap)).join(right)
    }

    fn paint(&self, th: &Theme) -> String {
        self.0.iter().map(|(c, t)| th.paint(c, t)).collect()
    }
}

// ---------------------------------------------------------------- the helix

/// The mark from helix.bill.web.id, drawn with half blocks: one pixel is half
/// a cell. Shading is an ordered dither, so it holds up in sixteen colours.
fn helix(cols: usize, rows: usize, th: &Theme) -> Vec<Ln> {
    const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    use std::f64::consts::{PI, TAU};
    let h = rows * 2;
    let amp = h as f64 / 2.0 - 3.0;
    let period = h as f64 * 2.5;
    // 0 empty, 1 front strand, 2 back strand
    let pixel = |x: usize, y: usize| -> u8 {
        let cut = (BAYER[y % 4][x % 4] as f64 + 0.5) / 16.0;
        let (mut front, mut back) = (0.0f64, false);
        for phase in [0.0, PI] {
            for k in -6i32..=6 {
                let t = TAU * (x as f64 + k as f64) / period + phase;
                if (y as f64 - (h as f64 / 2.0 - 0.5 + amp * t.sin())).abs() > 1.6 {
                    continue;
                }
                if -t.cos() > -0.12 {
                    front = front.max(1.05 - (6 - k) as f64 * 0.075);
                } else {
                    back = true;
                }
            }
        }
        if front > cut {
            1
        } else if front == 0.0 && back && cut < 0.5 && th.color {
            2
        } else {
            0
        }
    };
    (0..rows)
        .map(|r| {
            let mut ln = Ln::new();
            let mut run: (&str, String) = ("", String::new());
            for x in 0..cols {
                let (code, ch) = match (pixel(x, 2 * r), pixel(x, 2 * r + 1)) {
                    (0, 0) => ("", ' '),
                    (1, 1) => (th.steel.as_str(), '█'),
                    (2, 2) => (th.back.as_str(), '█'),
                    (1, 0) => (th.steel.as_str(), '▀'),
                    (0, 1) => (th.steel.as_str(), '▄'),
                    (2, 0) => (th.back.as_str(), '▀'),
                    (0, _) => (th.back.as_str(), '▄'),
                    (1, _) => (th.front_back.as_str(), '▀'),
                    (_, _) => (th.back_front.as_str(), '▀'),
                };
                if code != run.0 {
                    ln = ln.add(run.0, &run.1);
                    run = (code, String::new());
                }
                run.1.push(ch);
            }
            ln.add(run.0, &run.1)
        })
        .collect()
}

/// The same helix one row tall, in braille dots, turning with `tick`.
fn strand(tick: usize, cells: usize) -> String {
    const DOTS: [[u32; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
    use std::f64::consts::{PI, TAU};
    (0..cells)
        .map(|c| {
            let mut bits = 0;
            for (side, dots) in DOTS.iter().enumerate() {
                for phase in [0.0, PI] {
                    let t = TAU * ((c * 2 + side + tick) % 14) as f64 / 14.0 + phase;
                    let y = (1.5 + 1.5 * t.sin()).round() as usize;
                    bits |= dots[y];
                    if t.cos() > 0.01 {
                        bits |= dots[(y + 1).min(3)];
                    }
                }
            }
            char::from_u32(0x2800 + bits).unwrap_or(' ')
        })
        .collect()
}

// ---------------------------------------------------------------- pieces

fn header(st: &Status, th: &Theme, width: usize, alerts: bool) -> Ln {
    let (key, title) = match st.session.split_once(" \u{2014} ") {
        Some((k, t)) => (k, t),
        None => (st.session.as_str(), ""),
    };
    let key = key.strip_prefix("cli:").unwrap_or(key);
    let mut left = Ln::new();
    if !title.is_empty() {
        left = left.add("1", title).add("", "   ").add(&th.dim, key);
    } else {
        left = left.add("1", key);
    }
    let dir = if width >= 80 { st.dir.clone() } else { tilde(&st.dir) };
    left = left.add("", "   ").add(&th.dim, dir);
    let bad: Vec<_> = st.mcp.iter().filter(|m| matches!(m.state, McpState::Reachable | McpState::Down)).collect();
    let alert = match bad.as_slice() {
        [] => String::new(),
        [one] if one.state == McpState::Down => format!("{} is not answering", one.name),
        [one] => format!("{} has no tools", one.name),
        many => format!("{} MCP servers have problems", many.len()),
    };
    if alerts && !alert.is_empty() && width >= 80 {
        left = left.add("", "   ").add(&th.warn, alert);
    }
    let mut right = Ln::of("", &st.model).clip((width / 2).max(8));
    if width >= 80 && !st.provider.is_empty() {
        right = right.add("", "  ").add(&th.dim, &st.provider);
    }
    Ln::split(left, right, width)
}

fn tilde(dir: &str) -> String {
    let home = dirs::home_dir().map(|h| h.display().to_string()).unwrap_or_default();
    match dir.strip_prefix(&home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
        _ => dir.to_string(),
    }
}

/// The rule above the prompt, filled as far as the context is used.
fn gauge(st: &Status, th: &Theme, width: usize) -> Ln {
    let at = |n: usize| (n as f64 / st.context_max.max(1) as f64 * width as f64) as usize;
    if st.context_max == 0 || width == 0 {
        return Ln::of(&th.line, "─".repeat(width));
    }
    let full = if st.context_used == 0 { 0 } else { at(st.context_used).clamp(1, width) };
    let tick = (st.compact_at > 0 && st.compact_at < st.context_max).then(|| at(st.compact_at).min(width - 1));
    let near = st.compact_at > 0 && st.context_used >= st.compact_at;
    let fill = if near { &th.warn } else { &th.steel };
    let run = |from: usize, to: usize| {
        let mid = full.clamp(from, to);
        Ln::of(fill, "━".repeat(mid - from)).add(&th.line, "─".repeat(to - mid))
    };
    match tick {
        Some(t) => run(0, t).add(&th.dim, if t < full { "┿" } else { "┼" }).join(run(t + 1, width)),
        None => run(0, width),
    }
}

/// The same rule counting down while a guardrail waits for an answer.
fn countdown(left: Duration, total: Duration, th: &Theme, width: usize) -> Ln {
    let share = left.as_secs_f64() / total.as_secs_f64().max(0.001);
    let n = ((share * width as f64).ceil() as usize).min(width);
    Ln::of(&th.yolo, "━".repeat(n)).add(&th.line, "─".repeat(width - n))
}

/// `context 62k of 200k`
fn context_words(st: &Status, wide: bool) -> String {
    let used = compact_tokens(st.context_used);
    match (st.context_max, wide) {
        (0, true) => format!("context {used}"),
        (0, false) => used,
        (max, true) => format!("context {used} of {}", compact_tokens(max)),
        (max, false) => format!("{used} of {}", compact_tokens(max)),
    }
}

/// Name, what it means and what to do about it: the rows under the helix.
fn facts(st: &Status, th: &Theme, width: usize) -> Vec<Ln> {
    let mode = mode_label(st);
    let says = match mode {
        "yolo" => "Runs everything without asking, except database changes and secrets.",
        "ask" => "Asks before every tool it uses.",
        _ => "Reads only. It cannot edit files or change anything.",
    };
    let mut rows = vec![(mode.to_string(), format!("1;{}", th.mode(mode)), says.to_string(), String::new(), "shift+tab to change")];
    let mut mcp: Vec<_> = st.mcp.iter().collect();
    // Problems first: they are the ones worth reading.
    mcp.sort_by_key(|m| match m.state {
        McpState::Down | McpState::Reachable => 0,
        McpState::Checking => 1,
        McpState::Connected => 2,
        McpState::Disabled => 3,
    });
    const SHOWN: usize = 5;
    for m in mcp.iter().take(SHOWN) {
        let (says, code, todo) = match m.state {
            McpState::Connected => ("Connected.", &th.dim, "/mcp for its tools"),
            McpState::Reachable => ("Running, but its tools did not load.", &th.warn, "/reload to try again"),
            McpState::Checking => ("Connecting.", &th.dim, ""),
            McpState::Down => ("Not answering.", &th.err, "/mcp for the error"),
            McpState::Disabled => ("Turned off.", &th.dim, "/mcp to turn it on"),
        };
        rows.push((m.name.clone(), String::new(), says.into(), code.clone(), todo));
    }
    let name_w = rows.iter().map(|r| display_width(&r.0)).max().unwrap_or(0).clamp(12, 22) + 3;
    let name_w = name_w.min(width / 3);
    // The last column starts at the same cell on every row.
    let todo_w = if width >= 90 { 20 } else { 0 };
    let row = |name: &str, nc: &str, says: &str, sc: &str, todo: &str| {
        let left = Ln::of(nc, truncate_display(name, name_w.saturating_sub(2))).pad(name_w).add(sc, says);
        if todo_w == 0 {
            left.clip(width).pad(width)
        } else {
            left.clip(width - todo_w - 2).pad(width - todo_w).add(&th.dim, todo).pad(width)
        }
    };
    let mut out: Vec<Ln> = rows.iter().map(|(n, nc, s, sc, t)| row(n, nc, s, sc, t)).collect();
    if mcp.len() > SHOWN {
        out.push(row("", "", &format!("{} more MCP servers", mcp.len() - SHOWN), &th.dim, "/mcp to see all"));
    }
    if let Some((key, title)) = &st.recent {
        out.push(Ln::new());
        let key = key.strip_prefix("cli:").unwrap_or(key);
        out.push(row(key, &th.dim, title, "", "/sessions to resume"));
    }
    out
}

/// The empty chat: the helix, then what is armed and what needs attention.
fn start(st: &Status, th: &Theme, width: usize, height: usize) -> Vec<Ln> {
    let facts = facts(st, th, width);
    let room = height.saturating_sub(facts.len() + 4);
    let mut out = vec![Ln::new()];
    if room >= 6 && width >= 50 {
        out.extend(helix(width, room.min(12), th));
        out.extend([Ln::new(), Ln::new()]);
    }
    out.extend(facts);
    out.truncate(height);
    out
}

/// Tool calls line up as a table: what ran, on what, the result, the time.
fn tool_ln(row: &Row, th: &Theme, width: usize) -> Ln {
    let Some(t) = &row.tool else { return Ln::new() };
    let cols = crate::tui::tool_columns(width);
    let code = if row.running {
        th.warn.as_str()
    } else if row.scope == Scope::ToolFail {
        th.err.as_str()
    } else if t.changes {
        th.ok.as_str()
    } else {
        th.dim.as_str()
    };
    let time = match t.started {
        Some(at) => crate::tui::fmt_elapsed(at.elapsed()),
        None => t.time.clone(),
    };
    let right = |s: &str, w: usize| {
        let s = truncate_display(s, w);
        format!("{}{s}", " ".repeat(w.saturating_sub(display_width(&s))))
    };
    let mut ln = Ln::of(code, truncate_display(&t.verb, cols.verb - 1)).pad(cols.verb);
    ln = ln.add("", truncate_display(&t.target, cols.target)).pad(cols.verb + cols.target);
    let result_code = if row.scope == Scope::ToolFail { &th.err } else { &th.dim };
    if cols.result > 0 {
        ln = ln.add("", "  ").add(result_code, right(&t.result, cols.result));
    }
    ln.add("", "  ").add(if row.running { &th.warn } else { &th.dim }, right(&time, cols.time))
}

/// One row of a diff, `width` cells: number, sign and code, on a background
/// that says added or removed and is stronger under the words that changed.
fn diff_ln(row: &DiffRow, th: &Theme, width: usize) -> Ln {
    let (gutter, bg) = match row.kind {
        Kind::Add => (&th.add, Some(&th.add_bg)),
        Kind::Del => (&th.del, Some(&th.del_bg)),
        Kind::Same => (&th.dim, None),
        Kind::Gap => (&th.line, None),
    };
    let mut ln = Ln::of(gutter, &row.gutter);
    for p in &row.pieces {
        let syntax = match p.tok {
            Tok::Plain => "",
            Tok::Str => &th.string,
            Tok::Keyword => &th.keyword,
            Tok::Call => &th.call,
            Tok::Comment => &th.dim,
        };
        let code = match bg {
            None => syntax.to_string(),
            Some((line, _)) if line.is_empty() => format!("{gutter}{}", if p.hot { ";7" } else { "" }),
            // Changed words and removed lines stay plain: the background is
            // the message there, and it needs the contrast.
            Some((_, word)) if p.hot => format!("{};{word}", th.text),
            Some((line, _)) if syntax.is_empty() || row.kind == Kind::Del => format!("{};{line}", th.text),
            Some((line, _)) => format!("{syntax};{line}"),
        };
        ln = ln.add(&code, &p.text);
    }
    let ln = ln.clip(width);
    let gap = " ".repeat(width.saturating_sub(ln.width()));
    ln.add(if bg.is_some() { gutter } else { "" }, gap)
}

/// One log row, exactly `width` cells plus the margins.
fn log_line(row: &Row, th: &Theme, width: usize) -> String {
    let margin = " ".repeat(MARGIN);
    if row.tool.is_some() {
        return format!("{margin}{}{margin}", tool_ln(row, th, width).clip(width).pad(width).paint(th));
    }
    if let Some(d) = &row.diff {
        return format!("{margin}{}{margin}", diff_ln(d, th, width).paint(th));
    }
    if row.scope == Scope::User {
        // The band reaches one cell past the text on both sides, so the
        // prompt itself still lines up with the answer under it.
        let text = truncate_display(&row.text, width);
        let gap = " ".repeat(width.saturating_sub(display_width(&text)));
        return format!(" {} ", th.paint(&th.band, &format!(" {text}{gap} ")));
    }
    if row.output {
        let text = truncate_display(&row.text, width);
        return format!("{margin}{}{margin}", Ln::of(&th.dim, text).pad(width).paint(th));
    }
    let code = match row.scope {
        _ if row.heading => "1",
        Scope::Assistant | Scope::User => "",
        Scope::Code => &th.steel,
        Scope::Error | Scope::ToolFail => &th.err,
        Scope::Tool => &th.ok,
        _ => &th.dim,
    };
    let mut ln = Ln::new();
    for s in &row.spans {
        ln = match s {
            Span::Plain(s) => ln.add(code, s),
            Span::Bold(s) => ln.add("1", s),
            Span::Code(s) => ln.add(&th.code, s),
        };
    }
    format!("{margin}{}{margin}", ln.clip(width).pad(width).paint(th))
}

/// What Enter and Ctrl+S typed during this turn will do.
fn waiting(t: &Transcript, st: &Status, th: &Theme, width: usize) -> Vec<Ln> {
    let row = |name: &str, code: &str, text: &str, when: &str| {
        Ln::split(
            Ln::of(code, name).pad(9).add("", text),
            Ln::of(&th.dim, if width >= 70 { when } else { "" }),
            width,
        )
    };
    let mut out = Vec::new();
    match t.steer_pending() {
        0 => {}
        1 => out.push(row("steer", &th.ask, &st.steer_preview, "read at the next step")),
        n => out.push(row("steer", &th.ask, &format!("{} and {} more", st.steer_preview, n - 1), "read at the next step")),
    }
    let queued = t.queued_list();
    const SHOWN: usize = 3;
    for (i, q) in queued.iter().take(SHOWN).enumerate() {
        let text = q.split_whitespace().collect::<Vec<_>>().join(" ");
        let when = if i == 0 { "runs after this turn" } else { "" };
        out.push(row(if i == 0 { "queued" } else { "" }, &th.steel, &text, when));
    }
    if queued.len() > SHOWN {
        out.push(row("", "", &format!("and {} more", queued.len() - SHOWN), "/queue to see all"));
    }
    out
}

fn keys(th: &Theme, width: usize) -> Vec<Ln> {
    let list = [
        ("shift+tab", "permission"),
        (tools_key_label(), "tool output"),
        ("pgup pgdn", "scroll"),
        ("enter", "send, or queue"),
        ("ctrl+s", "steer this turn"),
        ("esc", "stop"),
        ("shift+enter", "new line"),
        ("alt+\u{2190} alt+\u{2192}", "jump a word"),
        ("ctrl+u", "clear the prompt"),
        ("up down", "older prompts"),
        ("ctrl+c", "quit"),
        ("f2", "mouse: scroll / select"),
        ("ctrl+p", "hide keys"),
    ];
    let cols = (width / 34).clamp(1, 4);
    let rows = list.len().div_ceil(cols);
    let cell = width / cols;
    let mut out = Vec::new();
    for r in 0..rows {
        let mut ln = Ln::new();
        for c in 0..cols {
            if let Some((key, what)) = list.get(c * rows + r) {
                ln = ln.pad(c * cell).add("", *key).pad(c * cell + 14).add(&th.dim, *what);
            }
        }
        out.push(ln.clip(width));
    }
    out
}

/// True when the grouped menu fits; smaller terminals get a scrolling list.
fn menu_fits(cols: usize, rows: usize) -> bool {
    cols >= 84 && rows >= 26
}

/// Every command at once, by topic. Typing narrows it: the rest fades.
fn menu(c: &Completion, th: &Theme, width: usize) -> Vec<Ln> {
    let cell = width / SLASH_GROUPS.len();
    let groups: Vec<Vec<_>> =
        SLASH_GROUPS.iter().map(|g| SLASH_COMMANDS.iter().filter(|s| s.group == *g).collect()).collect();
    let tall = groups.iter().map(Vec::len).max().unwrap_or(0);
    let selected = c.current().map(|s| s.name);
    let mut head = Ln::new();
    for (i, g) in SLASH_GROUPS.iter().enumerate() {
        head = head.pad(i * cell).add(&th.dim, g);
    }
    let mut out = vec![head];
    for r in 0..tall {
        let mut ln = Ln::new();
        for (i, g) in groups.iter().enumerate() {
            let Some(s) = g.get(r) else { continue };
            let name = s.command();
            let hit = c.items.iter().any(|x| x.name == s.name);
            ln = ln.pad(i * cell);
            ln = if selected == Some(s.name) {
                let mark = if th.color { "" } else { " <" };
                let text = format!("{name}{mark}");
                let gap = " ".repeat((cell - 2).saturating_sub(display_width(&text)));
                ln.add(&th.select, format!("{text}{gap}"))
            } else {
                ln.add(if hit { "" } else { &th.faint }, name)
            };
        }
        out.push(ln);
    }
    out.push(Ln::new());
    if let Some(s) = c.current() {
        let desc: String = s.desc.chars().take(1).flat_map(char::to_uppercase).chain(s.desc.chars().skip(1)).collect();
        // `[plan|ask|yolo]` reads better as plain words.
        let args = if s.args.contains(['<', ' ']) { s.args.to_string() } else { s.args.replace(['[', ']'], "").replace('|', "  ") };
        out.push(Ln::split(Ln::of("", desc), Ln::of(&th.dim, args), width));
    }
    out
}

fn list_row(text: Ln, selected: bool, th: &Theme, width: usize) -> Ln {
    if !selected {
        return text.clip(width);
    }
    let plain: String = text.0.iter().map(|(_, t)| t.as_str()).collect();
    let mark = if th.color { "" } else { "> " };
    let w = width - mark.len();
    Ln::of(&th.select, format!("{mark}{}", Ln::of("", plain).clip(w).pad(w).0.iter().map(|(_, t)| t.as_str()).collect::<String>()))
}

fn menu_list(c: &Completion, th: &Theme, width: usize) -> Vec<Ln> {
    c.visible()
        .into_iter()
        .map(|(s, sel)| list_row(Ln::of("", s.command()).pad(15).add(&th.dim, s.desc), sel, th, width))
        .collect()
}

fn picker_list(p: &Picker, th: &Theme, width: usize, max: usize) -> Vec<Ln> {
    if p.items.is_empty() {
        return vec![Ln::of(&th.dim, format!("Nothing matches \u{201c}{}\u{201d}. Backspace widens the search.", p.query)).clip(width)];
    }
    p.visible_in(max).into_iter().map(|(t, sel)| list_row(Ln::of("", crate::tui::strip_ansi(&t)), sel, th, width)).collect()
}

// ---------------------------------------------------------------- approval

/// A tool call waiting for a yes or no.
#[derive(Clone, Debug)]
pub struct Ask {
    pub question: String,
    title: String,
    meta: String,
    note: String,
    /// The command, address or arguments in full; empty when a diff says it.
    detail: String,
    diff: Option<FileDiff>,
    pub guardrail: bool,
    /// When it answers itself, how long it had, and with what.
    pub deadline: Option<(Instant, Duration)>,
    pub default_allow: bool,
    /// Rows scrolled down in a body taller than its room.
    pub scroll: usize,
}

impl Ask {
    pub fn new(req: &ApprovalRequest) -> Ask {
        let target = req.summary.strip_prefix(&format!("{}: ", req.tool)).unwrap_or(&req.summary).to_string();
        let created = req.diff.as_ref().is_some_and(|d| d.created);
        let file = Path::new(&target).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or(target.clone());
        let mut question = match req.tool.as_str() {
            "bash" => "Run it?".to_string(),
            "read_file" => format!("Read {file}?"),
            "write_file" if created => format!("Create {file}?"),
            "write_file" | "edit_file" => format!("Edit {file}?"),
            "web_fetch" => "Open it?".to_string(),
            "remember" => "Save it?".to_string(),
            _ => "Use it?".to_string(),
        };
        let mut title = match req.tool.as_str() {
            "bash" => "Shell command".to_string(),
            "read_file" | "write_file" | "edit_file" => target.clone(),
            "web_fetch" => "Web address".to_string(),
            "remember" => "Memory note".to_string(),
            other => match other.strip_prefix("mcp__").and_then(|t| t.split_once("__")) {
                Some((server, tool)) => format!("{tool} from {server}"),
                None => other.to_string(),
            },
        };
        let on_file = matches!(req.tool.as_str(), "read_file" | "write_file" | "edit_file");
        let mut note = String::new();
        let mut detail = if on_file {
            String::new()
        } else if req.detail.is_empty() {
            target.clone()
        } else {
            req.detail.clone()
        };
        if req.guardrail || req.credential {
            title = if req.credential {
                note = "Allow it only if you asked for this secret. Allowing covers this call only.".into();
                "This touches credentials".into()
            } else {
                note = "Helix always stops here, even in yolo. Allowing covers this call only.".into();
                if on_file { "This changes a database file".into() } else { "This changes a database".into() }
            };
            if on_file {
                detail = format!("{} {target}", if req.tool == "read_file" { "read" } else { "write" });
                question = "Allow it?".into();
            }
        }
        let meta = match &req.diff {
            Some(d) if d.created => plural(d.added, "new line"),
            Some(d) if d.added + d.removed == 0 => "no changes".into(),
            Some(d) => format!("+{} -{}", d.added, d.removed),
            None => String::new(),
        };
        let deadline = (req.guardrail && req.timeout_secs > 0).then(|| {
            let total = Duration::from_secs(req.timeout_secs);
            (Instant::now() + total, total)
        });
        Ask {
            question,
            title,
            meta,
            note,
            detail,
            diff: req.diff.clone().filter(|_| !req.credential),
            guardrail: req.guardrail,
            deadline,
            default_allow: req.default_allow,
            scroll: 0,
        }
    }

    fn body(&self, th: &Theme, width: usize) -> Vec<Ln> {
        if let Some(d) = &self.diff {
            // Wrapped, never clipped: what is approved is what is shown.
            return d.rows(width, usize::MAX).0.iter().map(|r| diff_ln(r, th, width)).collect();
        }
        if self.detail.is_empty() {
            return Vec::new();
        }
        wrap_line(&self.detail, width.saturating_sub(4).max(8))
            .into_iter()
            .map(|l| {
                let gap = " ".repeat(width.saturating_sub(display_width(&l) + 2));
                Ln::of(&th.band, format!("  {l}{gap}"))
            })
            .collect()
    }

    /// Title, as much of the body as fits in `room`, note. Returns the rows
    /// and how far the body can scroll.
    fn block(&self, th: &Theme, width: usize, room: usize) -> (Vec<Ln>, usize) {
        let body = self.body(th, width);
        // Nothing to add to the question: do not say the file name twice.
        if body.is_empty() && self.note.is_empty() && self.question.contains(&format!(" {}?", self.title)) {
            return (Vec::new(), 0);
        }
        let notes: Vec<Ln> =
            if self.note.is_empty() { Vec::new() } else { wrap_line(&self.note, width).iter().map(|l| Ln::of(&th.dim, l)).collect() };
        let fit = room.saturating_sub(1 + notes.len()).max(1);
        let most = body.len().saturating_sub(fit);
        let from = self.scroll.min(most);
        let below = body.len().saturating_sub(from + fit);
        let meta = if most > 0 {
            let place = if below > 0 { format!("{} below", plural(below, "more line")) } else { "end".into() };
            if self.meta.is_empty() { place } else { format!("{}   {place}", self.meta) }
        } else {
            self.meta.clone()
        };
        let code = if most > 0 && below > 0 { &th.warn } else { &th.dim };
        let mut out = vec![Ln::split(Ln::of("1", &self.title), Ln::of(code, meta), width)];
        out.extend(body.into_iter().skip(from).take(fit));
        out.extend(notes);
        (out, most)
    }

    fn left(&self) -> Option<Duration> {
        self.deadline.map(|(at, _)| at.saturating_duration_since(Instant::now()))
    }
}

pub fn plural(n: usize, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") }
}

// ---------------------------------------------------------------- the frame

pub struct View<'a> {
    pub transcript: &'a Transcript,
    pub theme: &'a Theme,
    pub input: &'a InputState,
    /// Show stars instead of the text (API keys).
    pub secret: bool,
    pub completion: &'a Completion,
    pub picker: Option<&'a Picker>,
    /// `›` for the chat prompt; anything else is a question to label.
    pub prompt: &'a str,
    pub ask: Option<&'a Ask>,
    pub tick: usize,
    /// Esc was pressed once and the turn is still winding down.
    pub stopping: bool,
}

#[derive(Default)]
pub struct Frame {
    pub lines: Vec<String>,
    /// Where the text cursor goes; `None` hides it.
    pub cursor: Option<(u16, u16)>,
    /// Rows shown in the log and the screen row of the first one.
    pub log: Vec<Row>,
    pub log_top: usize,
    pub grid_menu: bool,
    pub ask_scroll_max: usize,
}

pub fn compose(v: &View, cols: usize, rows: usize) -> Frame {
    let th = v.theme;
    let cols = cols.max(20);
    let rows = rows.max(8);
    let width = cols - 2 * MARGIN;
    let tall = rows >= 24;
    let wide = width >= 66;
    let st = v.transcript.status();
    let mode = mode_label(&st).to_string();
    let busy = v.transcript.is_busy();
    let mut f = Frame::default();

    // ---- prompt rows
    let chat = v.prompt.is_empty() || v.prompt == "\u{203a}";
    let label = if chat {
        if th.color { Ln::of(th.on_mode(&mode), format!(" {mode} ")) } else { Ln::of("", format!("[{mode}]")) }
    } else {
        Ln::of("1", truncate_display(v.prompt, width / 2))
    };
    let label_w = label.width() + 1;
    let pad = input_pad_rows(rows);
    let mut prompt_rows: Vec<Ln> = Vec::new();
    let mut cursor = None; // (row inside prompt_rows, col)
    if let Some(ask) = v.ask {
        let main = if ask.guardrail { ("n", "deny", "y", "allow once") } else { ("y", "allow", "n", "deny") };
        let (first, second) = (
            Ln::of(th.on_mode(&mode), format!(" {} ", main.0)).add("", format!(" {}", main.1)),
            Ln::of(&th.key, format!(" {} ", main.2)).add("", format!(" {}", main.3)),
        );
        let keys = first.add("", "   ").join(second);
        let room = width.saturating_sub(label_w + keys.width() + 3);
        prompt_rows.push(
            label.add("", " ").add("", truncate_display(&ask.question, room)).add("", "   ").join(keys).clip(width),
        );
    } else {
        let shown = match v.picker {
            Some(p) => InputState { cursor: p.query.len(), buf: p.query.clone() },
            None if v.secret => {
                let at = v.input.cursor.min(v.input.buf.len());
                InputState { buf: "*".repeat(v.input.buf.chars().count()), cursor: v.input.buf[..at].chars().count() }
            }
            None => v.input.clone(),
        };
        // One cell stays free for the cursor after the last character.
        let text_w = width.saturating_sub(label_w + 1).max(4);
        let (lines, row, col) = input_rows(&shown, text_w);
        let h = lines.len().min(INPUT_MAX_ROWS).min(input_max_rows(rows));
        let top = input_window_start(lines.len(), row, h);
        for r in 0..h {
            let lead = if r == 0 { label.clone().add("", " ") } else { Ln::new().pad(label_w) };
            prompt_rows.push(lead.add("", lines.get(top + r).map(String::as_str).unwrap_or("")));
        }
        if shown.buf.is_empty() && chat && v.picker.is_none() {
            let hint = if busy { "Type the next message, or steer this turn" } else { "Ask anything, or type / for commands" };
            prompt_rows[0] = label.add("", " ").add(&th.dim, hint).clip(width);
        }
        cursor = Some((row - top, (label_w + col).min(width - 1)));
    }

    // ---- everything between the log and the gauge
    let bottom = 1 + pad + prompt_rows.len() + pad + 1;
    // Header, a gap on tall terminals, and at least three log rows.
    let top = if tall { 2 } else { 1 };
    let room = rows.saturating_sub(bottom + top + 3);
    let mut block: Vec<Ln> = Vec::new();
    if let Some(ask) = v.ask {
        let (b, most) = ask.block(th, width, room.saturating_sub(1).max(2));
        block = b;
        f.ask_scroll_max = most;
    } else if let Some(p) = v.picker {
        block = picker_list(p, th, width, list_picker_rows_for(rows, p.items.len().max(1)));
    } else if v.completion.is_open() {
        f.grid_menu = menu_fits(cols, rows);
        block = if f.grid_menu { menu(v.completion, th, width) } else { menu_list(v.completion, th, width) };
    } else {
        if busy {
            let (word, since) = v.transcript.working_now();
            let strip = strand(v.tick, if width >= 50 { STRAND_CELLS } else { 4 });
            let left = Ln::of(&th.steel, strip).add("", "  ").add("", word).add("", "  ").add(&th.dim, since);
            let right = if v.stopping {
                Ln::of(&th.warn, "stopping, esc again to force")
            } else if v.input.buf.trim().is_empty() {
                Ln::of(&th.dim, "esc to stop")
            } else {
                Ln::of(&th.dim, "ctrl+c clears the prompt")
            };
            block.push(Ln::split(left, right, width));
        }
        let wait = waiting(v.transcript, &st, th, width);
        if !wait.is_empty() {
            if tall && busy {
                block.push(Ln::new());
            }
            block.extend(wait);
        }
        if v.transcript.keys_shown() {
            if tall && !block.is_empty() {
                block.push(Ln::new());
            }
            block.extend(keys(th, width));
        }
    }
    block.truncate(room);
    let gap = usize::from(!block.is_empty() && block.len() < room);

    // ---- log
    let log_h = rows - bottom - top - block.len() - gap;
    let mut snap = v.transcript.snapshot(width, log_h);
    if v.ask.is_some() {
        // The call has not started: it is waiting for this answer.
        for t in snap.rows.iter_mut().filter_map(|r| r.tool.as_mut()).filter(|t| t.started.is_some()) {
            t.started = None;
            t.result = "waiting".into();
        }
    }
    let mut lines: Vec<String> = Vec::with_capacity(rows);
    let blank = " ".repeat(cols);
    let put = |ln: Ln| format!("{0}{1}{0}", " ".repeat(MARGIN), ln.clip(width).pad(width).paint(th));
    let fresh = v.transcript.is_empty() && !busy;
    // The start screen already lists the MCP servers in full.
    lines.push(put(header(&st, th, width, !fresh)));
    if tall {
        lines.push(blank.clone());
    }
    f.log_top = lines.len();
    if fresh {
        lines.extend(start(&st, th, width, log_h).into_iter().map(&put));
    } else {
        lines.extend(snap.rows.iter().take(log_h).map(|r| log_line(r, th, width)));
    }
    lines.resize(f.log_top + log_h, blank.clone());
    if gap == 1 {
        lines.push(blank.clone());
    }
    lines.extend(block.into_iter().map(&put));
    f.log = snap.rows;

    // ---- gauge, prompt, hints
    let left = v.ask.and_then(Ask::left);
    lines.push(put(match (left, v.ask.and_then(|a| a.deadline)) {
        (Some(left), Some((_, total))) => countdown(left, total, th, width),
        _ => gauge(&st, th, width),
    }));
    lines.extend(std::iter::repeat_n(blank.clone(), pad));
    if let Some((r, c)) = cursor {
        f.cursor = Some(((MARGIN + c) as u16, (lines.len() + r) as u16));
    }
    lines.extend(prompt_rows.into_iter().map(&put));
    lines.extend(std::iter::repeat_n(blank, pad));

    let typed = !v.input.buf.is_empty();
    let hint = if let Some(ask) = v.ask {
        match left {
            Some(d) => {
                let what = if ask.default_allow { "Allowed" } else { "Denied" };
                format!("{what} in {}s if you do not answer", d.as_secs_f64().ceil() as u64)
            }
            None if f.ask_scroll_max > 0 => "pgup pgdn scroll".into(),
            None => "esc deny".into(),
        }
    } else if v.picker.is_some() {
        "type to filter   \u{2191}\u{2193} move   enter pick   esc close".into()
    } else if v.completion.is_open() {
        let arrows = if f.grid_menu { "arrows" } else { "\u{2191}\u{2193}" };
        format!("{arrows} move   tab fill   enter run   esc close")
    } else if snap.scroll > 0 {
        format!("{} below   pgdn", plural(snap.scroll, "row"))
    } else if busy && typed {
        "enter queue   ctrl+s steer".into()
    } else if typed {
        "enter send   shift+enter new line".into()
    } else if !chat {
        "enter confirm   ctrl+c cancel".into()
    } else if v.transcript.has_tools() && !fresh {
        format!("{} tool output   ctrl+p keys", tools_key_label())
    } else {
        "ctrl+p keys".into()
    };
    let right = match v.picker {
        Some(p) if !p.items.is_empty() => format!("{} of {}", p.selected + 1, p.items.len()),
        Some(_) => String::new(),
        None => {
            let mut s = context_words(&st, wide);
            if fresh && wide && st.compact_at > 0 && !v.completion.is_open() {
                s.push_str(&format!(", summarised at {}", compact_tokens(st.compact_at)));
            }
            s
        }
    };
    lines.push(put(Ln::split(Ln::of(&th.dim, hint), Ln::of(&th.dim, right), width)));
    f.lines = lines;
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{strip_ansi, McpLine};

    fn theme() -> Theme {
        Theme::new(true, Depth::True, false)
    }

    fn chat() -> Transcript {
        let t = Transcript::new();
        t.set_status("round-robin", "openai_compat", "ask");
        t.set_location("/srv/cafe", "cli:chat-51");
        t.set_context(62_000, 200_000, 160_000);
        t
    }

    struct Case<'a> {
        t: &'a Transcript,
        th: Theme,
        input: InputState,
        completion: Completion,
        picker: Option<Picker>,
        ask: Option<Ask>,
        prompt: &'a str,
    }

    fn case(t: &Transcript) -> Case<'_> {
        Case { t, th: theme(), input: InputState::default(), completion: Completion::default(), picker: None, ask: None, prompt: "\u{203a}" }
    }

    impl Case<'_> {
        fn typed(mut self, s: &str) -> Self {
            self.input = InputState { buf: s.into(), cursor: s.len() };
            self.completion.refresh(s);
            self
        }

        fn frame(&self, cols: usize, rows: usize) -> Frame {
            let v = View {
                transcript: self.t,
                theme: &self.th,
                input: &self.input,
                secret: false,
                completion: &self.completion,
                picker: self.picker.as_ref(),
                prompt: self.prompt,
                ask: self.ask.as_ref(),
                tick: 3,
                stopping: false,
            };
            compose(&v, cols, rows)
        }

        fn screen(&self, cols: usize, rows: usize) -> Vec<String> {
            self.frame(cols, rows).lines.iter().map(|l| strip_ansi(l)).collect()
        }
    }

    fn has(screen: &[String], what: &str) -> bool {
        screen.iter().any(|l| l.contains(what))
    }

    fn request(tool: &str, summary: &str) -> ApprovalRequest {
        ApprovalRequest {
            tool: tool.into(),
            summary: format!("{tool}: {summary}"),
            reason: String::new(),
            credential: false,
            guardrail: false,
            timeout_secs: 0,
            default_allow: false,
            detail: summary.into(),
            diff: None,
        }
    }

    #[test]
    fn every_frame_fills_the_terminal_exactly() {
        let empty = chat();
        empty.set_mcp(
            (0..8).map(|i| McpLine { name: format!("server-with-a-long-name-{i}"), state: McpState::Reachable }).collect(),
        );
        empty.set_recent(Some(("cli:chat-50".into(), "make a site for my cafe".into())));
        let full = chat();
        full.push("tolong perbaiki 日本語の説明 dan sisanya ya", Scope::User);
        full.push("Label: a **bold** reply\n| a | b |\n|---|---|\n| 1 | 2 |", Scope::Assistant);
        for i in 0..9 {
            full.tool_started("bash", &format!("echo {i} {}", "long ".repeat(30)));
            full.tool_finished("bash", i % 2 == 0, "ok", "out\ttab\n\u{1b}[31mred", None);
        }
        let mut d = crate::diff::diff(
            "\tif (a) {\n日本語 \u{1b}[31mred = 'x'\n",
            &format!("\tif (b) {{\n日本語 \u{1b}[32mred = 'y' {}\nnew\r\n", "説明 ".repeat(60)),
        );
        d.code = true;
        full.tool_started("edit_file", "a.php");
        full.tool_finished("edit_file", true, "ok", "ok", Some(d));
        full.toggle_keys();
        full.set_busy(true);
        full.tool_started("bash", &"very long command ".repeat(30));
        full.push_queued("one\ntwo".into());
        full.note_steer("use rupiah");

        let mut long = request("bash", &"sqlite3 orders.db 'DELETE FROM orders' && ".repeat(40));
        long.guardrail = true;
        long.timeout_secs = 30;
        let picker = Picker::new((0..40).map(|i| format!("model number {i}")).collect());
        for t in [&empty, &full] {
            let cases = [
                case(t),
                case(t).typed("/"),
                case(t).typed("/re"),
                case(t).typed(&"a long prompt ".repeat(40)),
                Case { ask: Some(Ask::new(&long)), ..case(t) },
                Case { picker: Some(picker.clone()), prompt: "Model", ..case(t) },
            ];
            for (n, c) in cases.iter().enumerate() {
                for cols in [20, 28, 40, 59, 60, 80, 84, 120, 200] {
                    for rows in [8, 10, 16, 23, 24, 26, 34, 60] {
                        let f = c.frame(cols, rows);
                        assert_eq!(f.lines.len(), rows, "case {n} at {cols}x{rows}");
                        for l in &f.lines {
                            assert_eq!(display_width(l), cols, "case {n} at {cols}x{rows}: {:?}", strip_ansi(l));
                        }
                        if let Some((x, y)) = f.cursor {
                            assert!((x as usize) < cols && (y as usize) < rows, "case {n} at {cols}x{rows}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn start_screen_says_what_is_armed_and_what_is_broken() {
        let t = chat();
        t.set_status("round-robin", "openai_compat", "yolo");
        t.set_mcp(vec![
            McpLine { name: "rea".into(), state: McpState::Connected },
            McpLine { name: "agentmemory".into(), state: McpState::Reachable },
        ]);
        t.set_recent(Some(("cli:chat-50".into(), "make a site for my cafe".into())));
        let s = case(&t).screen(120, 34);
        assert!(has(&s, "Runs everything without asking"), "{s:#?}");
        let at = |what: &str| s.iter().position(|l| l.contains(what)).unwrap();
        assert!(at("its tools did not load") < at("Connected."), "problems first");
        assert!(has(&s, "/reload to try again") && has(&s, "make a site for my cafe"));
        assert!(has(&s, "\u{2588}"), "the helix is drawn");
        assert!(has(&s, "context 62k of 200k, summarised at 160k"));
        assert!(s[0].contains("chat-51") && !s[0].contains("cli:") && s[0].contains("round-robin"));
        assert!(!has(&case(&t).screen(120, 14), "\u{2588}\u{2588}"), "no room: facts only");
        t.push("hi", Scope::User);
        assert!(!has(&case(&t).screen(120, 34), "Runs everything"), "gone once the chat starts");
        assert!(case(&t).screen(120, 34)[0].contains("agentmemory has no tools"), "the header keeps the warning");
    }

    #[test]
    fn gauge_fills_with_the_context_and_marks_the_summary_point() {
        let th = theme();
        let mut st = Status { context_used: 50, context_max: 100, compact_at: 80, ..Status::default() };
        let show = |st: &Status| strip_ansi(&gauge(st, &th, 10).paint(&th));
        assert_eq!(show(&st), "━━━━━───┼─");
        st.context_used = 90;
        assert_eq!(show(&st), "━━━━━━━━┿─");
        st.context_used = 1;
        assert_eq!(show(&st), "━───────┼─", "any use shows");
        st.context_used = 500;
        assert_eq!(display_width(&show(&st)), 10, "over the window stays inside");
        st.context_max = 0;
        assert_eq!(show(&st), "──────────");
        assert_eq!(context_words(&st, true), "context 500", "no window known: no share claimed");
    }

    #[test]
    fn an_edit_shows_its_diff_and_one_key_answers() {
        let t = chat();
        t.push("rupiah", Scope::User);
        let mut req = request("edit_file", "site/index.html");
        req.detail.clear();
        req.diff = Some(crate::diff::diff("<li>18000</li>\n", "<li>Rp18.000</li>\n"));
        let s = Case { ask: Some(Ask::new(&req)), ..case(&t) }.screen(100, 30);
        assert!(has(&s, "site/index.html") && has(&s, "+1 -1"), "{s:#?}");
        assert!(has(&s, "-  <li>18000</li>") && has(&s, "+  <li>Rp18.000</li>"), "{s:#?}");
        assert!(has(&s, "Edit index.html?    y  allow    n  deny"), "{s:#?}");
    }

    #[test]
    fn a_long_command_never_hides_that_there_is_more() {
        let t = chat();
        let cmd = (0..60).map(|i| format!("step {i}")).collect::<Vec<_>>().join("\n");
        let mut ask = Ask::new(&request("bash", &cmd));
        let first = Case { ask: Some(ask.clone()), ..case(&t) };
        let f = first.frame(80, 24);
        assert!(f.ask_scroll_max > 0);
        assert!(has(&first.screen(80, 24), "more lines below"));
        ask.scroll = f.ask_scroll_max;
        assert!(has(&Case { ask: Some(ask), ..case(&t) }.screen(80, 24), "step 59"));
    }

    #[test]
    fn guardrail_leads_with_deny_and_counts_down() {
        let t = chat();
        t.set_status("m", "p", "yolo");
        let mut req = request("bash", "sqlite3 orders.db 'DELETE FROM orders'");
        req.guardrail = true;
        req.timeout_secs = 30;
        let s = Case { ask: Some(Ask::new(&req)), ..case(&t) }.screen(100, 30);
        assert!(has(&s, "This changes a database") && has(&s, "DELETE FROM orders"), "{s:#?}");
        assert!(has(&s, "Run it?    n  deny    y  allow once"), "{s:#?}");
        assert!(has(&s, "Denied in 30s if you do not answer"), "{s:#?}");
    }

    #[test]
    fn credentials_are_named_but_their_content_is_not_shown() {
        let mut req = request("write_file", ".env");
        req.credential = true;
        req.diff = Some(crate::diff::diff("", "KEY=hunter2\n"));
        let t = chat();
        let s = Case { ask: Some(Ask::new(&req)), ..case(&t) }.screen(100, 30);
        assert!(has(&s, "This touches credentials") && has(&s, ".env"));
        assert!(!has(&s, "hunter2"));
    }

    #[test]
    fn menu_groups_commands_and_falls_back_to_a_list() {
        let t = chat();
        t.push("hi", Scope::User);
        let s = case(&t).typed("/re").screen(120, 34);
        for c in SLASH_COMMANDS {
            assert!(has(&s, &c.command()), "{} is on the menu", c.name);
        }
        assert!(has(&s, "Set how long the model thinks"), "the selected command is explained");
        let small = case(&t).typed("/re");
        assert!(!small.frame(70, 24).grid_menu);
        assert!(has(&small.screen(70, 24), "/reasoning") && !has(&small.screen(70, 24), "/queue"));
    }

    #[test]
    fn a_running_turn_shows_its_work_and_what_waits() {
        let t = chat();
        t.push("go", Scope::User);
        t.set_busy(true);
        let s = case(&t).screen(120, 30);
        assert!(has(&s, "Thinking") && has(&s, "esc to stop"), "{s:#?}");
        t.tool_started("edit_file", "site/index.html");
        t.note_steer("prices in rupiah");
        for q in ["a map", "a logo", "a menu", "a footer"] {
            t.push_queued(q.into());
        }
        let s = case(&t).typed("next").screen(120, 34);
        assert!(has(&s, "Editing index.html") && has(&s, "running"), "{s:#?}");
        assert!(has(&s, "prices in rupiah") && has(&s, "a map") && has(&s, "and 1 more"), "{s:#?}");
        assert!(has(&s, "enter queue   ctrl+s steer") && !has(&s, "esc to stop"), "{s:#?}");
        t.set_busy(false);
        assert!(!has(&case(&t).screen(120, 30), "Editing"));
    }

    #[test]
    fn a_finished_edit_shows_its_diff_in_the_log() {
        let t = chat();
        t.tool_started("edit_file", "a.php");
        let mut d = crate::diff::diff("if ($s !== 'old') {\n", "if ($s === 'new') {\n");
        d.code = true;
        t.tool_finished("edit_file", true, "ok", "ok", Some(d));
        let s = case(&t).screen(80, 24);
        assert!(has(&s, "1  -  if ($s !== 'old') {") && has(&s, "1  +  if ($s === 'new') {"), "{s:#?}");
        for light in [false, true] {
            for depth in [Depth::True, Depth::C256, Depth::C16] {
                let th = Theme::new(true, depth, light);
                let raw = Case { th: th.clone(), ..case(&t) }.frame(80, 24).lines;
                let add = raw.iter().find(|l| strip_ansi(l).contains("===")).unwrap();
                let word = if depth == Depth::C16 { "7m".to_string() } else { format!("{}m", th.add_bg.1) };
                assert!(add.contains(&format!("{word}new")), "{depth:?} {light}: {add:?}");
                let shades = [&th.add_bg.0, &th.add_bg.1, &th.del_bg.0, &th.del_bg.1];
                let distinct: std::collections::HashSet<_> = shades.iter().collect();
                assert!(depth == Depth::C16 || distinct.len() == 4, "{depth:?} {light}: {shades:?}");
            }
        }
    }

    #[test]
    fn works_without_colour() {
        let t = chat();
        let th = Theme::new(false, Depth::C16, false);
        let c = Case { th: th.clone(), ..case(&t).typed("/re") };
        let raw = c.frame(120, 34).lines;
        assert!(raw.iter().all(|l| !l.contains('\u{1b}')));
        assert!(has(&raw, "[ask]") && has(&raw, "/reasoning <"), "{raw:#?}");
    }

    #[test]
    fn colours_follow_what_the_terminal_can_do() {
        assert_eq!(depth_from("truecolor", "xterm"), Depth::True);
        assert_eq!(depth_from("", "xterm-ghostty"), Depth::True);
        assert_eq!(depth_from("", "xterm-256color"), Depth::C256);
        assert_eq!(depth_from("", "linux"), Depth::C16);
        assert!(light_from("", "0;15") && !light_from("", "15;0") && !light_from("", ""));
        assert!(light_from("light", "15;0") && !light_from("dark", "0;15"));
        assert_eq!(paint_code(38, (255, 0, 0), Depth::C256), "38;5;196");
        assert_eq!(paint_code(48, (38, 41, 48), Depth::C256), "48;5;235");
    }
}
