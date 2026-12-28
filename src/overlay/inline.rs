//! Pure Fish-shell prefix and smart mid-sentence inline completion engine.

pub(super) const MIN_LEADIN_PREFIX_CHARS: usize = 2;
pub(super) const MIN_MID_SENTENCE_CHARS: usize = 4;

pub(super) fn is_inline_stopword(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "per"
            | "che"
            | "con"
            | "non"
            | "una"
            | "uno"
            | "gli"
            | "del"
            | "dei"
            | "nel"
            | "sul"
            | "tra"
            | "fra"
            | "sono"
            | "come"
            | "cosa"
            | "dove"
            | "quando"
            | "quindi"
            | "allora"
            | "anche"
            | "solo"
            | "tutto"
            | "molto"
            | "questo"
            | "questa"
            | "quello"
            | "quella"
            | "perfetto"
            | "ottimo"
            | "grazie"
            | "the"
            | "and"
            | "for"
            | "with"
            | "that"
            | "this"
            | "from"
            | "have"
            | "what"
            | "when"
            | "where"
            | "also"
            | "just"
            | "then"
            | "into"
            | "about"
            | "some"
            | "more"
    )
}

const CONVERSATIONAL_LEAD_INS: &[&str] = &[
    "sounds good, ",
    "va bene, ",
    "perfetto, ",
    "perfetto ",
    "ottimo, ",
    "ottimo ",
    "awesome, ",
    "allora, ",
    "allora ",
    "grazie, ",
    "intanto ",
    "thanks, ",
    "great, ",
    "bene, ",
    "nice, ",
    "sure, ",
    "cool, ",
    "yes, ",
    "ora ",
    "sì, ",
    "si, ",
    "ok, ",
    "ok ",
];

/// Strips up to two conversational openers (e.g. `"Perfetto, ora fai commit"` -> `"fai commit"`)
/// so smart inline completion triggers even when you skip polite lead-ins while typing.
pub fn strip_conversational_lead_in(candidate: &str) -> Option<&str> {
    let mut cur = candidate.trim_start();
    let mut stripped_any = false;
    for _ in 0..2 {
        let lower = cur.to_lowercase();
        let mut matched_len: Option<usize> = None;
        for &prefix in CONVERSATIONAL_LEAD_INS {
            if lower.starts_with(prefix) {
                let p_chars = prefix.chars().count();
                if let Some((byte_idx, _)) = cur.char_indices().nth(p_chars) {
                    matched_len = Some(byte_idx);
                    break;
                }
            }
        }
        if let Some(b) = matched_len {
            cur = cur[b..].trim_start();
            stripped_any = true;
        } else {
            break;
        }
    }
    if stripped_any && !cur.is_empty() {
        Some(cur)
    } else {
        None
    }
}

/// Case-insensitive word-boundary substring matcher inside `candidate`, returning the remaining
/// suffix after `typed` (requires `typed` >= 4 chars, non-stopword, and remaining suffix >= 3 chars).
pub fn match_word_boundary_substring(candidate: &str, typed: &str) -> Option<String> {
    let typed_chars: Vec<char> = typed.chars().collect();
    if typed_chars.len() < MIN_MID_SENTENCE_CHARS
        || typed.trim().is_empty()
        || typed.contains('\n')
        || is_inline_stopword(typed)
    {
        return None;
    }
    let typed_lower: String = typed.to_lowercase();
    let cand_indices: Vec<(usize, char)> = candidate.char_indices().collect();
    if cand_indices.len() <= typed_chars.len() {
        return None;
    }
    // Start at index 1 (index 0 is handled by exact prefix matcher)
    for start in 1..=(cand_indices.len() - typed_chars.len()) {
        let prev = cand_indices[start - 1].1;
        if prev.is_alphanumeric() {
            continue;
        }
        let slice_start = cand_indices[start].0;
        let end_pos = start + typed_chars.len();
        if end_pos >= cand_indices.len() {
            continue;
        }
        let slice_end = cand_indices[end_pos].0;
        if candidate[slice_start..slice_end].to_lowercase() == typed_lower {
            let suffix = &candidate[slice_end..];
            if suffix.trim().chars().count() >= 3 {
                return Some(suffix.to_string());
            }
        }
    }
    None
}

