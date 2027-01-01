//! Interactive provider/model setup for `hx chat` (`/connect`) and the
//! interactive model picker (`/models`).
//!
//! The wizard lives here so both the CLI (`hx connect`) and the REPL can share
//! one flow. Every question goes through the caller-supplied `Prompter`, so the
//! TUI can read a line with arrow-key support while the plain CLI keeps its
//! simple stdin reader.

use crate::config::{Config, CustomProvider, Preset, ResolvedModel};
use anyhow::{anyhow, bail, Result};
use std::path::Path;

/// One entry of the built-in provider catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderChoice {
    pub label: &'static str,
    pub provider: &'static str,
    pub base_url: &'static str,
    pub key_required: bool,
}

/// One row of the wizard's provider list: a built-in catalog entry, a
/// configured `[[custom_providers]]` entry, or the row that creates a new one.
#[derive(Clone, Debug)]
pub struct CatalogItem {
    pub label: String,
    /// Dialect for built-ins; the custom provider name for custom rows.
    pub provider: String,
    pub base_url: String,
    pub key_required: bool,
    /// Row is a configured `[[custom_providers]]` entry.
    pub custom: bool,
    /// Row creates a new `[[custom_providers]]` entry.
    pub creates: bool,
}

/// The wizard's provider list: built-in entries, then the configured custom
/// providers, then the row that creates a new one.
pub fn catalog(cfg: &Config) -> Vec<CatalogItem> {
    let mut items: Vec<CatalogItem> = PROVIDERS
        .iter()
        .map(|p| CatalogItem {
            label: p.label.to_string(),
            provider: p.provider.to_string(),
            base_url: p.base_url.to_string(),
            key_required: p.key_required,
            custom: false,
            creates: p.base_url.is_empty(),
        })
        .collect();
    let mut customs: Vec<CatalogItem> = cfg.custom_providers.iter().map(|c| CatalogItem {
        label: format!("{} (custom)", c.name),
        provider: c.name.clone(),
        base_url: c.base_url.clone(),
        key_required: false,
        custom: true,
        creates: false,
    }).collect();
    customs.sort_by(|a, b| a.label.cmp(&b.label));
    let at = items.iter().position(|i| i.creates).unwrap_or(items.len());
    items.splice(at..at, customs);
    items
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
    let items = catalog(cfg);
    let labels: Vec<String> = items.iter().map(|x| x.label.clone()).collect();
    let idx = p.choose("Provider", &labels).await?;
    let item = items.into_iter().nth(idx).ok_or_else(|| anyhow!("no such provider"))?;
    let is_custom = item.custom || item.creates;
    let stored = if item.custom { cfg.custom_provider(&item.provider).cloned() } else { None };

    // A custom provider owns its dialect, url and key; those questions are
    // prefilled from the entry when one is picked.
    let mut dialect = stored.as_ref().map(|c| c.dialect.clone()).unwrap_or_else(|| item.provider.clone());
    if item.creates {
        dialect = ask_dialect(p).await?;
    }

    let mut base_url = stored.as_ref().map(|c| c.base_url.clone()).unwrap_or_else(|| item.base_url.clone());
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
    let canonical = canonical_base(&dialect, &base_url);
    let mut name = stored.as_ref().map(|c| c.name.clone()).unwrap_or_default();
    if item.creates {
        name = ask_name(p, cfg, &canonical).await?;
    }

    let mut typed_key = None;
    let mut typed_env = None;
    let has_stored_key = stored.as_ref().map(|c| !c.key().is_empty()).unwrap_or(false);
    if item.key_required && !has_stored_key {
        let v = p.ask_hidden("API key").await?;
        if v.trim().is_empty() {
            bail!("an api key is required for {}", item.label);
        }
        typed_key = Some(v.trim().to_string());
    } else {
        let label = if has_stored_key { "API key [Enter keeps the stored key]" } else { "API key (optional, Enter to skip)" };
        let v = p.ask_hidden(label).await?.trim().to_string();
        if v.is_empty() {
            if item.creates {
                let e = p.ask("API key env var (optional, Enter to skip)", None).await?.trim().to_string();
                if !e.is_empty() {
                    typed_env = Some(e.to_ascii_uppercase());
                }
            }
        } else {
            typed_key = Some(v);
        }
    }
    let probe_key = typed_key.clone().or_else(|| stored.as_ref().map(|c| c.key())).unwrap_or_default();

    let mut available = match crate::setup::list_models(&dialect, &canonical, &probe_key).await {
        Ok(models) if !models.is_empty() => {
            p.note(&format!("{} model(s) available at this endpoint", models.len()));
            models
        }
        Ok(_) => {
            p.note("the endpoint returned no models");
            Vec::new()
        }
        Err(e) => {
            p.note(&format!("could not list models: {e}"));
            Vec::new()
        }
    };
    if available.is_empty() {
        let hint = stored.as_ref().map(|c| c.models.clone()).unwrap_or_default();
        if !hint.is_empty() {
            p.note(&format!("using the {} model(s) saved with this provider", hint.len()));
            available = hint;
        }
    }
    let mut model = String::new();
    if !available.is_empty() {
        let pick = p.choose("Model", &available).await?;
        model = available.get(pick).cloned().unwrap_or_default();
    }
    if model.is_empty() {
        let v = p.ask("Model id", None).await?;
        model = v.trim().to_string();
        if model.is_empty() {
            bail!("a model id is required");
        }
    }

    let default_preset = if item.creates { name.clone() } else { slug(&item.label) };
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
    if is_custom {
        let mut entry = stored.clone().unwrap_or_default();
        entry.name = name.clone();
        entry.dialect = dialect.clone();
        entry.base_url = canonical.clone();
        if let Some(key) = &typed_key {
            entry.api_key = key.clone();
            entry.api_key_env.clear();
        }
        if let Some(env) = &typed_env {
            entry.api_key_env = env.clone();
            entry.api_key.clear();
        }
        use_custom_provider(cfg, &entry, &model)?;
    } else {
        cfg.model.provider = dialect.clone();
        cfg.model.base_url = canonical.clone();
        cfg.model.api_key = typed_key.clone().unwrap_or_default();
        cfg.model.api_key_env = String::new();
        cfg.model.model = model.clone();
    }

    if let Some(preset) = &preset_name {
        let entry = Preset {
            name: preset.clone(),
            provider: Some(if is_custom { name.clone() } else { dialect.clone() }),
            model: Some(model.clone()),
            // A preset on a named provider inherits url/key from that entry.
            base_url: if is_custom { None } else { Some(canonical.clone()) },
            api_key: if is_custom { None } else { Some(typed_key.clone().unwrap_or_default()) },
            api_key_env: if is_custom { None } else { Some(String::new()) },
            ..Default::default()
        };
        match cfg.preset.iter_mut().find(|x| x.name == *preset) {
            Some(slot) => *slot = entry,
            None => cfg.preset.push(entry),
        }
    }

    if let Some(path) = cfg_path {
        Config::save(path, cfg)?;
        p.note(&format!("saved to {}", path.display()));
    }
    p.note(&format!("provider: {} · model: {}", if is_custom { &name } else { &dialect }, model));

    Ok(ConnectedProvider {
        provider: if is_custom { name } else { dialect },
        base_url: canonical,
        model,
        preset: preset_name,
    })
}

