use serde::Deserialize;
use std::fs;
use std::path::Path;
use std::process::Command;

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/korisame/agy-ghost-prompt/releases/latest";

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
    let out = Command::new("curl")
        .args([
            "-fsSL",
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
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "60", "-o"])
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

pub fn run_update(check_only: bool) -> Result<(), String> {
    let current = env!("CARGO_PKG_VERSION");
    println!("Current version: v{}", current);
    let rel = check_latest_release()?;
    println!("Latest release:  {} ({})", rel.tag_name, rel.html_url);

    if !is_newer_version(current, &rel.tag_name) {
        println!("Already up to date.");
        return Ok(());
    }

    if check_only {
        println!("Update available! Run `agy-ghost-prompt update` to install {}.", rel.tag_name);
        return Ok(());
    }

    // If installed via Homebrew, upgrade through Homebrew so ~/.local/bin never shadows it
    if let Ok(exe) = std::env::current_exe() {
        if let Some(brew_bin) = crate::install::detect_homebrew_bin(&exe) {
            println!("Detected Homebrew install ({}); running `brew upgrade`...", brew_bin.display());
            let brew_status = Command::new("brew")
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
            return Ok(());
        }
    }

    let archive_asset = rel
        .assets
        .iter()
        .find(|a| a.name.ends_with("-macos-universal.tar.gz"))
        .or_else(|| rel.assets.iter().find(|a| a.name.ends_with("-macos-arm64.tar.gz")))
        .ok_or_else(|| format!("no macOS release archive found in {}", rel.tag_name))?;

    let checksum_asset = rel
        .assets
        .iter()
        .find(|a| a.name == "checksums-sha256.txt");

    let work_dir = std::env::temp_dir().join(format!("agy-ghost-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).map_err(|e| format!("mkdir temp dir: {}", e))?;

    let result = (|| -> Result<(), String> {
        let archive_path = work_dir.join(&archive_asset.name);
        println!("Downloading {}...", archive_asset.name);
        download_file(&archive_asset.browser_download_url, &archive_path)?;

        if let Some(cs) = checksum_asset {
            let cs_path = work_dir.join(&cs.name);
            download_file(&cs.browser_download_url, &cs_path)?;
            let cs_text =
                fs::read_to_string(&cs_path).map_err(|e| format!("read checksums: {}", e))?;
            if let Some(expected) = find_expected_sha256(&cs_text, &archive_asset.name) {
                let actual = compute_sha256(&archive_path)?;
                if actual != expected {
                    return Err(format!(
                        "SHA-256 mismatch for {}: expected {}, got {}",
                        archive_asset.name, expected, actual
                    ));
                }
                println!("SHA-256 verified: {}", actual);
            }
        }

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
        Ok(())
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
}
