#!/usr/bin/env python3
"""Test the stdin approver itself: when stdin is closed (nobody can answer), a
guardrail request resolves to its default_allow instead of a plain deny."""
import pathlib

p = pathlib.Path("src/guard.rs")
t = p.read_text()
anchor = '''    #[test]
    fn guardrail_timeout_zero_restores_hard_deny() {'''
assert t.count(anchor) == 1

new = '''    #[tokio::test]
    async fn stdin_approver_applies_default_when_nobody_answers() {
        use tokio::io::{AsyncWriteExt as _, AsyncBufReadExt as _};
        // A pipe we close without writing: the reader sees EOF, like a
        // non-interactive caller that cannot answer.
        let (mut w, r) = tokio::io::duplex(16);
        w.close().await.unwrap();
        let lines = Arc::new(tokio::sync::Mutex::new(
            tokio::io::BufReader::new(r).lines(),
        ));
        let approver = approver_over(lines, false);
        let req = ApprovalRequest {
            tool: "bash".into(),
            summary: "bash: rm -f data/app.db".into(),
            reason: "database guardrail: deletion is blocked".into(),
            credential: false,
            guardrail: true,
            timeout_secs: 30,
            default_allow: true,
        };
        assert!(approver(req.clone()).await, "default_allow=true must apply on EOF");
        let req = ApprovalRequest { default_allow: false, ..req };
        assert!(!approver(req).await, "default_allow=false must deny on EOF");
    }

'''
t = t.replace(anchor, new + anchor)
p.write_text(t)
print("approver test added")
