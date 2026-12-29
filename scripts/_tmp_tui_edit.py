#!/usr/bin/env python3
"""tui.rs: countdown + default-on-expiry for guardrail approval prompts."""
import pathlib

p = pathlib.Path("src/tui.rs")
t = p.read_text()

# --- 1. run_turn approval arm
old = '''                    if req.credential {
                        q.push_str("\\nWARNING: this looks like credentials/secrets — approve only if you explicitly asked for it.");
                    }
                    // The question must not hide reply text still being typed out.
                    self.transcript.flush_stream();
                    let approved = self.read_approval(&q).await?;'''
new = '''                    if req.credential {
                        q.push_str("\\nWARNING: this looks like credentials/secrets — approve only if you explicitly asked for it.");
                    }
                    if req.guardrail {
                        q.push_str("\\nThis action hit a hard guardrail — it stays blocked unless you allow it here.");
                    }
                    // Guardrail prompts expire; the configured default decides.
                    let deadline = if req.guardrail && req.timeout_secs > 0 {
                        q.push_str(&format!(
                            "\\nNo answer within {}s ⇒ {}.",
                            req.timeout_secs,
                            if req.default_allow { "allow" } else { "deny" }
                        ));
                        Some(Instant::now() + std::time::Duration::from_secs(req.timeout_secs))
                    } else {
                        None
                    };
                    // The question must not hide reply text still being typed out.
                    self.transcript.flush_stream();
                    let approved = self.read_approval(&q, deadline, req.default_allow).await?;'''
assert t.count(old) == 1, "run_turn arm"
t = t.replace(old, new)

# --- 2. read_approval head
old = '''    async fn read_approval(&mut self, question: &str) -> Result<bool> {
        let mut buf = String::new();
        self.draw(&approval_prompt(&buf), Some(question))?;'''
new = '''    async fn read_approval(
        &mut self,
        question: &str,
        deadline: Option<Instant>,
        default_allow: bool,
    ) -> Result<bool> {
        let mut buf = String::new();
        self.draw(&approval_prompt(&buf, deadline), Some(question))?;'''
assert t.count(old) == 1, "read_approval head"
t = t.replace(old, new)

# --- 3. Enter key: empty input takes the displayed default
old = '''                        (KeyCode::Enter, _) => {
                            let yes = matches!(buf.trim().to_ascii_lowercase().as_str(), "y" | "yes" | "ya");
                            self.draw("›", None)?;
                            return Ok(yes);
                        }'''
new = '''                        (KeyCode::Enter, _) => {
                            let a = buf.trim().to_ascii_lowercase();
                            // Empty Enter takes the configured default when
                            // this is a timed (guardrail) prompt.
                            let yes = if a.is_empty() && deadline.is_some() {
                                default_allow
                            } else {
                                matches!(a.as_str(), "y" | "yes" | "ya")
                            };
                            self.draw("›", None)?;
                            return Ok(yes);
                        }'''
assert t.count(old) == 1, "enter key"
t = t.replace(old, new)

# --- 4. redraw after keypress
old = '''                    self.draw(&approval_prompt(&buf), Some(question))?;
                }
                _ = tokio::time::sleep(TICK) => {
                    self.spinner += 1;
                    self.draw(&approval_prompt(&buf), Some(question))?;
                }'''
new = '''                    if deadline.is_some_and(|at| Instant::now() >= at) {
                        self.draw("›", None)?;
                        return Ok(default_allow);
                    }
                    self.draw(&approval_prompt(&buf, deadline), Some(question))?;
                }
                _ = tokio::time::sleep(TICK) => {
                    self.spinner += 1;
                    if let Some(at) = deadline {
                        if Instant::now() >= at {
                            // Nobody answered in time: configured default wins.
                            self.draw("›", None)?;
                            return Ok(default_allow);
                        }
                    }
                    self.draw(&approval_prompt(&buf, deadline), Some(question))?;
                }'''
assert t.count(old) == 1, "tick arm"
t = t.replace(old, new)

# --- 5. prompt shows remaining seconds when timed
old = '''fn approval_prompt(buf: &str) -> String {
    format!("Allow? [y/N] › {buf}")
}'''
new = '''fn approval_prompt(buf: &str, deadline: Option<Instant>) -> String {
    match deadline {
        Some(at) => {
            let left = at.saturating_duration_since(Instant::now()).as_secs();
            format!("Allow? [y/N] ({left}s) › {buf}")
        }
        None => format!("Allow? [y/N] › {buf}"),
    }
}'''
assert t.count(old) == 1, "approval_prompt"
t = t.replace(old, new)

p.write_text(t)
print("tui.rs written")
