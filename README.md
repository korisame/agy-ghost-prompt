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

- **2–3 ranked suggestions with instant cycling**: generates up to 3 distinct follow-ups in one `--json-schema` call (`1/3 · ⇥ Tab`, or compact `1/3 ⇥` on narrow split panes). Press **`Shift+Tab`** or **`↓` / `↑`** to cycle, **`Tab`** (or `→`) to insert, **`Backspace`** to restore ghost text when cleared back to empty, or **`Option+Tab`** to insert and send in one keystroke.
- **Fish-shell inline typing completion**: start typing a prefix of any of the current chat's suggestions (1+ characters) or your recent accepted prompts (3+ characters) and the remaining suffix stays ghosted right after your cursor; hit `Tab` (or `Option+Tab`) to finish the line without re-inserting what you already typed.
- **Workspace and Git pulse (lock-free)**: attaches a compact snapshot of your active Git repo (branch, commits ahead/behind, dirty filenames via `git --no-optional-locks`) plus any unresolved command failure from the latest turn so suggestions reference exact modified files and real errors instead of generic placeholders.
- **Zero-polling, 0.0% idle CPU**: driven entirely by native macOS `AXObserver` (`AXFocusedUIElementChanged`, `AXTitleChanged`, `AXValueChanged`, `AXWindowMoved`, `AXWindowResized`), `NSWorkspace` activation/Space/wake notifications, and a kernel `kqueue` directory watcher.
- **Native macOS UI**: click-through Cocoa `NSPanel` with a 120ms fade-in, transparent inline suffix alignment via macOS Accessibility caret bounds, multi-monitor and HiDPI coordinate mapping, automatic Light/Dark mode sync, and a monochrome **Menu Bar icon** with a quiet daily release check (`•` update dot + one-click **Install Now** upgrade for both Homebrew and standalone installs, plus live feature/model/theme/accept-key switchers and local stats).
- **Fast (~1.5–2s) and sleep/wake resilient**: keeps a warm `agy --input-format stream-json` process (default `gemini-4-hydrogen-low`) behind a local Unix socket with per-request `req_id` correlation, 60-minute warm retention, and proactive background pre-warming on macOS wake.
- **Clipboard-free insertion**: uses `CGEventKeyboardSetUnicodeString` to insert text directly into Electron/React without touching your clipboard or clipboard history.
- **Instant language switching and local style matching**: anchors on your latest user message so switching languages (e.g. English/Italian) flips on turn 1, and optionally uses your last few locally accepted prompts to match your phrasing brevity (100% local, zero cloud telemetry).
- **Per-conversation isolation**: resolves exact conversation titles from Antigravity's WAL-mode `conversation_summaries.db` (via native `libsqlite3` FFI with busy retries, LS RPC fallback, post-generation re-checks, and foreign-title guards), correlates every worker turn with a unique `req_id`, and skips subagent turns so concurrent chats stay isolated.
- **Space, focus, and update safe**: checks `CGWindowListCopyWindowInfo` z-order (never floats over other apps or Spaces), hides while running, auto-rotates logs at 512 KB, and never touches `/Applications/Antigravity.app`.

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
Downloads the signed-ready universal binary (`arm64` + `x86_64`) from [Release `v0.4.3`](https://github.com/korisame/agy-ghost-prompt/releases/tag/v0.4.3) and runs `install`:

```bash
curl -fsSL https://github.com/korisame/agy-ghost-prompt/releases/download/v0.4.3/agy-ghost-prompt-v0.4.3-macos-universal.tar.gz \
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
| `Option+Tab` | Insert the highlighted follow-up **and send immediately** (`accept_and_send`) |
| `Shift+Tab` or `↓` | Cycle to next suggestion (`1/3 → 2/3 → 3/3`) |
| `↑` | Cycle to previous suggestion |
| `Esc` | Dismiss suggestion for the current turn (or current inline prefix) |
| Matching prefix | Keeps ghost-completing the remaining suffix inline (press `Tab` to finish) |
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
| `inline_completion` | `true` | Keep Fish-shell style inline suffix completion active while typing a matching prefix. |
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
agy-ghost-prompt stats [--reset]                 # View local acceptance rate, avg latency, and style anchors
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
