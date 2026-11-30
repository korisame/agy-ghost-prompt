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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopHookInput {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    transcript_path: String,
    #[serde(default)]
    termination_reason: String,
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
            let job = WorkerJob {
                conversation_id: input.conversation_id.clone(),
                transcript_path: input.transcript_path.clone(),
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

pub fn clean_suggestion(raw: &str) -> Option<String> {
    let max_chars = load_config().max_chars;
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?
        .to_string();

    let cleaned = first_line
        .trim_matches('"')
        .trim_matches('\'')
        .trim_matches('`')
        .trim_start_matches("- ")
        .trim_start_matches("* ")
        .trim_start_matches("• ")
        .trim()
        .to_string();

    if cleaned.is_empty()
        || cleaned.eq_ignore_ascii_case("NONE")
        || cleaned.eq_ignore_ascii_case("N/A")
        || cleaned.len() < 3
    {
        return None;
    }

    Some(truncate_chars(&cleaned, max_chars))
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

fn query_sqlite_title(db_path: &str, conversation_id: &str) -> Result<Option<String>, ()> {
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
        "SELECT nesting_depth, parent_conversation_id, title FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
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
        let parent_ptr = unsafe { sqlite3_column_text(stmt, 1) };
        let title_ptr = unsafe { sqlite3_column_text(stmt, 2) };
        let parent = if parent_ptr.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(parent_ptr as *const c_char) }
                .to_string_lossy()
                .trim()
                .to_string()
        };
        let title = if title_ptr.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(title_ptr as *const c_char) }
                .to_string_lossy()
                .trim()
                .to_string()
        };
        if depth > 0 || !parent.is_empty() {
            Err(())
        } else if !title.is_empty() {
            Ok(Some(title))
        } else {
            Ok(None)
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

/// Fetches the exact conversation title via Antigravity's local SQLite index (native libsqlite3 FFI,
/// immune to ~/.sqliterc and PATH) with fallback to the local Language Server RPC.
/// Returns `Err(())` if this is a child/subagent conversation that should be skipped.
pub fn resolve_conversation_title(conversation_id: &str) -> Result<Option<String>, ()> {
    if conversation_id.is_empty() {
        return Ok(None);
    }

    if let Ok(home) = std::env::var("HOME") {
        let db_path = format!("{}/.gemini/antigravity/conversation_summaries.db", home);
        if std::path::Path::new(&db_path).exists() {
            match query_sqlite_title(&db_path, conversation_id) {
                Err(()) => return Err(()),
                Ok(Some(title)) => return Ok(Some(title)),
                Ok(None) => {}
            }
        }
    }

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
        "{}You are predicting the single most likely next message the USER will type into the chat composer right now, like Codex/Claude ghost-text autocomplete.\n\
         Rules:\n\
         - Write from the USER's perspective (an actionable command, confirmation, or short follow-up question the user would send to the assistant — NEVER a question from the assistant to the user).\n\
         - CRITICAL LANGUAGE RULE: Look at the user's recent messages below (\"{}\"). Detect the exact language the user writes in this chat (e.g. Italian vs English) and write your predicted follow-up STRICTLY in THAT SAME language — even if code, file names, or the assistant's reply contain another language.\n\
         - Match the user's casual/direct tone.\n\
         - One short line, ideally 4 to 14 words (max 95 characters).\n\
         - Output ONLY the raw prompt text. No quotes, no markdown, no bullets, no explanation.\n\
         - If no natural follow-up exists, output exactly NONE.\n\n\
         Recent conversation:\n{}",
        prefix,
        snap.recent_user_messages,
        snap.dialogue
    )
}

pub fn run_generate(conversation_id: &str, transcript_path: &str) {
    let window_title = match resolve_conversation_title(conversation_id) {
        Err(()) => {
            append_log(&format!("skip subagent conversation {}", conversation_id));
            return;
        }
        Ok(Some(title)) => Some(title),
        Ok(None) => ax::get_active_window_title(),
    };

    let Some(snap) = extract_recent_dialogue(transcript_path) else {
        append_log(&format!("generate: no dialogue found in {}", transcript_path));
        return;
    };

    let model = load_config().model;
    let prompt = build_prompt(&snap, false);

    let agy_bin = resolve_agy_bin();
    let output = Command::new(&agy_bin)
        .current_dir("/tmp")
        .env(INTERNAL_ENV, "1")
        .arg("--model")
        .arg(&model)
        .arg("--disable-slash-commands")
        .arg("--output-format")
        .arg("text")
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
            if let Some(suggestion) = clean_suggestion(&stdout) {
                let entry = SuggestionEntry {
                    text: suggestion.clone(),
                    conversation_id: conversation_id.to_string(),
                    window_title: window_title.clone(),
                    updated_at: now_secs(),
                };
                if let Err(e) = save_suggestion(entry) {
                    append_log(&format!("save_suggestion error: {}", e));
                } else {
                    append_log(&format!(
                        "saved suggestion ({:?}): {:?}",
                        window_title, suggestion
                    ));
                }
            } else {
                let _ = clear_suggestion(conversation_id, window_title.as_deref());
                append_log(&format!(
                    "cleared/no suggestion for {:?} (raw: {:?})",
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
