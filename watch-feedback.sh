#!/usr/bin/env bash
#
# Emit one line per feedback entry as it is written. Used as the event source
# for a background watcher.
#
# `tail -F` rather than `-f`: the log may not exist yet, and -F retries instead
# of failing. `-n +1` replays anything already there, so nothing written before
# the watcher started is missed.

set -uo pipefail
DIR="${DAGDO_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/dagdo}"
LOG="$DIR/feedback.log"

mkdir -p "$DIR"

tail -F -n +1 "$LOG" 2>/dev/null | python3 -u -c '
import sys, json

# -u plus flush on every line: a buffered stage here would hold events until
# the buffer filled, which for occasional feedback could be hours.
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        entry = json.loads(line)
        kind = entry.get("kind", "?")
        # Collapse newlines so one entry is always exactly one event.
        text = " / ".join(entry.get("text", "").splitlines())
        print(f"FEEDBACK [{kind}] {text}", flush=True)
    except json.JSONDecodeError:
        print(f"FEEDBACK [unparseable] {line}", flush=True)
'
