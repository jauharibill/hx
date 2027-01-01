//! Line diff of a file write: shown when hx asks before it writes, and in the
//! log under the call once it is done.
//!
//! Small on purpose: common head and tail are trimmed, the middle goes through
//! a plain LCS table, and a middle too big for that is shown as one replaced
//! block. No dependency, no state.

use serde_json::Value;
use std::ops::Range;
use std::path::Path;
use unicode_width::UnicodeWidthChar;

/// Unchanged lines kept around each change.
const CONTEXT: usize = 2;
/// Largest LCS table (old lines x new lines) worth building.
const MAX_CELLS: usize = 1_000_000;
/// Files larger than this are not diffed; the prompt then names the file only.
const MAX_BYTES: u64 = 1_000_000;
/// Largest word table (old words x new words) worth building for one line.
const MAX_WORD_CELLS: usize = 40_000;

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
    /// Bytes of `text` that differ from the line it replaces or that replaced
    /// it. Empty when there is no such line or the two have little in common.
    pub hot: Vec<Range<usize>>,
}

impl Line {
    fn new(no: usize, kind: Kind, text: &str) -> Line {
        Line { no, kind, text: text.to_string(), hot: Vec::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    /// The file does not exist yet.
    pub created: bool,
    pub added: usize,
    pub removed: usize,
    /// Source code rather than prose: worth colouring its syntax.
    pub code: bool,
    pub lines: Vec<Line>,
}

/// What `write_file` / `edit_file` would change. `None` for other tools, for
/// input the tool will reject anyway, for files that are not small text, and
/// for credential files, whose content must never reach the screen.
pub fn for_call(workdir: &Path, tool: &str, input: &Value) -> Option<FileDiff> {
    if !matches!(tool, "write_file" | "edit_file") {
        return None;
    }
    let raw = input["path"].as_str()?;
    let path = crate::guard::resolve_path(workdir, raw);
    if crate::guard::credential_path(&path).or_else(|| crate::guard::credential_path(Path::new(raw))).is_some() {
        return None;
    }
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
    d.code = is_code(&path);
    Some(d)
}

pub fn diff(old: &str, new: &str) -> FileDiff {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..].iter().rev().zip(b[head..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (ma, mb) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);

    let mut all: Vec<Line> = Vec::new();
    for (i, t) in a[..head].iter().enumerate() {
        all.push(Line::new(i + 1, Kind::Same, t));
    }
    middle(ma, mb, head, &mut all);
    for (i, t) in b[b.len() - tail..].iter().enumerate() {
        all.push(Line::new(b.len() - tail + i + 1, Kind::Same, t));
    }

    mark_changes(&mut all);

    let added = all.iter().filter(|l| l.kind == Kind::Add).count();
    let removed = all.iter().filter(|l| l.kind == Kind::Del).count();
    FileDiff { created: false, added, removed, code: false, lines: keep_context(all) }
}

fn middle(a: &[&str], b: &[&str], base: usize, out: &mut Vec<Line>) {
    let mut push = |no: usize, kind, text: &str| out.push(Line::new(base + no + 1, kind, text));
    let (n, m) = (a.len(), b.len());
    if n.saturating_mul(m) > MAX_CELLS {
        a.iter().enumerate().for_each(|(i, t)| push(i, Kind::Del, t));
        b.iter().enumerate().for_each(|(i, t)| push(i, Kind::Add, t));
        return;
    }
    let w = m + 1;
    let lcs = lcs_table(a, b);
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

/// `table[i * (b.len() + 1) + j]`: longest common run of `a[i..]` and `b[j..]`.
fn lcs_table(a: &[&str], b: &[&str]) -> Vec<u32> {
    let (n, m, w) = (a.len(), b.len(), b.len() + 1);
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
    lcs
}

/// Pair each run of removed lines with the added lines right after it, first
/// with first, and mark what changed inside every pair.
fn mark_changes(all: &mut [Line]) {
    let run = |all: &[Line], from: usize, kind| all[from..].iter().take_while(|l| l.kind == kind).count();
    let mut i = 0;
    while i < all.len() {
        let dels = run(all, i, Kind::Del);
        let adds = run(all, i + dels, Kind::Add);
        for k in i..i + dels.min(adds) {
            let (old, new) = changed_words(&all[k].text, &all[k + dels].text);
            all[k].hot = old;
            all[k + dels].hot = new;
        }
        i += (dels + adds).max(1);
    }
}

/// Byte ranges of the words, blanks and punctuation marks in `s`.
fn words(s: &str) -> Vec<Range<usize>> {
    let class = |c: char| if c.is_alphanumeric() || c == '_' { 1 } else if c.is_whitespace() { 2 } else { 0 };
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut prev = 0;
    for (i, c) in s.char_indices() {
        let end = i + c.len_utf8();
        match out.last_mut() {
            Some(last) if class(c) != 0 && class(c) == prev => last.end = end,
            _ => out.push(i..end),
        }
        prev = class(c);
    }
    out
}

/// What differs between two versions of a line. Nothing when they share less
/// than 40% of the longer one: marking nearly everything says nothing.
fn changed_words(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let none = (Vec::new(), Vec::new());
    let (ra, rb) = (words(old), words(new));
    let a: Vec<&str> = ra.iter().map(|r| &old[r.clone()]).collect();
    let b: Vec<&str> = rb.iter().map(|r| &new[r.clone()]).collect();
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..].iter().rev().zip(b[head..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (ma, mb) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);
    if ma.len().saturating_mul(mb.len()) > MAX_WORD_CELLS {
        return none;
    }
    let (lcs, w) = (lcs_table(ma, mb), mb.len() + 1);
    let (mut hot_a, mut hot_b) = (Vec::new(), Vec::new());
    let (mut i, mut j) = (0, 0);
    while i < ma.len() || j < mb.len() {
        if i < ma.len() && j < mb.len() && ma[i] == mb[j] {
            i += 1;
            j += 1;
        } else if i < ma.len() && (j == mb.len() || lcs[(i + 1) * w + j] >= lcs[i * w + j + 1]) {
            hot_a.push(ra[head + i].clone());
            i += 1;
        } else {
            hot_b.push(rb[head + j].clone());
            j += 1;
        }
    }
    let solid = |s: &str| s.chars().filter(|c| !c.is_whitespace()).count();
    let changed: usize = hot_a.iter().map(|r| solid(&old[r.clone()])).sum();
    let shared = solid(old) - changed;
    if shared * 5 < solid(old).max(solid(new)) * 2 {
        return none;
    }
    (join_ranges(old, hot_a), join_ranges(new, hot_b))
}

/// Merge ranges that touch or have only blanks between them.
fn join_ranges(s: &str, ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for r in ranges {
        match out.last_mut() {
            Some(last) if s[last.end..r.start].trim().is_empty() => last.end = r.end,
            _ => out.push(r),
        }
    }
    out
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
            out.push(Line::new(0, Kind::Gap, ""));
        }
        last = Some(i);
        out.push(l);
    }
    out
}

// ---------------------------------------------------------------- layout

/// What a stretch of code is, for its colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tok {
    #[default]
    Plain,
    Str,
    Keyword,
    Call,
    Comment,
}

