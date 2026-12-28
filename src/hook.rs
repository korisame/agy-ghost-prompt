use crate::ax;
use crate::config::load_config;
use crate::state::{
    append_rotated_log, cache_dir, clear_suggestion, is_generic_window_title,
    known_title_for_conversation, load_state, normalize_title, now_secs, save_suggestion,
    title_belongs_to_other_conversation, titles_match_window, AttentionKind, SuggestionEntry,
};
use crate::stats;
use crate::worker::{self, WorkerJob};
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

#[link(name = "sqlite3")]
extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        pp_db: *mut *mut c_void,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_busy_timeout(db: *mut c_void, ms: c_int) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut c_void,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut c_void,
        idx: c_int,
        val: *const c_char,
        n: c_int,
        destructor: isize,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut c_void) -> c_int;
    fn sqlite3_column_int(stmt: *mut c_void, col: c_int) -> c_int;
    fn sqlite3_column_text(stmt: *mut c_void, col: c_int) -> *const u8;
    fn sqlite3_finalize(stmt: *mut c_void) -> c_int;
}

const SQLITE_OK: c_int = 0;
const SQLITE_PERM: c_int = 3;
const SQLITE_BUSY: c_int = 5;
const SQLITE_LOCKED: c_int = 6;
const SQLITE_READONLY: c_int = 8;
const SQLITE_CANTOPEN: c_int = 14;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_TRANSIENT: isize = -1;

pub const INTERNAL_ENV: &str = "AGY_GHOST_PROMPT_INTERNAL";
pub const SUGGESTIONS_SCHEMA: &str = r#"{"type":"object","properties":{"req_id":{"type":"string"},"suggestions":{"type":"array","items":{"type":"string"},"maxItems":3}},"required":["req_id","suggestions"]}"#;

