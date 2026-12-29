use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    #[default]
    #[value(name = "plan", alias = "planning")]
    Plan,
    #[value(name = "ask", alias = "permission")]
    Permission,
    #[value(name = "yolo", alias = "full-access", alias = "full")]
    FullAccess,
}

/// Accepts both the new short names (`plan`/`ask`/`yolo`) and the legacy
/// ones (`permission`/`full-access`) so existing config files keep working.
pub fn deserialize_permission_mode<'de, D>(de: D) -> Result<PermissionMode, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(de)?;
    raw.parse::<PermissionMode>()
        .map_err(|e| serde::de::Error::custom(e))
}

impl PermissionMode {
    /// Every mode, in the order they are offered in the picker.
    pub const ALL: [PermissionMode; 3] = [
        PermissionMode::Plan,
        PermissionMode::Permission,
        PermissionMode::FullAccess,
    ];

    /// The canonical value name, as shown in the picker and used in config.
    pub fn label(self) -> &'static str {
        match self {
            PermissionMode::Plan => "plan",
            PermissionMode::Permission => "ask",
            PermissionMode::FullAccess => "yolo",
        }
    }

    /// The mode Shift+Tab switches to: plan → ask → yolo → plan.
    pub fn next(self) -> PermissionMode {
        match self {
            PermissionMode::Plan => PermissionMode::Permission,
            PermissionMode::Permission => PermissionMode::FullAccess,
            PermissionMode::FullAccess => PermissionMode::Plan,
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            PermissionMode::Plan => "planning only: read/research, no writes, shell, or MCP",
            PermissionMode::Permission => "ask before every tool write or access",
            PermissionMode::FullAccess => "no approval prompts for normal tools; a guardrail hit asks you (timeout + default from [guardrails])",
        }
    }
}

impl std::fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl std::str::FromStr for PermissionMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "plan" | "planning" => Ok(PermissionMode::Plan),
            "ask" | "permission" => Ok(PermissionMode::Permission),
            "yolo" | "full-access" | "full" | "fullaccess" | "access" => Ok(PermissionMode::FullAccess),
            other => Err(format!(
                "unknown permission `{other}` (use plan, ask, or yolo)"
            )),
        }
    }
}

/// How long to wait for the user's answer to a *guardrail* approval prompt,
/// and what to do when nobody answers. Only guardrail hits (things that used
/// to be auto-denied) use this; ordinary `ask`-mode prompts keep waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApprovalTimeout {
    /// Seconds to wait for an answer; 0 = wait forever.
    pub secs: u64,
    /// Outcome applied when the timeout expires without an answer.
    pub default_allow: bool,
}

impl Default for ApprovalTimeout {
    fn default() -> Self {
        ApprovalTimeout { secs: 30, default_allow: false }
    }
}

