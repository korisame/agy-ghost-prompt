use crate::state::AttentionKind;
use serde::Deserialize;
use std::fs;
use std::io::{self, BufRead, Seek, SeekFrom};

const MAX_LATEST_TURN_BYTES: usize = 512 * 1024;

#[derive(Debug, Deserialize)]
struct TranscriptStep {
    #[serde(rename = "type", default)]
    step_type: String,
    #[serde(default)]
    content: String,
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

pub(super) fn truncate_chars(s: &str, max_chars: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::now_secs;

    #[test]
    fn strips_user_request_tags() {
        let raw = "<USER_REQUEST>\nfix the build\n</USER_REQUEST>\n<ADDITIONAL_METADATA>...</ADDITIONAL_METADATA>";
        assert_eq!(strip_user_tags(raw), "fix the build");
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

}
