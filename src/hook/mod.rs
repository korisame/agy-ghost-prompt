mod rpc;
mod sqlite;
mod transcript;

pub use sqlite::{
    conversation_summaries_stamp, finalize_window_title, live_titles_for_conversations_fast,
    resolve_conversation_id_for_window_title, resolve_conversation_meta_with_rpc,
    resolve_conversation_title, running_conversation_ids_fast, DbFileStamp, TitleResolution,
};
pub use transcript::{
    clean_assistant_snippet, count_user_turns_fast, default_transcript_path_for_conversation,
    detect_attention_kind, extract_recent_dialogue, read_last_assistant_tail_fast,
    DialogueSnapshot,
};
use rpc::run_command_with_timeout;
use transcript::truncate_chars;
#[cfg(test)]
use transcript::extract_recent_dialogue_from_str;

use crate::config::load_config;
use crate::state::{
    append_rotated_log, cache_dir, clear_suggestion, now_secs, save_suggestion, SuggestionEntry,
};
use crate::stats;
use crate::worker::{self, WorkerJob};
use serde::Deserialize;
use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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

pub fn append_log(msg: &str) {
    append_rotated_log(&cache_dir().join("hook.log"), msg);
}

/// Fast synchronous entrypoint for Antigravity's PreInvocation hook.
/// Clears any previous turn's suggestion for this conversation immediately so
/// nothing stale appears while the agent is actively running.
const MAX_HOOK_STDIN_BYTES: u64 = 256 * 1024;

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


const GENERATE_OUTER_TIMEOUT_SECS: u64 = 35;
const MAX_GENERATE_STDOUT_BYTES: usize = 512 * 1024;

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
         - CRITICAL COMPLETED-WORK RULE: Read the assistant's latest reply carefully. NEVER suggest an action the assistant just reported as already completed, installed, restarted, pushed, tested, or verified (e.g. do NOT suggest restarting a service, running tests, or pushing if the reply already states that step is done). Only suggest genuine next steps, follow-up questions, or remaining open items.\n\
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
    fn read_bounded_reader_caps_input() {
        let big = "x".repeat(1024);
        let got = read_bounded_reader(io::Cursor::new(big.as_bytes()), 128);
        assert_eq!(got.len(), 128);
    }
    #[test]
    fn build_prompt_includes_completed_work_suppression_rule() {
        let snap = extract_recent_dialogue_from_str(
            "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>Riavvia e verifica</USER_REQUEST>\"}\n{\"type\":\"PLANNER_RESPONSE\",\"content\":\"Fatto, daemon riavviato e test verdi.\"}\n",
        )
        .expect("snapshot");
        let p = build_prompt(&snap, true, "", None, "req-test-1");
        assert!(p.contains("CRITICAL COMPLETED-WORK RULE"));
        assert!(p.contains("already completed"));
        assert!(p.contains("req-test-1"));
        assert!(!p.contains('\u{2014}') && !p.contains('\u{2013}'));
    }
}