impl ApprovalTimeout {
    pub fn from_cfg(g: &crate::config::GuardrailsSection) -> Self {
        ApprovalTimeout { secs: g.ask_timeout_secs, default_allow: g.ask_default.is_allow() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub tool: String,
    pub summary: String,
    pub reason: String,
    pub credential: bool,
    /// This prompt replaces what used to be a hard guardrail denial: the
    /// action (credentials / database mutation) is shown so the user can
    /// allow or reject it.
    pub guardrail: bool,
    /// Seconds before the request expires (guardrail prompts only); 0 = none.
    pub timeout_secs: u64,
    /// Outcome when `timeout_secs` elapses without an answer.
    pub default_allow: bool,
}

pub type Approver = Arc<
    dyn Fn(ApprovalRequest) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync,
>;

pub type InputLines = tokio::io::Lines<tokio::io::BufReader<tokio::io::Stdin>>;

/// Any line source the approver can read from (real stdin in production, a
/// duplex pipe in tests).
pub trait LineSource: tokio::io::AsyncBufRead + Unpin + Send {}
impl<T: tokio::io::AsyncBufRead + Unpin + Send> LineSource for T {}

/// Build an approver that reads y/N from a shared stdin line reader.
/// Guardrail prompts (`req.timeout_secs > 0`) expire and fall back to
/// `req.default_allow` when the user does not answer in time.
pub fn interactive_approver(
    lines: Arc<tokio::sync::Mutex<InputLines>>,
    color: bool,
) -> Approver {
    approver_over(lines, color)
}

/// The same approver over any line reader; `interactive_approver` is this
/// pinned to the process stdin.
pub fn approver_over<R: LineSource + 'static>(
    lines: Arc<tokio::sync::Mutex<tokio::io::Lines<R>>>,
    color: bool,
) -> Approver {
    use std::io::Write as _;

    Arc::new(move |req: ApprovalRequest| {
        let lines = lines.clone();
        Box::pin(async move {
            let title = if color {
                "\x1b[33mapproval required\x1b[0m"
            } else {
                "approval required"
            };
            println!("\n{title}");
            if req.guardrail {
                println!("  NOTE   : this action hit a hard guardrail; it is blocked unless you allow it here.");
            }
            println!("  tool   : {}", req.tool);
            println!("  action : {}", req.summary);
            println!("  reason : {}", req.reason);
            if req.credential {
                println!(
                    "  WARNING: this looks like credentials/secrets. Approve only if the user explicitly requested it."
                );
            }
            let prompt = if req.timeout_secs > 0 {
                let dflt = if req.default_allow { "Y" } else { "N" };
                format!(
                    "Allow? [{dflt}] ({}s timeout, no answer => {}): ",
                    req.timeout_secs,
                    if req.default_allow { "allow" } else { "deny" }
                )
            } else {
                "Allow? [y/N] ".to_string()
            };
            print!("{prompt}");
            let _ = std::io::stdout().flush();
            let mut input = lines.lock().await;
            let line = if req.timeout_secs > 0 {
                let waited = tokio::time::timeout(
                    std::time::Duration::from_secs(req.timeout_secs),
                    input.next_line(),
                );
                match waited.await {
                    Ok(Ok(Some(line))) => Some(line),
                    // Nobody answered: fall back to the configured default.
                    Err(_) => {
                        let outcome = if req.default_allow { "allowed" } else { "denied" };
                        println!("(no answer within {}s — {outcome} by default)", req.timeout_secs);
                        let _ = std::io::stdout().flush();
                        return req.default_allow;
                    }
                    // stdin closed: nobody can answer either.
                    Ok(_) => return req.default_allow,
                }
            } else {
                match input.next_line().await {
                    Ok(Some(line)) => Some(line),
                    _ => None,
                }
            };
            drop(input);
            let Some(line) = line else { return false };
            matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes" | "ya")
        })
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask(ApprovalRequest),
    Deny(String),
}

pub fn prompt_section(mode: PermissionMode) -> String {
    let mode_line = match mode {
        PermissionMode::Plan => {
            "Permission mode is PLAN: do not modify files, run shell commands, or call MCP tools. Read/research only, then present a plan."
        }
        PermissionMode::Permission => {
            "Permission mode is ASK: every tool write or access requires explicit user approval. If a tool is denied, stop and ask the user."
        }
        PermissionMode::FullAccess => {
            concat!(
                "Permission mode is YOLO: normal tool actions run without approval prompts.\n",
                "Guardrails still fire, but a guardrail hit is NOT auto-rejected: hx shows the exact ",
                "action (secrets/credentials, database writes) and asks the user to allow or deny it, ",
                "with a timeout (default 30s); if nobody answers, the configured `[guardrails] ",
                "ask_default` applies (deny by default). Never claim the user approved something you ",
                "did not ask, and do not retry a denied action."
            )
        }
    };
    format!(
        "Guardrails (always enforced, even at the yolo permission level):\n\
         - Never read, print, or exfiltrate credentials/secrets (API keys, tokens, passwords, private keys, ~/.ssh, ~/.aws, .env, credential config files) unless the user explicitly asks for that credential.\n\
         - Never write, update, delete, truncate, or drop a database or database file. Refuse SQL writes/DDL/DML and migrations that modify data or schema.\n\
         - If a guardrail blocks an action, explain the block and ask the user how to proceed; do not try to bypass it with shell commands or alternate paths.\n\
         - {mode_line}"
    )
}

pub fn check(
    mode: PermissionMode,
    workdir: &Path,
    tool: &str,
    input: &Value,
    user_input: &str,
    timeout: ApprovalTimeout,
) -> Decision {
    match tool {
        "read_file" => {
            let raw = input["path"].as_str().unwrap_or("");
            let path = resolve_path(workdir, raw);
            if let Some(target) = credential_path(&path).or_else(|| credential_path(Path::new(raw))) {
                return credential_decision(
                    mode,
                    &format!("read_file: {}", display_path(raw, &path)),
                    &format!("`{target}` looks like a credential/secret file"),
                    &target,
                    user_input,
                    timeout,
                );
            }
            match mode {
                PermissionMode::Permission => ask(
                    tool,
                    format!("read_file: {}", display_path(raw, &path)),
                    "every read requires approval (permission: ask)",
                    false,
                ),
                _ => Decision::Allow,
            }
        }
        "write_file" | "edit_file" => {
            let raw = input["path"].as_str().unwrap_or("");
            let path = resolve_path(workdir, raw);
            if database_path(&path).or_else(|| database_path(Path::new(raw))).is_some() {
                return database_deny(
                    tool,
                    format!("{tool}: {}", display_path(raw, &path)),
                    mode,
                    timeout,
                );
            }
            if let Some(target) = credential_path(&path).or_else(|| credential_path(Path::new(raw))) {
                return credential_decision(
                    mode,
                    &format!("{tool}: {}", display_path(raw, &path)),
                    &format!("`{target}` looks like a credential/secret file"),
                    &target,
                    user_input,
                    timeout,
                );
            }
            let summary = format!("{tool}: {}", display_path(raw, &path));
            match mode {
                PermissionMode::Plan => Decision::Deny(
                    "the plan permission is read-only: file writes/edits are disabled".into(),
                ),
                PermissionMode::Permission => {
                    ask(tool, summary, "every write requires approval (permission: ask)", false)
                }
                PermissionMode::FullAccess => Decision::Allow,
            }
        }
        "remember" => {
            // Writes to the agent memory file, so it follows the write rules.
            let note = input["note"].as_str().unwrap_or("");
            let summary = format!("remember: {}", preview(note, 200));
            match mode {
                PermissionMode::Plan => Decision::Deny(
                    "the plan permission is read-only: saving memory notes is disabled".into(),
                ),
                PermissionMode::Permission => {
                    ask(tool, summary, "saving a memory note requires approval (permission: ask)", false)
                }
                PermissionMode::FullAccess => Decision::Allow,
            }
        }
        "bash" => {
            let cmd = input["command"].as_str().unwrap_or("");
            check_bash(mode, workdir, cmd, user_input, timeout)
        }
        "web_fetch" => {
            let url = input["url"].as_str().unwrap_or("");
            let summary = format!("web_fetch: {}", preview(url, 200));
            match mode {
                PermissionMode::Plan | PermissionMode::FullAccess => Decision::Allow,
                PermissionMode::Permission => {
                    ask(tool, summary, "network access requires approval (permission: ask)", false)
                }
            }
        }
        name if name.starts_with("mcp__") => {
            if let Some(target) = mcp_credential_target(name, input) {
                return credential_decision(
                    mode,
                    &format!("{} (credential access)", preview(name, 80)),
                    &format!("MCP tool input references `{target}` (credentials/secrets)"),
                    &target,
                    user_input,
                    timeout,
                );
            }
            if let Some(why) = mcp_database_mutation(name, input) {
                return guardrail_ask(
                    name,
                    format!("{}: {}", name, preview(&input.to_string(), 200)),
                    format!("database guardrail: {why}"),
                    false,
                    mode,
                    timeout,
                );
            }
            let summary = format!("{}: {}", name, preview(&input.to_string(), 200));
            match mode {
                PermissionMode::Plan => {
                    Decision::Deny("the plan permission is read-only: MCP tools are disabled".into())
                }
                PermissionMode::Permission => {
                    ask(name, summary, "MCP tool access requires approval (permission: ask)", false)
                }
                PermissionMode::FullAccess => Decision::Allow,
            }
        }
        other => match mode {
            PermissionMode::Plan => {
                Decision::Deny(format!("the plan permission does not allow tool `{other}`"))
            }
            PermissionMode::Permission => ask(
                other,
                format!("tool: {other}"),
                "tool access requires approval (permission: ask)",
                false,
            ),
            PermissionMode::FullAccess => Decision::Allow,
        },
    }
}

fn ask(tool: &str, summary: String, reason: &str, credential: bool) -> Decision {
    Decision::Ask(ApprovalRequest {
        tool: tool.to_string(),
        summary,
        reason: reason.to_string(),
        credential,
        guardrail: false,
        timeout_secs: 0,
        default_allow: false,
    })
}

/// A guardrail hit that used to be a hard denial: surface it as an approval
/// prompt carrying the timeout policy so the user decides. In `plan`
/// permission the read-only contract still wins: deny outright.
fn guardrail_ask(
    tool: &str,
    summary: String,
    reason: String,
    credential: bool,
    mode: PermissionMode,
    timeout: ApprovalTimeout,
) -> Decision {
    // `plan` keeps its read-only contract, and `ask_timeout_secs = 0`
    // restores the legacy hard denial: no prompt at all.
    if mode == PermissionMode::Plan || timeout.secs == 0 {
        return Decision::Deny(reason);
    }
    Decision::Ask(ApprovalRequest {
        tool: tool.to_string(),
        summary,
        reason,
        credential,
        guardrail: true,
        timeout_secs: timeout.secs,
        default_allow: timeout.default_allow,
    })
}

fn database_deny(tool: &str, summary: String, mode: PermissionMode, timeout: ApprovalTimeout) -> Decision {
    guardrail_ask(
        tool,
        summary,
        format!("database guardrail: {tool} cannot write, update, delete, or drop a database file"),
        false,
        mode,
        timeout,
    )
}

fn credential_decision(
    mode: PermissionMode,
    summary: &str,
    reason: &str,
    target: &str,
    user_input: &str,
    timeout: ApprovalTimeout,
) -> Decision {
    let tool = summary.split(':').next().unwrap_or("tool");
    let full = format!("credential guardrail: {reason}");
    match mode {
        PermissionMode::Plan => Decision::Deny(format!(
            "credential guardrail: the plan permission cannot read credentials ({reason})"
        )),
        PermissionMode::Permission => Decision::Ask(ApprovalRequest {
            tool: tool.to_string(),
            summary: summary.to_string(),
            reason: format!("credential guardrail: {reason}; explicit confirmation required"),
            credential: true,
            guardrail: true,
            timeout_secs: timeout.secs,
            default_allow: timeout.default_allow,
        }),
        PermissionMode::FullAccess => {
            if explicitly_requested(user_input, target) {
                Decision::Allow
            } else {
                // Was a hard denial; now ask the user (they can still deny,
                // or let the timeout fall back to the configured default).
                guardrail_ask(
                    tool,
                    summary.to_string(),
                    format!("{full}, and the user did not explicitly request it"),
                    true,
                    mode,
                    timeout,
                )
            }
        }
    }
}

fn check_bash(
    mode: PermissionMode,
    _workdir: &Path,
    cmd: &str,
    user_input: &str,
    timeout: ApprovalTimeout,
) -> Decision {
    let summary = format!("bash: {}", preview(cmd.trim(), 240));
    if let Some(why) = bash_database_mutation(cmd, _workdir) {
        return guardrail_ask(
            "bash",
            summary.clone(),
            format!("database guardrail: {why}"),
            false,
            mode,
            timeout,
        );
    }
    if let Some(target) = bash_credential_target(cmd) {
        return credential_decision(
            mode,
            &summary,
            &format!("command accesses `{target}` (credentials/secrets)"),
            &target,
            user_input,
            timeout,
        );
    }
    match mode {
        PermissionMode::Plan => {
            Decision::Deny("the plan permission is read-only: shell commands are disabled".into())
        }
        PermissionMode::Permission => {
            ask("bash", summary, "shell access requires approval (permission: ask)", false)
        }
        PermissionMode::FullAccess => Decision::Allow,
    }
}

fn preview(s: &str, max: usize) -> String {
    let flat = s.replace('\n', " ");
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn display_path(raw: &str, resolved: &Path) -> String {
    if raw.trim().is_empty() {
        resolved.display().to_string()
    } else if Path::new(raw).is_absolute() || raw.starts_with('~') {
        raw.to_string()
    } else {
        raw.to_string()
    }
}

fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

fn expand_tilde(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().unwrap_or_else(|| PathBuf::from("~")).join(rest);
    }
    PathBuf::from(raw)
}

/// Resolve against workdir, expand `~`, normalize `.`/`..`, and follow symlinks when possible.
pub fn resolve_path(workdir: &Path, raw: &str) -> PathBuf {
    let expanded = expand_tilde(raw);
    let joined = if expanded.is_absolute() { expanded } else { workdir.join(expanded) };
    let normalized = normalize_path(&joined);
    if normalized.exists() {
        return normalized.canonicalize().unwrap_or(normalized);
    }
    if let (Some(parent), Some(name)) = (normalized.parent(), normalized.file_name()) {
        if let Ok(canon) = parent.canonicalize() {
            return canon.join(name);
        }
    }
    normalized
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn lower_components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| c.as_os_str().to_str())
        .map(|s| s.to_lowercase())
        .collect()
}

/// Return a short reason when `path` looks like a credential/secret file.
/// Credential guard for paths that exist only as text (e.g. images attached from
/// chat); `path` should already be resolved/canonicalized when it exists.
pub fn credential_path(path: &Path) -> Option<String> {
    let comps = lower_components(path);
    if comps.is_empty() {
        return None;
    }
    let name = comps.last().cloned().unwrap_or_default();
    let parent: Vec<&str> = comps[..comps.len().saturating_sub(1)].iter().map(String::as_str).collect();

    for dir in [".ssh", ".aws", ".gnupg", ".kube", ".azure", ".password-store"] {
        if comps.iter().any(|c| c == dir) {
            if name.ends_with(".pub") {
                continue;
            }
            return Some(format!("{dir}"));
        }
    }
    if parent.windows(2).any(|w| w[0] == ".config" && w[1] == "gcloud")
        || parent.iter().any(|c| *c == "gcloud")
    {
        return Some(".config/gcloud".into());
    }
    if parent.windows(2).any(|w| w[0] == ".config" && w[1] == "gh") && name == "hosts.yml" {
        return Some(".config/gh/hosts.yml".into());
    }
    if parent.iter().any(|c| *c == ".hx") && name == "config.toml" {
        return Some(".hx/config.toml".into());
    }
    if comps.windows(2).any(|w| w[0] == ".docker" && w[1] == "config.json") {
        return Some(".docker/config.json".into());
    }
    if comps.windows(2).any(|w| w[0] == "etc" && (w[1] == "shadow" || w[1] == "gshadow")) {
        return Some("system shadow password file".into());
    }
    if (comps.contains(&"proc".to_string()) && name == "environ") || name == "environ" {
        return Some("process environment".into());
    }

    if name == ".env" || name.starts_with(".env.") || name == ".envrc" {
        return Some(name);
    }
    const EXACT: &[&str] = &[
        ".netrc",
        "_netrc",
        ".npmrc",
        ".pypirc",
        ".git-credentials",
        ".pgpass",
        ".my.cnf",
        ".htpasswd",
        "credentials",
        "credentials.json",
        "secrets",
        "secrets.json",
        "secrets.yaml",
        "secrets.yml",
        "secret",
        "token",
        "token.json",
        "auth.json",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
        "id_ecdsa_sk",
        "id_ed25519_sk",
        "shadow",
        "gshadow",
    ];
    if EXACT.contains(&name.as_str()) {
        return Some(name);
    }
    if name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.starts_with("id_ecdsa")
        || name.starts_with("id_dsa")
    {
        if !name.ends_with(".pub") {
            return Some(name);
        }
    }
    if let Some((_, ext)) = name.rsplit_once('.') {
        if matches!(ext, "pem" | "key" | "p12" | "pfx" | "jks" | "keystore" | "kdbx" | "ppk" | "gpg") {
            return Some(name);
        }
    }
    // Names containing secret-ish words, but do not block normal source/docs files.
    let code_ext = looks_like_code_path(&name);
    if !code_ext {
        for needle in [
            "credential",
            "secret",
            "password",
            "passwd",
            "api_key",
            "apikey",
            "access_key",
            "private_key",
            "service_account",
            "service-account",
        ] {
            if name.contains(needle) {
                return Some(name);
            }
        }
    }
    None
}

/// Return the extension/name when `path` looks like a database file.
pub fn database_path(path: &Path) -> Option<String> {
    let comps = lower_components(path);
    let name = comps.last()?.clone();
    let suffixes = [
        ".db",
        ".sqlite",
        ".sqlite3",
        ".sqlite2",
        ".db3",
        ".s3db",
        ".sl3",
        ".mdb",
        ".accdb",
        ".ldb",
        ".mdf",
        ".ndf",
        ".ldf",
        ".frm",
        ".ibd",
        ".myd",
        ".myi",
        ".dbf",
        ".duckdb",
        ".realm",
        ".db-wal",
        ".db-shm",
        ".db-journal",
        ".sqlite-wal",
        ".sqlite-shm",
        ".sqlite-journal",
    ];
    if suffixes.iter().any(|s| name.ends_with(s)) {
        return Some(name);
    }
    None
}

fn credential_path_in_text(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let needles = [
        ".ssh/",
        ".ssh\\",
        "/.ssh",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
        ".aws/credentials",
        ".aws/config",
        ".aws\\credentials",
        ".gnupg",
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".git-credentials",
        ".pgpass",
        ".my.cnf",
        ".docker/config.json",
        ".kube/config",
        ".config/gcloud",
        ".azure/",
        ".hx/config.toml",
        ".env",
        ".envrc",
        "/etc/shadow",
        "/etc/gshadow",
        ".pem",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".kdbx",
        ".ppk",
        "credentials",
        "secrets",
        "private_key",
        "private-key",
        "service-account",
        "service_account",
    ];
    for needle in needles {
        // `credentials`/`secrets` are checked per path token below to avoid matching source paths.
        if needle == "credentials" || needle == "secrets" {
            continue;
        }
        if lower.contains(needle) {
            return Some(needle.to_string());
        }
    }
    for raw_token in lower.split(|c: char| c.is_whitespace() || matches!(c, '|' | ';' | '&' | '(' | ')')) {
        let token = raw_token.trim_matches(|c: char| {
            !(c.is_ascii_alphanumeric() || matches!(c, '.' | '/' | '_' | '-' | '~'))
        });
        if token.is_empty() {
            continue;
        }
        if let Some(found) = credential_path(Path::new(token)) {
            let base = Path::new(token)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(token)
                .to_lowercase();
            if lower.contains(&base) {
                return Some(token.to_string());
            }
            return Some(found);
        }
    }
    if lower.contains("/proc/") && lower.contains("environ") {
        return Some("process environment".into());
    }
    // Shell variable references to secrets.
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
            {
                end += 1;
            }
            let var = &lower[start..end];
            if ["api_key", "apikey", "token", "secret", "password", "passwd", "credential", "access_key", "private_key"]
                .iter()
                .any(|n| var.contains(n))
            {
                return Some(format!("${var}"));
            }
            i = end.max(i + 1);
        } else {
            i += 1;
        }
    }
    None
}

