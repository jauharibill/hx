use crate::config::AgentsSection;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

/// Files injected into the system prompt, in order. `~/` expands to the home
/// directory, anything else is relative to the working directory. Missing
/// files are skipped, so a project only pays for what it actually has.
/// The user-wide `~/AGENTS.md` comes first and the hx-scoped `~/.hx/AGENTS.md`
/// after it, so hx rules can refine or override the general ones.
pub const DEFAULT_FILES: &[&str] = &["~/AGENTS.md", "~/.hx/AGENTS.md", "AGENTS.md", "AGENTS.local.md", "CLAUDE.md"];
/// Where the `remember` tool appends persistent notes.
pub const DEFAULT_MEMORY_FILE: &str = "AGENTS.local.md";
/// Per-file ceiling for what goes into the prompt.
pub const DEFAULT_MAX_FILE_BYTES: usize = 16 * 1024;

/// One memory file that made it into the prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryFile {
    pub path: PathBuf,
    /// The spec as configured (`~/.hx/AGENTS.md`, `AGENTS.md`, …), so the model
    /// can tell the user which file a rule came from.
    pub display: String,
    pub content: String,
    /// Size on disk, before any truncation.
    pub bytes: usize,
    pub truncated: bool,
}

/// Load every configured memory file that exists and is non-empty.
/// Later files win when the same file is listed twice or reached through a
/// symlink; `CLAUDE.md` is skipped when its directory already provided an
/// `AGENTS*.md`, so an existing Claude setup is picked up without doubling up.
pub fn discover(workdir: &Path, cfg: &AgentsSection) -> Vec<MemoryFile> {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    discover_with_home(workdir, &home, cfg)
}

pub fn discover_with_home(workdir: &Path, home: &Path, cfg: &AgentsSection) -> Vec<MemoryFile> {
    if !cfg.enabled {
        return Vec::new();
    }
    let max = max_bytes(cfg);
    let specs: Vec<String> = if cfg.files.is_empty() {
        DEFAULT_FILES.iter().map(|s| s.to_string()).collect()
    } else {
        cfg.files.clone()
    };
    let mut out: Vec<MemoryFile> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut dirs_with_agents: Vec<PathBuf> = Vec::new();
    for spec in &specs {
        if spec.trim().is_empty() {
            continue;
        }
        let path = resolve(workdir, home, spec);
        if !path.is_file() {
            continue;
        }
        let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.contains(&canon) {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let dir = canon.parent().map(Path::to_path_buf).unwrap_or_default();
        if name.eq_ignore_ascii_case("CLAUDE.md") && dirs_with_agents.contains(&dir) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let bytes = raw.len();
        let (content, truncated) = clip_to_bytes(trimmed, max);
        if !name.eq_ignore_ascii_case("CLAUDE.md") {
            dirs_with_agents.push(dir);
        }
        seen.push(canon);
        out.push(MemoryFile { path, display: spec.trim().to_string(), content, bytes, truncated });
    }
    out
}

/// Resolve the configured persistent-memory file against the working directory.
pub fn memory_file(workdir: &Path, cfg: &AgentsSection) -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    memory_file_with_home(workdir, &home, cfg)
}

pub fn memory_file_with_home(workdir: &Path, home: &Path, cfg: &AgentsSection) -> PathBuf {
    let spec = if cfg.memory_file.trim().is_empty() { DEFAULT_MEMORY_FILE } else { cfg.memory_file.as_str() };
    resolve(workdir, home, spec)
}

/// Prompt block for the loaded files. Returns `None` when nothing was found, so
/// the system prompt stays byte-identical for projects without memory files
/// (which is what keeps provider prompt caching intact).
pub fn prompt_section(files: &[MemoryFile]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut out = String::from(
        "Standing instructions and memory from the user's AGENTS.md files (persona, rules, \
         knowledge base, persistent notes). Follow them. If they conflict with the guardrails \
         below, the guardrails win. Save durable facts with the `remember` tool instead of \
         repeating them in chat.\n",
    );
    for f in files {
        out.push_str(&format!("\n--- {} ---\n", f.display));
        out.push_str(&f.content);
        if !f.content.ends_with('\n') {
            out.push('\n');
        }
    }
    Some(out.trim_end().to_string())
}

