use crate::state::ActionChip;
use serde::Deserialize;
use std::ffi::c_void;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_DIRTY_FILENAMES: usize = 5;
const MAX_ERROR_LINE_CHARS: usize = 140;
const GIT_TIMEOUT_MS: u64 = 150;
const MAX_GIT_STDOUT_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPulse {
    pub repo_name: String,
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
    pub modified_count: usize,
    pub untracked_count: usize,
    pub conflict_count: usize,
    pub sample_files: Vec<String>,
}

impl GitPulse {
    pub fn format_line(&self) -> String {
        let mut parts = vec![format!("branch: {}", self.branch)];
        if self.ahead > 0 {
            parts.push(format!("ahead {}", self.ahead));
        }
        if self.behind > 0 {
            parts.push(format!("behind {}", self.behind));
        }
        if self.conflict_count > 0 {
            parts.push(format!("{} conflicted", self.conflict_count));
        }
        if self.modified_count > 0 {
            parts.push(format!("{} modified", self.modified_count));
        }
        if self.untracked_count > 0 {
            parts.push(format!("{} untracked", self.untracked_count));
        }
        if self.conflict_count == 0 && self.modified_count == 0 && self.untracked_count == 0 {
            parts.push("clean".to_string());
        }

        let files_suffix = if self.sample_files.is_empty() {
            String::new()
        } else {
            format!(" [files: {}]", self.sample_files.join(", "))
        };

        format!(
            "- Repo: {} ({}){}",
            self.repo_name,
            parts.join(", "),
            files_suffix
        )
    }
}

fn is_ignored_dir(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.is_empty() || s == "/" || s == "/tmp" || s == "/private/tmp"
}

fn percent_decode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn uri_or_path_to_pathbuf(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() {
        return None;
    }
    let stripped = if let Some(rest) = trimmed.strip_prefix("file://") {
        let rest = rest.split('#').next().unwrap_or(rest);
        percent_decode_path(rest)
    } else {
        trimmed.to_string()
    };
    if !stripped.starts_with('/') {
        return None;
    }
    let pb = PathBuf::from(stripped);
    if is_ignored_dir(&pb) {
        None
    } else {
        Some(pb)
    }
}

/// Parses SQLite `workspace_uris` (JSON array or delimited list) into usable local paths.
pub fn parse_workspace_uris(raw: &str) -> Vec<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(arr) = serde_json::from_str::<Vec<String>>(trimmed) {
        return arr
            .iter()
            .filter_map(|s| uri_or_path_to_pathbuf(s))
            .collect();
    }
    trimmed
        .split(['\n', ','])
        .filter_map(uri_or_path_to_pathbuf)
        .collect()
}

/// Walks upward in pure Rust (<0.05ms) to locate the nearest `.git` root without spawning git.
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut cur = if start.is_file() {
        start.parent()?.to_path_buf()
    } else if start.is_dir() {
        start.to_path_buf()
    } else {
        return None;
    };

    for _ in 0..16 {
        if is_ignored_dir(&cur) {
            return None;
        }
        if cur.join(".git").exists() {
            return Some(cur);
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

/// Fallback when a conversation has no attached workspace: extract the most recently referenced
/// local filesystem paths ONLY from the latest turn (since the final `USER_INPUT`) so git pulse
/// never pulls dirty state from an old repo after a topic pivot in a long chat.
pub fn extract_recent_paths_from_transcript(transcript_content: &str) -> Vec<PathBuf> {
    let mut latest_turn_lines: Vec<&str> = Vec::new();
    let mut parsed_any = false;
    for line in transcript_content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(step) = serde_json::from_str::<RawTranscriptStep>(trimmed) {
            parsed_any = true;
            if step.step_type == "USER_INPUT" {
                latest_turn_lines.clear();
            }
            latest_turn_lines.push(trimmed);
        }
    }

    let scan_lines: Vec<&str> = if parsed_any {
        latest_turn_lines
    } else {
        let all: Vec<&str> = transcript_content.lines().collect();
        let start = all.len().saturating_sub(24);
        all[start..].to_vec()
    };

    let mut out = Vec::new();
    for line in scan_lines.into_iter().rev() {
        let mut cursor = line;
        while let Some(idx) = cursor.find("file:///") {
            let tail = &cursor[idx..];
            let end = tail
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '`' | '>' | ']' | '\\')
                })
                .unwrap_or(tail.len());
            if let Some(pb) = uri_or_path_to_pathbuf(&tail[..end]) {
                if !pb.to_string_lossy().contains("/.gemini/antigravity/brain/")
                    && !out.contains(&pb)
                {
                    out.push(pb);
                    if out.len() >= 8 {
                        return out;
                    }
                }
            }
            cursor = &tail[end..];
        }
    }
    out
}

