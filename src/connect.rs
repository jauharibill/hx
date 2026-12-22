//! Interactive provider/model setup for `hx chat` (`/connect`) and the
//! interactive model picker (`/models`).
//!
//! The wizard lives here so both the CLI (`hx connect`) and the REPL can share
//! one flow. Every question goes through the caller-supplied `Prompter`, so the
//! TUI can read a line with arrow-key support while the plain CLI keeps its
//! simple stdin reader.

use crate::config::{Config, Preset, ResolvedModel};
use anyhow::{bail, Result};
use std::path::Path;

/// One entry of the provider catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderChoice {
    pub label: &'static str,
    pub provider: &'static str,
    pub base_url: &'static str,
    pub key_required: bool,
}

/// The provider catalog offered by `/connect`.
pub const PROVIDERS: &[ProviderChoice] = &[
    ProviderChoice {
        label: "Anthropic (Claude API key)",
        provider: "anthropic",
        base_url: "https://api.anthropic.com",
        key_required: true,
    },
    ProviderChoice {
        label: "OpenAI",
        provider: "openai_compat",
        base_url: "https://api.openai.com/v1",
        key_required: true,
    },
    ProviderChoice {
        label: "OpenRouter",
        provider: "openai_compat",
        base_url: "https://openrouter.ai/api/v1",
        key_required: true,
    },
    ProviderChoice {
        label: "DeepSeek",
        provider: "openai_compat",
        base_url: "https://api.deepseek.com/v1",
        key_required: true,
    },
    ProviderChoice {
        label: "Groq",
        provider: "openai_compat",
        base_url: "https://api.groq.com/openai/v1",
        key_required: true,
    },
    ProviderChoice {
        label: "Ollama (local, no key needed)",
        provider: "openai_compat",
        base_url: "http://127.0.0.1:11434/v1",
        key_required: false,
    },
    ProviderChoice {
        label: "LiteLLM / aswap proxy (local)",
        provider: "openai_compat",
        base_url: "http://127.0.0.1:8787/v1",
        key_required: false,
    },
    ProviderChoice {
        label: "Custom OpenAI-compatible endpoint",
        provider: "openai_compat",
        base_url: "",
        key_required: false,
    },
];

/// How the wizard asks questions.
///
/// The methods are async because the TUI reads a line with its own event loop.
pub trait Prompter {
    /// Ask for a line of text; `default` is used when the user just hits enter.
    fn ask<'a>(
        &'a mut self,
        label: &'a str,
        default: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>>;

    /// Ask for a hidden value (api keys) — never echoed.
    fn ask_hidden<'a>(
        &'a mut self,
        label: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>>;

    /// Ask a yes/no question.
    fn confirm<'a>(
        &'a mut self,
        label: &'a str,
        default_yes: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>>;

    /// Show a list and return the chosen index (0-based).
    fn choose<'a>(
        &'a mut self,
        label: &'a str,
        items: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<usize>> + Send + 'a>>;

    /// Show an informational line.
    fn note(&mut self, text: &str);
}

/// The result of a completed `/connect` run.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct ConnectedProvider {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub preset: Option<String>,
}

/// Run the interactive connect wizard and store the result in `cfg`.
///
/// When `cfg_path` is given the config is written back to disk (private file).
pub async fn run_connect(
    cfg: &mut Config,
    cfg_path: Option<&Path>,
    p: &mut dyn Prompter,
) -> Result<ConnectedProvider> {
    p.note("");
    p.note("Connect a provider — values are stored in ~/.hx/config.toml (keep it private).");
    let items: Vec<String> = PROVIDERS.iter().map(|x| x.label.to_string()).collect();
    let idx = p.choose("Provider", &items).await?;
    let choice = &PROVIDERS[idx];

    let mut base_url = choice.base_url.to_string();
    loop {
        let v = if base_url.is_empty() {
            p.ask("Base URL", None).await?
        } else {
            p.ask("Base URL", Some(&base_url)).await?
        };
        let v = v.trim().to_string();
        if v.is_empty() && !base_url.is_empty() {
            break; // keep the default
        }
        if v.is_empty() {
            p.note("a base url is required");
            continue;
        }
        if !v.starts_with("http://") && !v.starts_with("https://") {
            p.note("the url must start with http:// or https://");
            continue;
        }
        base_url = v;
        break;
    }

    let mut api_key = String::new();
    if choice.key_required {
        let v = p.ask_hidden("API key").await?;
        if v.trim().is_empty() {
            bail!("an api key is required for {}", choice.label);
        }
        api_key = v.trim().to_string();
    }

    let canonical = canonical_base(choice.provider, &base_url);
    let mut model = String::new();
    match crate::setup::list_models(choice.provider, &canonical, &api_key).await {
        Ok(models) if !models.is_empty() => {
            p.note(&format!("{} model(s) available at this endpoint", models.len()));
            let pick = p.choose("Model", &models).await?;
            model = models[pick].clone();
        }
        Ok(_) => p.note("the endpoint returned no models"),
        Err(e) => p.note(&format!("could not list models: {e}")),
    }
    if model.is_empty() {
        let v = p.ask("Model id", None).await?;
        model = v.trim().to_string();
        if model.is_empty() {
            bail!("a model id is required");
        }
    }

    let default_preset = slug(choice.label);
    let save = p.confirm("Save this provider as a preset?", true).await?;
    let preset_name = if save {
        let typed = p.ask("Preset name", Some(&default_preset)).await?;
        let typed = typed.trim().to_string();
        if typed.is_empty() {
            None
        } else {
            Some(typed)
        }
    } else {
        None
    };

    // Apply to the active model section.
    cfg.model.provider = choice.provider.to_string();
    cfg.model.base_url = canonical.clone();
    cfg.model.api_key = api_key.clone();
    cfg.model.api_key_env = String::new();
    cfg.model.model = model.clone();

    if let Some(name) = &preset_name {
        let preset = Preset {
            name: name.clone(),
            provider: Some(choice.provider.to_string()),
            model: Some(model.clone()),
            base_url: Some(canonical.clone()),
            api_key: Some(api_key.clone()),
            api_key_env: Some(String::new()),
        };
        match cfg.preset.iter_mut().find(|x| x.name == *name) {
            Some(slot) => *slot = preset,
            None => cfg.preset.push(preset),
        }
    }

    if let Some(path) = cfg_path {
        Config::save(path, cfg)?;
        p.note(&format!("saved to {}", path.display()));
    }
    p.note(&format!("provider: {} · model: {}", choice.provider, model));

    Ok(ConnectedProvider {
        provider: choice.provider.to_string(),
        base_url: canonical,
        model,
        preset: preset_name,
    })
}

