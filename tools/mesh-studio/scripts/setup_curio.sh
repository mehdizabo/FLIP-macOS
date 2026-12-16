#!/usr/bin/env bash
# Build the pinned CurioMesh standalone binary and install it for mesh-studio.
#
#   scripts/setup_curio.sh
#
# What it does:
#   1. checks out CurioCrafter/CurioMesh at CURIO_SHA (the standalone branch
#      commit mesh-studio was tested with),
#   2. builds standalone/ with `cargo build --release --locked` (the repo's
#      own Cargo.lock, so the dependency versions are reproducible),
#   3. installs the binary as .local/bin/curiomesh (untracked by git),
#   4. checks that it runs and prints its hash.
#
# Environment:
#   CURIO_SRC      an existing CurioMesh checkout to build instead of cloning
#                  (offline use; it should be at CURIO_SHA)
#   CURIO_SHA      commit to build (default: the pinned one below)
#   CURIO_REPO     git URL (default: GitHub CurioCrafter/CurioMesh)
#   CURIO_BUILD_DIR  where the clone lives (default: .local/src/CurioMesh)
#   INSTALL_DIR    where curiomesh goes (default: .local/bin)
#   CURIOMESH_BIN  not used here: mesh_studio/curio.py reads it as an override
#                  and it wins over the binary installed by this script
#
# Needs: git, a Rust toolchain (cargo/rustc) and the Xcode command line tools
# on macOS.
set -euo pipefail

CURIO_REPO="${CURIO_REPO:-https://github.com/CurioCrafter/CurioMesh.git}"
CURIO_SHA="${CURIO_SHA:-4a459fba2f97560908c2a7b75ff6e987b1103ab9}"

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_DIR="${INSTALL_DIR:-$HERE/.local/bin}"
BUILD_DIR="${CURIO_BUILD_DIR:-$HERE/.local/src/CurioMesh}"
DEST="$INSTALL_DIR/curiomesh"

say() { printf '%s\n' "$*"; }
fail() { printf 'setup_curio: %s\n' "$*" >&2; exit 1; }

command -v cargo >/dev/null 2>&1 || fail "cargo not found; install Rust (https://rustup.rs)"

if [[ -n "${CURIO_SRC:-}" ]]; then
    SRC="$(cd "$CURIO_SRC" && pwd)"
    say "Using existing checkout: $SRC"
    if git -C "$SRC" rev-parse --git-dir >/dev/null 2>&1; then
        HEAD_SHA="$(git -C "$SRC" rev-parse HEAD)"
        if [[ "$HEAD_SHA" != "$CURIO_SHA" ]]; then
            say "warning: $SRC is at $HEAD_SHA, not the pinned $CURIO_SHA"
        fi
    else
        say "warning: $SRC is not a git checkout; cannot verify the commit"
    fi
else
    command -v git >/dev/null 2>&1 || fail "git not found"
    if [[ ! -d "$BUILD_DIR/.git" ]]; then
        say "Cloning $CURIO_REPO into $BUILD_DIR"
        mkdir -p "$(dirname "$BUILD_DIR")"
        git init -q "$BUILD_DIR"
        git -C "$BUILD_DIR" remote add origin "$CURIO_REPO"
    fi
    say "Fetching $CURIO_SHA"
    git -C "$BUILD_DIR" fetch --depth 1 origin "$CURIO_SHA"
    git -C "$BUILD_DIR" checkout -q --force FETCH_HEAD
    SRC="$BUILD_DIR"
fi

[[ -f "$SRC/standalone/Cargo.toml" ]] || fail "$SRC has no standalone/Cargo.toml"

say "Building CurioMesh standalone (release, --locked)"
cargo build --release --locked --manifest-path "$SRC/standalone/Cargo.toml"

BUILT="$SRC/standalone/target/release/curiomesh"
[[ -x "$BUILT" ]] || fail "build finished but $BUILT is missing"

mkdir -p "$INSTALL_DIR"
install -m 0755 "$BUILT" "$DEST"

"$DEST" --help 2>&1 | grep -q "CurioMesh standalone" \
    || fail "$DEST does not run as CurioMesh"

say ""
say "Installed: $DEST"
say "Commit:    $CURIO_SHA"
say "SHA256:    $(shasum -a 256 "$DEST" | cut -d' ' -f1)"
