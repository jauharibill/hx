use crate::agent::{default_system, Agent, AgentEvent, TurnOutcome};
use crate::agents;
use crate::cancel::{Cancel, Steer};
use crate::config::{Config, ResolvedModel};
use crate::guard::{self, Approver, PermissionMode};
use crate::mcp::McpManager;
use crate::model::estimate_tokens;
use crate::provider::{anthropic::Anthropic, codex::Codex, openai::OpenAiCompat, Provider};
use crate::session::Store;
use crate::skills::{self, Skill};
use crate::tools::ToolRegistry;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

/// Result of a manual `/compact`.
#[derive(Clone, Debug)]
pub struct CompactReport {
    pub before: usize,
    pub after: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
    /// False when there was nothing to compact (too short a history).
    pub compacted: bool,
    /// The title auto-derived from the new summary, when one was produced.
    pub titled: Option<String>,
}

/// What `Engine::reload` changed: (before, after) counts.
#[derive(Clone, Debug)]
pub struct ReloadReport {
    pub skills: (usize, usize),
    pub agents_files: (usize, usize),
    pub presets: usize,
    pub mcp_servers: usize,
    pub mcp_reconnected: bool,
}

fn mcp_fingerprint(cfg: &Config) -> String {
    toml::to_string(&cfg.mcp).unwrap_or_default()
}

pub struct Engine {
    pub cfg: Config,
    pub store: Arc<AsyncMutex<Store>>,
    pub workdir: PathBuf,
    pub allow_shell: bool,
    pub skills: Vec<Skill>,
    /// AGENTS.md-style files loaded into the system prompt at startup.
    pub agents_files: Vec<agents::MemoryFile>,
    /// Path of the config file, when it came from disk (used by `/connect`).
    pub cfg_path: Option<PathBuf>,
    mode: PermissionMode,
    /// `--reasoning` from the command line; beats the config on every turn.
    pub reasoning_override: Option<crate::reasoning::Level>,
    providers: Mutex<HashMap<String, Arc<dyn Provider>>>,
    mcp: Arc<OnceCell<Arc<McpManager>>>,
}

impl Engine {
    pub fn new(cfg: Config, store: Store, workdir: Option<PathBuf>, allow_shell: bool) -> Self {
        let wd = workdir.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let skills = skills::discover(&wd, &cfg.skills);
        let agents_files = agents::discover(&wd, &cfg.agents);
        let mode = cfg.guardrails.mode;
        Engine {
            cfg,
            store: Arc::new(AsyncMutex::new(store)),
            workdir: wd,
            allow_shell,
            skills,
            agents_files,
            cfg_path: None,
            mode,
            reasoning_override: None,
            providers: Mutex::new(HashMap::new()),
            mcp: Arc::new(OnceCell::new()),
        }
    }

