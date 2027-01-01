//! `hx serve` as an OS service: a launchd LaunchAgent on macOS, a systemd
//! user unit on Linux. Both start at boot/login and restart the gateway when
//! it exits, so the Telegram/Slack bot survives a reboot.

use crate::config::{self, Config};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const LABEL: &str = "id.web.bill.helix.serve";
const UNIT: &str = "hx-serve.service";

pub fn log_path() -> PathBuf {
    config::hx_dir().join("logs").join("serve.log")
}

/// What `install` did, for the setup summary.
pub struct Installed {
    pub kind: &'static str,
    pub file: PathBuf,
    pub note: Option<String>,
}

/// Env vars the gateway needs that a service manager will not inherit from
/// the user's shell: PATH (tools, MCP servers) plus every key/token env var
/// the config points at that is set right now.
fn service_env(cfg: &Config) -> Vec<(String, String)> {
    let mut names: Vec<String> = vec!["PATH".into(), "HX_CONFIG".into()];
    names.push(cfg.model.api_key_env.clone());
    names.extend(cfg.preset.iter().filter_map(|p| p.api_key_env.clone()));
    names.extend(cfg.custom_providers.iter().map(|c| c.api_key_env.clone()));
    names.push(cfg.telegram.bot_token_env.clone());
    names.push(cfg.slack.bot_token_env.clone());
    names.push(cfg.slack.app_token_env.clone());
    names.extend(["HX_TELEGRAM_TOKEN", "HX_SLACK_BOT_TOKEN", "HX_SLACK_APP_TOKEN", "HX_API_KEY"].map(String::from));
    let mut out: Vec<(String, String)> = Vec::new();
    for n in names {
        let n = n.trim().to_string();
        if n.is_empty() || out.iter().any(|(k, _)| *k == n) {
            continue;
        }
        if let Ok(v) = std::env::var(&n) {
            if !v.is_empty() {
                out.push((n, v));
            }
        }
    }
    out
}

fn serve_args(cfg_arg: Option<&Path>, channel: &str) -> Result<Vec<String>> {
    let exe = std::env::current_exe().context("locate hx binary")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let mut args = vec![exe.display().to_string()];
    if let Some(p) = cfg_arg {
        let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        args.push("--config".into());
        args.push(p.display().to_string());
    }
    args.extend(["serve".into(), "--channel".into(), channel.into()]);
    Ok(args)
}

fn write_private(path: &Path, body: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    std::fs::write(path, body).with_context(|| format!("write {}", path.display()))?;
    // It can carry API keys from the environment.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn run(cmd: &str, args: &[&str]) -> Result<std::process::Output> {
    Command::new(cmd).args(args).output().with_context(|| format!("run {cmd}"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn launchd_plist(args: &[String], env: &[(String, String)], log: &Path, workdir: &Path) -> String {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    s.push_str(&format!("  <key>Label</key><string>{LABEL}</string>\n"));
    s.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for a in args {
        s.push_str(&format!("    <string>{}</string>\n", xml_escape(a)));
    }
    s.push_str("  </array>\n");
    if !env.is_empty() {
        s.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        for (k, v) in env {
            s.push_str(&format!("    <key>{}</key><string>{}</string>\n", xml_escape(k), xml_escape(v)));
        }
        s.push_str("  </dict>\n");
    }
    let log = xml_escape(&log.display().to_string());
    s.push_str(&format!("  <key>WorkingDirectory</key><string>{}</string>\n", xml_escape(&workdir.display().to_string())));
    s.push_str("  <key>RunAtLoad</key><true/>\n");
    s.push_str("  <key>KeepAlive</key><true/>\n");
    // Back off a bad token instead of restarting it in a tight loop.
    s.push_str("  <key>ThrottleInterval</key><integer>10</integer>\n");
    s.push_str("  <key>ProcessType</key><string>Background</string>\n");
    s.push_str(&format!("  <key>StandardOutPath</key><string>{log}</string>\n"));
    s.push_str(&format!("  <key>StandardErrorPath</key><string>{log}</string>\n"));
    s.push_str("</dict>\n</plist>\n");
    s
}

fn systemd_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-:=@+,".contains(c)) {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"))
    }
}