/// Parses `git status --porcelain=v2 --branch` output cleanly into a `GitPulse`.
pub fn parse_porcelain_v2(repo_name: &str, stdout: &str) -> Option<GitPulse> {
    let mut branch = String::new();
    let mut ahead = 0u32;
    let mut behind = 0u32;
    let mut modified_count = 0usize;
    let mut untracked_count = 0usize;
    let mut conflict_count = 0usize;
    let mut sample_files: Vec<String> = Vec::new();

    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            branch = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for tok in rest.split_whitespace() {
                if let Some(a) = tok.strip_prefix('+') {
                    ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = tok.strip_prefix('-') {
                    behind = b.parse().unwrap_or(0);
                }
            }
        } else if line.starts_with("1 ") {
            modified_count += 1;
            // Format: 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
            if let Some(path) = line.splitn(9, ' ').nth(8) {
                push_sample(&mut sample_files, path);
            }
        } else if line.starts_with("2 ") {
            modified_count += 1;
            // Format: 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\t<origPath>
            if let Some(rest) = line.splitn(10, ' ').nth(9) {
                let path = rest.split('\t').next().unwrap_or(rest);
                push_sample(&mut sample_files, path);
            }
        } else if line.starts_with("u ") {
            conflict_count += 1;
            if let Some(path) = line.splitn(11, ' ').nth(10) {
                push_sample(&mut sample_files, path);
            }
        } else if let Some(path) = line.strip_prefix("? ") {
            untracked_count += 1;
            push_sample(&mut sample_files, path.trim());
        }
    }

    if branch.is_empty() {
        return None;
    }

    Some(GitPulse {
        repo_name: repo_name.to_string(),
        branch,
        ahead,
        behind,
        modified_count,
        untracked_count,
        conflict_count,
        sample_files,
    })
}

fn push_sample(out: &mut Vec<String>, path: &str) {
    let p = path.trim();
    if p.is_empty() || out.len() >= MAX_DIRTY_FILENAMES {
        return;
    }
    if !out.iter().any(|existing| existing == p) {
        out.push(p.to_string());
    }
}

fn resolve_git_bin() -> &'static str {
    for cand in ["/usr/bin/git", "/opt/homebrew/bin/git", "/usr/local/bin/git"] {
        if Path::new(cand).is_file() {
            return cand;
        }
    }
    "git"
}