    /// Remember where the config came from, so `/connect` can write it back.
    pub fn with_config_path(mut self, path: Option<PathBuf>) -> Self {
        self.cfg_path = path;
        self
    }

    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: PermissionMode) {
        self.mode = mode;
    }

    /// Toggle automatic context compaction. When the config came from disk it
    /// is written back; the path is returned so the caller can confirm.
    pub fn set_auto_compact(&mut self, enabled: bool) -> Result<Option<PathBuf>> {
        self.cfg.limits.auto_compact = enabled;
        if let Some(path) = &self.cfg_path {
            Config::set_bool(path, "limits", "auto_compact", enabled)?;
            return Ok(Some(path.clone()));
        }
        Ok(None)
    }

    /// Manual context compaction (`/compact`): summarise the session's stored
    /// history now and persist the compacted result.
    pub async fn compact_session_resolved(&self, session_key: &str, resolved: &ResolvedModel) -> Result<CompactReport> {
        self.compact_session_resolved_with_cancel(session_key, resolved, Cancel::new()).await
    }

    /// [`Engine::compact_session_resolved`] with Esc cancellation wired in.
    pub async fn compact_session_resolved_with_cancel(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        cancel: Cancel,
    ) -> Result<CompactReport> {
        let sid = {
            let mut store = self.store.lock().await;
            store.session_id(session_key, &resolved.name)?
        };
        let mut history = {
            let store = self.store.lock().await;
            store.load(&sid)?
        };
        let tokens_before = estimate_tokens(&history);
        let before = history.len();
        let agent = self.compactor(resolved, cancel)?;
        let mut derived: Option<String> = None;
        let compacted = agent
            .compact_now(&mut history, &mut |ev: AgentEvent| {
                if let AgentEvent::Title(t) = &ev {
                    derived = Some(t.clone());
                }
            })
            .await?;
        let titled = derived.clone();
        if compacted {
            let mut store = self.store.lock().await;
            store.replace_messages(&sid, &history)?;
            if let Some(t) = &derived {
                let _ = store.set_title(session_key, t);
            }
        }
        Ok(CompactReport {
            before,
            after: history.len(),
            tokens_before,
            tokens_after: estimate_tokens(&history),
            compacted,
            titled,
        })
    }

    /// A summariser-only agent for compaction: no tools, no system prompt.
    fn compactor(&self, resolved: &ResolvedModel, cancel: Cancel) -> Result<Agent> {
        let tools = ToolRegistry::new(Vec::new(), self.workdir.clone(), self.cfg.limits.clone());
        Ok(Agent::new(
            self.provider(resolved)?,
            resolved.model.clone(),
            String::new(),
            tools,
            false,
            self.cfg.limits.max_steps,
            self.cfg.limits.max_tokens,
            self.cfg.limits.context_budget,
        )
        .with_mode(self.mode())
        .with_cancel(cancel)
        .with_auto_compact(false, self.cfg.limits.compact_threshold, self.cfg.limits.compact_keep_recent))
    }

    /// Swap in a freshly loaded config without restarting: skills and
    /// AGENTS.md files are rediscovered, cached provider clients are dropped
    /// (new keys/base URLs apply on the next turn), and MCP servers are
    /// reconnected only when `[mcp]` actually changed. The permission mode the
    /// session armed is kept. Returns what changed, for the chat log.
    pub fn reload(&mut self, cfg: Config) -> ReloadReport {
        let before_skills = self.skills.len();
        let before_agents = self.agents_files.len();
        let mcp_changed = mcp_fingerprint(&self.cfg) != mcp_fingerprint(&cfg);
        self.skills = skills::discover(&self.workdir, &cfg.skills);
        self.agents_files = agents::discover(&self.workdir, &cfg.agents);
        self.providers.lock().unwrap().clear();
        if mcp_changed {
            // Dropping the old manager kills its stdio children (kill_on_drop);
            // the next turn connects the new list lazily.
            self.mcp = Arc::new(OnceCell::new());
        }
        let report = ReloadReport {
            skills: (before_skills, self.skills.len()),
            agents_files: (before_agents, self.agents_files.len()),
            presets: cfg.preset.len(),
            mcp_servers: cfg.mcp.servers.len(),
            mcp_reconnected: mcp_changed,
        };
        self.cfg = cfg;
        report
    }

    /// Cheap signature of everything `reload` would pick up: the config file,
    /// every skill root and SKILL.md, and the AGENTS.md-style files (path +
    /// mtime + size). Compared before each turn to auto-reload.
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let stamp = |p: &std::path::Path, h: &mut std::collections::hash_map::DefaultHasher| {
            p.hash(h);
            if let Ok(m) = std::fs::metadata(p) {
                m.len().hash(h);
                if let Ok(t) = m.modified() {
                    t.hash(h);
                }
            }
        };
        if let Some(path) = &self.cfg_path {
            stamp(path, &mut h);
        }
        for root in skills::roots(&self.workdir, &self.cfg.skills) {
            stamp(&root, &mut h);
            stamp(&root.join("SKILL.md"), &mut h);
            if let Ok(rd) = std::fs::read_dir(&root) {
                let mut dirs: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
                dirs.sort();
                for d in dirs {
                    stamp(&d.join("SKILL.md"), &mut h);
                }
            }
        }
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let specs: Vec<String> = if self.cfg.agents.files.is_empty() {
            agents::DEFAULT_FILES.iter().map(|s| s.to_string()).collect()
        } else {
            self.cfg.agents.files.clone()
        };
        for spec in specs {
            stamp(&agents::resolve(&self.workdir, &home, &spec), &mut h);
        }
        h.finish()
    }

    /// The shared slot holding the MCP manager, for background work (the chat
    /// sidebar's health loop) that must connect through the same handles.
    pub fn mcp_cell(&self) -> Arc<OnceCell<Arc<McpManager>>> {
        self.mcp.clone()
    }

    /// Connect configured MCP servers once (lazy), sharing handles across turns.
    pub async fn mcp(&self) -> Arc<McpManager> {
        self.mcp
            .get_or_init(|| async { McpManager::connect(&self.cfg.mcp.servers).await })
            .await
            .clone()
    }

    /// Reasoning to request for this turn. Anthropic thinking needs signed
    /// thinking blocks echoed back with tool results, which hx does not keep
    /// yet, so it is skipped there with a warning.
    fn reasoning_for(
        &self,
        resolved: &ResolvedModel,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Option<(crate::reasoning::Level, crate::reasoning::Style)> {
        let level = resolved.reasoning?;
        if matches!(resolved.provider.as_str(), "anthropic" | "claude_subscription") {
            emit(AgentEvent::Warning(format!(
                "reasoning `{level}` is not supported on the anthropic dialect yet; sending without it"
            )));
            return None;
        }
        Some((level, resolved.reasoning_style()))
    }

    pub fn provider(&self, m: &ResolvedModel) -> Result<Arc<dyn Provider>> {
        let key = format!("{}|{}|{}|{}", m.provider, m.base_url, m.api_key, m.stream_usage);
        if let Some(p) = self.providers.lock().unwrap().get(&key) {
            return Ok(p.clone());
        }
        let p: Arc<dyn Provider> = match m.provider.as_str() {
            "anthropic" => Arc::new(Anthropic::new(&m.base_url, &m.api_key)),
            "claude_subscription" => Arc::new(Anthropic::subscription(&m.base_url)),
            "codex" => Arc::new(Codex::new(&m.base_url)),
            "openai_compat" | "openai" | "custom" => Arc::new(OpenAiCompat::new(&m.base_url, &m.api_key, m.stream_usage)),
            other => return Err(anyhow!("unknown provider `{other}` (use openai_compat, anthropic, claude_subscription or codex)")),
        };
        self.providers.lock().unwrap().insert(key, p.clone());
        Ok(p)
    }

    /// Run one turn against a session key (e.g. "cli:default", "tg:12345").
    pub async fn turn(
        &self,
        session_key: &str,
        model_name: Option<&str>,
        input: &str,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<TurnOutcome> {
        self.turn_with_approver(session_key, model_name, input, Vec::new(), emit, None).await
    }

    /// One turn that carries image attachments (used by the chat channels).
    pub async fn turn_with_images(
        &self,
        session_key: &str,
        model_name: Option<&str>,
        input: &str,
        images: Vec<crate::model::Part>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<TurnOutcome> {
        self.turn_with_approver(session_key, model_name, input, images, emit, None).await
    }

    /// One turn with an interactive approval callback (used by `hx run`).
    pub async fn turn_approved(
        &self,
        session_key: &str,
        model_name: Option<&str>,
        input: &str,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Approver,
    ) -> Result<TurnOutcome> {
        self.turn_with_approver(session_key, model_name, input, Vec::new(), emit, Some(approver)).await
    }

    /// One turn with an approval callback and image attachments (used by `hx run --image`).
    pub async fn turn_approved_images(
        &self,
        session_key: &str,
        model_name: Option<&str>,
        input: &str,
        images: Vec<crate::model::Part>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Approver,
    ) -> Result<TurnOutcome> {
        self.turn_with_approver(session_key, model_name, input, images, emit, Some(approver)).await
    }

    async fn turn_with_approver(
        &self,
        session_key: &str,
        model_name: Option<&str>,
        input: &str,
        images: Vec<crate::model::Part>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Option<Approver>,
    ) -> Result<TurnOutcome> {
        let mut resolved = self.cfg.resolve(model_name)?;
        if self.reasoning_override.is_some() {
            resolved.reasoning = self.reasoning_override;
        }
        self.turn_resolved_inner(
            session_key,
            &resolved,
            input,
            images,
            emit,
            approver,
            Cancel::new(),
            Steer::default(),
        )
        .await
    }

    /// Run one turn with an already-resolved model and no approver (asks are denied).
    pub async fn turn_resolved(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        input: &str,
        images: Vec<crate::model::Part>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<TurnOutcome> {
        self.turn_resolved_inner(
            session_key,
            resolved,
            input,
            images,
            emit,
            None,
            Cancel::new(),
            Steer::default(),
        )
        .await
    }

    /// Run one resolved-model turn with an approval callback.
    #[allow(dead_code)]
    pub async fn turn_resolved_approved(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        input: &str,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Approver,
    ) -> Result<TurnOutcome> {
        self.turn_resolved_inner(
            session_key,
            resolved,
            input,
            Vec::new(),
            emit,
            Some(approver),
            Cancel::new(),
            Steer::default(),
        )
        .await
    }

    /// Run one resolved-model turn with an approval callback and image attachments.
    pub async fn turn_resolved_approved_images(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        input: &str,
        images: Vec<crate::model::Part>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Approver,
    ) -> Result<TurnOutcome> {
        self.turn_resolved_inner(
            session_key,
            resolved,
            input,
            images,
            emit,
            Some(approver),
            Cancel::new(),
            Steer::default(),
        )
        .await
    }

    /// [`Engine::turn_resolved_approved_images`] with Esc cancellation and the
    /// Ctrl+S steering mailbox wired in (this is the `hx chat` entry point).
    #[allow(clippy::too_many_arguments)]
    pub async fn turn_resolved_approved_images_with_cancel(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        input: &str,
        images: Vec<crate::model::Part>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Approver,
        cancel: Cancel,
        steer: Steer,
    ) -> Result<TurnOutcome> {
        self.turn_resolved_inner(session_key, resolved, input, images, emit, Some(approver), cancel, steer).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn turn_resolved_inner(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        input: &str,
        images: Vec<crate::model::Part>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Option<Approver>,
        cancel: Cancel,
        steer: Steer,
    ) -> Result<TurnOutcome> {
        let sid = {
            let mut store = self.store.lock().await;
            let sid = store.session_id(session_key, &resolved.name)?;
            if store.model_for(&sid)?.as_deref() != Some(resolved.name.as_str()) {
                store.set_model(&sid, &resolved.name)?;
            }
            sid
        };
        let provider = self.provider(resolved)?;
        let mcp = self.mcp().await;
        let mut tools = ToolRegistry::new(self.cfg.tools.enabled.clone(), self.workdir.clone(), self.cfg.limits.clone())
            .with_mcp(mcp);
        if self.cfg.agents.enabled && self.cfg.tools.enabled.iter().any(|t| t == "remember") {
            let path = agents::memory_file(&self.workdir, &self.cfg.agents);
            tools = tools.with_memory(path, self.cfg.agents.max_file_bytes);
        }
        let mode = self.mode();
        let guard_timeout = guard::ApprovalTimeout::from_cfg(&self.cfg.guardrails);
        let mut system = default_system(&self.workdir.display().to_string());
        if let Some(section) = agents::prompt_section(&self.agents_files) {
            system.push_str("\n\n");
            system.push_str(&section);
        }
        let active: Vec<Skill> = self
            .skills
            .iter()
            .filter(|s| !self.cfg.skills.disabled.iter().any(|d| d.eq_ignore_ascii_case(&s.name)))
            .cloned()
            .collect();
        if let Some(section) = skills::prompt_section(&active) {
            system.push_str("\n\n");
            system.push_str(&section);
        }
        system.push_str("\n\n");
        system.push_str(&guard::prompt_section(mode));
        let agent = Agent::new(
            provider,
            resolved.model.clone(),
            system,
            tools,
            self.allow_shell,
            self.cfg.limits.max_steps,
            self.cfg.limits.max_tokens,
            self.cfg.limits.context_budget,
        )
        .with_mode(mode)
        .with_cancel(cancel)
        .with_steer(steer)
        .with_reasoning(self.reasoning_for(resolved, emit))
        .with_guard_timeout(guard_timeout)
        .with_image_history_keep(self.cfg.limits.image_history_keep)
        .with_auto_compact(
            self.cfg.limits.auto_compact,
            self.cfg.limits.compact_threshold,
            self.cfg.limits.compact_keep_recent,
        )
        .with_auto_title(self.cfg.limits.auto_title);

        let mut history;
        let saved_len;
        {
            let store = self.store.lock().await;
            history = store.load(&sid)?;
            saved_len = history.len();
        }
        let saved: Vec<String> = history.iter().filter_map(|m| serde_json::to_string(m).ok()).collect();

        // A title derived mid-turn (on compaction) is captured here and written
        // back once the turn is over, in the same store lock as the messages.
        let mut derived_title: Option<String> = None;
        let outcome = agent
            .turn_with_images(&mut history, input, images, &mut |ev: AgentEvent| {
                if let AgentEvent::Title(t) = &ev {
                    derived_title = Some(t.clone());
                }
                emit(ev);
            }, approver.as_ref())
            .await;

        {
            let mut store = self.store.lock().await;
            // A compaction mid-turn rewrites the front of the history. A long
            // turn can grow it back past `saved_len`, so length alone does not
            // tell; compare the stored prefix and rewrite when it changed.
            // (Appending the tail of a rewritten history dropped the summary
            // and left tool results without their tool call.)
            let rewritten = saved_len > history.len()
                || history[..saved_len]
                    .iter()
                    .zip(saved.iter())
                    .any(|(m, s)| serde_json::to_string(m).ok().as_deref() != Some(s.as_str()));
            if rewritten {
                store.replace_messages(&sid, &history)?;
            } else {
                for msg in history.iter().skip(saved_len) {
                    store.append(&sid, msg)?;
                }
            }
            if let Ok(o) = &outcome {
                store.add_usage(&sid, &o.usage)?;
            }
            if let Some(t) = &derived_title {
                // Never fail a turn over a title; the store key always exists here.
                let _ = store.set_title(session_key, t);
            }
        }
        outcome
    }

    /// Set a session's title directly (`/title <text>`, `hx title <session> <text>`).
    pub async fn set_session_title(&self, session_key: &str, title: &str) -> Result<()> {
        let mut store = self.store.lock().await;
        store.set_title(session_key, title)
    }

    /// Ask the model for a title from the session's stored conversation
    /// (`/title auto`, `hx title <session> --auto`) and persist it.
    /// Returns None when the session has no text to title or the call failed.
    pub async fn auto_title_session(&self, session_key: &str, resolved: &ResolvedModel) -> Result<Option<String>> {
        self.auto_title_session_with_cancel(session_key, resolved, Cancel::new()).await
    }

    /// [`Engine::auto_title_session`] with Esc cancellation wired in.
    pub async fn auto_title_session_with_cancel(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        cancel: Cancel,
    ) -> Result<Option<String>> {
        let sid = {
            let mut store = self.store.lock().await;
            store.session_id(session_key, &resolved.name)?
        };
        let history = {
            let store = self.store.lock().await;
            store.load(&sid)?
        };
        let agent = self.compactor(resolved, cancel.clone())?;
        let Some(title) = agent.propose_title(&history).await else {
            if cancel.is_cancelled() {
                return Err(cancel.error());
            }
            return Ok(None);
        };
        if cancel.is_cancelled() {
            return Err(cancel.error());
        }
        self.set_session_title(session_key, &title).await?;
        Ok(Some(title))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_CONFIG;

    #[tokio::test]
    async fn config_default_replaces_stale_session_model() {
        let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        cfg.model.model = "new-model".into();
        cfg.model.base_url = "invalid-url".into();
        cfg.model.api_key = String::new();
        cfg.model.api_key_env = "HX_TEST_UNSET_KEY".into();
        let db = std::env::temp_dir().join(format!("hx-engine-{}.db", uuid::Uuid::new_v4()));
        let store = Store::open(&db).unwrap();
        let workdir = std::env::temp_dir();
        let engine = Engine::new(cfg, store, Some(workdir), false);
        let sid = {
            let mut store = engine.store.lock().await;
            store.session_id("cli:default", "claude-opus-5-5").unwrap()
        };
        // Provider call fails on invalid URL, but the session must use config's model first.
        let res = engine.turn("cli:default", None, "hi", &mut |_| {}).await;
        assert!(res.is_err());
        let store = engine.store.lock().await;
        assert_eq!(store.model_for(&sid).unwrap().as_deref(), Some("new-model"));
        drop(store);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn engine_discovers_agents_memory_and_injects_prompt() {
        let dir = std::env::temp_dir().join(format!("hx-engine-agents-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "answer in Indonesian").unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "duplicate claude rules").unwrap();
        let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let db = dir.join("state.db");
        let store = Store::open(&db).unwrap();
        let engine = Engine::new(cfg, store, Some(dir.clone()), false);
        let files = engine.agents_files.clone();
        // The real home may or may not carry ~/AGENTS.md or ~/.hx/AGENTS.md, so
        // assert on the project entries instead of an exact count.
        let displays: Vec<&str> = files.iter().map(|f| f.display.as_str()).collect();
        assert!(displays.contains(&"AGENTS.md"), "{displays:?}");
        assert!(!displays.contains(&"CLAUDE.md"), "CLAUDE.md dropped next to an AGENTS.md");
        let section = agents::prompt_section(&files).unwrap();
        assert!(section.contains("answer in Indonesian"), "{section}");
        assert!(!section.contains("duplicate claude rules"), "{section}");
        assert!(section.contains("--- AGENTS.md ---"));
        assert!(section.contains("guardrails win"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_picks_up_new_skill_config_and_mcp_changes() {
        let dir = std::env::temp_dir().join(format!("hx-engine-reload-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".hx").join("skills")).unwrap();
        let cfg_path = dir.join("config.toml");
        std::fs::write(&cfg_path, DEFAULT_CONFIG).unwrap();
        let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        cfg.mcp.servers.clear();
        let store = Store::open(&dir.join("state.db")).unwrap();
        let mut engine = Engine::new(cfg.clone(), store, Some(dir.clone()), false).with_config_path(Some(cfg_path.clone()));
        let before = engine.fingerprint();
        let n0 = engine.skills.len();

        // A new project skill changes the fingerprint and shows up on reload.
        let sd = dir.join(".hx").join("skills").join("fresh");
        std::fs::create_dir_all(&sd).unwrap();
        std::fs::write(sd.join("SKILL.md"), "---\nname: fresh\ndescription: new one\n---\nbody\n").unwrap();
        assert_ne!(engine.fingerprint(), before, "new SKILL.md must change the fingerprint");

        // Same [mcp] → MCP slot kept; new preset and skill picked up.
        let mut next = cfg.clone();
        next.preset.push(crate::config::Preset { name: "fresh-preset".into(), ..Default::default() });
        let cell = engine.mcp_cell();
        let r = engine.reload(next.clone());
        assert_eq!(r.skills, (n0, n0 + 1));
        assert!(!r.mcp_reconnected);
        assert!(Arc::ptr_eq(&cell, &engine.mcp_cell()), "unchanged [mcp] keeps connections");
        assert!(engine.cfg.preset.iter().any(|p| p.name == "fresh-preset"));
        assert!(engine.skills.iter().any(|s| s.name == "fresh"));

        // Changed [mcp] → new slot (reconnect lazily).
        let mut with_mcp = next;
        let mut srv = crate::config::McpServerConfig::default();
        srv.name = "added".into();
        with_mcp.mcp.servers.push(srv);
        let r = engine.reload(with_mcp);
        assert!(r.mcp_reconnected);
        assert_eq!(r.mcp_servers, 1);
        assert!(!Arc::ptr_eq(&cell, &engine.mcp_cell()));

        // Editing the config file itself changes the fingerprint.
        let f1 = engine.fingerprint();
        std::fs::write(&cfg_path, format!("{DEFAULT_CONFIG}\n# edited\n")).unwrap();
        assert_ne!(engine.fingerprint(), f1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_discovers_project_skills_and_injects_prompt() {
        let dir = std::env::temp_dir().join(format!("hx-engine-skills-{}", uuid::Uuid::new_v4()));
        let skill_dir = dir.join(".hx").join("skills").join("review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review\ndescription: review code carefully\n---\nRead the diff first.\n",
        )
        .unwrap();
        let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let db = dir.join("state.db");
        let store = Store::open(&db).unwrap();
        let engine = Engine::new(cfg, store, Some(dir.clone()), false);
        let review = engine.skills.iter().find(|s| s.name == "review").expect("project skill discovered");
        assert_eq!(review.description, "review code carefully");
        let section = skills::prompt_section(&engine.skills).unwrap();
        assert!(section.contains("review: review code carefully"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
