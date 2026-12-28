use crate::state::{
    append_rotated_log, cache_dir, ensure_private_dir, log_path, now_secs, with_file_lock,
    write_file_atomic,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/korisame/agy-ghost-prompt/releases/latest";
const FALLBACK_RELEASE_URL: &str =
    "https://github.com/korisame/agy-ghost-prompt/releases/latest";
static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Check GitHub Releases at most once every 24 hours in the background.
pub const UPDATE_CHECK_INTERVAL_SECS: u64 = 86_400;

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub html_url: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UpdateCheckState {
    pub last_checked_at: u64,
    pub latest_tag: Option<String>,
    pub html_url: Option<String>,
    /// Ensures we send at most one macOS notification banner per release tag.
    pub notified_tag: Option<String>,
}

pub fn update_check_path() -> PathBuf {
    cache_dir().join("update_check.json")
}

pub fn load_update_state_from(path: &Path) -> UpdateCheckState {
    let Ok(bytes) = fs::read(path) else {
        return UpdateCheckState::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn load_update_state() -> UpdateCheckState {
    load_update_state_from(&update_check_path())
}

pub fn save_update_state_to(path: &Path, st: &UpdateCheckState) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(st).map_err(std::io::Error::other)?;
    write_file_atomic(path, &json, 0o600)
}

pub fn should_check_now(st: &UpdateCheckState, now: u64) -> bool {
    st.last_checked_at == 0 || now.saturating_sub(st.last_checked_at) >= UPDATE_CHECK_INTERVAL_SECS
}

pub fn is_allowed_release_url(url: &str) -> bool {
    !url.is_empty()
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        && url.starts_with("https://github.com/korisame/agy-ghost-prompt/")
}

pub fn is_allowed_download_url(url: &str) -> bool {
    !url.is_empty()
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        && (url.starts_with("https://github.com/korisame/agy-ghost-prompt/releases/download/")
            || url.starts_with("https://objects.githubusercontent.com/")
            || url.starts_with("https://release-assets.githubusercontent.com/"))
}

pub fn is_safe_asset_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && name.chars().all(|c| !c.is_ascii_control())
}

pub fn verify_release_checksum(
    checksums: &str,
    asset_name: &str,
    actual_sha256: &str,
) -> Result<(), String> {
    let expected = find_expected_sha256(checksums, asset_name).ok_or_else(|| {
        format!(
            "checksum entry missing for {} in checksums-sha256.txt; refusing unverified update",
            asset_name
        )
    })?;
    if actual_sha256.to_lowercase() != expected {
        return Err(format!(
            "SHA-256 mismatch for {}: expected {}, got {}",
            asset_name, expected, actual_sha256
        ));
    }
    Ok(())
}

/// Returns `Some((tag, html_url))` if the persisted check cache knows about a release newer
/// than `current_version`. Automatically returns `None` once upgraded.
pub fn cached_available_update_from(
    st: &UpdateCheckState,
    current_version: &str,
) -> Option<(String, String)> {
    let tag = st.latest_tag.as_deref()?;
    if !is_newer_version(current_version, tag) {
        return None;
    }
    let url = st
        .html_url
        .as_deref()
        .filter(|u| is_allowed_release_url(u))
        .unwrap_or(FALLBACK_RELEASE_URL)
        .to_string();
    Some((tag.to_string(), url))
}

pub fn cached_available_update() -> Option<(String, String)> {
    let st = load_update_state();
    cached_available_update_from(&st, env!("CARGO_PKG_VERSION"))
}

pub fn record_check_result(rel: &ReleaseInfo, now: u64) -> UpdateCheckState {
    let path = update_check_path();
    let mut out = UpdateCheckState::default();
    let _ = with_file_lock(&path, || {
        let mut st = load_update_state_from(&path);
        st.last_checked_at = now;
        st.latest_tag = Some(rel.tag_name.clone());
        st.html_url = is_allowed_release_url(&rel.html_url)
            .then(|| rel.html_url.clone())
            .or_else(|| Some(FALLBACK_RELEASE_URL.to_string()));
        out = st.clone();
        save_update_state_to(&path, &st)
    });
    out
}

pub fn mark_notified(tag: &str) {
    let path = update_check_path();
    let _ = with_file_lock(&path, || {
        let mut st = load_update_state_from(&path);
        st.notified_tag = Some(tag.to_string());
        save_update_state_to(&path, &st)
    });
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let cleaned = raw.trim().trim_start_matches('v').split('-').next()?;
    let mut parts = cleaned.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

pub fn find_expected_sha256(checksums: &str, asset_name: &str) -> Option<String> {
    for line in checksums.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(file) = parts.next() else { continue };
        let trimmed_file = file.trim_start_matches('*');
        if trimmed_file == asset_name
            && hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(hash.to_lowercase());
        }
    }
    None
}

