# Changelog

All notable changes to `agy-ghost-prompt` are documented here.

## [v0.7.0] - 2026-12-28

### Improvements, Architecture & Release Tooling
- **Proactive idle pre-warm (`src/worker.rs`, `src/overlay/mod.rs`)**: added a rate-limited (60s) `ensure_warm` worker control nudge triggered on `PreInvocation` (`cancel`) and when Antigravity returns to foreground, warming a missing or stale primary `worker[0]` in the background without ever tearing down an already-fresh session.
- **Completed-work suppression (`src/hook/mod.rs`)**: strengthened `build_prompt` with `CRITICAL COMPLETED-WORK RULE` so recap turns do not re-suggest actions the assistant just reported as already completed, installed, restarted, pushed, tested, or verified.
- **Modularized core subsystems (`src/ax/`, `src/hook/`, `src/dock/`, `src/overlay/dispatch.rs`)**: split the four largest monoliths into focused submodules (`ax/{mod,matchers,sidebar,composer}`, `hook/{mod,transcript,sqlite,rpc}`, `dock/{mod,model,toast,exec}`, and `overlay/dispatch`) with zero public API changes and all tests preserved.
- **Reproducible local release pipeline (`.github/workflows/release.yml`, `scripts/release.sh`)**: moved `Release` workflow to `workflow_dispatch`-only to avoid failing automatic tag-push `macos-latest` runs, and added `scripts/release.sh` with universal + arm64 packaging, `$HOME` leak verification, optional Developer ID signing and notarization, checksum generation, GitHub Release publishing, and Homebrew tap updates.
- **Developer ID signing preference & polish (`src/install.rs`, `src/main.rs`)**: preferred `Developer ID Application:` over `Apple Development:` when selecting a Keychain signing identity, and removed a legacy em-dash from `status` update output.

## [v0.6.9] - 2026-12-28

### Reliability & Diagnostics
- **Extended cold-start and restart re-arm window (`src/overlay/mod.rs`)**: increased bounded `cold_start_rearm_delay` backoff from ~18s to ~61.6s (15 steps, still 0.0% idle CPU once exhausted) and reset `ax_rearm_attempts` automatically when Antigravity's PID changes or when new suggestions arrive in `state.json`.
- **Eliminated `AXObserver` teardown storms (`src/overlay/mod.rs`)**: preserved healthy observers with full notification registration (`registered_count == total_count`) for the same PID on non-composer views, re-attaching only when missing, partially registered, or after a PID change.
- **Rate-limited Accessibility diagnostics (`src/overlay/mod.rs`)**: logged rate-limited warnings (60s cooldown) to `daemon.log` when `AXIsProcessTrusted()` becomes `false` or when `AXObserver` fails to attach.
- **Worker helper directory & session rotation (`src/hook.rs`, `src/worker.rs`)**: dedicated `empty-cwd` helper directory, `MAX_TURNS_PER_SESSION = 24` warm worker rotation, and optional daily `agy-cli-cleanup` trigger.
- **Test log isolation (`src/state.rs`)**: gated `append_rotated_log` under `#[cfg(test)]` so `cargo test` no longer appends synthetic test lines to live `~/.cache/agy-ghost-prompt/*.log` files.

## [v0.6.8] - 2026-12-28

### Performance, Security & Reliability
- **Patched `serde_json` and `serde` dependencies**: includes `serde_json 1.0.157` (`RUSTSEC-2026-0649`, `RUSTSEC-2026-0650`, `RUSTSEC-2026-0659`) and unyanked `serde`/`serde_core`/`serde_derive 1.0.230` in released binaries.
- **Single-pass streaming transcript parsing (`src/hook.rs`, `src/workspace.rs`, `src/worker.rs`)**: stream `transcript.jsonl` once with `BufReader` and pass the capped `latest_turn_jsonl` (up to 512 KB) to `workspace.rs`, eliminating two extra full-file reads per turn; replace post-generation full re-parse with incremental byte-offset `count_user_turns_fast`.
- **Batched Ghost Dock SQLite title lookup (`src/hook.rs`, `src/dock.rs`)**: replaced up to 36 sequential SQLite opens on the main AppKit thread with a single parameterized `IN (...)` query (`live_titles_for_conversations_fast`).
- **Coalesced async stats writer (`src/stats.rs`, `src/overlay/mod.rs`, `src/dock.rs`)**: replaced per-event OS thread spawns with a single bounded `agy-ghost-stats` writer thread that batches updates in a 400ms window to cut `kqueue` wakeups and lock contention.
- **Re-entrancy-safe `STATE` access and boundary hardening (`src/overlay/mod.rs`, `src/hook.rs`, `src/workspace.rs`)**: switched AppKit/timer callbacks to `try_borrow_mut()` / `try_borrow()` with automatic reschedule, capped hook `stdin` reads at 256 KB, and resolved `git` from fixed absolute paths (`/usr/bin/git`, `/opt/homebrew/bin/git`, `/usr/local/bin/git`).
- **Modularized `src/overlay/` and hardened CI (`.github/workflows/ci.yml`)**: split `overlay.rs` into `inline`, `tap`, `ui`, `menubar`, and `mod` submodules; added `cargo-audit` security checks on every push/PR and gated `macos-build-and-test` to PRs and `workflow_dispatch` to avoid `macos-latest` arm64 runner queue timeouts on pushes.