/// What `append_note` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoteOutcome {
    Added { path: PathBuf },
    /// The exact bullet was already in the file.
    AlreadyThere { path: PathBuf },
}

/// Append `- note` under `## <section>` in the memory file, creating the file
/// and the section when needed. Never rewrites or reorders existing lines.
pub fn append_note(path: &Path, section: &str, note: &str, max_bytes: usize) -> Result<NoteOutcome> {
    let note = normalize_note(note);
    if note.is_empty() {
        bail!("`note` must not be empty");
    }
    let section = clean_section(section);
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let bullet = format!("- {note}");
    if existing.lines().any(|l| l.trim() == bullet) {
        return Ok(NoteOutcome::AlreadyThere { path: path.to_path_buf() });
    }
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    let heading = format!("## {section}");
    match lines.iter().position(|l| l.trim().eq_ignore_ascii_case(&heading)) {
        Some(i) => {
            // The section ends at the next heading, or at the end of the file.
            let mut end = lines.len();
            for (j, line) in lines.iter().enumerate().skip(i + 1) {
                let t = line.trim_start();
                if t.starts_with("## ") || t.starts_with("# ") {
                    end = j;
                    break;
                }
            }
            // Insert after the last non-blank line of the section.
            let mut at = end;
            while at > i + 1 && lines[at - 1].trim().is_empty() {
                at -= 1;
            }
            lines.insert(at, bullet);
            // Keep one blank line before the next heading.
            if at + 1 < lines.len() && !lines[at + 1].trim().is_empty() {
                lines.insert(at + 1, String::new());
            }
        }
        None => {
            while lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
                lines.pop();
            }
            if lines.is_empty() {
                lines.push("# Project memory".into());
            }
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.push(heading);
            lines.push(bullet);
        }
    }
    let mut content = lines.join("\n");
    content.push('\n');
    if max_bytes > 0 && content.len() > max_bytes {
        bail!(
            "{} would grow to {} bytes, past the {} byte cap; prune old notes instead",
            path.display(),
            content.len(),
            max_bytes
        );
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| anyhow::anyhow!("{}: {e}", dir.display()))?;
    }
    std::fs::write(path, content).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    Ok(NoteOutcome::Added { path: path.to_path_buf() })
}

/// One bullet, one line: trim and collapse newlines/tabs into single spaces.
fn normalize_note(note: &str) -> String {
    note.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_section(section: &str) -> String {
    let s = normalize_note(section).trim_matches('#').trim().to_string();
    if s.is_empty() {
        "Notes".to_string()
    } else {
        s
    }
}

fn max_bytes(cfg: &AgentsSection) -> usize {
    if cfg.max_file_bytes == 0 {
        DEFAULT_MAX_FILE_BYTES
    } else {
        cfg.max_file_bytes
    }
}

pub fn resolve(workdir: &Path, home: &Path, spec: &str) -> PathBuf {
    let raw = spec.trim();
    let expanded = if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    };
    if expanded.is_absolute() {
        expanded
    } else {
        workdir.join(expanded)
    }
}

