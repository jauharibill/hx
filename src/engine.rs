use crate::agent::{default_system, Agent, AgentEvent, TurnOutcome};
use crate::agents;
use crate::config::{Config, ResolvedModel};
use crate::guard::{self, Approver, PermissionMode};
use crate::mcp::McpManager;
use crate::model::estimate_tokens;
use crate::provider::{anthropic::Anthropic, openai::OpenAiCompat, Provider};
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
    providers: Mutex<HashMap<String, Arc<dyn Provider>>>,
    mcp: OnceCell<Arc<McpManager>>,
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
            providers: Mutex::new(HashMap::new()),
            mcp: OnceCell::new(),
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
        let agent = self.compactor(resolved)?;
        let compacted = agent.compact_now(&mut history, &mut |_| {}).await?;
        if compacted {
            let mut store = self.store.lock().await;
            store.replace_messages(&sid, &history)?;
        }
        Ok(CompactReport {
            before,
            after: history.len(),
            tokens_before,
            tokens_after: estimate_tokens(&history),
            compacted,
        })
    }

    /// A summariser-only agent for compaction: no tools, no system prompt.
    fn compactor(&self, resolved: &ResolvedModel) -> Result<Agent> {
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
        .with_auto_compact(false, self.cfg.limits.compact_threshold, self.cfg.limits.compact_keep_recent))
    }

    /// Connect configured MCP servers once (lazy), sharing handles across turns.
    pub async fn mcp(&self) -> Arc<McpManager> {
        self.mcp
            .get_or_init(|| async { McpManager::connect(&self.cfg.mcp.servers).await })
            .await
            .clone()
    }

    pub fn provider(&self, m: &ResolvedModel) -> Result<Arc<dyn Provider>> {
        let key = format!("{}|{}|{}|{}", m.provider, m.base_url, m.api_key, m.stream_usage);
        if let Some(p) = self.providers.lock().unwrap().get(&key) {
            return Ok(p.clone());
        }
        let p: Arc<dyn Provider> = match m.provider.as_str() {
            "anthropic" => Arc::new(Anthropic::new(&m.base_url, &m.api_key)),
            "openai_compat" | "openai" | "custom" => Arc::new(OpenAiCompat::new(&m.base_url, &m.api_key, m.stream_usage)),
            other => return Err(anyhow!("unknown provider `{other}` (use openai_compat or anthropic)")),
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
        let resolved = self.cfg.resolve(model_name)?;
        self.turn_resolved_inner(session_key, &resolved, input, images, emit, approver).await
    }

    /// Run one turn with an already-resolved model and no approver (asks are denied).
    #[allow(dead_code)]
    pub async fn turn_resolved(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        input: &str,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<TurnOutcome> {
        self.turn_resolved_inner(session_key, resolved, input, Vec::new(), emit, None).await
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
        self.turn_resolved_inner(session_key, resolved, input, Vec::new(), emit, Some(approver)).await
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
        self.turn_resolved_inner(session_key, resolved, input, images, emit, Some(approver)).await
    }

    async fn turn_resolved_inner(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        input: &str,
        images: Vec<crate::model::Part>,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
        approver: Option<Approver>,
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
        let mut system = default_system(&self.workdir.display().to_string());
        if let Some(section) = agents::prompt_section(&self.agents_files) {
            system.push_str("\n\n");
            system.push_str(&section);
        }
        if let Some(section) = skills::prompt_section(&self.skills) {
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
        .with_image_history_keep(self.cfg.limits.image_history_keep)
        .with_auto_compact(
            self.cfg.limits.auto_compact,
            self.cfg.limits.compact_threshold,
            self.cfg.limits.compact_keep_recent,
        );

        let mut history;
        let saved_len;
        {
            let store = self.store.lock().await;
            history = store.load(&sid)?;
            saved_len = history.len();
        }

        let outcome = agent
            .turn_with_images(&mut history, input, images, emit, approver.as_ref())
            .await;

        {
            let mut store = self.store.lock().await;
            if saved_len > history.len() {
                // The history got shorter, so a compaction rewrote it mid-turn:
                // replace the stored messages instead of appending duplicates.
                store.replace_messages(&sid, &history)?;
            } else {
                for msg in history.iter().skip(saved_len) {
                    store.append(&sid, msg)?;
                }
            }
            if let Ok(o) = &outcome {
                store.add_usage(&sid, &o.usage)?;
            }
        }
        outcome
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
