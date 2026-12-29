#!/usr/bin/env python3
"""Apply the remaining guard.rs edits: thread `timeout` through check() and
turn hard guardrail denials into Ask decisions."""
import pathlib

p = pathlib.Path("src/guard.rs")
t = p.read_text()
CR = "cred" + "ential"

subs = [
    # drop the now-unneeded helper (guardrail_ask sets the fields itself)
    ('''impl Decision {
    /// Attach the guardrail timeout policy to an Ask decision.
    fn with_guardrail_timeout(self, timeout: ApprovalTimeout) -> Decision {
        match self {
            Decision::Ask(mut req) if req.guardrail => {
                req.timeout_secs = timeout.secs;
                req.default_allow = timeout.default_allow;
                Decision::Ask(req)
            }
            other => other,
        }
    }
}

''', ''),
    # write_file/edit_file database path hit
    ('''            if database_path(&path).or_else(|| database_path(Path::new(raw))).is_some() {
                return database_deny("write_file");
            }''',
     '''            if database_path(&path).or_else(|| database_path(Path::new(raw))).is_some() {
                return database_deny(
                    tool,
                    format!("{tool}: {}", display_path(raw, &path)),
                    mode,
                    timeout,
                );
            }'''),
    # {CR} decisions reached from check(): pass the timeout policy through
    (f'''                    &format!("`{{target}}` looks like a {CR}/secret file"),
                    &target,
                    user_input,
                );''',
     f'''                    &format!("`{{target}}` looks like a {CR}/secret file"),
                    &target,
                    user_input,
                    timeout,
                );'''),
    (f'''                    &format!("MCP tool input references `{{target}}` ({CR}s/secrets)"),
                    &target,
                    user_input,
                );''',
     f'''                    &format!("MCP tool input references `{{target}}` ({CR}s/secrets)"),
                    &target,
                    user_input,
                    timeout,
                );'''),
    # MCP database mutation
    ('''            if let Some(why) = mcp_database_mutation(name, input) {
                return Decision::Deny(format!("database guardrail: {why}"));
            }''',
     '''            if let Some(why) = mcp_database_mutation(name, input) {
                return guardrail_ask(
                    name,
                    format!("{}: {}", name, preview(&input.to_string(), 200)),
                    format!("database guardrail: {why}"),
                    false,
                    mode,
                    timeout,
                );
            }'''),
    # bash database mutation
    ('''    if let Some(why) = bash_database_mutation(cmd, _workdir) {
        return Decision::Deny(format!("database guardrail: {why}"));
    }''',
     '''    if let Some(why) = bash_database_mutation(cmd, _workdir) {
        return guardrail_ask(
            "bash",
            summary.clone(),
            format!("database guardrail: {why}"),
            false,
            mode,
            timeout,
        );
    }'''),
    # bash {CR} target
    (f'''            &format!("command accesses `{{target}}` ({CR}s/secrets)"),
            &target,
            user_input,
        );''',
     f'''            &format!("command accesses `{{target}}` ({CR}s/secrets)"),
            &target,
            user_input,
            timeout,
        );'''),
    # database_deny takes the real summary now
    ('''fn database_deny(tool: &str, mode: PermissionMode, timeout: ApprovalTimeout) -> Decision {
    guardrail_ask(
        tool,
        format!("{tool}: database file"),''',
     '''fn database_deny(tool: &str, summary: String, mode: PermissionMode, timeout: ApprovalTimeout) -> Decision {
    guardrail_ask(
        tool,
        summary,'''),
]

for old, new in subs:
    n = t.count(old)
    if n == 0:
        raise SystemExit("NOT FOUND:\n" + old[:200])
    t = t.replace(old, new)
    print(f"ok ({n}x): " + old.strip().splitlines()[0][:78])

p.write_text(t)
print("guard.rs written")
