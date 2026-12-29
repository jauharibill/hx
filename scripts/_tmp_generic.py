#!/usr/bin/env python3
"""Make the stdin approver generic over its line reader so the timeout/EOF
behaviour is testable without a real terminal."""
import pathlib

p = pathlib.Path("src/guard.rs")
t = p.read_text()

old = '''pub type InputLines = tokio::io::Lines<tokio::io::BufReader<tokio::io::Stdin>>;'''
new = '''pub type InputLines = tokio::io::Lines<tokio::io::BufReader<tokio::io::Stdin>>;

/// Any line source the approver can read from (real stdin in production, a
/// duplex pipe in tests).
pub trait LineSource: tokio::io::AsyncBufRead + Unpin + Send {}
impl<T: tokio::io::AsyncBufRead + Unpin + Send> LineSource for T {}'''
assert t.count(old) == 1
t = t.replace(old, new)

old = '''pub fn interactive_approver(
    lines: Arc<tokio::sync::Mutex<InputLines>>,
    color: bool,
) -> Approver {
    use std::io::Write as _;

    Arc::new(move |req: ApprovalRequest| {'''
new = '''pub fn interactive_approver(
    lines: Arc<tokio::sync::Mutex<InputLines>>,
    color: bool,
) -> Approver {
    approver_over(lines, color)
}

/// The same approver over any line reader; `interactive_approver` is this
/// pinned to the process stdin.
pub fn approver_over<R: LineSource>(
    lines: Arc<tokio::sync::Mutex<tokio::io::Lines<R>>>,
    color: bool,
) -> Approver {
    use std::io::Write as _;

    Arc::new(move |req: ApprovalRequest| {'''
assert t.count(old) == 1
t = t.replace(old, new)
p.write_text(t)
print("guard.rs generic approver written")
