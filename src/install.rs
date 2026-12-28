use crate::ax;
use crate::state::cache_dir;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEFAULT_BUNDLE_ID: &str = "com.agy-ghost-prompt.app";
const DEFAULT_LAUNCHD_LABEL: &str = "com.agy-ghost-prompt.daemon";
const HOOK_KEY: &str = "agy-ghost-prompt";
const APP_ICON_ICNS: &[u8] = include_bytes!("../assets/AppIcon.icns");

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME environment variable not set"))
}

fn app_bundle_path() -> PathBuf {
    home_dir().join("Applications").join("AgyGhostPrompt.app")
}

fn local_bin_path() -> PathBuf {
    home_dir().join(".local").join("bin").join("agy-ghost-prompt")
}

/// Atomically installs `src` to `dst` with mode `0755`.
/// Homebrew installs binaries with mode `0555` (read-only); plain `fs::copy` preserves `0555`
/// on `dst`, causing subsequent `install` / `brew upgrade` runs to fail with `EACCES`.
/// Writing to a sibling temp file, setting `0755`, and renaming avoids both `EACCES` and
/// modifying a mapped Mach-O executable in place.
fn copy_executable_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    if src == dst {
        return Ok(());
    }
    let parent = dst
        .parent()
        .ok_or_else(|| format!("destination has no parent: {}", dst.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    let name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("agy-ghost-prompt");
    let tmp = parent.join(format!(".{}.{}.tmp", name, std::process::id()));
    fs::copy(src, &tmp).map_err(|e| format!("copy to {}: {}", tmp.display(), e))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod 0755 {}: {}", tmp.display(), e))?;
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename {} -> {}: {}", tmp.display(), dst.display(), e)
    })?;
    Ok(())
}

/// If `exe` resides in a Homebrew Cellar (`<prefix>/Cellar/agy-ghost-prompt/<ver>/bin/agy-ghost-prompt`)
/// or standard Homebrew bin directory (`/opt/homebrew/bin` or `/usr/local/bin`), returns the stable
/// unversioned `<prefix>/bin/agy-ghost-prompt` symlink path so hooks never break across `brew upgrade`
/// and `~/.local/bin/agy-ghost-prompt` never shadows Homebrew.
pub fn homebrew_symlink_for_exe(exe: &Path) -> Option<PathBuf> {
    let raw = exe.to_string_lossy();
    if let Some((prefix, _rest)) = raw.split_once("/Cellar/agy-ghost-prompt/") {
        if !prefix.is_empty() {
            return Some(PathBuf::from(prefix).join("bin").join("agy-ghost-prompt"));
        }
    }
    if raw == "/opt/homebrew/bin/agy-ghost-prompt" || raw == "/usr/local/bin/agy-ghost-prompt" {
        return Some(exe.to_path_buf());
    }
    None
}

pub fn detect_homebrew_bin(exe: &Path) -> Option<PathBuf> {
    let sym = homebrew_symlink_for_exe(exe)?;
    if sym.exists() {
        Some(sym)
    } else {
        None
    }
}

fn hooks_json_path() -> PathBuf {
    home_dir().join(".gemini").join("config").join("hooks.json")
}

fn launch_agents_dir() -> PathBuf {
    home_dir().join("Library").join("LaunchAgents")
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn existing_bundle_id(plist_path: &Path) -> Option<String> {
    let text = fs::read_to_string(plist_path).ok()?;
    let idx = text.find("<key>CFBundleIdentifier</key>")?;
    let after = &text[idx..];
    let s1 = after.find("<string>")? + "<string>".len();
    let s2 = after[s1..].find("</string>")?;
    let id = after[s1..s1 + s2].trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

fn select_signing_identity_from_output(stdout: &str) -> String {
    let mut apple_dev: Option<String> = None;
    let mut fallback: Option<String> = None;
    for line in stdout.lines() {
        // Lines look like: `  1) <40-hex-hash> "Developer ID Application: ..."`
        let trimmed = line.trim();
        let Some(rest) = trimmed.split_once(") ").map(|(_, r)| r) else {
            continue;
        };
        let Some(hash) = rest.split_whitespace().next() else {
            continue;
        };
        if hash.len() != 40 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        if rest.contains("Developer ID Application:") {
            return hash.to_string();
        }
        if apple_dev.is_none() && rest.contains("Apple Development:") {
            apple_dev = Some(hash.to_string());
        }
        if fallback.is_none() {
            fallback = Some(hash.to_string());
        }
    }
    apple_dev.or(fallback).unwrap_or_else(|| "-".to_string())
}

fn detect_signing_identity() -> String {
    if let Ok(explicit) = std::env::var("AGY_GHOST_CODESIGN_ID") {
        if !explicit.trim().is_empty() {
            return explicit.trim().to_string();
        }
    }
    let out = Command::new("security")
        .args(["find-identity", "-v", "-p", "codesigning"])
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            let stdout = String::from_utf8_lossy(&o.stdout);
            return select_signing_identity_from_output(&stdout);
        }
    }
    "-".to_string()
}