## [v0.6.7] - 2026-12-28

### Operational Robustness, Privacy & FFI
- **Strip absolute local build paths (`Cargo.toml`)**: enabled `trim-paths = "object"` under `[profile.release]` so shipped binaries do not embed builder filesystem paths.
- **Pure-Rust loopback HTTP RPC (`src/hook.rs`)**: replaced `curl` subprocess calls in `resolve_conversation_title_rpc` with a loopback-only `TcpStream` HTTP/1.1 POST client (supporting both `Content-Length` and `Transfer-Encoding: chunked` with CSRF header injection checks) so CSRF tokens never appear in process argv.
- **Outer watchdog on `run_generate` fallback (`src/hook.rs`)**: bounded the non-daemon `agy` subprocess with a 35s `poll`-based timeout and 512 KB stdout cap (`run_command_with_timeout`).
- **Notification, path, and plist hardening (`src/update.rs`, `src/overlay.rs`, `src/dock.rs`, `src/install.rs`)**: deduplicated macOS AppleScript notifications with control-char/newline sanitization, canonicalized paths in `dock::open_action_path` before `/usr/bin/open`, XML-escaped plist values, and added `AssociatedBundleIdentifiers` to the LaunchAgent plist.
- **FFI unwind guards and wake cooldown (`src/overlay.rs`)**: wrapped all `extern "C"` callbacks (`ax_observer_callback`, `kqueue_wakeup_perform`, `tap_command_wakeup_perform`, `event_tap_callback`) in `std::panic::catch_unwind` and added a 5-second cooldown on `onWake:` to suppress redundant `AXObserver` resets.

## [v0.6.6] - 2026-12-28

### Security & Reliability
- **Fail-closed self-updater with URL/path validation (`src/update.rs`, `src/overlay.rs`)**: refuse updates when `checksums-sha256.txt` or the matching archive entry is missing, validate GitHub HTTPS release and download URLs plus safe asset filenames, enforce `--proto =https --tlsv1.2` on `curl`, and stage downloads inside a unique `0700` directory in the private cache instead of `/tmp`.
- **Cross-process locked, unique-temp atomic file writes (`src/state.rs`, `src/learning.rs`, `src/stats.rs`, `src/config.rs`, `src/update.rs`, `src/install.rs`)**: added `with_file_lock` (`flock(LOCK_EX)`) and `write_file_atomic` (exclusive `O_CREAT | O_EXCL` sibling temp files with PID + atomic counter) across `state.json`, `learning.json`, `stats.json`, `config.json`, `update_check.json`, log rotation, and `hooks.json` updates to eliminate lost updates and intra-process temp collisions.
- **Private cache/socket permissions and bounded socket reads (`src/worker.rs`, `src/state.rs`, `src/install.rs`)**: enforce `0700` on `~/.cache/agy-ghost-prompt` and `0600` on `worker.sock`, JSON state files, and logs, and cap worker socket reads at 64 KB (`read_capped_socket_line`).
- **Dynamic `cf_to_string` sizing for large Accessibility strings (`src/ax.rs`)**: avoid returning `None` when composer text exceeds 8 KB by dynamically sizing via `CFStringGetLength` / `CFStringGetMaximumSizeForEncoding` and capping huge pastes at 512 KB via `CFStringGetBytes`.

## [v0.6.5] - 2026-12-25

