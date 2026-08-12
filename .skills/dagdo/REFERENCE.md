# dagdo reference

The rules the CLI enforces, and what it prints when it refuses. `SKILL.md` is
the short version; this is what to read when a command was refused and the
`help:` section did not make the reason obvious.

## The rules that bite

- **`--blocks` and `--blocked-by` are opposites.** `A --blocks B` means A must
  finish first. Say it from whichever end you are thinking about; both make the
  same single arrow.
- **A task has one parent and any number of blockers.** Nesting something that
  already has a parent is refused — `unlink --subtask-of` the old one first.

  ```
  error: task is already a subtask of another task; remove that link first
  ```
- **A subtask and its parent may not also block each other.** They are already
  ordered by containment, and blockers are inherited downwards, so the arrow
  would leave the pair waiting on itself.

  ```
  error: a subtask and its parent are already related; no arrow needed between them
  ```
- **Cycles are refused**, across both kinds of link at once.

  ```
  error: that link would create a cycle
  ```
- **Deleting a task that holds subtasks is refused** until you pass
  `--recursive`, which takes the whole subtree with it.

  ```
  error: "design the schema" has 1 subtasks — pass --recursive to delete them too
  ```
- **Imported tasks belong to their tracker.** Anything carrying an `ADO #…`
  reference has its title and link rewritten by the next sync, so `dagdo`
  refuses to change those two fields. Notes and status are still yours — marking
  one done is the normal way to close the upstream ticket.
- **Repeating yourself is safe.** Marking a done task done, or adding a link
  that is already there, reports `(no-op)` and exits 0. Retrying after a failure
  cannot double-apply, and a refused command leaves the graph untouched.

## Ambiguous names

Two tasks with one name are refused rather than guessed. The error lists the
candidates with their ids; use one of those:

```
error: "design the schema" matches 2 tasks
help[3]:
  Use an id instead of a title:
    3eb84e07 — design the schema
    b0158481 — design the schema
```

## State versus status

Listings carry both. `status` is what the user set — `open`, `done`,
`dropped`. `state` is the shape of the graph around the task and is derived:

| state | meaning |
|---|---|
| `actionable` | open, with nothing unfinished blocking it — could be started now |
| `blocked` | open, waiting on at least one unfinished task |
| `in-progress` | open, with some but not all of its subtasks finished |
| `done` | finished |

`dagdo list` prints every task, done ones included. `--status open` is the
"what is left" call; `--actionable` and `--blocked` filter on state instead.

## Exit codes

- `0` — it worked, including no-ops
- `1` — the command was refused (unknown task, ambiguous name, would cycle,
  tracker-owned, subtasks in the way)
- `2` — the command line was wrong (unknown flag, missing argument)

Errors print in the same format as everything else, on stdout, with a `help:`
section naming the command that fixes it. Read it — it usually contains the
exact next call, including the ids you need.

## Pointing at another graph

`--file <PATH>` reads and writes that exact file. `--data-dir <DIR>` keeps
`graph.json` in that directory. Either one means that file, never a running
window — which is what makes them safe for tests and scratch graphs.

`--json` on any command prints the raw result instead of the compact default,
for when you want to parse rather than read.
