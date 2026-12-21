use crate::config::Config;
use crate::provider;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

struct ProviderChoice {
    label: &'static str,
    provider: &'static str,
    base_url: &'static str,
    key_required: bool,
}

const PROVIDERS: &[ProviderChoice] = &[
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

/// Interactive provider/model/API-key setup wizard.
pub async fn run(cfg_arg: Option<&Path>, force: bool) -> Result<()> {
    let path = Config::path(cfg_arg);
    let mut cfg = if path.exists() { Config::load(cfg_arg)? } else { Config::default() };
    if path.exists() && !force && !confirm(&format!("Update existing config {}?", path.display()), true)? {
        println!("cancelled");
        return Ok(());
    }

    println!("hx setup — connect a provider with an API key (no subscription/OAuth login)\n");
    let choice = choose_provider()?;
    println!();

    let base_default = if choice.base_url.is_empty() { None } else { Some(choice.base_url) };
    let base_url = match base_default {
        Some(default) => loop {
            let raw = prompt_with_default("Base URL", default)?;
            if is_http_url(&raw) {
                break canonical_base(choice.provider, &raw);
            }
            println!("Base URL must start with http:// or https://");
        },
        None => loop {
            let raw = prompt_required("Base URL (e.g. https://api.openai.com/v1): ")?;
            if is_http_url(&raw) {
                break canonical_base(choice.provider, &raw);
            }
            println!("Base URL must start with http:// or https://");
        },
    };

    let existing_key = if cfg.model.provider == choice.provider
        && !cfg.model.api_key.is_empty()
        && canonical_base(choice.provider, &cfg.model.base_url) == base_url
    {
        cfg.model.api_key.clone()
    } else {
        String::new()
    };
    let key_label = if choice.key_required { "API key" } else { "API key (optional, Enter to skip)" };
    let mut api_key = if existing_key.is_empty() {
        read_secret(&format!("{key_label}: "))?
    } else {
        let input = read_secret(&format!("{key_label} [Enter keeps current key]: "))?;
        if input.is_empty() { existing_key } else { input }
    };
    while choice.key_required && api_key.is_empty() {
        println!("API key is required for {}.", choice.label);
        api_key = read_secret("API key: ")?;
    }

    let model = match list_models(choice.provider, &base_url, &api_key).await {
        Ok(models) if !models.is_empty() => {
            println!("connected: {} model(s) available", models.len());
            choose_model(&models)?
        }
        Ok(_) => {
            println!("connected: provider returned no models");
            prompt_required("Model id: ")?
        }
        Err(e) => {
            println!("warning: could not list models: {e:#}");
            prompt_required("Model id: ")?
        }
    };

    cfg.model.provider = choice.provider.to_string();
    cfg.model.model = model;
    cfg.model.base_url = base_url;
    cfg.model.api_key = api_key;
    if cfg.model.api_key_env.is_empty() {
        cfg.model.api_key_env = "HX_API_KEY".to_string();
    }

    println!();
    println!("provider : {}", cfg.model.provider);
    println!("base url : {}", cfg.model.base_url);
    println!("model    : {}", cfg.model.model);
    println!("api key  : {}", if cfg.model.api_key.is_empty() { "not set" } else { "set (hidden)" });
    if !confirm(&format!("Save to {}?", path.display()), true)? {
        println!("cancelled");
        return Ok(());
    }
    Config::save(&path, &cfg)?;
    println!("saved {}", path.display());
    println!("next: `hx doctor` then `hx run \"say hi\"`");
    Ok(())
}

fn choose_provider() -> Result<ProviderChoice> {
    println!("Provider (API key auth):");
    for (i, p) in PROVIDERS.iter().enumerate() {
        println!("  {:>2}) {}", i + 1, p.label);
    }
    loop {
        let input = prompt_with_default("Choose provider", "1")?;
        match input.parse::<usize>() {
            Ok(n) if n >= 1 && n <= PROVIDERS.len() => {
                let p = &PROVIDERS[n - 1];
                return Ok(ProviderChoice { label: p.label, provider: p.provider, base_url: p.base_url, key_required: p.key_required });
            }
            _ => println!("choose a number from 1 to {}", PROVIDERS.len()),
        }
    }
}

fn is_http_url(raw: &str) -> bool {
    raw.starts_with("http://") || raw.starts_with("https://")
}

fn canonical_base(provider_kind: &str, raw: &str) -> String {
    if provider_kind == "anthropic" {
        provider::anthropic_base(raw)
    } else {
        provider::openai_base(raw)
    }
}

pub async fn list_models(provider_kind: &str, base_url: &str, api_key: &str) -> Result<Vec<String>> {
    let url = if provider_kind == "anthropic" {
        format!("{}/models?limit=1000", provider::anthropic_base(base_url))
    } else {
        format!("{}/models", provider::openai_base(base_url))
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("build http client")?;
    let mut req = client.get(&url);
    if provider_kind == "anthropic" {
        if !api_key.is_empty() {
            req = req.header("x-api-key", api_key);
        }
        req = req.header("anthropic-version", "2023-06-01");
    } else if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    let resp = req.send().await.context("request failed")?;
    let status = resp.status();
    let body = resp.text().await.context("read response failed")?;
    if !status.is_success() {
        bail!("HTTP {status}: {}", provider::truncate(&body, 300));
    }
    let v: Value = serde_json::from_str(&body).context("invalid JSON response")?;
    Ok(model_ids(&v))
}

fn model_ids(v: &Value) -> Vec<String> {
    let Some(arr) = v["data"].as_array().or_else(|| v.as_array()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = arr
        .iter()
        .filter_map(|e| e["id"].as_str().map(str::to_string))
        .collect();
    ids.sort_by_key(|s| s.to_lowercase());
    ids.dedup();
    ids
}

fn choose_model(models: &[String]) -> Result<String> {
    let shown = models.len().min(60);
    println!("\nAvailable models ({}):", models.len());
    for (i, m) in models.iter().take(shown).enumerate() {
        println!("  {:>3}) {}", i + 1, m);
    }
    if models.len() > shown {
        println!("  ... and {} more; type an id or search text", models.len() - shown);
    }
    println!("Pick a number, or type an exact id / search text.");
    loop {
        let input = prompt_line("Model: ")?;
        if input.is_empty() {
            continue;
        }
        if let Ok(n) = input.parse::<usize>() {
            if n >= 1 && n <= models.len() {
                return Ok(models[n - 1].clone());
            }
            println!("number out of range (1..{})", models.len());
            continue;
        }
        if let Some(m) = models.iter().find(|m| m.eq_ignore_ascii_case(&input)) {
            return Ok(m.clone());
        }
        let lower = input.to_lowercase();
        let matches: Vec<&String> = models.iter().filter(|m| m.to_lowercase().contains(&lower)).collect();
        if matches.len() == 1 {
            return Ok(matches[0].clone());
        }
        if matches.len() > 1 {
            println!("Matches:");
            for m in matches.iter().take(30) {
                println!("  {m}");
            }
            if matches.len() > 30 {
                println!("  ... {} more", matches.len() - 30);
            }
            println!("Type a more specific id.");
            continue;
        }
        println!("using custom model id: {input}");
        return Ok(input);
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    let n = std::io::stdin().read_line(&mut s)?;
    if n == 0 {
        bail!("cancelled (end of input)");
    }
    Ok(s.trim().to_string())
}

fn prompt_with_default(label: &str, default: &str) -> Result<String> {
    let v = prompt_line(&format!("{label} [{default}]: "))?;
    if v.is_empty() { Ok(default.to_string()) } else { Ok(v) }
}

fn prompt_required(label: &str) -> Result<String> {
    loop {
        let v = prompt_line(label)?;
        if !v.is_empty() {
            return Ok(v);
        }
        println!("value required");
    }
}

fn confirm(question: &str, default_yes: bool) -> Result<bool> {
    let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
    loop {
        let v = prompt_line(&format!("{question} {hint}: "))?;
        if v.is_empty() {
            return Ok(default_yes);
        }
        match v.to_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("please answer y or n"),
        }
    }
}

fn read_secret(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    #[cfg(unix)]
    let guard = EchoGuard::new();
    let mut s = String::new();
    let read = std::io::stdin().read_line(&mut s);
    #[cfg(unix)]
    {
        let tty = guard.tty;
        drop(guard);
        if tty {
            println!();
        }
    }
    if read? == 0 {
        bail!("cancelled (end of input)");
    }
    Ok(s.trim().to_string())
}

/// Hide typed secrets on Unix terminals via `stty -echo`; restores echo on drop.
#[cfg(unix)]
struct EchoGuard {
    tty: bool,
    changed: bool,
}

#[cfg(unix)]
impl EchoGuard {
    fn new() -> Self {
        use std::io::IsTerminal;
        let tty = std::io::stdin().is_terminal();
        let changed = tty
            && std::process::Command::new("stty")
                .arg("-echo")
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        EchoGuard { tty, changed }
    }
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        if self.changed {
            let _ = std::process::Command::new("stty").arg("echo").status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_ids_accepts_openai_and_anthropic_shapes() {
        let openai = json!({"object": "list", "data": [{"id": "gpt-b"}, {"id": "gpt-a"}, {"id": "gpt-a"}]});
        assert_eq!(model_ids(&openai), vec!["gpt-a".to_string(), "gpt-b".to_string()]);
        let anthropic = json!({"data": [{"type": "model", "id": "claude-x"}]});
        assert_eq!(model_ids(&anthropic), vec!["claude-x".to_string()]);
        assert!(model_ids(&json!({"data": []})).is_empty());
    }

    #[test]
    fn canonical_base_has_single_v1() {
        assert_eq!(canonical_base("openai_compat", "https://api.openai.com"), "https://api.openai.com/v1");
        assert_eq!(canonical_base("openai_compat", "https://api.openai.com/v1/"), "https://api.openai.com/v1");
        assert_eq!(canonical_base("anthropic", "https://api.anthropic.com"), "https://api.anthropic.com/v1");
        assert_eq!(canonical_base("anthropic", "https://api.anthropic.com/v1/"), "https://api.anthropic.com/v1");
    }

    #[test]
    fn http_url_checks_scheme() {
        assert!(is_http_url("http://127.0.0.1:8787/v1"));
        assert!(is_http_url("https://api.openai.com/v1"));
        assert!(!is_http_url("api.openai.com"));
        assert!(!is_http_url(""));
    }

    #[test]
    fn provider_catalog_has_expected_defaults() {
        assert!(PROVIDERS.len() >= 5);
        assert!(PROVIDERS.iter().any(|p| p.provider == "anthropic" && p.key_required));
        assert!(PROVIDERS.iter().any(|p| p.provider == "openai_compat" && p.key_required));
    }
}
