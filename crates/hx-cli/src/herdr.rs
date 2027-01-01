//! Herdr desktop-app integration: give the `hx-agent` terminals the Helix
//! logo as their tab/agent icon.
//!
//! Herdr picks a terminal's icon from its program table, keyed by the OSC
//! 7501 `app` name hx reports (`hx-agent`). Its built-in `hx` entry belongs
//! to the Helix *editor*, so without an entry of our own the tab falls back
//! to the generic agent glyph. The logo ships inside the binary and is
//! written into the Herdr app home on first chat, plus a `programs.json`
//! entry pointing at it. An entry the user already wrote is left alone.

use std::path::{Path, PathBuf};

/// One-colour Helix glyph (tinted by Herdr), embedded in the binary.
pub const HELIX_GLYPH: &str = include_str!("../../../assets/helix-glyph.svg");

/// The OSC 7501 `app` name hx reports; also the `programs.json` key.
pub const APP: &str = "hx-agent";

/// Icon path relative to the Herdr app home.
const ICON_REL: &str = "hx/helix.svg";

/// The Herdr app home (`$HERDR_APP_HOME`, else `~/.config/herdr-app`), only
/// when it exists: hx never creates it on machines without Herdr.
fn app_home() -> Option<PathBuf> {
    let dir = match std::env::var_os("HERDR_APP_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => dirs::home_dir()?.join(".config").join("herdr-app"),
    };
    dir.is_dir().then_some(dir)
}

/// Best effort: install the icon if Herdr is present. Errors are ignored
/// (logged at debug) so chat start never fails because of it.
pub fn install_icon() {
    if let Some(home) = app_home() {
        if let Err(e) = install_into(&home) {
            tracing::debug!("herdr icon install skipped: {e:#}");
        }
    }
}

/// Write the glyph (when missing or outdated) and add the `hx-agent` entry
/// to `programs.json` (when absent). Returns whether anything was written.
pub fn install_into(home: &Path) -> anyhow::Result<bool> {
    let mut changed = false;
    let icon = home.join(ICON_REL);
    if std::fs::read_to_string(&icon).ok().as_deref() != Some(HELIX_GLYPH) {
        if let Some(dir) = icon.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&icon, HELIX_GLYPH)?;
        changed = true;
    }

    let file = home.join("programs.json");
    let mut doc: serde_json::Value = match std::fs::read_to_string(&file) {
        Ok(text) if !text.trim().is_empty() => match serde_json::from_str(&text) {
            Ok(v) => v,
            // Never clobber a file the user is mid-way through editing.
            Err(_) => return Ok(changed),
        },
        _ => serde_json::json!({}),
    };
    let Some(root) = doc.as_object_mut() else { return Ok(changed) };
    let programs = root.entry("programs").or_insert_with(|| serde_json::json!({}));
    let Some(programs) = programs.as_object_mut() else { return Ok(changed) };
    if programs.contains_key(APP) {
        return Ok(changed);
    }
    programs.insert(
        APP.to_string(),
        serde_json::json!({
            "name": "Helix",
            "icon": ICON_REL,
            "tint": true,
            "tile": "#14161a",
            "color": "#eceef1",
        }),
    );
    let tmp = file.with_extension("json.hx-tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&doc)? + "\n")?;
    std::fs::rename(&tmp, &file)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hx-herdr-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn installs_icon_and_program_entry_once() {
        let home = temp_home("fresh");
        assert!(install_into(&home).unwrap());
        assert_eq!(std::fs::read_to_string(home.join(ICON_REL)).unwrap(), HELIX_GLYPH);
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("programs.json")).unwrap()).unwrap();
        assert_eq!(doc["programs"][APP]["icon"], ICON_REL);
        assert_eq!(doc["programs"][APP]["tint"], true);
        // Second run is a no-op.
        assert!(!install_into(&home).unwrap());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn keeps_user_entries_and_invalid_files() {
        let home = temp_home("user");
        let file = home.join("programs.json");
        std::fs::write(&file, r#"{"programs":{"lazygit":{"name":"Git"},"hx-agent":{"name":"Mine"}}}"#).unwrap();
        install_into(&home).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(doc["programs"][APP]["name"], "Mine");
        assert_eq!(doc["programs"]["lazygit"]["name"], "Git");

        std::fs::write(&file, "{ broken").unwrap();
        install_into(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ broken");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn adds_entry_next_to_existing_programs() {
        let home = temp_home("merge");
        let file = home.join("programs.json");
        std::fs::write(&file, r#"{"programs":{"lazygit":{"name":"Git"}},"shells":["xonsh"]}"#).unwrap();
        assert!(install_into(&home).unwrap());
        let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(doc["programs"]["lazygit"]["name"], "Git");
        assert_eq!(doc["shells"][0], "xonsh");
        assert_eq!(doc["programs"][APP]["name"], "Helix");
        let _ = std::fs::remove_dir_all(&home);
    }
}
