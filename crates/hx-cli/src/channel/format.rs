//! Turn the model's Markdown into what each chat renders: Telegram HTML
//! (`parse_mode = "HTML"`) and Slack mrkdwn.
//!
//! Supported: `**bold**` / `__bold__`, `*italic*` / `_italic_`, `~~strike~~`,
//! `` `code` ``, fenced code blocks, `[text](url)`, `# headings`, `> quotes`,
//! `-`/`*`/`+` bullets, and pipe tables (sent as a monospace block, since
//! neither chat has tables). Markers without a partner stay literal, so
//! `2 * 3 = 6` and `snake_case` are left alone.

/// How one chat writes each piece of formatting.
trait Style {
    fn esc(&self, s: &str) -> String;
    fn bold(&self, inner: String) -> String;
    fn italic(&self, inner: String) -> String;
    fn strike(&self, inner: String) -> String;
    fn code(&self, raw: &str) -> String;
    /// `None` when the url cannot be a link here; the text is kept instead.
    fn link(&self, text: String, url: &str) -> Option<String>;
    fn pre(&self, lang: &str, body: &str) -> String;
    fn quote(&self, lines: Vec<String>) -> String;
    fn heading(&self, inner: String) -> String {
        self.bold(inner)
    }
}

struct Telegram;

impl Style for Telegram {
    fn esc(&self, s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }
    fn bold(&self, inner: String) -> String {
        format!("<b>{inner}</b>")
    }
    fn italic(&self, inner: String) -> String {
        format!("<i>{inner}</i>")
    }
    fn strike(&self, inner: String) -> String {
        format!("<s>{inner}</s>")
    }
    fn code(&self, raw: &str) -> String {
        format!("<code>{}</code>", self.esc(raw))
    }
    fn link(&self, text: String, url: &str) -> Option<String> {
        let ok = ["http://", "https://", "tg://", "mailto:"].iter().any(|p| url.starts_with(p));
        ok.then(|| format!("<a href=\"{}\">{text}</a>", self.esc(url).replace('"', "&quot;")))
    }
    fn pre(&self, lang: &str, body: &str) -> String {
        let lang: String = lang.chars().filter(|c| c.is_ascii_alphanumeric() || "+-_#.".contains(*c)).collect();
        if lang.is_empty() {
            format!("<pre>{}</pre>", self.esc(body))
        } else {
            format!("<pre><code class=\"language-{lang}\">{}</code></pre>", self.esc(body))
        }
    }
    fn quote(&self, lines: Vec<String>) -> String {
        format!("<blockquote>{}</blockquote>", lines.join("\n"))
    }
}

struct Slack;

impl Style for Slack {
    fn esc(&self, s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }
    fn bold(&self, inner: String) -> String {
        format!("*{inner}*")
    }
    fn italic(&self, inner: String) -> String {
        format!("_{inner}_")
    }
    fn strike(&self, inner: String) -> String {
        format!("~{inner}~")
    }
    fn code(&self, raw: &str) -> String {
        format!("`{}`", self.esc(raw))
    }
    fn link(&self, text: String, url: &str) -> Option<String> {
        let ok = ["http://", "https://", "mailto:"].iter().any(|p| url.starts_with(p));
        ok.then(|| format!("<{}|{text}>", url.replace('&', "&amp;")))
    }
    fn pre(&self, _lang: &str, body: &str) -> String {
        format!("```\n{}\n```", self.esc(body))
    }
    fn quote(&self, lines: Vec<String>) -> String {
        lines.iter().map(|l| format!("> {l}")).collect::<Vec<_>>().join("\n")
    }
}

/// Markdown → Telegram HTML, for `sendMessage` with `parse_mode = "HTML"`.
pub fn telegram_html(md: &str) -> String {
    render(&Telegram, md)
}

/// Markdown → Slack mrkdwn, for `chat.postMessage` with `mrkdwn = true`.
pub fn slack_mrkdwn(md: &str) -> String {
    render(&Slack, md)
}

/// Chunks cut in the middle of a fenced code block: close the fence at the end
/// of the chunk and reopen it (same language) at the start of the next, so
/// every chunk renders on its own.
pub fn balance_fences(chunks: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(chunks.len());
    let mut open: Option<String> = None;
    for chunk in chunks {
        let mut s = String::new();
        if let Some(lang) = &open {
            s.push_str(&format!("```{lang}\n"));
        }
        s.push_str(&chunk);
        for line in chunk.lines() {
            if let Some(rest) = line.trim_start().strip_prefix("```") {
                open = if open.is_some() { None } else { Some(rest.trim().to_string()) };
            }
        }
        if open.is_some() {
            s.push_str("\n```");
        }
        out.push(s);
    }
    out
}