fn find_existing_launchd_plist() -> Option<(String, PathBuf)> {
    let dir = launch_agents_dir();
    let entries = fs::read_dir(&dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if name.ends_with(".agy-ghost-prompt.plist")
                || name == format!("{}.plist", DEFAULT_LAUNCHD_LABEL)
            {
                let label = name.trim_end_matches(".plist").to_string();
                return Some((label, p));
            }
        }
    }
    None
}

fn current_uid() -> String {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "501".to_string())
}

fn merge_hooks_value(mut root: Value, bin: &str) -> Result<Value, String> {
    let obj = root
        .as_object_mut()
        .ok_or_else(|| "hooks.json root must be a JSON object".to_string())?;

    obj.insert(
        HOOK_KEY.to_string(),
        json!({
            "PreInvocation": [
                {
                    "type": "command",
                    "command": format!("{} clear", bin),
                    "timeout": 5
                }
            ],
            "Stop": [
                {
                    "type": "command",
                    "command": format!("{} hook", bin),
                    "timeout": 5
                }
            ]
        }),
    );
    Ok(root)
}

fn remove_hooks_value(mut root: Value) -> Value {
    if let Some(obj) = root.as_object_mut() {
        obj.remove(HOOK_KEY);
    }
    root
}

fn merge_hooks_json(bin_path: &Path) -> Result<(), String> {
    let path = hooks_json_path();
    let bin = bin_path.display().to_string();
    crate::state::with_file_lock(&path, || {
        let root: Value = if path.exists() {
            let raw = fs::read_to_string(&path)?;
            if raw.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&raw).map_err(std::io::Error::other)?
            }
        } else {
            json!({})
        };

        let merged = merge_hooks_value(root, &bin).map_err(std::io::Error::other)?;
        let pretty = serde_json::to_string_pretty(&merged).map_err(std::io::Error::other)?;
        crate::state::write_file_atomic(&path, format!("{}\n", pretty).as_bytes(), 0o644)
    })
    .map_err(|e| format!("update hooks.json: {}", e))
}

fn remove_hooks_json_entry() -> Result<(), String> {
    let path = hooks_json_path();
    if !path.exists() {
        return Ok(());
    }
    crate::state::with_file_lock(&path, || {
        let raw = fs::read_to_string(&path)?;
        if raw.trim().is_empty() {
            return Ok(());
        }
        let root: Value = serde_json::from_str(&raw).map_err(std::io::Error::other)?;
        let cleaned = remove_hooks_value(root);
        let pretty = serde_json::to_string_pretty(&cleaned).map_err(std::io::Error::other)?;
        crate::state::write_file_atomic(&path, format!("{}\n", pretty).as_bytes(), 0o644)
    })
    .map_err(|e| format!("clean hooks.json: {}", e))
}

pub fn run_install() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;

    // 1. Resolve CLI binary for hooks without creating a ~/.local/bin shadow over Homebrew
    let local_bin = local_bin_path();
    let hook_bin = if let Some(brew_bin) = detect_homebrew_bin(&exe) {
        if local_bin.exists() && local_bin != brew_bin {
            if let Err(e) = fs::remove_file(&local_bin) {
                eprintln!(
                    "Warning: could not remove shadowing binary {}: {}",
                    local_bin.display(),
                    e
                );
            } else {
                println!(
                    "Removed shadowing binary: {} (using Homebrew binary)",
                    local_bin.display()
                );
            }
        }
        println!("Using Homebrew CLI binary: {}", brew_bin.display());
        brew_bin
    } else {
        copy_executable_atomic(&exe, &local_bin)?;
        println!("Installed CLI binary: {}", local_bin.display());
        local_bin
    };

    // 2. Package ~/Applications/AgyGhostPrompt.app
    let app_dir = app_bundle_path();
    let macos_dir = app_dir.join("Contents").join("MacOS");
    let resources_dir = app_dir.join("Contents").join("Resources");
    let plist_path = app_dir.join("Contents").join("Info.plist");
    let icon_path = resources_dir.join("AppIcon.icns");
    let app_bin = macos_dir.join("agy-ghost-prompt");

    // Preserve any existing CFBundleIdentifier so macOS TCC Accessibility grants stay intact
    let bundle_id = existing_bundle_id(&plist_path).unwrap_or_else(|| DEFAULT_BUNDLE_ID.to_string());

    fs::create_dir_all(&macos_dir).map_err(|e| format!("mkdir app bundle: {}", e))?;
    fs::create_dir_all(&resources_dir).map_err(|e| format!("mkdir app resources: {}", e))?;
    copy_executable_atomic(&exe, &app_bin)?;
    fs::write(&icon_path, APP_ICON_ICNS).map_err(|e| format!("write AppIcon.icns: {}", e))?;

    let info_plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>{}</string>
    <key>CFBundleName</key>
    <string>AgyGhostPrompt</string>
    <key>CFBundleExecutable</key>
    <string>agy-ghost-prompt</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>CFBundleShortVersionString</key>
    <string>{}</string>
    <key>LSUIElement</key>
    <true/>
