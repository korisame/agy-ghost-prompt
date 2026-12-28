#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: scripts/release.sh <tag> [options]

Options:
  --tap-dir <path>   Update Formula/agy-ghost-prompt.rb in local homebrew-tap repo, commit, and push
  --skip-publish     Build and package tarballs + checksums without creating a GitHub Release
  --notarize         Notarize the universal binary zip with xcrun notarytool (requires AGY_GHOST_DEVELOPER_ID and AGY_GHOST_NOTARY_PROFILE)
  --keep-dist        Keep dist/ after completion instead of cleaning up
  -h, --help         Show this help

Environment:
  AGY_GHOST_DEVELOPER_ID     Optional "Developer ID Application: ..." signing identity (hardened runtime + timestamp)
  AGY_GHOST_NOTARY_PROFILE   Keychain profile name for xcrun notarytool (used with --notarize)
EOF
}

if [[ $# -lt 1 ]]; then
  usage >&2
  exit 1
fi

TAG=""
TAP_DIR=""
SKIP_PUBLISH=0
DO_NOTARIZE=0
KEEP_DIST=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --tap-dir)
      if [[ $# -lt 2 ]]; then
        echo "ERROR: --tap-dir requires a path" >&2
        exit 1
      fi
      TAP_DIR="$2"
      shift 2
      ;;
    --skip-publish)
      SKIP_PUBLISH=1
      shift
      ;;
    --notarize)
      DO_NOTARIZE=1
      shift
      ;;
    --keep-dist)
      KEEP_DIST=1
      shift
      ;;
    -*)
      echo "ERROR: unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
    *)
      if [[ -n "$TAG" ]]; then
        echo "ERROR: unexpected extra argument: $1" >&2
        exit 1
      fi
      TAG="$1"
      shift
      ;;
  esac
done

