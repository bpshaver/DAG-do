#!/usr/bin/env bash
#
# Print feedback.log in a readable form. Point Claude at this, or just read it.
#
#   ./read-feedback.sh            all entries
#   ./read-feedback.sh bug        only bugs
#   ./read-feedback.sh idea       only ideas

set -euo pipefail
FILTER="${1:-}"
DIR="${DAGDO_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/dagdo}"
LOG="$DIR/feedback.log"

[ -f "$LOG" ] || { echo "no feedback yet at $LOG"; exit 0; }

python3 - "$LOG" "$FILTER" <<'PY'
import json, sys
path, wanted = sys.argv[1], sys.argv[2]
rows = []
for n, line in enumerate(open(path), 1):
    line = line.strip()
    if not line:
        continue
    try:
        rows.append(json.loads(line))
    except json.JSONDecodeError:
        print(f"  [line {n} is not valid JSON, skipping]")
if wanted:
    rows = [r for r in rows if r.get("kind") == wanted]
if not rows:
    print("nothing matching")
    raise SystemExit
for r in rows:
    print(f"[{r.get('kind','?'):4}] {r.get('at','?')}  v{r.get('version','?')}")
    for line in r.get("text", "").splitlines():
        print(f"       {line}")
    print()
print(f"{len(rows)} entr{'y' if len(rows)==1 else 'ies'}")
PY