/// Ask which wire protocol a new named provider speaks.
async fn ask_dialect(p: &mut dyn Prompter) -> Result<String> {
    const DIALECTS: [(&str, &str); 2] = [
        ("openai_compat — OpenAI Chat Completions", "openai_compat"),
        ("anthropic — Claude Messages API", "anthropic"),
    ];
    let labels: Vec<String> = DIALECTS.iter().map(|(l, _)| l.to_string()).collect();
    let idx = p.choose("Wire protocol", &labels).await?;
    Ok(DIALECTS.get(idx).map(|(_, d)| d.to_string()).unwrap_or_else(|| "openai_compat".into()))
}

/// Ask for the name of a new `[[custom_providers]]` entry until it is valid.
async fn ask_name(p: &mut dyn Prompter, cfg: &Config, base_url: &str) -> Result<String> {
    let default = unique_provider_name(cfg, base_url);
    loop {
        let v = p.ask("Provider name", Some(&default)).await?.trim().to_lowercase();
        if v.is_empty() {
            p.note("a name is required ([a-z0-9_-]+)");
            continue;
        }
        let probe = CustomProvider { name: v.clone(), ..Default::default() };
        match probe.validate(&cfg.custom_providers) {
            Ok(()) => return Ok(v),
            Err(e) => p.note(&e.to_string()),
        }
    }
}

