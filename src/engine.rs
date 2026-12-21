use crate::agent::{default_system, Agent, AgentEvent, TurnOutcome};
use crate::config::{Config, ResolvedModel};
use crate::provider::{anthropic::Anthropic, openai::OpenAiCompat, Provider};
use crate::session::Store;
use crate::tools::ToolRegistry;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

pub struct Engine {
    pub cfg: Config,
    pub store: Arc<AsyncMutex<Store>>,
    pub workdir: PathBuf,
    pub allow_shell: bool,
    providers: Mutex<HashMap<String, Arc<dyn Provider>>>,
}

impl Engine {
    pub fn new(cfg: Config, store: Store, workdir: Option<PathBuf>, allow_shell: bool) -> Self {
        let wd = workdir.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        Engine { cfg, store: Arc::new(AsyncMutex::new(store)), workdir: wd, allow_shell, providers: Mutex::new(HashMap::new()) }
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
        let mut resolved = self.cfg.resolve(model_name)?;
        {
            let mut store = self.store.lock().await;
            let sid = store.session_id(session_key, &resolved.name)?;
            if model_name.is_some() {
                store.set_model(&sid, &resolved.name)?;
            } else if let Some(saved) = store.model_for(&sid)? {
                if saved != resolved.name {
                    if let Ok(next) = self.cfg.resolve(Some(&saved)) {
                        resolved = next;
                    }
                }
            }
        }
        let provider = self.provider(&resolved)?;
        let tools = ToolRegistry::new(self.cfg.tools.enabled.clone(), self.workdir.clone(), self.cfg.limits.clone());
        let agent = Agent::new(
            provider,
            resolved.model.clone(),
            default_system(&self.workdir.display().to_string()),
            tools,
            self.allow_shell,
            self.cfg.limits.max_steps,
            self.cfg.limits.max_tokens,
            self.cfg.limits.context_budget,
        );

        let mut history;
        let sid;
        let mut saved_len;
        {
            let mut store = self.store.lock().await;
            sid = store.session_id(session_key, &resolved.name)?;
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
