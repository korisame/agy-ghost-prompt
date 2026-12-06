use crate::state::{cache_dir, normalize_title, now_secs};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_PROJECTS: usize = 24;
const MAX_PREFERRED_PER_PROJECT: usize = 6;
const MAX_EDITS_PER_PROJECT: usize = 4;
const MAX_GLOBAL_EDITS: usize = 8;
const MAX_AVOIDED_PER_PROJECT: usize = 4;
const MAX_PENDING_OFFERS: usize = 60;
const PENDING_TTL_SECS: u64 = 7 * 86_400;
const MAX_SNIPPET_CHARS: usize = 95;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EditLesson {
    pub suggested: String,
    pub actual: String,
    #[serde(default)]
    pub lang: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProjectMemory {
    pub preferred: Vec<String>,
    pub edits: Vec<EditLesson>,
    pub avoided: Vec<String>,
    pub last_used: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingOffer {
    pub project_key: String,
    pub lang: String,
    pub offered: Vec<String>,
    #[serde(default)]
    pub accepted_text: Option<String>,
    pub user_turn_count: usize,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LearningStore {
    pub by_project: HashMap<String, ProjectMemory>,
    pub pending: HashMap<String, PendingOffer>,
    pub global_edits: Vec<EditLesson>,
    pub accepted_verbatim_count: u64,
    pub accepted_edited_count: u64,
    pub ignored_count: u64,
}

#[derive(Debug, Clone, Default)]
pub struct LearningSummary {
    pub project_count: usize,
    pub preferred_count: usize,
    pub edit_lesson_count: usize,
    pub avoided_count: usize,
    pub verbatim_count: u64,
    pub edited_count: u64,
    pub recent_edits: Vec<EditLesson>,
}

pub fn learning_path() -> PathBuf {
    cache_dir().join("learning.json")
}

pub fn load_store_from(path: &Path) -> LearningStore {
    let Ok(bytes) = fs::read(path) else {
        return LearningStore::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn load_store() -> LearningStore {
    load_store_from(&learning_path())
}

fn save_store_to(path: &Path, store: &LearningStore) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let json = serde_json::to_vec_pretty(store).map_err(std::io::Error::other)?;
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn mutate_store<F: FnOnce(&mut LearningStore)>(f: F) {
    let path = learning_path();
    let mut store = load_store_from(&path);
    f(&mut store);
    let _ = save_store_to(&path, &store);
}

fn clip(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    let mut out: String = trimmed.chars().take(max_chars).collect();
    if trimmed.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn push_unique_capped(list: &mut Vec<String>, item: &str, cap: usize) {
    let c = clip(item, MAX_SNIPPET_CHARS);
    if c.len() < 3 {
        return;
    }
    list.retain(|e| !e.eq_ignore_ascii_case(&c));
    list.push(c);
    if list.len() > cap {
        let excess = list.len() - cap;
        list.drain(..excess);
    }
}

fn push_edit_capped(list: &mut Vec<EditLesson>, lesson: EditLesson, cap: usize) {
    list.retain(|e| {
        !(e.suggested.eq_ignore_ascii_case(&lesson.suggested)
            && e.actual.eq_ignore_ascii_case(&lesson.actual))
    });
    list.push(lesson);
    if list.len() > cap {
        let excess = list.len() - cap;
        list.drain(..excess);
    }
}

/// Lightweight zero-dependency language bucket heuristic so Italian and English style
/// examples stay cleanly separated and never fight the active turn's language.
pub fn detect_language(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    if lower.trim().is_empty() {
        return "other";
    }
    let has_it_accent = lower
        .chars()
        .any(|c| matches!(c, 'à' | 'è' | 'é' | 'ì' | 'ò' | 'ù'));
    let mut it_score = if has_it_accent { 2i32 } else { 0 };
    let mut en_score = 0i32;

    const IT_WORDS: &[&str] = &[
        "il", "lo", "la", "le", "gli", "un", "una", "che", "chi", "come", "con", "per", "tra",
        "non", "anche", "ora", "adesso", "subito", "tutto", "tutti", "tutte", "questo", "questa",
        "questi", "queste", "quello", "quella", "perfetto", "ottimo", "allora", "intanto",
        "grazie", "controlla", "apri", "aggiorna", "sistema", "sistemalo", "mostrami", "dimmi",
        "fammi", "fai", "puoi", "voglio", "cosi", "appena", "finito", "ancora", "dopo", "prima",
        "bene", "sono", "della", "delle", "dello", "degli", "nella", "nelle", "nel", "sul",
        "sulla", "su", "di", "da", "al", "del", "dei", "poi", "ma", "se", "e", "mi", "ti", "ci",
        "guarda", "guardo", "controllo", "provo", "metti", "togli", "rifai", "lascia", "usa",
    ];
    // Avoid universal tech loanwords (commit, push, fix, test, update) common inside Italian prompts
    const EN_WORDS: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "have", "has", "not", "now", "all",
        "to", "of", "in", "on", "is", "are", "was", "be", "it", "its", "if", "or", "but", "so",
        "my", "your", "our", "me", "you", "we", "they", "can", "let", "show", "please", "thanks",
        "great", "awesome", "sure", "yes", "make", "add", "remove", "what", "why", "how", "when",
        "where", "after", "before", "also", "just", "should", "could", "would", "into", "about",
        "same", "working", "works", "ready", "still", "next", "checks", "check", "run", "open",
        "clean", "everything", "instead", "without", "again", "then", "here", "there", "more",
    ];

    for tok in lower.split(|c: char| !c.is_alphanumeric()) {
        if tok.is_empty() {
            continue;
        }
        if IT_WORDS.contains(&tok) {
            it_score += 1;
        }
        if EN_WORDS.contains(&tok) {
            en_score += 1;
        }
    }

    if it_score > en_score && it_score >= 1 {
        "it"
    } else if en_score > it_score && en_score >= 1 {
        "en"
    } else {
        "other"
    }
}

pub fn normalize_project_key(
    repo_name: Option<&str>,
    window_title: Option<&str>,
    project_id: &str,
) -> String {
    if let Some(r) = repo_name.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("repo:{}", r.to_lowercase());
    }
    let pid = project_id.trim();
    if !pid.is_empty() && !pid.eq_ignore_ascii_case("outside-of-project") {
        return format!("proj:{}", pid.to_lowercase());
    }
    if let Some(t) = window_title {
        let norm = normalize_title(t);
        if !norm.is_empty() && norm != "antigravity" && norm != "new conversation" {
            let short: String = norm.chars().take(40).collect();
            return format!("chat:{}", short);
        }
    }
    "general".to_string()
}

fn word_set(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 2)
        .map(String::from)
        .collect()
}

pub fn token_jaccard(a: &str, b: &str) -> f64 {
    let sa = word_set(a);
    let sb = word_set(b);
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f64;
    let union = sa.union(&sb).count() as f64;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn normalize_cmp(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| matches!(c, '.' | '!' | ',' | ';'))
        .to_lowercase()
}

impl LearningStore {
    fn prune(&mut self, now: u64) {
        self.pending
            .retain(|_, v| now.saturating_sub(v.updated_at) <= PENDING_TTL_SECS);
        if self.pending.len() > MAX_PENDING_OFFERS {
            let mut ages: Vec<(String, u64)> = self
                .pending
                .iter()
                .map(|(k, v)| (k.clone(), v.updated_at))
                .collect();
            ages.sort_by_key(|(_, ts)| *ts);
            let drop_n = self.pending.len() - MAX_PENDING_OFFERS;
            for (k, _) in ages.into_iter().take(drop_n) {
                self.pending.remove(&k);
            }
        }
        if self.by_project.len() > MAX_PROJECTS {
            let mut ages: Vec<(String, u64)> = self
                .by_project
                .iter()
                .map(|(k, v)| (k.clone(), v.last_used))
                .collect();
            ages.sort_by_key(|(_, ts)| *ts);
            let drop_n = self.by_project.len() - MAX_PROJECTS;
            for (k, _) in ages.into_iter().take(drop_n) {
                self.by_project.remove(&k);
            }
        }
    }

    pub fn observe_reply(
        &mut self,
        conversation_id: &str,
        actual_user_msg: &str,
        current_user_turn_count: usize,
        now: u64,
    ) {
        if conversation_id.is_empty() || actual_user_msg.trim().len() < 3 {
            return;
        }
        let Some(offer) = self.pending.get(conversation_id).cloned() else {
            return;
        };
        if current_user_turn_count <= offer.user_turn_count {
            return;
        }
        self.pending.remove(conversation_id);

        let actual_clean = clip(actual_user_msg, MAX_SNIPPET_CHARS);
        let actual_norm = normalize_cmp(&actual_clean);
        let reply_lang = detect_language(&actual_clean).to_string();
        let proj = self.by_project.entry(offer.project_key).or_default();
        proj.last_used = now;

        if let Some(ref accepted) = offer.accepted_text {
            let acc_norm = normalize_cmp(accepted);
            if acc_norm == actual_norm {
                self.accepted_verbatim_count = self.accepted_verbatim_count.saturating_add(1);
                push_unique_capped(&mut proj.preferred, &actual_clean, MAX_PREFERRED_PER_PROJECT);
            } else if token_jaccard(accepted, &actual_clean) >= 0.30 {
                self.accepted_edited_count = self.accepted_edited_count.saturating_add(1);
                push_unique_capped(&mut proj.preferred, &actual_clean, MAX_PREFERRED_PER_PROJECT);
                let lesson = EditLesson {
                    suggested: clip(accepted, MAX_SNIPPET_CHARS),
                    actual: actual_clean,
                    lang: if reply_lang != "other" {
                        reply_lang
                    } else {
                        offer.lang
                    },
                };
                push_edit_capped(&mut proj.edits, lesson.clone(), MAX_EDITS_PER_PROJECT);
                push_edit_capped(&mut self.global_edits, lesson, MAX_GLOBAL_EDITS);
            } else {
                // User accepted then cleared and wrote a completely different request
                self.ignored_count = self.ignored_count.saturating_add(1);
            }
        } else {
            // Did not press Tab; check if user still typed a near-match naturally
            let natural_hit = offer
                .offered
                .iter()
                .any(|o| token_jaccard(o, &actual_clean) >= 0.70);
            if natural_hit {
                push_unique_capped(&mut proj.preferred, &actual_clean, MAX_PREFERRED_PER_PROJECT);
            } else {
                self.ignored_count = self.ignored_count.saturating_add(1);
            }
        }
        self.prune(now);
    }

    pub fn record_offer_at(
        &mut self,
        conversation_id: &str,
        project_key: &str,
        lang: &str,
        offered: Vec<String>,
        user_turn_count: usize,
        now: u64,
    ) {
        if conversation_id.is_empty() || offered.is_empty() {
            return;
        }
        self.pending.insert(
            conversation_id.to_string(),
            PendingOffer {
                project_key: project_key.to_string(),
                lang: lang.to_string(),
                offered,
                accepted_text: None,
                user_turn_count,
                updated_at: now,
            },
        );
        self.prune(now);
    }

    pub fn mark_accepted_at(&mut self, conversation_id: &str, text: &str, project_key: Option<&str>, now: u64) {
        let cleaned = clip(text, MAX_SNIPPET_CHARS);
        if cleaned.len() < 3 {
            return;
        }
        if let Some(offer) = self.pending.get_mut(conversation_id) {
            offer.accepted_text = Some(cleaned.clone());
            offer.updated_at = now;
            let pkey = offer.project_key.clone();
            let proj = self.by_project.entry(pkey).or_default();
            proj.last_used = now;
            push_unique_capped(&mut proj.preferred, &cleaned, MAX_PREFERRED_PER_PROJECT);
        } else if let Some(pk) = project_key {
            let proj = self.by_project.entry(pk.to_string()).or_default();
            proj.last_used = now;
            push_unique_capped(&mut proj.preferred, &cleaned, MAX_PREFERRED_PER_PROJECT);
        }
        self.prune(now);
    }

    pub fn mark_dismissed_at(
        &mut self,
        conversation_id: &str,
        text: &str,
        project_key: Option<&str>,
        now: u64,
    ) {
        let cleaned = clip(text, MAX_SNIPPET_CHARS);
        if cleaned.len() < 3 {
            return;
        }
        let pk = self
            .pending
            .get(conversation_id)
            .map(|o| o.project_key.clone())
            .or_else(|| project_key.map(String::from))
            .unwrap_or_else(|| "general".to_string());
        let proj = self.by_project.entry(pk).or_default();
        proj.last_used = now;
        push_unique_capped(&mut proj.avoided, &cleaned, MAX_AVOIDED_PER_PROJECT);
        self.prune(now);
    }

    /// Formats a tight, high-signal learning hint block (kept short to protect latency).
    pub fn format_prompt_lines(
        &self,
        project_key: &str,
        lang: &str,
        fallback_recent_accepted: &[String],
        other_active_chats: &[String],
    ) -> String {
        let mut out = String::new();

        let lang_matches = |sample: &str| -> bool {
            if lang == "other" {
                return true;
            }
            let d = detect_language(sample);
            d == lang || d == "other"
        };

        let mut anchors: Vec<String> = Vec::new();
        if let Some(proj) = self.by_project.get(project_key) {
            for item in proj.preferred.iter().rev() {
                if lang_matches(item) && !anchors.iter().any(|a| a.eq_ignore_ascii_case(item)) {
                    anchors.push(item.clone());
                    if anchors.len() >= 3 {
                        break;
                    }
                }
            }
        }
        if anchors.len() < 3 {
            for item in fallback_recent_accepted.iter().rev() {
                if lang_matches(item) && !anchors.iter().any(|a| a.eq_ignore_ascii_case(item)) {
                    anchors.push(item.clone());
                    if anchors.len() >= 3 {
                        break;
                    }
                }
            }
        }
        if !anchors.is_empty() {
            let joined = anchors
                .iter()
                .map(|s| format!("{:?}", s))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "- Style reference (past prompts this user liked for this project/language; match brevity and directness ONLY, never copy unrelated topics or override the language rule): [{}]\n",
                joined
            ));
        }

        // Accepted-then-edited lessons teach exact user refinements (highest precision signal)
        let mut edits: Vec<&EditLesson> = Vec::new();
        if let Some(proj) = self.by_project.get(project_key) {
            for e in proj.edits.iter().rev() {
                if lang == "other" || e.lang == lang || e.lang == "other" {
                    edits.push(e);
                    if edits.len() >= 2 {
                        break;
                    }
                }
            }
        }
        if edits.len() < 2 {
            for e in self.global_edits.iter().rev() {
                if (lang == "other" || e.lang == lang || e.lang == "other")
                    && !edits.iter().any(|x| x.actual == e.actual)
                {
                    edits.push(e);
                    if edits.len() >= 2 {
                        break;
                    }
                }
            }
        }
        if !edits.is_empty() {
            let pairs = edits
                .iter()
                .map(|e| format!("{:?} -> {:?}", e.suggested, e.actual))
                .collect::<Vec<_>>()
                .join("; ");
            out.push_str(&format!(
                "- Past user edits (how this user tightened accepted suggestions): {}\n",
                pairs
            ));
        }

        if let Some(proj) = self.by_project.get(project_key) {
            let avoided: Vec<String> = proj
                .avoided
                .iter()
                .rev()
                .take(2)
                .map(|s| format!("{:?}", s))
                .collect();
            if !avoided.is_empty() {
                out.push_str(&format!(
                    "- Dismissed phrasings to avoid repeating in this project: [{}]\n",
                    avoided.join(", ")
                ));
            }
        }

        if !other_active_chats.is_empty() {
            let titles = other_active_chats
                .iter()
                .take(3)
                .map(|s| format!("{:?}", s))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "- Other active chats (background hint ONLY if the current turn explicitly references another project; never inject unrelated topics): [{}]\n",
                titles
            ));
        }

        out
    }
}