/// Normalise a base url for the provider kind.
pub fn canonical_base(provider_kind: &str, raw: &str) -> String {
    if provider_kind == "anthropic" {
        crate::provider::anthropic_base(raw)
    } else {
        crate::provider::openai_base(raw)
    }
}

/// Turn a label into a preset-name slug.
pub fn slug(label: &str) -> String {
    let mut out = String::new();
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == ' ' || ch == '-' || ch == '_' || ch == '.' || ch == '/' {
            if !out.ends_with('-') {
                out.push('-');
            }
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "provider".to_string()
    } else {
        out
    }
}

/// One entry of the interactive model picker.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub struct ModelEntry {
    /// Display label.
    pub label: String,
    /// Preset name (empty for the ad-hoc current model).
    pub preset: String,
    /// Model id sent to the provider.
    pub model: String,
    /// Provider kind.
    pub provider: String,
    /// Base url.
    pub base_url: String,
    /// True when this entry is the currently active model.
    pub current: bool,
}

/// Build the list of selectable models: current model first, then presets.
pub fn model_entries(cfg: &Config, current: &ResolvedModel) -> Vec<ModelEntry> {
    let mut out = vec![ModelEntry {
        label: format!("{}  (current)", current.model),
        preset: String::new(),
        model: current.model.clone(),
        provider: current.provider.clone(),
        base_url: current.base_url.clone(),
        current: true,
    }];
    let mut presets: Vec<&Preset> = cfg.preset.iter().collect();
    presets.sort_by(|a, b| a.name.cmp(&b.name));
    for p in presets {
        let model = p.model.clone().unwrap_or_default();
        out.push(ModelEntry {
            label: format!("{}  ·  {}", p.name, model),
            preset: p.name.clone(),
            model,
            provider: p.provider.clone().unwrap_or_default(),
            base_url: p.base_url.clone().unwrap_or_default(),
            current: false,
        });
    }
    out
}

/// Filter model entries by a search string (matches label, preset, model or provider).
pub fn filter_entries(entries: &[ModelEntry], query: &str) -> Vec<ModelEntry> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return entries.to_vec();
    }
    entries
        .iter()
        .filter(|e| {
            e.label.to_lowercase().contains(&q)
                || e.preset.to_lowercase().contains(&q)
                || e.model.to_lowercase().contains(&q)
                || e.provider.to_lowercase().contains(&q)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_makes_safe_names() {
        assert_eq!(slug("Anthropic (Claude API key)"), "anthropic-claude-api-key");
        assert_eq!(slug("Ollama (local, no key needed)"), "ollama-local-no-key-needed");
        assert_eq!(slug("   "), "provider");
    }

    #[test]
    fn provider_catalog_has_both_kinds() {
        assert!(PROVIDERS.iter().any(|p| p.provider == "anthropic" && p.key_required));
        assert!(PROVIDERS.iter().any(|p| p.provider == "openai_compat" && p.key_required));
        assert!(PROVIDERS.iter().any(|p| !p.key_required));
    }

    #[test]
    fn filter_matches_label_preset_and_model() {
        let e = ModelEntry {
            label: "sonnet  ·  claude-sonnet".into(),
            preset: "work".into(),
            model: "claude-sonnet-4".into(),
            provider: "anthropic".into(),
            base_url: "https://x".into(),
            current: false,
        };
        assert_eq!(filter_entries(&[e.clone()], "sonnet").len(), 1);
        assert_eq!(filter_entries(&[e.clone()], "work").len(), 1);
        assert_eq!(filter_entries(&[e.clone()], "anthropic").len(), 1);
        assert_eq!(filter_entries(&[e], "zzz").len(), 0);
    }

    #[test]
    fn model_entries_start_with_current_then_presets() {
        let mut cfg = Config::default();
        cfg.preset.push(Preset {
            name: "b".into(),
            provider: Some("openai_compat".into()),
            model: Some("m1".into()),
            base_url: Some("u".into()),
            api_key: Some("k".into()),
            api_key_env: Some(String::new()),
        });
        cfg.preset.push(Preset {
            name: "a".into(),
            provider: Some("openai_compat".into()),
            model: Some("m2".into()),
            base_url: Some("u".into()),
            api_key: Some("k".into()),
            api_key_env: Some(String::new()),
        });
        let cur = cfg.resolve(None).unwrap();
        let entries = model_entries(&cfg, &cur);
        assert!(entries[0].current);
        assert_eq!(entries[1].preset, "a");
        assert_eq!(entries[2].preset, "b");
    }
}
