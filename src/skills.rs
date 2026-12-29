use crate::config::SkillsSection;
use crate::tui::{display_width, truncate_display};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

/// Discover skills from configured extra dirs, `~/.hx/skills` and `<workdir>/.hx/skills`.
/// Later roots override earlier ones when skill names collide (project wins over global).
pub fn discover(workdir: &Path, cfg: &SkillsSection) -> Vec<Skill> {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    discover_with_home(workdir, &home, cfg)
}

pub fn discover_with_home(workdir: &Path, home: &Path, cfg: &SkillsSection) -> Vec<Skill> {
    if !cfg.enabled {
        return Vec::new();
    }
    discover_roots(&roots_with_home(workdir, home, cfg))
}

/// Directories scanned for skills, lowest priority first.
pub fn roots(workdir: &Path, cfg: &SkillsSection) -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    if !cfg.enabled {
        return Vec::new();
    }
    roots_with_home(workdir, &home, cfg)
}

fn roots_with_home(workdir: &Path, home: &Path, cfg: &SkillsSection) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for dir in &cfg.extra_dirs {
        let p = expand_tilde(dir, home);
        if !p.as_os_str().is_empty() {
            roots.push(p);
        }
    }
    roots.push(home.join(".hx").join("skills"));
    roots.push(workdir.join(".hx").join("skills"));
    roots
}

pub fn discover_roots(roots: &[PathBuf]) -> Vec<Skill> {
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
    for root in roots {
        for skill in scan_root(root) {
            by_name.insert(skill.name.to_lowercase(), skill);
        }
    }
    by_name.into_values().collect()
}

/// Compact, cache-friendly index injected into the system prompt.
/// Full instructions stay out of the prompt; the model reads SKILL.md with `read_file`.
pub fn prompt_section(skills: &[Skill]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut out = String::from(
        "Skills available. Read a skill's SKILL.md with read_file before following that skill; \
         supporting files live in the same directory.\n",
    );
    for s in skills {
        out.push_str(&format!("- {}: {} ({})\n", s.name, s.description, s.path.display()));
    }
    Some(out.trim_end().to_string())
}

fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn scan_root(root: &Path) -> Vec<Skill> {
    let mut found = Vec::new();
    let direct = root.join("SKILL.md");
    if direct.is_file() {
        if let Some(s) = parse_skill(&direct) {
            found.push(s);
        }
        return found;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return found;
    };
    let mut dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    dirs.sort();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let skill_file = dir.join("SKILL.md");
        if !skill_file.is_file() {
            continue;
        }
        let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        if let Some(s) = parse_skill_with_fallback(&skill_file, &dir_name) {
            found.push(s);
        }
    }
    found
}

fn parse_skill(path: &Path) -> Option<Skill> {
    let dir_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    parse_skill_with_fallback(path, &dir_name)
}