fn is_table_row(t: &str) -> bool {
    let t = t.trim_end();
    t.len() >= 2 && t.starts_with('|') && t.ends_with('|')
}

fn heading(t: &str) -> Option<&str> {
    let n = t.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&n) {
        t[n..].strip_prefix(' ').map(str::trim)
    } else {
        None
    }
}

fn bullet(line: &str) -> Option<(&str, &str)> {
    let t = line.trim_start();
    let indent = &line[..line.len() - t.len()];
    ["- ", "* ", "+ "].iter().find_map(|p| t.strip_prefix(p)).map(|rest| (indent, rest))
}

fn render(st: &dyn Style, md: &str) -> String {
    let lines: Vec<&str> = md.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim_start();
        if let Some(lang) = t.strip_prefix("```") {
            let lang = lang.trim();
            let mut body = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                body.push(lines[i]);
                i += 1;
            }
            i += 1; // the closing fence (absent at the end of the text)
            out.push(st.pre(lang, &body.join("\n")));
            continue;
        }
        if is_table_row(t) {
            let mut rows = Vec::new();
            while i < lines.len() && is_table_row(lines[i].trim_start()) {
                rows.push(lines[i].trim());
                i += 1;
            }
            out.push(st.pre("", &rows.join("\n")));
            continue;
        }
        if t.starts_with('>') {
            let mut quoted = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let q = lines[i].trim_start()[1..].strip_prefix(' ').unwrap_or(&lines[i].trim_start()[1..]);
                quoted.push(inline(st, q));
                i += 1;
            }
            out.push(st.quote(quoted));
            continue;
        }
        if let Some(h) = heading(t) {
            out.push(st.heading(inline(st, h)));
        } else if let Some((indent, rest)) = bullet(line) {
            out.push(format!("{indent}• {}", inline(st, rest)));
        } else {
            out.push(inline(st, line));
        }
        i += 1;
    }
    out.join("\n")
}

fn starts(c: &[char], i: usize, pat: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    i + p.len() <= c.len() && c[i..i + p.len()] == p[..]
}

fn text(c: &[char]) -> String {
    c.iter().collect()
}

/// Closing double delimiter (`**`, `__`, `~~`) after `from`, not after a space.
fn close_double(c: &[char], from: usize, pat: &str) -> Option<usize> {
    (from + 1..c.len()).find(|&j| starts(c, j, pat) && !c[j - 1].is_whitespace())
}

/// Closing single `*` / `_` after `from`: not after a space, not doubled, and
/// for `_` not followed by a letter (so `snake_case_name` stays plain).
fn close_single(c: &[char], from: usize, d: char) -> Option<usize> {
    (from + 1..c.len()).find(|&j| {
        c[j] == d
            && !c[j - 1].is_whitespace()
            && c.get(j + 1) != Some(&d)
            && (d == '*' || c.get(j + 1).is_none_or(|n| !n.is_alphanumeric()))
    })
}