</dict>
</plist>
"#,
        xml_escape(&bundle_id),
        xml_escape(env!("CARGO_PKG_VERSION"))
    );
    fs::write(&plist_path, info_plist).map_err(|e| format!("write Info.plist: {}", e))?;

    let sign_id = detect_signing_identity();
    let sign_status = Command::new("codesign")
        .args(["--force", "--deep", "--sign", &sign_id])
        .arg(&app_dir)
        .status()
        .map_err(|e| format!("codesign failed to start: {}", e))?;
    if !sign_status.success() {
        return Err(format!("codesign exited with {:?}", sign_status.code()));
    }
    println!(
        "Packaged app bundle: {} (signed: {})",
        app_dir.display(),
        if sign_id == "-" { "ad-hoc" } else { "Keychain cert" }
    );

    // 3. Merge Stop + PreInvocation hooks into ~/.gemini/config/hooks.json
    merge_hooks_json(&hook_bin)?;
    println!("Updated Antigravity hooks: {}", hooks_json_path().display());

    // 4. Write & load LaunchAgent
    let (label, la_plist) = find_existing_launchd_plist().unwrap_or_else(|| {
        let p = launch_agents_dir().join(format!("{}.plist", DEFAULT_LAUNCHD_LABEL));
        (DEFAULT_LAUNCHD_LABEL.to_string(), p)
    });
    if let Some(parent) = la_plist.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir LaunchAgents: {}", e))?;
    }
    let cache = cache_dir();
    crate::state::ensure_private_dir(&cache).map_err(|e| format!("mkdir cache: {}", e))?;
    crate::state::harden_cache_permissions();

    let launch_agent_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{}</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{}</string>
    </array>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>ThrottleInterval</key>
    <integer>2</integer>
    <key>StandardOutPath</key>
    <string>{}/stdout.log</string>
    <key>StandardErrorPath</key>
    <string>{}/stderr.log</string>
</dict>
</plist>
"#,
        xml_escape(&label),
        xml_escape(&bundle_id),
        xml_escape(&app_bin.display().to_string()),
        xml_escape(&cache.display().to_string()),
        xml_escape(&cache.display().to_string())
    );
    fs::write(&la_plist, launch_agent_xml).map_err(|e| format!("write LaunchAgent: {}", e))?;

    let uid = current_uid();
    let domain = format!("gui/{}", uid);
    let domain_target = format!("{}/{}", domain, label);
    let _ = Command::new("launchctl")
        .args(["bootout", &domain_target])
        .output();
    // Wait briefly for launchd to finish tearing down the previous instance before bootstrapping
    std::thread::sleep(std::time::Duration::from_millis(500));

    let mut booted = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(&la_plist)
        .status()
        .map_err(|e| format!("launchctl bootstrap: {}", e))?
        .success();
    if !booted {
        std::thread::sleep(std::time::Duration::from_millis(600));
        booted = Command::new("launchctl")
            .args(["bootstrap", &domain])
            .arg(&la_plist)
            .status()
            .map_err(|e| format!("launchctl bootstrap retry: {}", e))?
            .success();
    }
    if !booted {
        // If launchd already has the job registered, kickstart it cleanly
        let kicked = Command::new("launchctl")
            .args(["kickstart", "-k", &domain_target])
            .status()
            .map_err(|e| format!("launchctl kickstart: {}", e))?
            .success();
        if !kicked {
            return Err("launchctl bootstrap/kickstart failed".to_string());
        }
    }
    println!("Loaded LaunchAgent: {} ({})", label, la_plist.display());

    if !ax::is_trusted() {
        println!(
            "\nNext step: enable AgyGhostPrompt in System Settings -> Privacy & Security -> Accessibility."
        );
        let _ = Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
            .status();
    } else {
        println!("\nDone! agy-ghost-prompt is running.");
    }
    Ok(())
}