/// Runs `git --no-optional-locks status --porcelain=v2 --branch` with a strict 150ms deadline
/// and 16 KB stdout cap so even huge monorepos never stall or block on pipe buffers.
pub fn collect_git_pulse(repo_root: &Path) -> Option<GitPulse> {
    let repo_name = repo_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "repo".to_string());

    let mut child = Command::new(resolve_git_bin())
        .arg("-C")
        .arg(repo_root)
        .arg("--no-optional-locks")
        .args(["status", "--porcelain=v2", "--branch"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let stdout_pipe = child.stdout.take()?;
    let fd = stdout_pipe.as_raw_fd();
    let deadline = Instant::now() + Duration::from_millis(GIT_TIMEOUT_MS);
    let mut buf = Vec::with_capacity(2048);
    let mut timed_out = false;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            break;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, remaining.as_millis().clamp(1, 150) as i32) };
        if rc <= 0 {
            if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            timed_out = true;
            break;
        }
        if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let mut chunk = [0u8; 2048];
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut c_void, chunk.len()) };
            if n <= 0 {
                break;
            }
            let take = (n as usize).min(MAX_GIT_STDOUT_BYTES.saturating_sub(buf.len()));
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= MAX_GIT_STDOUT_BYTES {
                break;
            }
        } else {
            break;
        }
    }

    drop(stdout_pipe);
    if timed_out || buf.len() >= MAX_GIT_STDOUT_BYTES {
        let _ = child.kill();
    }
    let status = child.wait().ok();
    if timed_out {
        return None;
    }
    if buf.len() < MAX_GIT_STDOUT_BYTES && !status.map(|s| s.success()).unwrap_or(false) {
        return None;
    }
    let stdout = String::from_utf8_lossy(&buf);
    parse_porcelain_v2(&repo_name, &stdout)
}

#[derive(Debug, Deserialize)]
struct RawTranscriptStep {
    #[serde(rename = "type", default)]
    step_type: String,
    #[serde(default)]
    content: String,
}

fn first_meaningful_error_line(output: &str) -> Option<String> {
    let markers = [
        "error[",
        "error:",
        "FAILED",
        "panicked at",
        "AssertionError",
        "TypeError:",
        "SyntaxError:",
        "Exception:",
        "fatal:",
        "Error:",
    ];
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Created At:")
            || trimmed.starts_with("Completed At:")
            || trimmed.starts_with("Command exited with code")
        {
            continue;
        }
        if markers.iter().any(|m| trimmed.contains(m)) {
            let clipped: String = trimmed.chars().take(MAX_ERROR_LINE_CHARS).collect();
            return Some(clipped);
        }
    }
    None
}

fn extract_exit_code(content: &str) -> Option<i32> {
    for line in content.lines() {
        if let Some(rest) = line.trim().strip_prefix("Command exited with code ") {
            let num = rest.trim_end_matches('.');
            if let Ok(code) = num.parse::<i32>() {
                return Some(code);
            }
        }
    }
    None
}

/// Inspects `GENERIC` tool outputs from the latest turn (after the most recent `USER_INPUT`)
/// to surface unresolved command failures without bloating the prompt with full logs.
pub fn extract_turn_tool_signal(transcript_content: &str) -> Option<String> {
    let mut last_failure: Option<(i32, Option<String>)> = None;
    let mut later_success = false;

    for line in transcript_content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(step) = serde_json::from_str::<RawTranscriptStep>(line) else {
            continue;
        };
        if step.step_type == "USER_INPUT" {
            last_failure = None;
            later_success = false;
        } else if step.step_type == "GENERIC" && !step.content.is_empty() {
            if let Some(code) = extract_exit_code(&step.content) {
                if code != 0 {
                    last_failure = Some((code, first_meaningful_error_line(&step.content)));
                    later_success = false;
                } else if last_failure.is_some() {
                    later_success = true;
                }
            }
        }
    }

    let (code, detail) = last_failure?;
    if later_success {
        return None;
    }
    match detail {
        Some(err) => Some(format!("- Last command failed (exit {}): {}", code, err)),
        None => Some(format!("- Last command failed (exit {})", code)),
    }
}

fn is_generic_user_folder(p: &Path) -> bool {
    let home = std::env::var("HOME").unwrap_or_default();
    if home.is_empty() {
        return false;
    }
    let h = Path::new(&home);
    p == h
        || p == h.join("Desktop")
        || p == h.join("Downloads")
        || p == h.join("Documents")
        || p == h.join("Applications")
}