pub fn systemd_unit(args: &[String], env: &[(String, String)], log: &Path, workdir: &Path) -> String {
    let exec = args.iter().map(|a| systemd_quote(a)).collect::<Vec<_>>().join(" ");
    let mut s = String::from(
        "[Unit]\nDescription=Helix chat gateway (hx serve)\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\n",
    );
    s.push_str(&format!("ExecStart={exec}\n"));
    s.push_str(&format!("WorkingDirectory={}\n", systemd_quote(&workdir.display().to_string())));
    for (k, v) in env {
        s.push_str(&format!("Environment={}\n", systemd_quote(&format!("{k}={v}"))));
    }
    s.push_str("Restart=always\nRestartSec=10\n");
    let log = log.display().to_string();
    s.push_str(&format!("StandardOutput=append:{log}\nStandardError=append:{log}\n"));
    s.push_str("\n[Install]\nWantedBy=default.target\n");
    s
}

fn plist_path() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

fn unit_path() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".config")).join("systemd/user").join(UNIT)
}

fn uid() -> String {
    run("id", &["-u"]).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

/// Install (or replace) the service and start it now.
pub fn install(cfg_arg: Option<&Path>, cfg: &Config, channel: &str) -> Result<Installed> {
    let args = serve_args(cfg_arg, channel)?;
    let env = service_env(cfg);
    let log = log_path();
    std::fs::create_dir_all(log.parent().unwrap()).context("create ~/.hx/logs")?;
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    let workdir = if cfg.tools.workdir.is_empty() { home } else { PathBuf::from(&cfg.tools.workdir) };

    if cfg!(target_os = "macos") {
        let path = plist_path();
        write_private(&path, &launchd_plist(&args, &env, &log, &workdir))?;
        let domain = format!("gui/{}", uid());
        let target = format!("{domain}/{LABEL}");
        // Replace a loaded copy so the new arguments/tokens apply.
        let _ = run("launchctl", &["bootout", &target]);
        let p = path.display().to_string();
        let mut out = run("launchctl", &["bootstrap", &domain, &p])?;
        if !out.status.success() {
            // bootout is asynchronous; one retry covers the race.
            std::thread::sleep(std::time::Duration::from_secs(1));
            out = run("launchctl", &["bootstrap", &domain, &p])?;
        }
        if !out.status.success() {
            bail!("launchctl bootstrap failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        return Ok(Installed { kind: "launchd LaunchAgent", file: path, note: None });
    }

    if cfg!(target_os = "linux") {
        let path = unit_path();
        write_private(&path, &systemd_unit(&args, &env, &log, &workdir))?;
        for step in [&["--user", "daemon-reload"][..], &["--user", "enable", UNIT], &["--user", "restart", UNIT]] {
            let out = run("systemctl", step)?;
            if !out.status.success() {
                bail!("systemctl {} failed: {}", step.join(" "), String::from_utf8_lossy(&out.stderr).trim());
            }
        }
        // Without lingering a user unit only runs while the user is logged in;
        // with it, it starts at boot (a headless server).
        let user = std::env::var("USER").unwrap_or_default();
        let lingering = run("loginctl", &["show-user", &user, "--property=Linger"])
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("Linger=yes"))
            .unwrap_or(false);
        let note = if lingering || run("loginctl", &["enable-linger", &user]).map(|o| o.status.success()).unwrap_or(false) {
            None
        } else {
            Some(format!("to start at boot without logging in, run: sudo loginctl enable-linger {user}"))
        };
        return Ok(Installed { kind: "systemd user service", file: path, note });
    }

    bail!("autostart is supported on macOS (launchd) and Linux (systemd)")
}

/// Stop the service and remove its file. Ok(false) when none was installed.
pub fn uninstall() -> Result<bool> {
    if cfg!(target_os = "macos") {
        let path = plist_path();
        let _ = run("launchctl", &["bootout", &format!("gui/{}/{LABEL}", uid())]);
        if path.exists() {
            std::fs::remove_file(&path)?;
            return Ok(true);
        }
        return Ok(false);
    }
    if cfg!(target_os = "linux") {
        let path = unit_path();
        let _ = run("systemctl", &["--user", "disable", "--now", UNIT]);
        if path.exists() {
            std::fs::remove_file(&path)?;
            let _ = run("systemctl", &["--user", "daemon-reload"]);
            return Ok(true);
        }
        return Ok(false);
    }
    Ok(false)
}

/// Where `hx serve daemon` records the background gateway (pid + argv),
/// so `restart` can relaunch it with exactly the same arguments.
fn daemon_state_path() -> PathBuf {
    config::hx_dir().join("serve.daemon")
}

/// Serialise a daemon record: first line pid, then one argv entry per line.
pub fn encode_daemon_state(pid: u32, argv: &[String]) -> String {
    let mut s = format!("{pid}\n");
    for a in argv {
        s.push_str(a);
        s.push('\n');
    }
    s
}

pub fn decode_daemon_state(text: &str) -> Option<(u32, Vec<String>)> {
    let mut lines = text.lines();
    let pid = lines.next()?.trim().parse().ok()?;
    let argv: Vec<String> = lines.map(str::to_string).collect();
    (!argv.is_empty()).then_some((pid, argv))
}

fn read_daemon_state() -> Option<(u32, Vec<String>)> {
    decode_daemon_state(&std::fs::read_to_string(daemon_state_path()).ok()?)
}

/// Is the launchd/systemd service installed and loaded?
fn service_loaded() -> bool {
    if cfg!(target_os = "macos") {
        return plist_path().exists()
            && run("launchctl", &["print", &format!("gui/{}/{LABEL}", uid())]).is_ok_and(|o| o.status.success());
    }
    if cfg!(target_os = "linux") {
        return unit_path().exists()
            && run("systemctl", &["--user", "is-enabled", UNIT]).is_ok_and(|o| o.status.success());
    }
    false
}

fn alive(pid: u32) -> bool {
    run("kill", &["-0", &pid.to_string()]).is_ok_and(|o| o.status.success())
}

/// SIGTERM, wait up to 5s, then SIGKILL.
fn terminate(pid: u32) {
    let p = pid.to_string();
    let _ = run("kill", &["-TERM", &p]);
    for _ in 0..50 {
        if !alive(pid) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = run("kill", &["-KILL", &p]);
    std::thread::sleep(std::time::Duration::from_millis(200));
}

/// Spawn `argv` detached (own session/process group), output appended to the log.
fn spawn_detached(argv: &[String]) -> Result<u32> {
    let log = log_path();
    std::fs::create_dir_all(log.parent().unwrap()).context("create ~/.hx/logs")?;
    let out = std::fs::OpenOptions::new().create(true).append(true).open(&log)
        .with_context(|| format!("open {}", log.display()))?;
    let err = out.try_clone()?;
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.spawn().with_context(|| format!("spawn {}", argv[0]))?;
    let pid = child.id();
    // Catch an immediate crash (bad config, missing token) instead of reporting success.
    std::thread::sleep(std::time::Duration::from_millis(800));
    if !alive(pid) {
        bail!("gateway exited right after start - see {}", log.display());
    }
    write_private(&daemon_state_path(), &encode_daemon_state(pid, argv))?;
    Ok(pid)
}

/// `hx serve daemon`: run the gateway in the background.
pub fn daemon(cfg_arg: Option<&Path>, channel: &str, extra: &[String]) -> Result<String> {
    Config::load(cfg_arg).context("config is invalid; not starting")?;
    if service_loaded() {
        bail!("the gateway runs as a service ({status}); use `hx serve restart` instead", status = status());
    }
    if let Some(p) = serve_processes().first() {
        bail!("a gateway is already running (pid {}) - use `hx serve restart`", p.pid);
    }
    let mut argv = serve_args(cfg_arg, channel)?;
    // Global flags (--mode/--model) go after `serve --channel X`; clap accepts both.
    argv.extend(extra.iter().cloned());
    let pid = spawn_detached(&argv)?;
    Ok(format!("gateway started in background (pid {pid})\nlog : {}", log_path().display()))
}

/// `hx serve stop`: stop the service-managed or background gateway.
pub fn stop() -> Result<String> {
    let mut lines = Vec::new();
    if service_loaded() {
        if cfg!(target_os = "macos") {
            let _ = run("launchctl", &["bootout", &format!("gui/{}/{LABEL}", uid())]);
            lines.push("service unloaded (starts again at next login; `hx service install` to load now)".to_string());
        } else {
            let _ = run("systemctl", &["--user", "stop", UNIT]);
            lines.push("service stopped (starts again at next boot/login)".to_string());
        }
    }
    for p in serve_processes() {
        terminate(p.pid);
        lines.push(format!("stopped pid {}", p.pid));
    }
    let _ = std::fs::remove_file(daemon_state_path());
    if lines.is_empty() {
        return Ok("no gateway running".into());
    }
    Ok(lines.join("\n"))
}

/// `hx serve restart`: restart the gateway so it re-reads config.toml
/// (models, presets, providers, channels).
/// Service-managed gateway: env vars / binary path are baked into the
/// launchd plist or systemd unit at `hx service install` time — no CLI
/// validation needed; just kick it.
pub fn restart(_cfg_arg: Option<&Path>) -> Result<String> {
    if service_loaded() {
        if cfg!(target_os = "macos") {
            let out = run("launchctl", &["kickstart", "-k", &format!("gui/{}/{LABEL}", uid())])?;
            if !out.status.success() {
                bail!("launchctl kickstart failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
        } else {
            let out = run("systemctl", &["--user", "restart", UNIT])?;
            if !out.status.success() {
                bail!("systemctl restart failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(800));
        return Ok(format!(
            "service restarted - {}\nnote: env vars/binary path are baked into the service file; after changing those run `hx service install`",
            status()
        ));
    }
    let procs = serve_processes();
    if procs.is_empty() {
        bail!("no gateway running - start one with `hx serve daemon`");
    }
    let state = read_daemon_state();
    // Prefer the recorded argv (exact, survives spaces); fall back to ps args.
    let argv: Vec<String> = match &state {
        Some((pid, argv)) if procs.iter().any(|p| p.pid == *pid) => argv.clone(),
        _ => procs[0].args.split_whitespace().map(str::to_string).collect(),
    };
    for p in &procs {
        terminate(p.pid);
    }
    let pid = spawn_detached(&argv)?;
    let mut msg = format!("gateway restarted in background (pid {pid})\nlog : {}", log_path().display());
    if state.is_none() {
        msg.push_str("\nnote: the old gateway was started by hand; it now runs in the background");
    }
    Ok(msg)
}

/// A running `hx serve` process found in the process table.
#[derive(Debug, PartialEq)]
pub struct ServeProc {
    pub pid: u32,
    pub args: String,
}

/// Parse `ps -axo pid=,args=` output into `hx serve` processes, skipping `own_pid`.
pub fn parse_serve_procs(ps: &str, own_pid: u32) -> Vec<ServeProc> {
    ps.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (pid, args) = line.split_once(char::is_whitespace)?;
            let pid: u32 = pid.parse().ok()?;
            let args = args.trim();
            let mut words = args.split_whitespace();
            let exe = words.next()?;
            let is_hx = Path::new(exe).file_name().is_some_and(|n| n == "hx");
            (pid != own_pid && is_hx && words.next() == Some("serve"))
                .then(|| ServeProc { pid, args: args.to_string() })
        })
        .collect()
}

/// Every `hx serve` process currently running (service-managed or manual).
pub fn serve_processes() -> Vec<ServeProc> {
    match run("ps", &["-axo", "pid=,args="]) {
        Ok(o) if o.status.success() => parse_serve_procs(&String::from_utf8_lossy(&o.stdout), std::process::id()),
        _ => Vec::new(),
    }
}

/// Multi-line report for `hx serve --status` / `hx service status`.
/// Returns the text and whether any gateway is running.
pub fn status_report() -> (String, bool) {
    let svc = status();
    let procs = serve_processes();
    let mut out = format!("service : {svc}\n");
    if procs.is_empty() {
        out.push_str("process : none — hx serve is not running\n");
    } else {
        for p in &procs {
            out.push_str(&format!("process : running (pid {}) — {}\n", p.pid, p.args));
        }
    }
    out.push_str(&format!("log     : {}", log_path().display()));
    (out, !procs.is_empty() || svc.starts_with("running") || svc.starts_with("active"))
}

/// One-line state for `hx service status` / `hx doctor`.
pub fn status() -> String {
    if cfg!(target_os = "macos") {
        if !plist_path().exists() {
            return "not installed".into();
        }
        let out = run("launchctl", &["print", &format!("gui/{}/{LABEL}", uid())]);
        return match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                let pid = text.lines().find_map(|l| l.trim().strip_prefix("pid = ").map(str::to_string));
                match pid {
                    Some(p) => format!("running (pid {p}) — {}", plist_path().display()),
                    None => format!("installed, not running — {}", plist_path().display()),
                }
            }
            _ => format!("installed, not loaded — {}", plist_path().display()),
        };
    }
    if cfg!(target_os = "linux") {
        if !unit_path().exists() {
            return "not installed".into();
        }
        let active = run("systemctl", &["--user", "is-active", UNIT])
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        return format!("{active} — {}", unit_path().display());
    }
    "unsupported on this OS".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> Vec<String> {
        ["/opt/hx", "serve", "--channel", "telegram"].map(String::from).to_vec()
    }

    #[test]
    fn plist_restarts_at_login_and_escapes_values() {
        let env = vec![("HX_API_KEY".to_string(), "a&b<c".to_string())];
        let p = launchd_plist(&args(), &env, Path::new("/h/.hx/logs/serve.log"), Path::new("/h"));
        assert!(p.contains("<key>RunAtLoad</key><true/>"));
        assert!(p.contains("<key>KeepAlive</key><true/>"));
        assert!(p.contains("<string>--channel</string>\n    <string>telegram</string>"));
        assert!(p.contains("<string>a&amp;b&lt;c</string>"));
        assert!(p.contains(&format!("<string>{LABEL}</string>")));
    }

    #[test]
    fn finds_serve_processes_only() {
        let ps = "  1 /sbin/launchd\n 2912 /Users/b/.local/bin/hx serve --channel telegram\n 3000 hx serve\n 3001 hx chat\n 3002 /usr/bin/vim hx serve\n 4000 hx serve --status\n";
        let got = parse_serve_procs(ps, 4000);
        assert_eq!(got.iter().map(|p| p.pid).collect::<Vec<_>>(), vec![2912, 3000]);
        assert_eq!(got[0].args, "/Users/b/.local/bin/hx serve --channel telegram");
    }

    #[test]
    fn daemon_state_roundtrip() {
        let argv = ["/opt/my hx", "serve", "--channel", "all"].map(String::from).to_vec();
        let text = encode_daemon_state(42, &argv);
        assert_eq!(decode_daemon_state(&text), Some((42, argv)));
        assert_eq!(decode_daemon_state("x\n/opt/hx\n"), None);
        assert_eq!(decode_daemon_state("7\n"), None);
    }

    #[test]
    fn unit_restarts_and_quotes() {
        let env = vec![("PATH".to_string(), "/usr/bin:/my dir".to_string())];
        let u = systemd_unit(&args(), &env, Path::new("/h/.hx/logs/serve.log"), Path::new("/h"));
        assert!(u.contains("ExecStart=/opt/hx serve --channel telegram\n"));
        assert!(u.contains("Environment=\"PATH=/usr/bin:/my dir\"\n"));
        assert!(u.contains("Restart=always"));
        assert!(u.contains("WantedBy=default.target"));
        assert_eq!(systemd_quote("50%"), "\"50%%\"");
    }
}
