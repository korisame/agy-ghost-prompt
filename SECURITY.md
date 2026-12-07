# Security Policy

## Trust and Permission Model

`agy-ghost-prompt` runs completely locally on macOS. It requests **macOS Accessibility** permission (`AXIsProcessTrusted`) for a single purpose: positioning native floating AppKit `NSPanel` overlays over the Google Antigravity composer and sending local Unicode key events when you explicitly accept a suggestion.

### What it reads

- Active Antigravity window title and focused composer bounds via `AXUIElement` (scoped strictly to the Antigravity process).
- Sidebar navigation `AXLink` labels inside Antigravity (`AXLandmarkNavigation`) only when you actively press a jump shortcut inside the Multi-Chat Ghost Dock (`Option+Shift+G`).
- Your local `transcript.jsonl` and `~/.gemini/antigravity/conversation_summaries.db`, opened read-only (`SQLITE_OPEN_READ_ONLY`, 50 ms busy timeout).
- Read-only Git status via `git --no-optional-locks` in the active workspace (can be disabled with `"workspace_context": false`).

### What it never does

- Never injects code into, modifies, or patches `Antigravity.app` (or any Electron bundle).
- Never reads, monitors, or mutates your macOS clipboard (`CGEventKeyboardSetUnicodeString` types directly).
- Never inspects password fields, keystrokes in other apps, or non-Antigravity windows.
- Never sends transcripts, diffs, or telemetry to any third-party server. Prompt prediction runs strictly through your already authenticated local `agy` CLI binary, with `AGY_GHOST_PROMPT_INTERNAL=1` set to prevent hook recursion.
- The only optional network request made by the daemon itself is the daily GitHub Releases check against `api.github.com/repos/korisame/agy-ghost-prompt/releases/latest` (disable with `"auto_check_updates": false`).

### Local state files

All state stays on disk under your home directory:

- `~/.config/agy-ghost-prompt/config.json` (settings)
- `~/.cache/agy-ghost-prompt/state.json` (active cached suggestions per conversation)
- `~/.cache/agy-ghost-prompt/stats.json` (usage counters and recent latency samples)
- `~/.cache/agy-ghost-prompt/learning.json` (per-project style anchors and edit diffs)
- `~/.cache/agy-ghost-prompt/{daemon,hook}.log` (auto-rotated at 512 KB)

Run `agy-ghost-prompt uninstall` at any time to remove the LaunchAgent, hook entries, app bundle, and cache directory.

## Reporting a Vulnerability

If you discover a security or privacy issue (for example, an Accessibility scoping leak, command injection via workspace paths, or unexpected data disclosure), please avoid opening a public issue first.

1. Use [GitHub Private Vulnerability Reporting](https://github.com/korisame/agy-ghost-prompt/security/advisories/new) on this repository if enabled, or open a minimal issue asking for a private contact channel without posting exploit details.
2. Include your macOS version, `agy-ghost-prompt status` output (redacting any private paths or conversation titles), and reproduction steps.

Supported versions: latest `v0.5.x` release only.