/// A free provider name derived from the url's host, numbered when taken.
pub fn unique_provider_name(cfg: &Config, base_url: &str) -> String {
    let base = host_slug(base_url);
    if cfg.custom_provider(&base).is_none() {
        return base;
    }
    (2..).map(|i| format!("{base}-{i}"))
        .find(|n| cfg.custom_provider(n).is_none())
        .unwrap_or_else(|| format!("{base}-2"))
}

fn host_slug(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or(rest).split(':').next().unwrap_or("");
    let out: String = host
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "provider".to_string()
    } else {
        out
    }
}

/// Store a `[[custom_providers]]` entry and point `[model]` at it.
///
/// The entry owns url and key, so the model section drops its own values:
/// a non-empty one there would override the entry when the model resolves.
pub fn use_custom_provider(cfg: &mut Config, entry: &CustomProvider, model: &str) -> Result<()> {
    let mut entry = entry.clone();
    if !model.is_empty() && !entry.models.iter().any(|m| m == model) {
        entry.models.push(model.to_string());
    }
    let stream_usage = entry.stream_usage;
    cfg.set_custom_provider(&entry)?;
    cfg.model.provider = entry.name.clone();
    if !model.is_empty() {
        cfg.model.model = model.to_string();
    }
    cfg.model.base_url.clear();
    cfg.model.api_key.clear();
    cfg.model.api_key_env.clear();
    cfg.model.stream_usage = stream_usage;
    Ok(())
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

/// One row of the `/providers` list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRow {
    /// Provider name as written in `[model].provider` / `[[custom_providers]]`.
    pub name: String,
    /// True for a `[[custom_providers]]` entry (deletable); false for the
    /// built-in provider `[model]` is configured with.
    pub custom: bool,
    /// True when `[model]` uses this provider.
    pub active: bool,
    /// Display label (never contains key values).
    pub label: String,
}

/// Rows for `/providers`: the built-in provider `[model]` uses (if any), then
/// every `[[custom_providers]]` entry. Keys are only described, never shown.
pub fn provider_rows(cfg: &Config) -> Vec<ProviderRow> {
    let active = cfg.model.provider.trim().to_string();
    let mut out = Vec::new();
    if cfg.custom_provider(&active).is_none() {
        let name = if active.is_empty() { "openai_compat".to_string() } else { active.clone() };
        let base = if cfg.model.base_url.trim().is_empty() { "(default url)" } else { cfg.model.base_url.trim() };
        out.push(ProviderRow {
            label: format!("{name}  ·  built-in [model] · {base} · model {}  (active)", cfg.model.model),
            name,
            custom: false,
            active: true,
        });
    }
    for c in &cfg.custom_providers {
        let is_active = c.name == active;
        let models = match c.models.len() {
            0 => String::new(),
            1 => " · 1 model".to_string(),
            n => format!(" · {n} models"),
        };
        out.push(ProviderRow {
            label: format!(
                "{}  ·  {} · {} · key: {}{models}{}",
                c.name,
                c.dialect,
                c.base_url,
                c.key_state(),
                if is_active { "  (active)" } else { "" }
            ),
            name: c.name.clone(),
            custom: true,
            active: is_active,
        });
    }
    out
}

/// What references provider `name`: `[model]` and/or presets by name.
pub fn provider_users(cfg: &Config, name: &str) -> Vec<String> {
    let active = cfg.model.provider.trim();
    let mut out = Vec::new();
    if active == name {
        out.push("[model]".to_string());
    }
    for p in &cfg.preset {
        let pn = p.provider.as_deref().unwrap_or("").trim();
        let pn = if pn.is_empty() { active } else { pn };
        if pn == name {
            out.push(format!("preset \"{}\"", p.name));
        }
    }
    out
}

