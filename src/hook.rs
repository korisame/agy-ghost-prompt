use crate::ax;
use crate::config::load_config;
use crate::state::{cache_dir, clear_suggestion, now_secs, save_suggestion, SuggestionEntry};
use crate::worker::{self, WorkerJob};
use serde::Deserialize;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::ptr;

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
const SQLITE_ROW: c_int = 100;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_TRANSIENT: isize = -1;

pub const INTERNAL_ENV: &str = "AGY_GHOST_PROMPT_INTERNAL";
pub const SUGGESTIONS_SCHEMA: &str = r#"{"type":"object","properties":{"suggestions":{"type":"array","items":{"type":"string"},"maxItems":3}},"required":["suggestions"]}"#;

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
    let dir = cache_dir();
    let _ = fs::create_dir_all(&dir);
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("hook.log"))
    {
        let _ = writeln!(f, "[{}] {}", now_secs(), msg);
    }
}

/// Fast synchronous entrypoint for Antigravity's PreInvocation hook.
/// Clears any previous turn's suggestion for this conversation immediately so
/// nothing stale appears while the agent is actively running.
pub fn run_clear_hook() {
    if std::env::var(INTERNAL_ENV).is_ok() {
        println!("{{}}");
        return;
    }

    let mut buf = String::new();
    let _ = io::stdin().read_to_string(&mut buf);

    if let Ok(input) = serde_json::from_str::<StopHookInput>(&buf) {
        if !input.conversation_id.is_empty() {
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

    let mut buf = String::new();
    let _ = io::stdin().read_to_string(&mut buf);

    if let Ok(input) = serde_json::from_str::<StopHookInput>(&buf) {
        let should_run = input.termination_reason.is_empty()
            || input.termination_reason == "NO_TOOL_CALL"
            || input.termination_reason == "INJECTED_RESPONSE";

        if should_run && !input.transcript_path.is_empty() {
            let cfg = load_config();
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
    pub recent_user_messages: String,
    pub user_turn_count: usize,
}

pub fn extract_recent_dialogue(transcript_path: &str) -> Option<DialogueSnapshot> {
    let content = fs::read_to_string(transcript_path).ok()?;
    let mut turns: Vec<(&'static str, String)> = Vec::new();
    let mut user_msgs: Vec<String> = Vec::new();
    let mut user_turn_count = 0usize;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(step) = serde_json::from_str::<TranscriptStep>(line) else {
            continue;
        };
        if step.step_type == "USER_INPUT" && !step.content.trim().is_empty() {
            let cleaned = strip_user_tags(&step.content);
            if !cleaned.is_empty() {
                user_turn_count += 1;
                user_msgs.push(truncate_chars(&cleaned, 140));
                turns.push(("USER", truncate_chars(&cleaned, 450)));
            }
        } else if step.step_type == "PLANNER_RESPONSE" && !step.content.trim().is_empty() {
            turns.push(("ASSISTANT", truncate_chars(step.content.trim(), 1200)));
        }
    }

    if turns.is_empty() {
        return None;
    }

    let u_start = user_msgs.len().saturating_sub(3);
    let recent_user_messages = user_msgs[u_start..].join(" | ");

    let start = turns.len().saturating_sub(4);
    let mut dialogue = String::new();
    for (role, text) in &turns[start..] {
        dialogue.push_str(role);
        dialogue.push_str(": ");
        dialogue.push_str(text);
        dialogue.push_str("\n\n");
    }

    Some(DialogueSnapshot {
        dialogue,
        recent_user_messages,
        user_turn_count,
    })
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
    suggestions: Vec<String>,
}

/// Parses 1-3 ranked suggestions from `agy`'s `--json-schema` structured_output
/// (with graceful fallback to JSON embedded in raw text or plain lines).
pub fn parse_suggestions(
    structured_output: Option<&serde_json::Value>,
    raw_response: &str,
) -> Vec<String> {
    let max_chars = load_config().max_chars;

    // 1. Primary: structured_output enforced by `agy --json-schema`
    if let Some(val) = structured_output {
        if let Ok(parsed) = serde_json::from_value::<SuggestionsPayload>(val.clone()) {
            let cleaned = push_unique_suggestions(&parsed.suggestions, max_chars);
            if !cleaned.is_empty() {
                return cleaned;
            }
            // If schema explicitly returned empty array `{"suggestions": []}`, respect NONE
            if val.get("suggestions").is_some() {
                return Vec::new();
            }
        }
    }

    // 2. Fallback: find last JSON object `{"suggestions": [...]}` inside raw text
    if let Some(start) = raw_response.rfind("{\"suggestions\"") {
        if let Some(rel_end) = raw_response[start..].find('}') {
            let slice = &raw_response[start..=start + rel_end];
            if let Ok(parsed) = serde_json::from_str::<SuggestionsPayload>(slice) {
                return push_unique_suggestions(&parsed.suggestions, max_chars);
            }
        }
    }

    // 3. Fallback: parse non-empty lines (ignoring JSON/fence noise)
    let lines: Vec<String> = raw_response
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("```") && !l.starts_with('{') && !l.starts_with('}'))
        .map(String::from)
        .collect();
    push_unique_suggestions(&lines, max_chars)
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

fn query_sqlite_meta(db_path: &str, conversation_id: &str) -> Result<Option<ConversationMeta>, ()> {
    let Ok(c_path) = CString::new(db_path) else {
        return Ok(None);
    };
    let mut db: *mut c_void = ptr::null_mut();
    let rc = unsafe { sqlite3_open_v2(c_path.as_ptr(), &mut db, SQLITE_OPEN_READONLY, ptr::null()) };
    if rc != SQLITE_OK || db.is_null() {
        if !db.is_null() {
            unsafe { sqlite3_close(db) };
        }
        return Ok(None);
    }

    unsafe { sqlite3_busy_timeout(db, 1000) };

    let sql = CString::new(
        "SELECT nesting_depth, parent_conversation_id, title, project_id, workspace_uris FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
    )
    .unwrap();
    let mut stmt: *mut c_void = ptr::null_mut();
    let prep = unsafe { sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if prep != SQLITE_OK || stmt.is_null() {
        unsafe { sqlite3_close(db) };
        return Ok(None);
    }

    let Ok(c_id) = CString::new(conversation_id) else {
        unsafe {
            sqlite3_finalize(stmt);
            sqlite3_close(db);
        }
        return Ok(None);
    };

    unsafe { sqlite3_bind_text(stmt, 1, c_id.as_ptr(), -1, SQLITE_TRANSIENT) };

    let result = if unsafe { sqlite3_step(stmt) } == SQLITE_ROW {
        let depth = unsafe { sqlite3_column_int(stmt, 0) };
        let parent = col_str(stmt, 1);
        let title = col_str(stmt, 2);
        let project_id = col_str(stmt, 3);
        let workspace_uris = col_str(stmt, 4);
        if depth > 0 || !parent.is_empty() {
            Err(())
        } else {
            Ok(Some(ConversationMeta {
                title: if title.is_empty() { None } else { Some(title) },
                project_id,
                workspace_uris,
            }))
        }
    } else {
        Ok(None)
    };

    unsafe {
        sqlite3_finalize(stmt);
        sqlite3_close(db);
    }
    result
}

pub fn resolve_conversation_meta(conversation_id: &str) -> Result<Option<ConversationMeta>, ()> {
    if conversation_id.is_empty() {
        return Ok(None);
    }

    if let Ok(home) = std::env::var("HOME") {
        let db_path = format!("{}/.gemini/antigravity/conversation_summaries.db", home);
        if std::path::Path::new(&db_path).exists() {
            match query_sqlite_meta(&db_path, conversation_id) {
                Err(()) => return Err(()),
                Ok(Some(meta)) => return Ok(Some(meta)),
                Ok(None) => {}
            }
        }
    }

    Ok(resolve_conversation_title_rpc(conversation_id)?.map(|t| ConversationMeta {
        title: Some(t),
        project_id: String::new(),
        workspace_uris: String::new(),
    }))
}

/// Fetches the exact conversation title via Antigravity's local SQLite index (native libsqlite3 FFI,
/// immune to ~/.sqliterc and PATH) with fallback to the local Language Server RPC.
/// Returns `Err(())` if this is a child/subagent conversation that should be skipped.
pub fn resolve_conversation_title(conversation_id: &str) -> Result<Option<String>, ()> {
    Ok(resolve_conversation_meta(conversation_id)?.and_then(|m| m.title))
}

fn resolve_conversation_title_rpc(conversation_id: &str) -> Result<Option<String>, ()> {

    let (Ok(addr), Ok(csrf)) = (
        std::env::var("ANTIGRAVITY_LS_ADDRESS"),
        std::env::var("ANTIGRAVITY_CSRF_TOKEN"),
    ) else {
        return Ok(None);
    };
    if addr.is_empty() || csrf.is_empty() {
        return Ok(None);
    }

    let url = format!("http://{}/product.v1.ConversationService/GetConversation", addr);
    let body = serde_json::json!({ "conversationId": conversation_id }).to_string();
    let out = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "2",
            "-X",
            "POST",
            &url,
            "-H",
            "Content-Type: application/json",
            "-H",
            "Connect-Protocol-Version: 1",
            "-H",
            &format!("x-antigravity-csrf-token: {}", csrf),
            "-d",
            &body,
        ])
        .output();

    let Ok(out) = out else {
        return Ok(None);
    };
    if !out.status.success() {
        return Ok(None);
    }
    let Ok(conv) = serde_json::from_slice::<ConvResponse>(&out.stdout) else {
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

pub fn build_prompt(snap: &DialogueSnapshot, warm_session: bool) -> String {
    let prefix = if warm_session {
        "Ignore all prior messages in this helper session. Evaluate ONLY the conversation snippet below.\n"
    } else {
        ""
    };
    format!(
        "{}You are predicting the top 3 most likely next messages the USER will type into the chat composer right now, ranked from most likely (#1) to third most likely (#3), like Codex/Claude ghost-text autocomplete.\n\
         Rules:\n\
         - Write every suggestion from the USER's perspective (an actionable command, direct answer/confirmation, or short follow-up question the user would send to the assistant — NEVER a question from the assistant to the user).\n\
         - Make the 3 suggestions genuinely distinct: #1 = most likely immediate next action or direct answer; #2 = strong alternative or refinement; #3 = natural verification, diff check, or follow-up question.\n\
         - CRITICAL LANGUAGE RULE: Look at the user's recent messages below (\"{}\"). Detect the exact language the user writes in this chat (e.g. Italian vs English) and write ALL suggestions STRICTLY in THAT SAME language — even if code, file names, or the assistant's reply contain another language.\n\
         - Match the user's casual/direct tone. Each suggestion should be one concise line (4 to 14 words, max 95 characters), with no markdown or bullets.\n\
         - Respond ONLY with a raw JSON object matching {{\"suggestions\":[\"...\",\"...\",\"...\"]}} (no prose, no code fences). If no natural follow-up exists, output {{\"suggestions\":[]}}.\n\n\
         Recent conversation:\n{}",
        prefix,
        snap.recent_user_messages,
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

pub fn run_generate(conversation_id: &str, transcript_path: &str) {
    let cfg = load_config();
    let meta = match resolve_conversation_meta(conversation_id) {
        Err(()) => {
            append_log(&format!("skip subagent conversation {}", conversation_id));
            return;
        }
        Ok(m) => m,
    };

    let window_title = meta
        .as_ref()
        .and_then(|m| m.title.clone())
        .or_else(ax::get_active_window_title);

    if let Some(ref m) = meta {
        let mut cands = vec![m.project_id.as_str(), m.workspace_uris.as_str()];
        if let Some(ref t) = window_title {
            cands.push(t.as_str());
        }
        if cfg.is_project_disabled(&cands) {
            let _ = clear_suggestion(conversation_id, window_title.as_deref());
            append_log(&format!(
                "skip disabled project ({:?}, project={})",
                window_title, m.project_id
            ));
            return;
        }
    }

    let Some(snap) = extract_recent_dialogue(transcript_path) else {
        append_log(&format!("generate: no dialogue found in {}", transcript_path));
        return;
    };

    let model = cfg.model;
    let prompt = build_prompt(&snap, false);

    let agy_bin = resolve_agy_bin();
    let output = Command::new(&agy_bin)
        .current_dir("/tmp")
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
        .arg(&prompt)
        .output();

    // If user already sent a newer message while generation was running, discard stale suggestion
    if let Some(after) = extract_recent_dialogue(transcript_path) {
        if after.user_turn_count > snap.user_turn_count {
            append_log(&format!(
                "discard stale suggestion for {:?} (user already sent turn {})",
                window_title, after.user_turn_count
            ));
            return;
        }
    }

    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let suggestions = if let Ok(parsed) = serde_json::from_str::<PrintJsonOutput>(&stdout) {
                parse_suggestions(parsed.structured_output.as_ref(), &parsed.response)
            } else {
                parse_suggestions(None, &stdout)
            };

            if let Some(entry) = SuggestionEntry::from_suggestions(
                suggestions.clone(),
                conversation_id.to_string(),
                window_title.clone(),
                now_secs(),
            ) {
                if let Err(e) = save_suggestion(entry) {
                    append_log(&format!("save_suggestion error: {}", e));
                } else {
                    append_log(&format!(
                        "saved {} suggestion(s) ({:?}): {:?}",
                        suggestions.len(),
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
            let stderr = String::from_utf8_lossy(&out.stderr);
            append_log(&format!(
                "agy exited with {:?}: {}",
                out.status.code(),
                stderr.trim()
            ));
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
}