pub fn observe_user_reply(conversation_id: &str, actual_user_msg: &str, user_turn_count: usize) {
    mutate_store(|st| {
        st.observe_reply(conversation_id, actual_user_msg, user_turn_count, now_secs());
    });
}

pub fn record_offer(
    conversation_id: &str,
    project_key: &str,
    lang: &str,
    offered: Vec<String>,
    user_turn_count: usize,
) {
    mutate_store(|st| {
        st.record_offer_at(
            conversation_id,
            project_key,
            lang,
            offered,
            user_turn_count,
            now_secs(),
        );
    });
}

pub fn record_accepted_offer(conversation_id: &str, text: &str, project_key: Option<&str>) {
    mutate_store(|st| {
        st.mark_accepted_at(conversation_id, text, project_key, now_secs());
    });
}

pub fn record_dismissed_offer(conversation_id: &str, text: &str, project_key: Option<&str>) {
    mutate_store(|st| {
        st.mark_dismissed_at(conversation_id, text, project_key, now_secs());
    });
}

pub fn build_prompt_context(
    project_key: &str,
    lang: &str,
    fallback_recent_accepted: &[String],
    other_active_chats: &[String],
) -> String {
    load_store().format_prompt_lines(project_key, lang, fallback_recent_accepted, other_active_chats)
}