/// Delete a custom provider for `/providers`. Refuses the one `[model]` uses
/// (the chat would stop resolving); returns the presets left dangling.
pub fn delete_provider(cfg: &mut Config, name: &str) -> Result<Vec<String>> {
    if cfg.model.provider.trim() == name {
        anyhow::bail!("`{name}` is the active provider ([model]); switch to another provider first");
    }
    let users: Vec<String> = provider_users(cfg, name).into_iter().filter(|u| u != "[model]").collect();
    cfg.remove_custom_provider(name)?;
    Ok(users)
}

/// Point `[model]` at provider `row` with `model`. Custom entries go through
/// [`use_custom_provider`]; the built-in one only changes the model id.
pub fn switch_provider_model(cfg: &mut Config, row: &ProviderRow, model: &str) -> Result<()> {
    if row.custom {
        let entry = cfg
            .custom_provider(&row.name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no custom provider named `{}`", row.name))?;
        use_custom_provider(cfg, &entry, model)
    } else {
        if model.trim().is_empty() {
            anyhow::bail!("model id is empty");
        }
        cfg.model.model = model.trim().to_string();
        Ok(())
    }
}

/// The resolved endpoint for listing models of `row` (without changing `cfg`).
pub fn provider_endpoint(cfg: &Config, row: &ProviderRow) -> Result<ResolvedModel> {
    let mut tmp = cfg.clone();
    if row.custom {
        let entry = tmp
            .custom_provider(&row.name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no custom provider named `{}`", row.name))?;
        use_custom_provider(&mut tmp, &entry, "")?;
    }
    tmp.resolve(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_CONFIG;
    use std::collections::VecDeque;

    /// Answers the wizard's questions from a script (empty = just hit enter).
    struct Scripted {
        answers: VecDeque<String>,
        notes: Vec<String>,
    }

    impl Scripted {
        fn new(answers: &[&str]) -> Self {
            Scripted { answers: answers.iter().map(|s| s.to_string()).collect(), notes: Vec::new() }
        }
        fn next(&mut self) -> String {
            self.answers.pop_front().unwrap_or_default()
        }
    }

    impl Prompter for Scripted {
        fn ask<'a>(
            &'a mut self,
            _label: &'a str,
            default: Option<&'a str>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>> {
            let v = self.next();
            Box::pin(async move { Ok(if v.is_empty() { default.unwrap_or_default().to_string() } else { v }) })
        }

        fn ask_hidden<'a>(
            &'a mut self,
            _label: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>> {
            let v = self.next();
            Box::pin(async move { Ok(v) })
        }

        fn confirm<'a>(
            &'a mut self,
            _label: &'a str,
            default_yes: bool,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>> {
            let v = self.next();
            Box::pin(async move {
                Ok(if v.is_empty() { default_yes } else { matches!(v.to_lowercase().as_str(), "y" | "yes") })
            })
        }

        fn choose<'a>(
            &'a mut self,
            _label: &'a str,
            _items: &'a [String],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<usize>> + Send + 'a>> {
            let v = self.next();
            Box::pin(async move { Ok(v.trim().parse::<usize>().unwrap_or(0)) })
        }

        fn note(&mut self, text: &str) {
            self.notes.push(text.to_string());
        }
    }

    fn myco() -> CustomProvider {
        CustomProvider {
            name: "myco".into(),
            dialect: "anthropic".into(),
            base_url: "https://myco.example/v1".into(),
            api_key: "stored-key".into(),
            ..Default::default()
        }
    }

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
    fn catalog_lists_custom_providers_before_the_create_row() {
        let mut cfg = Config::default();
        cfg.custom_providers.push(myco());
        cfg.custom_providers.push(CustomProvider { name: "aaa".into(), ..Default::default() });
        let items = catalog(&cfg);
        let customs: Vec<&str> = items.iter().filter(|i| i.custom).map(|i| i.provider.as_str()).collect();
        assert_eq!(customs, vec!["aaa", "myco"], "custom rows are sorted by name");
        let last_custom = items.iter().rposition(|i| i.custom).unwrap();
        let creates = items.iter().position(|i| i.creates).unwrap();
        assert!(last_custom < creates, "the create row stays last");
        assert_eq!(items[last_custom].label, "myco (custom)");
        assert_eq!(items[last_custom].base_url, "https://myco.example/v1");
        assert_eq!(items[last_custom].provider, "myco", "the name is what [model].provider stores");
    }

    #[test]
    fn unique_provider_name_comes_from_the_host() {
        let cfg = Config::default();
        assert_eq!(unique_provider_name(&cfg, "https://api.deepseek.com/v1"), "api-deepseek-com");
        assert_eq!(unique_provider_name(&cfg, "http://127.0.0.1:8787/v1"), "127-0-0-1");
        let mut cfg = Config::default();
        cfg.custom_providers.push(CustomProvider { name: "api-deepseek-com".into(), ..Default::default() });
        assert_eq!(unique_provider_name(&cfg, "https://api.deepseek.com/v1"), "api-deepseek-com-2");
    }

    #[test]
    fn use_custom_provider_points_the_model_section_at_the_entry() {
        let mut cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert!(!cfg.model.base_url.is_empty());
        let entry = myco();
        use_custom_provider(&mut cfg, &entry, "claude-sonnet-4-5").unwrap();
        assert_eq!(cfg.model.provider, "myco");
        assert_eq!(cfg.model.model, "claude-sonnet-4-5");
        assert!(cfg.model.base_url.is_empty(), "the entry owns the url once [model] points at it");
        assert!(cfg.model.api_key.is_empty());
        let r = cfg.resolve(None).unwrap();
        assert_eq!(r.provider, "anthropic", "resolved to the entry's dialect");
        assert_eq!(r.base_url, "https://myco.example/v1");
        assert_eq!(r.api_key, "stored-key");
        // the chosen model is kept as a picker hint
        assert_eq!(cfg.custom_providers[0].models, vec!["claude-sonnet-4-5".to_string()]);
    }

    #[tokio::test]
    async fn wizard_saves_a_new_named_provider() {
        let mut cfg = Config::default();
        let creates = catalog(&cfg).iter().position(|i| i.creates).unwrap();
        let mut p = Scripted::new(&[
            &creates.to_string(),
            "0",                      // wire protocol: openai_compat
            "http://127.0.0.1:9/v1",  // base url (nothing listens on port 9)
            "mybox",                  // provider name
            "",                       // api key: skip
            "MYBOX_TOKEN",            // api key env var
            "box-model",              // model id (listing failed)
            "n",                      // no preset
        ]);
        let done = run_connect(&mut cfg, None, &mut p).await.unwrap();
        assert_eq!(done.provider, "mybox");
        assert_eq!(done.model, "box-model");
        assert_eq!(cfg.model.provider, "mybox");
        assert!(cfg.model.base_url.is_empty());
        let e = &cfg.custom_providers[0];
        assert_eq!(e.name, "mybox");
        assert_eq!(e.dialect, "openai_compat");
        assert_eq!(e.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(e.api_key_env, "MYBOX_TOKEN");
        assert!(e.api_key.is_empty(), "no literal key was typed");
        let r = cfg.resolve(None).unwrap();
        assert_eq!((r.provider.as_str(), r.provider_name.as_str()), ("openai_compat", "mybox"));
    }

    #[tokio::test]
    async fn wizard_keeps_an_existing_named_provider_values() {
        let mut cfg = Config::default();
        cfg.custom_providers.push(CustomProvider {
            name: "myco".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: "stored-key".into(),
            models: vec!["hint-a".into(), "claude-sonnet-4-5".into()],
            ..Default::default()
        });
        let row = catalog(&cfg).iter().position(|i| i.custom).unwrap();
        let mut p = Scripted::new(&[
            &row.to_string(),
            "",  // base url: enter keeps the stored one
            "",  // api key: enter keeps the stored one
            "1", // model picked from the entry's hint list
            "n", // no preset
        ]);
        let done = run_connect(&mut cfg, None, &mut p).await.unwrap();
        assert_eq!(done.provider, "myco");
        assert_eq!(done.model, "claude-sonnet-4-5");
        let e = &cfg.custom_providers[0];
        assert_eq!(e.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(e.api_key, "stored-key", "the stored key is not wiped");
        assert_eq!(e.models, vec!["hint-a".to_string(), "claude-sonnet-4-5".to_string()]);
        assert_eq!(cfg.model.provider, "myco");
        assert_eq!(cfg.resolve(None).unwrap().provider, "openai_compat");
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
            ..Default::default()
        });
        cfg.preset.push(Preset {
            name: "a".into(),
            provider: Some("openai_compat".into()),
            model: Some("m2".into()),
            base_url: Some("u".into()),
            api_key: Some("k".into()),
            api_key_env: Some(String::new()),
            ..Default::default()
        });
        let cur = cfg.resolve(None).unwrap();
        let entries = model_entries(&cfg, &cur);
        assert!(entries[0].current);
        assert_eq!(entries[1].preset, "a");
        assert_eq!(entries[2].preset, "b");
    }

    fn two_provider_cfg() -> Config {
        toml::from_str(
            r#"
[model]
provider = "alpha"
model = "a-1"

[[custom_providers]]
name = "alpha"
dialect = "openai_compat"
base_url = "http://alpha.test/v1"
api_key = "k1"
models = ["a-1"]

[[custom_providers]]
name = "beta"
dialect = "anthropic"
base_url = "http://beta.test/v1"
api_key = "k2"
models = ["b-1", "b-2"]

[[preset]]
name = "fast"
provider = "beta"
model = "b-1"
"#,
        )
        .unwrap()
    }

    #[test]
    fn provider_rows_list_custom_entries_without_keys() {
        let cfg = two_provider_cfg();
        let rows = provider_rows(&cfg);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[0].active && rows[0].custom && rows[0].name == "alpha");
        assert!(!rows[1].active && rows[1].label.contains("2 models"));
        assert!(rows.iter().all(|r| !r.label.contains("k1") && !r.label.contains("k2")));
    }

    #[test]
    fn provider_rows_include_builtin_model_provider() {
        let mut cfg = two_provider_cfg();
        cfg.model.provider = "openai_compat".into();
        let rows = provider_rows(&cfg);
        assert_eq!(rows.len(), 3);
        assert!(!rows[0].custom && rows[0].active && rows[0].name == "openai_compat");
    }

    #[test]
    fn switch_provider_model_points_model_at_entry() {
        let mut cfg = two_provider_cfg();
        let beta = provider_rows(&cfg).into_iter().find(|r| r.name == "beta").unwrap();
        switch_provider_model(&mut cfg, &beta, "b-3").unwrap();
        assert_eq!(cfg.model.provider, "beta");
        assert_eq!(cfg.model.model, "b-3");
        assert!(cfg.custom_provider("beta").unwrap().models.contains(&"b-3".to_string()));
        let r = cfg.resolve(None).unwrap();
        assert_eq!(r.provider, "anthropic");
        assert_eq!(r.base_url, "http://beta.test/v1");
    }

    #[test]
    fn delete_provider_refuses_active_and_reports_presets() {
        let mut cfg = two_provider_cfg();
        assert!(delete_provider(&mut cfg, "alpha").is_err());
        let dangling = delete_provider(&mut cfg, "beta").unwrap();
        assert_eq!(dangling, vec!["preset \"fast\"".to_string()]);
        assert!(cfg.custom_provider("beta").is_none());
    }

    #[test]
    fn provider_endpoint_does_not_change_config() {
        let cfg = two_provider_cfg();
        let beta = provider_rows(&cfg).into_iter().find(|r| r.name == "beta").unwrap();
        let ep = provider_endpoint(&cfg, &beta).unwrap();
        assert_eq!(ep.base_url, "http://beta.test/v1");
        assert_eq!(cfg.model.provider, "alpha");
    }
}
