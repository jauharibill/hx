#!/usr/bin/env python3
"""guard.rs tests: guardrail hits now Ask (with timeout fields) instead of
hard-denying in ask/yolo; plan still denies outright."""
import pathlib

p = pathlib.Path("src/guard.rs")
t = p.read_text()

subs = [
    # harness: default 30s/deny policy, like the config default
    ('''    fn mode_for(mode: PermissionMode, tool: &str, input: Value, prompt: &str) -> Decision {
        check(mode, Path::new("/work"), tool, &input, prompt)
    }''',
     '''    fn mode_for(mode: PermissionMode, tool: &str, input: Value, prompt: &str) -> Decision {
        check(mode, Path::new("/work"), tool, &input, prompt, ApprovalTimeout::default())
    }

    fn ask_guardrail(d: &Decision) -> bool {
        matches!(d, Decision::Ask(r) if r.guardrail && r.timeout_secs == 30 && !r.default_allow)
    }'''),

    # yolo secret reads: was Deny, now a guardrail prompt
    ('''    #[test]
    fn credential_access_is_never_silent_in_full_access() {
        let input = json!({"path": ".env"});
        let d = mode_for(PermissionMode::FullAccess, "read_file", input.clone(), "fix bug");
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");
        let d = mode_for(PermissionMode::FullAccess, "read_file", input, "read .env file");
        assert_eq!(d, Decision::Allow);
        // Merely mentioning a credential file in an unrelated request is not explicit permission.
        let d = mode_for(
            PermissionMode::FullAccess,
            "read_file",
            json!({"path": ".env"}),
            "fix .env parsing bug",
        );
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");
        let d = mode_for(PermissionMode::Permission, "read_file", json!({"path": ".env"}), "read .env");
        assert!(matches!(d, Decision::Ask(req) if req.credential));
        let d = mode_for(PermissionMode::Plan, "read_file", json!({"path": ".env"}), "read .env");
        assert!(matches!(d, Decision::Deny(_)));
    }''',
     '''    #[test]
    fn credential_access_asks_instead_of_auto_denying_in_full_access() {
        let input = json!({"path": ".env"});
        let d = mode_for(PermissionMode::FullAccess, "read_file", input.clone(), "fix bug");
        assert!(ask_guardrail(&d), "got {d:?}");
        assert!(matches!(&d, Decision::Ask(r) if r.credential));
        let d = mode_for(PermissionMode::FullAccess, "read_file", input, "read .env file");
        assert_eq!(d, Decision::Allow);
        // Merely mentioning a secret file in an unrelated request is not
        // explicit approval; the user still gets the prompt.
        let d = mode_for(
            PermissionMode::FullAccess,
            "read_file",
            json!({"path": ".env"}),
            "fix .env parsing bug",
        );
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(PermissionMode::Permission, "read_file", json!({"path": ".env"}), "read .env");
        assert!(matches!(d, Decision::Ask(req) if req.credential && req.guardrail));
        // plan keeps its hard read-only contract.
        let d = mode_for(PermissionMode::Plan, "read_file", json!({"path": ".env"}), "read .env");
        assert!(matches!(d, Decision::Deny(_)));
    }'''),

    # database mutations: ask in ask/yolo, deny in plan
    ('''    #[test]
    fn database_writes_blocked_in_all_modes() {
        for mode in [PermissionMode::Plan, PermissionMode::Permission, PermissionMode::FullAccess] {
            let d = mode_for(mode, "write_file", json!({"path": "data/app.db", "content": "x"}), "update db");
            assert!(matches!(d, Decision::Deny(_)), "write db mode {mode}: {d:?}");''',
     '''    #[test]
    fn database_writes_ask_except_in_plan() {
        for mode in [PermissionMode::Plan, PermissionMode::Permission, PermissionMode::FullAccess] {
            let d = mode_for(mode, "write_file", json!({"path": "data/app.db", "content": "x"}), "update db");
            if mode == PermissionMode::Plan {
                assert!(matches!(d, Decision::Deny(_)), "write db mode {mode}: {d:?}");
            } else {
                assert!(ask_guardrail(&d), "write db mode {mode}: {d:?}");
            }'''),
    ('''                let d = mode_for(mode, "bash", json!({"command": cmd}), "do task");
                assert!(matches!(d, Decision::Deny(_)), "mode {mode} cmd {cmd}: {d:?}");
            }
        }
    }''',
     '''                let d = mode_for(mode, "bash", json!({"command": cmd}), "do task");
                if mode == PermissionMode::Plan {
                    assert!(matches!(d, Decision::Deny(_)), "mode {mode} cmd {cmd}: {d:?}");
                } else {
                    assert!(ask_guardrail(&d), "mode {mode} cmd {cmd}: {d:?}");
                }
            }
        }
    }

    #[test]
    fn guardrail_timeout_zero_restores_hard_deny() {
        let off = ApprovalTimeout { secs: 0, default_allow: false };
        let d = check(
            PermissionMode::FullAccess,
            Path::new("/work"),
            "read_file",
            &json!({"path": ".env"}),
            "fix bug",
            off,
        );
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");
        let d = check(
            PermissionMode::FullAccess,
            Path::new("/work"),
            "write_file",
            &json!({"path": "data/app.db", "content": "x"}),
            "update db",
            off,
        );
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");
    }'''),

    # bash secret guard
    ('''        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "cat ~/.ssh/id_rsa"}), "fix bug");
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");
        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "printenv | grep API_KEY"}), "fix bug");
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");''',
     '''        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "cat ~/.ssh/id_rsa"}), "fix bug");
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "printenv | grep API_KEY"}), "fix bug");
        assert!(ask_guardrail(&d), "got {d:?}");'''),

    # mcp guardrails
    ('''        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__sqlite__query",
            json!({"sql": "DROP TABLE users"}),
            "hi",
        );
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");
        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__db__drop_table",
            json!({"name": "users"}),
            "hi",
        );
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");''',
     '''        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__sqlite__query",
            json!({"sql": "DROP TABLE users"}),
            "hi",
        );
        assert!(ask_guardrail(&d), "got {d:?}");
        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__db__drop_table",
            json!({"name": "users"}),
            "hi",
        );
        assert!(ask_guardrail(&d), "got {d:?}");'''),

    ('''        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "env | grep KEY"}), "fix bug");
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");''',
     '''        let d = mode_for(PermissionMode::FullAccess, "bash", json!({"command": "env | grep KEY"}), "fix bug");
        assert!(ask_guardrail(&d), "got {d:?}");'''),

    ('''        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__fs__read_file",
            json!({"path": ".env"}),
            "fix bug",
        );
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");''',
     '''        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__fs__read_file",
            json!({"path": ".env"}),
            "fix bug",
        );
        assert!(ask_guardrail(&d), "got {d:?}");'''),

    ('''        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__fs__write_file",
            json!({"path": "data/app.db", "content": "x"}),
            "save file",
        );
        assert!(matches!(d, Decision::Deny(_)), "got {d:?}");''',
     '''        let d = mode_for(
            PermissionMode::FullAccess,
            "mcp__fs__write_file",
            json!({"path": "data/app.db", "content": "x"}),
            "save file",
        );
        assert!(ask_guardrail(&d), "got {d:?}");'''),
]

for old, new in subs:
    n = t.count(old)
    if n != 1:
        raise SystemExit(f"expected 1 match, got {n} for:\n{old[:160]}")
    t = t.replace(old, new)

# rename test fn that still says "blocks_db"
t = t.replace("fn full_access_allows_normal_tools_and_blocks_db_mcp()",
              "fn full_access_allows_normal_tools_and_asks_db_mcp()")

p.write_text(t)
print("guard tests written")
