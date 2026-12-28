use super::Rect;
use crate::state::{normalize_title, titles_match, titles_match_window};

pub(super) fn is_antigravity_shell_url(url: &str) -> bool {
    let u = url.trim();
    if u.len() < "http://localhost:".len() {
        return false;
    }
    let lower = u.to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1:") || lower.starts_with("http://localhost:")
}

fn url_path(url: &str) -> Option<&str> {
    let u = url.trim();
    let without_query = u.split(['?', '#']).next().unwrap_or(u);
    let after_scheme = without_query.split("://").nth(1)?;
    match after_scheme.find('/') {
        Some(idx) => Some(&after_scheme[idx..]),
        None => Some("/"),
    }
}

pub(super) fn extract_conversation_id_from_url(url: &str) -> Option<String> {
    if !is_antigravity_shell_url(url) {
        return None;
    }
    let path = url_path(url)?;
    let rest = path.strip_prefix("/c/")?;
    let id = rest.trim_end_matches('/');
    if id.len() >= 8
        && !id.contains('/')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some(id.to_string())
    } else {
        None
    }
}

pub(super) fn is_new_conversation_url(url: &str) -> bool {
    if !is_antigravity_shell_url(url) {
        return false;
    }
    matches!(url_path(url), Some("") | Some("/"))
}

pub(super) fn is_antigravity_web_area(url: Option<&str>, title: &str) -> bool {
    if let Some(u) = url {
        let trimmed = u.trim();
        if !trimmed.is_empty() {
            return is_antigravity_shell_url(trimmed);
        }
    }
    is_antigravity_web_area_title(title)
}

pub(super) fn is_antigravity_web_area_title(title: &str) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return false;
    }
    t.eq_ignore_ascii_case("antigravity")
        || t.to_ascii_lowercase().ends_with(" - antigravity")
}

pub(super) fn is_composer_description(desc: &str) -> bool {
    let d = desc.trim().to_lowercase();
    matches!(
        d.as_str(),
        "message input"
            | "input del messaggio"
            | "campo messaggio"
            | "saisie de message"
            | "nachrichteneingabe"
            | "entrada de mensaje"
            | "entrada de mensagem"
            | "メッセージ入力"
            | "消息输入"
            | "메시지 입력"
            | "chat input"
            | "prompt input"
    )
}

pub(super) fn is_composer_dom_classes(classes: &[String]) -> bool {
    let has_cursor_text = classes.iter().any(|c| c.trim() == "cursor-text");
    let has_lexical_marker = classes.iter().any(|c| {
        let t = c.trim();
        t.contains("unicode-bidi:plaintext") || t.contains("max-h-[300px]")
    });
    has_cursor_text && has_lexical_marker
}


pub(super) fn is_sidebar_landmark(desc: &str) -> bool {
    let d = desc.trim().to_lowercase();
    matches!(
        d.as_str(),
        "sidebar"
            | "barra laterale"
            | "barre latérale"
            | "seitenleiste"
            | "barra lateral"
            | "サイドバー"
            | "侧边栏"
            | "사이드바"
    )
}

pub(super) fn is_toggle_sidebar_button(desc: &str) -> bool {
    let d = desc.trim().to_lowercase();
    matches!(
        d.as_str(),
        "toggle sidebar"
            | "show sidebar"
            | "open sidebar"
            | "attiva/disattiva barra laterale"
            | "mostra barra laterale"
            | "apri barra laterale"
            | "afficher/masquer la barre latérale"
            | "seitenleiste umschalten"
            | "alternar barra lateral"
    )
}

pub(super) fn is_cancel_generation_button_match(dom_classes: &[String], desc: &str) -> bool {
    if dom_classes.iter().any(|c| c.trim() == "agy-stop-button") {
        return true;
    }
    is_cancel_generation_button(desc)
}

pub(super) fn is_cancel_generation_button(desc: &str) -> bool {
    let trimmed = desc.trim();
    if trimmed.is_empty() {
        return false;
    }
    let low = trimmed.to_lowercase();
    if low.contains("fino a questo punto") || low.contains("undo") || low.contains("revert") {
        return false;
    }
    trimmed.contains("(⌃C)")
        || trimmed.contains("(^C)")
        || low == "cancel"
        || low.starts_with("cancel (")
        || low == "annulla"
        || low.starts_with("annulla (")
        || low == "annuler"
        || low.starts_with("annuler (")
        || low == "abbrechen"
        || low.starts_with("abbrechen (")
        || low == "cancelar"
        || low.starts_with("cancelar (")
        || low == "stop generating"
        || low == "interrompi"
        || low.starts_with("interrompi (")
        || low.starts_with("キャンセル")
        || low.starts_with("取消")
        || low.starts_with("취소")
}