static REQ_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a unique per-request correlation ID echoed back in the JSON schema response
/// so a buffered or late response from another conversation can never be applied to the wrong chat.
pub fn next_request_id(conversation_id: &str) -> String {
    let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    let prefix: String = conversation_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(6)
        .collect();
    if prefix.is_empty() {
        format!("r{}-{}", std::process::id(), seq)
    } else {
        format!("r{}-{}-{}", std::process::id(), seq, prefix)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopHookInput {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    transcript_path: String,
    #[serde(default)]
    termination_reason: String,
    #[serde(default)]
    workspace_paths: Vec<String>,
    #[serde(default)]
    cwd: String,
}

#[derive(Debug, Deserialize)]
struct TranscriptStep {
    #[serde(rename = "type", default)]
    step_type: String,
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvResponse {
    #[serde(default)]
    metadata: ConvMetadata,
    #[serde(default)]
    annotations: ConvAnnotations,
    #[serde(default)]
    state: ConvState,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvMetadata {
    #[serde(default)]
    parent_conversation_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvAnnotations {
    #[serde(default)]
    title: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvState {
    #[serde(default)]
    summary: String,
}

pub fn append_log(msg: &str) {
    append_rotated_log(&cache_dir().join("hook.log"), msg);
}

/// Fast synchronous entrypoint for Antigravity's PreInvocation hook.
/// Clears any previous turn's suggestion for this conversation immediately so
/// nothing stale appears while the agent is actively running.
const MAX_HOOK_STDIN_BYTES: u64 = 256 * 1024;
const MAX_LATEST_TURN_BYTES: usize = 512 * 1024;

fn read_bounded_reader<R: Read>(reader: R, max_bytes: u64) -> String {
    let mut buf = String::new();
    let _ = reader.take(max_bytes).read_to_string(&mut buf);
    buf
}

pub fn run_clear_hook() {
    if std::env::var(INTERNAL_ENV).is_ok() {
        println!("{{}}");
        return;
    }

    let buf = read_bounded_reader(io::stdin(), MAX_HOOK_STDIN_BYTES);

    if let Ok(input) = serde_json::from_str::<StopHookInput>(&buf) {
        if !input.conversation_id.is_empty() {
            // Abort any in-flight generation for this conversation immediately
            let _ = worker::try_cancel(&input.conversation_id);
            if let Ok(title) = resolve_conversation_title(&input.conversation_id) {
                let _ = clear_suggestion(&input.conversation_id, title.as_deref());
            }
        }
    }

    println!("{{}}");
}

/// Fast synchronous entrypoint for Antigravity's Stop hook.
/// Always outputs `{}` and returns in <5ms; dispatches to the daemon's warm worker
/// (or falls back to spawning `generate` detached if the daemon socket is unavailable).
pub fn run_hook() {
    if std::env::var(INTERNAL_ENV).is_ok() {
        println!("{{}}");
        return;
    }

    let buf = read_bounded_reader(io::stdin(), MAX_HOOK_STDIN_BYTES);

    if let Ok(input) = serde_json::from_str::<StopHookInput>(&buf) {
        let should_run = input.termination_reason.is_empty()
            || input.termination_reason == "NO_TOOL_CALL"
            || input.termination_reason == "INJECTED_RESPONSE";

        if should_run && !input.transcript_path.is_empty() {
            let cfg = load_config();
            if cfg.paused {
                println!("{{}}");
                return;
            }
            let mut cands: Vec<&str> = input.workspace_paths.iter().map(String::as_str).collect();
            if !input.cwd.is_empty() {
                cands.push(&input.cwd);
            }
            if cfg.is_project_disabled(&cands) {
                append_log(&format!(
                    "skip disabled project on Stop hook ({})",
                    input.conversation_id
                ));
                println!("{{}}");
                return;
            }

            let job = WorkerJob {
                conversation_id: input.conversation_id.clone(),
                transcript_path: input.transcript_path.clone(),
                workspace_paths: input.workspace_paths.clone(),
                cwd: input.cwd.clone(),
                ls_address: std::env::var("ANTIGRAVITY_LS_ADDRESS")
                    .ok()
                    .filter(|s| !s.is_empty()),
                csrf_token: std::env::var("ANTIGRAVITY_CSRF_TOKEN")
                    .ok()
                    .filter(|s| !s.is_empty()),
            };
            if !worker::try_enqueue(&job) {
                if let Ok(exe) = std::env::current_exe() {
                    let mut cmd = Command::new(exe);
                    cmd.arg("generate")
                        .arg("--conversation-id")
                        .arg(&input.conversation_id)
                        .arg("--transcript")
                        .arg(&input.transcript_path)
                        .env(INTERNAL_ENV, "1")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    let _ = cmd.spawn();
                }
            }
        }
    }

    println!("{{}}");
}

fn strip_user_tags(raw: &str) -> String {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let after = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            return after[..end].trim().to_string();
        }
        return after.trim().to_string();
    }
    raw.trim().to_string()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

pub struct DialogueSnapshot {
    pub dialogue: String,
    pub latest_user_message: String,
    pub latest_assistant_message: String,
    pub latest_exchange_text: String,
    pub recent_user_messages: String,
    pub user_turn_count: usize,
    pub topic_pivoted: bool,
    pub latest_turn_jsonl: String,
    pub transcript_file_len: u64,
}

const EXPLICIT_PIVOT_CUES: &[&str] = &[
    "cambiando discorso",
    "cambia discorso",
    "cambio argomento",
    "cambiando argomento",
    "un'altra cosa",
    "altra cosa",
    "altro argomento",
    "ora passiamo",
    "adesso passiamo",
    "passiamo a ",
    "a parte questo",
    "nuovo argomento",
    "nuova cosa",
    "altra chat",
    "dimentica quello",
    "lascia stare ",
    "changing topic",
    "change of topic",
    "new topic",
    "different topic",
    "unrelated",
    "on another note",
    "switching to ",
    "switch to ",
    "moving on to ",
    "move on to ",
    "next task",
    "forget that",
    "never mind",
    "by the way,",
    "btw,",
];

/// Detects when the user's latest message shifts to a new topic inside a long conversation.
pub fn is_topic_pivot(prev_user: &str, prev_assistant: &str, latest_user: &str) -> bool {
    let low = latest_user.to_lowercase();
    if EXPLICIT_PIVOT_CUES.iter().any(|cue| low.contains(cue)) {
        return true;
    }
    let latest_tokens = crate::learning::content_tokens(latest_user);
    if latest_tokens.len() < 3 {
        return false;
    }
    let prev_combined = format!("{}\n{}", prev_user, prev_assistant);
    if crate::learning::content_tokens(&prev_combined).is_empty() {
        return false;
    }
    !crate::learning::has_topic_overlap(latest_user, &prev_combined)
}

#[derive(Debug, Default)]
struct Exchange {
    user: String,
    assistant: String,
}

pub fn extract_recent_dialogue_from_reader<R: BufRead>(
    mut reader: R,
    transcript_file_len: u64,
) -> Option<DialogueSnapshot> {
    let mut exchanges: Vec<Exchange> = Vec::new();
    let mut user_msgs: Vec<String> = Vec::new();
    let mut latest_assistant_message = String::new();
    let mut user_turn_count = 0usize;
    let mut latest_turn_jsonl = String::new();
    let mut line = String::with_capacity(4096);

    loop {
        line.clear();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let maybe_user = trimmed.contains("\"USER_INPUT\"");
        let maybe_planner = trimmed.contains("\"PLANNER_RESPONSE\"");
        if maybe_user || maybe_planner {
            if let Ok(step) = serde_json::from_str::<TranscriptStep>(trimmed) {
                if step.step_type == "USER_INPUT" && !step.content.trim().is_empty() {
                    let cleaned = strip_user_tags(&step.content);
                    if !cleaned.is_empty() {
                        user_turn_count += 1;
                        user_msgs.push(truncate_chars(&cleaned, 140));
                        exchanges.push(Exchange {
                            user: cleaned,
                            assistant: String::new(),
                        });
                        latest_turn_jsonl.clear();
                        if trimmed.len() < MAX_LATEST_TURN_BYTES {
                            latest_turn_jsonl.push_str(trimmed);
                            latest_turn_jsonl.push('\n');
                        }
                        continue;
                    }
                } else if step.step_type == "PLANNER_RESPONSE" && !step.content.trim().is_empty() {
                    let trimmed_content = step.content.trim();
                    latest_assistant_message = truncate_chars(trimmed_content, 1400);
                    if exchanges.is_empty() {
                        exchanges.push(Exchange::default());
                    }
                    let last_ex = exchanges.last_mut().unwrap();
                    if trimmed_content.chars().count() < 40 && !last_ex.assistant.is_empty() {
                        let tail: String = last_ex
                            .assistant
                            .chars()
                            .rev()
                            .take(260)
                            .collect::<String>()
                            .chars()
                            .rev()
                            .collect();
                        last_ex.assistant = format!("{}\n{}", tail, trimmed_content);
                    } else {
                        last_ex.assistant = trimmed_content.to_string();
                    }
                }
            }
        }
        // Keep trailing turn lines (including TOOL_RESULT / errors) for workspace.rs without re-reading the file.
        if !exchanges.is_empty() && latest_turn_jsonl.len() + trimmed.len() < MAX_LATEST_TURN_BYTES
        {
            latest_turn_jsonl.push_str(trimmed);
            latest_turn_jsonl.push('\n');
        }
    }

    let latest = exchanges.last()?;
    let latest_user_message = user_msgs.last().cloned().unwrap_or_default();
    let u_start = user_msgs.len().saturating_sub(3);
    let recent_user_messages = user_msgs[u_start..].join(" | ");

    let latest_user_block = truncate_chars(&latest.user, 500);
    let latest_assistant_block = truncate_chars(&latest.assistant, 1400);
    let latest_exchange_text = format!("{}\n{}", latest.user, latest.assistant);

    let (topic_pivoted, dialogue) = if exchanges.len() >= 2 {
        let prev = &exchanges[exchanges.len() - 2];
        let pivoted = is_topic_pivot(&prev.user, &prev.assistant, &latest.user);
        if pivoted {
            let d = format!(
                "<latest_exchange>\nUSER: {}\n\nASSISTANT: {}\n</latest_exchange>",
                latest_user_block, latest_assistant_block
            );
            (true, d)
        } else {
            let prev_u = truncate_chars(&prev.user, 200);
            let prev_a = truncate_chars(&prev.assistant, 350);
            let d = format!(
                "<prior_exchange_background>\nUSER: {}\n\nASSISTANT: {}\n</prior_exchange_background>\n\n<latest_exchange>\nUSER: {}\n\nASSISTANT: {}\n</latest_exchange>",
                prev_u, prev_a, latest_user_block, latest_assistant_block
            );
            (false, d)
        }
    } else {
        let d = format!(
            "<latest_exchange>\nUSER: {}\n\nASSISTANT: {}\n</latest_exchange>",
            latest_user_block, latest_assistant_block
        );
        (false, d)
    };

    Some(DialogueSnapshot {
        dialogue,
        latest_user_message,
        latest_assistant_message,
        latest_exchange_text,
        recent_user_messages,
        user_turn_count,
        topic_pivoted,
        latest_turn_jsonl,
        transcript_file_len,
    })
}

#[cfg(test)]
pub fn extract_recent_dialogue_from_str(content: &str) -> Option<DialogueSnapshot> {
    extract_recent_dialogue_from_reader(io::Cursor::new(content.as_bytes()), content.len() as u64)
}

/// Strips markdown clutter/links/code fences into a crisp single-paragraph preview (for Ghost Dock).
pub fn clean_assistant_snippet(raw: &str, max_chars: usize) -> Option<String> {
    if raw.trim().is_empty() || max_chars == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || t.is_empty() || t.starts_with("|--") || t.starts_with("---") {
            continue;
        }
        // Strip leading headings, bullets, blockquotes
        let stripped = t
            .trim_start_matches('#')
            .trim_start_matches('>')
            .trim_start_matches(['-', '*', '+'])
            .trim();
        if stripped.is_empty() {
            continue;
        }
        // Simplify markdown links `[label](url)` -> `label`
        let mut flat = String::with_capacity(stripped.len());
        let bytes = stripped.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'[' {
                if let Some(rel_close) = stripped[i + 1..].find("](") {
                    let label_end = i + 1 + rel_close;
                    if let Some(rel_paren) = stripped[label_end + 2..].find(')') {
                        flat.push_str(&stripped[i + 1..label_end]);
                        i = label_end + 2 + rel_paren + 1;
                        continue;
                    }
                }
            }
            if let Some(ch) = stripped[i..].chars().next() {
                if ch != '`' && ch != '*' {
                    flat.push(ch);
                }
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        let compact: String = flat.split_whitespace().collect::<Vec<_>>().join(" ");
        if !compact.is_empty() {
            parts.push(compact);
            if parts.iter().map(|p| p.chars().count()).sum::<usize>() >= max_chars + 40 {
                break;
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join(" · ");
    let clean = joined.trim();
    if clean.is_empty() {
        None
    } else if clean.chars().count() <= max_chars {
        Some(clean.to_string())
    } else {
        let mut out: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
        if let Some(sp) = out.rfind(' ') {
            if sp > max_chars / 2 {
                out.truncate(sp);
            }
        }
        out.push('…');
        Some(out)
    }
}

/// Lightweight classifier surfacing urgent conversation states inside Ghost Dock.
pub fn detect_attention_kind(
    assistant_reply: &str,
    workspace_pulse: Option<&str>,
    has_deliverables: bool,
) -> Option<AttentionKind> {
    if let Some(pulse) = workspace_pulse {
        let p = pulse.to_ascii_lowercase();
        if p.contains("unresolved failure")
            || p.contains("exit code")
            || p.contains("exited with code")
            || p.contains("failed:")
        {
            return Some(AttentionKind::Error);
        }
    }
    let trimmed = assistant_reply.trim();
    if !trimmed.is_empty() {
        let tail: String = trimmed
            .chars()
            .rev()
            .take(420)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let low = tail.to_ascii_lowercase();
        let error_cue = low.contains("blocked:")
            || low.contains("could not ")
            || low.contains("failed to ")
            || low.contains("build failed")
            || low.contains("tests failed")
            || low.contains("error[e")
            || low.contains("permission denied")
            || low.contains("bloccato");
        if error_cue && !low.contains("0 failed") && !low.contains("0 blockers") {
            return Some(AttentionKind::Error);
        }
        // Check last non-empty line or trailing sentences for a direct question to the user
        let last_line = trimmed.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
        if last_line.trim_end_matches(['"', '\'', ')', '*', '`']).ends_with('?')
            || low.contains("want me to ")
            || low.contains("would you like ")
            || low.contains("should i ")
            || low.contains("which option")
            || low.contains("vuoi che ")
            || low.contains("preferisci ")
        {
            return Some(AttentionKind::Question);
        }
    }
    if has_deliverables {
        return Some(AttentionKind::Deliverable);
    }
    None
}

/// Default Antigravity compact transcript location for a conversation ID.
pub fn default_transcript_path_for_conversation(conversation_id: &str) -> Option<String> {
    if conversation_id.is_empty()
        || conversation_id == "test"
        || !conversation_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let home = std::env::var("HOME").ok()?;
    let path = format!(
        "{}/.gemini/antigravity/brain/{}/.system_generated/logs/transcript.jsonl",
        home, conversation_id
    );
    if std::path::Path::new(&path).exists() {
        Some(path)
    } else {
        None
    }
}

/// Reads at most the final 64 KB of `transcript_path` (<1ms even on multi-MB transcripts)
/// to populate preview snippets & attention badges for older cached `state.json` entries.
pub fn read_last_assistant_tail_fast(transcript_path: &str) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(transcript_path).ok()?;
    let len = f.metadata().ok()?.len();
    const TAIL_BYTES: u64 = 64 * 1024;
    if len > TAIL_BYTES {
        f.seek(SeekFrom::End(-(TAIL_BYTES as i64))).ok()?;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    for line in text.lines().rev() {
        let t = line.trim();
        if t.is_empty() || !t.starts_with('{') {
            continue;
        }
        let Ok(step) = serde_json::from_str::<TranscriptStep>(t) else {
            continue;
        };
        if step.step_type == "PLANNER_RESPONSE" && !step.content.trim().is_empty() {
            return Some(truncate_chars(step.content.trim(), 900));
        }
    }
    None
}

pub fn extract_recent_dialogue(transcript_path: &str) -> Option<DialogueSnapshot> {
    let file = fs::File::open(transcript_path).ok()?;
    let file_len = file.metadata().ok().map(|m| m.len()).unwrap_or(0);
    let reader = io::BufReader::with_capacity(64 * 1024, file);
    extract_recent_dialogue_from_reader(reader, file_len)
}

fn count_user_turns_in_reader<R: BufRead>(mut reader: R) -> usize {
    let mut count = 0usize;
    let mut line = String::with_capacity(4096);
    loop {
        line.clear();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if !trimmed.contains("\"USER_INPUT\"") {
            continue;
        }
        if let Ok(step) = serde_json::from_str::<TranscriptStep>(trimmed) {
            if step.step_type == "USER_INPUT"
                && !step.content.trim().is_empty()
                && !strip_user_tags(&step.content).is_empty()
            {
                count += 1;
            }
        }
    }
    count
}

/// Counts user turns without re-reading the entire transcript: returns `prev_count`
/// immediately when byte length is unchanged, and scans only newly appended bytes otherwise.
pub fn count_user_turns_fast(
    transcript_path: &str,
    prev_len: u64,
    prev_count: usize,
) -> Option<usize> {
    let cur_len = fs::metadata(transcript_path).ok()?.len();
    if cur_len == prev_len {
        return Some(prev_count);
    }
    let mut file = fs::File::open(transcript_path).ok()?;
    if cur_len > prev_len {
        file.seek(SeekFrom::Start(prev_len)).ok()?;
        let added = count_user_turns_in_reader(io::BufReader::with_capacity(32 * 1024, file));
        Some(prev_count.saturating_add(added))
    } else {
        Some(count_user_turns_in_reader(io::BufReader::with_capacity(
            64 * 1024,
            file,
        )))
    }
}

pub fn clean_single_suggestion(raw: &str, max_chars: usize) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim_matches('`')
        .trim_start_matches("- ")
        .trim_start_matches("* ")
        .trim_start_matches("• ");

    // Strip optional numbered prefixes like "1. " or "2) "
    let without_num = if trimmed.len() > 3
        && trimmed.as_bytes()[0].is_ascii_digit()
        && matches!(trimmed.as_bytes()[1], b'.' | b')')
        && trimmed.as_bytes()[2] == b' '
    {
        trimmed[3..].trim()
    } else {
        trimmed
    };

    let cleaned = without_num
        .trim_matches('"')
        .trim_matches('\'')
        .trim_matches('`')
        .trim();

    if cleaned.is_empty()
        || cleaned.eq_ignore_ascii_case("NONE")
        || cleaned.eq_ignore_ascii_case("N/A")
        || cleaned.len() < 3
    {
        return None;
    }

    Some(truncate_chars(cleaned, max_chars))
}

fn push_unique_suggestions(raw_items: &[String], max_chars: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw_items {
        if let Some(c) = clean_single_suggestion(item, max_chars) {
            if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&c)) {
                out.push(c);
                if out.len() >= 3 {
                    break;
                }
            }
        }
    }
    out
}

#[derive(Debug, Deserialize)]
struct SuggestionsPayload {
    #[serde(default)]
    req_id: Option<String>,
    #[serde(default)]
    suggestions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedSuggestions {
    Ok(Vec<String>),
    ReqIdMismatch { expected: String, got: String },
}

fn find_last_payload_json(raw: &str) -> Option<SuggestionsPayload> {
    let bytes = raw.as_bytes();
    for (idx, &b) in bytes.iter().enumerate().rev() {
        if b == b'{' {
            let tail = &raw[idx..];
            if let Some(rel_end) = tail.rfind('}') {
                let candidate = &tail[..=rel_end];
                if let Ok(parsed) = serde_json::from_str::<SuggestionsPayload>(candidate) {
                    if candidate.contains("\"suggestions\"") {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    None
}

fn validate_payload(
    parsed: SuggestionsPayload,
    expected_req_id: Option<&str>,
    max_chars: usize,
) -> ParsedSuggestions {
    if let Some(exp) = expected_req_id {
        let got = parsed.req_id.as_deref().map(str::trim).unwrap_or("");
        if got != exp {
            return ParsedSuggestions::ReqIdMismatch {
                expected: exp.to_string(),
                got: if got.is_empty() {
                    "<missing>".to_string()
                } else {
                    got.to_string()
                },
            };
        }
    }
    ParsedSuggestions::Ok(push_unique_suggestions(&parsed.suggestions, max_chars))
}

/// Parses 1-3 ranked suggestions from `agy`'s `--json-schema` structured_output,
/// enforcing `req_id` correlation whenever `expected_req_id` is provided.
pub fn parse_suggestions_checked(
    structured_output: Option<&serde_json::Value>,
    raw_response: &str,
    expected_req_id: Option<&str>,
) -> ParsedSuggestions {
    let max_chars = load_config().max_chars;

    // 1. Primary: structured_output enforced by `agy --json-schema`
    if let Some(val) = structured_output {
        if val.get("suggestions").is_some() {
            if let Ok(parsed) = serde_json::from_value::<SuggestionsPayload>(val.clone()) {
                return validate_payload(parsed, expected_req_id, max_chars);
            }
        }
    }

    // 2. Fallback: find last JSON object containing `"suggestions"` inside raw text
    if let Some(parsed) = find_last_payload_json(raw_response) {
        return validate_payload(parsed, expected_req_id, max_chars);
    }

    // When correlation is required, refuse uncorroborated plain-text lines
    if let Some(exp) = expected_req_id {
        return ParsedSuggestions::ReqIdMismatch {
            expected: exp.to_string(),
            got: "<unparsed>".to_string(),
        };
    }

    // 3. Legacy fallback (untagged callers/tests): parse non-empty lines
    let lines: Vec<String> = raw_response
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("```") && !l.starts_with('{') && !l.starts_with('}'))
        .map(String::from)
        .collect();
    ParsedSuggestions::Ok(push_unique_suggestions(&lines, max_chars))
}

/// Unchecked convenience wrapper used by legacy unit tests.
#[allow(dead_code)]
pub fn parse_suggestions(
    structured_output: Option<&serde_json::Value>,
    raw_response: &str,
) -> Vec<String> {
    match parse_suggestions_checked(structured_output, raw_response, None) {
        ParsedSuggestions::Ok(v) => v,
        ParsedSuggestions::ReqIdMismatch { .. } => Vec::new(),
    }
}

#[allow(dead_code)]
pub fn clean_suggestion(raw: &str) -> Option<String> {
    parse_suggestions(None, raw).into_iter().next()
}

pub fn resolve_agy_bin() -> String {
    if let Some(p) = load_config().agy_bin {
        if !p.is_empty() {
            return p;
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let local = format!("{}/.local/bin/agy", home);
        if std::path::Path::new(&local).exists() {
            return local;
        }
    }
    "agy".to_string()
}

pub struct ConversationMeta {
    pub title: Option<String>,
    pub project_id: String,
    pub workspace_uris: String,
}

fn col_str(stmt: *mut c_void, col: c_int) -> String {
    let p = unsafe { sqlite3_column_text(stmt, col) };
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p as *const c_char) }
            .to_string_lossy()
            .trim()
            .to_string()
    }
}

fn exec_pragma_query_only(db: *mut c_void) -> bool {
    let sql = CString::new("PRAGMA query_only = ON;").unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    let prep = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if prep != SQLITE_OK || stmt.is_null() {
        return false;
    }
    let rc = unsafe { sqlite3_step(stmt) };
    unsafe { sqlite3_finalize(stmt) };
    rc == SQLITE_DONE || rc == SQLITE_OK
}

fn open_sqlite_with_timeout(
    db_path: &str,
    readwrite_query_only: bool,
    busy_timeout_ms: c_int,
) -> Result<*mut c_void, c_int> {
    let Ok(c_path) = CString::new(db_path) else {
        return Err(SQLITE_CANTOPEN);
    };
    let flags = if readwrite_query_only {
        SQLITE_OPEN_READWRITE
    } else {
        SQLITE_OPEN_READONLY
    };
    let mut db: *mut c_void = ptr::null_mut();
    let rc = unsafe { sqlite3_open_v2(c_path.as_ptr(), &mut db, flags, ptr::null()) };
    if rc != SQLITE_OK || db.is_null() {
        if !db.is_null() {
            unsafe { sqlite3_close(db) };
        }
        return Err(rc);
    }
    unsafe { sqlite3_busy_timeout(db, busy_timeout_ms) };
    if readwrite_query_only && !exec_pragma_query_only(db) {
        unsafe { sqlite3_close(db) };
        return Err(SQLITE_READONLY);
    }
    Ok(db)
}

fn open_sqlite(db_path: &str, readwrite_query_only: bool) -> Result<*mut c_void, c_int> {
    open_sqlite_with_timeout(db_path, readwrite_query_only, 1500)
}

/// Opens a SQLite database safely for read-only queries without triggering macOS `libsqlite3`
/// WAL `-shm`/`-wal` OSLog errors: tries `SQLITE_OPEN_READWRITE` + `PRAGMA query_only = ON`
/// first so WAL-mode databases can map `-shm` cleanly, falling back to `SQLITE_OPEN_READONLY`
/// only when the database or directory is read-only.
fn open_sqlite_readonly_safe(db_path: &str, busy_timeout_ms: c_int) -> Result<*mut c_void, c_int> {
    match open_sqlite_with_timeout(db_path, true, busy_timeout_ms) {
        Ok(db) => Ok(db),
        Err(rc) if rc == SQLITE_READONLY || rc == SQLITE_CANTOPEN || rc == SQLITE_PERM => {
            open_sqlite_with_timeout(db_path, false, busy_timeout_ms)
        }
        Err(rc) => Err(rc),
    }
}

fn query_sqlite_meta_once(
    db_path: &str,
    conversation_id: &str,
    readwrite_query_only: bool,
) -> Result<Option<ConversationMeta>, Result<(), c_int>> {
    let db = open_sqlite(db_path, readwrite_query_only).map_err(Err)?;

    let sql = CString::new(
        "SELECT nesting_depth, parent_conversation_id, title, project_id, workspace_uris FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
    )
    .unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    let prep = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if prep != SQLITE_OK || stmt.is_null() {
        unsafe { sqlite3_close(db) };
        return Err(Err(prep));
    }

    let Ok(c_id) = CString::new(conversation_id) else {
        unsafe {
            sqlite3_finalize(stmt);
            sqlite3_close(db);
        }
        return Ok(None);
    };

    unsafe { sqlite3_bind_text(stmt, 1, c_id.as_ptr(), -1, SQLITE_TRANSIENT) };

    let step_rc = unsafe { sqlite3_step(stmt) };
    let result = if step_rc == SQLITE_ROW {
        let depth = unsafe { sqlite3_column_int(stmt, 0) };
        let parent = col_str(stmt, 1);
        let title = col_str(stmt, 2);
        let project_id = col_str(stmt, 3);
        let workspace_uris = col_str(stmt, 4);
        if depth > 0 || !parent.is_empty() {
            Err(Ok(()))
        } else {
            Ok(Some(ConversationMeta {
                title: if title.is_empty() { None } else { Some(title) },
                project_id,
                workspace_uris,
            }))
        }
    } else if step_rc == SQLITE_DONE {
        Ok(None)
    } else {
        Err(Err(step_rc))
    };

    unsafe {
        sqlite3_finalize(stmt);
        sqlite3_close(db);
    }
    result
}

fn query_sqlite_meta(db_path: &str, conversation_id: &str) -> Result<Option<ConversationMeta>, ()> {
    // Open WAL-mode DBs RW + PRAGMA query_only=ON first to avoid macOS libsqlite3 -wal OSLog errors;
    // fall back to SQLITE_OPEN_READONLY only if RW open fails on a read-only file/dir.
    let mut readwrite_query_only = true;
    let mut last_rc: Option<c_int> = None;

    for attempt in 0..3 {
        match query_sqlite_meta_once(db_path, conversation_id, readwrite_query_only) {
            Ok(meta) => return Ok(meta),
            Err(Ok(())) => return Err(()), // subagent
            Err(Err(rc)) => {
                last_rc = Some(rc);
                if (rc == SQLITE_READONLY || rc == SQLITE_CANTOPEN || rc == SQLITE_PERM)
                    && readwrite_query_only
                {
                    readwrite_query_only = false;
                    continue;
                }
                if rc == SQLITE_BUSY || rc == SQLITE_LOCKED {
                    std::thread::sleep(Duration::from_millis(120 * (attempt as u64 + 1)));
                    continue;
                }
                break;
            }
        }
    }

    if let Some(rc) = last_rc {
        append_log(&format!(
            "sqlite meta query failed (rc={}) for {}",
            rc, conversation_id
        ));
    }
    Ok(None)
}

fn conversation_summaries_db_path() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let db_path = format!("{}/.gemini/antigravity/conversation_summaries.db", home);
    if std::path::Path::new(&db_path).exists() {
        Some(db_path)
    } else {
        None
    }
}

pub type DbFileStamp = (Option<(SystemTime, u64)>, Option<(SystemTime, u64)>);

fn file_stamp(path: &str) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Returns `(db_stamp, wal_stamp)` for Antigravity's `conversation_summaries.db`
/// so callers can cache title-to-conversation_id lookups with zero idle SQLite I/O.
pub fn conversation_summaries_stamp() -> DbFileStamp {
    let Some(db_path) = conversation_summaries_db_path() else {
        return (None, None);
    };
    let wal_path = format!("{}-wal", db_path);
    (file_stamp(&db_path), file_stamp(&wal_path))
}

fn resolve_conversation_id_in_db_once(
    db_path: &str,
    window_title: &str,
    readwrite_query_only: bool,
) -> Result<Option<String>, c_int> {
    let norm_win = normalize_title(window_title);
    if norm_win.is_empty() {
        return Ok(None);
    }
    // Keep busy timeout tiny (50ms) since this runs as a UI fallback on title miss
    let db = open_sqlite_with_timeout(db_path, readwrite_query_only, 50)?;
    let sql = CString::new(
        "SELECT conversation_id, title FROM conversation_summaries \
         WHERE title != '' AND nesting_depth = 0 AND parent_conversation_id = '' \
         ORDER BY last_modified_time DESC LIMIT 500",
    )
    .unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    let prep = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if prep != SQLITE_OK || stmt.is_null() {
        unsafe { sqlite3_close(db) };
        return Err(prep);
    }

    let mut exact_match: Option<String> = None;
    let mut fuzzy_match: Option<String> = None;
    let mut rc;
    loop {
        rc = unsafe { sqlite3_step(stmt) };
        if rc == SQLITE_ROW {
            let row_id = col_str(stmt, 0);
            let row_title = col_str(stmt, 1);
            if row_id.is_empty() || row_title.is_empty() {
                continue;
            }
            let norm_row = normalize_title(&row_title);
            if norm_row == norm_win {
                exact_match = Some(row_id);
                break;
            }
            if fuzzy_match.is_none() && titles_match_window(&norm_row, window_title) {
                fuzzy_match = Some(row_id);
            }
        } else {
            break;
        }
    }

    unsafe {
        sqlite3_finalize(stmt);
        sqlite3_close(db);
    }

    if rc == SQLITE_ROW || rc == SQLITE_DONE {
        Ok(exact_match.or(fuzzy_match))
    } else {
        Err(rc)
    }
}

pub fn resolve_conversation_id_in_db(
    db_path: &str,
    window_title: &str,
) -> Result<Option<String>, ()> {
    if is_generic_window_title(window_title) {
        return Ok(None);
    }
    match resolve_conversation_id_in_db_once(db_path, window_title, true) {
        Ok(val) => Ok(val),
        Err(rc) if rc == SQLITE_READONLY || rc == SQLITE_CANTOPEN || rc == SQLITE_PERM => {
            resolve_conversation_id_in_db_once(db_path, window_title, false).map_err(|_| ())
        }
        Err(_) => Err(()),
    }
}

/// Resolves the most recently modified top-level `conversation_id` whose current title
/// in Antigravity's `conversation_summaries.db` matches `window_title`.
/// Returns `Err(())` on transient SQLite contention so callers do not cache a miss.
pub fn resolve_conversation_id_for_window_title(
    window_title: &str,
) -> Result<Option<String>, ()> {
    if is_generic_window_title(window_title) {
        return Ok(None);
    }
    let Some(db_path) = conversation_summaries_db_path() else {
        return Ok(None);
    };
    resolve_conversation_id_in_db(&db_path, window_title)
}

/// Batch read-only lookup of live conversation titles from SQLite (single open + single query).
fn live_titles_for_conversations_in_db(db_path: &str, ids: &[&str]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut unique: Vec<&str> = Vec::with_capacity(ids.len().min(64));
    for id in ids {
        if !id.is_empty() && !unique.contains(id) {
            unique.push(id);
            if unique.len() >= 64 {
                break;
            }
        }
    }
    if unique.is_empty() {
        return out;
    }
    let Ok(db) = open_sqlite_readonly_safe(db_path, 40) else {
        return out;
    };
    let placeholders: Vec<String> = (1..=unique.len()).map(|i| format!("?{}", i)).collect();
    let sql_str = format!(
        "SELECT conversation_id, title FROM conversation_summaries WHERE conversation_id IN ({})",
        placeholders.join(",")
    );
    let Ok(sql) = CString::new(sql_str) else {
        unsafe { sqlite3_close(db) };
        return out;
    };
    let mut stmt: *mut c_void = ptr::null_mut();
    if unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) } != SQLITE_OK
        || stmt.is_null()
    {
        unsafe { sqlite3_close(db) };
        return out;
    }
    for (idx, id) in unique.iter().enumerate() {
        if let Ok(c_id) = CString::new(*id) {
            unsafe {
                sqlite3_bind_text(stmt, (idx + 1) as c_int, c_id.as_ptr(), -1, SQLITE_TRANSIENT);
            }
        }
    }
    while unsafe { sqlite3_step(stmt) } == SQLITE_ROW {
        let cid = col_str(stmt, 0);
        let t = col_str(stmt, 1);
        if !cid.is_empty() && !is_generic_window_title(&t) {
            out.insert(cid, t);
        }
    }
    unsafe {
        sqlite3_finalize(stmt);
        sqlite3_close(db);
    }
    out
}

pub fn live_titles_for_conversations_fast(ids: &[&str]) -> HashMap<String, String> {
    let Some(db_path) = conversation_summaries_db_path() else {
        return HashMap::new();
    };
    live_titles_for_conversations_in_db(&db_path, ids)
}

/// Fast read-only lookup of a conversation's latest live title from SQLite (for Ghost Dock display).
#[allow(dead_code)]
pub fn live_title_for_conversation_fast(conversation_id: &str) -> Option<String> {
    live_titles_for_conversations_fast(&[conversation_id]).remove(conversation_id)
}

/// Fast read-only set of top-level conversations currently marked `RUNNING` in SQLite.
/// Called ONLY when opening/refreshing Ghost Dock (never on an idle timer).
pub fn running_conversation_ids_fast() -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let Some(db_path) = conversation_summaries_db_path() else {
        return out;
    };
    let Ok(db) = open_sqlite_readonly_safe(&db_path, 40) else {
        return out;
    };
    let sql = CString::new(
        "SELECT conversation_id FROM conversation_summaries \
         WHERE nesting_depth = 0 AND parent_conversation_id = '' \
           AND status = 'CASCADE_RUN_STATUS_RUNNING' LIMIT 64",
    )
    .unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    if unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) } == SQLITE_OK
        && !stmt.is_null()
    {
        while unsafe { sqlite3_step(stmt) } == SQLITE_ROW {
            let cid = col_str(stmt, 0);
            if !cid.is_empty() {
                out.insert(cid);
            }
        }
        unsafe { sqlite3_finalize(stmt) };
    }
    unsafe { sqlite3_close(db) };
    out
}

fn sqlite_title_belongs_to_other_conversation_once(
    db_path: &str,
    window_title: &str,
    conversation_id: &str,
    readwrite_query_only: bool,
) -> Result<bool, c_int> {
    let db = open_sqlite(db_path, readwrite_query_only)?;
    let sql = CString::new(
        "SELECT conversation_id, title FROM conversation_summaries WHERE title != '' ORDER BY last_modified_time DESC LIMIT 120",
    )
    .unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    let prep = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if prep != SQLITE_OK || stmt.is_null() {
        unsafe { sqlite3_close(db) };
        return Err(prep);
    }

    let mut matched_self = false;
    let mut matched_other = false;
    let mut rc;
    loop {
        rc = unsafe { sqlite3_step(stmt) };
        if rc == SQLITE_ROW {
            let row_id = col_str(stmt, 0);
            let row_title = col_str(stmt, 1);
            if titles_match_window(&normalize_title(&row_title), window_title) {
                if row_id == conversation_id {
                    matched_self = true;
                    break;
                } else {
                    matched_other = true;
                }
            }
        } else {
            break;
        }
    }

    unsafe {
        sqlite3_finalize(stmt);
        sqlite3_close(db);
    }

    if rc == SQLITE_ROW || rc == SQLITE_DONE {
        Ok(!matched_self && matched_other)
    } else {
        Err(rc)
    }
}

pub fn sqlite_title_belongs_to_other_conversation(
    db_path: &str,
    window_title: &str,
    conversation_id: &str,
) -> bool {
    if conversation_id.is_empty() || is_generic_window_title(window_title) {
        return false;
    }
    let mut rw = true;
    for attempt in 0..3 {
        match sqlite_title_belongs_to_other_conversation_once(db_path, window_title, conversation_id, rw)
        {
            Ok(val) => return val,
            Err(rc) if (rc == SQLITE_READONLY || rc == SQLITE_CANTOPEN || rc == SQLITE_PERM) && rw =>
            {
                rw = false;
            }
            Err(rc) if rc == SQLITE_BUSY || rc == SQLITE_LOCKED => {
                std::thread::sleep(Duration::from_millis(100 * (attempt as u64 + 1)));
            }
            Err(_) => break,
        }
    }
    false
}

pub fn resolve_conversation_meta_with_rpc(
    conversation_id: &str,
    ls_address: Option<&str>,
    csrf_token: Option<&str>,
) -> Result<Option<ConversationMeta>, ()> {
    if conversation_id.is_empty() {
        return Ok(None);
    }

    if let Some(db_path) = conversation_summaries_db_path() {
        match query_sqlite_meta(&db_path, conversation_id) {
            Err(()) => return Err(()),
            Ok(Some(meta)) if meta.title.is_some() => return Ok(Some(meta)),
            Ok(Some(mut meta)) => {
                // Row exists in SQLite but title is still empty (e.g. brand-new chat); try RPC
                if let Some(t) =
                    resolve_conversation_title_rpc(conversation_id, ls_address, csrf_token)?
                {
                    meta.title = Some(t);
                }
                return Ok(Some(meta));
            }
            Ok(None) => {}
        }
    }

    Ok(
        resolve_conversation_title_rpc(conversation_id, ls_address, csrf_token)?.map(|t| {
            ConversationMeta {
                title: Some(t),
                project_id: String::new(),
                workspace_uris: String::new(),
            }
        }),
    )
}

#[allow(dead_code)]
pub fn resolve_conversation_meta(conversation_id: &str) -> Result<Option<ConversationMeta>, ()> {
    resolve_conversation_meta_with_rpc(conversation_id, None, None)
}

/// Fetches the exact conversation title via Antigravity's local SQLite index (native libsqlite3 FFI,
/// immune to ~/.sqliterc and PATH) with fallback to the local Language Server RPC.
/// Returns `Err(())` if this is a child/subagent conversation that should be skipped.
pub fn resolve_conversation_title(conversation_id: &str) -> Result<Option<String>, ()> {
    Ok(resolve_conversation_meta_with_rpc(conversation_id, None, None)?.and_then(|m| m.title))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleResolution {
    Matched(String),
    UntitledActive,
    Subagent,
    UnsafeToSave,
}

/// Resolves a conversation's window title safely after generation finishes, ensuring a background
/// chat can NEVER overwrite an unrelated active window's suggestions if SQLite was busy or lagging.
/// Always checks SQLite post-generation first so renames that happen while generating are reflected immediately.
pub fn finalize_window_title(
    conversation_id: &str,
    pre_title: Option<String>,
    ls_address: Option<&str>,
    csrf_token: Option<&str>,
) -> TitleResolution {
    if let Some(db_path) = conversation_summaries_db_path() {
        match query_sqlite_meta(&db_path, conversation_id) {
            Err(()) => return TitleResolution::Subagent,
            Ok(Some(meta)) => {
                if let Some(t) = meta.title {
                    if !is_generic_window_title(&t) {
                        return TitleResolution::Matched(t);
                    }
                }
            }
            Ok(None) => {}
        }
    }

    if let Some(t) = pre_title {
        if !is_generic_window_title(&t) {
            return TitleResolution::Matched(t);
        }
    }

    // Fallback to Language Server RPC if SQLite has not flushed a brand-new chat title yet
    match resolve_conversation_title_rpc(conversation_id, ls_address, csrf_token) {
        Err(()) => return TitleResolution::Subagent,
        Ok(Some(t)) if !is_generic_window_title(&t) => return TitleResolution::Matched(t),
        Ok(_) => {}
    }

    let state = load_state();
    if let Some(known) = known_title_for_conversation(&state, conversation_id) {
        if !is_generic_window_title(&known) {
            return TitleResolution::Matched(known);
        }
    }

    let Some(active_info) = ax::get_active_window_info() else {
        return TitleResolution::UnsafeToSave;
    };
    if active_info.is_new_conversation || is_generic_window_title(&active_info.title) {
        return TitleResolution::UntitledActive;
    }
    if let Some(ref active_cid) = active_info.conversation_id {
        if active_cid == conversation_id {
            return TitleResolution::Matched(active_info.title);
        }
        append_log(&format!(
            "refused foreign active window {:?} (conv={}) for conversation {}",
            active_info.title, active_cid, conversation_id
        ));
        return TitleResolution::UnsafeToSave;
    }

    let active_title = active_info.title;
    let owned_by_other = title_belongs_to_other_conversation(&state, &active_title, conversation_id)
        || conversation_summaries_db_path()
            .map(|db| sqlite_title_belongs_to_other_conversation(&db, &active_title, conversation_id))
            .unwrap_or(false);

    if owned_by_other {
        append_log(&format!(
            "refused foreign active window title {:?} for conversation {}",
            active_title, conversation_id
        ));
        return TitleResolution::UnsafeToSave;
    }

    TitleResolution::Matched(active_title)
}

const GENERATE_OUTER_TIMEOUT_SECS: u64 = 35;
const MAX_GENERATE_STDOUT_BYTES: usize = 512 * 1024;
const MAX_RPC_RESPONSE_BYTES: usize = 512 * 1024;

fn parse_loopback_socket_addr(addr: &str) -> Option<(SocketAddr, String)> {
    let trimmed = addr.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '@'))
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, port_part) = rest.split_once("]:")?;
        if host != "::1" {
            return None;
        }
        let port: u16 = port_part.parse().ok()?;
        if port == 0 {
            return None;
        }
        return Some((
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
            format!("[::1]:{}", port),
        ));
    }
    let (host, port_part) = trimmed.rsplit_once(':')?;
    let port: u16 = port_part.parse().ok()?;
    if port == 0 {
        return None;
    }
    if host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") {
        let host_hdr = format!("{}:{}", host, port);
        Some((
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            host_hdr,
        ))
    } else {
        None
    }
}

