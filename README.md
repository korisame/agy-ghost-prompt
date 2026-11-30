# agy-ghost-prompt

Codex / Claude-style **`Tab`-to-accept ghost follow-up prompts** for the **Google Antigravity** macOS desktop app — built in native Rust + AppKit without patching or re-signing Antigravity.

### Before pressing `Tab` (ghost suggestion inside empty composer)
![Ghost prompt overlay inside Antigravity](assets/demo-ghost.png)

### After pressing `Tab` (inserted natively, clipboard untouched, ready to edit or send)
![Prompt accepted after pressing Tab](assets/demo-accepted.png)

---

## Why

Both Codex and Claude desktop apps predict your most likely next prompt in subtle grey ghost text inside the empty composer so you can press `Tab` to insert it. Google Antigravity doesn't have this built in yet.

`agy-ghost-prompt` adds it cleanly using Antigravity's official lifecycle hooks (`Stop` + `PreInvocation`), a pre-warmed `agy` CLI `stream-json` worker, and a tiny native macOS overlay daemon (~600 KB Rust binary, zero Dock icon).

## Features

- **Native look & feel** — seamless click-through Cocoa `NSPanel` aligned pixel-for-pixel over Antigravity's composer (`Ask anything...`), automatically syncing with macOS Light/Dark mode.
- **Fast (~1.5–2s) & zero extra API keys** — keeps a warm `agy --input-format stream-json` process (default `gemini-4-hydrogen-low`) behind a local Unix socket so it reuses your existing Antigravity login and prompt cache.
- **Clipboard-free `Tab` insertion** — uses `CGEventKeyboardSetUnicodeString` to insert text directly into Electron/React without touching your clipboard or clipboard history.
- **Language-aware** — matches the language you use in each chat (e.g. English, Italian, Spanish, etc.) by anchoring on your recent user turns, even if code or assistant replies mix languages.
- **Per-conversation isolation** — resolves exact conversation titles directly from Antigravity's local `conversation_summaries.db` (via native `libsqlite3` FFI, immune to `~/.sqliterc`) and skips subagent turns so concurrent chats never cross-contaminate.
- **Space & focus safe** — checks `CGWindowListCopyWindowInfo` z-order (never floats over other apps/Spaces), hides immediately while you type, hides when an agent is running (`PreInvocation` + toolbar `Cancel` detection), and ignores `Tab` if another field or menu is focused.
- **Update-proof** — never touches `/Applications/Antigravity.app`.

---

## Architecture

```text
Antigravity turn ends
        │
        ▼
  Stop hook (~2ms) ──► Unix socket (~/.cache/agy-ghost-prompt/worker.sock)
                                │
                                ▼
                   Warm `agy` stream-json worker (gemini-4-hydrogen-low)
                                │  (~1.5–2s, prompt-cached)
                                ▼
                   ~/.cache/agy-ghost-prompt/state.json (keyed by chat title)
                                │
                                ▼
            AgyGhostPrompt.app daemon (AppKit NSPanel + CGEventTap)
              • Shows light-grey ghost text + `⇥ Tab` over empty composer
              • Tab → inserts text via Unicode CGEvent (clipboard untouched)
              • Esc → dismisses   |   Typing → hides immediately
              • PreInvocation hook / Enter → clears while agent is running
```

---

## Requirements

- **macOS** (Apple Silicon or Intel)
- **Google Antigravity** desktop app
- **Antigravity CLI (`agy`)** — install with:
  ```bash
  curl -fsSL https://antigravity.google/cli/install.sh | bash
  ```
- **Rust toolchain** (`cargo`) to build from source

---

## Quick Install

```bash
git clone https://github.com/korisame/agy-ghost-prompt.git
cd agy-ghost-prompt
./install.sh
```

What `./install.sh` (which runs `cargo build --release` + `agy-ghost-prompt install`) does:
1. Installs `~/.local/bin/agy-ghost-prompt` and packages `~/Applications/AgyGhostPrompt.app` (`LSUIElement`, no Dock icon).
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

## Configuration

Zero config is required. To customize, create `~/.config/agy-ghost-prompt/config.json` (reloaded live by the daemon — no restart needed):

```json
{
  "model": "gemini-4-hydrogen-low",
  "theme": "auto",
  "max_chars": 110,
  "max_age_secs": 1800,
  "accept_key": "tab",
  "disabled_projects": ["private-repo", "~/work/sensitive"]
}
```

| Field | Default | Description |
| --- | --- | --- |
| `model` | `"gemini-4-hydrogen-low"` | Any model from `agy models` (e.g. `gpt-oss-120b-medium`, `gemini-4-carbon-low`). Also overridable via `AGY_GHOST_MODEL`. |
| `theme` | `"auto"` | `"auto"` (follows macOS appearance), `"dark"`, or `"light"`. |
| `max_chars` | `110` | Maximum suggestion length before truncation. |
| `max_age_secs` | `1800` | Seconds before unused cached suggestions expire. |
| `accept_key` | `"tab"` | Key used to accept the ghost prompt: `"tab"`, `"right"` (Right Arrow), or `"both"`. |
| `disabled_projects` | `[]` | List of project IDs, folder names, or workspace paths (supports `~/`) where ghost suggestions are completely skipped. |
| `agy_bin` | `null` | Optional explicit path to `agy` (also overridable via `AGY_BIN`). |

---

## CLI Commands

```bash
agy-ghost-prompt install       # Install app bundle, hooks, and LaunchAgent
agy-ghost-prompt uninstall     # Cleanly remove LaunchAgent, hooks, app, and cache
agy-ghost-prompt status        # Inspect Accessibility trust, composer rect, and state
agy-ghost-prompt set-test "…"  # Push a manual test suggestion to the active chat
```

Logs live at `~/.cache/agy-ghost-prompt/daemon.log` and `~/.cache/agy-ghost-prompt/hook.log`.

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

## License

[MIT](LICENSE)
