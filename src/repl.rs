use crate::agent::AgentEvent;
use crate::agents;
use crate::config::{ResolvedModel, SessionSettings};
use crate::engine::Engine;
use crate::guard::{self, PermissionMode};
use crate::connect::{self, Prompter};
use crate::model::Part;
use crate::tui::Scope;
use crate::tui::{display_width, truncate_display};
use crate::{setup, update};
use anyhow::Result;
use std::io::{IsTerminal, Write};
use std::io::Read as _;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader, Lines, Stdin};

type LineReader = Lines<BufReader<Stdin>>;

/// `live.title` (the tab title) and `status.session` (the header) both
/// show the session: the key, and a title when one is set or auto-derived.
fn session_label(key: &str, title: Option<&str>) -> String {
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => format!("{key} — {t}"),
        None => key.to_string(),
    }
}

/// Start the REPL.
///
/// `resume` is a session name or key to continue; `None` always opens a brand
/// new session. A brand-new session that exits without a single prompt sent is
/// discarded, so an empty key never lingers in the store.
///
/// `cli_mode` is the `--mode` flag (if any): it outranks what the session
/// remembered, and so does the permission already armed on the engine.
pub async fn run(
    mut engine: Engine,
    resume: Option<String>,
    model: Option<String>,
    cli_reasoning: Option<crate::reasoning::Level>,
    cli_mode: Option<PermissionMode>,
    plain: bool,
) -> Result<()> {
    let plain = plain
        || std::env::var("HX_PLAIN").map(|v| !v.is_empty() && v != "0").unwrap_or(false);
    let (key, fresh) = match resume.as_deref() {
        Some(name) => {
            let name = name.trim();
            if name.is_empty() {
                anyhow::bail!("--resume needs a session name (see `hx sessions`)");
            }
            let store = engine.store.lock().await;
            let key = store.resolve_key(&crate::session::cli_key(name))?;
            if !store.exists(&key)? {
                anyhow::bail!(
                    "no session `{name}` to resume (see `hx sessions`) — \
                     start a new one with `hx chat`, or name it inside chat with `/session {name}`"
                );
            }
            (key, false)
        }
        None => {
            let key = engine.store.lock().await.new_chat_key(None)?;
            (key, true)
        }
    };
    // Per-session model/permission live in a JSON sidecar (never the DB, never
    // a credential). A resumed session comes back exactly as it was left; an
    // explicit `--model` / `--mode` always wins over what was remembered.
    let stored = crate::config::load_session_settings(&key);
    let mut current = match model.as_deref() {
        Some(flag) => engine.cfg.resolve(Some(flag.trim()))?,
        None => match stored.as_ref().and_then(|s| s.resolve(&engine.cfg).ok()) {
            Some(r) => r,
            None => engine.cfg.resolve(None)?,
        },
    };
    if cli_reasoning.is_some() {
        current.reasoning = cli_reasoning;
    }
    if cli_mode.is_none() {
        if let Some(m) = stored.as_ref().map(|s| s.mode.trim()).and_then(|m| m.parse().ok()) {
            engine.set_mode(m);
        }
    }

    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    // Full-screen log box when attached to a terminal; plain lines when piped/CI.
    let transcript = crate::tui::Transcript::new();
    let repl0 = Repl {
        engine,
        lines: Arc::new(tokio::sync::Mutex::new(BufReader::new(tokio::io::stdin()).lines())),
        key: key.clone(),
        // A chat opened by a bare `hx chat` may be discarded on exit when it is
        // still empty; `/new` adds the fresh keys it hands out to the same list.
        disposable: if fresh { vec![key.clone()] } else { Vec::new() },
        current,
        color,
        pending_images: Vec::new(),
        pending_names: Vec::new(),
        transcript,
        live: None,
        remembered: stored,
        health: None,
        stamp: 0,
        skip_prompt_echo: false,
        title: None,
    };
    let title = {
        let store = repl0.engine.store.lock().await;
        store.title(&repl0.key).ok().flatten()
    };
    let repl = Repl { title, ..repl0 };
    let live = if std::io::stdout().is_terminal() && !plain {
        crate::herdr::install_icon();
        Some(
            crate::tui::Live::start(
                repl.transcript.clone(),
                color,
                format!("hx chat · {}", session_label(&repl.key, repl.title.as_deref())),
            )?,
        )
    } else {
        None
    };
    let mut repl = Repl { live, ..repl };
    repl.banner();
    repl.health = spawn_mcp_health(&repl.engine, repl.transcript.clone());
    repl.stamp = repl.engine.fingerprint();
    let res = repl.main_loop().await;
    if let Some(h) = repl.health.take() {
        h.abort();
    }
    // Whatever the last command armed is what this session is resumed into.
    if let Err(e) = repl.remember() {
        tracing::warn!("could not remember the session settings: {e:#}");
    }
    // Empty sessions this chat opened (and never used) are dropped, so neither
    // an unused `cli:chat-N` key nor its sidecar entry lingers.
    if !repl.disposable.is_empty() {
        let keys = std::mem::take(&mut repl.disposable);
        let mut store = repl.engine.store.lock().await;
        for key in keys {
            let empty = match store.find(&key) {
                Ok(Some(row)) => row.messages == 0,
                _ => false,
            };
            if empty {
                match store.delete(&key) {
                    Ok(true) => {
                        tracing::info!("discarded unused session");
                        // The sidecar entry goes with the key it was written for.
                        let _ = crate::config::forget_session_settings(&key);
                    }
                    Ok(false) => {}
                    Err(e) => tracing::warn!("could not discard unused session `{key}`: {e:#}"),
                }
            }
        }
    }
    if let Some(live) = repl.live.as_mut() {
        let _ = live.draw_once("");
        live.shutdown();
    }
    res
}

/// How often the chat re-checks every MCP server.
const MCP_HEALTH_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// Track the configured MCP servers and keep their status
/// fresh: connect (through the engine's shared manager, so the first turn
/// reuses the handles) right away, then ping every server once a minute.
/// Returns `None` when no server is configured.
fn spawn_mcp_health(engine: &Engine, transcript: crate::tui::Transcript) -> Option<tokio::task::JoinHandle<()>> {
    use crate::mcp::Health;
    use crate::tui::{McpLine, McpState};
    let configs = engine.cfg.mcp.servers.clone();
    if configs.is_empty() {
        return None;
    }
    let pending: Vec<McpLine> = configs
        .iter()
        .map(|c| McpLine {
            name: if c.name.trim().is_empty() { "<unnamed>".into() } else { c.name.trim().into() },
            state: if c.enabled { McpState::Checking } else { McpState::Disabled },
        })
        .collect();
    transcript.set_mcp(pending);
    let cell = engine.mcp_cell();
    Some(tokio::spawn(async move {
        let manager = cell
            .get_or_init(|| async { crate::mcp::McpManager::connect(&configs).await })
            .await
            .clone();
        let mut tick = tokio::time::interval(MCP_HEALTH_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let rows = manager
                .check(&configs)
                .await
                .into_iter()
                .map(|h| McpLine {
                    name: h.name,
                    state: match h.health {
                        Health::Connected => McpState::Connected,
                        Health::Reachable => McpState::Reachable,
                        Health::Down(e) => {
                            tracing::debug!(target: "hx::mcp", "health check failed: {e}");
                            McpState::Down
                        }
                        Health::Disabled => McpState::Disabled,
                    },
                })
                .collect();
            transcript.set_mcp(rows);
        }
    }))
}

struct Repl {
    engine: Engine,
    lines: Arc<tokio::sync::Mutex<LineReader>>,
    key: String,
    /// Keys this chat opened that were never used: the one a bare `hx chat`
    /// started on, plus every key `/new` handed out. At exit those that are
    /// still empty are deleted along with their sidecar entries.
    disposable: Vec<String>,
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
    /// Settings last written to the sidecar for this session, so no-op changes
    /// do not rewrite the file on every prompt.
    remembered: Option<SessionSettings>,
    /// Sidebar MCP health loop; restarted when a reload changes `[mcp]`.
    health: Option<tokio::task::JoinHandle<()>>,
    /// `Engine::fingerprint` at the last (re)load; a change before a turn
    /// triggers an automatic reload.
    stamp: u64,
    /// True for one turn taken from the queue: the message already got its
    /// `queue` row when it was typed, so the log must not echo it twice.
    skip_prompt_echo: bool,
    /// The session's own title, set by `/title`, by `hx title`, or auto-derived
    /// from the conversation summary on compaction. Shown in the header.
    title: Option<String>,
}