fn decode_chunked_body(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = raw[pos..].windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&raw[pos..pos + line_end]).ok()?;
        let size_hex = size_line.split(';').next()?.trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).ok()?;
        pos += line_end + 2;
        if chunk_len == 0 {
            return Some(out);
        }
        let end = pos.checked_add(chunk_len)?;
        if end + 2 > raw.len() || &raw[end..end + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&raw[pos..end]);
        pos = end + 2;
    }
}

fn post_loopback_json(
    addr: &str,
    path: &str,
    csrf: &str,
    body: &str,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let (sock_addr, host_header) = parse_loopback_socket_addr(addr)?;
    if !path.starts_with('/')
        || path.chars().any(|c| c.is_whitespace() || c.is_control())
        || csrf.chars().any(|c| c == '\r' || c == '\n' || c.is_control())
    {
        return None;
    }
    let mut stream = TcpStream::connect_timeout(&sock_addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let req = format!(
        "POST {} HTTP/1.1\r\n\
         Host: {}\r\n\
         Content-Type: application/json\r\n\
         Connect-Protocol-Version: 1\r\n\
         x-antigravity-csrf-token: {}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        path,
        host_header,
        csrf,
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).ok()?;
    let _ = stream.flush();

    let mut resp = Vec::new();
    stream
        .take(MAX_RPC_RESPONSE_BYTES as u64)
        .read_to_end(&mut resp)
        .ok()?;

    let split = resp.windows(4).position(|w| w == b"\r\n\r\n")?;
    let headers = std::str::from_utf8(&resp[..split]).ok()?;
    let body_bytes = &resp[split + 4..];

    let status_line = headers.lines().next()?;
    if !(status_line.starts_with("HTTP/1.1 200") || status_line.starts_with("HTTP/1.0 200")) {
        return None;
    }

    let is_chunked = headers.lines().any(|line| {
        let low = line.to_ascii_lowercase();
        low.starts_with("transfer-encoding:") && low.contains("chunked")
    });
    if is_chunked {
        decode_chunked_body(body_bytes)
    } else {
        Some(body_bytes.to_vec())
    }
}

struct TimedCommandOutput {
    success: bool,
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    timed_out: bool,
}

fn run_command_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> io::Result<TimedCommandOutput> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout pipe"))?;
    let fd = stdout_pipe.as_raw_fd();
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(4096);
    let mut timed_out = false;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            timed_out = true;
            break;
        }
        let slice_ms = remaining
            .as_millis()
            .min(150)
            .clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, slice_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            timed_out = true;
            break;
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let mut chunk = [0u8; 4096];
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr() as *mut c_void, chunk.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            let take = (n as usize).min(max_stdout_bytes.saturating_sub(buf.len()));
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= max_stdout_bytes {
                timed_out = true;
                break;
            }
        } else {
            break;
        }
    }

    drop(stdout_pipe);
    if timed_out {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(TimedCommandOutput {
            success: false,
            exit_code: None,
            stdout: buf,
            timed_out: true,
        });
    }
    let status = child.wait()?;
    Ok(TimedCommandOutput {
        success: status.success(),
        exit_code: status.code(),
        stdout: buf,
        timed_out: false,
    })
}

