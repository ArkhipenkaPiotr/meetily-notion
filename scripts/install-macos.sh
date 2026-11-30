#!/usr/bin/env bash
# Build Meetily from this checkout and install it (macOS, Apple Silicon).
#
#   ./scripts/install-macos.sh            build and install to /Applications
#   ./scripts/install-macos.sh --open     ...and launch it afterwards
#   MEETILY_INSTALL_DIR=~/Applications ./scripts/install-macos.sh
#
# The first build takes 10-20 minutes (Rust, whisper.cpp, ONNX Runtime).
# Later runs reuse the build cache. Re-run after `git pull` to update.
set -euo pipefail

TARGET="aarch64-apple-darwin"
APP_NAME="Meetily - Actually Free.app"
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_DIR="${MEETILY_INSTALL_DIR:-/Applications}"
OPEN_AFTER=false
[[ "${1:-}" == "--open" ]] && OPEN_AFTER=true

die() { echo "❌ $*" >&2; exit 1; }
step() { echo; echo "→ $*"; }

# ---- Requirements ---------------------------------------------------------
[[ "$(uname -s)" == "Darwin" ]] || die "This script builds the macOS app; run it on a Mac."
[[ "$(uname -m)" == "arm64" ]] || die "An Apple Silicon Mac (M1 or newer) is required."
python3 - "$(sw_vers -productVersion)" <<'PY' || die "macOS 14.2 or newer is required."
import sys
parts = [int(p) for p in sys.argv[1].split(".")] + [0, 0]
sys.exit(0 if tuple(parts[:2]) >= (14, 2) else 1)
PY

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
missing=()
xcode-select -p >/dev/null 2>&1 || missing+=("Xcode Command Line Tools:  xcode-select --install")
command -v rustup >/dev/null || missing+=("Rust:  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh")
command -v node >/dev/null || missing+=("Node.js:  brew install node")
command -v pnpm >/dev/null || missing+=("pnpm:  brew install pnpm")
command -v cmake >/dev/null || missing+=("CMake:  brew install cmake")
if (( ${#missing[@]} > 0 )); then
    echo "Install these first (Homebrew: https://brew.sh), then run this script again:"
    printf '  • %s\n' "${missing[@]}"
    exit 1
fi
node_major="$(node -p 'process.versions.node.split(".")[0]')"
(( node_major >= 20 )) || die "Node.js 20 or newer is required (found $(node -v)). Run: brew upgrade node"
command -v claude >/dev/null || echo "ℹ️  Claude Code CLI not found. It is optional, but summaries with your Claude subscription need it (then run: claude auth login)."

cd "$REPO_DIR"
# rust-toolchain.toml pins the compiler (newer Cargo breaks tauri-build 2.6).
TOOLCHAIN="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' rust-toolchain.toml)"
[[ -n "$TOOLCHAIN" ]] || die "rust-toolchain.toml has no channel."
step "Preparing Rust $TOOLCHAIN"
rustup toolchain install "$TOOLCHAIN" --profile minimal --component rustfmt --target "$TARGET"

# ---- Build ----------------------------------------------------------------
step "Installing frontend dependencies"
(cd frontend && pnpm install --frozen-lockfile)

step "Building the local-AI helper (llama-helper)"
# Local GGUF inference needs no HTTPS; skip llama.cpp's optional OpenSSL use.
CMAKE_DISABLE_FIND_PACKAGE_OpenSSL=TRUE cargo build --release --package llama-helper --target "$TARGET" --features metal
mkdir -p frontend/src-tauri/binaries
cp "target/$TARGET/release/llama-helper" "frontend/src-tauri/binaries/llama-helper-$TARGET"
chmod +x "frontend/src-tauri/binaries/llama-helper-$TARGET"

step "Building the app (the first build takes a while)"
(cd frontend && pnpm exec tauri build --target "$TARGET" --bundles app)
APP_SRC="$REPO_DIR/target/$TARGET/release/bundle/macos/$APP_NAME"
[[ -d "$APP_SRC" ]] || die "The build finished but $APP_SRC is missing."

# ---- Install --------------------------------------------------------------
step "Installing to $INSTALL_DIR"
# Quit only the copy being replaced, not a Meetily running from elsewhere.
running_here() {
    local pid
    for pid in $(pgrep -x meetily || true); do
        [[ "$(ps -o comm= -p "$pid")" == "$INSTALL_DIR/$APP_NAME/"* ]] && return 0
    done
    return 1
}
if running_here; then
    osascript -e 'quit app "Meetily - Actually Free"' >/dev/null 2>&1 || true
    for _ in $(seq 1 15); do running_here || break; sleep 1; done
fi
mkdir -p "$INSTALL_DIR"
if [[ -d "$INSTALL_DIR/$APP_NAME" ]]; then
    rm -rf "${INSTALL_DIR:?}/$APP_NAME"
fi
ditto "$APP_SRC" "$INSTALL_DIR/$APP_NAME"

echo
echo "✅ Installed: $INSTALL_DIR/$APP_NAME"
echo
echo "First launch (see README → Install on macOS from source):"
echo "  1. Allow Microphone and System Audio Recording when macOS asks."
echo "  2. Let the speech model download. If Claude Code is signed in, press"
echo "     \"Use Claude Code\" to skip the local summary model."
echo "  3. Settings → Notion: paste a token, Find projects, Choose database."
echo "  4. Settings → Meeting detection: turn it on."
$OPEN_AFTER && open "$INSTALL_DIR/$APP_NAME"
exit 0