fn is_noisy_deliverable_path(s: &str) -> bool {
    let lower = s.trim_end_matches('/').to_lowercase();
    lower.starts_with("/tmp")
        || lower.starts_with("/private/tmp")
        || lower.starts_with("/usr/")
        || lower.starts_with("/system/")
        || lower.starts_with("/library/")
        || lower.starts_with("/opt/")
        || lower.starts_with("/var/")
        || lower.starts_with("/dev/")
        || lower.contains("/.system_generated/")
        || lower.contains("/.gemini/antigravity/brain/") && lower.contains("/scratch/")
        || lower.contains("/.git/")
        || lower.ends_with("/.git")
        || lower.contains("/node_modules/")
        || lower.ends_with("/node_modules")
        || lower.contains("/target/")
        || lower.ends_with("/target")
        || lower.contains("/__pycache__/")
        || lower.ends_with("/__pycache__")
        || lower.contains("/.cache/")
        || lower.ends_with("/.cache")
        || lower.contains("/.config/")
        || lower.ends_with("/.config")
}

fn is_build_or_cache_dir_name(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "target"
            | "node_modules"
            | "__pycache__"
            | "build"
            | "dist"
            | "deps"
            | "incremental"
            | "vendor"
            | "venv"
            | "scratch"
            | "tmp"
            | "temp"
            | "cache"
            | "logs"
            | "src"
    )
}

fn dir_has_meaningful_content(p: &Path) -> bool {
    let Ok(entries) = fs::read_dir(p) else {
        return false;
    };
    for entry in entries.flatten().take(8) {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with('.') && s != "CACHEDIR.TAG" {
            return true;
        }
    }
    false
}

fn deliverable_priority(p: &Path) -> Option<(u8, bool)> {
    let meta = fs::metadata(p).ok()?;
    let name = p.file_name()?.to_string_lossy();
    if name.is_empty() || name.starts_with('.') {
        return None;
    }
    if meta.is_dir() {
        if is_generic_user_folder(p) || is_build_or_cache_dir_name(&name) {
            return None;
        }
        // `.app` bundles are directories on macOS: treat as high-priority deliverable
        if name.to_lowercase().ends_with(".app") {
            return Some((95, false));
        }
        // Skip plain Git repo root folders and empty / CACHEDIR.TAG-only cache dirs
        if p.join(".git").exists() || !dir_has_meaningful_content(p) {
            return None;
        }
        return Some((100, true));
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    let score = match ext.as_str() {
        "pptx" | "key" | "pdf" | "docx" | "xlsx" | "glb" | "gltf" | "usdz" | "stl" | "3mf"
        | "step" | "stp" | "mp4" | "mov" | "dmg" | "zip" => 90,
        "html" | "htm" | "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" | "csv" | "md" => 75,
        _ => return None,
    };
    Some((score, false))
}

fn format_action_label(p: &Path) -> String {
    let base = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned());
    let max_chars = 24;
    let clipped: String = if base.chars().count() > max_chars {
        let mut s: String = base.chars().take(max_chars - 1).collect();
        s.push('…');
        s
    } else {
        base
    };
    format!("Open {}", clipped)
}

fn clean_candidate_token(raw: &str) -> Option<PathBuf> {
    let trimmed = raw
        .trim()
        .trim_matches(['`', '"', '\'', '(', ')', '[', ']', '<', '>'])
        .trim_end_matches(['.', ',', ';', ':', '!', '?']);
    if trimmed.is_empty() {
        return None;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        if home.is_empty() {
            return None;
        }
        format!("{}/{}", home, rest)
    } else {
        trimmed.to_string()
    };
    let pb = uri_or_path_to_pathbuf(&expanded)?;
    let s = pb.to_string_lossy();
    if is_noisy_deliverable_path(&s) {
        return None;
    }
    Some(pb)
}