fn resolve_conversation_title_rpc(
    conversation_id: &str,
    ls_address: Option<&str>,
    csrf_token: Option<&str>,
) -> Result<Option<String>, ()> {
    let addr = ls_address
        .map(String::from)
        .or_else(|| std::env::var("ANTIGRAVITY_LS_ADDRESS").ok())
        .unwrap_or_default();
    let csrf = csrf_token
        .map(String::from)
        .or_else(|| std::env::var("ANTIGRAVITY_CSRF_TOKEN").ok())
        .unwrap_or_default();
    if addr.is_empty() || csrf.is_empty() {
        return Ok(None);
    }

    let body = serde_json::json!({ "conversationId": conversation_id }).to_string();
    let Some(resp_body) = post_loopback_json(
        &addr,
        "/product.v1.ConversationService/GetConversation",
        &csrf,
        &body,
        Duration::from_secs(2),
    ) else {
        return Ok(None);
    };
    let Ok(conv) = serde_json::from_slice::<ConvResponse>(&resp_body) else {
        return Ok(None);
    };

    if !conv.metadata.parent_conversation_id.is_empty() {
        return Err(());
    }

    let title = if !conv.annotations.title.trim().is_empty() {
        Some(conv.annotations.title.trim().to_string())
    } else if !conv.state.summary.trim().is_empty() {
        Some(conv.state.summary.trim().chars().take(60).collect())
    } else {
        None
    };
    Ok(title)
}

