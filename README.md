<p align="center">
  <img src="assets/AppIcon.png" alt="AgyGhostPrompt app icon" width="92" height="92" />
</p>

<h1 align="center">agy-ghost-prompt</h1>

<p align="center">
  Native macOS <code>Tab</code>-to-accept ghost follow-up prompts, multi-chat triage, and zero-turn file opening for <strong>Google Antigravity</strong>.<br />
  Built in pure Rust + AppKit. <strong>0.0% idle CPU</strong>. Zero Electron patching.
</p>

<p align="center">
  <a href="https://github.com/korisame/agy-ghost-prompt/actions/workflows/ci.yml"><img src="https://github.com/korisame/agy-ghost-prompt/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/korisame/agy-ghost-prompt/releases/latest"><img src="https://img.shields.io/github/v/release/korisame/agy-ghost-prompt" alt="Latest Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License" /></a>
  <a href="https://korisame.github.io/agy-ghost-prompt/"><img src="https://img.shields.io/badge/site-GitHub%20Pages-0ea5e9" alt="Landing Page" /></a>
  <a href="https://ko-fi.com/shaungori"><img src="https://img.shields.io/badge/Ko--fi-Buy%20me%20a%20coffee-FF5E5B?logo=ko-fi&logoColor=white" alt="Ko-fi" /></a>
</p>

![Live v0.5 showcase: Ghost Dock multi-chat triage, Direct Action Chip, smart inline completion, stacked 3-option popover, and native latency stats](assets/demo.gif)

```bash
brew install korisame/tap/agy-ghost-prompt
agy-ghost-prompt install
```

