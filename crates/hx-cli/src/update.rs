use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

const REPO: &str = "jauharibill/hx";
const USER_AGENT: &str = concat!("hx/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub latest_tag: String,
    pub up_to_date: bool,
    pub release_url: Option<String>,
    pub asset: Option<Asset>,
    /// Name this platform would need (e.g. `hx-macos-aarch64`), whether or not
    /// the release actually ships it.
    pub asset_name: String,
}

/// CLI entry point for `hx update [--check] [--force]`.
pub async fn run(check_only: bool, force: bool) -> Result<()> {
    run_with(check_only, force, |line| println!("{line}")).await
}

/// The same, one line at a time to `say`: the full-screen chat cannot have
/// anything print over it.
pub async fn run_with(check_only: bool, force: bool, say: impl Fn(String)) -> Result<()> {
    let info = check().await?;
    say(format!("current : v{}", info.current));
    say(format!("latest  : {}", info.latest_tag));
    if let Some(url) = &info.release_url {
        say(format!("release : {url}"));
    }
    if info.up_to_date && (check_only || !force) {
        say("status  : up to date".into());
        return Ok(());
    }
    if check_only {
        if info.asset.is_none() {
            say(format!("status  : v{} available, but no build for this platform ({})", info.latest, info.asset_name));
            say("        install manually from the release page or via your package manager".into());
        } else {
            say("status  : update available (run `hx update`, or `/update` in the chat)".into());
        }
        return Ok(());
    }
    say(format!("status  : downloading {}", info.latest_tag));
    let path = install(&info).await?;
    say(format!("status  : installed v{} -> {}", info.latest, path.display()));
    say("restart hx to use the new version".into());
    Ok(())
}

/// Fetch the latest GitHub release and compare it with this binary's version.
pub async fn check() -> Result<UpdateInfo> {
    let client = http_client()?;
    let url = release_url();
    let resp = client
        .get(&url)
        .header("user-agent", USER_AGENT)
        .header("accept", "application/vnd.github+json")
        .send()
        .await
        .context("request latest release")?;
    let status = resp.status();
    let body = resp.text().await.context("read release response")?;
    if !status.is_success() {
        bail!("GitHub release check failed (HTTP {status}): {body}");
    }
    let release: Release = serde_json::from_str(&body).context("parse release JSON")?;
    let latest = normalize_version(&release.tag_name);
    let current = env!("CARGO_PKG_VERSION").to_string();
    let up_to_date = !is_newer(&latest, &current);
    let asset_name = expected_asset_name();
    let asset = select_asset(&release);
    Ok(UpdateInfo {
        current,
        latest,
        latest_tag: release.tag_name,
        up_to_date,
        release_url: release.html_url,
        asset,
        asset_name,
    })
}

/// The asset this platform needs, or `None` when the release does not ship it
/// (e.g. macOS builds are not published).
fn select_asset(release: &Release) -> Option<Asset> {
    let name = expected_asset_name();
    release.assets.iter().find(|a| a.name == name).cloned()
}

fn release_url() -> String {
    // Lets a debug build be tried against a local server.
    if cfg!(debug_assertions) {
        if let Ok(url) = std::env::var("HX_UPDATE_URL") {
            return url;
        }
    }
    format!("https://api.github.com/repos/{REPO}/releases/latest")
}

/// Removes a half-downloaded file, also when the update is cancelled. After a
/// successful install the file has been renamed away and this does nothing.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Download the release build for this platform and swap it in for the running
/// executable. Returns the path of that executable.
pub async fn install(info: &UpdateInfo) -> Result<PathBuf> {
    let Some(asset) = &info.asset else {
        bail!("release {} has no build for this platform ({}) — download it from the release page or install via your package manager, or build locally with `cargo build --release`", info.latest_tag, info.asset_name);
    };
    let exe = std::env::current_exe().context("locate current executable")?;
    let dir = exe.parent().ok_or_else(|| anyhow!("current executable has no parent directory"))?;
    let tmp = dir.join(format!(".hx-update-{}-{}", std::process::id(), &uuid::Uuid::new_v4().simple().to_string()[..8]));
    let _partial = Partial(tmp.clone());
    download_to(&asset.browser_download_url, &tmp).await?;
    // Never swap in a binary this machine cannot run (e.g. a Mach-O file
    // published under the linux asset name): keep the working hx instead.
    let head = {
        use std::io::Read as _;
        let mut buf = [0u8; 4];
        let n = std::fs::File::open(&tmp).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
        buf[..n].to_vec()
    };
    if let Err(e) = check_executable_format(&head) {
        return Err(anyhow!(
            "release {} asset {} is broken: {e}; kept the current hx",
            info.latest_tag,
            asset.name
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("chmod {}", tmp.display()))?;
    }
    replace_binary(&tmp, &exe)?;
    Ok(exe)
}

async fn download_to(url: &str, dest: &Path) -> Result<()> {
    let client = http_client()?;
    let resp = client
        .get(url)
        .header("user-agent", USER_AGENT)
        .send()
        .await
        .context("download release asset")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("download failed (HTTP {status})");
    }
    let expected_len = resp.content_length();
    let mut stream = resp.bytes_stream();
    let mut file = tokio::fs::File::create(dest).await.with_context(|| format!("create {}", dest.display()))?;
    let mut written: u64 = 0;
    use tokio::io::AsyncWriteExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("read download stream")?;
        file.write_all(&chunk).await.context("write update file")?;
        written += chunk.len() as u64;
    }
    file.flush().await.context("flush update file")?;
    drop(file);
    if written == 0 {
        bail!("downloaded update file is empty");
    }
    if let Some(expected) = expected_len {
        if written != expected {
            bail!("incomplete download: got {written} of {expected} bytes");
        }
    }
    Ok(())
}