pub fn build_prompt(
    snap: &DialogueSnapshot,
    warm_session: bool,
    learning_context: &str,
    workspace_pulse: Option<&str>,
    req_id: &str,
) -> String {
    let prefix = if warm_session {
        "CRITICAL SESSION ISOLATION: Previous turns in this helper session belonged to completely unrelated chats. Ignore ALL prior messages, projects, filenames, and phrasing from earlier turns in this helper session. Base your suggestions EXCLUSIVELY on the <current_conversation> and <workspace_pulse> blocks below.\n"
    } else {
        ""
    };
    let lang_anchor = if !snap.latest_user_message.is_empty() {
        snap.latest_user_message.as_str()
    } else {
        snap.recent_user_messages.as_str()
    };
    let (pulse_rule, pulse_block) = match workspace_pulse {
        Some(p) if !p.trim().is_empty() => (
            "- Ground suggestions in concrete details from <workspace_pulse> (exact modified files, unpushed commits, or failed command errors) when relevant rather than generic placeholders.\n",
            format!("\n<workspace_pulse>\n{}\n</workspace_pulse>\n", p.trim()),
        ),
        _ => ("", String::new()),
    };
    format!(
        "{}You are predicting the top 3 most likely next messages the USER will type into the chat composer right now, ranked from most likely (#1) to third most likely (#3), like Codex/Claude ghost-text autocomplete.\n\
         Rules:\n\
         - Echo req_id \"{}\" verbatim in the JSON \"req_id\" field.\n\
         - Write every suggestion from the USER's perspective (an actionable command, direct answer/confirmation, or short follow-up question the user would send to the assistant; NEVER a question from the assistant to the user).\n\
         - Make the 3 suggestions genuinely distinct: #1 = most likely immediate next action or direct answer; #2 = strong alternative or refinement; #3 = natural verification, diff check, or follow-up question.\n\
         - CRITICAL RECENCY & TOPIC RULE: Base ALL 3 suggestions EXCLUSIVELY on <latest_exchange>. Use <prior_exchange_background> (if present) ONLY to resolve pronouns. If the user shifted to a new task or topic, NEVER bring back unfinished questions, people, files, or tasks from earlier turns or earlier topics.\n\
         - CRITICAL LANGUAGE RULE: Look at the user's MOST RECENT message (\"{}\"). Write ALL suggestions STRICTLY in THAT EXACT language (e.g. if they just switched between Italian and English, switch immediately on this turn, even if earlier messages, code, or the assistant's reply use another language).\n\
         {}{}\
         - Match the user's casual/direct tone. Each suggestion should be one concise line (4 to 14 words, max 95 characters), with no markdown or bullets.\n\
         - Respond ONLY with a raw JSON object matching {{\"req_id\":\"{}\",\"suggestions\":[\"...\",\"...\",\"...\"]}} (no prose, no code fences). If no natural follow-up exists, output {{\"req_id\":\"{}\",\"suggestions\":[]}}.\n{}\n\
         <current_conversation req_id=\"{}\">\n{}</current_conversation>",
        prefix,
        req_id,
        lang_anchor,
        learning_context,
        pulse_rule,
        req_id,
        req_id,
        pulse_block,
        req_id,
        snap.dialogue
    )
}

