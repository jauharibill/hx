//! Line diff shown when hx asks before it writes a file.
//!
//! Small on purpose: common head and tail are trimmed, the middle goes through
//! a plain LCS table, and a middle too big for that is shown as one replaced
//! block. No dependency, no state.

use serde_json::Value;
use std::path::Path;

/// Unchanged lines kept around each change.
const CONTEXT: usize = 2;
/// Largest LCS table (old lines x new lines) worth building.
const MAX_CELLS: usize = 1_000_000;
/// Files larger than this are not diffed; the prompt then names the file only.
const MAX_BYTES: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Same,
    Add,
    Del,
    /// Unchanged lines left out between two changes.
    Gap,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// Line number in the new file, or in the old one for removed lines.
    pub no: usize,
    pub kind: Kind,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    /// The file does not exist yet.
    pub created: bool,
    pub added: usize,
    pub removed: usize,
    pub lines: Vec<Line>,
}

/// What `write_file` / `edit_file` would change. `None` for other tools, for
/// input the tool will reject anyway, and for files that are not small text.
pub fn for_call(workdir: &Path, tool: &str, input: &Value) -> Option<FileDiff> {
    let path = crate::guard::resolve_path(workdir, input["path"].as_str()?);
    let created = !path.exists();
    if !created && std::fs::metadata(&path).ok()?.len() > MAX_BYTES {
        return None;
    }
    let old = if created { String::new() } else { std::fs::read_to_string(&path).ok()? };
    let new = match tool {
        "write_file" => input["content"].as_str()?.to_string(),
        "edit_file" => {
            let (from, to) = (input["old_text"].as_str()?, input["new_text"].as_str()?);
            let all = input["replace_all"].as_bool().unwrap_or(false);
            // The same conditions under which the tool itself refuses.
            let hits = if from.is_empty() { 0 } else { old.matches(from).count() };
            if hits == 0 || (hits > 1 && !all) {
                return None;
            }
            if all { old.replace(from, to) } else { old.replacen(from, to, 1) }
        }
        _ => return None,
    };
    let mut d = diff(&old, &new);
    d.created = created;
    Some(d)
}

pub fn diff(old: &str, new: &str) -> FileDiff {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..].iter().rev().zip(b[head..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (ma, mb) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);

    let mut all: Vec<Line> = Vec::new();
    let line = |no: usize, kind, text: &str| Line { no, kind, text: text.to_string() };
    for (i, t) in a[..head].iter().enumerate() {
        all.push(line(i + 1, Kind::Same, t));
    }
    middle(ma, mb, head, &mut all);
    for (i, t) in b[b.len() - tail..].iter().enumerate() {
        all.push(line(b.len() - tail + i + 1, Kind::Same, t));
    }

    let added = all.iter().filter(|l| l.kind == Kind::Add).count();
    let removed = all.iter().filter(|l| l.kind == Kind::Del).count();
    FileDiff { created: false, added, removed, lines: keep_context(all) }
}

fn middle(a: &[&str], b: &[&str], base: usize, out: &mut Vec<Line>) {
    let mut push = |no: usize, kind, text: &str| out.push(Line { no: base + no + 1, kind, text: text.to_string() });
    let (n, m) = (a.len(), b.len());
    if n.saturating_mul(m) > MAX_CELLS {
        a.iter().enumerate().for_each(|(i, t)| push(i, Kind::Del, t));
        b.iter().enumerate().for_each(|(i, t)| push(i, Kind::Add, t));
        return;
    }
    // lcs[i][j]: longest common run of a[i..] and b[j..].
    let w = m + 1;
    let mut lcs = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * w + j] = if a[i] == b[j] {
                lcs[(i + 1) * w + j + 1] + 1
            } else {
                lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            push(j, Kind::Same, b[j]);
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[(i + 1) * w + j] >= lcs[i * w + j + 1]) {
            push(i, Kind::Del, a[i]);
            i += 1;
        } else {
            push(j, Kind::Add, b[j]);
            j += 1;
        }
    }
}

