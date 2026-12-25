#!/usr/bin/env bash
set -euo pipefail
image=$(realpath "$1")
work=$(mktemp -d)
cleanup() {
    # The document portal may keep its FUSE mount alive briefly after D-Bus exits.
    for _ in {1..100}; do
        if ! mountpoint -q "$work/runtime/doc"; then
            if rm -rf --one-file-system -- "$work"; then return 0; fi
        fi
        sleep 0.1
    done
    echo "Could not safely remove the KDE portal test directory" >&2
    return 1
}
trap cleanup EXIT
export XDG_RUNTIME_DIR="$work/runtime" XDG_DATA_HOME="$work/data" XDG_CONFIG_HOME="$work/config"
mkdir -m 700 "$XDG_RUNTIME_DIR"
mkdir -p "$XDG_CONFIG_HOME/xdg-desktop-portal" "$work/selected"
printf '[preferred]\ndefault=kde\n' > "$XDG_CONFIG_HOME/xdg-desktop-portal/portals.conf"
export XDG_CURRENT_DESKTOP=KDE QT_QPA_PLATFORM=xcb GDK_BACKEND=x11 GTK_A11Y=none GSK_RENDERER=cairo
xvfb-run -a dbus-run-session -- bash -euc '
  image=$1
  folder=$2
  kde=$(sed -n "s/^Exec=//p" /usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.kde.service)
  "$kde" &
  backend=$!
  /usr/libexec/xdg-desktop-portal &
  portal=$!
  APPIMAGE_EXTRACT_AND_RUN=1 "$image" &
  app=$!
  trap "kill $app $portal $backend 2>/dev/null || true" EXIT
  main=$(timeout 25 xdotool search --sync --onlyvisible --name "^Archive Scout$" | head -1)
  gdbus wait --session --timeout 20 org.freedesktop.portal.Desktop
  choose() {
      xdotool windowfocus --sync "$main" key ctrl+o
      window=$(timeout 20 xdotool search --sync --onlyvisible --name "Выбрать папку" | head -1)
      xprop -id "$window" WM_CLASS | grep -i "portal.*kde"
      xdotool windowfocus --sync "$window"
  }
  choose
  xdotool key Escape
  for i in {1..40}; do
      if ! xdotool search --onlyvisible --name "Выбрать папку" >/dev/null; then break; fi
      sleep .1
  done
  choose
  xdotool key ctrl+l
  xdotool type --clearmodifiers "$folder"
  xdotool key Return
  for i in {1..30}; do
      if ! xdotool search --onlyvisible --name "Выбрать папку" >/dev/null; then break; fi
      sleep .1
      if [[ $i == 10 ]]; then xdotool key Return; fi
  done
  python3 - "$XDG_DATA_HOME/io.github.skyarse.ArchiveSearch/index.sqlite3" "$folder" <<PY
import sqlite3, sys, time
with sqlite3.connect(sys.argv[1]) as db:
    for _ in range(50):
        rows = db.execute("select path from sources").fetchall()
        if rows == [(sys.argv[2],)]:
            break
        time.sleep(.1)
    else:
        raise AssertionError(rows)
PY
' _ "$image" "$work/selected"