if [[ ! "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.]+)?$ ]]; then
  echo "ERROR: tag must match vX.Y.Z (got: $TAG)" >&2
  exit 1
fi
VERSION="${TAG#v}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

cleanup() {
  if [[ "$KEEP_DIST" -eq 0 ]]; then
    rm -rf "$REPO_ROOT/dist"
  fi
}
trap cleanup EXIT

if [[ -n "$(git status --porcelain)" ]]; then
  echo "ERROR: git working tree is dirty; commit or stash changes first." >&2
  exit 1
fi

CARGO_VER="$(awk -F'"' '/^version = /{print $2; exit}' Cargo.toml)"
if [[ "$CARGO_VER" != "$VERSION" ]]; then
  echo "ERROR: Cargo.toml version ($CARGO_VER) does not match tag version ($VERSION)" >&2
  exit 1
fi

echo "==> Running unit tests and clippy"
cargo test --quiet
cargo clippy --all-targets --locked -- -D warnings

echo "==> Building release binaries (arm64 + x86_64)"
cargo build --release --locked --target aarch64-apple-darwin
cargo build --release --locked --target x86_64-apple-darwin

rm -rf dist
mkdir -p dist/universal dist/arm64

lipo -create \
  target/aarch64-apple-darwin/release/agy-ghost-prompt \
  target/x86_64-apple-darwin/release/agy-ghost-prompt \
  -output dist/universal/agy-ghost-prompt
chmod 0755 dist/universal/agy-ghost-prompt

cp target/aarch64-apple-darwin/release/agy-ghost-prompt dist/arm64/agy-ghost-prompt
chmod 0755 dist/arm64/agy-ghost-prompt

echo "==> Checking for leaked local user paths"
for BIN in dist/universal/agy-ghost-prompt dist/arm64/agy-ghost-prompt; do
  if [[ -n "${HOME:-}" ]]; then
    LEAK_COUNT="$(strings "$BIN" | grep -Fc "$HOME" || true)"
    if [[ "$LEAK_COUNT" -ne 0 ]]; then
      echo "ERROR: $BIN contains $LEAK_COUNT occurrence(s) of \$HOME" >&2
      exit 1
    fi
  fi
done
echo "LEAKED_USER_PATHS=0"

if [[ -n "${AGY_GHOST_DEVELOPER_ID:-}" ]]; then
  echo "==> Signing release binaries with Developer ID"
  for BIN in dist/universal/agy-ghost-prompt dist/arm64/agy-ghost-prompt; do
    codesign --force --options runtime --timestamp --sign "$AGY_GHOST_DEVELOPER_ID" "$BIN"
    codesign --verify --strict "$BIN"
  done
  if [[ "$DO_NOTARIZE" -eq 1 ]]; then
    if [[ -z "${AGY_GHOST_NOTARY_PROFILE:-}" ]]; then
      echo "ERROR: --notarize requires AGY_GHOST_NOTARY_PROFILE" >&2
      exit 1
    fi
    echo "==> Notarizing universal binary"
    NOTARY_ZIP="dist/agy-ghost-prompt-${TAG}-notarize.zip"
    /usr/bin/ditto -c -k --keepParent dist/universal/agy-ghost-prompt "$NOTARY_ZIP"
    xcrun notarytool submit "$NOTARY_ZIP" --keychain-profile "$AGY_GHOST_NOTARY_PROFILE" --wait
    rm -f "$NOTARY_ZIP"
  fi
elif [[ "$DO_NOTARIZE" -eq 1 ]]; then
  echo "ERROR: --notarize requires AGY_GHOST_DEVELOPER_ID" >&2
  exit 1
fi

cp README.md LICENSE dist/universal/
cp README.md LICENSE dist/arm64/

UNIV_TAR="agy-ghost-prompt-${TAG}-macos-universal.tar.gz"
ARM_TAR="agy-ghost-prompt-${TAG}-macos-arm64.tar.gz"

tar -C dist/universal -czf "dist/$UNIV_TAR" agy-ghost-prompt README.md LICENSE
tar -C dist/arm64 -czf "dist/$ARM_TAR" agy-ghost-prompt README.md LICENSE
(cd dist && shasum -a 256 "$UNIV_TAR" "$ARM_TAR" > checksums-sha256.txt)

echo "==> Checksums"
cat dist/checksums-sha256.txt
lipo -info dist/universal/agy-ghost-prompt

UNIV_SHA="$(awk -v f="$UNIV_TAR" '$2 == f {print $1}' dist/checksums-sha256.txt)"
if [[ ! "$UNIV_SHA" =~ ^[0-9a-f]{64}$ ]]; then
  echo "ERROR: failed to read valid SHA-256 for $UNIV_TAR" >&2
  exit 1
fi

NOTES=""
if [[ -f CHANGELOG.md ]]; then
  NOTES="$(awk -v tag="$TAG" '
    $0 ~ "^## \\[" tag "\\]" { capture=1; next }
    capture && /^## \[/ { exit }
    capture { print }
  ' CHANGELOG.md | sed -e '/./,$!d')"
fi
if [[ -z "$NOTES" ]]; then
  PREV_TAG="$(git tag --sort=-v:refname | grep -Fxv "$TAG" | head -n 1 || true)"
  if [[ -n "$PREV_TAG" ]]; then
    NOTES="$(git log --no-merges --pretty=format:"- %s (%h)" "${PREV_TAG}..${TAG}")"
  else
    NOTES="Release $TAG"
  fi
fi
printf '%s\n' "$NOTES" > dist/release-notes.md

if [[ "$SKIP_PUBLISH" -eq 1 ]]; then
  echo "==> Skipping GitHub Release publish (--skip-publish)"
  exit 0
fi

echo "==> Publishing GitHub Release $TAG"
if gh release view "$TAG" >/dev/null 2>&1; then
  gh release upload "$TAG" "dist/$UNIV_TAR" "dist/$ARM_TAR" dist/checksums-sha256.txt --clobber
  gh release edit "$TAG" --notes-file dist/release-notes.md
else
  gh release create "$TAG" "dist/$UNIV_TAR" "dist/$ARM_TAR" dist/checksums-sha256.txt \
    --title "$TAG" \
    --notes-file dist/release-notes.md
fi

if [[ -n "$TAP_DIR" ]]; then
  FORMULA="$TAP_DIR/Formula/agy-ghost-prompt.rb"
  if [[ ! -f "$FORMULA" ]]; then
    echo "ERROR: formula not found at $FORMULA" >&2
    exit 1
  fi
  echo "==> Updating Homebrew tap ($FORMULA)"
  /usr/bin/python3 - "$FORMULA" "$TAG" "$VERSION" "$UNIV_SHA" <<'PY'
import re, sys
path, tag, ver, sha = sys.argv[1:]
with open(path, 'r', encoding='utf-8') as f:
    src = f.read()
src2, n1 = re.subn(
    r'url "https://github\.com/korisame/agy-ghost-prompt/releases/download/[^"]+"',
    f'url "https://github.com/korisame/agy-ghost-prompt/releases/download/{tag}/agy-ghost-prompt-{tag}-macos-universal.tar.gz"',
    src,
    count=1,
)
src2, n2 = re.subn(r'version "[^"]+"', f'version "{ver}"', src2, count=1)
src2, n3 = re.subn(r'sha256 "[0-9a-f]{64}"', f'sha256 "{sha}"', src2, count=1)
src2, n4 = re.subn(r'assert_match "[^"]+"', f'assert_match "{ver}"', src2, count=1)
if (n1, n2, n3, n4) != (1, 1, 1, 1):
    raise SystemExit(f"Unexpected formula substitution counts: {(n1, n2, n3, n4)}")
with open(path, 'w', encoding='utf-8') as f:
    f.write(src2)
PY
  (
    cd "$TAP_DIR"
    git add Formula/agy-ghost-prompt.rb
    git commit -m "agy-ghost-prompt $VERSION"
    git push origin main
  )
fi

echo "==> Done: $TAG (universal sha256=$UNIV_SHA)"