#[derive(Debug, Deserialize)]
struct PrintJsonOutput {
    #[serde(default)]
    response: String,
    #[serde(default)]
    structured_output: Option<serde_json::Value>,
}

/// Dedicated empty working directory for helper `agy` invocations so they never
/// accumulate `/private/tmp` workspace entries in `conversation_summaries.db`.
pub fn helper_empty_cwd() -> std::path::PathBuf {
    let dir = cache_dir().join("empty-cwd");
    let _ = crate::state::ensure_private_dir(&dir);
    dir
}

pub fn run_generate(conversation_id: &str, transcript_path: &str) {
    let cfg = load_config();
    let meta = match resolve_conversation_meta_with_rpc(conversation_id, None, None) {
        Err(()) => {
            append_log(&format!("skip subagent conversation {}", conversation_id));
            return;
        }
        Ok(m) => m,
    };

    let pre_title = meta.as_ref().and_then(|m| m.title.clone());

    if let Some(ref m) = meta {
        let mut cands = vec![m.project_id.as_str(), m.workspace_uris.as_str()];
        if let Some(ref t) = pre_title {
            cands.push(t.as_str());
        }
        if cfg.is_project_disabled(&cands) {
            let _ = clear_suggestion(conversation_id, pre_title.as_deref());
            append_log(&format!(
                "skip disabled project ({:?}, project={})",
                pre_title, m.project_id
            ));
            return;
        }
    }

    let Some(snap) = extract_recent_dialogue(transcript_path) else {
        append_log(&format!("generate: no dialogue found in {}", transcript_path));
        return;
    };

    if cfg.personalize_style {
        crate::learning::observe_user_reply(
            conversation_id,
            &snap.latest_user_message,
            snap.user_turn_count,
        );
    }

    let model = cfg.model.clone();
    let uris = meta
        .as_ref()
        .map(|m| m.workspace_uris.as_str())
        .unwrap_or("");
    let project_id = meta
        .as_ref()
        .map(|m| m.project_id.as_str())
        .unwrap_or("");
    let ws = crate::workspace::collect_workspace_snapshot_from_content(
        &[],
        "",
        uris,
        &snap.latest_turn_jsonl,
        cfg.workspace_context,
        cfg.direct_action_chip,
    );
    let project_key = crate::learning::normalize_project_key(
        ws.repo_name.as_deref(),
        pre_title.as_deref(),
        project_id,
    );
    let lang = crate::learning::detect_language(&snap.latest_user_message);
    let learning_context = if cfg.personalize_style {
        let fallback = stats::recent_style_examples(12);
        crate::learning::build_prompt_context(
            &project_key,
            lang,
            &fallback,
            &snap.latest_exchange_text,
        )
    } else {
        String::new()
    };
    let req_id = next_request_id(conversation_id);
    let prompt = build_prompt(
        &snap,
        false,
        &learning_context,
        ws.pulse.as_deref(),
        &req_id,
    );
    let started = Instant::now();

    let agy_bin = resolve_agy_bin();
    let mut cmd = Command::new(&agy_bin);
    cmd.current_dir(helper_empty_cwd())
        .env(INTERNAL_ENV, "1")
        .arg("--model")
        .arg(&model)
        .arg("--disable-slash-commands")
        .arg("--json-schema")
        .arg(SUGGESTIONS_SCHEMA)
        .arg("--output-format")
        .arg("json")
        .arg("--print-timeout")
        .arg("25s")
        .arg("-p")
        .arg(&prompt);
    let output = run_command_with_timeout(
        &mut cmd,
        Duration::from_secs(GENERATE_OUTER_TIMEOUT_SECS),
        MAX_GENERATE_STDOUT_BYTES,
    );

    // If user already sent a newer message while generation was running, discard stale suggestion
    if let Some(after_turns) =
        count_user_turns_fast(transcript_path, snap.transcript_file_len, snap.user_turn_count)
    {
        if after_turns > snap.user_turn_count {
            append_log(&format!(
                "discard stale suggestion for {:?} (user already sent turn {})",
                pre_title, after_turns
            ));
            return;
        }
    }

    let window_title = match finalize_window_title(conversation_id, pre_title, None, None) {
        TitleResolution::Matched(t) => Some(t),
        TitleResolution::UntitledActive => None,
        TitleResolution::Subagent => {
            append_log(&format!(
                "skip subagent conversation {} (post-gen)",
                conversation_id
            ));
            return;
        }
        TitleResolution::UnsafeToSave => {
            append_log(&format!(
                "skip saving suggestion for {}: could not safely resolve title",
                conversation_id
            ));
            return;
        }
    };

    if let Some(ref t) = window_title {
        if cfg.is_project_disabled(&[t.as_str()]) {
            let _ = clear_suggestion(conversation_id, Some(t.as_str()));
            append_log(&format!("skip disabled project ({:?})", window_title));
            return;
        }
    }

    match output {
        Ok(out) if out.timed_out => {
            stats::record_timeout();
            append_log(&format!(
                "generate outer watchdog timed out after {}s for {:?}",
                GENERATE_OUTER_TIMEOUT_SECS, window_title
            ));
        }
        Ok(out) if out.success => {
            stats::record_generation(started.elapsed().as_millis() as u64);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let parsed = if let Ok(p) = serde_json::from_str::<PrintJsonOutput>(&stdout) {
                parse_suggestions_checked(p.structured_output.as_ref(), &p.response, Some(&req_id))
            } else {
                parse_suggestions_checked(None, &stdout, Some(&req_id))
            };
            let suggestions = match parsed {
                ParsedSuggestions::Ok(s) => s,
                ParsedSuggestions::ReqIdMismatch { expected, got } => {
                    append_log(&format!(
                        "discard mismatched req_id for {:?} (expected={}, got={})",
                        window_title, expected, got
                    ));
                    return;
                }
            };

            let snippet = clean_assistant_snippet(&snap.latest_assistant_message, 190);
            let attention = detect_attention_kind(
                &snap.latest_assistant_message,
                ws.pulse.as_deref(),
                !ws.deliverables.is_empty(),
            );
            if let Some(entry) = SuggestionEntry::from_parts(
                suggestions.clone(),
                ws.deliverables.clone(),
                Some(project_key.clone()),
                conversation_id.to_string(),
                window_title.clone(),
                now_secs(),
            )
            .map(|e| {
                e.with_context(snippet, attention, Some(transcript_path.to_string()))
                    .with_turn_count(snap.user_turn_count)
            }) {
                if let Err(e) = save_suggestion(entry) {
                    append_log(&format!("save_suggestion error: {}", e));
                } else {
                    if cfg.personalize_style && !suggestions.is_empty() {
                        crate::learning::record_offer(
                            conversation_id,
                            &project_key,
                            lang,
                            suggestions.clone(),
                            snap.user_turn_count,
                        );
                    }
                    append_log(&format!(
                        "saved {} suggestion(s), {} action(s) ({:?}): {:?}",
                        suggestions.len(),
                        ws.deliverables.len(),
                        window_title,
                        suggestions
                    ));
                }
            } else {
                let _ = clear_suggestion(conversation_id, window_title.as_deref());
                append_log(&format!(
                    "cleared/no suggestions for {:?} (raw: {:?})",
                    window_title,
                    stdout.trim()
                ));
            }
        }
        Ok(out) => {
            append_log(&format!("agy exited with {:?}", out.exit_code));
        }
        Err(e) => {
            append_log(&format!("failed to spawn {}: {}", agy_bin, e));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_user_request_tags() {
        let raw = "<USER_REQUEST>\nfix the build\n</USER_REQUEST>\n<ADDITIONAL_METADATA>...</ADDITIONAL_METADATA>";
        assert_eq!(strip_user_tags(raw), "fix the build");
    }

    #[test]
    fn parses_structured_and_fallback_suggestions() {
        let structured = serde_json::json!({
            "suggestions": [
                "Run cargo test now",
                "Push to GitHub",
                "Show me the diff"
            ]
        });
        assert_eq!(
            parse_suggestions(Some(&structured), ""),
            vec!["Run cargo test now", "Push to GitHub", "Show me the diff"]
        );

        let empty_structured = serde_json::json!({ "suggestions": [] });
        assert!(parse_suggestions(Some(&empty_structured), "ignore prose").is_empty());

        let raw_embedded = "some preamble\n{\"suggestions\":[\"1. Check logs\",\"Check logs\",\"Add tests\"]}";
        assert_eq!(
            parse_suggestions(None, raw_embedded),
            vec!["Check logs", "Add tests"]
        );
    }

    #[test]
    fn enforces_req_id_correlation_on_structured_and_raw_json() {
        let matched = serde_json::json!({
            "req_id": "r1-abc",
            "suggestions": ["Start Wave 1 fixes", "Show the diff"]
        });
        assert_eq!(
            parse_suggestions_checked(Some(&matched), "", Some("r1-abc")),
            ParsedSuggestions::Ok(vec!["Start Wave 1 fixes".into(), "Show the diff".into()])
        );

        let wrong = serde_json::json!({
            "req_id": "r0-prev",
            "suggestions": ["Audit VivaMem 3.1"]
        });
        assert_eq!(
            parse_suggestions_checked(Some(&wrong), "", Some("r1-abc")),
            ParsedSuggestions::ReqIdMismatch {
                expected: "r1-abc".into(),
                got: "r0-prev".into(),
            }
        );

        let missing = serde_json::json!({
            "suggestions": ["Audit VivaMem 3.1"]
        });
        assert_eq!(
            parse_suggestions_checked(Some(&missing), "", Some("r1-abc")),
            ParsedSuggestions::ReqIdMismatch {
                expected: "r1-abc".into(),
                got: "<missing>".into(),
            }
        );

        // Raw JSON fallback must also enforce req_id and refuse plain text when correlated
        let raw_ok = "noise\n{\"req_id\":\"r2-xyz\",\"suggestions\":[\"Push v0.3.3\"]}";
        assert_eq!(
            parse_suggestions_checked(None, raw_ok, Some("r2-xyz")),
            ParsedSuggestions::Ok(vec!["Push v0.3.3".into()])
        );
        let raw_wrong = "{\"req_id\":\"r1-old\",\"suggestions\":[\"Wrong chat\"]}";
        assert_eq!(
            parse_suggestions_checked(None, raw_wrong, Some("r2-xyz")),
            ParsedSuggestions::ReqIdMismatch {
                expected: "r2-xyz".into(),
                got: "r1-old".into(),
            }
        );
        assert_eq!(
            parse_suggestions_checked(None, "Just plain text line", Some("r2-xyz")),
            ParsedSuggestions::ReqIdMismatch {
                expected: "r2-xyz".into(),
                got: "<unparsed>".into(),
            }
        );
    }

    #[test]
    fn cleans_model_output() {
        assert_eq!(
            clean_suggestion("\n  \"Run cargo test now\"\nextra line"),
            Some("Run cargo test now".to_string())
        );
        assert_eq!(clean_suggestion("NONE"), None);
        assert_eq!(clean_suggestion("- ok"), None);
        assert_eq!(
            clean_suggestion("- Check the daemon logs"),
            Some("Check the daemon logs".to_string())
        );
    }

    #[test]
    fn sqlite_wal_meta_and_foreign_title_guard() {
        const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
        let path = std::env::temp_dir().join(format!(
            "agy-ghost-prompt-test-{}-{}.db",
            std::process::id(),
            now_secs()
        ));
        let path_str = path.to_string_lossy().into_owned();
        let c_path = CString::new(path_str.as_str()).unwrap();
        let mut db: *mut c_void = ptr::null_mut();
        let rc = unsafe {
            sqlite3_open_v2(
                c_path.as_ptr(),
                &mut db,
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
                ptr::null(),
            )
        };
        assert_eq!(rc, SQLITE_OK);

        let statements = [
            "PRAGMA journal_mode = WAL;",
            "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0, parent_conversation_id text NOT NULL DEFAULT '', project_id text NOT NULL DEFAULT '', workspace_uris text NOT NULL DEFAULT '', last_modified_time text NOT NULL DEFAULT '');",
            "INSERT INTO conversation_summaries VALUES ('conv-a', 'Ghost prompt', 0, '', '', '', '2026-12-02 11:00:00');",
            "INSERT INTO conversation_summaries VALUES ('conv-a2', 'Ghost prompt extended notes', 0, '', '', '', '2026-12-02 12:00:00');",
            "INSERT INTO conversation_summaries VALUES ('conv-b', 'Analisi B2B Graziella Pontevecchio', 0, '', '', '', '2026-12-02 10:00:00');",
            "INSERT INTO conversation_summaries VALUES ('sub-1', 'Ghost prompt', 1, 'conv-a', '', '', '2026-12-02 13:00:00');",
        ];
        for sql in statements {
            let c_sql = CString::new(sql).unwrap();
            let mut stmt: *mut c_void = ptr::null_mut();
            assert_eq!(
                unsafe { sqlite3_prepare_v2(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
                SQLITE_OK
            );
            let step = unsafe { sqlite3_step(stmt) };
            assert!(step == SQLITE_DONE || step == SQLITE_ROW);
            unsafe { sqlite3_finalize(stmt) };
        }
        unsafe { sqlite3_close(db) };

        let meta_a = query_sqlite_meta(&path_str, "conv-a").unwrap().unwrap();
        assert_eq!(meta_a.title.as_deref(), Some("Ghost prompt"));
        assert!(query_sqlite_meta(&path_str, "sub-1").is_err());
        assert!(query_sqlite_meta(&path_str, "missing").unwrap().is_none());

        assert!(sqlite_title_belongs_to_other_conversation(
            &path_str,
            "Analisi B2B Graziella Pon...",
            "conv-a"
        ));
        assert!(!sqlite_title_belongs_to_other_conversation(
            &path_str,
            "Analisi B2B Graziella Pon...",
            "conv-b"
        ));
        assert!(!sqlite_title_belongs_to_other_conversation(
            &path_str,
            "New Conversation",
            "conv-a"
        ));

        // Exact normalized title match wins over newer prefix-only match and ignores newer subagents
        assert_eq!(
            resolve_conversation_id_in_db(&path_str, "Ghost prompt - Outside of...").unwrap(),
            Some("conv-a".to_string())
        );
        // Truncated Antigravity header still resolves cleanly
        assert_eq!(
            resolve_conversation_id_in_db(&path_str, "Analisi B2B Graziella Pon...").unwrap(),
            Some("conv-b".to_string())
        );
        // Generic titles never resolve
        assert_eq!(
            resolve_conversation_id_in_db(&path_str, "New Conversation").unwrap(),
            None
        );

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(format!("{}-wal", path_str));
        let _ = fs::remove_file(format!("{}-shm", path_str));
    }

    #[test]
    fn sqlite_readonly_safe_enforces_query_only_and_falls_back_on_readonly_file() {
        use std::os::unix::fs::PermissionsExt;
        const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;

        let path = std::env::temp_dir().join(format!(
            "agy-ghost-wal-ro-test-{}-{}.db",
            std::process::id(),
            now_secs()
        ));
        let path_str = path.to_string_lossy().into_owned();
        let c_path = CString::new(path_str.as_str()).unwrap();
        let mut db: *mut c_void = ptr::null_mut();
        assert_eq!(
            unsafe {
                sqlite3_open_v2(
                    c_path.as_ptr(),
                    &mut db,
                    SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
                    ptr::null(),
                )
            },
            SQLITE_OK
        );
        for sql in [
            "PRAGMA journal_mode = WAL;",
            "CREATE TABLE conversation_summaries (conversation_id text PRIMARY KEY, title text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0, parent_conversation_id text NOT NULL DEFAULT '', project_id text NOT NULL DEFAULT '', workspace_uris text NOT NULL DEFAULT '', last_modified_time text NOT NULL DEFAULT '');",
            "INSERT INTO conversation_summaries VALUES ('conv-1', 'WAL Test', 0, '', '', '', '2026-12-16 12:00:00');",
        ] {
            let c_sql = CString::new(sql).unwrap();
            let mut stmt: *mut c_void = ptr::null_mut();
            assert_eq!(
                unsafe { sqlite3_prepare_v2(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
                SQLITE_OK
            );
            let step = unsafe { sqlite3_step(stmt) };
            assert!(step == SQLITE_DONE || step == SQLITE_ROW);
            unsafe { sqlite3_finalize(stmt) };
        }
        unsafe { sqlite3_close(db) };

        // Remove -shm to mimic post-checkpoint WAL state; RW+query_only must succeed cleanly
        let _ = fs::remove_file(format!("{}-shm", path_str));
        let ro_db = open_sqlite_readonly_safe(&path_str, 200).expect("open WAL db");
        let write_sql =
            CString::new("INSERT INTO conversation_summaries VALUES ('conv-2','X',0,'','','','')")
                .unwrap();
        let mut stmt: *mut c_void = ptr::null_mut();
        let prep = unsafe { sqlite3_prepare_v2(ro_db, write_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
        if prep == SQLITE_OK && !stmt.is_null() {
            let step_rc = unsafe { sqlite3_step(stmt) };
            unsafe { sqlite3_finalize(stmt) };
            assert_eq!(step_rc, SQLITE_READONLY, "PRAGMA query_only=ON must block writes");
        } else {
            assert_eq!(prep, SQLITE_READONLY, "PRAGMA query_only=ON must block writes");
        }
        unsafe { sqlite3_close(ro_db) };

        // Switch to rollback journal and chmod 0444 to test fallback to SQLITE_OPEN_READONLY
        let mut db2: *mut c_void = ptr::null_mut();
        assert_eq!(
            unsafe { sqlite3_open_v2(c_path.as_ptr(), &mut db2, SQLITE_OPEN_READWRITE, ptr::null()) },
            SQLITE_OK
        );
        let c_del = CString::new("PRAGMA journal_mode = DELETE;").unwrap();
        let mut stmt2: *mut c_void = ptr::null_mut();
        assert_eq!(
            unsafe { sqlite3_prepare_v2(db2, c_del.as_ptr(), -1, &mut stmt2, ptr::null_mut()) },
            SQLITE_OK
        );
        let _ = unsafe { sqlite3_step(stmt2) };
        unsafe {
            sqlite3_finalize(stmt2);
            sqlite3_close(db2);
        }
        let _ = fs::remove_file(format!("{}-wal", path_str));
        let _ = fs::remove_file(format!("{}-shm", path_str));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();

        let meta = query_sqlite_meta(&path_str, "conv-1").unwrap().unwrap();
        assert_eq!(meta.title.as_deref(), Some("WAL Test"));
        assert_eq!(
            resolve_conversation_id_in_db(&path_str, "WAL Test").unwrap(),
            Some("conv-1".to_string())
        );

        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(format!("{}-wal", path_str));
        let _ = fs::remove_file(format!("{}-shm", path_str));
    }

    #[test]
    fn cleans_markdown_from_assistant_snippet() {
        let raw = "### Done\n- Updated [dock.rs](file:///tmp/dock.rs) with `NSVisualEffectView`.\n```rust\nlet x = 1;\n```\nWant me to deploy now?";
        let snip = clean_assistant_snippet(raw, 160).expect("snippet");
        assert!(snip.contains("Done"));
        assert!(snip.contains("dock.rs"));
        assert!(!snip.contains("file://"));
        assert!(!snip.contains("let x = 1"));
        assert!(snip.contains("Want me to deploy now?"));
    }

    #[test]
    fn detects_attention_kinds_accurately() {
        assert_eq!(
            detect_attention_kind("All good", Some("unresolved failure: exit code 1"), true),
            Some(AttentionKind::Error)
        );
        assert_eq!(
            detect_attention_kind("57 passed; 0 failed. Ready to tag?", None, false),
            Some(AttentionKind::Question)
        );
        assert_eq!(
            detect_attention_kind("Build failed on arm64 target.", None, false),
            Some(AttentionKind::Error)
        );
        assert_eq!(
            detect_attention_kind("Exported report successfully.", None, true),
            Some(AttentionKind::Deliverable)
        );
        assert_eq!(
            detect_attention_kind("Exported report successfully.", None, false),
            None
        );
    }

    #[test]
    fn isolates_latest_exchange_on_topic_pivot_and_keeps_multiple_preambles() {
        let explicit_pivot = "\
{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Debugga il crash di cargo clippy in worker.rs</USER_REQUEST>\"}
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Ho trovato il warning in worker.rs. Vuoi che applichi la patch?\"}
{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Cambiando discorso, mi consigli un ristorante giapponese a Firenze?</USER_REQUEST>\"}
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Certo, puoi provare Momoyama o Koko.\"}
";
        let s1 = extract_recent_dialogue_from_str(explicit_pivot).expect("snapshot");
        assert!(s1.topic_pivoted);
        assert!(!s1.dialogue.contains("<prior_exchange_background>"));
        assert!(!s1.dialogue.contains("worker.rs"));
        assert!(s1.dialogue.contains("Momoyama"));

        let implicit_pivot = "\
{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Controlla gli errori del build arm64 e sistema cargo test</USER_REQUEST>\"}
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Build arm64 fallito sul linker. Vuoi aggiornare Cargo.toml?\"}
{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Quale vino rosso abbinare alla bistecca fiorentina stasera?</USER_REQUEST>\"}
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Un Chianti Classico Riserva o un Brunello di Montalcino.\"}
";
        let s2 = extract_recent_dialogue_from_str(implicit_pivot).expect("snapshot");
        assert!(s2.topic_pivoted);
        assert!(!s2.dialogue.contains("<prior_exchange_background>"));
        assert!(!s2.dialogue.contains("Cargo.toml"));

        let continuation = "\
{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Controlla gli errori del build arm64</USER_REQUEST>\"}
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Trovato un warning di clippy. Vuoi che lo corregga?\"}
{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Sì, procedi</USER_REQUEST>\"}
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Sto controllando il file...\"}
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Fatto, tutti i test passano.\"}
";
        let s3 = extract_recent_dialogue_from_str(continuation).expect("snapshot");
        assert!(!s3.topic_pivoted);
        assert!(s3.dialogue.contains("<prior_exchange_background>"));
        assert!(s3.dialogue.contains("build arm64"));
        assert!(s3.dialogue.contains("Sì, procedi"));
        assert!(s3.dialogue.contains("Fatto, tutti i test passano."));
        assert_eq!(s3.user_turn_count, 2);
    }

    #[test]
    fn loopback_rpc_accepts_content_length_and_chunked_and_rejects_remote() {
        use std::net::TcpListener;

        assert!(parse_loopback_socket_addr("127.0.0.1:55408").is_some());
        assert!(parse_loopback_socket_addr("localhost:55408").is_some());
        assert!(parse_loopback_socket_addr("[::1]:55408").is_some());
        assert!(parse_loopback_socket_addr("example.com:80").is_none());
        assert!(parse_loopback_socket_addr("192.168.1.1:8080").is_none());
        assert!(parse_loopback_socket_addr("127.0.0.1:80/evil").is_none());
        assert!(parse_loopback_socket_addr("127.0.0.1:0").is_none());

        assert!(post_loopback_json(
            "127.0.0.1:55408",
            "/test",
            "bad\r\nheader",
            "{}",
            Duration::from_millis(100)
        )
        .is_none());

        // 1) Content-Length response + verify CSRF header sent in HTTP request
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let n = s.read(&mut req_buf).unwrap();
            let req = String::from_utf8_lossy(&req_buf[..n]).to_string();
            assert!(req.contains("x-antigravity-csrf-token: secret-tok-123"));
            let body = r#"{"annotations":{"title":"Loopback OK"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
        });
        let got = post_loopback_json(
            &addr,
            "/product.v1.ConversationService/GetConversation",
            "secret-tok-123",
            "{}",
            Duration::from_secs(2),
        )
        .expect("content-length response");
        server.join().unwrap();
        let conv: ConvResponse = serde_json::from_slice(&got).unwrap();
        assert_eq!(conv.annotations.title, "Loopback OK");

        // 2) Transfer-Encoding: chunked response
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap().to_string();
        let server2 = std::thread::spawn(move || {
            let (mut s, _) = listener2.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let _ = s.read(&mut req_buf);
            let p1 = br#"{"annotations":{"#;
            let p2 = br#""title":"Chunked OK"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                p1.len(),
                std::str::from_utf8(p1).unwrap(),
                p2.len(),
                std::str::from_utf8(p2).unwrap()
            );
            s.write_all(resp.as_bytes()).unwrap();
        });
        let got2 = post_loopback_json(
            &addr2,
            "/product.v1.ConversationService/GetConversation",
            "tok",
            "{}",
            Duration::from_secs(2),
        )
        .expect("chunked response");
        server2.join().unwrap();
        let conv2: ConvResponse = serde_json::from_slice(&got2).unwrap();
        assert_eq!(conv2.annotations.title, "Chunked OK");
    }

    #[test]
    fn run_command_with_timeout_enforces_deadline_and_captures_stdout() {
        let mut fast = Command::new("/bin/sh");
        fast.args(["-c", "printf '{\"ok\":true}'"]);
        let out = run_command_with_timeout(&mut fast, Duration::from_secs(2), 4096).unwrap();
        assert!(out.success);
        assert!(!out.timed_out);
        assert_eq!(out.stdout, b"{\"ok\":true}");

        let started = Instant::now();
        let mut slow = Command::new("/bin/sh");
        slow.args(["-c", "sleep 5"]);
        let out2 = run_command_with_timeout(&mut slow, Duration::from_millis(150), 4096).unwrap();
        assert!(!out2.success);
        assert!(out2.timed_out);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn streaming_dialogue_populates_latest_turn_and_fast_turn_counter() {
        let path = std::env::temp_dir().join(format!(
            "agy-ghost-stream-turn-{}-{}.jsonl",
            std::process::id(),
            now_secs()
        ));
        let initial = "\
{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>First old topic</USER_REQUEST>\"}\n\
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Old answer\"}\n\
{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Second active topic</USER_REQUEST>\"}\n\
{\"type\":\"TOOL_RESULT\",\"content\":\"error: build failed\"}\n\
{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Updated report.md\"}\n";
        fs::write(&path, initial).unwrap();
        let path_str = path.to_string_lossy().into_owned();

        let snap = extract_recent_dialogue(&path_str).expect("snapshot");
        assert_eq!(snap.user_turn_count, 2);
        assert_eq!(snap.transcript_file_len, initial.len() as u64);
        assert!(snap.latest_turn_jsonl.contains("Second active topic"));
        assert!(snap.latest_turn_jsonl.contains("TOOL_RESULT"));
        assert!(!snap.latest_turn_jsonl.contains("First old topic"));

        assert_eq!(
            count_user_turns_fast(&path_str, snap.transcript_file_len, snap.user_turn_count),
            Some(2)
        );

        let appended = format!(
            "{}{{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Third turn</USER_REQUEST>\"}}\n",
            initial
        );
        fs::write(&path, &appended).unwrap();
        assert_eq!(
            count_user_turns_fast(&path_str, snap.transcript_file_len, snap.user_turn_count),
            Some(3)
        );

        let shrunk = "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Reset</USER_REQUEST>\"}\n";
        fs::write(&path, shrunk).unwrap();
        assert_eq!(
            count_user_turns_fast(&path_str, snap.transcript_file_len, snap.user_turn_count),
            Some(1)
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn batch_live_titles_query_resolves_multiple_conversations_in_one_open() {
        let path = std::env::temp_dir().join(format!(
            "agy-ghost-batch-titles-{}-{}.db",
            std::process::id(),
            now_secs()
        ));
        let path_str = path.to_string_lossy().into_owned();
        let c_path = CString::new(path_str.as_str()).unwrap();
        let mut db: *mut c_void = ptr::null_mut();
        assert_eq!(
            unsafe {
                sqlite3_open_v2(
                    c_path.as_ptr(),
                    &mut db,
                    SQLITE_OPEN_READWRITE | 0x0000_0004,
                    ptr::null(),
                )
            },
            SQLITE_OK
        );
        for stmt_sql in [
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT);",
            "INSERT INTO conversation_summaries VALUES ('c1', 'Alpha Chat');",
            "INSERT INTO conversation_summaries VALUES ('c2', 'Beta Chat');",
            "INSERT INTO conversation_summaries VALUES ('c3', 'New Conversation');",
        ] {
            let c_sql = CString::new(stmt_sql).unwrap();
            let mut stmt: *mut c_void = ptr::null_mut();
            assert_eq!(
                unsafe { sqlite3_prepare_v2(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) },
                SQLITE_OK
            );
            assert_eq!(unsafe { sqlite3_step(stmt) }, SQLITE_DONE);
            unsafe { sqlite3_finalize(stmt) };
        }
        unsafe { sqlite3_close(db) };

        let got = live_titles_for_conversations_in_db(&path_str, &["c1", "c2", "c3", "c1", ""]);
        assert_eq!(got.len(), 2);
        assert_eq!(got.get("c1").map(String::as_str), Some("Alpha Chat"));
        assert_eq!(got.get("c2").map(String::as_str), Some("Beta Chat"));
        assert!(!got.contains_key("c3"));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn read_bounded_reader_caps_input() {
        let big = "x".repeat(1024);
        let got = read_bounded_reader(io::Cursor::new(big.as_bytes()), 128);
        assert_eq!(got.len(), 128);
    }
}