pub fn summary_snapshot() -> LearningSummary {
    let st = load_store();
    let preferred_count: usize = st.by_project.values().map(|p| p.preferred.len()).sum();
    let avoided_count: usize = st.by_project.values().map(|p| p.avoided.len()).sum();
    let mut recent_edits = st.global_edits.clone();
    recent_edits.reverse();
    recent_edits.truncate(4);
    LearningSummary {
        project_count: st.by_project.len(),
        preferred_count,
        edit_lesson_count: st.global_edits.len(),
        avoided_count,
        verbatim_count: st.accepted_verbatim_count,
        edited_count: st.accepted_edited_count,
        recent_edits,
    }
}

pub fn reset_learning() -> std::io::Result<()> {
    let path = learning_path();
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_italian_and_english_cleanly() {
        assert_eq!(detect_language("Perfetto, aggiorna l'app via Homebrew così la provo"), "it");
        assert_eq!(detect_language("Fai commit, tag v0.5.0 e push su main"), "it");
        assert_eq!(detect_language("Run cargo test and push the release to GitHub"), "en");
        assert_eq!(detect_language("ok"), "other");
    }

    #[test]
    fn learns_from_verbatim_edited_and_dismissed_feedback() {
        let mut st = LearningStore::default();
        st.record_offer_at(
            "conv-1",
            "repo:agy-ghost-prompt",
            "it",
            vec!["Perfetto, fai commit e push su main".into()],
            4,
            1000,
        );
        st.mark_accepted_at(
            "conv-1",
            "Perfetto, fai commit e push su main",
            Some("repo:agy-ghost-prompt"),
            1005,
        );
        // User tightened the accepted prompt before sending turn 5
        st.observe_reply("conv-1", "Fai commit, tag v0.5.0 e push su main", 5, 1020);

        assert_eq!(st.accepted_edited_count, 1);
        assert_eq!(st.global_edits.len(), 1);
        assert_eq!(
            st.global_edits[0].actual,
            "Fai commit, tag v0.5.0 e push su main"
        );

        // Next turn accepted verbatim
        st.record_offer_at(
            "conv-1",
            "repo:agy-ghost-prompt",
            "it",
            vec!["Aggiorna anche Homebrew adesso".into()],
            5,
            1030,
        );
        st.mark_accepted_at("conv-1", "Aggiorna anche Homebrew adesso", None, 1032);
        st.observe_reply("conv-1", "Aggiorna anche Homebrew adesso.", 6, 1040);
        assert_eq!(st.accepted_verbatim_count, 1);

        // Dismissed phrasing recorded per project
        st.mark_dismissed_at(
            "conv-1",
            "Vuoi controllare i log completi?",
            Some("repo:agy-ghost-prompt"),
            1050,
        );

        let lines = st.format_prompt_lines(
            "repo:agy-ghost-prompt",
            "it",
            &["Run clippy checks now".into()], // English fallback must be filtered out for Italian!
            &["DesktopApp".into(), "Backend".into()],
        );
        assert!(lines.contains("Aggiorna anche Homebrew adesso"));
        assert!(lines.contains("tag v0.5.0"));
        assert!(lines.contains("Vuoi controllare i log completi?"));
        assert!(lines.contains("\"DesktopApp\""));
        assert!(!lines.contains("Run clippy checks now"));
    }

    #[test]
    fn normalizes_project_keys_with_repo_priority() {
        assert_eq!(
            normalize_project_key(Some("Agy-Ghost-Prompt"), Some("Ghost prompt"), ""),
            "repo:agy-ghost-prompt"
        );
        assert_eq!(
            normalize_project_key(None, Some("Slide Deck - Outside of Project"), ""),
            "chat:slide deck"
        );
    }
}