/// A stretch of one style; `hot` marks what changed within the line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    pub tok: Tok,
    pub hot: bool,
    pub text: String,
}

/// One screen row of a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffRow {
    pub kind: Kind,
    /// Line number and sign, padded; the sign is blank on wrapped rows.
    pub gutter: String,
    pub pieces: Vec<Piece>,
}

impl DiffRow {
    pub fn text(&self) -> String {
        self.pieces.iter().fold(self.gutter.clone(), |s, p| s + &p.text)
    }
}

impl FileDiff {
    /// Lay the diff out at `width` cells. Lines are wrapped, never clipped.
    /// Stops after `max` rows; also returns how many lines are not (fully) shown.
    pub fn rows(&self, width: usize, max: usize) -> (Vec<DiffRow>, usize) {
        let no_w = self.lines.iter().map(|l| l.no.to_string().len()).max().unwrap_or(1).max(4);
        let text_w = width.saturating_sub(no_w + 5).max(8);
        let mut out = Vec::new();
        for (n, l) in self.lines.iter().enumerate() {
            if out.len() >= max {
                return (out, self.lines.len() - n);
            }
            let sign = match l.kind {
                Kind::Add => "+",
                Kind::Del => "-",
                Kind::Same => " ",
                Kind::Gap => {
                    out.push(DiffRow { kind: l.kind, gutter: format!("{:>no_w$}", "\u{22ee}"), pieces: Vec::new() });
                    continue;
                }
            };
            for (i, pieces) in wrap(pieces(l, self.code), text_w).into_iter().enumerate() {
                if out.len() >= max {
                    return (out, self.lines.len() - n);
                }
                let gutter = if i == 0 { format!("{:>no_w$}  {sign}  ", l.no) } else { " ".repeat(no_w + 5) };
                out.push(DiffRow { kind: l.kind, gutter, pieces });
            }
        }
        (out, 0)
    }
}