#[cfg(windows)]
fn replace_binary(tmp: &Path, exe: &Path) -> Result<()> {
    let backup = exe.with_extension("old.exe");
    let _ = std::fs::remove_file(&backup);
    if exe.exists() {
        std::fs::rename(exe, &backup).with_context(|| format!("move {} to {}", exe.display(), backup.display()))?;
    }
    if let Err(e) = std::fs::rename(tmp, exe) {
        let _ = std::fs::rename(&backup, exe);
        return Err(e).with_context(|| format!("install update to {}", exe.display()));
    }
    let _ = std::fs::remove_file(&backup);
    Ok(())
}

#[cfg(not(windows))]
fn replace_binary(tmp: &Path, exe: &Path) -> Result<()> {
    std::fs::rename(tmp, exe).with_context(|| format!("replace {} (check permissions)", exe.display()))?;
    Ok(())
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .context("build http client")
}

fn normalize_version(tag: &str) -> String {
    tag.trim().trim_start_matches(['v', 'V']).to_string()
}

fn parse_version(v: &str) -> (u64, u64, u64) {
    let normalized = normalize_version(v);
    let core = normalized.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// True when `latest` is a strictly newer semantic version than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    parse_version(latest) > parse_version(current)
}

/// Expected GitHub release asset name for this platform, e.g. `hx-linux-x86_64`.
pub fn expected_asset_name() -> String {
    let os = std::env::consts::OS;
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "arm" => "arm",
        other => other,
    };
    let ext = if os == "windows" { ".exe" } else { "" };
    format!("hx-{os}-{arch}{ext}")
}

/// Check the first bytes of a downloaded binary against this platform's
/// executable format (ELF on Linux, Mach-O on macOS, PE on Windows).
pub fn check_executable_format(head: &[u8]) -> std::result::Result<(), String> {
    let kind = match head {
        [0x7f, b'E', b'L', b'F', ..] => "ELF (Linux)",
        [0xcf, 0xfa, 0xed, 0xfe, ..] | [0xce, 0xfa, 0xed, 0xfe, ..] | [0xca, 0xfe, 0xba, 0xbe, ..] => "Mach-O (macOS)",
        [b'M', b'Z', ..] => "PE (Windows)",
        _ => "unknown",
    };
    let want = match std::env::consts::OS {
        "linux" => "ELF (Linux)",
        "macos" => "Mach-O (macOS)",
        "windows" => "PE (Windows)",
        // Other platforms: no check rather than a false alarm.
        _ => return Ok(()),
    };
    if kind == want {
        Ok(())
    } else {
        Err(format!("it is a {kind} binary, this machine needs {want}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_format_matches_platform() {
        let elf = [0x7f, b'E', b'L', b'F'];
        let macho = [0xcf, 0xfa, 0xed, 0xfe];
        let html = *b"<htm";
        if cfg!(target_os = "linux") {
            assert!(check_executable_format(&elf).is_ok());
            assert!(check_executable_format(&macho).unwrap_err().contains("Mach-O"));
        }
        if cfg!(target_os = "macos") {
            assert!(check_executable_format(&macho).is_ok());
            assert!(check_executable_format(&elf).unwrap_err().contains("ELF"));
        }
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(check_executable_format(&html).is_err(), "an error page is not a binary");
            assert!(check_executable_format(&[]).is_err());
        }
    }

    #[test]
    fn semver_comparison() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("v1.0.10", "1.0.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert_eq!(normalize_version("v0.2.0"), "0.2.0");
        assert_eq!(parse_version("1.2.3-beta.1"), (1, 2, 3));
    }

    #[test]
    fn parses_release_json_and_selects_asset() {
        let raw = r#"{
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/jauharibill/hx/releases/tag/v0.2.0",
            "assets": [
                {"name": "other", "browser_download_url": "https://example.test/other"},
                {"name": "hx-linux-x86_64", "browser_download_url": "https://example.test/hx"}
            ]
        }"#;
        let release: Release = serde_json::from_str(raw).unwrap();
        assert_eq!(release.tag_name, "v0.2.0");
        let asset = release.assets.iter().find(|a| a.name == expected_asset_name());
        if expected_asset_name() == "hx-linux-x86_64" {
            assert_eq!(asset.unwrap().browser_download_url, "https://example.test/hx");
        }
        assert!(expected_asset_name().starts_with("hx-"));
    }

    #[test]
    fn select_asset_present_for_this_platform() {
        let name = expected_asset_name();
        let raw = format!(
            r#"{{"tag_name":"v9.9.9","assets":[{{"name":"{name}","browser_download_url":"u"}}]}}"#
        );
        let release: Release = serde_json::from_str(&raw).unwrap();
        assert_eq!(select_asset(&release).unwrap().browser_download_url, "u");
    }

    #[test]
    fn select_asset_missing_for_this_platform_is_none() {
        // The current release pipeline only publishes Linux builds, so a
        // macOS binary must not see a phantom asset and promise a self-update.
        let raw = r#"{"tag_name":"v9.9.9","assets":[
            {"name":"hx-linux-x86_64","browser_download_url":"u"}
        ]}"#;
        let release: Release = serde_json::from_str(raw).unwrap();
        if expected_asset_name() != "hx-linux-x86_64" {
            assert!(select_asset(&release).is_none());
        }
    }
}