pub(super) fn is_ignored_sidebar_button(label: &str) -> bool {
    let l = label.trim().to_lowercase();
    l.is_empty()
        || l == "archive conversation"
        || l.starts_with("archive ")
        || l.starts_with("delete ")
        || l.starts_with("unpin ")
        || l.starts_with("pin ")
        || l == "new conversation"
        || l == "toggle sidebar"
        || l == "archivia conversazione"
        || l.starts_with("archivia ")
        || l.starts_with("elimina ")
        || l.starts_with("rimuovi ")
        || l.starts_with("fissa ")
        || l.starts_with("stacca ")
        || l == "nuova conversazione"
        || l == "attiva/disattiva barra laterale"
        || l == "comprimi plugin"
        || l == "automazioni"
        || l == "fissati"
        || l == "inattivo"
        || l == "impostazioni"
        || l == "plugin"
}

pub(super) fn is_non_sidebar_landmark(desc: &str) -> bool {
    let d = desc.trim().to_lowercase();
    matches!(
        d.as_str(),
        "breadcrumb"
            | "conversation turns"
            | "turni della conversazione"
            | "tours de conversation"
            | "gesprächsrunden"
            | "turnos de la conversación"
            | "turnos da conversa"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SidebarNavMatch {
    Preferred,
    Fallback,
    Ignore,
}

pub(super) fn classify_sidebar_nav(dom_classes: &[String], desc: &str, rect: Option<Rect>) -> SidebarNavMatch {
    if dom_classes.iter().any(|c| c.trim() == "bg-sidebar") {
        return SidebarNavMatch::Preferred;
    }
    if dom_classes.iter().any(|c| {
        let t = c.trim();
        t == "group/rail" || t == "pointer-events-none"
    }) {
        return SidebarNavMatch::Ignore;
    }
    if is_sidebar_landmark(desc) {
        return SidebarNavMatch::Preferred;
    }
    if is_non_sidebar_landmark(desc) {
        return SidebarNavMatch::Ignore;
    }
    if rect.is_some_and(|r| r.w < 120.0 || r.h < 120.0) {
        return SidebarNavMatch::Ignore;
    }
    SidebarNavMatch::Fallback
}

pub(super) fn is_top_left_sidebar_toggle_candidate(
    dom_classes: &[String],
    btn_rect: Rect,
    win_rect: Rect,
) -> bool {
    let has_icon_lg = dom_classes.iter().any(|c| c.trim() == "agy-button-icon-lg");
    if !has_icon_lg {
        return false;
    }
    btn_rect.w >= 16.0
        && btn_rect.w <= 44.0
        && btn_rect.h >= 16.0
        && btn_rect.h <= 44.0
        && btn_rect.y >= win_rect.y
        && btn_rect.y <= win_rect.y + 64.0
        && btn_rect.x >= win_rect.x + 60.0
        && btn_rect.x <= win_rect.x + 150.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SidebarLinkMatch {
    ExactConversationId,
    TitleMatch,
    Skip,
}

pub(super) fn classify_sidebar_candidate(
    role: &str,
    url: Option<&str>,
    dom_classes: &[String],
    candidate_label: &str,
    target_conv_id: Option<&str>,
    target_norm: &str,
) -> SidebarLinkMatch {
    if role != "AXLink" && role != "AXButton" {
        return SidebarLinkMatch::Skip;
    }
    if role == "AXLink" {
        if let Some(u) = url {
            if let Some(cid) = extract_conversation_id_from_url(u) {
                if target_conv_id.is_some_and(|t| !t.is_empty() && t == cid) {
                    return SidebarLinkMatch::ExactConversationId;
                }
            } else if is_antigravity_shell_url(u) {
                return SidebarLinkMatch::Skip;
            }
        }
    }
    if role == "AXButton"
        && dom_classes.iter().any(|c| {
            matches!(
                c.trim(),
                "agy-button-icon" | "agy-button-icon-sm" | "agy-button-icon-lg"
            )
        })
    {
        return SidebarLinkMatch::Skip;
    }
    if !target_norm.is_empty()
        && !is_ignored_sidebar_button(candidate_label)
        && sidebar_title_matches(candidate_label, target_norm)
    {
        return SidebarLinkMatch::TitleMatch;
    }
    SidebarLinkMatch::Skip
}

pub(super) fn sidebar_title_matches(candidate_raw: &str, target_norm: &str) -> bool {
    let cand_norm = normalize_title(candidate_raw);
    if cand_norm.is_empty() || target_norm.is_empty() {
        return false;
    }
    titles_match(&cand_norm, target_norm) || titles_match_window(target_norm, candidate_raw)
}


pub(super) fn has_hidden_dom_class(dom_classes: &[String]) -> bool {
    dom_classes.iter().any(|c| {
        let low = c.trim().to_ascii_lowercase();
        matches!(low.as_str(), "sr-only" | "visually-hidden" | "hidden")
    })
}

pub(super) fn rect_overlaps_composer(sibling: Rect, composer: Rect) -> bool {
    if sibling.w < 20.0 || sibling.h < 12.0 {
        return false;
    }
    let left = sibling.x.max(composer.x);
    let top = sibling.y.max(composer.y);
    let right = (sibling.x + sibling.w).min(composer.x + composer.w);
    let bottom = (sibling.y + sibling.h).min(composer.y + composer.h);
    let overlap_w = (right - left).max(0.0);
    let overlap_h = (bottom - top).max(0.0);
    let overlap_area = overlap_w * overlap_h;
    overlap_area >= 0.5 * sibling.w * sibling.h
}

pub(super) fn is_placeholder_sibling_match(
    dom_classes: &[String],
    sibling_rect: Option<Rect>,
    composer_rect: Option<Rect>,
    text: &str,
) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || has_hidden_dom_class(dom_classes) {
        return false;
    }
    let lower = trimmed.to_lowercase();
    if lower.starts_with("conversation:")
        || lower.starts_with("conversazione:")
        || lower.starts_with("unterhaltung:")
        || lower.starts_with("conversación:")
        || lower.starts_with("conversa:")
    {
        return false;
    }
    let Some(sib_r) = sibling_rect else {
        return false;
    };
    if sib_r.w < 20.0 || sib_r.h < 12.0 {
        return false;
    }
    if let Some(comp_r) = composer_rect {
        if !rect_overlaps_composer(sib_r, comp_r) {
            return false;
        }
    }
    let known_placeholder_text = lower.contains("ask anything")
        || lower.contains("@ to mention")
        || lower.contains("/ for actions")
        || lower.contains("send a message")
        || lower.contains("type a message")
        || lower.contains("follow up")
        || lower.contains("chiedi qualsiasi cosa")
        || lower.contains("@ per menzionare")
        || lower.contains("/ per le azioni")
        || lower.contains("invia un messaggio")
        || lower.contains("scrivi un messaggio");
    let has_pointer_events_none = dom_classes
        .iter()
        .any(|c| c.trim().eq_ignore_ascii_case("pointer-events-none"));
    let has_absolute = dom_classes
        .iter()
        .any(|c| c.trim().eq_ignore_ascii_case("absolute"));
    known_placeholder_text || (has_pointer_events_none && has_absolute)
}


pub(super) fn is_text_blank(s: &str) -> bool {
    s.chars().all(|c| {
        c.is_whitespace()
            || matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}')
    })
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn treats_whitespace_and_zero_width_chars_as_blank() {
        assert!(is_text_blank(""));
        assert!(is_text_blank("  \n\t\u{00A0}\u{200B}\u{200C}\u{200D}\u{2060}\u{FEFF}"));
        assert!(!is_text_blank("a"));
        assert!(!is_text_blank("\u{200B}x"));
    }

    #[test]
    fn identifies_antigravity_shell_web_area_and_skips_embedded_sites() {
        assert!(is_antigravity_web_area_title("Antigravity"));
        assert!(is_antigravity_web_area_title(
            "billing-api: Stripe webhook retry - Outside of Project - Antigravity"
        ));
        assert!(!is_antigravity_web_area_title(""));
        assert!(!is_antigravity_web_area_title("Example Docs | Getting Started"));
        assert!(!is_antigravity_web_area_title("Antigravity Guide - Chrome"));
    }

    #[test]
    fn ignores_sidebar_action_buttons_and_non_sidebar_landmarks() {
        assert!(is_ignored_sidebar_button("Archive conversation"));
        assert!(is_ignored_sidebar_button("New Conversation"));
        assert!(is_ignored_sidebar_button("Toggle Sidebar"));
        assert!(!is_ignored_sidebar_button("billing-api: Stripe webhook retry"));
        assert!(is_non_sidebar_landmark("Breadcrumb"));
        assert!(is_non_sidebar_landmark("Conversation turns"));
        assert!(!is_non_sidebar_landmark("Sidebar"));
    }

    #[test]
    fn matches_exact_and_truncated_sidebar_titles() {
        let target = normalize_title("docs-portal: Quickstart rewrite and sidebar refactor");
        assert!(sidebar_title_matches(
            "docs-portal: Quickstart rewrite and sidebar refactor",
            &target
        ));
        assert!(sidebar_title_matches("docs-portal: Quickstart...", &target));
        assert!(!sidebar_title_matches("Explore", &target));
    }

    #[test]
    fn rejects_sr_only_conversation_label_as_placeholder() {
        let comp = Rect {
            x: 646.0,
            y: 1010.0,
            w: 758.0,
            h: 40.0,
        };
        let sr_classes = vec!["sr-only".to_string(), "select-none".to_string()];
        let sr_rect = Some(Rect {
            x: 645.0,
            y: 1049.0,
            w: 1.0,
            h: 1.0,
        });
        assert!(!is_placeholder_sibling_match(
            &sr_classes,
            sr_rect,
            Some(comp),
            "Conversation: billing-api: Stripe webhook retry"
        ));
        assert!(!is_placeholder_sibling_match(
            &sr_classes,
            None,
            Some(comp),
            "Conversation: billing-api: Stripe webhook retry"
        ));
        let visible_overlap = Some(Rect {
            x: 654.0,
            y: 1018.0,
            w: 742.0,
            h: 24.0,
        });
        assert!(!is_placeholder_sibling_match(
            &[],
            visible_overlap,
            Some(comp),
            "Conversation: billing-api: Stripe webhook retry"
        ));
    }

    #[test]
    fn accepts_visible_composer_placeholders_and_rejects_unrelated_groups() {
        let comp = Rect {
            x: 646.0,
            y: 1010.0,
            w: 758.0,
            h: 40.0,
        };
        let ph_rect = Some(Rect {
            x: 654.0,
            y: 1018.0,
            w: 742.0,
            h: 24.0,
        });
        let overlay_classes = vec![
            "pointer-events-none".to_string(),
            "absolute".to_string(),
            "left-2".to_string(),
        ];
        assert!(is_placeholder_sibling_match(
            &overlay_classes,
            ph_rect,
            Some(comp),
            "Ask anything, @ to mention, / for actions"
        ));
        assert!(is_placeholder_sibling_match(
            &overlay_classes,
            ph_rect,
            Some(comp),
            "Chiedi qualsiasi cosa..."
        ));
        assert!(is_placeholder_sibling_match(
            &[],
            ph_rect,
            Some(comp),
            "Ask anything"
        ));
        let outside_rect = Some(Rect {
            x: 646.0,
            y: 960.0,
            w: 300.0,
            h: 28.0,
        });
        assert!(!is_placeholder_sibling_match(
            &overlay_classes,
            outside_rect,
            Some(comp),
            "Ask anything, @ to mention, / for actions"
        ));
        assert!(!is_placeholder_sibling_match(
            &["flex".to_string()],
            ph_rect,
            Some(comp),
            "1/3 ready"
        ));
    }

    #[test]
    fn matches_localized_italian_and_language_agnostic_ax_labels() {
        assert!(is_composer_description("Message input"));
        assert!(is_composer_description("Input del messaggio"));
        assert!(!is_composer_description("Search conversations"));

        let lexical_classes = vec![
            "max-h-[300px]".to_string(),
            "cursor-text".to_string(),
            "[&_p]:[unicode-bidi:plaintext]".to_string(),
        ];
        assert!(is_composer_dom_classes(&lexical_classes));
        assert!(!is_composer_dom_classes(&["cursor-text".to_string(), "p-2".to_string()]));

        assert!(is_cancel_generation_button("Cancel (⌃C)"));
        assert!(is_cancel_generation_button("Annulla (⌃C)"));
        assert!(is_cancel_generation_button("Stop (⌃C)"));
        assert!(!is_cancel_generation_button("Annulla fino a questo punto"));
        assert!(!is_cancel_generation_button("Undo change"));

        assert!(is_sidebar_landmark("Sidebar"));
        assert!(is_sidebar_landmark("Barra laterale"));
        assert!(is_non_sidebar_landmark("Turni della conversazione"));
        assert!(is_toggle_sidebar_button("Attiva/disattiva barra laterale"));
        assert!(is_ignored_sidebar_button("Archivia conversazione"));
        assert!(is_ignored_sidebar_button("Nuova conversazione"));

        let comp = Rect {
            x: 646.0,
            y: 1010.0,
            w: 758.0,
            h: 40.0,
        };
        let ph_rect = Some(Rect {
            x: 654.0,
            y: 1018.0,
            w: 742.0,
            h: 24.0,
        });
        assert!(!is_placeholder_sibling_match(
            &["sr-only".to_string()],
            ph_rect,
            Some(comp),
            "Conversazione: Sample Chat"
        ));
        assert!(!is_placeholder_sibling_match(
            &[],
            ph_rect,
            Some(comp),
            "Conversazione: Sample Chat"
        ));
        assert!(is_placeholder_sibling_match(
            &[],
            ph_rect,
            Some(comp),
            "Chiedi qualsiasi cosa, @ per menzionare, / per le azioni"
        ));
    }

    #[test]
    fn extracts_conversation_id_and_detects_new_chat_from_ax_url() {
        assert_eq!(
            extract_conversation_id_from_url(
                "http://127.0.0.1:55408/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71?project=outside-of-project"
            )
            .as_deref(),
            Some("8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71")
        );
        assert_eq!(
            extract_conversation_id_from_url("http://localhost:41234/c/abcdef12-3456-7890/")
                .as_deref(),
            Some("abcdef12-3456-7890")
        );
        assert!(!is_new_conversation_url(
            "http://127.0.0.1:55408/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71?project=outside-of-project"
        ));

        assert_eq!(extract_conversation_id_from_url("http://127.0.0.1:55408/"), None);
        assert!(is_new_conversation_url("http://127.0.0.1:55408/"));
        assert!(is_new_conversation_url("http://127.0.0.1:55408/?project=foo"));
        assert!(is_new_conversation_url("http://localhost:55408/#top"));

        for url in [
            "http://127.0.0.1:55408/customizations",
            "http://127.0.0.1:55408/view/plugin-panel",
            "data:text/html,%3C!doctype%20html%3E",
            "https://example.com/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71",
            "http://127.0.0.1:55408/c/short",
        ] {
            assert_eq!(extract_conversation_id_from_url(url), None, "url={}", url);
            assert!(!is_new_conversation_url(url), "url={}", url);
        }
    }

    #[test]
    fn detects_antigravity_web_area_by_url_regardless_of_title() {
        assert!(is_antigravity_web_area(
            Some("http://127.0.0.1:55408/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71"),
            "日本語タイトル"
        ));
        assert!(!is_antigravity_web_area(
            Some("data:text/html,%3Chtml%3E"),
            "Antigravity"
        ));
        assert!(!is_antigravity_web_area(
            Some("https://example.com/docs"),
            "Docs - Antigravity"
        ));
        assert!(is_antigravity_web_area(None, "Sample Chat - Antigravity"));
        assert!(!is_antigravity_web_area(None, "Random Web Page"));
    }

    #[test]
    fn detects_stop_button_by_dom_class_in_any_language() {
        let stop_cls = vec!["agy-stop-button".to_string(), "flex".to_string()];
        assert!(is_cancel_generation_button_match(&stop_cls, "停止"));
        assert!(is_cancel_generation_button_match(&stop_cls, "Zatrzymaj"));
        assert!(is_cancel_generation_button_match(&stop_cls, "إيقاف"));
        assert!(is_cancel_generation_button_match(&stop_cls, ""));

        let undo_cls = vec!["text-muted-foreground".to_string(), "p-1".to_string()];
        assert!(!is_cancel_generation_button_match(&undo_cls, "元に戻す"));
        assert!(!is_cancel_generation_button_match(&undo_cls, "Cofnij do tego miejsca"));
        assert!(!is_cancel_generation_button_match(&undo_cls, "Revert changes"));
    }

    #[test]
    fn classifies_sidebar_nav_by_dom_class_and_geometry_in_any_language() {
        let sidebar_cls = vec!["h-full".to_string(), "flex".to_string(), "bg-sidebar".to_string()];
        let full_rect = Some(Rect { x: 0.0, y: 39.0, w: 256.0, h: 1072.0 });
        assert_eq!(
            classify_sidebar_nav(&sidebar_cls, "サイドバー", full_rect),
            SidebarNavMatch::Preferred
        );
        assert_eq!(
            classify_sidebar_nav(&sidebar_cls, "Pasek boczny", full_rect),
            SidebarNavMatch::Preferred
        );
        assert_eq!(
            classify_sidebar_nav(&sidebar_cls, "الشريط الجانبي", full_rect),
            SidebarNavMatch::Preferred
        );

        let rail_cls = vec!["group/rail".to_string(), "pointer-events-none".to_string()];
        assert_eq!(
            classify_sidebar_nav(&rail_cls, "会話ターン", full_rect),
            SidebarNavMatch::Ignore
        );

        let narrow_rect = Some(Rect { x: 257.0, y: 79.0, w: 28.0, h: 1024.0 });
        let short_rect = Some(Rect { x: 265.0, y: 45.0, w: 233.0, h: 28.0 });
        assert_eq!(
            classify_sidebar_nav(&[], "未知のナビ", narrow_rect),
            SidebarNavMatch::Ignore
        );
        assert_eq!(
            classify_sidebar_nav(&[], "Şerit", short_rect),
            SidebarNavMatch::Ignore
        );
        assert_eq!(
            classify_sidebar_nav(&[], "未知のナビ", full_rect),
            SidebarNavMatch::Fallback
        );
    }

    #[test]
    fn classifies_sidebar_links_by_url_and_icon_class_in_any_language() {
        let target_id = "8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71";
        let target_norm = normalize_title("original title");
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/c/8bff2e5f-b3b0-4d9a-bbb7-c7aaf5bc9b71"),
                &[],
                "名前を変更したチャット",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::ExactConversationId
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/"),
                &[],
                "新しい会話",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/customizations"),
                &[],
                "プラグイン",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/view/panel"),
                &[],
                "original title",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXButton",
                None,
                &["agy-button".to_string(), "agy-button-icon".to_string()],
                "アーカイブ",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXButton",
                None,
                &["agy-button-icon-sm".to_string()],
                "Archiwizuj",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::Skip
        );
        assert_eq!(
            classify_sidebar_candidate(
                "AXLink",
                Some("http://127.0.0.1:55408/c/other-uuid-1234"),
                &[],
                "original title",
                Some(target_id),
                &target_norm
            ),
            SidebarLinkMatch::TitleMatch
        );
    }

    #[test]
    fn finds_top_left_toggle_sidebar_button_by_geometry_in_any_language() {
        let win = Rect { x: 0.0, y: 0.0, w: 1800.0, h: 1100.0 };
        let cls = vec!["agy-button".to_string(), "agy-button-icon-lg".to_string()];
        let toggle = Rect { x: 88.0, y: 45.0, w: 28.0, h: 28.0 };
        let back = Rect { x: 120.0, y: 45.0, w: 28.0, h: 28.0 };
        let forward = Rect { x: 152.0, y: 45.0, w: 28.0, h: 28.0 };
        let side_panel = Rect { x: 1764.0, y: 45.0, w: 28.0, h: 28.0 };
        let body_btn = Rect { x: 88.0, y: 200.0, w: 28.0, h: 28.0 };

        assert!(is_top_left_sidebar_toggle_candidate(&cls, toggle, win));
        assert!(is_top_left_sidebar_toggle_candidate(&cls, back, win));
        assert!(toggle.x < back.x);
        assert!(!is_top_left_sidebar_toggle_candidate(&cls, forward, win));
        assert!(!is_top_left_sidebar_toggle_candidate(&cls, side_panel, win));
        assert!(!is_top_left_sidebar_toggle_candidate(&cls, body_btn, win));
        assert!(!is_top_left_sidebar_toggle_candidate(&["agy-button-icon".to_string()], toggle, win));
    }
}
