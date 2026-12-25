mod ax;
mod config;
mod dock;
mod hook;
mod install;
mod learning;
mod overlay;
mod prefs;
mod state;
mod stats;
mod update;
mod worker;
mod workspace;

use std::env;

fn print_usage() {
    eprintln!(
        "agy-ghost-prompt v{}\n\
         Usage: agy-ghost-prompt <command>\n\
         Commands:\n\
         \x20 install                                Build app bundle, register hooks, and load LaunchAgent\n\
         \x20 uninstall                              Unload LaunchAgent, remove hooks and app bundle\n\
         \x20 update [--check]                       Check for and install the latest GitHub release\n\
         \x20 prefs                                  Open the native Preferences & Stats window\n\
         \x20 dock                                   Open the Multi-Chat Ghost Dock palette (Option+Shift+G)\n\
         \x20 stats [--reset]                        Show (or reset) local stats & self-learning memory\n\
         \x20 hook                                   Antigravity Stop hook entrypoint (reads stdin JSON)\n\
         \x20 clear                                  Antigravity PreInvocation hook entrypoint\n\
         \x20 generate --conversation-id ID --transcript PATH\n\
         \x20 daemon                                 Run macOS ghost-text overlay & Tab interceptor\n\
         \x20 status                                 Inspect Accessibility, Antigravity composer, and state\n\
         \x20 set-test <text>                        Set a test suggestion for the active Antigravity window\n\
         \x20 --version                              Print version",
        env!("CARGO_PKG_VERSION")
    );
}

