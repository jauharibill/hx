use crate::agent::AgentEvent;
use crate::config::ResolvedModel;
use crate::engine::Engine;
use crate::guard::{self, PermissionMode};
use crate::model::Part;
use crate::{setup, update};
use anyhow::Result;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};

type LineReader = Lines<BufReader<Stdin>>;

struct Entry {
    label: String,
    preset_name: Option<String>,
    model_id: String,
    resolved: ResolvedModel,
}

pub async fn run(engine: Engine, session: Option<String>, model: Option<String>) -> Result<()> {
    let key = format!("cli:{}", session.as_deref().unwrap_or("default"));
    let current = engine.cfg.resolve(model.as_deref())?;
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    // Full-screen log box when attached to a terminal; plain lines when piped/CI.
    let transcript = crate::tui::Transcript::new();
    let title = format!("hx chat · {} · {}", key, current.describe());
    let live = if std::io::stdout().is_terminal() {
        Some(crate::tui::Live::start(transcript.clone(), color, title)?)
    } else {
        None
    };
    let mut repl = Repl {
        engine,
        lines: Arc::new(tokio::sync::Mutex::new(BufReader::new(tokio::io::stdin()).lines())),
        key,
        current,
        color,
        pending_images: Vec::new(),
        pending_names: Vec::new(),
        transcript,
        live,
    };
    repl.banner();
    let res = repl.main_loop().await;
    if let Some(live) = repl.live.as_mut() {
        let _ = live.draw_once("");
        live.shutdown();
    }
    res
}

struct Repl {
    engine: Engine,
    lines: Arc<tokio::sync::Mutex<LineReader>>,
    key: String,
    current: ResolvedModel,
    color: bool,
    /// Images attached with `/image`, sent with the next message.
    pending_images: Vec<Part>,
    /// Human-readable source paths of `pending_images`.
    pending_names: Vec<String>,
    /// Log sink shared with the renderer.
    transcript: crate::tui::Transcript,
    /// Present only when stdout is a terminal.
    live: Option<crate::tui::Live>,
}

impl Repl {
    /// Emit one log line to the transcript (TUI) or straight to stdout (piped).
    fn say(&self, line: impl Into<String>) {
        let line = line.into();
        self.transcript.push(line.clone(), None);
        if self.live.is_none() {
            println!("{line}");
        }
    }

    fn banner(&self) {
        self.say(format!("{}", self.paint("1", "hx chat")));
        self.say(format!("  {} {}", self.paint("2", "session"), self.key));
        self.say(format!("  {} {}", self.paint("2", "model  "), self.current.describe()));
        self.say(format!("  {} {}", self.paint("2", "mode   "), self.engine.mode()));
        self.say(format!("  {}", self.paint("2", "/help commands · /menu menu · /model switch model · /mode guardrails")));
        self.say("");
    }

    fn paint(&self, code: &str, text: &str) -> String {
        paint(self.color, code, text)
    }

    async fn main_loop(&mut self) -> Result<()> {
        loop {
            if self.live.is_none() {
                print!("\n{} ", self.paint("36", "›"));
                std::io::stdout().flush()?;
            }
            let next = self.read_input("›").await?;
            let line = match next {
                crate::tui::PromptResult::Line(l) => l,
                // Ctrl-C at an idle prompt leaves the chat.
                crate::tui::PromptResult::Interrupted => {
                    self.say("");
                    self.say("bye");
                    break;
                }
                crate::tui::PromptResult::Eof => break,
            };
            let input = line.trim().to_string();
            if input.is_empty() {
                continue;
            }
            if let Some(rest) = input.strip_prefix('/') {
                // A pasted absolute image path starts with `/` too — attach it instead.
                if matches!(
                    crate::image::single_path_hint(&input, &self.engine.workdir),
                    crate::image::PathHint::Single(_)
                ) {
                    self.do_turn(&input).await;
                    continue;
                }
                let trimmed = rest.trim_start();
                let (cmd, arg) = trimmed
                    .split_once(|c: char| c.is_whitespace())
                    .map(|(a, b)| (a, b.trim()))
                    .unwrap_or((trimmed, ""));
                if !self.handle_slash(cmd, arg).await? {
                    break;
                }
                continue;
            }
            self.do_turn(&input).await;
        }
        Ok(())
    }

