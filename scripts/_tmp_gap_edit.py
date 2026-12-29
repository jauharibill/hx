#!/usr/bin/env python3
"""Close the non-interactive gap: when there is nobody to ask (serve, or stdin
EOF), a guardrail hit resolves to the configured ask_default instead of an
unconditional deny, and the denial message names the reason."""
import pathlib

p = pathlib.Path("src/guard.rs")
t = p.read_text()
old = '''                    Ok(_) => None,
                }
            } else {'''
new = '''                    // stdin closed: nobody can answer either.
                    Ok(_) => return req.default_allow,
                }
            } else {'''
assert t.count(old) == 1, "guard EOF"
t = t.replace(old, new)
p.write_text(t)

p = pathlib.Path("src/agent.rs")
t = p.read_text()
old = '''                            None => false,
                        };'''
new = '''                            // Non-interactive (e.g. `hx serve`): nobody to ask,
                            // so a guardrail hit takes the configured default.
                            None => {
                                if req.guardrail {
                                    req.default_allow
                                } else {
                                    false
                                }
                            }
                        };'''
assert t.count(old) == 1, "agent no-approver"
t = t.replace(old, new)
p.write_text(t)
print("ok")