*(Requires macOS 13+, the [Antigravity CLI (`agy`)](https://antigravity.google/cli/install.sh), and Accessibility permission for `AgyGhostPrompt`. See [Quick Install](#quick-install) for prebuilt archives or source builds, or browse the [project site](https://korisame.github.io/agy-ghost-prompt/).)*

---

## Real dogfooded metrics

Measured across daily local use before tagging `v0.5.2` (no cloud telemetry, recorded locally in `~/.cache/agy-ghost-prompt/stats.json`):

| Metric | Value | Notes |
| --- | --- | --- |
| Turns generated | `342` | Real daily conversations (`Stop` hook -> warm `agy` pool) |
| Acceptance rate | `26.9%` (`49 / 182`) | Plus `45` cycled and `2` explicitly dismissed |
| Idle CPU | `0.0%` | Driven by `AXObserver`, `NSWorkspace`, `kqueue`, and `Condvar::wait` |
| Generation latency | `5.36s` avg | Local `agy` CLI `stream-json` warm pool (`p50` `6.21s`, `p95` `11.53s`) |
| Direct Action Chip | `< 5 ms` | Pure-Rust local file verification, zero AI turns |
| Universal binary | `3.7 MB` (`2.3 MB` `.tar.gz`) | `arm64` + `x86_64` (`1.8 MB` / `1.1 MB` `arm64`), includes embedded `AppIcon.icns` |
| Automated tests | `54` passing | `cargo test` + `clippy --all-targets -- -D warnings` on CI |

---

## v0.5 visual tour

<table>
  <tr>
    <td width="50%">
      <img src="assets/screenshot-dock.png" alt="Multi-Chat Ghost Dock palette showing 6 ready Antigravity chats" />
      <p align="center"><strong>Multi-Chat Ghost Dock (<code>Option+Shift+G</code>)</strong><br />Triage up to 9 ready conversations from any macOS app.</p>
    </td>
    <td width="50%">
      <img src="assets/screenshot-popover.png" alt="Stacked 3-option popover floating above the Antigravity composer" />
      <p align="center"><strong>Stacked 3-Option Popover (<code>Shift+Tab</code> / <code>1-3</code>)</strong><br />Inspect all ranked follow-ups at once and pick by key or click.</p>
    </td>
  </tr>
  <tr>
    <td width="50%">
      <img src="assets/screenshot-action-chip.png" alt="Direct Action Chip pill and smart inline mid-sentence completion" />
      <p align="center"><strong>Direct Action Chip (<code>Option+O</code>) + Smart Inline</strong><br />Open verified local deliverables with 0 AI turns and complete mid-sentence.</p>
    </td>
    <td width="50%">
      <img src="assets/screenshot-prefs.png" alt="Native AppKit Preferences and Stats window with 48-run latency bar chart" />
      <p align="center"><strong>Native Preferences &amp; Latency Chart</strong><br />4 KPI cards, 48-run color-coded bar chart, local edit lessons, live toggles.</p>
    </td>
  </tr>
</table>

---

## How it compares

| Capability | Antigravity stock | Codex / Claude Desktop | Antigravity + `agy-ghost-prompt` |
| --- | :---: | :---: | :---: |
| Inline `Tab` ghost follow-up | No | Yes | Yes (`1-3` ranked options) |
| Stacked 3-option popover (`1`/`2`/`3`) | No | No | Yes |
| Mid-sentence & word-by-word (`Option+→`) | No | No | Yes (skips conversational lead-ins) |
| Direct Action Chip (`Option+O`, 0 AI turns) | No | No | Yes (`< 5 ms` local file detection) |
| Global Multi-Chat Ghost Dock (`Option+Shift+G`) | No | No | Yes (verified sidebar switch + paste) |
| On-device edit learning (`learning.json`) | No | No | Yes (per-project, IT/EN separated) |
| Lock-free Git + failed command context | No | Partial | Yes (`git --no-optional-locks`) |
| Native latency chart & live toggles | No | No | Yes (AppKit `NSBezierPath`) |
| Zero Electron patching / `0.0%` idle CPU | Native | Native | Yes (official hooks + `AXUIElement`) |

---

## Features

- **2-3 ranked follow-ups + stacked 3-option popover**: generates up to 3 distinct next prompts in one `--json-schema` call (`1/3 · ⇥ Tab`, or compact `1/3 ⇥` on narrow split panes). Press **`Shift+Tab`** or **`↓` / `↑`** to open all 3 rows above the composer, **`1`/`2`/`3`** (or click) to pick immediately, **`Tab`** to insert, **`Option+→`** to accept one word at a time, **`Backspace`** to restore after clearing, or **`Option+Tab`** to insert and send.
- **Smart inline typing completion**: start typing a prefix (`1+` chars), skip common English or Italian lead-ins like `"Great, "` or `"Perfetto, "` (`2+` chars), or match any mid-sentence keyword at a word boundary (`3+` chars) across current suggestions and recent accepted prompts. The remaining suffix stays ghosted flush with your caret.
- **Direct Action Chip (`Option+O`, zero AI turns)**: scans the latest assistant reply for verified existing local deliverables (export folders, PDFs, Keynote/PPTX decks, HTML reports, images, 3D models, archives), skipping plain source files, empty folders, and build/cache dirs like `target/` or `node_modules/`. Renders a clickable `↗ Open <name> · ⌥O` pill within milliseconds, automatically offset above the stacked popover so they never overlap.
- **Multi-Chat Ghost Dock (`Option+Shift+G`)**: global Raycast-style AppKit palette listing up to 9 ready conversations across your workspace with live renamed titles from SQLite (`↑↓` select, `←→` cycle per chat, `Return` verify title/`conversation_id` and paste via sidebar `AXPress`, `Option+Return` paste and send, `Tab` jump only, `1-9` quick pick, `Option+O` open deliverable, `Option+P` Preferences).
- **Parallel 2-slot warm worker pool + instant cancel**: runs a dedicated socket accept thread feeding a 2-slot `Condvar` pool behind `worker.sock`. Slot 0 pre-warms at login; single jobs always route to an already-warm idle slot, while slot 1 spawns on demand when multiple chats finish concurrently. Queue deduplication drops superseded pending turns, and `PreInvocation` cancels in-flight generations within ~150 ms.
- **Self-learning local loop (100% on-device)**: saves per-project, language-separated style anchors in `~/.cache/agy-ghost-prompt/learning.json`, records diffs between what you accepted with `Tab` and what you actually sent, avoids dismissed phrasings, and passes lightweight hints of 3 recent active chat titles.
- **Workspace and Git pulse (lock-free)**: attaches active Git branch, ahead/behind counts, dirty filenames via `git --no-optional-locks`, and any unresolved non-zero command exit from the latest turn.
- **Native Preferences & Latency Chart (`agy-ghost-prompt prefs`)**: two-tab native macOS window (**Stats & Latency** + **Settings**) accessible from the Menu Bar, CLI, or Ghost Dock (`Option+P`), even when the Menu Bar icon is hidden.
- **Native macOS app icon**: bundles `AppIcon.icns` inside `~/Applications/AgyGhostPrompt.app` so System Settings Accessibility and Finder display a proper icon instead of a generic placeholder.
- **Zero-polling, 0.0% idle CPU**: driven strictly by macOS `AXObserver` (with post-reboot cold-launch backoff re-arm), `NSWorkspace` activation/Space/wake notifications, and kernel `kqueue`.
- **Per-conversation isolation & clipboard-free insertion**: resolves renamed chats by exact `conversation_id` via WAL-mode `conversation_summaries.db` (50 ms read-only timeout, cached by `.db` and `.db-wal` file stamps), enforces per-request `req_id` correlation, skips subagents, and types directly via `CGEventKeyboardSetUnicodeString`.

---

## Architecture

```text
Antigravity turn ends
        │
        ▼
  Stop hook (~2 ms) ──► Pure-Rust deliverable scan (< 5 ms) ──► Direct Action Chip (⌥O)
        │
        ▼
  Unix socket (~/.cache/agy-ghost-prompt/worker.sock)
  • Queue dedupe by conversation_id
  • Instant cancel (~150 ms) when PreInvocation fires
        │
        ▼
  2-slot Condvar worker pool (warm-slot routing, 0.0% idle CPU)
  • slot[0]: pre-warmed `agy --input-format stream-json` + `--json-schema` (20s warm timeout)
  • slot[1]: spawns on demand for concurrent chats (30s cold timeout)
  • Context: transcript tail + lock-free Git pulse + local `learning.json` anchors/edits
        │
        ▼
  ~/.cache/agy-ghost-prompt/state.json (top 3 ranked + actions + req_id verified)
        │
  kernel kqueue wakeup (no polling loop)
        │
        ▼
  AgyGhostPrompt.app (LSUIElement, AppKit NSPanel + AXObserver + CGEventTap)
  • Inline ghost text + smart mid-sentence suffix + `Option+→` word accept
  • Stacked 3-option popover (`Shift+Tab` / `↓` / `↑` / `1-3`)
  • Global Multi-Chat Ghost Dock (`Option+Shift+G`, sidebar AXPress + title verify)
  • Direct Unicode insertion via CGEventKeyboardSetUnicodeString (clipboard untouched)
  • Native Preferences & 48-run Latency Chart (`agy-ghost-prompt prefs` / `⌥P`)
```

---

## Why macOS Accessibility?

macOS groups reading focused UI element geometry and posting local synthetic keyboard events under **Privacy & Security -> Accessibility**. `agy-ghost-prompt` uses this permission strictly for Antigravity:

- Locates the focused composer bounding box so the transparent `NSPanel` aligns pixel-for-pixel.
- Presses sidebar `AXLink` items only when you actively confirm a jump in Ghost Dock (`Option+Shift+G`).
- Inserts accepted suggestions with `CGEventKeyboardSetUnicodeString` without touching your clipboard.

It **never** patches `Antigravity.app`, **never** reads passwords or other apps' keystrokes, and **never** sends data anywhere outside your local `agy` CLI session. Read the full trust boundary in [SECURITY.md](SECURITY.md).

---

## Requirements

- **macOS 13+** (Apple Silicon or Intel)
- **Google Antigravity** desktop app
- **Antigravity CLI (`agy`)**, installed via:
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

### Option B: Prebuilt macOS Universal Binary (no Rust needed)
Downloads the universal binary (`arm64` + `x86_64`) from [Release `v0.5.3`](https://github.com/korisame/agy-ghost-prompt/releases/tag/v0.5.3) and runs `install`:

```bash
curl -fsSL https://github.com/korisame/agy-ghost-prompt/releases/download/v0.5.3/agy-ghost-prompt-v0.5.3-macos-universal.tar.gz \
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
1. Packages `~/Applications/AgyGhostPrompt.app` (`LSUIElement`, no Dock icon, embedded `AppIcon.icns`) and uses Homebrew's stable symlink directly when installed via `brew` (or writes `~/.local/bin/agy-ghost-prompt` otherwise).
2. Auto-detects any local Apple Development / Developer ID codesigning certificate in your Keychain so future upgrades keep Accessibility trust intact (falls back to ad-hoc signing otherwise).
3. Safely merges the `agy-ghost-prompt` `Stop` and `PreInvocation` entries into `~/.gemini/config/hooks.json` without touching other hooks.
4. Installs and starts a LaunchAgent (`~/Library/LaunchAgents/com.agy-ghost-prompt.daemon.plist`) and opens **System Settings -> Privacy & Security -> Accessibility**.

### One-time macOS permission
In **System Settings -> Privacy & Security -> Accessibility**, enable **`AgyGhostPrompt`** (toggle **ON**).
Then restart the LaunchAgent once if it was already waiting:
```bash
launchctl kickstart -k gui/$(id -u)/com.agy-ghost-prompt.daemon
```

---

## Keyboard Shortcuts

| Key | Action |
| --- | --- |
| `Tab` (or `→` if configured) | Insert the highlighted follow-up into the composer (does not auto-send) |
| `Option+→` | Accept **one word at a time** (empty composer and inline completion modes) |
| `Option+Tab` | Insert the highlighted follow-up **and send immediately** (`accept_and_send`) |
| `Shift+Tab` or `↓` / `↑` | Cycle suggestions and reveal the **stacked 3-option popover** |
| `1` / `2` / `3` | Instant-pick a suggestion while the stacked popover is open on an empty composer |
| `Option+O` | Open the active **Direct Action Chip** file or folder directly in macOS (0 AI turns) |
| `Option+Shift+G` | Toggle the **Multi-Chat Ghost Dock** triage palette from any app |
| `Esc` | Dismiss suggestion for the current turn (or current inline prefix / Dock) |
| Prefix or keyword | Keep ghost-completing inline (skips `"Great, "` / `"Perfetto, "` and matches word boundaries) |
| `Backspace` to empty | Restore the active turn's ghost prompt immediately |

---

## Configuration

Zero config is required. Edit via `agy-ghost-prompt prefs`, the Menu Bar icon, or `~/.config/agy-ghost-prompt/config.json` (hot-reloaded live via `kqueue`, no restart needed):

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
| `model` | `"gemini-4-hydrogen-low"` | Any model from `agy models` (for example `gpt-oss-120b-medium`, `gemini-4-carbon-low`). Also overridable via `AGY_GHOST_MODEL`. |
| `theme` | `"auto"` | `"auto"` (follows macOS appearance), `"dark"`, or `"light"`. |
| `max_chars` | `110` | Maximum suggestion length before truncation (`30` to `300`). |
| `max_age_secs` | `604800` | Seconds before unused cached suggestions expire (default: 7 days; cleared when you reply, accept, or dismiss). |
| `accept_key` | `"tab"` | Key used to accept the ghost prompt: `"tab"`, `"right"` (Right Arrow), or `"both"`. |
| `accept_and_send` | `true` | Enable `Option+Tab` to insert and immediately send the suggestion. |
| `inline_completion` | `true` | Smart inline suffix completion while typing (prefix, lead-in stripping, and word-boundary keyword matching). |
| `stacked_picker` | `true` | Show the stacked 3-option popover above the composer when cycling (`1`/`2`/`3` quick pick). |
| `direct_action_chip` | `true` | Show the clickable `↗ Open <name> · ⌥O` pill for verified local deliverables mentioned in the latest reply. |
| `ghost_dock` | `true` | Enable the global `Option+Shift+G` Multi-Chat Ghost Dock triage palette. |
| `workspace_context` | `true` | Attach a compact lock-free Git repo and last failed command pulse to prompt generation. |
| `show_menubar` | `true` | Show the minimal monochrome `⇥` Menu Bar icon (set `false` to hide completely). |
| `auto_check_updates` | `true` | Quietly check GitHub Releases once every 24h, show a `•` dot on the Menu Bar icon, and offer 1-click **Install Now**. |
| `personalize_style` | `true` | Use locally accepted prompts and edit diffs (`learning.json`) to match your phrasing brevity and tone. |
| `paused` | `false` | Pause ghost suggestion generation and overlay display. |
| `disabled_projects` | `[]` | List of project IDs, folder names, or workspace paths (supports `~/`) where suggestions are skipped. |
| `agy_bin` | `null` | Optional explicit path to `agy` (also overridable via `AGY_BIN`). |

---

## CLI Commands

```bash
agy-ghost-prompt install                         # Install app bundle, icon, hooks, and LaunchAgent
agy-ghost-prompt uninstall                       # Cleanly remove LaunchAgent, hooks, app, and cache
agy-ghost-prompt update [--check]                # Verify SHA-256 and update to the latest GitHub release
agy-ghost-prompt prefs                           # Open the native Preferences & Stats/Latency window
agy-ghost-prompt dock                            # Open the Multi-Chat Ghost Dock palette (Option+Shift+G)
agy-ghost-prompt stats [--reset]                 # View (or reset) stats, latency percentiles, and learned memory
agy-ghost-prompt status                          # Inspect Accessibility trust, config, composer, and state
agy-ghost-prompt set-test "One" "Two" "Three"    # Push 1 to 3 test suggestions to the active chat
```

Logs live at `~/.cache/agy-ghost-prompt/daemon.log` and `~/.cache/agy-ghost-prompt/hook.log` (auto-rotated at 512 KB).

---

## Uninstall

```bash
agy-ghost-prompt uninstall
```

Removes the LaunchAgent, the `agy-ghost-prompt` entry in `~/.gemini/config/hooks.json`, `~/Applications/AgyGhostPrompt.app`, `~/.local/bin/agy-ghost-prompt`, and `~/.cache/agy-ghost-prompt`.

---

## Support & License

Released under the [MIT License](LICENSE). Questions and ideas are welcome in [GitHub Discussions](https://github.com/korisame/agy-ghost-prompt/discussions). If `agy-ghost-prompt` saves you time each day, you can [buy me a coffee on Ko-fi](https://ko-fi.com/shaungori).