fn inline(st: &dyn Style, s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut plain = String::new();
    let flush = |plain: &mut String, out: &mut String| {
        if !plain.is_empty() {
            out.push_str(&st.esc(plain));
            plain.clear();
        }
    };
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '`' {
            if let Some(j) = (i + 1..c.len()).find(|&j| c[j] == '`') {
                if j > i + 1 {
                    flush(&mut plain, &mut out);
                    out.push_str(&st.code(&text(&c[i + 1..j])));
                    i = j + 1;
                    continue;
                }
            }
        }
        let mut matched = false;
        for pat in ["**", "__", "~~"] {
            if starts(&c, i, pat) && c.get(i + 2).is_some_and(|n| !n.is_whitespace()) {
                let intraword = pat == "__" && i > 0 && c[i - 1].is_alphanumeric();
                if let Some(j) = close_double(&c, i + 2, pat).filter(|_| !intraword) {
                    flush(&mut plain, &mut out);
                    let inner = inline(st, &text(&c[i + 2..j]));
                    out.push_str(&if pat == "~~" { st.strike(inner) } else { st.bold(inner) });
                    i = j + 2;
                    matched = true;
                    break;
                }
            }
        }
        if matched {
            continue;
        }
        if (ch == '*' || ch == '_')
            && c.get(i + 1).is_some_and(|n| !n.is_whitespace() && *n != ch)
            && (ch == '*' || i == 0 || !c[i - 1].is_alphanumeric())
        {
            if let Some(j) = close_single(&c, i + 1, ch) {
                flush(&mut plain, &mut out);
                out.push_str(&st.italic(inline(st, &text(&c[i + 1..j]))));
                i = j + 1;
                continue;
            }
        }
        if ch == '[' {
            if let Some(k) = (i + 1..c.len()).find(|&k| c[k] == ']') {
                if c.get(k + 1) == Some(&'(') {
                    if let Some(m) = (k + 2..c.len()).find(|&m| c[m] == ')' || c[m].is_whitespace()).filter(|&m| c[m] == ')') {
                        let url = text(&c[k + 2..m]);
                        let label = inline(st, &text(&c[i + 1..k]));
                        if let Some(link) = st.link(label, &url) {
                            flush(&mut plain, &mut out);
                            out.push_str(&link);
                            i = m + 1;
                            continue;
                        }
                    }
                }
            }
        }
        plain.push(ch);
        i += 1;
    }
    flush(&mut plain, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telegram_inline_styles() {
        assert_eq!(telegram_html("**bold** and *it* and `a<b`"), "<b>bold</b> and <i>it</i> and <code>a&lt;b</code>");
        assert_eq!(telegram_html("~~old~~ __new__"), "<s>old</s> <b>new</b>");
        assert_eq!(telegram_html("**bold _inner_**"), "<b>bold <i>inner</i></b>");
    }

    #[test]
    fn unpaired_markers_stay_literal() {
        assert_eq!(telegram_html("2 * 3 = 6"), "2 * 3 = 6");
        assert_eq!(telegram_html("snake_case_name"), "snake_case_name");
        assert_eq!(slack_mrkdwn("file_name_here.rs"), "file_name_here.rs");
        assert_eq!(telegram_html("a ** b"), "a ** b");
        assert_eq!(telegram_html("x < y & z"), "x &lt; y &amp; z");
    }

    #[test]
    fn links() {
        assert_eq!(telegram_html("[site](https://a.b/?x=1&y=2)"), "<a href=\"https://a.b/?x=1&amp;y=2\">site</a>");
        assert_eq!(slack_mrkdwn("[site](https://a.b)"), "<https://a.b|site>");
        assert_eq!(telegram_html("[x](javascript:alert)"), "[x](javascript:alert)");
    }

    #[test]
    fn blocks() {
        let md = "# Title\n- one\n  * two\n> quoted **x**\n```rust\nfn a() -> u8 { 1 < 2 }\n```";
        assert_eq!(
            telegram_html(md),
            "<b>Title</b>\n• one\n  • two\n<blockquote>quoted <b>x</b></blockquote>\n\
             <pre><code class=\"language-rust\">fn a() -&gt; u8 { 1 &lt; 2 }</code></pre>"
        );
        assert_eq!(slack_mrkdwn("## Head\n**b** *i* ~~s~~"), "*Head*\n*b* _i_ ~s~");
        assert_eq!(slack_mrkdwn("```\na < b\n```"), "```\na &lt; b\n```");
    }

    #[test]
    fn code_keeps_markers_raw() {
        assert_eq!(telegram_html("`**not bold**`"), "<code>**not bold**</code>");
        assert_eq!(telegram_html("```\n**raw**\n```"), "<pre>**raw**</pre>");
    }

    #[test]
    fn tables_become_monospace() {
        let md = "| a | b |\n|---|---|\n| 1 | 2 |\nafter";
        assert_eq!(telegram_html(md), "<pre>| a | b |\n|---|---|\n| 1 | 2 |</pre>\nafter");
    }

    #[test]
    fn fences_are_balanced_across_chunks() {
        let chunks = vec!["intro\n```py\nx = 1".to_string(), "y = 2\n```\ndone".to_string()];
        let out = balance_fences(chunks);
        assert_eq!(out[0], "intro\n```py\nx = 1\n```");
        assert_eq!(out[1], "```py\ny = 2\n```\ndone");
        assert_eq!(balance_fences(vec!["plain".into()]), vec!["plain".to_string()]);
    }
}