fn run_status() {
    let cfg = config::load_config();
    println!("Version: v{}", env!("CARGO_PKG_VERSION"));
    println!("AXIsProcessTrusted: {}", ax::is_trusted());
    println!("Config file: {}", config::config_path().display());
    println!(
        "Config: model={} theme={} accept_key={} accept_and_send={} inline={} picker={} action_chip={} dock={} workspace={} learn={} menubar={} auto_update={} paused={} max_chars={} disabled_projects={:?}",
        cfg.model,
        cfg.theme,
        cfg.accept_key,
        cfg.accept_and_send,
        cfg.inline_completion,
        cfg.stacked_picker,
        cfg.direct_action_chip,
        cfg.ghost_dock,
        cfg.workspace_context,
        cfg.personalize_style,
        cfg.show_menubar,
        cfg.auto_check_updates,
        cfg.paused,
        cfg.max_chars,
        cfg.disabled_projects
    );
    let st = state::load_state();
    println!("State file: {}", state::state_path().display());
    if let Some(pid) = ax::any_antigravity_pid() {
        println!("Antigravity PID: {}", pid);
        ax::enable_manual_accessibility(pid);
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Some(c) = ax::inspect_composer(pid) {
            println!(
                "Composer: title={:?} conv={:?} new_chat={} rect=({:.1},{:.1},{:.1},{:.1}) empty={} caret_end={} text_end_x={:?} focused={} running={}",
                c.window_title,
                c.conversation_id,
                c.is_new_conversation,
                c.rect.x,
                c.rect.y,
                c.rect.w,
                c.rect.h,
                c.is_empty,
                c.caret_at_end,
                c.text_end_x,
                c.is_focused,
                c.is_agent_running
            );
            if let Some(entry) = state::pick_suggestion_for_window(
                &st,
                &c.window_title,
                c.conversation_id.as_deref(),
                c.is_new_conversation,
            ) {
                let via = if c.conversation_id.is_some()
                    && c.conversation_id.as_deref() == Some(entry.conversation_id.as_str())
                {
                    "by AXURL conversation_id"
                } else {
                    "by title"
                };
                println!(
                    "Matched suggestion ({}): {:?} (conv={})",
                    via, entry.text, entry.conversation_id
                );
            } else if c.conversation_id.is_none() {
                if let Ok(Some(cid)) =
                    hook::resolve_conversation_id_for_window_title(&c.window_title)
                {
                    if let Some(entry) = state::pick_suggestion_by_conversation_id(&st, &cid) {
                        println!(
                            "Matched suggestion (by renamed conversation_id): {:?} (conv={}, saved_title={:?})",
                            entry.text, entry.conversation_id, entry.window_title
                        );
                    } else {
                        println!("Matched suggestion: none (conv={})", cid);
                    }
                } else {
                    println!("Matched suggestion: none");
                }
            } else {
                println!("Matched suggestion: none");
            }
        } else {
            println!("Composer: not found");
        }
    } else {
        println!("Antigravity: not running");
    }
    println!("Saved suggestions by_title: {}", st.by_title.len());
    if let Some(latest) = st.latest {
        println!(
            "Latest: {:?} (title={:?}, age={}s)",
            latest.text,
            latest.window_title,
            state::now_secs().saturating_sub(latest.updated_at)
        );
    }
    if let Some((tag, url)) = update::cached_available_update() {
        println!(
            "Update available: {} ({}) — run `agy-ghost-prompt update`",
            tag, url
        );
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        // When launched as a macOS .app bundle without CLI arguments, run the daemon directly
        if args
            .first()
            .map(|p| p.contains(".app/Contents/MacOS/"))
            .unwrap_or(false)
        {
            overlay::run_daemon();
            return;
        }
        print_usage();
        std::process::exit(1);
    }

    match args[1].as_str() {
        "install" => {
            if let Err(e) = install::run_install() {
                eprintln!("install failed: {}", e);
                std::process::exit(1);
            }
        }
        "uninstall" => {
            if let Err(e) = install::run_uninstall() {
                eprintln!("uninstall failed: {}", e);
                std::process::exit(1);
            }
        }
        "update" => {
            let check_only = args.iter().any(|a| a == "--check");
            let notify = args.iter().any(|a| a == "--notify");
            if let Err(e) = update::run_update(check_only, notify) {
                eprintln!("update failed: {}", e);
                std::process::exit(1);
            }
        }
        "prefs" | "preferences" => {
            if let Err(e) = state::send_ui_command("open_prefs") {
                eprintln!("failed to open preferences: {}", e);
                std::process::exit(1);
            }
            println!("Opening Preferences & Stats window...");
        }
        "dock" => {
            if let Err(e) = state::send_ui_command("open_dock") {
                eprintln!("failed to open Ghost Dock: {}", e);
                std::process::exit(1);
            }
            println!("Opening Multi-Chat Ghost Dock...");
        }
        "stats" => {
            if args.iter().any(|a| a == "--reset") {
                if let Err(e) = stats::reset_stats() {
                    eprintln!("stats reset failed: {}", e);
                    std::process::exit(1);
                }
                let _ = learning::reset_learning();
                println!("Local stats and learned style memory cleared.");
            } else {
                stats::print_stats();
                let ls = learning::summary_snapshot();
                println!(
                    "Learned memory:        {} projects, {} anchors, {} edit lessons, {} avoided (verbatim={}, edited={})",
                    ls.project_count,
                    ls.preferred_count,
                    ls.edit_lesson_count,
                    ls.avoided_count,
                    ls.verbatim_count,
                    ls.edited_count
                );
            }
        }
        "--version" | "-V" | "version" => {
            println!("agy-ghost-prompt {}", env!("CARGO_PKG_VERSION"));
        }
        "hook" => hook::run_hook(),
        "clear" => hook::run_clear_hook(),
        "generate" => {
            let mut conv_id = String::new();
            let mut transcript = String::new();
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--conversation-id" if i + 1 < args.len() => {
                        conv_id = args[i + 1].clone();
                        i += 2;
                    }
                    "--transcript" if i + 1 < args.len() => {
                        transcript = args[i + 1].clone();
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            if transcript.is_empty() {
                eprintln!("generate requires --transcript <path>");
                std::process::exit(1);
            }
            hook::run_generate(&conv_id, &transcript);
        }
        "daemon" => overlay::run_daemon(),
        "status" => run_status(),
        "set-test" => {
            if args.len() < 3 {
                eprintln!("set-test requires 1 to 3 suggestion strings (separate multiple args or use ||)");
                std::process::exit(1);
            }
            let suggestions: Vec<String> = if args.len() > 3 {
                args[2..].to_vec()
            } else {
                args[2]
                    .split("||")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            let title = ax::get_active_window_title();
            let Some(entry) = state::SuggestionEntry::from_suggestions(
                suggestions.clone(),
                "test".to_string(),
                title.clone(),
                state::now_secs(),
            ) else {
                eprintln!("set-test requires non-empty suggestion text");
                std::process::exit(1);
            };
            state::save_suggestion(entry).expect("save_suggestion failed");
            println!("Saved test suggestion(s) for {:?}: {:?}", title, suggestions);
        }
        _ => {
            print_usage();
            std::process::exit(1);
        }
    }
}