pub fn run_uninstall() -> Result<(), String> {
    let uid = current_uid();
    if let Some((label, la_plist)) = find_existing_launchd_plist() {
        let domain_target = format!("gui/{}/{}", uid, label);
        let _ = Command::new("launchctl")
            .args(["bootout", &domain_target])
            .status();
        let _ = fs::remove_file(&la_plist);
        println!("Removed LaunchAgent: {}", la_plist.display());
    }
    let _ = Command::new("pkill").args(["-f", "AgyGhostPrompt"]).status();

    remove_hooks_json_entry()?;
    println!("Cleaned hook entry from: {}", hooks_json_path().display());

    let app_dir = app_bundle_path();
    if app_dir.exists() {
        let _ = fs::remove_dir_all(&app_dir);
        println!("Removed app bundle: {}", app_dir.display());
    }
    let bin_dst = local_bin_path();
    if bin_dst.exists() {
        let _ = fs::remove_file(&bin_dst);
        println!("Removed CLI binary: {}", bin_dst.display());
    }
    let cache = cache_dir();
    if cache.exists() {
        let _ = fs::remove_dir_all(&cache);
        println!("Removed cache dir: {}", cache.display());
    }

    if Path::new("/opt/homebrew/bin/agy-ghost-prompt").exists()
        || Path::new("/usr/local/bin/agy-ghost-prompt").exists()
    {
        println!(
            "\nNote: Homebrew formula is still installed. To remove it too, run:\n  brew uninstall agy-ghost-prompt"
        );
    }

    println!("\nUninstalled agy-ghost-prompt cleanly.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_merge_and_remove_preserves_existing_hooks() {
        let existing = json!({
            "my-linter": {
                "PostToolUse": [{"matcher": "run_command", "hooks": [{"type": "command", "command": "./lint.sh"}]}]
            }
        });
        let merged = merge_hooks_value(existing, "/usr/local/bin/agy-ghost-prompt").unwrap();
        assert!(merged.get("my-linter").is_some());
        assert!(merged.get("agy-ghost-prompt").is_some());
        assert!(merged["agy-ghost-prompt"]["Stop"].is_array());
        assert!(merged["agy-ghost-prompt"]["PreInvocation"].is_array());

        let cleaned = remove_hooks_value(merged);
        assert!(cleaned.get("my-linter").is_some());
        assert!(cleaned.get("agy-ghost-prompt").is_none());
    }

    #[test]
    fn detects_homebrew_unversioned_symlink_for_arm64_and_intel() {
        assert_eq!(
            homebrew_symlink_for_exe(Path::new(
                "/opt/homebrew/Cellar/agy-ghost-prompt/0.3.1/bin/agy-ghost-prompt"
            )),
            Some(PathBuf::from("/opt/homebrew/bin/agy-ghost-prompt"))
        );
        assert_eq!(
            homebrew_symlink_for_exe(Path::new(
                "/usr/local/Cellar/agy-ghost-prompt/0.3.1/bin/agy-ghost-prompt"
            )),
            Some(PathBuf::from("/usr/local/bin/agy-ghost-prompt"))
        );
        assert_eq!(
            homebrew_symlink_for_exe(Path::new("/opt/homebrew/bin/agy-ghost-prompt")),
            Some(PathBuf::from("/opt/homebrew/bin/agy-ghost-prompt"))
        );
        assert_eq!(
            homebrew_symlink_for_exe(Path::new("/Users/dev/.local/bin/agy-ghost-prompt")),
            None
        );
        assert_eq!(
            homebrew_symlink_for_exe(Path::new("/tmp/agy-ghost-prompt")),
            None
        );
    }

    #[test]
    fn copy_executable_atomic_overwrites_readonly_homebrew_mode_0555() {
        let dir = std::env::temp_dir().join(format!(
            "agy-ghost-install-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src-bin");
        let dst = dir.join("dst-bin");
        fs::write(&src, b"new-binary-v2").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o555)).unwrap();
        fs::write(&dst, b"old-binary-v1").unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o555)).unwrap();
        assert_eq!(&APP_ICON_ICNS[..4], b"icns");
        assert!(APP_ICON_ICNS.len() > 8192);

        copy_executable_atomic(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"new-binary-v2");
        assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o755);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn xml_escape_handles_special_plist_chars() {
        assert_eq!(
            xml_escape("a & b <c> \"d\" 'e'"),
            "a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos;"
        );
    }

    #[test]
    fn select_signing_identity_prefers_developer_id_over_apple_dev() {
        let sample = "\
  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Apple Development: dev@example.com (TEAM1)\"\n\
  2) BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB \"Developer ID Application: Example Corp (TEAM2)\"\n\
     2 valid identities found\n";
        assert_eq!(
            select_signing_identity_from_output(sample),
            "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"
        );

        let dev_only = "\
  1) CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC \"Apple Development: dev@example.com (TEAM1)\"\n";
        assert_eq!(
            select_signing_identity_from_output(dev_only),
            "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"
        );

        assert_eq!(select_signing_identity_from_output("0 valid identities found\n"), "-");
    }
}