    async fn prompt(&mut self, label: &str) -> Result<Option<String>> {
        match self.read_input(label.trim_end()).await? {
            crate::tui::PromptResult::Line(l) => Ok(Some(l.trim().to_string())),
            crate::tui::PromptResult::Interrupted => Ok(Some(String::new())),
            crate::tui::PromptResult::Eof => Ok(None),
        }
    }

    /// Read one line: through the TUI when active, otherwise from piped stdin.
    async fn read_input(&mut self, label: &str) -> Result<crate::tui::PromptResult> {
        if let Some(live) = self.live.as_mut() {
            return live.read_line(label, None).await;
        }
        print!("{label} ");
        std::io::stdout().flush()?;
        let next = { self.lines.lock().await.next_line().await? };
        Ok(match next {
            Some(l) => crate::tui::PromptResult::Line(l),
            None => crate::tui::PromptResult::Eof,
        })
    }

    async fn handle_slash(&mut self, cmd: &str, arg: &str) -> Result<bool> {
        match cmd {
            "quit" | "exit" | "q" => {
                self.say("bye");
                return Ok(false);
            }
            "help" | "h" | "?" => self.print_help(),
            "menu" | "m" => {
                if self.menu().await? {
                    return Ok(false);
                }
            }
            "model" => {
                if arg.is_empty() {
                    self.pick_model().await?;
                } else if arg == "list" {
                    self.print_models();
                } else {
                    self.switch_model(arg);
                }
            }
            "models" => self.print_models(),
            "mode" => self.handle_mode(arg),
            "skills" => self.print_skills(),
            "image" | "images" | "img" => self.attach_image(arg),
            "mcp" => self.print_mcp().await?,
            "new" | "clear" | "reset" => self.reset_session().await?,
            "stats" => self.show_stats().await?,
            "status" | "doctor" => self.print_status(),
            "update" => {
                let check_only = arg.trim() == "check";
                if let Err(e) = update::run(check_only, false).await {
                    self.say(format!("update error: {e:#}"));
                }
            }
            other => self.say(format!("unknown command /{other} (try /help or /menu)")),
        }
        Ok(true)
    }

    fn attach_image(&mut self, arg: &str) {
        let raw = arg.trim().trim_matches(|c| c == '"' || c == '\'');
        if raw.is_empty() {
            self.print_images();
            return;
        }
        if matches!(raw, "clear" | "reset" | "none") {
            self.pending_images.clear();
            self.pending_names.clear();
            self.say("images cleared");
            return;
        }
        let path = guard::resolve_path(&self.engine.workdir, raw);
        match crate::image::load(&path, self.engine.cfg.limits.image_max_bytes) {
            Ok(part) => {
                self.pending_images.push(part);
                self.pending_names.push(path.display().to_string());
                self.say(format!("attached image: {} ({} attached, sent with your next message)", path.display(), self.pending_images.len()));
            }
            Err(e) => self.say(format!("image error: {e}")),
        }
    }

    fn print_images(&self) {
        self.say("");
        if self.pending_images.is_empty() {
            self.say("no images attached (use /image <path>)");
            return;
        }
        self.say(format!("attached images ({}):", self.pending_images.len()));
        for name in &self.pending_names {
            self.say(format!("  {name}"));
        }
    }

    fn print_help(&self) {
        self.say("");
        self.say(format!("{}", self.paint("1", "Commands")));
        self.say("  /menu           interactive menu (switch model, stats, update, ...)");
        self.say("  /model          pick a model interactively (presets + provider models)");
        self.say("  /model <name>   switch directly to a preset name or model id");
        self.say("  /models         list current model and configured presets");
        self.say("  /mode [name]    show or switch guardrail mode (plan | permission | full-access)");
        self.say("  /skills         list discovered skills");
        self.say("  /image <path>   attach an image (png/jpeg/gif/webp) to the next message");
        self.say("  /image          list attached images · /image clear removes them");
        self.say("  /mcp            list connected MCP servers and tools");
        self.say("  /stats          session token usage");
        self.say("  /new            clear session history");
        self.say("  /update         check and install latest hx release");
        self.say("  /update check   only check for updates");
        self.say("  /status         show session, provider, base URL, and model");
        self.say("  /help           show this help");
        self.say("  /quit           exit");
    }

    fn print_models(&self) {
        self.say("");
        self.say(format!("current : {}", self.current.describe()));
        if self.engine.cfg.preset.is_empty() {
            self.say("presets : none (use /model to fetch models from the provider)");
            return;
        }
        self.print_presets();
    }

