#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "agy-ghost-prompt currently supports macOS only." >&2
  exit 1
fi

if ! command -v cargo >/dev/null 2>&1; then
  echo "Rust toolchain (cargo) is required. Install via https://rustup.rs" >&2
  exit 1
fi

if ! command -v agy >/dev/null 2>&1 && [[ ! -x "${HOME}/.local/bin/agy" ]]; then
  echo "Warning: Antigravity CLI (agy) not found in PATH or ~/.local/bin/agy."
  echo "Install it with: curl -fsSL https://antigravity.google/cli/install.sh | bash"
fi

echo "Building agy-ghost-prompt (release)..."
cargo build --release

echo "Installing app bundle, hooks, and LaunchAgent..."
./target/release/agy-ghost-prompt install
