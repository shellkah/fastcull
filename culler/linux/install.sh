#!/usr/bin/env bash
# Install FastCull for the current user (or system-wide) and register it in the
# desktop application launcher: copies the binary onto PATH, installs the icon
# into the hicolor theme, and renders an XDG .desktop entry from
# fastcull.desktop.in, then refreshes the launcher caches.
#
# Inputs are resolved relative to this script, so it works from either layout:
#   * an extracted release tarball  — binary + icon sit next to this script
#   * a source checkout             — binary in target/release, icon in ../ui
#
# Per-user by default (no root, installs under ~/.local). For all users:
#   sudo PREFIX=/usr/local ./install.sh
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Locate the binary: explicit arg/env override, then tarball, then checkout.
BIN="${1:-${FASTCULL_BIN:-}}"
if [ -z "$BIN" ]; then
  if   [ -x "$HERE/fastcull" ];                      then BIN="$HERE/fastcull"
  elif [ -x "$HERE/../../target/release/fastcull" ]; then BIN="$HERE/../../target/release/fastcull"
  else
    echo "error: fastcull binary not found — build it first (cargo build --release)" >&2
    echo "       or pass its path: $0 /path/to/fastcull" >&2
    exit 1
  fi
fi

# Locate the icon: tarball copy, then source checkout.
if   [ -f "$HERE/fastcull.svg" ];      then ICON="$HERE/fastcull.svg"
elif [ -f "$HERE/../ui/logo-3a.svg" ]; then ICON="$HERE/../ui/logo-3a.svg"
else echo "error: icon not found (fastcull.svg or ../ui/logo-3a.svg)" >&2; exit 1
fi

TEMPLATE="$HERE/fastcull.desktop.in"
[ -f "$TEMPLATE" ] || { echo "error: missing $TEMPLATE" >&2; exit 1; }

# Destinations. PREFIX defaults to a no-sudo per-user location.
PREFIX="${PREFIX:-$HOME/.local}"
BINDIR="$PREFIX/bin"
ICONDIR="$PREFIX/share/icons/hicolor/scalable/apps"
APPDIR="$PREFIX/share/applications"

# install(1) -D creates missing parent dirs. Skip the copy when the resolved
# binary already *is* the destination (e.g. FASTCULL_BIN points straight at it).
if [ "$BIN" -ef "$BINDIR/fastcull" ]; then
  echo "note: $BIN is already the install target — leaving the binary in place"
else
  install -Dm0755 "$BIN" "$BINDIR/fastcull"
fi
install -Dm0644 "$ICON" "$ICONDIR/fastcull.svg"

mkdir -p "$APPDIR"
sed "s|@EXEC@|$BINDIR/fastcull|g" "$TEMPLATE" > "$APPDIR/fastcull.desktop"

# Refresh launcher caches — best-effort; absent or index-less on some systems.
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APPDIR" || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -q -t -f "$PREFIX/share/icons/hicolor" || true
fi

echo "Installed:"
echo "  $BINDIR/fastcull"
echo "  $ICONDIR/fastcull.svg"
echo "  $APPDIR/fastcull.desktop"
case ":$PATH:" in
  *":$BINDIR:"*) : ;;
  *) echo "note: $BINDIR is not on your PATH — add it to launch 'fastcull' from a shell" ;;
esac
echo "FastCull should now appear in your application launcher (a re-login may be needed on some desktops)."
