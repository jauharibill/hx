//! Open the UI in a window: Chrome's app mode (no tabs or address bar) on
//! macOS when it is installed, else the default browser.

use anyhow::{bail, Result};
use std::process::{Command, Stdio};

fn quiet(cmd: &mut Command) -> std::io::Result<std::process::ExitStatus> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status()
}

pub fn window(url: &str) -> Result<()> {
    if cfg!(target_os = "macos") {
        let app = format!("--app={url}");
        if quiet(Command::new("open").args(["-na", "Google Chrome", "--args", &app])).is_ok_and(|s| s.success()) {
            return Ok(());
        }
        if quiet(Command::new("open").arg(url)).is_ok_and(|s| s.success()) {
            return Ok(());
        }
        bail!("`open` failed");
    }
    if cfg!(target_os = "linux") {
        // xdg-open may block until the browser exits; don't wait for it.
        Command::new("xdg-open").arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        return Ok(());
    }
    bail!("no window opener for this platform")
}