fn collect_paths_from_reply(text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut push = |pb: PathBuf| {
        if !found.contains(&pb) {
            found.push(pb);
        }
    };

    // 1. Explicit `file:///...` links (including percent-encoded spaces)
    let mut cursor = text;
    while let Some(idx) = cursor.find("file:///") {
        let tail = &cursor[idx..];
        let end = tail
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '`' | '>' | ']' | '\\')
            })
            .unwrap_or(tail.len());
        if let Some(pb) = clean_candidate_token(&tail[..end]) {
            push(pb);
        }
        cursor = &tail[end..];
    }

    // 2. Backticked paths (may contain spaces, e.g. `~/Desktop/Export Finale`)
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        let inside = &after[..end];
        if (inside.starts_with('/') || inside.starts_with("~/")) && !inside.contains('\n') {
            if let Some(pb) = clean_candidate_token(inside) {
                push(pb);
            }
        }
        rest = &after[end + 1..];
    }

    // 3. Bare whitespace-delimited absolute / tilde paths
    for tok in text.split_whitespace() {
        if tok.starts_with("/Users/") || tok.starts_with("/Applications/") || tok.starts_with("~/") {
            if let Some(pb) = clean_candidate_token(tok) {
                push(pb);
            }
        }
    }

    found
}

/// Extracts up to 3 verified existing local deliverable files/folders referenced in the
/// assistant's latest reply (`PLANNER_RESPONSE` after the final `USER_INPUT`) for the
/// zero-turn Direct Action Chip (`Option+O`). Pure Rust, zero subprocesses, <1ms.
pub fn extract_turn_deliverables(transcript_content: &str) -> Vec<ActionChip> {
    let mut replies: Vec<String> = Vec::new();
    for line in transcript_content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(step) = serde_json::from_str::<RawTranscriptStep>(line) else {
            continue;
        };
        if step.step_type == "USER_INPUT" {
            replies.clear();
        } else if step.step_type == "PLANNER_RESPONSE" && !step.content.trim().is_empty() {
            replies.push(step.content);
        }
    }

    let mut scored: Vec<(u8, usize, ActionChip)> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut order = 0usize;

    for reply in replies.iter().rev() {
        for pb in collect_paths_from_reply(reply) {
            let key = fs::canonicalize(&pb).unwrap_or_else(|_| pb.clone());
            if seen.contains(&key) {
                continue;
            }
            if let Some((score, is_dir)) = deliverable_priority(&pb) {
                seen.push(key);
                scored.push((
                    score,
                    order,
                    ActionChip {
                        label: format_action_label(&pb),
                        path: pb.to_string_lossy().into_owned(),
                        is_dir,
                    },
                ));
                order += 1;
            }
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(3).map(|(_, _, c)| c).collect()
}

pub struct WorkspaceSnapshot {
    pub pulse: Option<String>,
    pub repo_name: Option<String>,
    pub deliverables: Vec<ActionChip>,
}

/// Collects workspace Git pulse, resolved repo name (for per-project learning), and verified
/// direct-action deliverables from already-extracted turn JSONL content (zero extra file read).
pub fn collect_workspace_snapshot_from_content(
    workspace_paths: &[String],
    cwd: &str,
    workspace_uris: &str,
    transcript_content: &str,
    include_pulse: bool,
    include_deliverables: bool,
) -> WorkspaceSnapshot {
    let deliverables = if include_deliverables {
        extract_turn_deliverables(transcript_content)
    } else {
        Vec::new()
    };

    let mut candidate_dirs: Vec<PathBuf> = Vec::new();
    for p in workspace_paths {
        if let Some(pb) = uri_or_path_to_pathbuf(p) {
            candidate_dirs.push(pb);
        }
    }
    if let Some(pb) = uri_or_path_to_pathbuf(cwd) {
        candidate_dirs.push(pb);
    }
    candidate_dirs.extend(parse_workspace_uris(workspace_uris));
    if candidate_dirs.is_empty() {
        candidate_dirs.extend(extract_recent_paths_from_transcript(transcript_content));
    }

    let mut repo_name: Option<String> = None;
    let mut lines: Vec<String> = Vec::new();
    for cand in &candidate_dirs {
        if let Some(root) = find_git_root(cand) {
            repo_name = root
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty());
            if include_pulse {
                if let Some(pulse) = collect_git_pulse(&root) {
                    lines.push(pulse.format_line());
                }
            }
            break;
        }
    }

    if include_pulse {
        if let Some(tool_line) = extract_turn_tool_signal(transcript_content) {
            lines.push(tool_line);
        }
    }

    let pulse = if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    };

    WorkspaceSnapshot {
        pulse,
        repo_name,
        deliverables,
    }
}