/// Cut a line where its colour or its changed state flips.
fn pieces(l: &Line, code: bool) -> Vec<Piece> {
    let toks = if code { highlight(&l.text) } else { Vec::new() };
    let mut cuts: Vec<usize> = vec![0, l.text.len()];
    cuts.extend(toks.iter().flat_map(|(r, _)| [r.start, r.end]));
    cuts.extend(l.hot.iter().flat_map(|r| [r.start, r.end]));
    cuts.sort_unstable();
    cuts.dedup();
    let (mut t, mut h) = (0, 0);
    cuts.windows(2)
        .map(|c| {
            while toks.get(t).is_some_and(|(r, _)| r.end <= c[0]) {
                t += 1;
            }
            while l.hot.get(h).is_some_and(|r| r.end <= c[0]) {
                h += 1;
            }
            Piece {
                tok: toks.get(t).filter(|(r, _)| r.start <= c[0]).map(|(_, k)| *k).unwrap_or_default(),
                hot: l.hot.get(h).is_some_and(|r| r.start <= c[0]),
                // File text can hold tabs and escape codes.
                text: crate::text::sanitize_for_box(&l.text[c[0]..c[1]]),
            }
        })
        .collect()
}

fn wrap(pieces: Vec<Piece>, width: usize) -> Vec<Vec<Piece>> {
    let mut out = vec![Vec::new()];
    let mut used = 0;
    for p in pieces {
        let mut cur = Piece { text: String::new(), ..p };
        for ch in p.text.chars() {
            let w = ch.width().unwrap_or(0);
            if used + w > width && used > 0 {
                let full = std::mem::take(&mut cur.text);
                out.last_mut().unwrap().push(Piece { text: full, ..cur.clone() });
                out.push(Vec::new());
                used = 0;
            }
            cur.text.push(ch);
            used += w;
        }
        out.last_mut().unwrap().push(cur);
    }
    for row in &mut out {
        row.retain(|p| !p.text.is_empty());
    }
    out
}

// ---------------------------------------------------------------- syntax

fn is_code(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    !matches!(ext.as_str(), "" | "md" | "markdown" | "txt" | "rst" | "adoc" | "log" | "csv" | "tsv")
}

/// Keywords common to the languages people edit; one list for all of them.
const KEYWORDS: &[&str] = &[
    "abstract", "alias", "and", "as", "async", "await", "break", "case", "catch", "class", "const", "continue",
    "def", "default", "defmodule", "defp", "do", "echo", "elif", "else", "elseif", "empty", "end", "endforeach",
    "endif", "enum", "except", "export", "extends", "false", "False", "final", "finally", "fn", "for", "foreach",
    "forelse", "from", "func", "function", "if", "impl", "implements", "import", "in", "instanceof", "interface",
    "let", "match", "mod", "mut", "namespace", "new", "nil", "None", "not", "null", "or", "package", "pass",
    "private", "protected", "pub", "public", "raise", "require", "return", "self", "static", "struct", "super",
    "switch", "this", "throw", "trait", "true", "True", "try", "type", "unless", "use", "var", "void", "when",
    "where", "while", "with", "yield",
];

/// Colour one line by itself: strings, comments, keywords and calls. It knows
/// no language and no neighbouring line, so a block comment or string that
/// spans lines is only recognised where it opens.
fn highlight(s: &str) -> Vec<(Range<usize>, Tok)> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    let mut i = 0;
    let mut prev = ' ';
    while let Some(c) = s[i..].chars().next() {
        let rest = &s[i..];
        // `//` and `#` only after a blank: not in `https://` or `#fff`.
        let comment = rest.starts_with("/*")
            || rest.starts_with("<!--")
            || rest.starts_with("{{--")
            || (prev.is_whitespace() && (rest.starts_with("//") || rest.starts_with("# ") || rest.starts_with("-- ")));
        let mut end = i + c.len_utf8();
        if comment {
            let close = ["*/", "-->", "--}}"].iter().filter_map(|m| rest.find(m).map(|at| i + at + m.len())).min();
            end = close.unwrap_or(s.len());
            out.push((i..end, Tok::Comment));
        } else if matches!(c, '"' | '\'' | '`') && !ident(prev) {
            if let Some(close) = string_end(rest, c) {
                end = i + close;
                out.push((i..end, Tok::Str));
            }
        } else if ident(c) {
            end = i + rest.find(|c| !ident(c)).unwrap_or(rest.len());
            let word = &s[i..end];
            if KEYWORDS.contains(&word) && !matches!(prev, '$' | '.' | '-' | '>') {
                out.push((i..end, Tok::Keyword));
            } else if s[end..].starts_with('(') {
                out.push((i..end, Tok::Call));
            }
        }
        prev = s[i..end].chars().next_back().unwrap_or(' ');
        i = end;
    }
    out
}

