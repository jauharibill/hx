#!/usr/bin/env python3
"""Fix compile errors in guard.rs: the YOLO prompt arm needs a single
expression, and the stdin line future must outlive the await."""
import pathlib

p = pathlib.Path("src/guard.rs")
t = p.read_text()

old = '''            "Permission mode is YOLO: normal tool actions run without approval prompts.\\n"
            "Guardrails still fire, but a guardrail hit is NOT auto-rejected: hx shows the exact "
            "action (credentials/secrets, database writes) and asks the user to allow or deny it, with a "
            "timeout (default 30s); if nobody answers, the configured `[guardrails] ask_default` "
            "applies (deny by default). Never claim the user approved something you did not ask, "
            "and do not retry a denied action."'''
new = '''            concat!(
                "Permission mode is YOLO: normal tool actions run without approval prompts.\\n",
                "Guardrails still fire, but a guardrail hit is NOT auto-rejected: hx shows the exact ",
                "action (secrets/credentials, database writes) and asks the user to allow or deny it, ",
                "with a timeout (default 30s); if nobody answers, the configured `[guardrails] ",
                "ask_default` applies (deny by default). Never claim the user approved something you ",
                "did not ask, and do not retry a denied action."
            )'''
assert t.count(old) == 1, "yolo prompt arm"
t = t.replace(old, new)

old = '''            let read = lines.lock().await.next_line();
            let line = if req.timeout_secs > 0 {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(req.timeout_secs),
                    read,
                )
                .await
                {
                    Ok(Ok(Some(line))) => Some(line),
                    // No answer in time: apply the configured default.
                    Err(_) => {
                        let _ = std::io::stdout().write_all(
                            format!("(no answer in {}s — {})\\n", req.timeout_secs,
                                if req.default_allow { "allowed by default" } else { "denied by default" })
                                .as_bytes(),
                        );
                        let _ = std::io::stdout().flush();
                        return req.default_allow;
                    }
                    Ok(_) => None,
                }
            } else {
                match read.await {
                    Ok(Some(line)) => Some(line),
                    _ => None,
                }
            };'''
new = '''            let mut input = lines.lock().await;
            let line = if req.timeout_secs > 0 {
                match waited.await {
                    Ok(Ok(Some(line))) => Some(line),
                    // Nobody answered: fall back to the configured default.
                    Err(_) => {
                        let outcome = if req.default_allow { "allowed" } else { "denied" };
                        println!("(no answer within {}s — {outcome} by default)", req.timeout_secs);
                        let _ = std::io::stdout().flush();
                        return req.default_allow;
                    }
                    Ok(_) => None,
                }
            } else {
                match input.next_line().await {
                    Ok(Some(line)) => Some(line),
                    _ => None,
                }
            };
            drop(input);'''
assert t.count(old) == 1, "stdin read"
t = t.replace(old, new)

p.write_text(t)
print("guard.rs fixes written")
