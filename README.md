# agy-ghost-prompt

[![CI](https://github.com/korisame/agy-ghost-prompt/actions/workflows/ci.yml/badge.svg)](https://github.com/korisame/agy-ghost-prompt/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/korisame/agy-ghost-prompt)](https://github.com/korisame/agy-ghost-prompt/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Ko-fi](https://img.shields.io/badge/Ko--fi-Buy%20me%20a%20coffee-FF5E5B?logo=ko-fi&logoColor=white)](https://ko-fi.com/shaungori)

Codex and Claude-style **`Tab`-to-accept ghost follow-up prompts** for the **Google Antigravity** macOS desktop app. Built in native Rust + AppKit (0.0% idle CPU, zero Electron patching).

![Live demo: Shift+Tab cycles 3 prompts, Tab inserts, Backspace restores ghost text, Option+Tab accepts and sends](assets/demo.gif)

```bash
brew install korisame/tap/agy-ghost-prompt
agy-ghost-prompt install
```

*(Requires the [Antigravity CLI (`agy`)](https://antigravity.google/cli/install.sh) and macOS Accessibility permission for `AgyGhostPrompt`. See [Quick Install](#quick-install) for direct download or building from source.)*

---

## Why

Codex and Claude desktop apps predict your next prompt in grey ghost text inside the empty composer so you can press `Tab` to drop it in. Google Antigravity does not ship with this yet.

`agy-ghost-prompt` adds it using Antigravity's official lifecycle hooks (`Stop` and `PreInvocation`), a pre-warmed `agy` CLI `stream-json` worker with `--json-schema`, and a zero-polling native macOS overlay daemon (~600 KB universal binary, zero Dock icon, **0.0% idle CPU**).

## Features

- **2-3 ranked suggestions + stacked 3-option popover**: generates up to 3 distinct follow-ups in one `--json-schema` call (`1/3 · ⇥ Tab`, or compact `1/3 ⇥` on narrow split panes). Press **`Shift+Tab`** or **`↓` / `↑`** to pop open all 3 options above the composer, **`1`/`2`/`3`** (or click) to pick directly, **`Tab`** to insert, **`Option+→`** to accept one word at a time, **`Backspace`** to restore when cleared, or **`Option+Tab`** to insert and send.
- **Smart inline typing completion**: start typing a prefix (1+ chars), skip conversational lead-ins like `"Great, "` or `"Perfetto, "` (2+ chars), or type a mid-sentence keyword at a word boundary (3+ chars) across the current chat's suggestions or recent accepted prompts (3+ chars); the remaining suffix stays ghosted flush with your caret.
- **Direct Action Chip (`Option+O`, zero AI turns)**: detects verified existing local deliverables referenced in the assistant's latest reply (export folders, PDFs, Keynote/PPTX decks, HTML reports, images, 3D models, archives) and shows a clickable `↗ Open <name> · ⌥O` pill within milliseconds while suggestions are still generating.
- **Multi-Chat Ghost Dock (`Option+Shift+G`)**: global Raycast-style native AppKit palette listing all ready conversations across your workspace (`↑↓` select, `←→` cycle per chat, `Return` verify & paste via sidebar `AXPress`, `Option+Return` send, `Tab` jump only, `1-9` quick pick, `Option+O` open deliverable).
- **Parallel warm worker pool + instant cancel**: runs a 2-slot non-blocking `agy --input-format stream-json` pool behind `worker.sock` with queue deduplication per chat and instant cancellation on `PreInvocation` when you send a newer message (0.0% idle CPU via `Condvar::wait`).
- **Self-learning local loop (100% on-device)**: stores per-project, language-separated style anchors in `~/.cache/agy-ghost-prompt/learning.json`, learns from accepted-then-edited diffs between what you Tab-inserted and what you actually sent, avoids dismissed phrasings, and passes lightweight cross-chat active title hints.
- **Workspace and Git pulse (lock-free)**: attaches a compact snapshot of your active Git repo (branch, commits ahead/behind, dirty filenames via `git --no-optional-locks`) plus any unresolved command failure from the latest turn.
- **Native Preferences & Latency Chart (`agy-ghost-prompt prefs`)**: full native macOS window with acceptance KPIs, `p50`/`p95` metrics, a rolling 48-run latency bar chart, learned edit summary, and live hot-reloaded settings (even if you hide the Menu Bar icon).
- **Zero-polling, 0.0% idle CPU**: driven entirely by native macOS `AXObserver`, `NSWorkspace` activation/Space/wake notifications (with post-reboot cold-launch re-arm backoff), and a kernel `kqueue` watcher.
- **Per-conversation isolation & clipboard-free insertion**: resolves exact titles and renamed `conversation_id`s from WAL-mode `conversation_summaries.db`, enforces per-request `req_id` correlation, skips subagents, and inserts text via `CGEventKeyboardSetUnicodeString` without touching your clipboard.

---

## Architecture

```text
Antigravity turn ends
        │
        ▼
  Stop hook (~2ms) ──► Unix socket (~/.cache/agy-ghost-prompt/worker.sock)
                                │
                                ▼
             Warm `agy` stream-json + --json-schema worker
                     (gemini-4-hydrogen-low, ~1.5s)
                                │
                                ▼
            ~/.cache/agy-ghost-prompt/state.json (top 3 ranked)
                                │
                       kernel kqueue wakeup
                                ▼
       AgyGhostPrompt.app (AppKit NSPanel + AXObserver + CGEventTap)
         • 0.0% idle CPU (no polling loop)
         • Shows ghost text + `1/3 · ⇥ Tab` over empty composer
         • Shift+Tab / ↑ / ↓ → cycle suggestions
         • Tab (or Right) → inserts via Unicode CGEvent (clipboard untouched)
         • Esc → dismisses  |  Typing → hides immediately
         • PreInvocation hook / Cancel button / Enter → hides while running
```

---

## Requirements

- **macOS** (Apple Silicon or Intel)
- **Google Antigravity** desktop app
- **Antigravity CLI (`agy`)** — install with:
  ```bash
  curl -fsSL https://antigravity.google/cli/install.sh | bash
  ```

---

## Quick Install

### Option A: Homebrew (Recommended)
```bash
brew install korisame/tap/agy-ghost-prompt
agy-ghost-prompt install
```

### Option B: One-command install (Prebuilt macOS Universal Binary — no Rust needed)
Downloads the signed-ready universal binary (`arm64` + `x86_64`) from [Release `v0.5.1`](https://github.com/korisame/agy-ghost-prompt/releases/tag/v0.5.1) and runs `install`:

```bash
curl -fsSL https://github.com/korisame/agy-ghost-prompt/releases/download/v0.5.1/agy-ghost-prompt-v0.5.1-macos-universal.tar.gz \
  | tar -xz -C /tmp agy-ghost-prompt && /tmp/agy-ghost-prompt install && rm -f /tmp/agy-ghost-prompt
```

### Option C: Build from source (requires Rust `cargo`)
```bash
git clone https://github.com/korisame/agy-ghost-prompt.git
cd agy-ghost-prompt
./install.sh
```

To upgrade later from any install method:
```bash
agy-ghost-prompt update
```

What `install` does:
1. Packages `~/Applications/AgyGhostPrompt.app` (`LSUIElement`, no Dock icon) and uses Homebrew's symlink directly when installed via `brew` (or installs `~/.local/bin/agy-ghost-prompt` otherwise).
2. Auto-detects any local Apple Development / Developer ID codesigning certificate in your Keychain so future rebuilds preserve Accessibility trust (falls back to ad-hoc signing otherwise).
3. Safely merges the `agy-ghost-prompt` `Stop` and `PreInvocation` entries into `~/.gemini/config/hooks.json` without clobbering existing hooks.
4. Installs and starts a LaunchAgent (`~/Library/LaunchAgents/com.agy-ghost-prompt.daemon.plist`) and opens **System Settings → Privacy & Security → Accessibility**.

### One-time macOS permission
In **System Settings → Privacy & Security → Accessibility**, enable **`AgyGhostPrompt`** (toggle **ON**).
Then restart the LaunchAgent once if it was already waiting:
```bash
launchctl kickstart -k gui/$(id -u)/com.agy-ghost-prompt.daemon
```

---

## Keyboard Shortcuts (when ghost prompt is visible)

| Key | Action |
| --- | --- |
| `Tab` (or `→` if configured) | Insert the highlighted follow-up into the composer (does not auto-send) |
| `Option+→` | Accept **one word at a time** (works in empty and inline completion modes) |
| `Option+Tab` | Insert the highlighted follow-up **and send immediately** (`accept_and_send`) |
| `Shift+Tab` or `↓` / `↑` | Cycle suggestions and reveal the **stacked 3-option popover** |
| `1` / `2` / `3` | Instant-pick a suggestion while the stacked popover is open on an empty composer |
| `Option+O` | Open the active **Direct Action Chip** file/folder directly in macOS (0 AI turns) |
| `Option+Shift+G` | Toggle the **Multi-Chat Ghost Dock** triage palette from any app |
| `Esc` | Dismiss suggestion for the current turn (or current inline prefix / Dock) |
| Prefix or keyword | Keeps ghost-completing inline (skips `"Perfetto, "` / `"Great, "` and matches word boundaries) |
| Any other character | Hides ghost text immediately and types normally |

---

## Configuration

Zero config is required. Customize via the Menu Bar icon or `~/.config/agy-ghost-prompt/config.json` (hot-reloaded live via `kqueue` — no restart needed):

```json
{
  "model": "gemini-4-hydrogen-low",
  "theme": "auto",
  "max_chars": 110,
  "max_age_secs": 604800,
  "accept_key": "tab",
  "accept_and_send": true,
  "inline_completion": true,
  "stacked_picker": true,
  "direct_action_chip": true,
  "ghost_dock": true,
  "workspace_context": true,
  "show_menubar": true,
  "auto_check_updates": true,
  "personalize_style": true,
  "paused": false,
  "disabled_projects": ["private-repo", "~/work/sensitive"]
}
```

| Field | Default | Description |
| --- | --- | --- |
| `model` | `"gemini-4-hydrogen-low"` | Any model from `agy models` (e.g. `gpt-oss-120b-medium`, `gemini-4-carbon-low`). Also overridable via `AGY_GHOST_MODEL`. |
| `theme` | `"auto"` | `"auto"` (follows macOS appearance), `"dark"`, or `"light"`. |
| `max_chars` | `110` | Maximum suggestion length before truncation. |
| `max_age_secs` | `604800` | Seconds before unused cached suggestions expire (default: 7 days; cleared immediately when you reply, accept, or dismiss). |
| `accept_key` | `"tab"` | Key used to accept the ghost prompt: `"tab"`, `"right"` (Right Arrow), or `"both"`. |
| `accept_and_send` | `true` | Enable `Option+Tab` to insert and immediately send the suggestion. |
| `inline_completion` | `true` | Smart inline suffix completion while typing (prefix, lead-in stripping, and word-boundary keyword matching). |
| `stacked_picker` | `true` | Show the stacked 3-option popover above the composer when cycling (`1`/`2`/`3` quick pick). |
| `direct_action_chip` | `true` | Show the clickable `↗ Open <name> · ⌥O` pill for verified local deliverables mentioned in the latest reply. |
| `ghost_dock` | `true` | Enable the global `Option+Shift+G` Multi-Chat Ghost Dock triage palette. |
| `workspace_context` | `true` | Attach a compact lock-free Git repo + last failed command pulse to prompt generation. |
| `show_menubar` | `true` | Show the minimal monochrome `⇥` Menu Bar icon (set `false` to hide completely). |
| `auto_check_updates` | `true` | Quietly check GitHub Releases once every 24h, show a `•` dot on the Menu Bar icon, and offer 1-click **Install Now**. |
| `personalize_style` | `true` | Use your last few locally accepted prompts to match your phrasing brevity/tone (100% local). |
| `paused` | `false` | Pause ghost suggestion generation and overlay display. |
| `disabled_projects` | `[]` | List of project IDs, folder names, or workspace paths (supports `~/`) where ghost suggestions are completely skipped. |
| `agy_bin` | `null` | Optional explicit path to `agy` (also overridable via `AGY_BIN`). |

---

## CLI Commands

```bash
agy-ghost-prompt install                         # Install app bundle, hooks, and LaunchAgent
agy-ghost-prompt uninstall                       # Cleanly remove LaunchAgent, hooks, app, and cache
agy-ghost-prompt update [--check]                # Verify SHA-256 and update to the latest GitHub release
agy-ghost-prompt prefs                           # Open the native Preferences & Stats/Latency window
agy-ghost-prompt dock                            # Open the Multi-Chat Ghost Dock palette (Option+Shift+G)
agy-ghost-prompt stats [--reset]                 # View (or reset) stats, latency percentiles, and learned memory
agy-ghost-prompt status                          # Inspect Accessibility trust, config, composer, and state
agy-ghost-prompt set-test "One" "Two" "Three"    # Push 1–3 test suggestions to the active chat
```

Logs live at `~/.cache/agy-ghost-prompt/daemon.log` and `~/.cache/agy-ghost-prompt/hook.log` (auto-rotated at 512 KB).

---

## Privacy & Security

- Reads only your local `transcript.jsonl` and `~/.gemini/antigravity/conversation_summaries.db` (opened read-only).
- Never modifies or injects code into `Antigravity.app`.
- Never reads or modifies your clipboard.
- Never sends conversation snippets anywhere outside your local `agy` CLI session.
- Recursion-guarded via `AGY_GHOST_PROMPT_INTERNAL=1` so the worker's own `agy` calls never trigger hooks.

---

## Uninstall

```bash
agy-ghost-prompt uninstall
```

Removes the LaunchAgent, the `agy-ghost-prompt` entry in `~/.gemini/config/hooks.json`, `~/Applications/AgyGhostPrompt.app`, `~/.local/bin/agy-ghost-prompt`, and `~/.cache/agy-ghost-prompt`.

---

## Support & License

Released under the [MIT License](LICENSE). If `agy-ghost-prompt` saves you time every day, you are always welcome to [buy me a coffee on Ko-fi](https://ko-fi.com/shaungori). Thank you!