fn parse_skill_with_fallback(path: &Path, fallback_name: &str) -> Option<Skill> {
    let raw = std::fs::read_to_string(path).ok()?;
    let (front, body) = split_frontmatter(&raw);
    let meta = parse_frontmatter(front);
    let name = meta
        .get("name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_name.trim().to_string());
    if name.is_empty() {
        return None;
    }
    let mut description = meta.get("description").map(|s| collapse_ws(s)).unwrap_or_default();
    if description.is_empty() {
        description = body
            .lines()
            .filter_map(|l| {
                let l = l.trim();
                if l.is_empty() || l.starts_with('#') {
                    return None;
                }
                let s = l.trim_start_matches(['>', '-', '*']).trim();
                if s.is_empty() {
                    None
                } else {
                    Some(collapse_ws(s))
                }
            })
            .next()
            .unwrap_or_default();
    }
    if description.len() > 500 {
        description = clip_chars(&description, 500);
    }
    if description.is_empty() {
        return None;
    }
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Some(Skill { name, description, path: abs })
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Render the skill list for the TUI transcript. The log box wraps rows to
/// `cols - panel - borders - gutter/label`, so the table has to be narrower
/// than the plain CLI version or every row would wrap onto a second line.
pub fn table_lines_tui(skills: &[Skill]) -> Vec<String> {
    table_lines_for(skills, default_table_width().saturating_sub(LOG_GUTTER))
}

/// Cells the log box spends before body text starts: the `head_w` gutter
/// (5-cell label + two spaces) plus the ` │ ` separator, i.e. `· sys  │ `.
const LOG_GUTTER: usize = 9;

/// Widest a skill name column may get before names are clipped.
const NAME_COL_MAX: usize = 24;

/// Render the skill list as a tidy two-column table: `skill` + `description`.
/// Paths are deliberately left out — they are long, noisy and only useful when
/// editing a skill. Descriptions are clipped to whatever the terminal can show.
pub fn table_lines(skills: &[Skill]) -> Vec<String> {
    table_lines_for(skills, default_table_width())
}

/// Best guess at the width available for a table row: the log box is the main
/// area (`cols` minus the side panel, minus the two border cells). The real
/// terminal wins, then `$COLUMNS` when piped, then a 100-column default.
fn default_table_width() -> usize {
    let cols = crossterm::terminal::size()
        .ok()
        .map(|(c, _)| c as usize)
        .filter(|c| *c > 0)
        .or_else(|| {
            std::env::var("COLUMNS").ok().and_then(|v| v.trim().parse::<usize>().ok())
        })
        .filter(|c| *c > 0)
        .unwrap_or(100);
    cols.saturating_sub(crate::tui::panel_width(cols)).saturating_sub(2)
}

pub fn table_lines_for(skills: &[Skill], width: usize) -> Vec<String> {
    if skills.is_empty() {
        return Vec::new();
    }
    let header_name = "skill";
    let header_desc = "description";
    // The name column never eats more than a third of the row, so a narrow
    // terminal still gets a readable description.
    let name_cap = NAME_COL_MAX.min((width / 3).max(display_width(header_name)));
    let name_w = skills
        .iter()
        .map(|s| display_width(&s.name))
        .chain(std::iter::once(display_width(header_name)))
        .max()
        .unwrap_or(0)
        .min(name_cap)
        .max(display_width(header_name));
    // name column + two spaces of gap + description column
    let desc_w = width.saturating_sub(name_w + 2).max(display_width(header_desc));
    let mut out = Vec::with_capacity(skills.len() + 3);
    out.push(format!("{}  {}", pad_right(header_name, name_w), truncate_display(header_desc, desc_w)));
    out.push(format!("{}  {}", "─".repeat(name_w), "─".repeat(desc_w)));
    for s in skills {
        let name = pad_right(&truncate_display(&s.name, name_w), name_w);
        let desc = truncate_display(&s.description, desc_w);
        out.push(format!("{name}  {desc}"));
    }
    out.push(format!("{} skills", skills.len()));
    out
}

fn pad_right(s: &str, width: usize) -> String {
    let w = display_width(s);
    format!("{s}{}", " ".repeat(width.saturating_sub(w)))
}

fn clip_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

fn split_frontmatter(raw: &str) -> (&str, &str) {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(first_nl) = raw.find('\n') else {
        return ("", raw);
    };
    if raw[..first_nl].trim() != "---" {
        return ("", raw);
    }
    let front_start = first_nl + 1;
    let mut offset = front_start;
    while offset <= raw.len() {
        let rest = &raw[offset..];
        let line_end = rest.find('\n').map(|i| offset + i).unwrap_or(raw.len());
        let line = raw[offset..line_end].trim();
        if line == "---" || line == "..." {
            let body_start = if line_end < raw.len() { line_end + 1 } else { line_end };
            return (&raw[front_start..offset], &raw[body_start..]);
        }
        if line_end >= raw.len() {
            break;
        }
        offset = line_end + 1;
    }
    ("", raw)
}

fn parse_frontmatter(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let Some((key, val)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = key.trim().to_string();
        if key.is_empty() || key.contains(char::is_whitespace) {
            i += 1;
            continue;
        }
        let val = val.trim();
        if matches!(val, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
            let folded = val.starts_with('>');
            let mut block: Vec<String> = Vec::new();
            i += 1;
            while i < lines.len() {
                let l = lines[i];
                if l.trim().is_empty() {
                    block.push(String::new());
                    i += 1;
                    continue;
                }
                if !(l.starts_with(' ') || l.starts_with('\t')) {
                    break;
                }
                block.push(l.trim().to_string());
                i += 1;
            }
            while block.last().map(|s| s.is_empty()).unwrap_or(false) {
                block.pop();
            }
            let value = if folded { block.join(" ") } else { block.join("\n") };
            map.insert(key, value.trim().to_string());
        } else {
            map.insert(key, unquote(val));
            i += 1;
        }
    }
    map
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        }
        return out;
    }
    if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        return v[1..v.len() - 1].replace("''", "'");
    }
    v.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hx-skills-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(root: &Path, dir: &str, md: &str) {
        let d = root.join(dir);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("SKILL.md"), md).unwrap();
    }

    #[test]
    fn parses_frontmatter_quotes_and_block() {
        let meta = parse_frontmatter(
            "name: \"my-skill\"\ndescription: >\n  line one\n  line two\n",
        );
        assert_eq!(meta.get("name").unwrap(), "my-skill");
        assert_eq!(meta.get("description").unwrap(), "line one line two");
        let meta = parse_frontmatter("name: 'x'\ndescription: plain value\n");
        assert_eq!(meta.get("name").unwrap(), "x");
        assert_eq!(meta.get("description").unwrap(), "plain value");
    }

    #[test]
    fn discovers_and_project_overrides_global() {
        let global = tmpdir("global");
        let project = tmpdir("project");
        write_skill(&global, "review", "---\nname: review\ndescription: global review\n---\nbody\n");
        write_skill(&project, "review", "---\nname: review\ndescription: project review\n---\nbody\n");
        write_skill(&project, "deploy", "---\nname: deploy\ndescription: deploy things\n---\n");
        let skills = discover_roots(&[global.clone(), project.clone()]);
        assert_eq!(skills.len(), 2);
        let review = skills.iter().find(|s| s.name == "review").unwrap();
        assert_eq!(review.description, "project review");
        assert!(review.path.is_absolute());
        let deploy = skills.iter().find(|s| s.name == "deploy").unwrap();
        assert_eq!(deploy.description, "deploy things");
        let section = prompt_section(&skills).unwrap();
        assert!(section.contains("review: project review"));
        assert!(section.contains("SKILL.md"));
        let _ = std::fs::remove_dir_all(global);
        let _ = std::fs::remove_dir_all(project);
    }

    fn skill_rows(name: &str, desc: &str) -> Skill {
        Skill {
            name: name.into(),
            description: desc.into(),
            path: PathBuf::from("/home/u/.hx/skills").join(name).join("SKILL.md"),
        }
    }

    #[test]
    fn table_lists_names_and_descriptions_without_paths() {
        let skills = vec![
            skill_rows("arxiv", "Search arXiv papers by keyword, author, category, or ID."),
            skill_rows("very-long-skill-name-here", "A description that is long enough to be clipped by a narrow table."),
        ];
        let lines = table_lines_for(&skills, 60);
        assert_eq!(lines.len(), 5, "header, rule, two rows, count footer");
        // header: name column padded, two-space gap, then "description"
        let head = &lines[0];
        assert!(head.starts_with("skill"), "{head}");
        assert!(head.trim_end().ends_with("description"), "{head}");
        let gap = head.find("description").unwrap() - "skill".len();
        assert!(gap >= 2, "at least a two-space gap: {head}");
        assert!(lines[1].starts_with("────"), "rule line: {}", lines[1]);
        assert!(lines[2].starts_with("arxiv"));
        assert!(lines[2].contains("Search arXiv papers"));
        assert!(lines[3].starts_with("very-long-skill-nam"), "long name is clipped: {}", lines[3]);
        assert!(lines[3].contains('…'), "clipped name ends with an ellipsis: {}", lines[3]);
        for line in &lines {
            assert!(!line.contains("SKILL.md"), "paths are not shown: {line}");
            assert!(!line.contains("/home/u/"), "paths are not shown: {line}");
            assert!(display_width(line) <= 60, "row fits the width: {} cells: {line}", display_width(line));
        }
        // every row's description starts in the same column as the rule's break
        let name_w = lines[1].chars().take_while(|c| *c == '─').count();
        for line in &lines[2..4] {
            let chars: Vec<char> = line.chars().collect();
            assert_eq!(chars[name_w], ' ', "gap after the name column: {line}");
            assert_eq!(chars[name_w + 1], ' ', "two-space gap: {line}");
            assert_ne!(chars[name_w + 2], ' ', "description starts: {line}");
        }
        assert_eq!(lines.last().unwrap(), "2 skills");
    }

    #[test]
    fn table_keeps_descriptions_readable_when_narrow() {
        let skills = vec![skill_rows("one", "First description here.")];
        let lines = table_lines_for(&skills, 34);
        assert!(lines[0].contains("description"), "header survives: {}", lines[0]);
        assert!(lines[2].contains("First description"), "{}", lines[2]);
        assert!(display_width(&lines[2]) <= 34, "{} cells: {}", display_width(&lines[2]), lines[2]);
    }

    #[test]
    fn table_is_empty_for_no_skills() {
        assert!(table_lines_for(&[], 80).is_empty());
    }

    #[test]
    fn fallback_name_and_body_description() {
        let root = tmpdir("fallback");
        write_skill(&root, "notes", "---\n# no name/desc\n---\n# Heading\n\nUseful notes here.\n");
        let skills = discover_roots(&[root.clone()]);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "notes");
        assert_eq!(skills[0].description, "Useful notes here.");
        let _ = std::fs::remove_dir_all(root);
    }
}
