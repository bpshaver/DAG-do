#!/usr/bin/env python3
"""Check DAG-do JSONL before it reaches the app.

Worth doing because the import is quiet in both directions: a `parent` that
names nothing is dropped without a word, and when text is forwarded to a
running window every warning prints to *that* process's stderr, so the sender
sees only "queued". Anything wrong with the input has to be caught here or not
at all.

Usage:  validate.py FILE      (or `-` for stdin)
Exit 0 with warnings on stderr, or 1 with errors on stderr.
"""

import json
import sys
from pathlib import Path

# Runnable from anywhere, since the caller is usually somewhere else entirely.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from dagdo_paths import existing_titles  # noqa: E402

KNOWN_FIELDS = {"title", "id", "status", "parent", "after"}
DONE = {"done", "complete", "completed", "x"}
DROPPED = {"dropped", "cancelled", "canceled", "abandoned"}

errors: list[str] = []
warnings: list[str] = []


def read_records(text: str) -> list[tuple[int, dict]]:
    """Parse the file the way the importer does — blank lines, bare array
    brackets and trailing commas are all skipped, so a pasted JSON array works."""
    records = []
    for n, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line in ("[", "]"):
            continue
        line = line.removesuffix(",")
        try:
            value = json.loads(line)
        except ValueError as e:
            errors.append(f"line {n}: not valid JSON — {e}")
            continue
        if not isinstance(value, dict):
            errors.append(f"line {n}: expected a JSON object, got {type(value).__name__}")
            continue
        records.append((n, value))
    return records


def check_fields(records):
    seen_ids: dict[str, int] = {}
    for n, r in records:
        title = r.get("title")
        if not isinstance(title, str) or not title.strip():
            errors.append(f"line {n}: `title` is required and must be a non-empty string")

        rid = r.get("id")
        if rid is not None:
            if not isinstance(rid, str) or not rid.strip():
                errors.append(f"line {n}: `id` must be a non-empty string")
            elif rid in seen_ids:
                errors.append(f"line {n}: duplicate id {rid!r} (first used on line {seen_ids[rid]})")
            else:
                seen_ids[rid] = n

        status = r.get("status")
        if status is not None:
            if not isinstance(status, str):
                errors.append(f"line {n}: `status` must be a string")
            elif status.lower() not in DONE | DROPPED and status.lower() != "open":
                # The importer treats anything unrecognised as open rather than
                # complaining, which is how a typo'd "Done" quietly reopens a task.
                warnings.append(f"line {n}: status {status!r} is not recognised — will import as open")

        after = r.get("after", [])
        if not isinstance(after, list) or any(not isinstance(a, str) for a in after):
            errors.append(f"line {n}: `after` must be an array of strings")
        elif any(not a.strip() for a in after):
            errors.append(f"line {n}: `after` contains an empty entry")

        if r.get("parent") is not None and not isinstance(r["parent"], str):
            errors.append(f"line {n}: `parent` must be a string")

        for field in set(r) - KNOWN_FIELDS:
            warnings.append(f"line {n}: unknown field {field!r} — the importer ignores it")


def find(records, needle):
    """The importer's lookup: id first, then title, first record wins."""
    for i, (_, r) in enumerate(records):
        if r.get("id") == needle or r.get("title") == needle:
            return i
    return None


def check_references(records):
    """Resolve `parent` and `after` exactly as the importer does, and say which
    ones will vanish."""
    known = set(existing_titles())
    edges: list[tuple[int, int]] = []

    for index, (n, r) in enumerate(records):
        parent = r.get("parent")
        if isinstance(parent, str):
            target = find(records, parent)
            if target is None:
                hint = " (it exists in the graph, but `parent` never looks there)" if parent in known else ""
                errors.append(
                    f"line {n}: parent {parent!r} is not an id or title in this import — "
                    f"the task will be created with no parent and no warning{hint}"
                )
            elif target == index:
                errors.append(f"line {n}: task is its own parent")
            else:
                edges.append((index, target))

        for a in r.get("after", []) if isinstance(r.get("after"), list) else []:
            if not isinstance(a, str):
                continue
            # An id in this import wins; otherwise `#x` is import-local only and
            # a bare name falls back to the titles already in the graph.
            by_id = next((i for i, (_, o) in enumerate(records) if o.get("id") == a), None)
            if by_id is not None:
                target = by_id
            elif a.strip().startswith("#"):
                label = a.strip()[1:].strip()
                target = next((i for i, (_, o) in enumerate(records) if o.get("id") == label), None)
                if target is None:
                    errors.append(f"line {n}: after {a!r} names no id in this import — labels never match the existing graph")
                    continue
            else:
                target = next((i for i, (_, o) in enumerate(records) if o.get("title") == a), None)
                if target is None:
                    if a in known:
                        continue  # resolves against a task already in the graph
                    errors.append(
                        f"line {n}: after {a!r} matches nothing in this import or the saved graph — that link will be dropped"
                    )
                    continue
            if target == index:
                errors.append(f"line {n}: task waits on itself")
            else:
                edges.append((target, index))

    check_acyclic(records, edges)


def check_acyclic(records, edges):
    """A loop in *either* edge kind aborts the whole import — the app's cycle
    check spans containment and dependency together — so all edges go in one
    graph here."""
    out: dict[int, list[int]] = {}
    for a, b in edges:
        out.setdefault(a, []).append(b)

    WHITE, GREY, BLACK = 0, 1, 2
    colour = [WHITE] * len(records)

    def walk(node, trail):
        colour[node] = GREY
        for nxt in out.get(node, []):
            if colour[nxt] == GREY:
                loop = trail[trail.index(nxt):] if nxt in trail else [nxt]
                names = " → ".join(records[i][1].get("title", "?") for i in loop + [nxt])
                errors.append(f"cycle: {names} — the whole import would be refused")
                return True
            if colour[nxt] == WHITE and walk(nxt, trail + [nxt]):
                return True
        colour[node] = BLACK
        return False

    for i in range(len(records)):
        if colour[i] == WHITE and walk(i, [i]):
            break


def main() -> int:
    source = sys.argv[1] if len(sys.argv) > 1 else "-"
    text = sys.stdin.read() if source == "-" else open(source).read()

    records = read_records(text)
    if not records and not errors:
        errors.append("no records found — the import would be rejected as empty")
    if records:
        check_fields(records)
        if not errors:
            check_references(records)

    for w in warnings:
        print(f"warning: {w}", file=sys.stderr)
    for e in errors:
        print(f"error: {e}", file=sys.stderr)
    if errors:
        return 1
    print(f"ok: {len(records)} task(s)", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