impl Repl {
    /// `/reload` (or automatic, before a turn): re-read config.toml, skills,
    /// AGENTS.md files and MCP servers in place. A broken config keeps the
    /// running one and says why.
    async fn reload(&mut self, auto: bool) {
        let path = self.engine.cfg_path.clone();
        let cfg = match crate::config::Config::load(path.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                self.say(format!("reload failed, keeping the running config: {e:#}"));
                // Do not retry on every turn until the file changes again.
                self.stamp = self.engine.fingerprint();
                return;
            }
        };
        let old_default = self.engine.cfg.model.model.clone();
        let report = self.engine.reload(cfg);
        // Re-resolve the active model so edited presets / keys / base URLs apply.
        let name = self.current.name.clone();
        let next = if self.engine.cfg.preset.iter().any(|p| p.name == name) {
            self.engine.cfg.resolve(Some(&name)).ok()
        } else if name == old_default {
            self.engine.cfg.resolve(None).ok()
        } else {
            None
        };
        if let Some(r) = next {
            self.current = r;
        }
        if report.mcp_reconnected {
            if let Some(h) = self.health.take() {
                h.abort();
            }
            self.transcript.set_mcp(Vec::new());
            self.health = spawn_mcp_health(&self.engine, self.transcript.clone());
        }
        self.stamp = self.engine.fingerprint();
        self.sync_status();
        let (s0, s1) = report.skills;
        let (a0, a1) = report.agents_files;
        self.say(format!(
            "{} · skills {s0}→{s1} · memory files {a0}→{a1} · presets {} · mcp {}{} · model {}",
            if auto { "config changed, reloaded" } else { "reloaded" },
            report.presets,
            report.mcp_servers,
            if report.mcp_reconnected { " (reconnecting)" } else { "" },
            self.current.describe(),
        ));
    }

    /// Reload automatically when config/skills/memory files changed on disk.
    async fn reload_if_changed(&mut self) {
        if self.engine.fingerprint() != self.stamp {
            self.reload(true).await;
        }
    }

    /// Emit one log line to the transcript (TUI) or straight to stdout (piped).
    fn say(&self, line: impl Into<String>) {
        self.say_scoped(line, Scope::System);
    }

    /// Emit one log line with an explicit scope (drives colour + gutter).
    fn say_scoped(&self, line: impl Into<String>, scope: Scope) {
        let line = line.into();
        self.transcript.push(line.clone(), scope);
        if self.live.is_none() {
            println!("{}", crate::tui::scope_prefix(scope, &line));
        }
    }

    fn banner(&self) {
        // The full-screen chat has its own start screen, shown while the log
        // is empty.
        if self.live.is_some() {
            return;
        }
        self.say_scoped("hx chat", Scope::System);
        self.say_scoped(format!("session  {}", self.key), Scope::System);
        self.say_scoped(format!("model     {}", self.current.describe()), Scope::System);
        self.say_scoped(format!("permission {}", self.engine.mode()), Scope::System);
        self.say_scoped(
            "commands /help · /menu · /models · /permissions · /sessions · /history · /new · /image",
            Scope::System,
        );
        self.say("");
    }

    /// Mirror the live model/provider/permission into the header, along with
    /// the working directory and current session key, and keep this session's
    /// remembered settings in sync with what is actually armed. A failed write
    /// is a warning, never a reason to stop a chat.
    fn sync_status(&mut self) {
        self.transcript.set_status(
            &self.current.model,
            &self.current.provider,
            &self.engine.mode().to_string(),
        );
        self.sync_location();
        if let Err(e) = self.remember() {
            tracing::warn!("could not remember settings for {}: {e:#}", self.key);
        }
    }

    /// Persist the current model/permission for this session under its own key.
    /// A session still sitting on the config defaults is stored as *nothing*, so
    /// the sidecar only ever holds real per-session overrides and a resume
    /// rebuilds exactly what the user last saw in the footer.
    fn remember(&mut self) -> Result<()> {
        let settings = SessionSettings::from_resolved(&self.current, &self.engine.mode().to_string());
        let store = if settings.differs_from_defaults(&self.engine.cfg) {
            Some(settings.clone())
        } else {
            None
        };
        if self.remembered == store {
            return Ok(());
        }
        match &store {
            Some(s) => crate::config::save_session_settings(&self.key, s)?,
            None => crate::config::forget_session_settings(&self.key)?,
        }
        self.remembered = store;
        Ok(())
    }

    /// Feed the context gauge: the history estimate of this
    /// session, and the window it has to fit in (config budget or window).
    async fn sync_context(&self) {
        let used = self.context_used().await;
        let limits = &self.engine.cfg.limits;
        let compact_at =
            if limits.auto_compact { (limits.context_budget as f64 * limits.compact_threshold) as usize } else { 0 };
        self.transcript.set_context(used, limits.context_limit(), compact_at);
    }

    /// The latest other chat with something in it, for the start screen.
    async fn sync_recent(&self) {
        let store = self.engine.store.lock().await;
        let row = store
            .list()
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.key != self.key && s.key.starts_with("cli:") && s.messages > 0);
        let recent = row.map(|s| {
            let title = if s.title.trim().is_empty() {
                store.preview(&s.id, 80).ok().flatten().unwrap_or_default()
            } else {
                s.title.trim().to_string()
            };
            (s.key, title)
        });
        self.transcript.set_recent(recent);
    }

    /// Size estimate of the session's stored history (0 when empty or unreadable).
    async fn context_used(&self) -> usize {
        let store = self.engine.store.lock().await;
        let Ok(Some(row)) = store.find(&self.key) else {
            return 0;
        };
        match store.load(&row.id) {
            Ok(history) => crate::model::estimate_tokens(&history),
            Err(_) => 0,
        }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        paint(self.color, code, text)
    }

    async fn main_loop(&mut self) -> Result<()> {
        loop {
            // Enter while the previous turn was running put a line in the
            // queue; a queued prompt always runs before the box is read again
            // (strictly one at a time, oldest first).
            self.apply_mode_request();
            let next = match self.transcript.take_next_queued() {
                Some(text) => crate::tui::PromptResult::Line(text),
                None => self.read_input("›").await?,
            };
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

    /// Apply a permission the UI armed with Shift+Tab — idle or mid-turn — so
    /// it takes effect even when no idle prompt is waiting to pick it up.
    fn apply_mode_request(&mut self) {
        if let Some(mode) = self.transcript.take_mode_request() {
            self.engine.set_mode(mode);
            self.sync_status();
        }
    }

    /// Read one line: through the TUI when active, otherwise from piped stdin.
    async fn read_input(&mut self, label: &str) -> Result<crate::tui::PromptResult> {
        // Pick up model/permission changes made by the previous command (or /menu),
        // and refresh the context meter now that the turn/command has settled.
        self.sync_status();
        self.sync_context().await;
        if self.transcript.is_empty() {
            self.sync_recent().await;
        }
        if let Some(live) = self.live.as_mut() {
            let res = live.read_line(label).await;
            // Shift+Tab while typing switched the permission: arm it before the
            // line (if any) is handled, and keep the screen in sync.
            if let Some(mode) = self.transcript.take_mode_request() {
                self.engine.set_mode(mode);
                self.sync_status();
            }
            return res;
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
                let n = self.transcript.clear_queue();
                if n > 0 {
                    self.say(format!("dropped {n} queued message(s)"));
                }
                self.say("bye");
                return Ok(false);
            }
            "help" | "h" | "?" => self.print_help(),
            "menu" | "m" => {
                if self.menu().await? {
                    return Ok(false);
                }
            }
            "models" | "model" => {
                if arg.is_empty() {
                    self.pick_model().await?;
                } else if arg == "list" {
                    self.print_models();
                } else {
                    self.switch_model(arg);
                }
            }
            "connect" => self.connect_provider().await?,
            "providers" | "provider" => self.pick_provider().await?,
            "permissions" | "permission" => self.handle_permission(arg).await?,
            "reasoning" | "think" | "effort" => self.handle_reasoning(arg),
            "sessions" => self.pick_session().await?,
            "session" => self.handle_session(arg).await?,
            "history" | "hist" => self.show_history(arg).await?,
            "skills" => self.pick_skill().await?,
            "memory" | "memo" => self.handle_memory(arg),
            "image" | "images" | "img" => self.attach_image(arg),
            "queue" => self.handle_queue(arg),
            "steer" => self.handle_steer(arg).await,
            "mcp" => self.pick_mcp().await?,
            "reload" => self.reload(false).await,
            "new" => self.new_session(arg).await?,
            "clear" | "reset" => self.reset_session().await?,
            "stats" => self.show_stats().await?,
            "title" => self.handle_title(arg).await?,
            "compact" => self.compact().await,
            "autocompact" | "auto-compact" => self.autocompact(arg),
            "status" | "doctor" => self.print_status().await,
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

    /// `/queue [show|clear|drop]` — the prompts typed with Enter while a turn
    /// was running. They run one at a time, oldest first, before the input box
    /// is read again.
    fn handle_queue(&mut self, arg: &str) {
        let arg = arg.trim().to_ascii_lowercase();
        match arg.as_str() {
            "" | "show" => {
                let items = self.transcript.queued_list();
                if items.is_empty() {
                    self.say("nothing queued");
                    return;
                }
                self.say(format!("{} queued:", items.len()));
                for (i, t) in items.iter().enumerate() {
                    self.say(format!("  {}). {}", i + 1, truncate_display(t, 100)));
                }
                self.say("next runs after this turn · /queue drop removes it · /queue clear empties the list");
            }
            "clear" => {
                let n = self.transcript.clear_queue();
                self.say(if n == 0 { "nothing queued".to_string() } else { format!("cleared {n} queued message(s)") });
            }
            "drop" => match self.transcript.drop_last_queued() {
                Some(t) => self.say(format!("dropped: {}", truncate_display(&t, 80))),
                None => self.say("nothing queued"),
            },
            other => self.say_scoped(format!("unknown /queue {other} (show | clear | drop)"), Scope::Error),
        }
    }

    /// `/steer <text>` — the typed form of Ctrl+S: add an instruction to the
    /// turn in flight at its next round instead of waiting for it to finish.
    /// With nothing running it is simply sent as a prompt.
    async fn handle_steer(&mut self, arg: &str) {
        let text = arg.trim().to_string();
        if text.is_empty() {
            self.say("usage: /steer <instruction>  (or press Ctrl+S while a turn runs)");
            return;
        }
        if !self.transcript.is_busy() {
            self.do_turn(&text).await;
            return;
        }
        if let Some(live) = self.live.as_mut() {
            live.push_steer(&text);
        }
        self.say_scoped(format!("queued to steer: {}", truncate_display(&text, 80)), Scope::System);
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
        for cmd in crate::tui::SLASH_COMMANDS {
            let sig = cmd.signature();
            let pad = 18usize.saturating_sub(display_width(&sig));
            self.say(format!("  {}{}{}", sig, " ".repeat(pad), cmd.desc));
        }
        self.say("");
        self.say("  Type / to see the command list with arrow-key completion.");
    }

    fn print_models(&self) {
        self.say("");
        self.say(format!("current : {}", self.current.describe()));
        if self.engine.cfg.preset.is_empty() {
            self.say("presets : none (use /models to fetch models from the provider)");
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

    /// `/title [auto|clear|<text>]` — show or set this session's title.
    ///
    /// The model rewrites the title from the conversation summary, so hx itself
    /// can retitle the session (a plain string is stored verbatim instead).
    async fn handle_title(&mut self, arg: &str) -> Result<()> {
        let arg = arg.trim();
        let key = self.key.clone();
        let current = self.current.clone();
        let res: Result<()> = match arg {
            "" => {
                let store = self.engine.store.lock().await;
                let t = store.title(&key)?.unwrap_or_default();
                drop(store);
                if t.is_empty() {
                    self.say_scoped("no title yet — /title auto to derive one, or /title <text>", Scope::System);
                } else {
                    self.say_scoped(format!("title: {t}"), Scope::System);
                }
                Ok(())
            }
            "clear" | "none" => {
                let mut store = self.engine.store.lock().await;
                store.set_title(&key, "")?;
                drop(store);
                self.title = None;
                self.refresh_title();
                self.say_scoped("title cleared", Scope::System);
                Ok(())
            }
            "auto" => {
                self.say_scoped("deriving a title from the conversation…", Scope::System);
                let res = if let Some(live) = self.live.as_mut() {
                    live.run_turn(|_a, cancel, _steer| async {
                        self.engine
                            .auto_title_session_with_cancel(&key, &current, cancel)
                            .await
                    })
                    .await
                    .unwrap_or_else(|e| Err(e))
                } else {
                    self.engine.auto_title_session(&key, &current).await
                };
                match res {
                    Ok(Some(t)) => {
                        self.title = Some(t.clone());
                        self.refresh_title();
                        self.say_scoped(format!("session titled: {t}"), Scope::System);
                    }
                    Ok(None) => {
                        self.say_scoped("nothing to title yet (no messages, or the model gave no title)", Scope::System);
                    }
                    Err(e) => {
                        if let Some(msg) = crate::cancel::message(&e) {
                            self.say_scoped(msg.to_string(), Scope::System);
                        } else {
                            self.say_scoped(format!("auto-title failed: {e:#}"), Scope::Error);
                        }
                    }
                }
                Ok(())
            }
            text => {
                let mut store = self.engine.store.lock().await;
                store.set_title(&key, text)?;
                drop(store);
                self.title = Some(text.to_string());
                self.refresh_title();
                self.say_scoped(format!("session titled: {text}"), Scope::System);
                Ok(())
            }
        };
        res?;
        Ok(())
    }

    /// `/permissions` — with no argument, offer the permissions in a picker.
    async fn handle_permission(&mut self, arg: &str) -> Result<()> {
        let arg = arg.trim();
        if arg.is_empty() {
            self.pick_permission().await?;
            return Ok(());
        }
        match arg.parse::<PermissionMode>() {
            Ok(mode) => {
                self.set_permission(mode);
            }
            Err(e) => self.say(format!("{e}")),
        }
        Ok(())
    }

    /// `/reasoning [off|low|medium|high|max|default]`.
    fn handle_reasoning(&mut self, arg: &str) {
        let arg = arg.trim();
        let style = self.current.reasoning_style();
        if arg.is_empty() {
            self.say(format!("reasoning · {}", self.current.reasoning_label()));
            let levels = style.levels().iter().map(|l| l.as_str()).collect::<Vec<_>>().join(" | ");
            self.say(format!("levels for {} ({}): {levels} | default", self.current.model, style.as_str()));
            if self.current.provider == "anthropic" {
                self.say("note: not sent on the anthropic dialect yet");
            }
            return;
        }
        if matches!(arg, "default" | "reset" | "auto") {
            self.current.reasoning = None;
        } else {
            match arg.parse::<crate::reasoning::Level>() {
                Ok(l) => {
                    if !style.levels().contains(&l) {
                        self.say(format!("note: {} has no `{l}` level; it is rounded to the nearest one", style.as_str()));
                    }
                    self.current.reasoning = Some(l);
                }
                Err(e) => {
                    self.say(e);
                    return;
                }
            }
        }
        self.say(format!("reasoning → {}", self.current.reasoning_label()));
    }

    /// Apply a permission and report it.
    fn set_permission(&mut self, mode: PermissionMode) {
        self.engine.set_mode(mode);
        self.say(format!("permission → {} ({})", mode.label(), mode.describe()));
    }

    /// Interactive picker over the three permissions.
    async fn pick_permission(&mut self) -> Result<()> {
        let current = self.engine.mode();
        self.say("");
        self.say_scoped(format!("current · {}", current.describe()), Scope::System);

        let items: Vec<String> = PermissionMode::ALL
            .iter()
            .map(|m| {
                let mark = if *m == current { "*" } else { " " };
                format!("{mark} {:<6} {}", m.label(), m.describe())
            })
            .collect();

        let picked = if let Some(live) = self.live.as_mut() {
            live.choose("Permission", &items).await?
        } else {
            for (i, it) in items.iter().enumerate() {
                self.say(format!("  {:>3}) {}", i + 1, it));
            }
            let Some(input) = self.prompt("permission (plan|ask|yolo) › ").await? else {
                return Ok(());
            };
            let trimmed = input.trim();
            // Accept a number, a permission name, or a filter.
            if let Ok(n) = trimmed.parse::<usize>() {
                if n >= 1 && n <= PermissionMode::ALL.len() {
                    Some(n - 1)
                } else {
                    self.say_scoped(
                        format!("number out of range (1..{})", PermissionMode::ALL.len()),
                        Scope::Error,
                    );
                    None
                }
            } else {
                match trimmed.parse::<PermissionMode>() {
                    Ok(mode) => PermissionMode::ALL.iter().position(|m| *m == mode),
                    Err(_) => {
                        let q = trimmed.to_ascii_lowercase();
                        let matches: Vec<&str> = PermissionMode::ALL
                            .iter()
                            .filter(|m| m.label().contains(&q))
                            .map(|m| m.label())
                            .collect();
                        if matches.is_empty() {
                            self.say_scoped("no such permission", Scope::Error);
                            None
                        } else if matches.len() == 1 {
                            PermissionMode::ALL.iter().position(|m| m.label() == matches[0])
                        } else {
                            self.say(format!("matches: {}", matches.join(" · ")));
                            None
                        }
                    }
                }
            }
        };

        if let Some(idx) = picked {
            let mode = PermissionMode::ALL[idx];
            self.set_permission(mode);
        } else {
            self.say_scoped("cancelled", Scope::System);
        }
        Ok(())
    }

    fn handle_memory(&self, arg: &str) {
        self.say("");
        if !self.engine.cfg.agents.enabled {
            self.say("agents memory disabled in config ([agents] enabled = false)");
            return;
        }
        let note = arg.trim().to_string();
        if !note.is_empty() {
            let path = agents::memory_file(&self.engine.workdir, &self.engine.cfg.agents);
            match agents::append_note(&path, "", &note, self.engine.cfg.agents.max_file_bytes) {
                Ok(crate::agents::NoteOutcome::Added { path }) => {
                    self.say(format!("remembered in {}", path.display()));
                }
                Ok(crate::agents::NoteOutcome::AlreadyThere { path }) => {
                    self.say(format!("already remembered in {}", path.display()));
                }
                Err(e) => self.say(format!("memory error: {e}")),
            }
            return;
        }
        if self.engine.agents_files.is_empty() {
            self.say(format!(
                "no memory file (create AGENTS.md in {}, or ~/.hx/AGENTS.md or ~/AGENTS.md)",
                self.engine.workdir.display()
            ));
            return;
        }
        for f in &self.engine.agents_files {
            self.say(format!("{}: {} bytes{}", f.display, f.bytes, if f.truncated { " (clipped)" } else { "" }));
            for line in f.content.lines() {
                self.say(line);
            }
        }
    }

    /// Pick one of `items` (searchable popup in live mode, numbered list on a
    /// plain terminal). Returns `Ok(None)` on a benign cancel (Esc / empty /
    /// out-of-range input) so the caller can report it without tearing down the
    /// chat; only real I/O errors are returned as `Err`.
    async fn choose(&mut self, label: &str, items: &[String]) -> Result<Option<usize>> {
        if items.is_empty() {
            anyhow::bail!("nothing to choose from");
        }
        let picked = if let Some(live) = self.live.as_mut() {
            live.choose(label, items).await?
        } else {
            for (i, it) in items.iter().enumerate() {
                println!("  {:>3}) {}", i + 1, it);
            }
            print!("{label} › ");
            let _ = std::io::stdout().flush();
            let buf = read_line_plain()?;
            buf.trim()
                .parse::<usize>()
                .ok()
                .and_then(|n| if n >= 1 && n <= items.len() { Some(n - 1) } else { None })
        };
        Ok(picked)
    }

    /// Config file the in-chat toggles write to.
    fn config_file(&self) -> std::path::PathBuf {
        self.engine
            .cfg_path
            .clone()
            .unwrap_or_else(|| crate::config::Config::path(None))
    }

    /// Snapshot of skills and loaded MCP tools for slash commands typed while a
    /// turn runs. Never connects MCP: an unloaded manager just shows 0 tools.
    fn busy_info(&self) -> crate::tui::BusyInfo {
        let skills = self
            .engine
            .skills
            .iter()
            .map(|s| (s.name.clone(), one_line(&s.description), !self.skill_disabled(&s.name)))
            .collect();
        let mut mcp_tools: Vec<(String, Vec<String>)> = Vec::new();
        if let Some(manager) = self.engine.mcp_cell().get() {
            for t in manager.tools() {
                match mcp_tools.iter_mut().find(|(s, _)| *s == t.server) {
                    Some((_, v)) => v.push(t.raw_name.clone()),
                    None => mcp_tools.push((t.server.clone(), vec![t.raw_name.clone()])),
                }
            }
        }
        crate::tui::BusyInfo { skills, mcp_tools }
    }

    fn skill_disabled(&self, name: &str) -> bool {
        self.engine.cfg.skills.disabled.iter().any(|d| d.eq_ignore_ascii_case(name))
    }

    /// `/skills`: searchable picker of discovered skills, then an action menu:
    /// use it now, enable/disable it (kept on disk, hidden from the model), or
    /// delete its folder.
    async fn pick_skill(&mut self) -> Result<()> {
        self.say("");
        if !self.engine.cfg.skills.enabled {
            self.say("skills disabled in config ([skills] enabled = false)");
            return Ok(());
        }
        if self.engine.skills.is_empty() {
            self.say("no skills found (put SKILL.md in ~/.hx/skills/<name>/ or <workdir>/.hx/skills/<name>/)");
            return Ok(());
        }
        let items: Vec<String> = self
            .engine
            .skills
            .iter()
            .map(|s| {
                let mark = if self.skill_disabled(&s.name) { "○ off" } else { "● on " };
                format!("{mark}  {}  ·  {}", s.name, one_line(&s.description))
            })
            .collect();
        let Some(i) = self.choose("skill", &items).await? else {
            self.say_scoped("cancelled", Scope::System);
            return Ok(());
        };
        let sk = self.engine.skills[i].clone();
        let off = self.skill_disabled(&sk.name);
        let mut actions = Vec::new();
        if !off {
            actions.push(("use", format!("use now  ·  start a turn that follows {}", sk.name)));
        }
        if off {
            actions.push(("toggle", "enable  ·  show it to the model again".to_string()));
        } else {
            actions.push(("toggle", "disable  ·  keep the files, hide it from the model".to_string()));
        }
        actions.push(("delete", format!("delete  ·  remove {}", skill_dir(&sk).display())));
        actions.push(("back", "back".to_string()));
        let labels: Vec<String> = actions.iter().map(|(_, l)| l.clone()).collect();
        let Some(a) = self.choose(&format!("skill {}", sk.name), &labels).await? else {
            self.say_scoped("cancelled", Scope::System);
            return Ok(());
        };
        match actions[a].0 {
            "use" => {
                let text = format!("Use the \"{}\" skill: read {} and follow it.", sk.name, sk.path.display());
                self.do_turn(&text).await;
            }
            "toggle" => {
                let mut list: Vec<String> = self
                    .engine
                    .cfg
                    .skills
                    .disabled
                    .iter()
                    .filter(|d| !d.eq_ignore_ascii_case(&sk.name))
                    .cloned()
                    .collect();
                if !off {
                    list.push(sk.name.clone());
                }
                match crate::config::Config::set_skills_disabled(&self.config_file(), &list) {
                    Ok(()) => {
                        self.reload(false).await;
                        self.say(format!("skill {} {}", sk.name, if off { "enabled" } else { "disabled" }));
                    }
                    Err(e) => self.say_scoped(format!("could not update config: {e:#}"), Scope::Error),
                }
            }
            "delete" => {
                let dir = skill_dir(&sk);
                let roots = crate::skills::roots(&self.engine.workdir, &self.engine.cfg.skills);
                if roots.iter().any(|r| r == &dir) {
                    self.say_scoped(
                        format!("{} is a skills root, not one skill — remove it from [skills] extra_dirs instead", dir.display()),
                        Scope::Error,
                    );
                    return Ok(());
                }
                if !self.confirm_delete(&format!("delete skill {} ({})?", sk.name, dir.display())).await? {
                    self.say_scoped("kept", Scope::System);
                    return Ok(());
                }
                let res = if std::fs::symlink_metadata(&dir).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                    std::fs::remove_file(&dir)
                } else {
                    std::fs::remove_dir_all(&dir)
                };
                match res {
                    Ok(()) => {
                        // Forget it in the disabled list too.
                        if off {
                            let list: Vec<String> = self
                                .engine
                                .cfg
                                .skills
                                .disabled
                                .iter()
                                .filter(|d| !d.eq_ignore_ascii_case(&sk.name))
                                .cloned()
                                .collect();
                            let _ = crate::config::Config::set_skills_disabled(&self.config_file(), &list);
                        }
                        self.reload(false).await;
                        self.say(format!("deleted skill {}", sk.name));
                    }
                    Err(e) => self.say_scoped(format!("could not delete {}: {e}", dir.display()), Scope::Error),
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// `/mcp`: searchable picker of configured servers with their state and
    /// tool counts, then an action menu: details (live probe + tools),
    /// connect / disconnect (`enabled` in config, applied by a reload), or
    /// delete the server entry from the config.
    async fn pick_mcp(&mut self) -> Result<()> {
        self.say("");
        let configs = self.engine.cfg.mcp.servers.clone();
        if configs.is_empty() {
            self.say("no MCP servers configured ([mcp.servers] in ~/.hx/config.toml)");
            return Ok(());
        }
        let manager = self.engine.mcp().await;
        let status = self.transcript.status();
        let items: Vec<String> = configs
            .iter()
            .map(|c| {
                let name = mcp_name(c);
                let state = if !c.enabled {
                    "disabled"
                } else {
                    status.mcp.iter().find(|m| m.name == name).map(|m| m.state.word()).unwrap_or("unchecked")
                };
                let n = manager.tools().iter().filter(|t| t.server == name).count();
                format!("{name}  ·  {state}  ·  {n} tool(s)")
            })
            .collect();
        let Some(i) = self.choose("mcp server", &items).await? else {
            self.say_scoped("cancelled", Scope::System);
            return Ok(());
        };
        let c = configs[i].clone();
        let name = mcp_name(&c);
        let mut actions = vec![("details", "details  ·  probe it now and list its tools".to_string())];
        if c.enabled {
            actions.push(("toggle", "disconnect  ·  stop it and set enabled = false".to_string()));
        } else {
            actions.push(("toggle", "connect  ·  set enabled = true and start it".to_string()));
        }
        actions.push(("delete", "delete  ·  remove this server from config.toml".to_string()));
        actions.push(("back", "back".to_string()));
        let labels: Vec<String> = actions.iter().map(|(_, l)| l.clone()).collect();
        let Some(a) = self.choose(&format!("mcp {name}"), &labels).await? else {
            self.say_scoped("cancelled", Scope::System);
            return Ok(());
        };
        match actions[a].0 {
            "details" => self.mcp_details(&manager, &c).await,
            "toggle" => {
                let want = !c.enabled;
                match crate::config::Config::set_mcp_enabled(&self.config_file(), c.name.trim(), want) {
                    Ok(()) => {
                        // A changed [mcp] makes the reload drop the old manager
                        // (killing its children) and reconnect the new list.
                        self.reload(false).await;
                        self.say(format!("mcp {name} {}", if want { "connecting" } else { "disconnected" }));
                    }
                    Err(e) => self.say_scoped(format!("could not update config: {e:#}"), Scope::Error),
                }
            }
            "delete" => {
                if !self.confirm_delete(&format!("delete MCP server {name} from config?")).await? {
                    self.say_scoped("kept", Scope::System);
                    return Ok(());
                }
                match crate::config::Config::remove_mcp_server(&self.config_file(), c.name.trim()) {
                    Ok(()) => {
                        self.reload(false).await;
                        self.say(format!("deleted mcp {name}"));
                    }
                    Err(e) => self.say_scoped(format!("could not update config: {e:#}"), Scope::Error),
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Live single-server probe plus its tool list.
    async fn mcp_details(&self, manager: &crate::mcp::McpManager, c: &crate::config::McpServerConfig) {
        let name = mcp_name(c);
        let health = match manager.check(std::slice::from_ref(c)).await.pop() {
            Some(h) => h.health,
            None => crate::mcp::Health::Disabled,
        };
        match health {
            crate::mcp::Health::Connected => self.say(format!("{name}: connected")),
            crate::mcp::Health::Reachable => {
                self.say(format!("{name}: answers now but was not loaded at startup — /reload or restart to use its tools"))
            }
            crate::mcp::Health::Down(e) => self.say(format!("{name}: down — {e}")),
            crate::mcp::Health::Disabled => self.say(format!("{name}: disabled in config")),
        }
        let tools: Vec<_> = manager.tools().iter().filter(|t| t.server == name).collect();
        if tools.is_empty() {
            self.say("  no tools registered");
        } else {
            self.say("  tools:");
            for t in tools {
                self.say(format!("    {}  ·  {}", t.name, one_line(&t.description)));
            }
        }
    }

    async fn print_status(&self) {
        let used = self.context_used().await;
        let limit = self.engine.cfg.limits.context_limit();
        let (used_k, limit_k) = (crate::tui::compact_tokens(used), crate::tui::compact_tokens(limit));
        let summary = format!("{}% · {used_k} / {limit_k}", used * 100 / limit.max(1));
        self.say("");
        self.say(format!("session  : {}", self.key));
        self.say(format!("provider : {}", self.current.provider));
        self.say(format!("base url : {}", self.current.base_url));
        self.say(format!("model    : {}", self.current.model));
        self.say(format!("name     : {}", self.current.name));
        self.say(format!("api key  : {}", if self.current.api_key.is_empty() { "missing" } else { "set" }));
        self.say(format!("permission: {}", self.engine.mode()));
        self.say(format!("reasoning: {}", self.current.reasoning_label()));
        self.say(format!("context  : {} ({}, limit {} tokens)", summary, fmt_count(used as i64), fmt_count(limit as i64)));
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
        let mut next = next;
        if next.reasoning.is_none() {
            next.reasoning = self.current.reasoning;
        }
        self.current = next;
        self.refresh_title();
        self.say(format!("model → {}", self.current.describe()));
    }

    /// `/connect` — interactive provider wizard.
    async fn connect_provider(&mut self) -> Result<()> {
        let mut cfg = self.engine.cfg.clone();
        let path = self.engine.cfg_path.clone();
        let mut prompter = ReplPrompter { repl: self };
        match connect::run_connect(&mut cfg, path.as_deref(), &mut prompter).await {
            Ok(done) => {
                // apply to the live engine
                self.engine.cfg = cfg;
                let target = done.preset.clone();
                let resolved = match target {
                    Some(p) => self.engine.cfg.resolve(Some(&p)),
                    None => self.engine.cfg.resolve(None),
                };
                if let Ok(r) = resolved {
                    self.current = r;
                    self.refresh_title();
                }
                self.say_scoped(format!("connected · {}", self.current.describe()), Scope::System);
            }
            Err(e) => {
                self.say_scoped(format!("connect failed: {e:#}"), Scope::Error);
            }
        }
        Ok(())
    }

    /// `/providers` — list configured providers; pick one to switch `[model]`
    /// to another of its models, see details, or delete it. Adding a new
    /// provider stays with `/connect`.
    async fn pick_provider(&mut self) -> Result<()> {
        let rows = connect::provider_rows(&self.engine.cfg);
        if rows.is_empty() {
            self.say_scoped("no providers configured; use /connect to add one", Scope::System);
            return Ok(());
        }
        self.say("");
        self.say_scoped(format!("current · {}", self.current.describe()), Scope::System);
        let labels: Vec<String> = rows.iter().map(|r| r.label.clone()).collect();
        let Some(i) = self.choose("Provider", &labels).await? else {
            self.say_scoped("cancelled", Scope::System);
            return Ok(());
        };
        let row = rows[i].clone();
        let mut actions = vec![("model", "use / change model  ·  pick a model and make it active".to_string())];
        actions.push(("details", "details  ·  url, dialect, key source, presets using it".to_string()));
        if row.custom {
            actions.push(("delete", "delete  ·  remove this provider from config.toml".to_string()));
        }
        actions.push(("back", "back".to_string()));
        let labels: Vec<String> = actions.iter().map(|(_, l)| l.clone()).collect();
        let Some(a) = self.choose(&format!("provider {}", row.name), &labels).await? else {
            self.say_scoped("cancelled", Scope::System);
            return Ok(());
        };
        match actions[a].0 {
            "model" => self.provider_switch_model(&row).await?,
            "details" => self.provider_details(&row),
            "delete" => {
                if !self.confirm_delete(&format!("delete provider {} from config?", row.name)).await? {
                    self.say_scoped("kept", Scope::System);
                    return Ok(());
                }
                let mut cfg = self.engine.cfg.clone();
                match connect::delete_provider(&mut cfg, &row.name) {
                    Ok(dangling) => match crate::config::Config::save(&self.config_file(), &cfg) {
                        Ok(()) => {
                            self.engine.cfg = cfg;
                            self.stamp = self.engine.fingerprint();
                            self.say_scoped(format!("deleted provider {}", row.name), Scope::System);
                            if !dangling.is_empty() {
                                self.say_scoped(
                                    format!("note: {} still point(s) at it and will fail to resolve", dangling.join(", ")),
                                    Scope::Error,
                                );
                            }
                        }
                        Err(e) => self.say_scoped(format!("could not update config: {e:#}"), Scope::Error),
                    },
                    Err(e) => self.say_scoped(format!("{e:#}"), Scope::Error),
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn provider_details(&self, row: &connect::ProviderRow) {
        let cfg = &self.engine.cfg;
        self.say("");
        self.say(format!("{}", self.paint("1", &row.name)));
        if let Some(c) = cfg.custom_provider(&row.name) {
            self.say(format!("  dialect : {}", c.dialect));
            self.say(format!("  base url: {}", c.base_url));
            self.say(format!("  key     : {}", c.key_state()));
            if !c.models.is_empty() {
                self.say(format!("  models  : {}", c.models.join(", ")));
            }
        } else {
            self.say(format!("  built-in [model] · base url: {}", cfg.model.base_url));
            self.say(format!("  model   : {}", cfg.model.model));
        }
        let users = connect::provider_users(cfg, &row.name);
        self.say(format!("  used by : {}", if users.is_empty() { "nothing".to_string() } else { users.join(", ") }));
    }

    /// Pick a model of `row` (its saved models + whatever the endpoint lists)
    /// and make it the active `[model]`, saved to config.
    async fn provider_switch_model(&mut self, row: &connect::ProviderRow) -> Result<()> {
        let endpoint = match connect::provider_endpoint(&self.engine.cfg, row) {
            Ok(r) => r,
            Err(e) => {
                self.say_scoped(format!("{e:#}"), Scope::Error);
                return Ok(());
            }
        };
        let mut models: Vec<String> = self
            .engine
            .cfg
            .custom_provider(&row.name)
            .map(|c| c.models.clone())
            .unwrap_or_default();
        match setup::list_models(&endpoint.provider, &endpoint.base_url, &endpoint.api_key).await {
            Ok(list) => {
                for m in list {
                    if !models.contains(&m) {
                        models.push(m);
                    }
                }
            }
            Err(e) => self.say_scoped(format!("could not list models: {e:#}"), Scope::Error),
        }
        const TYPE: &str = "type a model id…";
        let mut items: Vec<String> = models
            .iter()
            .map(|m| if row.active && *m == self.engine.cfg.model.model { format!("{m}  (current)") } else { m.clone() })
            .collect();
        items.push(TYPE.to_string());
        let Some(i) = self.choose(&format!("Model · {}", row.name), &items).await? else {
            self.say_scoped("cancelled", Scope::System);
            return Ok(());
        };
        let model = if i < models.len() {
            models[i].clone()
        } else {
            match self.prompt("model id › ").await? {
                Some(m) if !m.trim().is_empty() => m.trim().to_string(),
                _ => {
                    self.say_scoped("cancelled", Scope::System);
                    return Ok(());
                }
            }
        };
        let mut cfg = self.engine.cfg.clone();
        if let Err(e) = connect::switch_provider_model(&mut cfg, row, &model) {
            self.say_scoped(format!("{e:#}"), Scope::Error);
            return Ok(());
        }
        if let Err(e) = crate::config::Config::save(&self.config_file(), &cfg) {
            self.say_scoped(format!("could not update config: {e:#}"), Scope::Error);
            return Ok(());
        }
        self.engine.cfg = cfg;
        self.stamp = self.engine.fingerprint();
        match self.engine.cfg.resolve(None) {
            Ok(r) => {
                self.current = r;
                self.refresh_title();
                self.say_scoped(format!("provider → {} · {}", row.name, self.current.describe()), Scope::System);
            }
            Err(e) => self.say_scoped(format!("saved, but it does not resolve: {e:#}"), Scope::Error),
        }
        Ok(())
    }

    /// `/models` — interactive picker over presets and provider models.
    async fn pick_model(&mut self) -> Result<()> {
        self.say("");
        self.say_scoped(format!("current · {}", self.current.describe()), Scope::System);

        // presets from the config + the models the provider exposes
        let mut entries = connect::model_entries(&self.engine.cfg, &self.current);
        match setup::list_models(&self.current.provider, &self.current.base_url, &self.current.api_key).await {
            Ok(models) if !models.is_empty() => {
                for m in models {
                    let resolved = self.current.with_model(&m);
                    entries.push(connect::ModelEntry {
                        label: format!("model  {m}"),
                        preset: String::new(),
                        model: m,
                        provider: resolved.provider.clone(),
                        base_url: resolved.base_url.clone(),
                        current: false,
                    });
                }
            }
            Ok(_) => self.say_scoped("the provider returned no models", Scope::System),
            Err(e) => self.say_scoped(format!("could not list models: {e:#}"), Scope::Error),
        }

        if entries.is_empty() {
            self.say_scoped("nothing to pick; use /connect to add a provider", Scope::System);
            return Ok(());
        }

        let items: Vec<String> = entries.iter().map(|e| e.label.clone()).collect();
        let picked = if let Some(live) = self.live.as_mut() {
            live.choose("Model", &items).await?
        } else {
            // piped: numbered list + a number on stdin
            for (i, it) in items.iter().enumerate() {
                self.say(format!("  {:>3}) {}", i + 1, it));
            }
            let Some(input) = self.prompt("Model › ").await? else { return Ok(()) };
            match input.trim().parse::<usize>() {
                Ok(n) if n >= 1 && n <= entries.len() => Some(n - 1),
                Ok(_) => {
                    self.say_scoped(
                        format!("number out of range (1..{})", entries.len()),
                        Scope::Error,
                    );
                    None
                }
                Err(_) => {
                    // allow picking by model id, or filter the list by a query
                    let q = input.trim();
                    if let Some(i) = entries.iter().position(|e| e.model.eq_ignore_ascii_case(q)) {
                        Some(i)
                    } else {
                        let filtered = connect::filter_entries(&entries, q);
                        if filtered.len() == 1 {
                            Some(entries.iter().position(|e| e.model == filtered[0].model).unwrap_or(0))
                        } else if filtered.is_empty() {
                            self.say_scoped("no such model", Scope::Error);
                            None
                        } else {
                            let names: Vec<String> = filtered.iter().map(|e| e.label.clone()).collect();
                            self.say(format!("matches: {}", names.join(" · ")));
                            None
                        }
                    }
                }
            }
        };

        if let Some(idx) = picked {
            let entry = &entries[idx];
            self.current = match self.engine.cfg.resolve(Some(&entry.preset)) {
                Ok(r) if !entry.preset.is_empty() => r,
                _ => self.current.with_model(&entry.model),
            };
            self.refresh_title();
            self.say_scoped(format!("model → {}", self.current.describe()), Scope::System);
        } else {
            self.say_scoped("cancelled", Scope::System);
        }
        Ok(())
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
            self.say("  6) Clear this session's history");
            self.say("  7) Check & install update");
            self.say("  8) Help");
            self.say("  9) Quit");
            self.say(format!("  m) Permissions (current: {})", self.engine.mode().label()));
            self.say("  s) Sessions (list & resume)");
            self.say("  h) History (this session)");
            self.say("  0) Back to chat");
            let Some(choice) = self.prompt("menu › ").await? else { return Ok(false) };
            match choice.trim() {
                "1" => self.pick_model().await?,
                "2" => self.print_models(),
                "3" => self.pick_skill().await?,
                "4" => self.pick_mcp().await?,
                "5" => self.show_stats().await?,
                "6" => self.reset_session().await?,
                "7" => {
                    if let Err(e) = update::run(false, false).await {
                        self.say(format!("update error: {e:#}"));
                    }
                }
                "8" => self.print_help(),
                "m" | "p" | "permissions" | "permission" => {
                    self.pick_permission().await?;
                }
                "s" | "sessions" => self.pick_session().await?,
                "h" | "history" => self.show_history("").await?,
                "9" => {
                    self.say("bye");
                    return Ok(true);
                }
                "0" | "" | "b" | "back" => return Ok(false),
                other => self.say(format!("unknown choice {other}")),
            }
        }
    }

    /// `/compact` — summarise the older part of the session right now.
    async fn compact(&mut self) {
        self.say_scoped("compacting context…", Scope::System);
        let current = self.current.clone();
        let key = self.key.clone();
        let result = if let Some(live) = self.live.as_mut() {
            // Keep the spinner running while the model writes the summary.
            live.run_turn(|_approver, cancel, _steer| async {
                self.engine
                    .compact_session_resolved_with_cancel(&key, &current, cancel)
                    .await
            })
            .await
            .unwrap_or_else(|e| Err(e))
        } else {
            self.engine.compact_session_resolved(&key, &current).await
        };
        match result {
            Ok(r) if r.compacted => {
                self.say_scoped(
                    format!(
                        "compacted · {} → {} messages · ~{} → ~{} tokens",
                        r.before,
                        r.after,
                        fmt_count(r.tokens_before as i64),
                        fmt_count(r.tokens_after as i64)
                    ),
                    Scope::System,
                );
                if let Some(t) = r.titled {
                    self.say_scoped(format!("session titled: {t}"), Scope::System);
                    self.title = Some(t);
                    self.refresh_title();
                }
            }
            Ok(r) => self.say_scoped(
                format!(
                    "nothing to compact ({} messages; the last {} are always kept)",
                    r.before, self.engine.cfg.limits.compact_keep_recent
                ),
                Scope::System,
            ),
            Err(e) => {
                if let Some(msg) = crate::cancel::message(&e) {
                    self.say_scoped(msg.to_string(), Scope::System);
                } else {
                    self.say_scoped(format!("compact failed: {e:#}"), Scope::Error);
                }
            }
        }
        // The stored history changed size, so the gauge must follow.
        self.sync_context().await;
    }

    /// `/autocompact [on|off]` — show or toggle automatic compaction.
    fn autocompact(&mut self, arg: &str) {
        let limits = &self.engine.cfg.limits;
        let want = match arg.trim().to_ascii_lowercase().as_str() {
            "" | "status" => {
                self.say(format!(
                    "autocompact {} · at {:.0}% of {} tokens · keeps last {} messages",
                    if limits.auto_compact { "on" } else { "off" },
                    limits.compact_threshold * 100.0,
                    fmt_count(limits.context_budget as i64),
                    limits.compact_keep_recent
                ));
                self.say("switch: /autocompact on | /autocompact off");
                return;
            }
            "on" | "true" | "yes" | "1" | "enable" => true,
            "off" | "false" | "no" | "0" | "disable" => false,
            "toggle" => !limits.auto_compact,
            other => {
                self.say_scoped(format!("unknown value `{other}` (use on or off)"), Scope::Error);
                return;
            }
        };
        match self.engine.set_auto_compact(want) {
            Ok(saved) => {
                let state = if want { "on" } else { "off" };
                match saved {
                    Some(p) => self.say(format!("autocompact → {state} (saved to {})", p.display())),
                    None => self.say(format!("autocompact → {state}")),
                }
            }
            Err(e) => self.say_scoped(format!("autocompact → applied, but saving failed: {e:#}"), Scope::Error),
        }
    }

    async fn reset_session(&mut self) -> Result<()> {
        let mut store = self.engine.store.lock().await;
        let n = store.reset(&self.key)?;
        drop(store);
        self.sync_context().await;
        // Start over on a clean screen too: the old transcript, streamed
        // partials and scroll offset go, then the chat opens like a fresh one.
        self.pending_images.clear();
        self.pending_names.clear();
        self.transcript.clear();
        self.banner();
        self.say_scoped(format!("session cleared ({n} messages removed)"), Scope::System);
        Ok(())
    }

    /// `/new [name]` — start a fresh session; the old one stays in the store.
    /// Without a name, pick the lowest unused `chat-N`.
    ///
    /// A new session also means a clean screen: the log is wiped and the banner
    /// re-printed, so nothing from the previous chat is left on screen. History is
    /// not deleted — `/sessions` or `/session <old-name>` brings it back.
    async fn new_session(&mut self, arg: &str) -> Result<()> {
        let name = arg.trim();
        let key = if name.is_empty() {
            // Never hand back the key we are sitting on: a session that was
            // never written to does not exist in the store yet, so a plain
            // "lowest free" scan would return the current key again.
            let current = self.key.clone();
            self.next_free_chat_key(Some(&current)).await?
        } else {
            crate::session::cli_key(name)
        };
        let previous = self.key.clone();
        let carried: i64 = self.switch_session_quiet(key).await?;
        // An empty session handed out by `/new` is disposable: leaving the chat
        // without ever prompting deletes it again.
        if self.key != previous {
            self.disposable.push(self.key.clone());
        }
        // Clear after the switch so the old transcript and any status lines are
        // gone, then open exactly like a freshly started chat.
        self.transcript.clear();
        self.banner();
        // The start screen already offers the session just left.
        if previous != self.key && self.live.is_none() {
            self.say_scoped(format!("was {previous} — /sessions to resume it"), Scope::System);
        }
        if carried > 0 {
            // A name that already existed resumes its history (context included)
            // but still starts on a clean screen, so say how much was carried.
            self.say_scoped(
                format!("resumed with {carried} stored messages — /history to see them"),
                Scope::System,
            );
        }
        Ok(())
    }

    /// Lowest unused `cli:chat-N` key, skipping `current` when given so a
    /// deleted session is never handed straight back.
    async fn next_free_chat_key(&self, current: Option<&str>) -> Result<String> {
        let store = self.engine.store.lock().await;
        store.new_chat_key(current)
    }

    /// Repaint the window title after a session or model change.
    fn refresh_title(&mut self) {
        let label = self.label();
        if let Some(live) = self.live.as_mut() {
            live.set_title(format!("hx chat · {label}"));
            self.sync_location();
        }
    }

    /// The session line as shown to the user: the key, and the title when one
    /// is set — `key — title`, or just the key while untitled.
    fn label(&self) -> String {
        session_label(&self.key, self.title.as_deref())
    }

    /// ` — {title}` when the session has a title, otherwise empty — for
    /// messages that already print the key.
    fn title_label(&self) -> String {
        match self.title.as_deref() {
            Some(t) if !t.trim().is_empty() => format!(" — {t}"),
            _ => String::new(),
        }
    }

    /// Push the working directory + current session (key and title) into the
    /// header.
    fn sync_location(&self) {
        let dir = self.engine.workdir.display().to_string();
        self.transcript
            .set_location(&dir, &session_label(&self.key, self.title.as_deref()));
    }

    /// Point the REPL at another session key and refresh the UI. Each session
    /// carries its own remembered model/permission, so switching restores what
    /// that session was last left in; `stash` is false only when the session
    /// being left no longer exists (its settings were just deleted).
    async fn switch_session(&mut self, key: String) -> Result<()> {
        self.switch_session_with(key, true, true).await.map(|_| ())
    }

    /// Switch without the "session → …" announcement — `/new` prints its own
    /// banner after wiping the log, and on a pipe the announcement would already
    /// have been written out before the clear could take it back.
    async fn switch_session_quiet(&mut self, key: String) -> Result<i64> {
        self.switch_session_with(key, true, false).await
    }

    async fn switch_session_from(&mut self, key: String, stash: bool) -> Result<()> {
        self.switch_session_with(key, stash, true).await.map(|_| ())
    }

    async fn switch_session_with(
        &mut self,
        key: String,
        stash: bool,
        announce: bool,
    ) -> Result<i64> {
        if stash {
            // Persist the session being left under its own key.
            self.remember()?;
        }
        let previous = std::mem::replace(&mut self.key, key);
        self.remembered = crate::config::load_session_settings(&self.key);
        self.title = {
            let store = self.engine.store.lock().await;
            store.title(&self.key).ok().flatten()
        };
        self.pending_images.clear();
        self.pending_names.clear();
        self.apply_remembered();
        self.sync_context().await;
        self.refresh_title();
        let (messages, turns) = {
            let store = self.engine.store.lock().await;
            match store.find(&self.key)? {
                Some(s) => (s.messages, s.turns),
                None => (0, 0),
            }
        };
        if !announce {
            return Ok(messages);
        }
        let label = self.label();
        if messages == 0 && previous == self.key {
            self.say(format!("session → {label} (empty — send a message to start it)"));
        } else if messages == 0 {
            self.say(format!("session → {label} (new, was {previous})"));
        } else {
            self.say(format!("session → {label} ({messages} messages · {turns} turns, was {previous})"));
            self.say("type /history to review it, or just continue chatting");
        }
        Ok(messages)
    }

    /// Re-arm the model/permission remembered for the current session. A
    /// session nothing was remembered for keeps whatever is armed now — being
    /// switched to is not a reason to change the user's model under them — and
    /// the next `remember` stores it as that session's own setting. A remembered
    /// model that no longer resolves is skipped rather than fatal.
    fn apply_remembered(&mut self) {
        let Some(settings) = self.remembered.clone() else {
            self.sync_status();
            return;
        };
        if let Ok(resolved) = settings.resolve(&self.engine.cfg) {
            self.current = resolved;
        }
        if let Some(m) = settings.mode.trim().parse::<PermissionMode>().ok() {
            self.engine.set_mode(m);
        }
        self.sync_status();
    }

    /// `/session [name|rename <new>|delete [name]]`.
    async fn handle_session(&mut self, arg: &str) -> Result<()> {
        let arg = arg.trim();
        if arg.is_empty() {
            let t = self.title_label();
            let store = self.engine.store.lock().await;
            match store.find(&self.key)? {
                Some(s) => self.say(format!(
                    "session : {}{} · {} messages · {} turns · model {}",
                    s.key, t, s.messages, s.turns, s.model
                )),
                None => self.say(format!(
                    "session : {}{} (no messages yet)",
                    self.key,
                    self.title_label()
                )),
            }
            self.say("switch: /session <name> · rename: /session rename <new> · delete: /session delete [name]");
            return Ok(());
        }
        let (sub, rest) = arg
            .split_once(char::is_whitespace)
            .map(|(a, b)| (a, b.trim()))
            .unwrap_or((arg, ""));
        match sub {
            "rename" | "mv" => {
                if rest.is_empty() {
                    self.say_scoped("usage: /session rename <new-name>", Scope::Error);
                    return Ok(());
                }
                let target = crate::session::cli_key(rest);
                let mut store = self.engine.store.lock().await;
                match store.rename(&self.key, &target) {
                    Ok(()) => {
                        drop(store);
                        let previous = std::mem::replace(&mut self.key, target);
                        // The remembered model/permission follow the rename.
                        if let Err(e) = crate::config::move_session_settings(&previous, &self.key) {
                            tracing::warn!("could not move settings for {previous}: {e:#}");
                        }
                        self.remembered = crate::config::load_session_settings(&self.key);
                        self.sync_status();
                        self.refresh_title();
                        self.say(format!("session renamed → {} (was {})", self.key, previous));
                    }
                    Err(e) => self.say_scoped(format!("rename failed: {e}"), Scope::Error),
                }
                Ok(())
            }
            "delete" | "rm" => {
                let target = if rest.is_empty() {
                    self.key.clone()
                } else {
                    let store = self.engine.store.lock().await;
                    store.resolve_key(rest)?
                };
                let (messages, turns) = {
                    let store = self.engine.store.lock().await;
                    match store.find(&target)? {
                        Some(s) => (s.messages, s.turns),
                        None => {
                            self.say_scoped(format!("no session `{target}`"), Scope::Error);
                            return Ok(());
                        }
                    }
                };
                let question = format!(
                    "delete session `{target}` ({messages} messages, {turns} turns)? this cannot be undone"
                );
                if !self.confirm_delete(&question).await? {
                    self.say("cancelled");
                    return Ok(());
                }
                let mut store = self.engine.store.lock().await;
                let removed = store.delete(&target)?;
                drop(store);
                if !removed {
                    self.say_scoped(format!("no session `{target}`"), Scope::Error);
                    return Ok(());
                }
                self.say(format!("session deleted · {target}"));
                // A deleted session's remembered model/permission go with it.
                if let Err(e) = crate::config::forget_session_settings(&target) {
                    tracing::warn!("could not drop settings for {target}: {e:#}");
                }
                if target == self.key {
                    // Land on cli:default (what a fresh `hx chat` opens); if
                    // that is the key just deleted, take the lowest free one.
                    let key = if target == "cli:default" {
                        let current = self.key.clone();
                        self.next_free_chat_key(Some(&current)).await?
                    } else {
                        "cli:default".to_string()
                    };
                    // The session just deleted must not be written to again.
                    self.switch_session_from(key, false).await?;
                }
                Ok(())
            }
            _ => {
                let key = crate::session::cli_key(arg);
                self.switch_session(key).await?;
                Ok(())
            }
        }
    }

    /// Ask before deleting a session: a TTY picker, or y/N on a pipe.
    async fn confirm_delete(&mut self, question: &str) -> Result<bool> {
        if let Some(live) = self.live.as_mut() {
            let items = vec!["no — keep it".to_string(), "yes — delete it".to_string()];
            let picked = live.choose(question, &items).await?;
            return Ok(picked == Some(1));
        }
        self.say(question);
        let Some(answer) = self.prompt("delete? [y/N] › ").await? else { return Ok(false) };
        let a = answer.trim().to_ascii_lowercase();
        Ok(a == "y" || a == "yes")
    }

    /// `/sessions` — list stored sessions and switch to the one picked.
    async fn pick_session(&mut self) -> Result<()> {
        let rows = {
            let store = self.engine.store.lock().await;
            let rows = store.list()?;
            let mut with_preview = Vec::with_capacity(rows.len());
            for row in rows {
                let p = store.preview(&row.id, 48)?.unwrap_or_default();
                with_preview.push((row, p));
            }
            with_preview
        };
        if rows.is_empty() {
            self.say("no sessions yet — type a message to start one");
            return Ok(());
        }
        self.say("");
        self.say_scoped(format!("{} sessions (current: {})", rows.len(), self.key), Scope::System);
        // Pad the key column to the longest key in the list (min 16).
        let key_w = rows.iter().map(|(r, _)| r.key.chars().count()).max().unwrap_or(16).max(16);
        let items: Vec<String> = rows
            .iter()
            .map(|(r, p)| {
                let mark = if r.key == self.key { "*" } else { " " };
                let when = chrono::DateTime::from_timestamp(r.updated, 0)
                    .map(|d| d.format("%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                let title = if r.title.trim().is_empty() { p.clone() } else { r.title.clone() };
                let p = if p.is_empty() { "(empty)" } else { p };
                format!(
                    "{mark} {key:<kw$} {title:<20} {when}  {p}",
                    key = truncate_display(&r.key, 28),
                    title = truncate_display(&title, 20),
                    when = when,
                    p = p,
                    kw = key_w
                )
            })
            .collect();

        let picked = if let Some(live) = self.live.as_mut() {
            live.choose("Session", &items).await?
        } else {
            for (i, it) in items.iter().enumerate() {
                self.say(format!("  {:>3}) {}", i + 1, it));
            }
            let Some(input) = self.prompt("session (number or name) › ").await? else {
                return Ok(());
            };
            self.resolve_session_choice(&rows, input.trim())
        };

        match picked {
            Some(idx) => {
                let key = rows[idx].0.key.clone();
                self.switch_session(key).await?;
            }
            None => self.say_scoped("cancelled", Scope::System),
        }
        Ok(())
    }

    /// Map what the user typed in the piped session prompt to a row index:
    /// a number, an exact key, a bare name, or a unique substring.
    fn resolve_session_choice(
        &self,
        rows: &[(crate::session::SessionRow, String)],
        input: &str,
    ) -> Option<usize> {
        if input.is_empty() {
            return None;
        }
        if let Ok(n) = input.parse::<usize>() {
            if n >= 1 && n <= rows.len() {
                return Some(n - 1);
            }
            self.say_scoped(format!("number out of range (1..{})", rows.len()), Scope::Error);
            return None;
        }
        if let Some(i) = rows.iter().position(|(r, _)| r.key == input) {
            return Some(i);
        }
        let prefixed = crate::session::cli_key(input);
        if let Some(i) = rows.iter().position(|(r, _)| r.key == prefixed) {
            return Some(i);
        }
        let q = input.to_ascii_lowercase();
        let matches: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, (r, _))| r.key.to_ascii_lowercase().contains(&q))
            .map(|(i, _)| i)
            .collect();
        match matches.len() {
            0 => {
                self.say_scoped("no such session", Scope::Error);
                None
            }
            1 => Some(matches[0]),
            _ => {
                let names: Vec<&str> = matches.iter().map(|&i| rows[i].0.key.as_str()).collect();
                self.say(format!("matches: {}", names.join(" · ")));
                None
            }
        }
    }

    /// `/history [n|all]` — print the stored messages of the current session.
    async fn show_history(&mut self, arg: &str) -> Result<()> {
        let arg = arg.trim();
        let limit = match arg {
            "" => 20usize,
            "all" | "*" => 0,
            other => match other.parse::<usize>() {
                Ok(n) if n > 0 => n,
                _ => {
                    self.say_scoped("usage: /history [n|all]", Scope::Error);
                    return Ok(());
                }
            },
        };
        let (key, mut rows) = {
            let store = self.engine.store.lock().await;
            let Some(row) = store.find(&self.key)? else {
                self.say(format!("no history for {} yet", self.key));
                return Ok(());
            };
            (row.key, store.load_with_ts(&row.id)?)
        };
        if rows.is_empty() {
            self.say(format!("no history for {} yet", key));
            return Ok(());
        }
        let total = rows.len();
        if limit > 0 && total > limit {
            rows.drain(..total - limit);
        }
        self.say("");
        self.say_scoped(
            format!(
                "history · {} · showing {}{} of {} messages",
                key,
                rows.len(),
                if rows.len() < total { " (newest)" } else { "" },
                total
            ),
            Scope::System,
        );
        let lines = format_history(&rows);
        for (scope, text) in lines {
            self.say_scoped(text, scope);
        }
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
        self.reload_if_changed().await;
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
                    Err(e) => self.say_scoped(format!("image error: {e}"), Scope::Error),
                }
            }
        } else if !names.is_empty() {
            self.say_scoped(format!("image  {}", names.join(", ")), Scope::Tool);
        }
        let shown = input.trim_start_matches('\u{203a}').trim_start();
        // A prompt that came out of the queue was already printed as a `queue`
        // row while it waited; printing it again would duplicate the user line.
        if std::mem::take(&mut self.skip_prompt_echo) {
            self.transcript.flush_stream();
        } else if self.live.is_none() {
            // piped: the prompt line already shows the text
            self.transcript.push(shown.to_string(), Scope::User);
        } else {
            self.say_scoped(shown.to_string(), Scope::User);
        }

        let transcript = self.transcript.clone();
        let piped = self.live.is_none();
        let mut emit = move |ev: AgentEvent| {
            match ev {
            AgentEvent::TextDelta(t) => {
                // In piped mode there is no renderer, so mirror the stream to stdout.
                if piped {
                    transcript.push_text(&t);
                    print!("{}", crate::tui::strip_markdown(&t));
                    let _ = std::io::stdout().flush();
                } else {
                    // The renderer types it out word by word.
                    transcript.stream_text(&t);
                }
            }
            AgentEvent::ToolStart { name, detail } => {
                transcript.finish_partial();
                if piped {
                    let d: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
                    let d: String = d.chars().take(120).collect();
                    println!();
                    println!("{}", crate::tui::scope_prefix(Scope::Tool, &format!("→ {name}  {d}")));
                }
                transcript.tool_started(&name, &detail);
            }
            AgentEvent::ToolEnd { name, ok, preview, output } => {
                transcript.finish_partial();
                if piped {
                    let mark = if ok { "✓" } else { "✗" };
                    let scope = if ok { Scope::Tool } else { Scope::ToolFail };
                    println!("{}", crate::tui::scope_prefix(scope, &format!("{mark} {name}  {preview}")));
                }
                transcript.tool_finished(&name, ok, &preview, &output);
            }
            AgentEvent::Warning(w) => {
                transcript.finish_partial();
                if piped {
                    println!("{}", crate::tui::scope_prefix(Scope::Error, &w));
                }
                transcript.push(w, Scope::Error);
            }
            // Realtime context meter: the estimate grows while the answer and
            // tool output stream, so the percentage moves without a command.
            AgentEvent::ContextUpdate { used } => transcript.set_context_used(used),
            // A Ctrl+S instruction just became part of this turn's history: show
            // it as the user message it is and retire the "to steer" counter.
            AgentEvent::Steered { text } => {
                transcript.finish_partial();
                transcript.clear_steer_pending();
                transcript.push(text, Scope::User);
            }
            // Captured above; the header repaint happens after the turn.
            AgentEvent::Title(_) => {}
            }
        };

        let info = self.busy_info();
        let outcome = if let Some(live) = self.live.as_mut() {
            live.set_busy_info(info);
            live.run_turn(|approver, cancel, steer| async {
                self.engine
                    .turn_resolved_approved_images_with_cancel(
                        &self.key,
                        &current,
                        &prompt,
                        images,
                        &mut emit,
                        approver,
                        cancel,
                        steer,
                    )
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
                let secs = o.elapsed.as_secs_f32().max(0.1);
                let steps = if o.steps == 1 { "1 step".to_string() } else { format!("{} steps", o.steps) };
                let cached = if u.cache_read > 0 { format!(" ({cache_pct:.0}% cached)") } else { String::new() };
                let footer = format!(
                    "Done in {secs:.1}s, {steps}. {} in{cached}, {} out, {:.0} tok/s.",
                    crate::tui::compact_tokens(u.input as usize),
                    crate::tui::compact_tokens(u.output as usize),
                    u.output as f32 / secs,
                );
                if self.live.is_none() {
                    self.say("");
                }
                self.say_scoped(footer, Scope::Done);
                if o.truncated {
                    self.say_scoped(
                        "reply cut off at max_tokens — raise [limits] max_tokens if this repeats",
                        Scope::Error,
                    );
                }
                if o.step_limit_hit {
                    self.say_scoped(
                        "step limit hit — the job may be unfinished. Type \"lanjut\" to continue.",
                        Scope::Error,
                    );
                }
            }
            Err(e) => {
                if let Some(msg) = crate::cancel::message(&e) {
                    self.say_scoped(msg.to_string(), Scope::System);
                } else {
                    self.say_scoped(format!("error: {e:#}"), Scope::Error);
                }
            }
        }
        // A compaction inside the turn may have derived a new title; the engine
        // has already persisted it, so pick it up and repaint the header.
        let stored_title = {
            let store = self.engine.store.lock().await;
            store.title(&self.key).ok().flatten()
        };
        if stored_title.is_some() && stored_title != self.title {
            self.say_scoped(
                format!("session titled: {}", stored_title.as_deref().unwrap_or_default()),
                Scope::System,
            );
            self.title = stored_title;
            self.refresh_title();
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

/// Render stored messages as `(scope, line)` pairs for `/history`.
/// Text is split per line; tool calls and images become one summary line.
fn format_history(rows: &[(crate::model::Message, i64)]) -> Vec<(Scope, String)> {
    let mut out: Vec<(Scope, String)> = Vec::new();
    for (msg, _ts) in rows {
        let scope = match msg.role {
            crate::model::Role::User => Scope::User,
            crate::model::Role::Assistant => Scope::Assistant,
        };
        for part in &msg.parts {
            match part {
                Part::Text { text } => {
                    for line in text.lines() {
                        out.push((scope, line.to_string()));
                    }
                }
                Part::ToolUse { name, .. } => out.push((Scope::Tool, format!("→ {name}"))),
                Part::ToolResult { content, is_error, .. } => {
                    let mark = if *is_error { "✗" } else { "✓" };
                    let flat = content.split_whitespace().collect::<Vec<_>>().join(" ");
                    let flat = crate::session::clip_chars(&flat, 100);
                    out.push((Scope::Tool, format!("{mark} {flat}")));
                }
                Part::Image { .. } => out.push((Scope::Tool, "[image]".to_string())),
            }
        }
    }
    out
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

/// Adapter that lets the shared `connect` wizard ask questions from the REPL.
struct ReplPrompter<'a> {
    repl: &'a mut Repl,
}

impl Prompter for ReplPrompter<'_> {
    fn ask<'a>(
        &'a mut self,
        label: &'a str,
        default: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            let shown = match default {
                Some(d) if !d.is_empty() => format!("{label} [{d}] "),
                _ => format!("{label} "),
            };
            let answer = if let Some(live) = self.repl.live.as_mut() {
                match live.read_line(&shown).await? {
                    crate::tui::PromptResult::Line(l) => l,
                    _ => return Ok(default.unwrap_or("").to_string()),
                }
            } else {
                print!("{shown}");
                let _ = std::io::stdout().flush();
                read_line_plain()?
            };
            let trimmed = answer.trim().to_string();
            if trimmed.is_empty() {
                Ok(default.unwrap_or("").to_string())
            } else {
                Ok(trimmed)
            }
        })
    }

    fn ask_hidden<'a>(
        &'a mut self,
        label: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(async move {
            let shown = format!("{label} ");
            let answer = if let Some(live) = self.repl.live.as_mut() {
                match live.read_secret(&shown).await? {
                    crate::tui::PromptResult::Line(l) => l,
                    _ => String::new(),
                }
            } else {
                print!("{shown}");
                let _ = std::io::stdout().flush();
                read_line_plain()?
            };
            Ok(answer.trim().to_string())
        })
    }

    fn confirm<'a>(
        &'a mut self,
        label: &'a str,
        default_yes: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>> {
        Box::pin(async move {
            let hint = if default_yes { "Y/n" } else { "y/N" };
            loop {
                let answer = self.ask(&format!("{label} [{hint}]"), None).await?;
                let a = answer.trim().to_ascii_lowercase();
                if a.is_empty() {
                    return Ok(default_yes);
                }
                if a == "y" || a == "yes" {
                    return Ok(true);
                }
                if a == "n" || a == "no" {
                    return Ok(false);
                }
            }
        })
    }

    fn choose<'a>(
        &'a mut self,
        label: &'a str,
        items: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<usize>> + Send + 'a>> {
        Box::pin(async move {
            if items.is_empty() {
                anyhow::bail!("nothing to choose from");
            }
            let picked = if let Some(live) = self.repl.live.as_mut() {
                live.choose(label, items).await?
            } else {
                for (i, it) in items.iter().enumerate() {
                    println!("  {:>3}) {}", i + 1, it);
                }
                print!("{label} › ");
                let _ = std::io::stdout().flush();
                let buf = read_line_plain()?;
                buf.trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| if n >= 1 && n <= items.len() { Some(n - 1) } else { None })
            };
            match picked {
                Some(i) => Ok(i),
                None => anyhow::bail!("cancelled"),
            }
        })
    }

    fn note(&mut self, text: &str) {
        self.repl.say_scoped(text.to_string(), Scope::System);
    }
}

/// One clean line for picker rows. Em/en-dashes become `-`, because the
/// picker treats ` — ` rows as section headers.
fn one_line(s: &str) -> String {
    s.replace(['—', '–'], "-").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn mcp_name(c: &crate::config::McpServerConfig) -> String {
    let n = c.name.trim();
    if n.is_empty() { "<unnamed>".into() } else { n.into() }
}

/// The folder holding a skill's SKILL.md.
fn skill_dir(s: &crate::skills::Skill) -> std::path::PathBuf {
    s.path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| s.path.clone())
}

/// Read one line from stdin without echoing (used when stdout is not a TTY).
fn read_line_plain() -> Result<String> {
    let mut buf = String::new();
    let mut byte = [0u8; 1];
    loop {
        match std::io::stdin().read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if byte[0] == b'\n' {
            break;
        }
        if byte[0] != b'\r' {
            buf.push(byte[0] as char);
        }
    }
    Ok(buf)
}
