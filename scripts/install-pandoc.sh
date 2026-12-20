#!/usr/bin/env bash
set -euo pipefail

# Install what FLIP's Pandoc-only document formats need: the `pandoc` command
# line tool, from Homebrew. Nothing is installed unless --yes is given.

ASSUME_YES=0

usage() {
  cat <<'EOF'
Install the optional Pandoc tool used by FLIP's document conversions:
the pandoc command line tool (via Homebrew).

Pandoc is free software under the GPL (John MacFarlane). FLIP does not
include it: it is a separate program that you install yourself, and FLIP
only runs it. Without it, LaTeX, Typst, AsciiDoc, Org, Jupyter notebook and
PowerPoint files stay greyed out in FLIP.

Usage:
  ./scripts/install-pandoc.sh [options]

Options:
  --yes     Actually install (without it the script only prints the commands
            it would run and changes nothing)
  -h, --help  Show this help message

If pandoc is already on your PATH the script says so and does nothing.
Before installing, it prints what Homebrew would add or upgrade
(brew install --dry-run pandoc).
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
Read this before you install: Homebrew may add new dependencies for
Pandoc and may upgrade shared libraries that other programs on this Mac
also use. Your list can be different: the real one for this Mac is what
`brew install --dry-run pandoc` prints.
EOF
}

if PANDOC_PATH="$(command -v pandoc 2>/dev/null)"; then
  echo "Pandoc is already installed: $PANDOC_PATH"
  PANDOC_VERSION="$("$PANDOC_PATH" --version 2>/dev/null | head -n 1 || true)"
  if [[ -n "$PANDOC_VERSION" ]]; then
    echo "Version: $PANDOC_VERSION"
  fi
  echo "Nothing to do."
  exit 0
fi

if [[ "$ASSUME_YES" -eq 0 ]]; then
  cat <<'EOF'
Nothing has been changed. Re-run with --yes to apply these steps:

# Requires Homebrew (this script never installs it): https://brew.sh
brew install --dry-run pandoc   # shows what Homebrew would add or upgrade
brew install pandoc

EOF
  print_dependency_warning
  echo ""
  echo "You can run the dry run yourself first, it installs nothing:"
  echo "  brew install --dry-run pandoc"
  if ! command -v brew >/dev/null 2>&1; then
    echo ""
    echo "Note: Homebrew was not found on this Mac. Install it first (https://brew.sh)."
  fi
  exit 0
fi

if ! command -v brew >/dev/null 2>&1; then
  echo "Error: Homebrew is required to install pandoc, and it was not found." >&2
  cat >&2 <<'EOF'
Install Homebrew first (this script never installs it for you):
  https://brew.sh
then run this script again with --yes.
EOF
  exit 1
fi

echo "==> What Homebrew would add or upgrade (brew install --dry-run pandoc):"
if ! brew install --dry-run pandoc; then
  echo "Error: the dry run failed, so nothing was installed." >&2
  exit 1
fi
echo ""
print_dependency_warning
echo ""

echo "==> Installing pandoc with Homebrew"
brew install pandoc

if INSTALLED_PANDOC="$(command -v pandoc 2>/dev/null)"; then
  echo "==> Pandoc is installed: $INSTALLED_PANDOC"
  "$INSTALLED_PANDOC" --version | head -n 1 || true
else
  echo "Warning: brew finished but pandoc is not on your PATH yet. Open a new terminal window and run: pandoc --version" >&2
fi

echo ""
echo "Done. Open FLIP and check Settings -> Engines: the Pandoc row should be ready."