/// Drop unchanged lines further than [`CONTEXT`] from a change.
fn keep_context(all: Vec<Line>) -> Vec<Line> {
    let mut keep = vec![false; all.len()];
    for (i, l) in all.iter().enumerate() {
        if l.kind != Kind::Same {
            let end = (i + CONTEXT + 1).min(all.len());
            keep[i.saturating_sub(CONTEXT)..end].fill(true);
        }
    }
    let mut out: Vec<Line> = Vec::new();
    let mut last = None;
    for (i, l) in all.into_iter().enumerate() {
        if !keep[i] {
            continue;
        }
        if last.is_some_and(|p| p + 1 != i) {
            out.push(Line { no: 0, kind: Kind::Gap, text: String::new() });
        }
        last = Some(i);
        out.push(l);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn view(d: &FileDiff) -> Vec<String> {
        d.lines
            .iter()
            .map(|l| match l.kind {
                Kind::Same => format!("{} {}", l.no, l.text),
                Kind::Add => format!("{}+{}", l.no, l.text),
                Kind::Del => format!("{}-{}", l.no, l.text),
                Kind::Gap => "...".into(),
            })
            .collect()
    }

    #[test]
    fn changed_line_keeps_two_lines_of_context() {
        let d = diff("a\nb\nc\nd\ne\nf\n", "a\nb\nc\nD\ne\nf\n");
        assert_eq!(view(&d), ["2 b", "3 c", "4-d", "4+D", "5 e", "6 f"]);
        assert_eq!((d.added, d.removed), (1, 1));
    }

    #[test]
    fn far_apart_changes_get_a_gap_and_new_line_numbers() {
        let old: String = (1..=20).map(|i| format!("l{i}\n")).collect();
        let new = old.replace("l3\n", "l3\nextra\n").replace("l18\n", "");
        let d = diff(&old, &new);
        let v = view(&d);
        assert!(v.contains(&"4+extra".to_string()), "{v:?}");
        assert!(v.contains(&"18-l18".to_string()), "removed lines keep the old number: {v:?}");
        assert!(v.contains(&"20 l19".to_string()) || v.contains(&"19 l19".to_string()), "{v:?}");
        assert_eq!(v.iter().filter(|l| *l == "...").count(), 1, "{v:?}");
    }

    #[test]
    fn identical_and_empty_inputs() {
        assert!(diff("a\n", "a\n").lines.is_empty());
        assert!(diff("", "").lines.is_empty());
        assert_eq!(view(&diff("", "x\ny")), ["1+x", "2+y"]);
        assert_eq!(view(&diff("x", "")), ["1-x"]);
    }

    #[test]
    fn huge_rewrite_falls_back_to_one_block() {
        let old: String = (0..1500).map(|i| format!("a{i}\n")).collect();
        let new: String = (0..1500).map(|i| format!("b{i}\n")).collect();
        let d = diff(&old, &new);
        assert_eq!((d.added, d.removed), (1500, 1500));
    }

    #[test]
    fn for_call_matches_what_the_tools_accept() {
        let dir = std::env::temp_dir().join(format!("hx-diff-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "one\ntwo\ntwo\n").unwrap();
        let call = |tool: &str, v: Value| for_call(&dir, tool, &v);
        let d = call("edit_file", json!({"path": "a.txt", "old_text": "one", "new_text": "1"})).unwrap();
        assert!(!d.created && d.added == 1 && d.removed == 1);
        let twice = json!({"path": "a.txt", "old_text": "two", "new_text": "2"});
        assert!(call("edit_file", twice).is_none(), "ambiguous: the tool will refuse");
        let all = json!({"path": "a.txt", "old_text": "two", "new_text": "2", "replace_all": true});
        assert_eq!(call("edit_file", all).unwrap().added, 2);
        assert!(call("write_file", json!({"path": "new.txt", "content": "x\n"})).unwrap().created);
        assert!(call("bash", json!({"command": "ls"})).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