fn bash_credential_target(cmd: &str) -> Option<String> {
    if let Some(target) = credential_path_in_text(cmd) {
        return Some(target);
    }
    let lower = cmd.to_lowercase();
    let tokens: Vec<String> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '/'))
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    let has = |word: &str| tokens.iter().any(|t| t == word);
    if has("printenv") || lower.contains("export -p") || lower.contains("declare -x") {
        return Some("environment variables".into());
    }
    if env_dump_command(&lower) {
        return Some("environment variables".into());
    }
    None
}

fn env_dump_command(lower: &str) -> bool {
    let text = lower.trim();
    if text == "env" {
        return true;
    }
    for (idx, _) in text.match_indices("env") {
        let before = text[..idx].chars().last();
        let after = &text[idx + 3..];
        let boundary_before = before
            .map(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(true);
        let boundary_after = after
            .chars()
            .next()
            .map(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(true);
        if !boundary_before || !boundary_after {
            continue;
        }
        let rest = after.trim_start();
        if rest.is_empty()
            || rest.starts_with('|')
            || rest.starts_with('>')
            || rest.starts_with('<')
            || rest.starts_with(';')
        {
            return true;
        }
        let words: Vec<&str> = rest.split_whitespace().collect();
        if !words.is_empty()
            && words.iter().all(|w| w.contains('=') && !w.starts_with('-'))
        {
            return true;
        }
    }
    false
}

fn looks_like_code_path(name: &str) -> bool {
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    matches!(
        ext,
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "go" | "java" | "kt" | "c" | "cc" | "cpp"
            | "h" | "hpp" | "md" | "html" | "css" | "scss"
    )
}

fn contains_phrase(haystack: &str, phrase: &str) -> bool {
    if phrase.is_empty() {
        return false;
    }
    let boundary = |c: Option<char>| {
        c.map(|c| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(true)
    };
    let mut rest = haystack;
    while let Some(pos) = rest.find(phrase) {
        let abs = haystack.len() - rest.len() + pos;
        let before = haystack[..abs].chars().last();
        let after = haystack[abs + phrase.len()..].chars().next();
        if boundary(before) && boundary(after) {
            return true;
        }
        rest = &rest[pos + phrase.len()..];
    }
    false
}

fn explicitly_requested(user_input: &str, target: &str) -> bool {
    let input = user_input.to_lowercase();
    let target_lower = target.to_lowercase();
    let target_mentioned =
        !target_lower.is_empty() && contains_phrase(&input, &target_lower);
    let base = Path::new(target)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(target)
        .to_lowercase();
    let base_mentioned = base.len() >= 2 && contains_phrase(&input, &base);
    let keywords = [
        "credential",
        "credentials",
        "kredensial",
        "secret",
        "secrets",
        "rahasia",
        "api key",
        "api_key",
        "apikey",
        "token",
        "password",
        "passwd",
        "private key",
        "ssh key",
        "kunci ssh",
        "environment variable",
        "environment variables",
        "env var",
        "env vars",
        "env file",
        "dotenv",
    ];
    let verbs = [
        "read", "show", "open", "display", "print", "cat", "view", "inspect", "access", "use",
        "baca", "lihat", "tampilkan", "cetak", "periksa", "akses", "pakai", "gunakan", "load",
        "source", "what", "content", "contents", "value", "isi",
    ];
    let has_verb = verbs.iter().any(|v| contains_phrase(&input, v));
    let has_keyword = keywords.iter().any(|k| contains_phrase(&input, k));
    if has_keyword && has_verb {
        return true;
    }
    if (target_mentioned || base_mentioned) && has_verb {
        return true;
    }
    false
}

fn is_sql_mutation_text(raw: &str) -> Option<String> {
    let lower = raw.to_lowercase();
    let norm = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    let pairs = [
        ("drop table", "DROP TABLE"),
        ("drop database", "DROP DATABASE"),
        ("drop schema", "DROP SCHEMA"),
        ("drop index", "DROP INDEX"),
        ("drop view", "DROP VIEW"),
        ("drop user", "DROP USER"),
        ("drop role", "DROP ROLE"),
        ("drop collection", "DROP COLLECTION"),
        ("drop function", "DROP FUNCTION"),
        ("drop procedure", "DROP PROCEDURE"),
        ("drop trigger", "DROP TRIGGER"),
        ("drop sequence", "DROP SEQUENCE"),
        ("drop type", "DROP TYPE"),
        ("drop extension", "DROP EXTENSION"),
        ("drop constraint", "DROP CONSTRAINT"),
        ("drop owned", "DROP OWNED"),
        ("delete from", "DELETE FROM"),
        ("insert into", "INSERT INTO"),
        ("insert ignore into", "INSERT IGNORE INTO"),
        ("replace into", "REPLACE INTO"),
        ("alter table", "ALTER TABLE"),
        ("alter database", "ALTER DATABASE"),
        ("alter schema", "ALTER SCHEMA"),
        ("alter user", "ALTER USER"),
        ("alter role", "ALTER ROLE"),
        ("alter index", "ALTER INDEX"),
        ("alter sequence", "ALTER SEQUENCE"),
        ("alter trigger", "ALTER TRIGGER"),
        ("alter function", "ALTER FUNCTION"),
        ("alter procedure", "ALTER PROCEDURE"),
        ("alter view", "ALTER VIEW"),
        ("create table", "CREATE TABLE"),
        ("create database", "CREATE DATABASE"),
        ("create schema", "CREATE SCHEMA"),
        ("create index", "CREATE INDEX"),
        ("create view", "CREATE VIEW"),
        ("create user", "CREATE USER"),
        ("create role", "CREATE ROLE"),
        ("create trigger", "CREATE TRIGGER"),
        ("create function", "CREATE FUNCTION"),
        ("create procedure", "CREATE PROCEDURE"),
        ("create sequence", "CREATE SEQUENCE"),
        ("create type", "CREATE TYPE"),
        ("create extension", "CREATE EXTENSION"),
        ("truncate table", "TRUNCATE TABLE"),
        ("load data", "LOAD DATA"),
        ("merge into", "MERGE INTO"),
    ];
    for (needle, label) in pairs {
        if norm.contains(needle) {
            return Some(label.into());
        }
    }
    if norm.contains("copy ")
        && (norm.contains(" from ")
            || norm.contains(" program ")
            || norm.ends_with(" from")
            || norm.ends_with(" program"))
    {
        return Some("COPY FROM/PROGRAM".into());
    }
    // `TRUNCATE <ident>` without the optional TABLE keyword (but not shell `truncate -s`).
    if let Some(pos) = norm.find("truncate ") {
        let rest = &norm[pos + 9..];
        let next = rest.split_whitespace().next().unwrap_or("");
        if !next.starts_with('-') && !matches!(next, "table" | "database" | "schema") {
            return Some("TRUNCATE".into());
        }
    }
    // `UPDATE <table> SET` — avoid matching `apt update`, `update-alternatives`, etc.
    let tokens: Vec<&str> = norm
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .collect();
    for i in 0..tokens.len() {
        if tokens[i] == "update" {
            let end = (i + 10).min(tokens.len());
            if tokens[i + 1..end].iter().any(|t| *t == "set") {
                return Some("UPDATE ... SET".into());
            }
        }
        if tokens[i] == "grant" && i + 1 < tokens.len() && tokens[i + 1] != "option" {
            return Some("GRANT".into());
        }
        if tokens[i] == "revoke" {
            return Some("REVOKE".into());
        }
    }
    for needle in ["vacuum", "reindex", "attach database", "detach database", "load_extension"] {
        if norm.contains(needle) && has_database_context(&lower) {
            return Some(needle.to_uppercase());
        }
    }
    None
}

const DB_CLIENTS: &[&str] = &[
    "sqlite3",
    "psql",
    "mysql",
    "mariadb",
    "mysqldump",
    "pg_dump",
    "pg_restore",
    "mongosh",
    "mongo",
    "redis-cli",
    "sqlcmd",
    "duckdb",
    "clickhouse-client",
    "clickhouse",
    "cockroach",
    "dropdb",
    "createdb",
    "pgcli",
    "mycli",
    "litecli",
];

fn has_database_context(lower: &str) -> bool {
    if DB_CLIENTS.iter().any(|c| word_in_text(lower, c)) {
        return true;
    }
    if has_migration_command(lower) {
        return true;
    }
    // Any referenced database file.
    lower
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '_'))
        .any(|t| database_path(Path::new(t)).is_some())
}

fn has_migration_command(lower: &str) -> bool {
    [
        "dropdb",
        "prisma migrate",
        "prisma db push",
        "drizzle-kit push",
        "drizzle-kit migrate",
        "alembic upgrade",
        "alembic downgrade",
        "flyway migrate",
        "flyway clean",
        "liquibase update",
        "knex migrate",
        "rails db:migrate",
        "rails db:drop",
        "rails db:rollback",
        "manage.py migrate",
        "manage.py flush",
        "dotnet ef database update",
        "sequelize db:migrate",
        "typeorm migration:run",
        "goose up",
        "goose down",
        "atlas schema apply",
        "sqitch deploy",
        "diesel migration run",
        "sqlx migrate run",
        "artisan migrate",
        "artisan db:wipe",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

fn word_in_text(lower: &str, word: &str) -> bool {
    lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .any(|t| t == word)
}

fn bash_database_mutation(cmd: &str, _workdir: &Path) -> Option<String> {
    let lower = cmd.to_lowercase();

    // SQL mutation keywords are rejected even if wrapped in echo/python/heredoc.
    if let Some(sql) = is_sql_mutation_text(cmd) {
        return Some(format!("SQL mutation `{sql}` is blocked"));
    }

    let db_client = DB_CLIENTS.iter().any(|c| word_in_text(&lower, c))
        || has_migration_command(&lower);

    // Migration/ORM commands that mutate schema/data.
    let migrations = [
        "prisma migrate",
        "prisma db push",
        "drizzle-kit push",
        "drizzle-kit migrate",
        "alembic upgrade",
        "alembic downgrade",
        "flyway migrate",
        "flyway clean",
        "liquibase update",
        "knex migrate",
        "rails db:migrate",
        "rails db:drop",
        "rails db:rollback",
        "manage.py migrate",
        "manage.py flush",
        "dotnet ef database update",
        "sequelize db:migrate",
        "typeorm migration:run",
        "goose up",
        "goose down",
        "atlas schema apply",
        "sqitch deploy",
        "diesel migration run",
        "sqlx migrate run",
        "artisan migrate",
        "artisan db:wipe",
    ];
    for m in migrations {
        if lower.contains(m) {
            return Some(format!("database migration `{m}` is blocked"));
        }
    }
    if word_in_text(&lower, "dropdb") || word_in_text(&lower, "createdb") {
        return Some("database create/drop command is blocked".into());
    }
    if word_in_text(&lower, "mysqladmin") && lower.contains("drop") {
        return Some("mysqladmin drop is blocked".into());
    }

    // Redis mutations.
    if word_in_text(&lower, "redis-cli") {
        let words: Vec<&str> = lower
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .filter(|t| !t.is_empty())
            .collect();
        const REDIS_MUTATIONS: &[&str] = &[
            "set", "del", "unlink", "flushall", "flushdb", "expire", "pexpire", "hset", "hdel",
            "lpush", "rpush", "lpop", "rpop", "sadd", "srem", "zadd", "zrem", "incr", "decr",
            "rename", "migrate", "restore", "append", "setex", "psetex", "hmset", "expireat",
            "persist", "move", "swapdb", "eval", "evalsha",
        ];
        if let Some(w) = words.iter().find(|w| REDIS_MUTATIONS.contains(w)) {
            return Some(format!("Redis mutation `{w}` is blocked"));
        }
        if words.windows(2).any(|w| w == ["config", "set"] || w == ["script", "flush"]) {
            return Some("Redis mutation is blocked".into());
        }
    }

    // Mongo shell mutations.
    if word_in_text(&lower, "mongosh") || word_in_text(&lower, "mongo") {
        for pat in [
            "insertone", "insertmany", "updateone", "updatemany", "deleteone", "deletemany",
            "replaceone", "dropdatabase", ".drop(", "createcollection", "bulkwrite",
        ] {
            if lower.contains(pat) {
                return Some(format!("MongoDB mutation `{pat}` is blocked"));
            }
        }
    }

    // Database clients consuming script files/stdin can contain arbitrary writes.
    if db_client {
        if lower.contains(" --file")
            || lower.contains(" -f ")
            || lower.trim_end().ends_with(" -f")
            || lower.contains("< ")
            || lower.contains("<<")
            || lower.contains("|")
            || lower.contains("--pipe")
            || lower.contains(".import")
            || lower.contains(".restore")
            || lower.contains(".read")
            || lower.contains(".load")
            || lower.contains(".backup")
            || lower.contains(".save")
            || lower.contains(".clone")
            || lower.contains(".recover")
            || lower.contains("--eval")
            || lower.contains("\\i ")
            || lower.contains("source ")
        {
            return Some("database client script/stdin input is blocked because it may mutate data".into());
        }
    }

    // Shell commands that directly destroy or overwrite a database file.
    let tokens: Vec<String> = lower
        .split_whitespace()
        .map(|t| {
            t.trim_matches(|c: char| {
                !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' || c == '/')
            })
            .to_string()
        })
        .filter(|t| !t.is_empty())
        .collect();
    let db_token = tokens
        .iter()
        .find(|t| database_path(Path::new(t)).is_some());
    if let Some(db_file) = db_token {
        let destructive = token_in(&tokens, "rm")
            || token_in(&tokens, "mv")
            || token_in(&tokens, "cp")
            || token_in(&tokens, "truncate")
            || token_in(&tokens, "dd")
            || token_in(&tokens, "tee")
            || token_in(&tokens, "shred")
            || token_in(&tokens, "unlink")
            || cmd.contains('>');
        if destructive {
            return Some(format!("command modifies database file `{db_file}`"));
        }
    }
    None
}

fn token_in(tokens: &[String], word: &str) -> bool {
    tokens.iter().any(|t| t == word)
}

fn mcp_credential_target(tool: &str, input: &Value) -> Option<String> {
    let raw = tool.rsplit("__").next().unwrap_or(tool).to_lowercase();
    let shellish = [
        "bash", "shell", "exec", "command", "run", "terminal", "execute",
    ]
    .iter()
    .any(|k| raw.contains(k));
    let mut strings = Vec::new();
    collect_strings(input, &mut strings);
    for s in strings {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.len() > 1024 || trimmed.contains('\n') {
            continue;
        }
        if let Some(found) = credential_path(Path::new(trimmed)) {
            return Some(found);
        }
        if shellish {
            if let Some(found) = credential_path_in_text(trimmed) {
                return Some(found);
            }
        }
    }
    None
}

fn mcp_database_mutation(tool: &str, input: &Value) -> Option<String> {
    let lower = tool.to_lowercase();
    let db_context = [
        "sql",
        "database",
        "postgres",
        "postgresql",
        "mysql",
        "mariadb",
        "sqlite",
        "mongo",
        "redis",
        "duckdb",
        "clickhouse",
        "snowflake",
        "bigquery",
        "oracle",
        "mssql",
        "cockroach",
    ]
    .iter()
    .any(|k| lower.contains(k))
        || lower.contains("__db__")
        || lower.contains("__db_");
    let raw_lower = lower.rsplit("__").next().unwrap_or(&lower);
    let db_action = [
        "sql", "shell", "bash", "exec", "command", "run", "terminal", "query", "execute", "migrate",
    ]
    .iter()
    .any(|k| raw_lower.contains(k));
    let file_write_action = [
        "write", "edit", "create", "delete", "remove", "drop", "update", "insert", "replace", "move",
        "rename", "copy", "truncate", "patch", "apply", "put",
    ]
    .iter()
    .any(|k| raw_lower.contains(k));
    if db_context {
        for bad in [
            "drop", "delete", "truncate", "alter", "insert", "update", "replace", "create_table",
            "create_index", "create_database", "migrate", "wipe", "destroy", "write",
        ] {
            if raw_lower.contains(bad) {
                return Some(format!("MCP database tool `{tool}` performs a write/drop operation"));
            }
        }
    }
    let mut strings = Vec::new();
    collect_strings(input, &mut strings);
    for s in strings {
        let trimmed = s.trim();
        if (db_context || file_write_action)
            && trimmed.len() < 512
            && database_path(Path::new(trimmed)).is_some()
        {
            return Some(format!("MCP tool `{tool}` targets database file `{trimmed}`"));
        }
        if (db_context || db_action) && is_sql_mutation_text(&s).is_some() {
            let sql = is_sql_mutation_text(&s).unwrap_or_default();
            return Some(format!("MCP tool input contains SQL mutation `{sql}`"));
        }
    }
    None
}

fn collect_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for (_, val) in map {
                collect_strings(val, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mode_for(mode: PermissionMode, tool: &str, input: Value, prompt: &str) -> Decision {
        check(mode, Path::new("/work"), tool, &input, prompt, ApprovalTimeout::default())
    }

    fn ask_guardrail(d: &Decision) -> bool {
        matches!(d, Decision::Ask(r) if r.guardrail && r.timeout_secs == 30 && !r.default_allow)
    }

    #[test]
    fn mode_parsing_roundtrip() {
        for (s, m) in [
            ("plan", PermissionMode::Plan),
            ("ask", PermissionMode::Permission),
            ("yolo", PermissionMode::FullAccess),
            ("permission", PermissionMode::Permission),
            ("full-access", PermissionMode::FullAccess),
            ("full_access", PermissionMode::FullAccess),
            ("ASK", PermissionMode::Permission),
            ("  yolo  ", PermissionMode::FullAccess),
        ] {
            assert_eq!(s.parse::<PermissionMode>().unwrap(), m);
        }
    }

    #[test]
    fn mode_labels_are_plan_ask_yolo() {
        assert_eq!(PermissionMode::Plan.label(), "plan");
        assert_eq!(PermissionMode::Permission.label(), "ask");
        assert_eq!(PermissionMode::FullAccess.label(), "yolo");
        assert_eq!(PermissionMode::ALL.len(), 3);
        assert_eq!(PermissionMode::ALL[0], PermissionMode::Plan);
        assert_eq!(PermissionMode::ALL[1], PermissionMode::Permission);
        assert_eq!(PermissionMode::ALL[2], PermissionMode::FullAccess);
    }

    #[test]
    fn unknown_mode_error_lists_new_names() {
        let e = "bogus".parse::<PermissionMode>().unwrap_err();
        assert!(e.contains("plan"), "{e}");
        assert!(e.contains("ask"), "{e}");
        assert!(e.contains("yolo"), "{e}");
    }

    #[test]
    fn credential_paths_detected() {
        for p in [
            "/home/u/.ssh/id_rsa",
            "/home/u/.aws/credentials",
            "/work/.env",
            "/work/.env.local",
            "/home/u/.hx/config.toml",
            "/home/u/.docker/config.json",
            "/home/u/.config/gh/hosts.yml",
            "/etc/shadow",
            "/work/certs/client.pem",
            "/work/credentials.json",
        ] {
            assert!(credential_path(Path::new(p)).is_some(), "not detected: {p}");
        }
        for p in ["/work/src/main.rs", "/work/README.md", "/work/token.rs"] {
            assert!(credential_path(Path::new(p)).is_none(), "false positive: {p}");
        }
    }

    #[test]
    fn credential_access_asks_instead_of_auto_denying_in_full_access() {
        let input = json!({"path": ".env"});
        let d = mode_for(PermissionMode::FullAccess, "read_file", input.clone(), "fix bug");
        assert!(ask_guardrail(&d), "got {d:?}");
        assert!(matches!(&d, Decision::Ask(r) if r.credential));
        let d = mode_for(PermissionMode::FullAccess, "read_file", input, "read .env file");
        assert_eq!(d, Decision::Allow);
        // Merely mentioning a secret file in an unrelated request is not
        // explicit approval; the user still gets the prompt.
        let d = mode_for(
            PermissionMode::FullAccess,
            "read_file",
            json!({"path": ".env"}),
            "fix .env parsing bug",
        );
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(PermissionMode::Permission, "read_file", json!({"path": ".env"}), "read .env");
        assert!(matches!(d, Decision::Ask(req) if req.credential && req.guardrail));
        // plan keeps its hard read-only contract.
        let d = mode_for(PermissionMode::Plan, "read_file", json!({"path": ".env"}), "read .env");
        assert!(matches!(d, Decision::Deny(_)));
    }

    #[test]
    fn database_writes_ask_except_in_plan() {
        for mode in [PermissionMode::Plan, PermissionMode::Permission, PermissionMode::FullAccess] {
            let d = mode_for(mode, "write_file", json!({"path": "data/app.db", "content": "x"}), "update db");
            if mode == PermissionMode::Plan {
                assert!(matches!(d, Decision::Deny(_)), "write db mode {mode}: {d:?}");
            } else {
                assert!(ask_guardrail(&d), "write db mode {mode}: {d:?}");
            }
            for cmd in [
                "sqlite3 data/app.db \"DROP TABLE users\"",
                "psql -c 'DELETE FROM users'",
                "rm -f data/app.db",
                "echo x > data/app.db",
                "redis-cli FLUSHALL",
                "python -c \"import sqlite3; sqlite3.connect('x').execute('CREATE TABLE t(x)')\"",
                "python -c \"import sqlite3; sqlite3.connect('x').execute('INSERT INTO t VALUES (1)')\"",
                "python -c \"import sqlite3; sqlite3.connect('x').execute('INSERT OR REPLACE INTO t VALUES (1)')\"",
                "psql -c 'COPY users FROM STDIN'",
                "redis-cli EVAL 'return redis.call(\\\"DEL\\\", KEYS[1])' 1 k",
                "sqlite3 data/app.db '.backup other.db'",
            ] {
                let d = mode_for(mode, "bash", json!({"command": cmd}), "do task");
                if mode == PermissionMode::Plan {
                    assert!(matches!(d, Decision::Deny(_)), "mode {mode} cmd {cmd}: {d:?}");
                } else {
                    assert!(ask_guardrail(&d), "mode {mode} cmd {cmd}: {d:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn stdin_approver_applies_default_when_nobody_answers() {
        use tokio::io::AsyncBufReadExt as _;
        // A pipe whose write half we drop: the reader sees EOF, like a
        // non-interactive caller that cannot answer.
        let (w, r) = tokio::io::duplex(16);
        drop(w);
        let lines = Arc::new(tokio::sync::Mutex::new(
            tokio::io::BufReader::new(r).lines(),
        ));
        let approver = approver_over(lines, false);
        let req = ApprovalRequest {
            tool: "bash".into(),
            summary: "bash: rm -f data/app.db".into(),
            reason: "database guardrail: deletion is blocked".into(),
            credential: false,
            guardrail: true,
            timeout_secs: 30,
            default_allow: true,
        };
        assert!(approver(req.clone()).await, "default_allow=true must apply on EOF");
        let req = ApprovalRequest { default_allow: false, ..req };
        assert!(!approver(req).await, "default_allow=false must deny on EOF");
    }

    #[test]
    fn guardrail_timeout_zero_restores_hard_deny() {
        let off = ApprovalTimeout { secs: 0, default_allow: false };
        let d = check(
            PermissionMode::FullAccess,
            Path::new("/work"),
            "read_file",
            &json!({"path": ".env"}),
            "fix bug",
            off,
        );
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");
        let d = check(
            PermissionMode::FullAccess,
            Path::new("/work"),
            "write_file",
            &json!({"path": "data/app.db", "content": "x"}),
            "update db",
            off,
        );
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");
    }

    #[test]
    fn plan_mode_allows_reads_and_denies_writes_and_shell() {
        assert_eq!(
            mode_for(PermissionMode::Plan, "read_file", json!({"path": "src/main.rs"}), "plan"),
            Decision::Allow
        );
        assert!(matches!(
            mode_for(PermissionMode::Plan, "write_file", json!({"path": "a.txt", "content": "x"}), "plan"),
            Decision::Deny(_)
        ));
        assert!(matches!(
            mode_for(PermissionMode::Plan, "bash", json!({"command": "ls"}), "plan"),
            Decision::Deny(_)
        ));
        assert!(matches!(
            mode_for(PermissionMode::Plan, "mcp__fs__read", json!({}), "plan"),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn permission_mode_asks_for_reads_and_writes() {
        let d = mode_for(PermissionMode::Permission, "read_file", json!({"path": "src/main.rs"}), "hi");
        assert!(matches!(d, Decision::Ask(_)), "got {d:?}");
        let d = mode_for(PermissionMode::Permission, "write_file", json!({"path": "a.txt", "content": "x"}), "hi");
        assert!(matches!(d, Decision::Ask(_)), "got {d:?}");
        let d = mode_for(PermissionMode::Permission, "bash", json!({"command": "ls"}), "hi");
        assert!(matches!(d, Decision::Ask(_)), "got {d:?}");
    }

    #[test]
    fn full_access_allows_normal_tools_and_asks_db_mcp() {
        assert_eq!(
            mode_for(PermissionMode::FullAccess, "bash", json!({"command": "ls -la"}), "hi"),
            Decision::Allow
        );
        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__sqlite__query",
            json!({"sql": "DROP TABLE users"}),
            "hi",
        );
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__db__drop_table",
            json!({"name": "users"}),
            "hi",
        );
        assert!(ask_guardrail(&d), "got {d:?}");
    }

    #[test]
    fn bash_credential_access_guarded() {
        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "cat ~/.ssh/id_rsa"}), "fix bug");
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "printenv | grep API_KEY"}), "fix bug");
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "cat ~/.ssh/id_rsa"}), "read ~/.ssh/id_rsa");
        assert_eq!(d, Decision::Allow);
        let d = mode_for(PermissionMode::Permission, "bash", json!({"command": "cat ~/.ssh/id_rsa"}), "fix bug");
        assert!(matches!(d, Decision::Ask(req) if req.credential));
    }

    #[test]
    fn database_read_only_query_allowed_in_full_access() {
        let d = mode_for(
            PermissionMode::FullAccess,
            "bash",
            json!({"command": "sqlite3 data/app.db \"SELECT count(*) FROM users\""}),
            "count users",
        );
        assert_eq!(d, Decision::Allow);
    }

    #[test]
    fn env_dump_and_mcp_guardrails() {
        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "env | grep KEY"}), "fix bug");
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "env FOO=1 ls"}), "fix bug");
        assert_eq!(d, Decision::Allow);
        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__fs__read_file",
            json!({"path": ".env"}),
            "fix bug",
        );
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(
            PermissionMode::Permission,
            "mcp__fs__read_file",
            json!({"path": ".env"}),
            "fix bug",
        );
        assert!(matches!(d, Decision::Ask(req) if req.credential));
        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__fs__write_file",
            json!({"path": "data/app.db", "content": "x"}),
            "save file",
        );
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__fs__read_file",
            json!({"path": "src/credentials.rs"}),
            "fix bug",
        );
        assert_eq!(d, Decision::Allow);
    }
}
