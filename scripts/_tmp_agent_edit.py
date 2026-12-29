#!/usr/bin/env python3
"""agent.rs: thread the guardrail timeout policy into the Agent and race the
approval against it, so a guardrail hit asks the user and falls back to the
configured default when nobody answers."""
import pathlib

p = pathlib.Path("src/agent.rs")
t = p.read_text()

NEW_ASK = '''                    Decision::Ask(req) => {
                        // A guardrail prompt is bounded: if nobody answers
                        // within `[guardrails] ask_timeout_secs`, the
                        // configured `ask_default` decides. Ordinary
                        // permission asks keep waiting for the user.
                        let mut timed_out = false;
                        let approved = match approver {
                            Some(approver) => {
                                let fut = approver(req.clone());
                                if req.guardrail && req.timeout_secs > 0 {
                                    tokio::select! {
                                        approved = fut => approved,
                                        _ = tokio::time::sleep(
                                            std::time::Duration::from_secs(req.timeout_secs)
                                        ) => {
                                            timed_out = true;
                                            req.default_allow
                                        }
                                    }
                                } else {
                                    fut.await
                                }
                            }
                            None => false,
                        };
                        if approved {
                            self.tools.execute(name, input, self.allow_shell).await
                        } else {
                            let what = if req.credential { "credential access" } else { "tool access" };
                            let content = if req.guardrail {
                                let tail = if timed_out {
                                    format!(
                                        " (no answer within {}s, so the configured ask_default denied it)",
                                        req.timeout_secs
                                    )
                                } else {
                                    String::new()
                                };
                                format!(
                                    "guardrail: {what} for `{name}` was denied{tail}. Do not retry it or work around it; tell the user what was blocked and let them re-run with approval."
                                )
                            } else {
                                format!(
                                    "guardrail: {what} for `{name}` was not approved (ask permission). Ask the user to approve it, or to switch to yolo permission (`/permissions yolo` in chat, `--mode yolo` on the command line)."
                                )
                            };
                            ToolResult { content, is_error: true }
                        }
                    }'''

subs = [
    # 1. field
    ('''    allow_shell: bool,
    mode: PermissionMode,''',
     '''    allow_shell: bool,
    mode: PermissionMode,
    /// Timeout policy for guardrail approval prompts (the actions that used
    /// to be automatic denials). Applied in `run_turn`.
    guard_timeout: guard::ApprovalTimeout,'''),
    # 2. constructor default
    ('''            allow_shell,
            mode: PermissionMode::Plan,''',
     '''            allow_shell,
            mode: PermissionMode::Plan,
            guard_timeout: guard::ApprovalTimeout::default(),'''),
    # 3. builder
    ('''    pub fn with_mode(mut self, mode: PermissionMode) -> Self {
        self.mode = mode;
        self
    }''',
     '''    pub fn with_mode(mut self, mode: PermissionMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set the guardrail approval timeout (see `[guardrails]` in the config).
    pub fn with_guard_timeout(mut self, timeout: guard::ApprovalTimeout) -> Self {
        self.guard_timeout = timeout;
        self
    }'''),
    # 4. pass the policy to the checker
    ('''                let res = match guard::check(self.mode, &self.tools.workdir, name, input, user_input) {''',
     '''                let res = match guard::check(
                    self.mode,
                    &self.tools.workdir,
                    name,
                    input,
                    user_input,
                    self.guard_timeout,
                ) {'''),
    # 5. race the approver against the guardrail deadline
    ('''                    Decision::Ask(req) => {
                        let approved = match approver {
                            Some(approver) => approver(req.clone()).await,
                            None => false,
                        };
                        if approved {
                            self.tools.execute(name, input, self.allow_shell).await
                        } else {
                            let what = if req.credential { "credential access" } else { "tool access" };
                            ToolResult {
                                content: format!(
                                    "guardrail: {what} for `{name}` was not approved (ask permission). Ask the user to approve it, or to switch to yolo permission (`/permissions yolo` in chat, `--mode yolo` on the command line)."
                                ),
                                is_error: true,
                            }
                        }
                    }''', NEW_ASK),
]

for old, new in subs:
    n = t.count(old)
    if n != 1:
        raise SystemExit(f"expected 1 match, got {n} for:\n{old[:200]}")
    t = t.replace(old, new)

p.write_text(t)
print("agent.rs written")
