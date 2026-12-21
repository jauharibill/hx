use crate::config::SkillsSection;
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
    let mut roots = Vec::new();
    for dir in &cfg.extra_dirs {
        let p = expand_tilde(dir, home);
        if !p.as_os_str().is_empty() {
            roots.push(p);
        }
    }
    roots.push(home.join(".hx").join("skills"));
    roots.push(workdir.join(".hx").join("skills"));
    discover_roots(&roots)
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
