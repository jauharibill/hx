#!/usr/bin/env python3
"""The timeout tests must not name the guarded path in the user prompt:
`explicitly_requested()` would allow it silently and no prompt would happen."""
import pathlib

p = pathlib.Path("src/agent.rs")
t = p.read_text()

old = '''            .turn_with(&mut history, "read .env", &mut |_| {}, Some(&slow))'''
new = '''            .turn_with(&mut history, "summarise the repo config", &mut |_| {}, Some(&slow))'''
n = t.count(old)
assert n == 2, f"expected 2 call sites, got {n}"
t = t.replace(old, new)

# make the assertions precise so a silent Allow can never pass the deny case
old = '''        assert!(denied, "an unanswered guardrail prompt must deny by default");'''
new = '''        assert!(denied, "an unanswered guardrail prompt must deny by default");
        let allowed = history.iter().any(|m| m.parts.iter().any(|p| matches!(
            p,
            Part::ToolResult { content, is_error: false, .. } if content.contains("SECRET=1")
        )));
        assert!(!allowed, "the guarded read must not have run without approval");'''
assert t.count(old) == 1
t = t.replace(old, new)

p.write_text(t)
print("ok")
