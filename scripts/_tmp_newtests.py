#!/usr/bin/env python3
"""Add tests: guardrail prompt timeout falls back to ask_default in the agent,
and the new [guardrails] keys parse + default correctly."""
import pathlib

# ---------- agent.rs ----------
p = pathlib.Path("src/agent.rs")
t = p.read_text()
anchor = '''    #[test]
    fn repair_drops_orphan_tool_results_and_unanswered_calls() {'''
assert t.count(anchor) == 1

new_tests = '''    #[tokio::test]
    async fn guardrail_prompt_timeout_denies_by_default() {
        let dir = std::env::temp_dir().join(format!("hx-guard-to-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        let tools = ToolRegistry::new(
            vec!["read_file".into()],
            dir.clone(),
            crate::config::Limits::default(),
        );
        let provider = Arc::new(MockProvider::new(vec![
            vec![
                StreamEvent::ToolUse {
                    id: "c1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({"path": ".env"}),
                },
                StreamEvent::Done(Usage::default()),
            ],
            vec![StreamEvent::Text("done".into()), StreamEvent::Done(Usage::default())],
        ]));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 2, 100, 80_000)
            .with_mode(PermissionMode::FullAccess)
            .with_guard_timeout(guard::ApprovalTimeout { secs: 1, default_allow: false });
        // An approver that never answers.
        let slow: Approver = Arc::new(|_req| Box::pin(async { tokio::time::sleep(std::time::Duration::from_secs(30)).await; true }));
        let mut history = Vec::new();
        agent
            .turn_with(&mut history, "read .env", &mut |_| {}, Some(&slow))
            .await
            .unwrap();
        let denied = history.iter().any(|m| m.parts.iter().any(|p| matches!(
            p,
            Part::ToolResult { content, is_error: true, .. }
                if content.contains("guardrail") && content.contains("no answer within 1s")
        )));
        assert!(denied, "an unanswered guardrail prompt must deny by default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn guardrail_prompt_timeout_applies_ask_default_allow() {
        let dir = std::env::temp_dir().join(format!("hx-guard-ta-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        let tools = ToolRegistry::new(
            vec!["read_file".into()],
            dir.clone(),
            crate::config::Limits::default(),
        );
        let provider = Arc::new(MockProvider::new(vec![
            vec![
                StreamEvent::ToolUse {
                    id: "c1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({"path": ".env"}),
                },
                StreamEvent::Done(Usage::default()),
            ],
            vec![StreamEvent::Text("done".into()), StreamEvent::Done(Usage::default())],
        ]));
        let agent = Agent::new(provider, "m".into(), "sys".into(), tools, false, 2, 100, 80_000)
            .with_mode(PermissionMode::FullAccess)
            .with_guard_timeout(guard::ApprovalTimeout { secs: 1, default_allow: true });
        let slow: Approver = Arc::new(|_req| Box::pin(async { tokio::time::sleep(std::time::Duration::from_secs(30)).await; false }));
        let mut history = Vec::new();
        agent
            .turn_with(&mut history, "read .env", &mut |_| {}, Some(&slow))
            .await
            .unwrap();
        // ask_default = allow => the file is read even though nobody answered.
        let read = history.iter().any(|m| m.parts.iter().any(|p| matches!(
            p,
            Part::ToolResult { content, is_error: false, .. } if content.contains("SECRET=1")
        )));
        assert!(read, "ask_default=allow must run the guarded action on timeout");
        let _ = std::fs::remove_dir_all(&dir);
    }

'''
t = t.replace(anchor, new_tests + anchor)
p.write_text(t)
print("agent tests added")

# ---------- config.rs ----------
p = pathlib.Path("src/config.rs")
t = p.read_text()
anchor = '''    #[test]
    fn parses_guardrails_mode() {'''
assert t.count(anchor) == 1, "config anchor"
new_test = '''    #[test]
    fn guardrail_ask_timeout_defaults_and_overrides() {
        // Defaults: 30 seconds, deny on no answer.
        let c: Config = toml::from_str("[guardrails]\\nmode = \\"yolo\\"\\n").unwrap();
        assert_eq!(c.guardrails.ask_timeout_secs, 30);
        assert!(!c.guardrails.ask_default.is_allow());
        // The shipped template parses and carries both keys.
        let template: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert_eq!(template.guardrails.ask_timeout_secs, 30);
        assert_eq!(template.guardrails.ask_default, AskDefault::Deny);
        // Explicit values, both spellings of the default.
        let c: Config = toml::from_str(
            "[guardrails]\\nmode = \\"yolo\\"\\nask_timeout_secs = 5\\nask_default = \\"allow\\"\\n",
        )
        .unwrap();
        assert_eq!(c.guardrails.ask_timeout_secs, 5);
        assert!(c.guardrails.ask_default.is_allow());
        let c: Config = toml::from_str("[guardrails]\\nask_timeout_secs = 0\\n").unwrap();
        assert_eq!(c.guardrails.ask_timeout_secs, 0);
        assert!(toml::from_str::<Config>("[guardrails]\\nask_default = \\"maybe\\"\\n").is_err());
        // The timeout policy the guard sees.
        let off: Config = toml::from_str("[guardrails]\\nask_timeout_secs = 0\\n").unwrap();
        let t = crate::guard::ApprovalTimeout::from_cfg(&off.guardrails);
        assert_eq!(t.secs, 0);
        assert!(!t.default_allow);
    }

'''
t = t.replace(anchor, new_test + anchor)
p.write_text(t)
print("config test added")
