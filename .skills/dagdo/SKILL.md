---
name: dagdo
description: Read and change the user's DAG-do task graph with the `dagdo` CLI — add tasks, mark them done, edit titles, notes and links, and wire up subtasks and blockers. Use when the user asks to add, capture, file, complete, re-file or break down tasks or todos in DAG-do / dagdo / "my todo list DAG", or wants tasks recorded with subtasks, blockers, dependencies, or "X after Y" ordering.
---

# DAG-do

A todo list that is a DAG: tasks contain subtasks (one parent each) and block
each other (fan-in, unlimited). `dagdo` reads and changes it.

This copy is vendored in the DAG-do repository at `.skills/dagdo/`. The full
picture — installation, the macOS bundle, the storage format, the `!` feedback
log — is in that repository's `README.md`.

Start by running it with no arguments:

```bash
dagdo
```

That prints the live graph rather than a manual, which is usually enough to act
on without a second call.

## It works whether or not the app is open

`dagdo` sends commands to the running window when there is one, so the change
appears on screen immediately, and edits `graph.json` directly when there is
not. You never have to know which.

**Never write `graph.json` yourself.** A running window holds the graph in
memory and autosaves, so your edit would appear to work and then be overwritten.

If the CLI reports that the running window is older than it is, the two halves
were built at different times: tell the user to quit the window, or to reinstall
with `./install-macos.sh` so both match.

## Naming a task

Anything that identifies exactly one task:

- its short id, as every listing prints (`a1b2c3d4`)
- its full id
- its exact title (`"write the docs"`)

Two tasks with one name are refused rather than guessed, and the error lists the
candidates with their ids — use one of those.

## The commands

```bash
dagdo add "write the docs"                       # create
dagdo add "deploy" --blocked-by "write the docs" # create and place, one call
dagdo add "design schema" --parent "backend"     # create inside a task
dagdo add "read the RFC" --link example.com/rfc  # a URL, opened with `o` in the app
dagdo add "ship v1" --goal                       # top of a tree; nothing re-parents it

dagdo done "write the docs"                      # finish it
dagdo reopen "write the docs"                    # unfinish it
dagdo drop "write the docs"                      # abandon without doing it

dagdo edit a1b2c3d4 --title "new name"           # rename
dagdo edit a1b2c3d4 --notes "context here"       # longer description
dagdo edit a1b2c3d4 --link example.com/spec      # attach a link
dagdo edit a1b2c3d4 --clear-link                 # remove it

dagdo link   "deploy" --blocked-by "sign the contract"
dagdo link   "design schema" --subtask-of "backend"
dagdo unlink "deploy" --blocked-by "sign the contract"

dagdo rm "typo task"                             # delete
dagdo rm "old project" --recursive               # delete it and its subtasks

dagdo list                                       # every task, done ones included
dagdo list --status open                         # just what is left
dagdo list --actionable                          # what could be started now
dagdo list --blocked                             # what is waiting on something
dagdo list --search deploy --parent "backend"
dagdo view "deploy"                              # one task, with its neighbours
```

Prefer one `list` with filters over several calls; `--limit` defaults to 100
rows. Every command takes `--json`, and `--file` / `--data-dir` to point at a
graph other than the user's own.

## Building a tree

There is no batch input. Break work down with one `add` per task, placing each
as you go rather than linking afterwards:

```bash
dagdo add "design the schema"
dagdo add "build the API"  --blocked-by "design the schema"
dagdo add "write the docs" --blocked-by "design the schema"
dagdo add "ship v1"        --blocked-by "build the API" --blocked-by "write the docs"
```

`--blocks` and `--blocked-by` repeat, which is how fan-in gets expressed. Order
the calls so a task exists before something names it, and copy titles for
existing tasks exactly — or use the short ids the previous `add` printed.

## When a command is refused

Exit `1` means refused, `2` means the command line was wrong, `0` includes
no-ops. The error carries a `help:` section with the exact next call. For the
constraints behind a refusal — one parent per task, no cycles, no arrow between
a parent and its own subtask, tracker-owned fields — and for what the `state`
column means, see [REFERENCE.md](REFERENCE.md).