pub fn check_latest_release() -> Result<ReleaseInfo, String> {
    let out = Command::new("/usr/bin/curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "10",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: agy-ghost-prompt",
            LATEST_RELEASE_API,
        ])
        .output()
        .map_err(|e| format!("failed to run curl: {}", e))?;

    if !out.status.success() {
        return Err(format!(
            "GitHub API request failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    serde_json::from_slice::<ReleaseInfo>(&out.stdout)
        .map_err(|e| format!("failed to parse GitHub release JSON: {}", e))
}

fn download_file(url: &str, dst: &Path) -> Result<(), String> {
    if !is_allowed_download_url(url) {
        return Err(format!("refusing disallowed download URL: {}", url));
    }
    let out = Command::new("/usr/bin/curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "60",
            "-o",
        ])
        .arg(dst)
        .arg(url)
        .output()
        .map_err(|e| format!("curl failed: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "download failed for {}: {}",
            url,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn compute_sha256(path: &Path) -> Result<String, String> {
    let out = Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .map_err(|e| format!("shasum failed: {}", e))?;
    if !out.status.success() {
        return Err("shasum exited non-zero".to_string());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .split_whitespace()
        .next()
        .map(|s| s.to_lowercase())
        .ok_or_else(|| "unexpected shasum output".to_string())
}

fn sanitize_applescript_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\r' | '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out
}

pub fn format_applescript_notification(title: &str, body: &str) -> String {
    let esc_title = sanitize_applescript_string(title);
    let esc_body = sanitize_applescript_string(body);
    format!(
        "display notification \"{}\" with title \"{}\"",
        esc_body, esc_title
    )
}

pub fn send_macos_notification(title: &str, body: &str) {
    let script = format_applescript_notification(title, body);
    let _ = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .status();
}

/// Resolves `(brew_cli, agy_brew_bin)` when `agy-ghost-prompt` is managed by Homebrew,
/// working both from the CLI and from the `~/Applications/AgyGhostPrompt.app` LaunchAgent daemon.
pub fn detect_installed_homebrew_cli() -> Option<(PathBuf, PathBuf)> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        candidates.push(exe);
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/agy-ghost-prompt"));
    candidates.push(PathBuf::from("/usr/local/bin/agy-ghost-prompt"));

    for cand in candidates {
        if let Some(brew_agy) = crate::install::detect_homebrew_bin(&cand) {
            let brew_cli = brew_agy
                .parent()
                .map(|p| p.join("brew"))
                .filter(|p| p.exists())
                .or_else(|| {
                    [
                        PathBuf::from("/opt/homebrew/bin/brew"),
                        PathBuf::from("/usr/local/bin/brew"),
                    ]
                    .into_iter()
                    .find(|p| p.exists())
                })
                .unwrap_or_else(|| PathBuf::from("brew"));
            return Some((brew_cli, brew_agy));
        }
    }
    None
}

/// Spawns `agy-ghost-prompt update --notify` in its own detached session (`setsid`) so that
/// when `install` runs `launchctl kickstart -k` to restart the daemon on the new version,
/// the updater finishes cleanly and delivers the completion notification.
pub fn spawn_detached_self_update() -> Result<(), String> {
    let cli_bin = detect_installed_homebrew_cli()
        .map(|(_, agy_bin)| agy_bin)
        .or_else(|| std::env::current_exe().ok())
        .ok_or_else(|| "cannot locate agy-ghost-prompt executable".to_string())?;

    let mut cmd = Command::new(&cli_bin);
    cmd.args(["update", "--notify"])
        .env(
            "PATH",
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    cmd.spawn()
        .map_err(|e| format!("failed to launch updater {}: {}", cli_bin.display(), e))?;
    Ok(())
}

pub fn run_update(check_only: bool, notify: bool) -> Result<(), String> {
    let res = run_update_inner(check_only);
    if notify {
        match &res {
            Ok(Some(tag)) => {
                send_macos_notification(
                    "agy-ghost-prompt",
                    &format!("Updated to {} and restarted.", tag),
                );
            }
            Ok(None) => {
                send_macos_notification(
                    "agy-ghost-prompt",
                    &format!("Already up to date (v{}).", env!("CARGO_PKG_VERSION")),
                );
            }
            Err(e) => {
                append_rotated_log(&log_path(), &format!("1-click update failed: {}", e));
                send_macos_notification(
                    "agy-ghost-prompt",
                    "Update failed: run 'agy-ghost-prompt update' in Terminal for details.",
                );
            }
        }
    }
    res.map(|_| ())
}

fn run_update_inner(check_only: bool) -> Result<Option<String>, String> {
    let current = env!("CARGO_PKG_VERSION");
    println!("Current version: v{}", current);
    let rel = check_latest_release()?;
    record_check_result(&rel, now_secs());
    println!("Latest release:  {} ({})", rel.tag_name, rel.html_url);

    if !is_newer_version(current, &rel.tag_name) {
        println!("Already up to date.");
        return Ok(None);
    }

    if check_only {
        println!(
            "Update available! Run `agy-ghost-prompt update` to install {}.",
            rel.tag_name
        );
        return Ok(None);
    }

    // If installed via Homebrew, upgrade through Homebrew so ~/.local/bin never shadows it
    if let Some((brew_cli, brew_bin)) = detect_installed_homebrew_cli() {
        println!(
            "Detected Homebrew install ({}); running `brew update && brew upgrade`...",
            brew_bin.display()
        );
        let _ = Command::new(&brew_cli)
            .args(["update", "--quiet"])
            .status();
        let brew_status = Command::new(&brew_cli)
            .args(["upgrade", "korisame/tap/agy-ghost-prompt"])
            .status()
            .map_err(|e| format!("failed to run brew upgrade: {}", e))?;
        if !brew_status.success() {
            return Err(format!("brew upgrade exited with {:?}", brew_status.code()));
        }
        println!("Refreshing app bundle, hooks, and LaunchAgent...");
        let inst = Command::new(&brew_bin)
            .arg("install")
            .status()
            .map_err(|e| format!("failed to run {}: {}", brew_bin.display(), e))?;
        if !inst.success() {
            return Err(format!("installer exited with {:?}", inst.code()));
        }
        println!("\nUpdated agy-ghost-prompt via Homebrew!");
        return Ok(Some(rel.tag_name));
    }

    let archive_asset = rel
        .assets
        .iter()
        .find(|a| a.name.ends_with("-macos-universal.tar.gz"))
        .or_else(|| rel.assets.iter().find(|a| a.name.ends_with("-macos-arm64.tar.gz")))
        .ok_or_else(|| format!("no macOS release archive found in {}", rel.tag_name))?;

    if !is_safe_asset_filename(&archive_asset.name) {
        return Err(format!(
            "refusing unsafe release asset name: {:?}",
            archive_asset.name
        ));
    }
    if !is_allowed_download_url(&archive_asset.browser_download_url) {
        return Err(format!(
            "refusing untrusted release asset URL: {}",
            archive_asset.browser_download_url
        ));
    }

    let checksum_asset = rel
        .assets
        .iter()
        .find(|a| a.name == "checksums-sha256.txt")
        .ok_or_else(|| {
            format!(
                "release {} is missing checksums-sha256.txt; refusing unverified update",
                rel.tag_name
            )
        })?;
    if !is_safe_asset_filename(&checksum_asset.name) {
        return Err(format!(
            "refusing unsafe checksum asset name: {:?}",
            checksum_asset.name
        ));
    }
    if !is_allowed_download_url(&checksum_asset.browser_download_url) {
        return Err(format!(
            "refusing untrusted checksum asset URL: {}",
            checksum_asset.browser_download_url
        ));
    }

    let base_cache = cache_dir();
    ensure_private_dir(&base_cache).map_err(|e| format!("mkdir private cache dir: {}", e))?;
    let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    let work_dir = base_cache.join(format!(
        ".update-staging-{}-{}-{}",
        std::process::id(),
        now_secs(),
        seq
    ));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&work_dir)
        .map_err(|e| format!("mkdir private staging dir: {}", e))?;

    let result = (|| -> Result<Option<String>, String> {
        let archive_path = work_dir.join(&archive_asset.name);
        println!("Downloading {}...", archive_asset.name);
        download_file(&archive_asset.browser_download_url, &archive_path)?;

        let cs_path = work_dir.join(&checksum_asset.name);
        download_file(&checksum_asset.browser_download_url, &cs_path)?;
        let cs_text =
            fs::read_to_string(&cs_path).map_err(|e| format!("read checksums: {}", e))?;
        let actual = compute_sha256(&archive_path)?;
        verify_release_checksum(&cs_text, &archive_asset.name, &actual)?;
        println!("SHA-256 verified: {}", actual);

        let untar = Command::new("/usr/bin/tar")
            .args(["-xzf"])
            .arg(&archive_path)
            .arg("-C")
            .arg(&work_dir)
            .arg("agy-ghost-prompt")
            .status()
            .map_err(|e| format!("tar failed: {}", e))?;
        if !untar.success() {
            return Err("failed to extract agy-ghost-prompt from archive".to_string());
        }

        let new_bin = work_dir.join("agy-ghost-prompt");
        println!("Installing {}...", rel.tag_name);
        let status = Command::new(&new_bin)
            .arg("install")
            .status()
            .map_err(|e| format!("failed to run new binary install: {}", e))?;
        if !status.success() {
            return Err(format!("installer exited with {:?}", status.code()));
        }
        println!("\nUpdated agy-ghost-prompt to {}!", rel.tag_name);
        Ok(Some(rel.tag_name.clone()))
    })();

    let _ = fs::remove_dir_all(&work_dir);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_cleanly() {
        assert!(is_newer_version("0.2.1", "v0.3.0"));
        assert!(is_newer_version("0.2.1", "0.2.2"));
        assert!(is_newer_version("0.9.9", "v1.0.0"));
        assert!(!is_newer_version("0.3.0", "v0.3.0"));
        assert!(!is_newer_version("0.3.0", "v0.2.1"));
        assert!(!is_newer_version("0.3.0", "invalid"));
    }

    #[test]
    fn extracts_expected_sha256_from_checksums_file() {
        let sample = "\
e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  agy-ghost-prompt-v0.3.0-macos-arm64.tar.gz\n\
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  agy-ghost-prompt-v0.3.0-macos-universal.tar.gz\n";
        assert_eq!(
            find_expected_sha256(sample, "agy-ghost-prompt-v0.3.0-macos-universal.tar.gz").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert!(find_expected_sha256(sample, "missing.tar.gz").is_none());
    }

    #[test]
    fn daily_update_check_interval_and_cache_filtering() {
        let mut st = UpdateCheckState::default();
        assert!(should_check_now(&st, 1_000_000));

        st.last_checked_at = 1_000_000;
        assert!(!should_check_now(&st, 1_000_000 + 3600));
        assert!(!should_check_now(&st, 1_000_000 + UPDATE_CHECK_INTERVAL_SECS - 1));
        assert!(should_check_now(&st, 1_000_000 + UPDATE_CHECK_INTERVAL_SECS));

        st.latest_tag = Some("v0.5.0".into());
        st.html_url = Some("https://github.com/korisame/agy-ghost-prompt/releases/tag/v0.5.0".into());
        assert_eq!(
            cached_available_update_from(&st, "0.4.1"),
            Some((
                "v0.5.0".into(),
                "https://github.com/korisame/agy-ghost-prompt/releases/tag/v0.5.0".into()
            ))
        );
        // Once running v0.5.0+, cached update clears automatically
        assert!(cached_available_update_from(&st, "0.5.0").is_none());
        assert!(cached_available_update_from(&st, "0.6.0").is_none());
    }

    #[test]
    fn update_check_state_roundtrip_on_disk() {
        let path = std::env::temp_dir().join(format!(
            "agy-ghost-update-state-{}-{}.json",
            std::process::id(),
            now_secs()
        ));
        let st = UpdateCheckState {
            last_checked_at: 1_796_300_000,
            latest_tag: Some("v0.5.0".into()),
            html_url: Some("https://example.com/v0.5.0".into()),
            notified_tag: Some("v0.5.0".into()),
        };
        save_update_state_to(&path, &st).unwrap();
        assert_eq!(load_update_state_from(&path), st);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn verify_release_checksum_fails_closed_on_missing_or_mismatch() {
        let good_hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let wrong_hash = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let sample = format!("{}  agy-ghost-prompt-v0.6.6-macos-universal.tar.gz\n", good_hash);
        assert!(verify_release_checksum(
            &sample,
            "agy-ghost-prompt-v0.6.6-macos-universal.tar.gz",
            good_hash
        )
        .is_ok());
        assert!(verify_release_checksum(
            &sample,
            "agy-ghost-prompt-v0.6.6-macos-universal.tar.gz",
            wrong_hash
        )
        .is_err());
        assert!(verify_release_checksum(
            &sample,
            "agy-ghost-prompt-v0.6.6-macos-arm64.tar.gz",
            good_hash
        )
        .is_err());
    }

    #[test]
    fn validates_release_urls_download_urls_and_asset_names() {
        assert!(is_allowed_release_url(
            "https://github.com/korisame/agy-ghost-prompt/releases/tag/v0.6.6"
        ));
        assert!(!is_allowed_release_url("https://evil.example/v0.6.6"));
        assert!(!is_allowed_release_url(
            "http://github.com/korisame/agy-ghost-prompt/releases/tag/v0.6.6"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/korisame/agy-ghost-prompt/releases/tag/v0.6.6\n"
        ));

        assert!(is_allowed_download_url(
            "https://github.com/korisame/agy-ghost-prompt/releases/download/v0.6.6/agy-ghost-prompt-v0.6.6-macos-universal.tar.gz"
        ));
        assert!(is_allowed_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset-123"
        ));
        assert!(is_allowed_download_url(
            "https://release-assets.githubusercontent.com/asset"
        ));
        assert!(!is_allowed_download_url("https://evil.example/pkg.tar.gz"));
        assert!(!is_allowed_download_url(
            "http://objects.githubusercontent.com/asset"
        ));

        assert!(is_safe_asset_filename("agy-ghost-prompt-v0.6.6-macos-universal.tar.gz"));
        assert!(!is_safe_asset_filename("../evil.tar.gz"));
        assert!(!is_safe_asset_filename("dir/evil.tar.gz"));
        assert!(!is_safe_asset_filename("-flag.tar.gz"));
        assert!(!is_safe_asset_filename(".."));
        assert!(!is_safe_asset_filename(""));

        let untrusted = UpdateCheckState {
            last_checked_at: 100,
            latest_tag: Some("v9.9.9".into()),
            html_url: Some("file:///Applications/Calculator.app".into()),
            notified_tag: None,
        };
        assert_eq!(
            cached_available_update_from(&untrusted, "0.6.5"),
            Some(("v9.9.9".into(), FALLBACK_RELEASE_URL.into()))
        );
    }

    #[test]
    fn format_applescript_notification_strips_newlines_and_escapes_quotes() {
        let script = format_applescript_notification(
            "agy\"ghost\n\x00",
            "line1\r\nline2\\path \"quoted\"\ttab",
        );
        assert_eq!(
            script,
            "display notification \"line1  line2\\\\path \\\"quoted\\\" tab\" with title \"agy\\\"ghost \""
        );
        assert!(!script.contains('\n'));
        assert!(!script.contains('\r'));
        assert!(!script.contains('\0'));
    }
}