### Improvements
- **Universal language-agnostic Accessibility detection (`src/ax.rs`, `src/state.rs`, `src/overlay.rs`, `src/dock.rs`, `src/hook.rs`, `src/main.rs`)**: replaced primary reliance on localized Accessibility strings with structural DOM class, `AXURL`, and geometry detection so `agy-ghost-prompt` works in any Antigravity UI language.
  - Reads Antigravity's main `AXWebArea` `AXURL` via CoreFoundation (`CFURLGetString`) to identify the shell webview, detect new-conversation views regardless of locale, and extract the exact active `conversation_id` without SQLite title lookup.
  - Detects the running-agent stop button via `agy-stop-button` DOM class first (with `(⌃C)` and localized labels as fallbacks).
  - Classifies the sidebar landmark via `bg-sidebar` and rejects conversation turn rails via `group/rail`, `pointer-events-none`, and geometry.
  - Matches sidebar chat links by exact `AXURL` `/c/<conversation_id>` first, skipping non-chat links (`/`, `/customizations`, `/view/...`) and icon action buttons (`agy-button-icon`, `agy-button-icon-sm`, `agy-button-icon-lg`) in every language.
  - Falls back to locating the leftmost top-left `agy-button-icon-lg` header button when the sidebar toggle label is in an unlisted locale.
  - Wires `ActiveWindowInfo` and `conversation_id` through `state.rs`, `overlay.rs`, `dock.rs`, `hook.rs`, and `status` output while keeping `agy-ghost-prompt test` and existing localized fallbacks intact.

## [v0.6.4] - 2026-12-25

### Bug Fixes
- **Locale-proof Accessibility detection for localized Antigravity builds (`src/ax.rs`, `src/state.rs`, `src/learning.rs`)**: replaced hardcoded English-only Accessibility labels with multilingual matchers plus a language-agnostic Lexical `AXDOMClassList` fallback for the composer (`cursor-text` with `unicode-bidi:plaintext` / `max-h-[300px]`), shortcut-based `(⌃C)` running-agent detection (while explicitly ignoring undo/revert buttons like `"Annulla fino a questo punto"`), localized sidebar/toggle/placeholder/`sr-only` `"Conversazione:"` handling, and localized generic untitled window checks (`"Nuova conversazione"`, etc.). Fixes `Composer: not found` when Antigravity runs in Italian or other non-English locales.

## [v0.6.3] - 2026-12-22

### Bug Fixes & Suggestion Freshness
- **Eliminated stale cross-topic inline completions (`src/overlay.rs`, `src/stats.rs`)**: removed the global `recent_accepted` history tier from inline autocomplete so typing only completes against the current turn's active suggestions, and raised mid-sentence keyword matching to 4+ non-stopword characters.
- **Topic-pivot isolation in long chats (`src/hook.rs`)**: grouped transcripts into `USER_INPUT` + `PLANNER_RESPONSE` exchanges, added explicit and implicit topic-pivot detection (`is_topic_pivot`), dropped `<prior_exchange_background>` automatically when a chat switches topic, and strengthened the prompt recency rule so old unanswered questions never resurface.
- **Topic-filtered learning memory (`src/learning.rs`)**: replaced verbatim unrelated style examples, `global_edits`, and `other_active_chats` titles with a topic-free abstract style profile (average length and safe generic openers), and gated project-local preferred examples, edits, and avoided phrasings on content-token overlap with the current exchange.
- **Latest-turn workspace path scoping (`src/workspace.rs`)**: restricted fallback `file:///` repo detection to the latest turn after the final `USER_INPUT` so dirty git state from earlier topics never leaks in.
- **Monotonic turn tracking and shorter warm sessions (`src/state.rs`, `src/worker.rs`)**: added backward-compatible `user_turn_count` on `SuggestionEntry` to reject late writes from older turns and proactively clear stale entries when a conversation advances (without flickering on same-turn `R` regeneration), and tightened `MAX_TURNS_PER_SESSION` from 12 to 6.

## [v0.6.2] - 2026-12-19