    fn print_presets(&self) {
        for p in &self.engine.cfg.preset {
            match self.engine.cfg.resolve(Some(&p.name)) {
                Ok(r) => self.say(format!("preset  : {}", r.describe())),
                Err(e) => self.say(format!("preset  : {} (error: {e})", p.name)),
            }
        }
    }

    fn print_mode(&self) {
        let current = self.engine.mode();
        self.say("");
        self.say(format!("mode    : {current} ({})", current.describe()));
        for m in [PermissionMode::Plan, PermissionMode::Permission, PermissionMode::FullAccess] {
            let mark = if m == current { "*" } else { " " };
            self.say(format!("  {mark} {:<11} {}", m.label(), m.describe()));
        }
        self.say("guardrails: credential reads and database writes/drops are blocked");
        self.say("switch: /mode plan | /mode permission | /mode full-access");
    }

    fn handle_mode(&mut self, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            self.print_mode();
            return;
        }
        match arg.parse::<PermissionMode>() {
            Ok(mode) => {
                self.engine.set_mode(mode);
                self.say(format!("mode → {} ({})", mode, mode.describe()));
            }
            Err(e) => self.say(format!("{e}")),
        }
    }

    fn print_skills(&self) {
        self.say("");
        if !self.engine.cfg.skills.enabled {
            self.say("skills disabled in config ([skills] enabled = false)");
            return;
        }
        if self.engine.skills.is_empty() {
            self.say("no skills found (put SKILL.md in ~/.hx/skills/<name>/ or <workdir>/.hx/skills/<name>/)");
            return;
        }
        for s in &self.engine.skills {
            self.say(format!("{}: {}", s.name, s.description));
            self.say(format!("  {}", s.path.display()));
        }
    }

    async fn print_mcp(&self) -> Result<()> {
        self.say("");
        let mcp = self.engine.mcp().await;
        for line in mcp.summary_lines() {
            self.say(format!("{line}"));
        }
        if !mcp.tools().is_empty() {
            self.say("tools:");
            for t in mcp.tools() {
                self.say(format!("  {} <- {}/{}", t.name, t.server, t.raw_name));
            }
        }
        Ok(())
    }

    fn print_status(&self) {
        self.say("");
        self.say(format!("session  : {}", self.key));
        self.say(format!("provider : {}", self.current.provider));
        self.say(format!("base url : {}", self.current.base_url));
        self.say(format!("model    : {}", self.current.model));
        self.say(format!("name     : {}", self.current.name));
        self.say(format!("api key  : {}", if self.current.api_key.is_empty() { "missing" } else { "set" }));
        self.say(format!("mode     : {}", self.engine.mode()));
        self.say(format!("presets  : {}", self.engine.cfg.preset.len()));
    }

    fn switch_model(&mut self, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            return;
        }
        let next = if self.engine.cfg.preset.iter().any(|p| p.name == arg) {
            match self.engine.cfg.resolve(Some(arg)) {
                Ok(r) => r,
                Err(e) => {
                    self.say(format!("model error: {e:#}"));
                    return;
                }
            }
        } else {
            self.current.with_model(arg)
        };
        self.current = next;
        self.say(format!("model → {}", self.current.describe()));
    }

    async fn pick_model(&mut self) -> Result<()> {
        self.say("");
        self.say(format!("Current: {}", self.paint("1", &self.current.describe())));
        let mut entries: Vec<Entry> = Vec::new();
        for p in &self.engine.cfg.preset {
            if let Ok(r) = self.engine.cfg.resolve(Some(&p.name)) {
                entries.push(Entry {
                    label: format!("preset {} · {}", p.name, r.describe()),
                    preset_name: Some(p.name.clone()),
                    model_id: r.model.clone(),
                    resolved: r,
                });
            }
        }
        let preset_count = entries.len();
        if preset_count > 0 {
            self.say("\nPresets:");
            for (i, e) in entries.iter().enumerate().take(40) {
                self.say(format!("  {:>3}) {}", i + 1, e.label));
            }
            if preset_count > 40 {
                self.say(format!("  ... and {} more presets", preset_count - 40));
            }
        }

        self.say(format!("\nProvider models from {}:", self.current.base_url));
        match setup::list_models(&self.current.provider, &self.current.base_url, &self.current.api_key).await {
            Ok(models) if !models.is_empty() => {
                let live_start = entries.len();
                for m in models {
                    entries.push(Entry {
                        label: format!("model {}", m),
                        preset_name: None,
                        model_id: m.clone(),
                        resolved: self.current.with_model(&m),
                    });
                }
                let live_count = entries.len() - live_start;
                let shown = live_count.min(60);
                for i in live_start..live_start + shown {
                    self.say(format!("  {:>3}) {}", i + 1, entries[i].label));
                }
                if live_count > shown {
                    self.say(format!("  ... and {} more; type text to filter", live_count - shown));
                }
            }
            Ok(_) => self.say("  (provider returned no models)"),
            Err(e) => self.say(format!("  warning: could not list models: {e:#}")),
        }
        if entries.is_empty() {
            self.say("  (no models listed; type a model id to use with the current provider)");
        }

        self.say("Type a number, model id, or search text (Enter cancels).");
        loop {
            let Some(input) = self.prompt("Model › ").await? else { return Ok(()) };
            if input.is_empty() {
                self.say("cancelled");
                return Ok(());
            }
            if let Ok(n) = input.parse::<usize>() {
                if n >= 1 && n <= entries.len() {
                    self.current = entries[n - 1].resolved.clone();
                    self.say(format!("model → {}", self.current.describe()));
                    return Ok(());
                }
                self.say(format!("number out of range (1..{})", entries.len()));
                continue;
            }
            let lower = input.to_lowercase();
            if let Some(e) = entries.iter().find(|e| {
                e.model_id.eq_ignore_ascii_case(&input)
                    || e.preset_name.as_deref().map(|n| n.eq_ignore_ascii_case(&input)).unwrap_or(false)
            }) {
                self.current = e.resolved.clone();
                self.say(format!("model → {}", self.current.describe()));
                return Ok(());
            }
            let matches: Vec<usize> = entries
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    e.label.to_lowercase().contains(&lower) || e.model_id.to_lowercase().contains(&lower)
                })
                .map(|(i, _)| i)
                .collect();
            if matches.len() == 1 {
                self.current = entries[matches[0]].resolved.clone();
                self.say(format!("model → {}", self.current.describe()));
                return Ok(());
            }
            if matches.len() > 1 {
                self.say("Matches:");
                for idx in matches.iter().take(40) {
                    self.say(format!("  {:>3}) {}", idx + 1, entries[*idx].label));
                }
                if matches.len() > 40 {
                    self.say(format!("  ... {} more", matches.len() - 40));
                }
                self.say("Type a number or more specific text.");
                continue;
            }
            self.current = self.current.with_model(&input);
            self.say(format!("model → {} (custom id)", self.current.describe()));
            return Ok(());
        }
    }

    async fn menu(&mut self) -> Result<bool> {
        loop {
            self.say("");
            self.say(format!("{}", self.paint("1", "hx menu")));
            self.say("  1) Switch model");
            self.say("  2) Show current model & presets");
            self.say("  3) Skills");
            self.say("  4) MCP servers & tools");
            self.say("  5) Session stats");
            self.say("  6) New session (clear history)");
            self.say("  7) Check & install update");
            self.say("  8) Help");
            self.say("  9) Quit");
            self.say(format!("  m) Permission mode (current: {})", self.engine.mode()));
            self.say("  0) Back to chat");
            let Some(choice) = self.prompt("menu › ").await? else { return Ok(false) };
            match choice.trim() {
                "1" => self.pick_model().await?,
                "2" => self.print_models(),
                "3" => self.print_skills(),
                "4" => self.print_mcp().await?,
                "5" => self.show_stats().await?,
                "6" => self.reset_session().await?,
                "7" => {
                    if let Err(e) = update::run(false, false).await {
                        self.say(format!("update error: {e:#}"));
                    }
                }
                "8" => self.print_help(),
                "m" | "mode" => {
                    self.handle_mode("");
                    let Some(choice) = self.prompt("mode (plan|permission|full-access) › ").await? else {
                        return Ok(false);
                    };
                    self.handle_mode(&choice);
                }
                "9" => {
                    self.say("bye");
                    return Ok(true);
                }
                "0" | "" | "b" | "back" => return Ok(false),
                other => self.say(format!("unknown choice {other}")),
            }
        }
    }

    async fn reset_session(&mut self) -> Result<()> {
        let mut store = self.engine.store.lock().await;
        let n = store.reset(&self.key)?;
        drop(store);
        self.say(format!("session cleared ({n} messages removed)"));
        Ok(())
    }

    async fn show_stats(&mut self) -> Result<()> {
        let store = self.engine.store.lock().await;
        match store.find(&self.key)? {
            Some(s) => {
                let cache_pct = s.cache_hit_pct();
                self.say("");
                self.say(format!("session : {}", s.key));
                self.say(format!("turns   : {}", fmt_count(s.turns)));
                self.say(format!(
                    "input   : {} tokens (cache read {}, cache write {})",
                    fmt_count(s.input),
                    fmt_count(s.cache_read),
                    fmt_count(s.cache_write)
                ));
                self.say(format!("output  : {} tokens", fmt_count(s.output)));
                self.say(format!("cache   : {:.0}%", cache_pct));
                self.say(format!("messages: {}", s.messages));
            }
            None => self.say("no stats yet"),
        }
        Ok(())
    }

    async fn do_turn(&mut self, input: &str) {
        let current = self.current.clone();
        // Pending `/image` attachments plus an auto-attached path pasted as text.
        let mut images = std::mem::take(&mut self.pending_images);
        let names = std::mem::take(&mut self.pending_names);
        let mut prompt = input.to_string();
        if images.is_empty() {
            if let crate::image::PathHint::Single(path) =
                crate::image::single_path_hint(input, &self.engine.workdir)
            {
                match crate::image::load(&path, self.engine.cfg.limits.image_max_bytes) {
                    Ok(part) => {
                        images.push(part);
                        prompt = format!(
                            "The attached image is `{}`. Describe it and act on what it shows.",
                            path.display()
                        );
                    }
                    Err(e) => self.say(format!("image error: {e}")),
                }
            }
        } else if !names.is_empty() {
            self.say(format!("[hx image] {}", names.join(", ")));
        }
        self.say(format!("{} {input}", self.paint("36", "›")));

        let transcript = self.transcript.clone();
        let mut emit = move |ev: AgentEvent| match ev {
            AgentEvent::TextDelta(t) => transcript.push_text(&t),
            AgentEvent::ToolStart { name } => {
                transcript.finish_partial();
                transcript.push(format!("[hx → {name}]"), Some("2"));
            }
            AgentEvent::ToolEnd { name, ok, preview } => {
                transcript.finish_partial();
                let mark = if ok { "✓" } else { "✗" };
                transcript.push(format!("[hx {mark} {name}] {preview}"), Some("2"));
            }
            AgentEvent::Warning(w) => {
                transcript.finish_partial();
                transcript.push(format!("[hx] {w}"), Some("33"));
            }
        };

        let outcome = if let Some(live) = self.live.as_mut() {
            live.run_turn(|approver| async {
                self.engine
                    .turn_resolved_approved_images(&self.key, &current, &prompt, images, &mut emit, approver)
                    .await
            })
            .await
            .unwrap_or_else(|e| Err(e))
        } else {
            let approver = guard::interactive_approver(self.lines.clone(), self.color);
            self.engine
                .turn_resolved_approved_images(&self.key, &current, &prompt, images, &mut emit, approver)
                .await
        };
        self.transcript.finish_partial();
        match outcome {
            Ok(o) => {
                let u = &o.usage;
                let cache_pct = if u.input == 0 { 0.0 } else { u.cache_read as f64 / u.input as f64 * 100.0 };
                let footer = format!(
                    "[hx] {:.1}s · {} steps · in {} (cache {}) / out {} tokens · cache {:.0}%",
                    o.elapsed.as_secs_f32().max(0.1),
                    o.steps,
                    fmt_count(u.input as i64),
                    fmt_count(u.cache_read as i64),
                    fmt_count(u.output as i64),
                    cache_pct
                );
                self.say(format!("\n{}", self.paint("2", &footer)));
                if o.truncated {
                    self.say(format!(
                        "{}",
                        self.paint("33", "[hx] a reply was cut off at max_tokens — raise [limits] max_tokens if this repeats")
                    ));
                }
                if o.step_limit_hit {
                    self.say(format!(
                        "{}",
                        self.paint(
                            "33",
                            "[hx] step limit hit — the job may be unfinished. Type \"lanjut\" to continue."
                        )
                    ));
                }
            }
            Err(e) => self.say(format!("\nhx error: {e:#}")),
        }
    }
}

fn paint(color: bool, code: &str, text: &str) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn fmt_count(n: i64) -> String {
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
