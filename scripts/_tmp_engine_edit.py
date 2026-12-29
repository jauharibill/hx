#!/usr/bin/env python3
"""engine.rs + main.rs: plumb the guardrail timeout config to the Agent and
let the CLI override it with --ask-timeout / --ask-default."""
import pathlib

# ---- engine.rs ----
p = pathlib.Path("src/engine.rs")
t = p.read_text()
old = '''        let mode = self.mode();
        let mut system = default_system'''
new = '''        let mode = self.mode();
        let guard_timeout = guard::ApprovalTimeout::from_cfg(&self.cfg.guardrails);
        let mut system = default_system'''
assert t.count(old) == 1, "engine: mode line"
t = t.replace(old, new)

old = '''        .with_mode(mode)
        .with_image_history_keep'''
new = '''        .with_mode(mode)
        .with_guard_timeout(guard_timeout)
        .with_image_history_keep'''
assert t.count(old) == 1, "engine: with_mode"
t = t.replace(old, new)
p.write_text(t)
print("engine.rs written")

# ---- main.rs ----
p = pathlib.Path("src/main.rs")
t = p.read_text()
print(t[:0])  # noop
old = '''    let lines = Arc::new(tokio::sync::Mutex::new(tokio::io::BufReader::new(tokio::io::stdin()).lines()));
    let approver = guard::interactive_approver(lines, false);'''
assert t.count(old) == 1, "main: approver"
p.write_text(t)
print("main.rs left for manual arg wiring")
