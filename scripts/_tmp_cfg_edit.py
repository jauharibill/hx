#!/usr/bin/env python3
"""config.rs: add guardrails.ask_timeout_secs + guardrails.ask_default."""
import pathlib

p = pathlib.Path("src/config.rs")
t = p.read_text()

old_tpl = '''[guardrails]
# plan = planning only (default): read/research, no writes, shell, or MCP
# ask  = ask before every write/access
# yolo = no approval prompts; credential + database guardrails still enforced
mode = "plan"
'''
new_tpl = '''[guardrails]
# plan = planning only (default): read/research, no writes, shell, or MCP
# ask  = ask before every write/access
# yolo = no approval prompts for normal tools; a hard guardrail hit (secrets,
#        database writes) asks instead of auto-denying
mode = "plan"
ask_timeout_secs = 30               # seconds an unanswered guardrail prompt waits; 0 = hard-deny again
ask_default = "deny"                # what to do when nobody answers: deny | allow
'''
assert t.count(old_tpl) == 1, "template block"
t = t.replace(old_tpl, new_tpl)

old_struct = '''#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GuardrailsSection {
    #[serde(deserialize_with = "crate::guard::deserialize_permission_mode")]
    pub mode: PermissionMode,
}

impl Default for GuardrailsSection {
    fn default() -> Self {
        GuardrailsSection { mode: PermissionMode::Plan }
    }
}
'''
new_struct = '''/// What an unanswered guardrail prompt resolves to.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AskDefault {
    /// Nobody answered => the guarded action stays denied (safest).
    #[default]
    Deny,
    /// Nobody answered => the guarded action runs.
    Allow,
}

impl AskDefault {
    pub fn is_allow(self) -> bool {
        self == AskDefault::Allow
    }
}

impl std::str::FromStr for AskDefault {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "deny" | "no" | "block" => Ok(AskDefault::Deny),
            "allow" | "yes" => Ok(AskDefault::Allow),
            other => Err(format!("unknown ask_default `{other}` (use deny or allow)")),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GuardrailsSection {
    #[serde(deserialize_with = "crate::guard::deserialize_permission_mode")]
    pub mode: PermissionMode,
    /// Seconds an unanswered *guardrail* prompt waits before `ask_default`
    /// decides. Ordinary `ask`-mode prompts (plain writes/reads) ignore it.
    /// 0 restores the old behaviour: guardrail hits are denied outright.
    pub ask_timeout_secs: u64,
    /// Outcome of a guardrail prompt nobody answered in time.
    pub ask_default: AskDefault,
}

impl Default for GuardrailsSection {
    fn default() -> Self {
        GuardrailsSection {
            mode: PermissionMode::Plan,
            ask_timeout_secs: 30,
            ask_default: AskDefault::Deny,
        }
    }
}
'''
assert t.count(old_struct) == 1, "struct block"
t = t.replace(old_struct, new_struct)
print("stale ctor refs:", t.count("GuardrailsSection { mode: PermissionMode::Plan }"))

p.write_text(t)
print("config.rs written")