/// Where the string opening `s` ends. A quote with a letter right after it
/// does not close one: it is an apostrophe or a Rust lifetime.
fn string_end(s: &str, quote: char) -> Option<usize> {
    let mut chars = s.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if c == quote && !chars.peek().is_some_and(|(_, n)| n.is_alphanumeric()) {
            return Some(i + c.len_utf8());
        }
    }
    None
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

    fn hot(l: &Line) -> Vec<&str> {
        l.hot.iter().map(|r| &l.text[r.clone()]).collect()
    }

    #[test]
    fn a_replaced_line_marks_only_the_words_that_changed() {
        let d = diff("if ($b->status !== 'disetujui')\n", "if ($b->status === 'menunggu')\n");
        assert_eq!((hot(&d.lines[0]), hot(&d.lines[1])), (vec!["!", "disetujui"], vec!["=", "menunggu"]));
        let d = diff("let x = é + 日本;\n", "let x = é + 日本 + ü z;\n");
        assert_eq!((hot(&d.lines[0]), hot(&d.lines[1])), (vec![], vec![" + ü z"]));
        // Two lines with little in common are just two lines.
        let d = diff("return total;\n", "foreach ($rows as $row) {\n");
        assert!(d.lines.iter().all(|l| l.hot.is_empty()));
        // First removed line goes with the first added one; the rest is new.
        let d = diff("a = 1\nb = 1\n", "a = 2\nb = 2\nc = 2\n");
        assert_eq!(view(&d), ["1-a = 1", "2-b = 1", "1+a = 2", "2+b = 2", "3+c = 2"]);
        assert_eq!(d.lines.iter().map(|l| hot(l).concat()).collect::<Vec<_>>(), ["1", "1", "2", "2", ""]);
    }

    #[test]
    fn credential_files_are_never_diffed() {
        let dir = std::env::temp_dir().join(format!("hx-diff-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), "KEY=hunter2\n").unwrap();
        let edit = json!({"path": ".env", "old_text": "hunter2", "new_text": "hunter3"});
        assert!(for_call(&dir, "edit_file", &edit).is_none());
        assert!(for_call(&dir, "write_file", &json!({"path": ".env", "content": "KEY=x"})).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn syntax_is_told_apart_on_one_line() {
        let toks = |s: &str| highlight(s).into_iter().map(|(r, t)| (s[r].to_string(), t)).collect::<Vec<_>>();
        let t = |s: &str, k| (s.to_string(), k);
        assert_eq!(
            toks("return foo('a b', $if); // it's"),
            [t("return", Tok::Keyword), t("foo", Tok::Call), t("'a b'", Tok::Str), t("// it's", Tok::Comment)]
        );
        assert_eq!(toks("don't https://x.y #fff"), []);
        assert_eq!(toks("<'a>(x: &'a str)"), []);
        assert_eq!(toks(r#""a\"b" x"#), [t(r#""a\"b""#, Tok::Str)]);
        assert_eq!(toks("{{-- note --}} x"), [t("{{-- note --}}", Tok::Comment)]);
    }

    #[test]
    fn rows_wrap_whole_lines_and_say_what_is_left() {
        let mut d = diff("", &"x".repeat(50));
        d.code = true;
        let (rows, left) = d.rows(29, usize::MAX);
        assert_eq!((rows.len(), left), (3, 0));
        assert_eq!(rows.iter().flat_map(|r| &r.pieces).map(|p| p.text.len()).sum::<usize>(), 50);
        assert_eq!(d.rows(29, 2).1, 1, "a line cut half way is not shown yet");
        let d = diff("", &"y\n".repeat(30));
        let (rows, left) = d.rows(80, 24);
        assert_eq!((rows.len(), left), (24, 6));
    }
}
