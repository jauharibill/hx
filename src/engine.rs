use crate::agent::{default_system, Agent, AgentEvent, TurnOutcome};
use crate::config::{Config, ResolvedModel};
use crate::mcp::McpManager;
use crate::provider::{anthropic::Anthropic, openai::OpenAiCompat, Provider};
use crate::session::Store;
use crate::skills::{self, Skill};
use crate::tools::ToolRegistry;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

pub struct Engine {
    pub cfg: Config,
    pub store: Arc<AsyncMutex<Store>>,
    pub workdir: PathBuf,
    pub allow_shell: bool,
    pub skills: Vec<Skill>,
    providers: Mutex<HashMap<String, Arc<dyn Provider>>>,
    mcp: OnceCell<Arc<McpManager>>,
}

impl Engine {
    pub fn new(cfg: Config, store: Store, workdir: Option<PathBuf>, allow_shell: bool) -> Self {
        let wd = workdir.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let skills = skills::discover(&wd, &cfg.skills);
        Engine {
            cfg,
            store: Arc::new(AsyncMutex::new(store)),
            workdir: wd,
            allow_shell,
            skills,
            providers: Mutex::new(HashMap::new()),
            mcp: OnceCell::new(),
        }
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
        let resolved = self.cfg.resolve(model_name)?;
        self.turn_resolved(session_key, &resolved, input, emit).await
    }

    /// Run one turn with an already-resolved model (used by the REPL after `/model`).
    pub async fn turn_resolved(
        &self,
        session_key: &str,
        resolved: &ResolvedModel,
        input: &str,
        emit: &mut (dyn FnMut(AgentEvent) + Send),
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
        let tools = ToolRegistry::new(self.cfg.tools.enabled.clone(), self.workdir.clone(), self.cfg.limits.clone())
            .with_mcp(mcp);
        let mut system = default_system(&self.workdir.display().to_string());
        if let Some(section) = skills::prompt_section(&self.skills) {
            system.push_str("\n\n");
            system.push_str(&section);
        }
        let agent = Agent::new(
            provider,
            resolved.model.clone(),
            system,
            tools,
            self.allow_shell,
            self.cfg.limits.max_steps,
            self.cfg.limits.max_tokens,
            self.cfg.limits.context_budget,
        );

        let mut history;
        let mut saved_len;
        {
            let store = self.store.lock().await;
            history = store.load(&sid)?;
            saved_len = history.len();
        }

        let outcome = agent.turn(&mut history, input, emit).await;

        {
            let mut store = self.store.lock().await;
            if saved_len > history.len() {
                saved_len = 0;
            }
            for msg in history.iter().skip(saved_len) {
                store.append(&sid, msg)?;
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
