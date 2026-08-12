#!/usr/bin/env bash
#
# Add tasks to DAG-do from JSONL (or markdown) on stdin.
#
# Wraps `... | dagdo-app` with the two things that make it safe to run from an
# agent: the input is checked first, because a running window swallows every
# warning; and the app is started detached when it is not already up, because
# piping into a cold `dagdo-app` opens a GUI in the foreground and blocks until
# somebody closes the window.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

socket_path() {
    local dir="${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}"
    printf '%s/dagdo-%s.sock' "${dir%/}" "${USER:-default}"
}

# A socket file left by a crash still exists but refuses connections, so the
# only honest test is to connect.
window_is_up() {
    printf '' | nc -U "$(socket_path)" >/dev/null 2>&1
}

tmp="$(mktemp -t dagdo-add)"
trap 'rm -f "$tmp"' EXIT
cat >"$tmp"

# Markdown is passed through untouched: the app sniffs the format from the
# first character, and this validator only understands the JSON side.
if [ "$(head -c 1 "$tmp")" = "{" ] || [ "$(head -c 1 "$tmp")" = "[" ]; then
    PYTHONDONTWRITEBYTECODE=1 python3 "$here/validate.py" "$tmp"
fi

if ! window_is_up; then
    echo "dagdo-add: no window running, starting one" >&2
    if ! open -a "DAG-do" >/dev/null 2>&1; then
        # No installed bundle — fall back to the binary, fully detached so it
        # outlives this shell instead of dying with it.
        nohup dagdo-app >/dev/null 2>&1 </dev/null &
        disown
    fi
    for _ in $(seq 60); do
        window_is_up && break
        sleep 0.5
    done
    if ! window_is_up; then
        echo "dagdo-add: DAG-do did not come up within 30s; nothing was imported" >&2
        exit 1
    fi
fi

dagdo-app <"$tmp"
