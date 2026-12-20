#!/usr/bin/env bash
set -euo pipefail

# Install what FLIP's audio/video conversions need: the `ffmpeg` command
# line tool, from Homebrew. Nothing is installed unless --yes is given.

ASSUME_YES=0

usage() {
  cat <<'EOF'
Install the optional FFmpeg tool used by FLIP's audio and video
conversions: the ffmpeg command line tool (via Homebrew).

FFmpeg is free software under the GPL/LGPL (the FFmpeg project). FLIP does
not include it: it is a separate program that you install yourself, and
FLIP only runs it. Without it, the audio and video formats that the
built-in tools cannot read stay greyed out in FLIP, and transcription is
unavailable.

Usage:
  ./scripts/install-ffmpeg.sh [options]

Options:
  --yes     Actually install (without it the script only prints the commands
            it would run and changes nothing)
  -h, --help  Show this help message

If ffmpeg is already on your PATH the script says so and does nothing.
Before installing, it prints what Homebrew would add or upgrade
(brew install --dry-run ffmpeg).
Homebrew is required and is never installed by this script. No sudo is used.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --yes)
      ASSUME_YES=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

# Say what Homebrew may do to the rest of the Mac, in plain words.
print_dependency_warning() {
  cat <<'EOF'
Read this before you install: Homebrew may add several new dependencies
for FFmpeg (codecs and shared libraries) and may upgrade shared libraries
that other programs on this Mac also use. Your list can be different: the
real one for this Mac is what `brew install --dry-run ffmpeg` prints.
EOF
}

if FFMPEG_PATH="$(command -v ffmpeg 2>/dev/null)"; then
  echo "FFmpeg is already installed: $FFMPEG_PATH"
  FFMPEG_VERSION="$("$FFMPEG_PATH" -version 2>/dev/null | head -n 1 || true)"
  if [[ -n "$FFMPEG_VERSION" ]]; then
    echo "Version: $FFMPEG_VERSION"
  fi
  echo "Nothing to do."
  exit 0
fi

if [[ "$ASSUME_YES" -eq 0 ]]; then
  cat <<'EOF'
Nothing has been changed. Re-run with --yes to apply these steps:

# Requires Homebrew (this script never installs it): https://brew.sh
brew install --dry-run ffmpeg   # shows what Homebrew would add or upgrade
brew install ffmpeg

EOF
  print_dependency_warning
  echo ""
  echo "You can run the dry run yourself first, it installs nothing:"
  echo "  brew install --dry-run ffmpeg"
  if ! command -v brew >/dev/null 2>&1; then
    echo ""
    echo "Note: Homebrew was not found on this Mac. Install it first (https://brew.sh)."
  fi
  exit 0
fi

if ! command -v brew >/dev/null 2>&1; then
  echo "Error: Homebrew is required to install ffmpeg, and it was not found." >&2
  cat >&2 <<'EOF'
Install Homebrew first (this script never installs it for you):
  https://brew.sh
then run this script again with --yes.
EOF
  exit 1
fi

echo "==> What Homebrew would add or upgrade (brew install --dry-run ffmpeg):"
if ! brew install --dry-run ffmpeg; then
  echo "Error: the dry run failed, so nothing was installed." >&2
  exit 1
fi
echo ""
print_dependency_warning
echo ""

echo "==> Installing ffmpeg with Homebrew"
brew install ffmpeg

if INSTALLED_FFMPEG="$(command -v ffmpeg 2>/dev/null)"; then
  echo "==> FFmpeg is installed: $INSTALLED_FFMPEG"
  "$INSTALLED_FFMPEG" -version | head -n 5 || true
else
  echo "Warning: brew finished but ffmpeg is not on your PATH yet. Open a new terminal window and run: ffmpeg -version" >&2
fi

echo ""
echo "Done. Open FLIP and check Settings -> Engines: the FFmpeg row should be ready."
