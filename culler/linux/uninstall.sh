#!/usr/bin/env bash
# Remove a FastCull installation created by install.sh — the binary, icon, and
# launcher entry — then refresh the desktop caches. Mirror the PREFIX you
# installed with:
#   per-user (default)   ./uninstall.sh
#   system-wide          sudo PREFIX=/usr/local ./uninstall.sh
set -euo pipefail

PREFIX="${PREFIX:-$HOME/.local}"
BINDIR="$PREFIX/bin"
ICONDIR="$PREFIX/share/icons/hicolor/scalable/apps"
APPDIR="$PREFIX/share/applications"

removed=0
for f in "$BINDIR/fastcull" "$ICONDIR/fastcull.svg" "$APPDIR/fastcull.desktop"; do
  if [ -e "$f" ]; then rm -f "$f"; echo "removed $f"; removed=1; fi
done
[ "$removed" = 1 ] || echo "nothing to remove under PREFIX=$PREFIX"

# Refresh launcher caches — best-effort.
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APPDIR" 2>/dev/null || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -q -t -f "$PREFIX/share/icons/hicolor" 2>/dev/null || true
fi
