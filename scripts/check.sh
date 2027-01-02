#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export PYTHONDONTWRITEBYTECODE=1

# actionlint 1.7.12 predates the ubuntu-26.04 runner.
SHELLCHECK_OPTS='--severity=warning' actionlint -ignore '^label "ubuntu-26\.04" is unknown\.'

# Resolve the toolchain and native libraries even when Git starts in a plain shell.
runner=()
if command -v utaru-dev >/dev/null; then
    runner=(utaru-dev)
fi

export CARGO_PROFILE_DEV_DEBUG=${CARGO_PROFILE_DEV_DEBUG:-0}
"${runner[@]}" cargo fmt --all -- --check
"${runner[@]}" cargo clippy --locked --all-targets -- -D warnings
"${runner[@]}" cargo test --locked
"${runner[@]}" cargo build --locked

runtime=$(mktemp -d)
export XDG_RUNTIME_DIR="$runtime" XDG_DATA_HOME="$runtime/data" XDG_CACHE_HOME="$runtime/cache"
export ARCHIVE_SCOUT_PREVIEWS="$runtime/previews" WAYLAND_DISPLAY=archive-scout-test
export GDK_BACKEND=wayland GSK_RENDERER=cairo GTK_A11Y=none
"${runner[@]}" weston --backend=headless-backend.so --shell=desktop-shell.so --width=1440 --height=960 \
    --no-config --socket="$WAYLAND_DISPLAY" --idle-time=0 --use-pixman >"$runtime/weston.log" 2>&1 &
compositor=$!
trap '
    kill "$compositor" 2>/dev/null || true
    wait "$compositor" || true
    rm -rf -- "$runtime"
' EXIT
for _ in {1..50}; do
    if [[ -S "$runtime/$WAYLAND_DISPLAY" ]]; then
        "${runner[@]}" cargo test --locked --bin archive-search wayland_results_and_offline_actions -- --ignored
        exit 0
    fi
    sleep 0.1
done
cat "$runtime/weston.log" >&2
exit 1