### Bug Fixes
- **Composer placeholder detection on newer Antigravity builds (`src/ax.rs`)**: ignored hidden `sr-only` / `visually-hidden` / `hidden` sibling groups (such as Antigravity's new permanent `1x1` `"Conversation: <title>"` screen-reader label) and required placeholder candidates to visibly overlap the composer rect with known placeholder wording or `pointer-events-none absolute` overlay styling. Fixes the ghost overlay reappearing over typed or `Tab`-accepted prompts, restores inline prefix completion, and fixes Ghost Dock's verified insertion check.

## [v0.6.1] - 2026-12-16

### Bug Fixes & Responsiveness
- **Dedicated `QOS_CLASS_USER_INTERACTIVE` `CGEventTap` thread**: isolated the global `keyDown` event tap onto its own run-loop thread (`ProcessType=Interactive` LaunchAgent + `NSActivityLatencyCritical` opt-out from App Nap), keeping the tap callback free of AX IPC, `sleep`, and `CGEventPost` so system-wide keyboard shortcuts never stall (`~0.13 ms` latency).
- **Strict Accessibility timeouts and walk budgets (`src/ax.rs`)**: added `AXUIElementSetMessagingTimeout` on all `AXUIElementCreateApplication` handles and unified wall-clock walk budgets across composer, sidebar, and chat-switching traversals.
- **Safe serialized async insertions**: moved all `Tab`, `Option+Tab`, `Option+Right`, and picker-click composer insertions onto serialized background threads with frontmost-window and `other_input_focused` checks plus rate-limited tap-timeout recovery logging.
- **Ghost Dock & inline picker tap state-machine fixes**: fixed empty-query search `Esc` handling, empty-Dock `Return`/`Tab` handling, search query reset on reopen, optimistic stacked picker state tracking, and `Option+Tab` clearing active actions.
- **WAL-friendly SQLite open order (`src/hook.rs`)**: opens Antigravity's `conversation_summaries.db` with `SQLITE_OPEN_READWRITE` + `PRAGMA query_only = ON` first (falling back to read-only), eliminating `libsqlite3` `-wal` OSLog error spam.

## [v0.6.0] - 2026-12-07

### Highlights: Ghost Dock 2.0 (Liquid Glass Multi-Agent Triage)
- **Native macOS vibrancy (`NSVisualEffectView`)**: replaced the opaque `NSBox` panel with a true translucent `HUDWindow` / `Popover` glass backdrop (`680px` wide, `14px` rounded corners, explicit dark/light `NSAppearance`, crisp `110ms` fade-in).
- **Expanded selected row inspector**: unselected rows stay sleek and compact (`50px`), while the focused row expands dynamically to display:
  - A **1-2 line preview of the agent's last reply** (persisted on new turns plus `<1ms` 64 KB tail backfill for older `state.json` entries).
  - The **full unwrapped follow-up suggestion** (up to 3 lines, no mid-sentence truncation).
  - Clickable **`1 / 2 / 3` suggestion pills** and compact **SF Symbol action buttons** (`Paste`, `Send`, `Next`, `Edit`, `View`, `Open`, `Dismiss`).
- **Send & Stay batch triage (`⌥⇧↵`) + auto-clear**: sends the selected reply, removes the handled row from both the live Dock and `state.json`, advances to the next waiting chat, and closes automatically with `"All caught up"` once cleared. Regular `⌥↵` also auto-removes the sent entry.
- **Inline Quick-Edit (`E`)**: turns the selected suggestion into a native focused `NSTextField` right inside Ghost Dock (with full macOS cursor movement, accents, and IME), then `↵` Paste, `⌥↵` Send, `⌥⇧↵` Send & Next, or `Esc` to cancel.
- **Live fuzzy search (`/` or `⌘F`) & freshness filter (`F`)**: filter chats by title, project key, agent snippet, reply text, or deliverable name; toggle between `All` and `Recent <4h`; header surfaces fresh vs older counts plus live running top-level agents from read-only SQLite (`0.0%` idle CPU).
- **Attention badges (`! Error`, `? Question`, `↗ File`, `● Running`)**: lightweight classifier highlights blocked, questioning, or deliverable-ready agents at a glance.
- **Spacebar QuickLook (`Space`) & multi-file cycling (`⌥⇧O`)**: preview generated PDFs, images, HTML, or Markdown via managed `/usr/bin/qlmanage -p` (cleanly terminated on toggle or close), and cycle multiple deliverables per chat.
- **In-place regeneration (`R`) & dismiss (`⌫`)**: request 3 fresh suggestions from the warm worker socket without leaving Ghost Dock (auto-refreshes live via `kqueue` when ready), or clear stale chats with `⌫`.
- **Hover tracking, context-aware footer, & floating `ToastUI`**: `NSTrackingArea` row hover highlight, footer shortcuts trimmed dynamically to what applies, and translucent status toasts (`Sent to ...`, `Draft kept`, `Updated replies`, `Chat not found`).

## [v0.5.3] - 2026-12-07

### Bug Fixes
- **Ghost Dock `Return` / `Option+Return` / `Tab` switching fixed when browser panes are open**: Antigravity embeds preview browser panes as sibling `AXWebArea` nodes whose own `<nav>` elements (`AXLandmarkNavigation`) appeared before Antigravity's `Sidebar`, causing `switch_to_chat_by_title` to search the embedded webpage instead of the conversation list (and abort at the old 600-node visit cap). `ax.rs` now targets Antigravity's main shell `AXWebArea` directly (~23 AX nodes), prefers `AXDescription == "Sidebar"` (skipping `Breadcrumb` and `Conversation turns`), checks all Antigravity windows to raise an already-open conversation, expands a collapsed sidebar temporarily via `Toggle Sidebar` (restoring it afterward), scrolls offscreen items into view, and falls back to a cursor-restoring click if `AXPress` does not navigate.
- **Untruncated title matching**: `get_active_window_title` and `inspect_composer` now read the full title from Antigravity's main `AXWebArea` instead of the truncated macOS titlebar (`...`), and restrict composer lookup to Antigravity's own shell view.
- **Modifier-safe verified insertion (`Option+Return` / `Option+Tab`)**: posts synthetic Unicode and `Return` events via a private `CGEventSource`, waits off the `CGEventTap` thread for physically held modifier keys (such as `Option`) to release so Chromium never treats `Option+Return` as a modified newline, verifies text actually landed inside Lexical (with a one-shot cursor-restoring focus click retry right after chat switches), extends switch verification to `2.2s`, protects existing drafts without clobbering, and logs structured outcomes in `daemon.log`.

## [v0.5.2] - 2026-12-06

### Highlights
- **Native macOS app icon (`AppIcon.icns`)**: embedded a custom Apple HIG continuous rounded-rect dark-mode icon (`⇥` Tab glyph with ice-cyan ghost trails) directly into the binary via `include_bytes!`. `agy-ghost-prompt install` writes `Contents/Resources/AppIcon.icns` and registers `CFBundleIconFile` so `System Settings -> Accessibility` and Finder show a crisp native icon at every scale (16px to 512px).
- **Preferences Settings tab polish**: fixed minor right-edge clipping on the `Max Characters` inline hint label and removed raw Markdown backticks from the `Model (agy CLI)` label.
- **Documentation, trust, and landing page**:
  - Updated `README.md` with a refreshed `v0.5` animated `demo.gif`, 2x2 sanitized native screenshot gallery, stock vs Codex/Claude comparison table, real dogfooded metrics (`342` runs, `26.9%` acceptance, `0.0%` idle CPU), updated 2-slot warm worker architecture diagram, and Accessibility trust section.
  - Added `SECURITY.md` documenting exact read-only and `AXUIElement` boundaries, plus structured GitHub issue templates (`bug.yml`, `feature.yml`, `config.yml`).
  - Published the interactive dark editorial landing page in `docs/index.html` for GitHub Pages (`https://korisame.github.io/agy-ghost-prompt/`).

## [v0.5.1] - 2026-12-06

### Bug Fixes
- **Prefer warm worker slot over cold on-demand slot**: `SharedQueue` now tracks per-slot warm/busy state so single jobs always route to an already-warm idle `agy` worker (~4-6s) instead of waking cold `worker[1]` via `Condvar::notify_one`. Cold `worker[1]` spawns only when `worker[0]` is actually busy or multiple jobs arrive concurrently.
- **Cold-start timeout budget**: split timeouts between warm turns (`20s`) and cold first-turn CLI spawns (`30s`, prewarm `25s`), fixing false `15s` timeouts while `agy` finishes initial startup and TLS handshake.
- **Cleaner Direct Action Chip filtering**: excluded bare `/target`, `node_modules`, `build`, `dist`, `src`, `scratch`, empty or `CACHEDIR.TAG`-only directories, and internal `brain/.../scratch/` checkpoints so chips only surface real user-facing deliverables.

## [v0.5.0] - 2026-12-06

### What's New
- **Core Speed (parallel non-blocking worker pool + instant cancel)**:
  - Replaced the single serial socket loop with a dedicated accept thread feeding a 2-slot `Condvar` worker pool (slot 0 pre-warms at login; slot 1 spawns on demand when multiple chats finish together; 0.0% idle CPU).
  - Queue deduplication by `conversation_id` drops superseded pending turns automatically.
  - `PreInvocation` (`clear`) now sends a non-blocking cancel signal over `worker.sock` to abort in-flight generations within ~150 ms instead of wasting 15-30 s on stale replies, and `ASK_TIMEOUT_SECS` is tightened from 25 s to 15 s.
- **Direct Action Chip (`Option+O`, 0 AI turns)**:
  - Pure-Rust extractor inspects the assistant's latest reply for verified existing local deliverables (export directories, `.pptx`, `.key`, `.pdf`, `.docx`, `.xlsx`, `.glb`, `.stl`, `.mp4`, `.html`, `.png`, `.md`, `.zip`, `.dmg`, `.app`, skipping plain source code and hidden/temp paths).
  - Publishes immediately (<5 ms) while `agy` is still generating, floating a sleek clickable `↗ Open <name> · ⌥O` pill above the composer (automatically shifted above the stacked popover so they never collide).
- **Smart Inline Completion + Word-by-Word Accept (`Option+→`)**:
  - Strips up to two Italian/English conversational lead-ins (`"Perfetto, "`, `"Ok, "`, `"Ottimo, "`, `"Great, "`, `"Sure, "`, `"ora "`, etc.) on 2+ typed characters.
  - Supports case-insensitive word-boundary mid-sentence matching on 3+ characters (typing `"commit"` inside `"Perfetto, fai commit e push su main"` ghosts `" e push su main"`).
  - Press **`Option+→`** in empty or inline mode to accept one word at a time (Fish / Cursor style).
- **Stacked 3-Option Popover**:
  - Pressing `Shift+Tab`, `↓`, or `↑` opens a compact 3-row floating popover above the composer displaying all ranked options simultaneously, with instant **`1` / `2` / `3`** pick (on empty composer) and direct mouse click.
- **Multi-Chat Ghost Dock (`Option+Shift+G`)**:
  - Global Raycast-style native AppKit triage palette listing up to 9 ready conversations with live renamed titles from SQLite, relative age, ranked suggestion cycling (`←`/`→`/`Shift+Tab`), and deliverable indicators.
  - `Return` switches Antigravity via sidebar `AXPress`, verifies the exact active chat title/`conversation_id` (zero cross-session leak risk), and pastes; `Option+Return` pastes and sends; `Tab` jumps without pasting; `1`..`9` jumps & pastes; `Option+O` opens the deliverable directly; `Option+P` opens Preferences. Also reachable via `agy-ghost-prompt dock`.
- **Self-Learning Local Loop (`~/.cache/agy-ghost-prompt/learning.json`)**:
  - 100% on-device memory separated by project bucket (Git repo name or normalized chat title) and detected language (`it` / `en` / `other`).
  - Compares Tab-accepted suggestions against what you actually sent on the next turn to record exact accepted-then-edited lessons (`"suggested" -> "actual"`), tracks explicitly dismissed phrasings per project, and injects up to 3 other recent active chat titles as lightweight cross-chat hints.
- **Native AppKit Preferences & Stats/Latency Window (`agy-ghost-prompt prefs`)**:
  - Two-tab native macOS window (**Stats & Latency** + **Settings**) accessible from the Menu Bar, CLI (`agy-ghost-prompt prefs`), or Ghost Dock (`Option+P`).
  - Displays 4 KPI cards (Acceptance Rate, Avg/p50/p95 Latency, Estimated Time Saved, Direct Opens & Reliability), a custom `NSBezierPath` bar chart of the last 48 generation latencies (color-coded fast/normal/slow with dashed average line), self-learning memory summary with recent edit lessons, live toggle switches, dropdowns, disabled-project editor, and reset buttons.

## [v0.4.4] - 2026-12-03

### Bug Fixes
- **Reliable post-reboot cold launch**: `attach_ax_observer` now checks every `AXObserverAddNotification` return code (`kAXErrorSuccess` / already registered) and refuses to cache a dead observer when Antigravity is still booting its Accessibility server right after macOS login/reboot.
- **Bounded Electron renderer re-arm**: replaced the single 350ms retry on missing composer with a bounded ~18s stepped backoff (`cold_start_rearm_delay`) covering both cold window creation (`is_topmost_on_screen_window` before first window paint) and late Chromium renderer startup (`AXManualAccessibility` + `AXObserver` re-attach), automatically stopping once ready or exhausted (0.0% idle CPU).
- **Event tap safeguard on activation**: re-enables `CGEventTap` and resets the re-arm budget whenever Antigravity activates or wakes so post-boot CPU spikes never leave the tap or observer stalled.

## [v0.4.3] - 2026-12-03

### Bug Fixes
- **Keep ghost prompts visible after renaming a chat**: when a conversation is manually renamed or auto-titled after its suggestions were saved under a previous title, the overlay now falls back to matching by exact `conversation_id` via Antigravity's local WAL-mode `conversation_summaries.db`.
- **Zero idle SQLite overhead**: the `conversation_id` lookup runs only on a title miss when suggestions exist, uses a 50ms read-only busy timeout (zero UI thread stalls), ignores subagent rows, prefers exact normalized title matches over prefix matches, and caches results against both `.db` and `.db-wal` file stamps.
- **Fresh titles on mid-generation renames**: `finalize_window_title` now checks SQLite post-generation before falling back to the pre-generation title so renames performed while suggestions are generating are saved immediately under the new title.
- **Diagnostics**: `agy-ghost-prompt status` now prints whether the active composer matched a suggestion directly by title or via renamed `conversation_id`.

## [v0.4.2] - 2026-12-03

### Highlights
- **GitHub Sponsor button**: added `.github/FUNDING.yml` pointing to [ko-fi.com/shaungori](https://ko-fi.com/shaungori).
- **Menu Bar link**: added a `Buy Me a Coffee (Ko-fi)…` item in the macOS Menu Bar dropdown.
- **README**: added a Ko-fi badge and support note alongside the MIT license.

## [v0.4.1] - 2026-12-03

### What's New
- **Quiet daily update check**: checks GitHub Releases at most once every 24 hours (20s after startup, on macOS wake, and via a coarse 6h timestamp check) with state cached in `~/.cache/agy-ghost-prompt/update_check.json`. Uses 0.0% idle CPU and sends at most one macOS notification per release tag.
- **Menu Bar update indicator**: shows a subtle `•` dot beside the `⇥` icon (with hover tooltip) and puts **Update Available (vX.Y.Z): Install Now** plus **View Release Notes…** at the top of the Menu Bar dropdown.
- **Detached 1-click self-update**: clicking **Install Now** launches `agy-ghost-prompt update --notify` in its own `setsid` session, automatically detects Homebrew even when running from `~/Applications/AgyGhostPrompt.app`, runs `brew update --quiet && brew upgrade` (or SHA-256 verified archive install for standalone binaries), restarts the LaunchAgent cleanly, and notifies on completion.
- **Controls & CLI**: added `auto_check_updates` (default `true`) in `config.json`, a **Check for Updates Daily** Menu Bar toggle, and an `Update available` line in `agy-ghost-prompt status`.

## [v0.4.0] - 2026-12-03

### What's New
- **Workspace & Git pulse (`workspace_context`)**:
  - Walks upward in pure Rust to locate `.git` (zero subprocesses outside Git repos), then runs `git --no-optional-locks status --porcelain=v2 --branch` (150ms cap, 16 KB stdout cap) so it never touches `.git/index.lock`.
  - Attaches branch, ahead/behind counts, dirty/untracked/conflicted counts, up to 5 concrete modified filenames, and any unresolved non-zero command failure from the latest turn in `transcript.jsonl`.
  - Falls back to recently referenced local repo paths in the transcript when a chat has no attached workspace.
- **Fish-shell style inline typing completion (`inline_completion`)**:
  - Typing a prefix of any current chat suggestion (1+ characters) or recently accepted prompt (3+ characters, history expanded from 6 to 24 entries) keeps the remaining suffix ghosted inline after your cursor.
  - Uses macOS Accessibility caret bounds (`AXBoundsForTextMarkerRange` -> `AXBoundsForRange` -> `AXStaticText` -> AppKit `NSFont` fallback) to align a transparent suffix overlay flush with the caret, skipping mid-line edits, selections, and multi-line wrapped input.
  - `Tab` and `Option+Tab` insert only the remaining suffix; `Shift+Tab` / `↑` / `↓` cycle matching inline candidates; `Esc` dismisses only the current typed prefix.
- **Toggles & docs**: added `inline_completion` and `workspace_context` (both `true` by default) to `config.json`, Menu Bar toggles, `agy-ghost-prompt status`, and `README.md`.

## [v0.3.3] - 2026-12-03

### Bug Fixes & Hardening
- **Eliminated off-by-one cross-session leaks**: timed-out, errored, or out-of-sync warm `agy` stream-json workers are immediately marked poisoned, killed, and reaped so a late buffered `result` event can never leak into the next chat.
- **Per-request `req_id` correlation**: added a unique `req_id` to `--json-schema` and the `<current_conversation req_id="...">` prompt fence; any response with a mismatched or missing `req_id` is rejected and recycles the worker.
- **Pre-ask pipe silence check**: non-blocking `poll(fd, POLLIN, 0)` + buffer check before every turn catches stray unread bytes on `stdout` before sending a new prompt.
- **Stricter state & title isolation**: titled `state.latest` entries no longer leak into fresh `"New Conversation"` / `"Antigravity"` windows, and short (`<16` char) title prefix matches require an explicit trailing `...` / `…` truncation.
- Reduced warm session recycle cap from 20 to 12 turns and added 6 regression unit tests.

## [v0.3.2] - 2026-12-02

### Bug Fixes
- **Restore ghost text when deleting back to empty**: plain `Tab` (insert-only) no longer permanently dismisses the suggestion batch; clearing typed or inserted text back to empty restores the ghost prompt immediately (matching Codex). `Esc`, `Enter`, and `Option+Tab` still dismiss the turn.
- **Reliable Electron/Lexical delete detection**: added a bounded 800ms post-delete settle window (`Backspace`, `Forward Delete`, `Cmd+X`/`Cmd+Z`, `Ctrl+H`/`D`/`K`/`U`/`W`) so early `AXObserver` callbacks do not miss the placeholder remount.
- **No invisible-panel stalls**: synchronously resets `NSWindow` animator alpha on hide/show transitions.
- **Preserve overlay on empty no-op keys**: pressing `Backspace`, `Left`, `Right` (when unbound), or `Return` on an already-empty composer keeps the ghost prompt visible.
- **Atomic mode `0755` app bundle install**: writes executables via sibling temp + rename so upgrading over Homebrew's read-only `0555` binaries never fails with `EACCES`.

## [v0.3.1] - 2026-12-02

### Bug Fixes
- **Stable Homebrew symlink binding**: detects Homebrew Cellar/prefix installs during `agy-ghost-prompt install` and binds Antigravity hooks directly to the unversioned symlink (`/opt/homebrew/bin/agy-ghost-prompt` or `/usr/local/bin/agy-ghost-prompt`).
- **Auto-clean stale `~/.local/bin` shadow**: removes any leftover `~/.local/bin/agy-ghost-prompt` copy when installing via Homebrew so future `brew upgrade` runs are never shadowed.
- **Homebrew-aware self-updater**: delegates `agy-ghost-prompt update` to `brew upgrade korisame/tap/agy-ghost-prompt` + `install` when running from a Homebrew install.

## [v0.3.0] - 2026-12-02

### What's New
- **macOS Menu Bar icon**: optional monochrome `⇥` status item with Pause/Resume, live Model / Accept Key / Theme switchers, acceptance stats, Open Config/Logs, Check for Updates, Hide Menu Bar, and Restart Daemon (0.0% idle CPU).
- **`Option+Tab` Accept & Send**: insert the selected suggestion and immediately press Return in one keystroke (plain `Tab` stays insert-only).
- **UI & multi-monitor polish**: 120ms fade-in animation, compact `1/3 ⇥` badge on narrow split panes (`<400px`), and multi-monitor / HiDPI coordinate mapping.
- **Wake pre-warming & 60m retention**: proactively pre-warms a fresh `agy` worker on macOS wake and retains warm sessions for 60 minutes.
- **Instant language switching & local style matching**: anchors strictly on the latest user turn and optionally matches phrasing brevity from locally accepted prompts.
- **Local stats & self-updater**: added `agy-ghost-prompt stats [--reset]`, SHA-256 verified `agy-ghost-prompt update [--check]`, and automatic 512 KB log rotation.

## [v0.2.1] - 2026-12-02

### Bug Fixes
- **7-day suggestion TTL**: raised default `max_age_secs` from 30 minutes to 7 days (`604800s`) so unused suggestions survive breaks and overnight sessions.
- **SQLite WAL & title isolation**: hardened `conversation_summaries.db` reads with busy retries, `PRAGMA query_only=ON` fallback, forwarded LS RPC credentials, post-generation title re-queries, and foreign-title guards.
- **Worker read timeouts**: added a `poll`-backed 25s read timeout and idle/post-sleep worker recycling so `WarmAgy` never deadlocks on stale streams.
- **Sleep/wake self-healing**: handles macOS wake and app termination notifications and self-heals `AXManualAccessibility`.

## [v0.2.0] - 2026-11-30

### What's New
- **3 ranked follow-up suggestions**: generates up to 3 distinct next prompts in one `--json-schema` call, with `Shift+Tab` and `↑` / `↓` cycling.
- **Zero-polling event-driven daemon**: native macOS `AXObserver`, `NSWorkspace` notifications, and kernel `kqueue` watcher (0.0% idle CPU).
- **Configurable accept key & project exclusions**: `accept_key` (`tab`, `right`, `both`), `disabled_projects` filtering, and live `config.json` reload.
- **Universal macOS binaries**: automated GitHub Actions builds for `arm64` and universal (`arm64` + `x86_64`) archives with SHA-256 checksums.

## [v0.1.0] - 2026-11-30

- Initial release: Tab-to-accept ghost follow-up prompts for Google Antigravity on macOS using official Stop/PreInvocation hooks and a native AppKit overlay.