/// Collects workspace Git pulse, resolved repo name, and deliverables from `transcript_path`.
#[allow(dead_code)]
pub fn collect_workspace_snapshot(
    workspace_paths: &[String],
    cwd: &str,
    workspace_uris: &str,
    transcript_path: &str,
    include_pulse: bool,
    include_deliverables: bool,
) -> WorkspaceSnapshot {
    let transcript_content = fs::read_to_string(transcript_path).unwrap_or_default();
    collect_workspace_snapshot_from_content(
        workspace_paths,
        cwd,
        workspace_uris,
        &transcript_content,
        include_pulse,
        include_deliverables,
    )
}

/// Collects a compact 1-3 line workspace & tool pulse (<10ms) to ground follow-up suggestions
/// in actual git state and unresolved command errors.
#[allow(dead_code)]
pub fn build_workspace_pulse(
    workspace_paths: &[String],
    cwd: &str,
    workspace_uris: &str,
    transcript_path: &str,
) -> Option<String> {
    collect_workspace_snapshot(workspace_paths, cwd, workspace_uris, transcript_path, true, false)
        .pulse
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_porcelain_v2_branch_ahead_and_dirty_files() {
        let sample = "\
# branch.oid 2465005
# branch.head main
# branch.upstream origin/main
# branch.ab +2 -0
1 .M N... 100644 100644 100644 abc def src/worker.rs
1 M. N... 100644 100644 100644 abc def src/overlay.rs
2 R. N... 100644 100644 100644 abc def R100 src/new.rs\tsrc/old.rs
? notes.txt
";
        let pulse = parse_porcelain_v2("agy-ghost-prompt", sample).unwrap();
        assert_eq!(pulse.branch, "main");
        assert_eq!(pulse.ahead, 2);
        assert_eq!(pulse.behind, 0);
        assert_eq!(pulse.modified_count, 3);
        assert_eq!(pulse.untracked_count, 1);
        assert_eq!(
            pulse.sample_files,
            vec!["src/worker.rs", "src/overlay.rs", "src/new.rs", "notes.txt"]
        );
        let line = pulse.format_line();
        assert!(line.contains("agy-ghost-prompt"));
        assert!(line.contains("ahead 2"));
        assert!(line.contains("3 modified"));
        assert!(line.contains("src/worker.rs"));
    }

    #[test]
    fn parses_workspace_uris_and_ignores_tmp() {
        let uris = r#"["file:///private/tmp", "file:///Users/dev/my%20app"]"#;
        let parsed = parse_workspace_uris(uris);
        assert_eq!(parsed, vec![PathBuf::from("/Users/dev/my app")]);
    }

    #[test]
    fn extracts_unresolved_tool_failure_only_for_latest_turn() {
        let transcript = "\
{\"type\":\"USER_INPUT\",\"content\":\"old turn\"}
{\"type\":\"GENERIC\",\"content\":\"Command exited with code 1.\\nerror: old failure\"}
{\"type\":\"USER_INPUT\",\"content\":\"new turn\"}
{\"type\":\"GENERIC\",\"content\":\"Command exited with code 101.\\nCommand output:\\nerror: clippy::needless_bool in src/worker.rs:180\"}
";
        let sig = extract_turn_tool_signal(transcript).unwrap();
        assert!(sig.contains("exit 101"));
        assert!(sig.contains("clippy::needless_bool"));

        // If a subsequent command in the same turn exits 0, suppress stale error
        let resolved = format!(
            "{}{{\"type\":\"GENERIC\",\"content\":\"Command exited with code 0.\\nAll tests passed\"}}\n",
            transcript
        );
        assert!(extract_turn_tool_signal(&resolved).is_none());
    }

    #[test]
    fn extracts_recent_paths_ignoring_brain_dir_and_earlier_turns() {
        let line = r#"{"type":"PLANNER_RESPONSE","content":"Fixed [worker.rs](file:///Users/dev/repo/src/worker.rs#L10) and [log](file:///Users/dev/.gemini/antigravity/brain/abc/log.txt)"}"#;
        let paths = extract_recent_paths_from_transcript(line);
        assert_eq!(paths, vec![PathBuf::from("/Users/dev/repo/src/worker.rs")]);

        let multi_turn = "\
{\"type\":\"USER_INPUT\",\"content\":\"old topic\"}
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Edited [old.rs](file:///Users/dev/old-repo/src/old.rs)\"}
{\"type\":\"USER_INPUT\",\"content\":\"new topic\"}
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Checked [new.md](file:///Users/dev/new-repo/README.md)\"}
";
        let latest = extract_recent_paths_from_transcript(multi_turn);
        assert_eq!(latest, vec![PathBuf::from("/Users/dev/new-repo/README.md")]);
    }

    #[test]
    fn extracts_existing_deliverables_prioritizing_dirs_and_docs_over_source() {
        let base = std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir())
            .join(format!(".agy-ghost-deliv-test-{}", std::process::id()));
        // Place inside a non-dot subfolder under HOME only if writable; otherwise use dedicated non-/tmp check via deliverable_priority
        let export_dir = base.join("Export_Deck");
        let empty_dir = base.join("Empty_Folder");
        let target_dir = base.join("target");
        let pdf_file = base.join("summary.pdf");
        let rs_file = base.join("main.rs");
        let _ = fs::create_dir_all(&export_dir);
        let _ = fs::write(export_dir.join("slide1.png"), b"png");
        let _ = fs::create_dir_all(&empty_dir);
        let _ = fs::write(empty_dir.join("CACHEDIR.TAG"), b"Signature");
        let _ = fs::create_dir_all(&target_dir);
        let _ = fs::write(target_dir.join("artifact.bin"), b"bin");
        let _ = fs::write(&pdf_file, b"%PDF-1.4");
        let _ = fs::write(&rs_file, b"fn main() {}");

        let transcript = format!(
            "{{\"type\":\"USER_INPUT\",\"content\":\"old\"}}\n\
             {{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Old [missing.pdf](file:///Users/dev/nope.pdf)\"}}\n\
             {{\"type\":\"USER_INPUT\",\"content\":\"export now\"}}\n\
             {{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Saved [summary.pdf](file://{}), source [main.rs](file://{}), [target](file://{}), [empty](file://{}) inside `{}`\"}}\n",
            pdf_file.display(),
            rs_file.display(),
            target_dir.display(),
            empty_dir.display(),
            export_dir.display()
        );
        let chips = extract_turn_deliverables(&transcript);
        let _ = fs::remove_dir_all(&base);

        // Directory beats PDF, source .rs is skipped, non-existent file is skipped
        assert_eq!(chips.len(), 2);
        assert_eq!(chips[0].label, "Open Export_Deck");
        assert!(chips[0].is_dir);
        assert_eq!(chips[1].label, "Open summary.pdf");
        assert!(!chips[1].is_dir);
    }

    #[test]
    fn resolve_git_bin_finds_valid_git_path() {
        let bin = resolve_git_bin();
        assert!(!bin.is_empty());
        assert!(Path::new(bin).is_file(), "expected git binary at {}", bin);
    }
}
