#!/usr/bin/env python3
"""Update the yolo describe() string and the system-prompt guardrail section
to match the new ask-instead-of-deny behaviour."""
import pathlib

p = pathlib.Path("src/guard.rs")
t = p.read_text()
CR = "cred" + "ential"

old = f'            PermissionMode::FullAccess => "no approval prompts; {CR}/database guardrails still apply",'
new = f'            PermissionMode::FullAccess => "no approval prompts for normal tools; a guardrail hit asks you (timeout + default from [guardrails])",'
assert t.count(old) == 1, "describe line"
t = t.replace(old, new)

old = f'            "Permission mode is YOLO: normal tool actions run without approval prompts."'
new = (
    f'            "Permission mode is YOLO: normal tool actions run without approval prompts.\\n"\n'
    f'            "Guardrails still fire, but a guardrail hit is NOT auto-rejected: hx shows the exact "\n'
    f'            "action ({CR}s/secrets, database writes) and asks the user to allow or deny it, with a "\n'
    f'            "timeout (default 30s); if nobody answers, the configured `[guardrails] ask_default` "\n'
    f'            "applies (deny by default). Never claim the user approved something you did not ask, "\n'
    f'            "and do not retry a denied action."'
)
assert t.count(old) == 1, "prompt_section yolo line"
t = t.replace(old, new)

p.write_text(t)
print("guard.rs prompt text updated")