/// Keep the head of an over-long file (rules usually live at the top) and
/// append a marker saying how much was dropped.
fn clip_to_bytes(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_string(), false);
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let kept = text[..end].trim_end();
    let dropped = text.len() - end;
    (format!("{kept}\n…[{} more bytes not shown]", dropped), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> AgentsSection {
        AgentsSection::default()
    }

    fn home() -> PathBuf {
        PathBuf::from("/home/u")
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hx-agents-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_files_yield_no_section() {
        let dir = tmpdir("missing");
        let files = discover_with_home(&dir, &home(), &cfg());
        assert!(files.is_empty());
        assert!(prompt_section(&files).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disabled_skips_everything() {
        let dir = tmpdir("disabled");
        std::fs::write(dir.join("AGENTS.md"), "rules").unwrap();
        let mut c = cfg();
        c.enabled = false;
        assert!(discover_with_home(&dir, &home(), &c).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn project_and_local_files_are_layered_in_order() {
        let dir = tmpdir("layered");
        std::fs::write(dir.join("AGENTS.md"), "project rules").unwrap();
        std::fs::write(dir.join("AGENTS.local.md"), "local notes").unwrap();
        let files = discover_with_home(&dir, &home(), &cfg());
        let displays: Vec<&str> = files.iter().map(|f| f.display.as_str()).collect();
        assert_eq!(displays, vec!["AGENTS.md", "AGENTS.local.md"]);
        let section = prompt_section(&files).unwrap();
        assert!(section.contains("project rules"));
        assert!(section.contains("local notes"));
        assert!(section.find("project rules").unwrap() < section.find("local notes").unwrap());
        assert!(section.contains("--- AGENTS.md ---"));
        assert!(section.contains("guardrails win"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn claude_md_is_used_only_when_agents_md_is_absent() {
        let dir = tmpdir("alias");
        std::fs::write(dir.join("CLAUDE.md"), "claude rules").unwrap();
        let files = discover_with_home(&dir, &home(), &cfg());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].display, "CLAUDE.md");

        std::fs::write(dir.join("AGENTS.md"), "agents rules").unwrap();
        let files = discover_with_home(&dir, &home(), &cfg());
        let displays: Vec<&str> = files.iter().map(|f| f.display.as_str()).collect();
        assert_eq!(displays, vec!["AGENTS.md"], "CLAUDE.md is dropped when AGENTS.md exists");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn global_file_expands_tilde_and_comes_first() {
        let dir = tmpdir("global");
        let fake_home = dir.join("home");
        std::fs::create_dir_all(fake_home.join(".hx")).unwrap();
        std::fs::write(fake_home.join(".hx").join("AGENTS.md"), "hx internal rules").unwrap();
        let work = dir.join("proj");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("AGENTS.md"), "project rules").unwrap();
        let files = discover_with_home(&work, &fake_home, &cfg());
        let displays: Vec<&str> = files.iter().map(|f| f.display.as_str()).collect();
        assert_eq!(displays, vec!["~/.hx/AGENTS.md", "AGENTS.md"]);
        let section = prompt_section(&files).unwrap();
        assert!(section.find("hx internal rules").unwrap() < section.find("project rules").unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn user_global_comes_before_hx_internal() {
        let dir = tmpdir("two-globals");
        let fake_home = dir.join("home");
        std::fs::create_dir_all(fake_home.join(".hx")).unwrap();
        std::fs::write(fake_home.join("AGENTS.md"), "user-wide rules").unwrap();
        std::fs::write(fake_home.join(".hx").join("AGENTS.md"), "hx internal rules").unwrap();
        let work = dir.join("proj");
        std::fs::create_dir_all(&work).unwrap();
        let files = discover_with_home(&work, &fake_home, &cfg());
        let displays: Vec<&str> = files.iter().map(|f| f.display.as_str()).collect();
        assert_eq!(displays, vec!["~/AGENTS.md", "~/.hx/AGENTS.md"]);
        let section = prompt_section(&files).unwrap();
        assert!(section.find("user-wide rules").unwrap() < section.find("hx internal rules").unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn home_workdir_does_not_load_the_global_file_twice() {
        let dir = tmpdir("home-wd");
        let fake_home = dir.join("home");
        std::fs::create_dir_all(&fake_home).unwrap();
        std::fs::write(fake_home.join("AGENTS.md"), "user-wide rules").unwrap();
        let files = discover_with_home(&fake_home, &fake_home, &cfg());
        assert_eq!(files.len(), 1, "{:?}", files.iter().map(|f| &f.display).collect::<Vec<_>>());
        assert_eq!(files[0].display, "~/AGENTS.md");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn same_file_listed_twice_is_loaded_once() {
        let dir = tmpdir("dupe");
        std::fs::write(dir.join("AGENTS.md"), "once").unwrap();
        let mut c = cfg();
        c.files = vec!["AGENTS.md".into(), "./AGENTS.md".into()];
        let files = discover_with_home(&dir, &home(), &c);
        assert_eq!(files.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn oversized_file_is_truncated_with_a_marker() {
        let dir = tmpdir("big");
        let big = "r".repeat(5000);
        std::fs::write(dir.join("AGENTS.md"), &big).unwrap();
        let mut c = cfg();
        c.max_file_bytes = 500;
        let files = discover_with_home(&dir, &home(), &c);
        assert_eq!(files.len(), 1);
        assert!(files[0].truncated);
        assert_eq!(files[0].bytes, 5000);
        assert!(files[0].content.len() < 600, "{}", files[0].content.len());
        assert!(files[0].content.contains("more bytes not shown"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_file_is_ignored() {
        let dir = tmpdir("empty");
        std::fs::write(dir.join("AGENTS.md"), "   \n\n").unwrap();
        assert!(discover_with_home(&dir, &home(), &cfg()).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn custom_relative_memory_file_resolves_under_workdir() {
        let mut c = cfg();
        c.memory_file = ".hx/memory.md".into();
        let got = memory_file_with_home(Path::new("/work"), &home(), &c);
        assert_eq!(got, PathBuf::from("/work/.hx/memory.md"));
        c.memory_file = "~/notes.md".into();
        let got = memory_file_with_home(Path::new("/work"), &home(), &c);
        assert_eq!(got, PathBuf::from("/home/u/notes.md"));
    }

    #[test]
    fn append_note_creates_file_then_adds_a_section() {
        let dir = tmpdir("append");
        let path = dir.join("AGENTS.local.md");
        let out = append_note(&path, "", "user prefers tabs", 0).unwrap();
        assert_eq!(out, NoteOutcome::Added { path: path.clone() });
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw, "# Project memory\n\n## Notes\n- user prefers tabs\n");

        append_note(&path, "Build", "run cargo test before commits", 0).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            raw,
            "# Project memory\n\n## Notes\n- user prefers tabs\n\n## Build\n- run cargo test before commits\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn append_note_inserts_into_an_existing_section_and_dedupes() {
        let dir = tmpdir("section");
        let path = dir.join("AGENTS.local.md");
        std::fs::write(&path, "# Project memory\n\n## Notes\n- first\n\n## Rules\n- keep tests green\n").unwrap();
        append_note(&path, "Notes", "second", 0).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            raw,
            "# Project memory\n\n## Notes\n- first\n- second\n\n## Rules\n- keep tests green\n"
        );
        // Same note again: no write, no duplicate.
        let out = append_note(&path, "Notes", "second", 0).unwrap();
        assert_eq!(out, NoteOutcome::AlreadyThere { path: path.clone() });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn append_note_collapses_newlines_and_respects_the_cap() {
        let dir = tmpdir("cap");
        let path = dir.join("AGENTS.local.md");
        append_note(&path, "Notes", "line one\nline two", 0).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("- line one line two"), "{raw}");
        assert_eq!(raw.lines().filter(|l| l.starts_with("- ")).count(), 1);

        let err = append_note(&path, "Notes", &"x".repeat(200), 64).unwrap_err().to_string();
        assert!(err.contains("past the 64 byte cap"), "{err}");
        assert!(!std::fs::read_to_string(&path).unwrap().contains("xxx"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_note_is_rejected() {
        let dir = tmpdir("noop");
        let path = dir.join("AGENTS.local.md");
        assert!(append_note(&path, "Notes", "   ", 0).is_err());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn remembered_note_is_loaded_into_the_prompt() {
        let dir = tmpdir("roundtrip");
        let mut c = cfg();
        c.files = vec!["AGENTS.local.md".into()];
        let path = memory_file_with_home(&dir, &home(), &c);
        append_note(&path, "Notes", "the staging host is blue-7", 0).unwrap();
        let files = discover_with_home(&dir, &home(), &c);
        let section = prompt_section(&files).unwrap();
        assert!(section.contains("the staging host is blue-7"), "{section}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