/// Returns the next single word chunk (including leading whitespace, word characters, and up to
/// one trailing space) for `Option+Right` Fish/Cursor-style word-by-word acceptance.
pub fn next_word_chunk(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let mut chars = text.char_indices().peekable();
    let mut end_byte = 0usize;

    // Include any leading whitespace first
    while let Some(&(idx, c)) = chars.peek() {
        if c.is_whitespace() {
            end_byte = idx + c.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    // Include one contiguous non-whitespace word
    while let Some(&(idx, c)) = chars.peek() {
        if !c.is_whitespace() {
            end_byte = idx + c.len_utf8();
            chars.next();
        } else {
            break;
        }
    }
    // Include a single trailing space so consecutive Option+Right presses read naturally
    if let Some(&(idx, c)) = chars.peek() {
        if c == ' ' {
            end_byte = idx + c.len_utf8();
        }
    }
    if end_byte == 0 {
        None
    } else {
        Some(text[..end_byte].to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixMatch {
    pub full_text: String,
    pub suffix: String,
}

/// Unicode-safe, case-insensitive prefix matcher returning the exact remaining suffix of `candidate`
/// after `typed`. Returns `None` if `typed` is empty, whitespace-only, multi-line, doesn't match,
/// or already equals the entire candidate.
pub fn strip_prefix_case_insensitive(candidate: &str, typed: &str) -> Option<String> {
    if typed.is_empty() || typed.trim().is_empty() || typed.contains('\n') {
        return None;
    }
    let typed_chars = typed.chars().count();
    let cand_prefix: String = candidate.chars().take(typed_chars).collect();
    if cand_prefix.chars().count() < typed_chars {
        return None;
    }
    if cand_prefix.to_lowercase() != typed.to_lowercase() {
        return None;
    }
    let byte_offset = candidate.char_indices().nth(typed_chars)?.0;
    let suffix = &candidate[byte_offset..];
    if suffix.is_empty() {
        None
    } else {
        Some(suffix.to_string())
    }
}

/// Smart Fish-shell inline completion scoped strictly to the current turn's chat suggestions
/// (deduplicated, capped at 3):
/// 1. Exact prefix on current chat suggestions (1+ chars)
/// 2. Lead-in-stripped prefix on current chat suggestions (2+ chars, skips "Perfetto, " / "Ok, ")
/// 3. Word-boundary mid-sentence match on current chat suggestions (4+ chars, non-stopword)
pub fn match_prefix_candidates(typed: &str, chat_suggestions: &[String]) -> Vec<PrefixMatch> {
    if typed.is_empty() || typed.trim().is_empty() || typed.contains('\n') || chat_suggestions.is_empty() {
        return Vec::new();
    }
    let typed_len = typed.chars().count();
    let mut out: Vec<PrefixMatch> = Vec::new();

    let push_if_new = |out: &mut Vec<PrefixMatch>, full: &str, suffix: String| {
        if !out.iter().any(|m| m.full_text.eq_ignore_ascii_case(full)) {
            out.push(PrefixMatch {
                full_text: full.to_string(),
                suffix,
            });
        }
    };

    // Tier 1: exact prefix on current chat
    for cand in chat_suggestions {
        if let Some(suffix) = strip_prefix_case_insensitive(cand, typed) {
            push_if_new(&mut out, cand, suffix);
            if out.len() >= 3 {
                return out;
            }
        }
    }

    // Tier 2: lead-in-stripped prefix on current chat (2+ chars)
    if typed_len >= MIN_LEADIN_PREFIX_CHARS {
        for cand in chat_suggestions {
            if let Some(body) = strip_conversational_lead_in(cand) {
                if let Some(suffix) = strip_prefix_case_insensitive(body, typed) {
                    push_if_new(&mut out, cand, suffix);
                    if out.len() >= 3 {
                        return out;
                    }
                }
            }
        }
    }

    // Tier 3: word-boundary mid-sentence match on current chat (4+ chars, non-stopword)
    if typed_len >= MIN_MID_SENTENCE_CHARS {
        for cand in chat_suggestions {
            if let Some(suffix) = match_word_boundary_substring(cand, typed) {
                push_if_new(&mut out, cand, suffix);
                if out.len() >= 3 {
                    return out;
                }
            }
        }
    }

    out
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fish_style_prefix_completion_is_scoped_to_current_turn_with_unicode() {
        let chat = vec![
            "Fix needless_bool in src/worker.rs and push".to_string(),
            "Fammi vedere il diff completo".to_string(),
            "È pronto il rilascio v0.4.0?".to_string(),
        ];

        // 1-char prefix matches current chat suggestions only
        let m1 = match_prefix_candidates("f", &chat);
        assert_eq!(m1.len(), 2);
        assert_eq!(m1[0].suffix, "ix needless_bool in src/worker.rs and push");
        assert_eq!(m1[1].suffix, "ammi vedere il diff completo");

        // 4+ char prefix matches current chat suggestions without pulling global history
        let m2 = match_prefix_candidates("fix ", &chat);
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].suffix, "needless_bool in src/worker.rs and push");

        // Empty chat suggestions (dismissed / agent running / missing entry) never emit stale matches
        assert!(match_prefix_candidates("run cargo", &[]).is_empty());
        assert!(match_prefix_candidates("run", &chat).is_empty());

        // Unicode accented characters slice safely on char boundaries
        let m_uni = match_prefix_candidates("è pr", &chat);
        assert_eq!(m_uni.len(), 1);
        assert_eq!(m_uni[0].suffix, "onto il rilascio v0.4.0?");

        // Full exact match (empty suffix), whitespace-only, and multi-line return empty
        assert!(match_prefix_candidates("Fammi vedere il diff completo", &chat).is_empty());
        assert!(match_prefix_candidates("   ", &chat).is_empty());
        assert!(match_prefix_candidates("fix\nline2", &chat).is_empty());
    }

    #[test]
    fn smart_inline_strips_lead_ins_matches_keywords_and_blocks_stopwords() {
        let chat = vec![
            "Perfetto, fai commit e push su main per questa release".to_string(),
            "Great, now run cargo clippy --all-targets with strict checks".to_string(),
            "Allora verifica questa configurazione prima del rilascio".to_string(),
        ];

        // Lead-in stripping on 2+ chars ("Perfetto, " skipped!)
        let m1 = match_prefix_candidates("fai ", &chat);
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].suffix, "commit e push su main per questa release");

        // Double lead-in stripping
        assert_eq!(
            strip_conversational_lead_in("Perfetto, ora aggiorna Homebrew"),
            Some("aggiorna Homebrew")
        );

        // Word-boundary mid-sentence keyword completion (4+ chars, non-stopword)
        let m2 = match_prefix_candidates("commit", &chat);
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].suffix, " e push su main per questa release");

        let m_clippy = match_prefix_candidates("clippy", &chat);
        assert_eq!(m_clippy.len(), 1);
        assert_eq!(m_clippy[0].suffix, " --all-targets with strict checks");

        // Mid-word substring and mid-sentence stopwords MUST NOT falsely trigger
        assert!(match_prefix_candidates("mmit", &chat).is_empty());
        assert!(match_prefix_candidates("with", &chat).is_empty());
        assert!(match_prefix_candidates("questa", &chat).is_empty());
        assert!(
            match_prefix_candidates("per", &["Fai commit per questa release".to_string()])
                .is_empty()
        );
    }

    #[test]
    fn next_word_chunk_walks_unicode_text_smoothly() {
        let mut rest = "Apri così il report finale";
        let mut chunks = Vec::new();
        while let Some(c) = next_word_chunk(rest) {
            rest = &rest[c.len()..];
            chunks.push(c);
        }
        assert_eq!(chunks, vec!["Apri ", "così ", "il ", "report ", "finale"]);
        assert_eq!(next_word_chunk(" e push"), Some(" e ".to_string()));
        assert_eq!(next_word_chunk(""), None);
    }

}
