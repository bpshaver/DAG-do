# DAG-do

A todo list that is a directed acyclic graph.

Tasks do two different things to each other, and DAG-do keeps them separate:

| relationship | shape | multiplicity | drawn as |
|---|---|---|---|
| `SubtaskOf` | containment (child → parent) | **one** parent per task | a box nested inside a box |
| `Blocks` | sequence (blocker → blocked) | **many** in both directions | a dashed arrow |

Containment is a tree. Dependency is where the fan-in lives — "ship v1" waits on
the backend *and* the frontend *and* the docs — and fan-in is the whole reason
this is a DAG and not an outliner. The canvas shows what is actionable right
now, and flags work that no longer adds up (a finished task whose blocker was
reopened, or that still contains open subtasks).

Rust workspace, [Dioxus](https://dioxuslabs.com) desktop UI, dagre for layout,
one JSON file for storage.

---

## Contents

- [Install](#install)
- [Invoking it](#invoking-it)
- [The `dagdo` CLI](#the-dagdo-cli)
- [File formats](#file-formats)
- [Where data lives (and the config gotchas)](#where-data-lives-and-the-config-gotchas)
- [Putting it in the macOS Dock](#putting-it-in-the-macos-dock)
- [Development lifecycle](#development-lifecycle)
- [The feedback loop: `!`, `feedback.log`, and polling it](#the-feedback-loop--feedbacklog-and-polling-it)
- [Agent skill](#agent-skill)
- [Repository layout](#repository-layout)

---

## Install

### Prerequisites

| tool | version | why |
|---|---|---|
| Rust | **1.94+** (edition 2024) | `rust-version` is pinned in the workspace manifest |
| `dx` (Dioxus CLI) | 0.7.x | only needed to *bundle* the macOS app or to hot-reload during development |
| Python 3 | any | used by `read-feedback.sh`, `watch-feedback.sh`, and the agent skill's validator |
| `nc` | system | the agent skill probes the IPC socket with it |

```bash
cargo install dioxus-cli   # provides `dx`
```

### Option 1 — the CLI binary

This is the one you want if you mostly pipe things in from a terminal.

```bash
cargo install --path crates/dagdo-app
```

Puts `dagdo-app` on your `PATH` (usually `~/.cargo/bin/dagdo-app`). It is a GUI
binary — running it opens a window — but it reads stdin first, so it doubles as
the import command. See [Invoking it](#invoking-it).

### Option 2 — the macOS app bundle

This is the one you want if you launch it from Spotlight, Launchpad, or the
Dock.

```bash
./install-macos.sh
```

The script:

1. builds a release bundle (`dx bundle --release --platform desktop --package-types macos`),
2. stages it and renames it to **DAG-do** in `Info.plist`,
3. **records your current `XDG_DATA_HOME` / `DAGDO_DATA_DIR` into the bundle's
   `LSEnvironment`** — this is the important part, see
   [the Dock section](#putting-it-in-the-macos-dock),
4. installs to `~/Applications/DAG-do.app` with `ditto`,
5. re-registers with LaunchServices so Spotlight and the Dock pick up the new
   name and icon instead of a cached one.

To install for all users instead:

```bash
sudo DEST_DIR=/Applications ./install-macos.sh
```

Install **both**. They share the same data file and the same running window —
the bundle owns the window, the CLI pipes into it.

### Option 2b — the `dagdo` command line

```bash
cargo install --path crates/dagdo-cli
```

Puts `dagdo` on your `PATH`. Unlike `dagdo-app` this one never opens a window:
it reads and changes the graph from a terminal, talking to a running window when
there is one. See [the `dagdo` CLI](#the-dagdo-cli).

### Option 3 — run from source without installing

```bash
cargo run -p dagdo-app -- --demo
```

---

## Invoking it

```
USAGE:
    dagdo-app [OPTIONS]
    cat tasks.md | dagdo-app        import, or forward to a running window

OPTIONS:
    --file <PATH>       read and write this exact file
    --data-dir <DIR>    keep graph.json in this directory
    --demo              start from the demo graph instead of your data
    --no-save           never write to disk (scratch session)
    -h, --help          show this
```

Both spellings of the path flags work: `--file x.json` and `--file=x.json`.
An **unknown flag is an error, not a warning** — `--flie` exits with status 2
rather than silently falling back to the default location and writing your
tasks somewhere you will never look.

### Standard input

stdin is the import channel. The rules, in the order they apply:

1. **A terminal stdin is never read.** `seed::read_stdin` checks `IsTerminal`
   first; without that, launching `dagdo-app` from a shell would block forever
   waiting for input nobody is going to type.
2. **The whole of stdin is read before the window is decided on.** The pipe is
   drained to a `String` up front, so the process knows whether it has payload
   before it commits to opening anything.
3. **Empty or whitespace-only input is treated as no input at all** — you get a
   normal window, not an "import failed" complaint.
4. **The format is sniffed, not declared.** First non-blank character `{` or `[`
   → JSONL; anything else → Markdown. There is no `--format` flag and none is
   needed.
5. **If a window is already running, the text goes there and this process
   exits** without opening a second one.
6. **Import appends to your existing graph.** It never replaces it. Piping a
   file at DAG-do adds its tasks; it does not make the app "open" that file.

```bash
cat tasks.md            | dagdo-app     # markdown checklist
cat tasks.jsonl         | dagdo-app     # explicit records
pbpaste                 | dagdo-app     # whatever is on the clipboard
echo "buy a plant"      | dagdo-app     # a single bare line is a valid task
```

### Forwarding to a running window (Unix only)

Piping into a second process would give you two disconnected graphs in two
windows, and the one you were looking at would never hear about it. So on
startup the process tries to connect to a per-user Unix socket:

```
${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}/dagdo-$USER.sock
```

- **Something answers** → the text is written, the write side is half-closed so
  the reader sees EOF, the reply (`queued`) is printed to stderr, and this
  process exits without ever opening a window.
- **Nothing answers** → this process binds the socket itself and becomes the
  instance that receives future pipes. A socket file left behind by a crash
  cannot be connected to, so a failed connect followed by a failed bind means
  it is stale and gets removed — otherwise one crash would lock out every
  future launch.
- **The socket is removed on clean exit.**

Consequences worth internalising:

> **The sender cannot see import warnings.** The reply is literally the word
> `queued`, sent *before* the UI has applied anything. Unresolved `@after`
> references, duplicate-link notices, and every other warning print to the
> **receiving** process's stderr — which, for a Dock-launched app, goes nowhere
> you will see. Validate before you pipe. This is exactly why the
> [agent skill](#agent-skill) ships a validator.

> **Piping into a cold `dagdo-app` opens a GUI in the foreground and blocks
> your shell** until somebody closes the window. Fine interactively, fatal in a
> script. Start the app detached first, or use `scripts/dagdo-add.sh`, which
> handles it.

> **Forwarding is Unix-only.** The whole `ipc` module is behind `#[cfg(unix)]`
> and compiles away elsewhere; on other platforms each pipe starts its own
> process.

### Keys

`?` toggles the in-app help pane, which is the authoritative list. The ones
that matter for getting data in and out:

| key | does |
|---|---|
| `q` | focus the add-task field (see [typing a name you already have](#typing-a-name-you-already-have)) |
| `↑` `↓` | in that field, pick an existing task instead of creating one |
| `s` | fuzzy find by name |
| `i` | open the bulk paste box (same parser as stdin) |
| `y` / `k` | sync the trackers now (see [reviewing a sync](#reviewing-a-sync-before-it-lands)) / integration credentials |
| **`!`** | **send feedback — a bug or an idea** (see [the feedback loop](#the-feedback-loop--feedbacklog-and-polling-it)) |
| `⏎` / `x` | complete / reopen the selection |
| `c` / `a` | show completed / only actionable |
| `m` | Focus Mode: one startable task and nothing else (see [Plan Mode and Focus Mode](#plan-mode-and-focus-mode)) |
| `g` | wrap the selection in a new parent |
| `dd` | delete the selection (`ddd` if it is unfinished) |
| `]` | go into the selected task, making it the whole canvas |
| `[` / `u` | come back up one level, landing where you were (right-click too) |
| `⇥` / `⇧⇥` | cycle the boxes at this level (see [navigating with the brackets](#navigating-with-the-brackets-and-)) |
| `o` / `O` | open the selected task's link / add or change it (see [links on a task](#links-on-a-task)) |
| `space` | fold the selection away, or open it back up |
| `⇧space` | fold or open everything at this level and below |
| `f` / `r` | fit to screen / flip flow → ↓ |
| `⌃Z` / `⌘Z` | undo |
| `esc` | close the topmost thing, then clear the selection |

### Plan Mode and Focus Mode

The canvas is **Plan Mode**: look at tasks, add them, move their relationships
around. **Focus Mode** is for doing one of them. Press `m` with a task selected
and the window shows that task alone, under the words *Do One Thing at a Time*:
its title, notes and link, what finishing it unblocks, and how far along its
parent is.

- **You can only focus on a task you can start.** Ask for one you cannot, such
  as a parent or a blocked task, and DAG-do asks which startable task on the way
  to it you will do. With one candidate it goes straight there.
- **`m` with nothing selected** offers every startable task at this level.
- **`⏎` finishes the task and moves on**: to what it unblocked, or else to what
  is left under the same parent. With several candidates it asks. With none it
  returns to Plan Mode.
- **`[` and `]` move to the previous or next startable task under the same
  parent**, however deep it sits. A task with no parent cycles through
  everything startable. The cycle wraps.
- **`b` adds a task that blocks this one, `s` adds a subtask.** Type the name
  and press `⏎`. Focus moves to the new task, since it is now the one to do
  first. A blocker is filed beside the task it blocks, under the same parent.
  Unlike the add field in Plan Mode, a name you already have is not questioned.
- **`o` opens the link, `!` sends feedback, `m` or `esc` returns to Plan Mode.**
  No other key does anything, so nothing can be rearranged by accident.
- **The mode is not saved.** Every launch starts in Plan Mode.

The bracket keys below are part of Plan Mode. `]` narrows the canvas to one
subtree; it does not start Focus Mode.

### Navigating with the brackets and `⇥`

Two keys, and they are orthogonal: **the brackets change level, `⇥` chooses which
box to change level on.**

```
]        go into the selected task — it becomes the whole canvas
[        come back up one level, landing on the task you just left
⇥  ⇧⇥    cycle the boxes at this level
u        same as [ (it came first, and it stays)
```

So `⇥ ] ⇥ ]` walks down a branch, and `[ [ [` walks back out without losing your
place. Every filter, and the add field, applies to the subtree you are in alone.

- **`⇥` cycles what you can see**, every visible box at this level, not only the
  actionable ones. Narrowing the cycle is what `a` and `c` are for — filtering
  again here would mean `⇥` skipping a box that is plainly on screen. Membership
  is read straight off the layout, so "visible" means whatever the frame,
  completed, actionable and search filters actually left drawn.
- **`⇥` stays at one level.** It cycles the children of the task you are in (or the
  parentless tasks at the top level), never wandering into nested boxes —
  that is what keeps it orthogonal to the brackets. To reach a nested box, `]`
  into its container first.
- **`⇥` from nothing selected starts at the first**, which makes it a way in as
  well as a way along; `⇧⇥` from nothing starts at the last, so the far end is
  one press away. The cycle wraps at both ends.
- **The cycle is ordered by when tasks were added**, not by where they sit, so it
  does not reshuffle when the layout reflows.
- **Going down prefers work.** `]` lands on the first box inside that is
  actionable, or that contains something actionable — so `]` can be pressed
  straight away again with intent. Where nothing can be started it falls back to
  the first visible box, because a branch full of blocked work is still worth
  walking. An empty task lands on nothing, which is the point of going into one.
- **Coming back up lands where you were.** `[` selects the task it just came out
  of, so `[` then `]` is a round trip. Without that, walking back up loses your
  place and you have to find the branch again.
- **`space` folds without changing level.** It shuts or opens the selected boxes
  — the keyboard's version of double-clicking a parent, and the two run the same
  code. Unlike the double-click it takes the whole selection, so a marquee folds
  in one press. `⇧space` does every box at this level and below.
- **A mixed set folds rather than flipping box by box.** Flipping each would
  leave a mixed set mixed, so pressing the key twice would not return you to
  where you started — the same call completion makes. Boxes with nothing inside
  are skipped: marking a leaf collapsed draws no differently, then needs a press
  to undo something that never looked like it happened.
- **`⇧space` stays inside the current frame**, since going in already means this
  subtree is the whole canvas. It reads the graph rather than what is drawn,
  because once the top level is shut nothing below it is on screen — and a set
  built from the screen would have nothing left to open back up.
- **`]` needs exactly one task selected.** It claims which subtree becomes the
  canvas, and several selected is that question with no answer — the same reason
  nesting refuses to pick one of several parents. It says so rather than doing
  nothing.
- **A task with nothing inside opens to an empty canvas on purpose.** That is
  how you get a clean surface to break it down on.
- **These are keys, not a click.** A second click on an already-selected box used
  to go in, after a 250 ms wait to see whether it was actually the first half of
  a double-click. That made a plain click feel unresponsive and left one gesture
  doing two jobs, so it is gone: a click selects, a double-click collapses, `]`
  goes in. Nothing waits for anything.
- **`⇥` in the add field still belongs to the picker.** The field stops its own
  keys from reaching the canvas, so the two never collide.

### Arrows, and putting a step inside one

Hovering a dependency arrow reveals two controls at its midpoint:

- **✕ removes the dependency.** It used to be the whole arrow that was
  clickable, so a click aimed anywhere near one destroyed it. Only the ✕ deletes
  now; the line itself does nothing.
- **＋ puts a new task in the middle.** `A → B` becomes `A → new → B`, which is
  the step you realised was missing between two things you had already ordered.

The insertion is all-or-nothing, applied to a clone: half of it — the old arrow
gone but the new task not yet wired in — would silently drop a dependency and
make blocked work look startable. The new task inherits the *blocked* task's
parent, so it lands beside the work it was carved out of rather than at the top
level.

**＋ is not offered on a merged arrow.** When a collapsed box makes one arrow
stand for several dependencies, there is no answer to where a single task would
sit; expand the box first. It is not offered on a tracker-owned arrow either,
for the same reason ✕ is not: that structure is not ours to change.

### When the tracker disagrees

If DAG-do closes a task and the tracker refuses the write — an expired token,
usually — a pane appears at the bottom left listing exactly what to go and fix.
It is only there when something is in it: a permanent empty box in the corner is
how a warning stops being read.

Rows are grouped by tracker and then by status, because that is how you work
through them — one browser tab per tracker, and "close these" is a different job
from "reopen these". Each row opens the work item in your browser; the tracker's
own reason sits underneath it, so the fix is obvious rather than guessed at. A
task with nowhere to open reveals itself on the canvas instead.

The list rebuilds on every sync, so it empties itself once the writes succeed —
renewing the token with `k` is usually all it takes.

### Links on a task

A task can carry one link, shown in the details pane and nowhere else — a box has
room for one thing, and that is the title. `O` adds or changes it, `o` opens it in
your browser.

- **Imported tasks keep the tracker's link and refuse yours.** Every sync
  rewrites `url` from the tracker, exactly as it rewrites the title, so a link
  typed here would last until the next sync and no longer. The pane says which
  tracker owns it. An imported task already has a link worth having: its own work
  item.
- **A bare host gains `https://`.** `example.com/thing` is what pasting half an
  address bar gives you, and refusing it would be pedantry.
- **A scheme the OS opener cannot use is refused when you save it**, not when you
  press `o`. `ftp://`, `file://` and friends fail at the one moment the link is
  supposed to work, which is the worst time to find out. Newlines are refused
  too: they would let a crafted link become a second argument to the opener.
- **Emptying the field removes the link**, the same answer an emptied credentials
  field gives.
- **A rejected link keeps the field and the text.** Something needs fixing, and
  asking you to paste the URL again is a poor way to say so.
- **Setting one is undoable**, in the same history as every other edit.

### The picker under the add field

From the second character on, the `q` field lists existing tasks whose names look
like what you are typing — fuzzy, the same matcher `s` uses, best match first.
It is the same insight as the dialog below, offered early enough to act on: you
cannot link to a task you did not know was there.

```
q  parser▌
────────────────────────────────────────────────
  CREATE   “parser”                          ⏎
  BLOCKER  ADO #467 Fix the parser    Work / Compilation Agent
  BLOCKER  fix the parser tests                          Work
  ↑↓ or tab to pick · ⏎ takes it · esc back to create
```

- **`⏎` does what it always did.** The highlight starts on *create what I
  typed*, so nothing changes until you deliberately press an arrow. `↑` `↓` and
  `tab` move it; the field is one line, so the vertical arrows were free.
- **Choosing a row links it, per the current mode** — a blocker in blocker mode,
  nested in subtask mode — through the same code the duplicate dialog's button
  runs. The `t` key still switches which.
- **With nothing selected there is nothing to link**, so a row says `GO TO` and
  takes you to the existing task instead. That is the useful answer to "does
  this already exist?" when you were not attaching it to anything.
- **A row that cannot be taken says why, before you press `⏎`.** The link is
  tried against a clone, so a cycle or a parent↔child dependency is reported
  under the highlighted row with the model's own reason.
- **The list is capped at six** and needs two characters. One character
  fuzzy-matches most of a graph, and `s` is there for real searching.
- **`esc` steps out of the picker first**, back to *create what I typed*; a
  second `esc` stops typing, as before.
- **Equal matches are ordered by title**, because the highlight is an index into
  this list — rows must not reshuffle between keystrokes while the cursor sits
  still.
- **The exact-name dialog below still fires.** The picker is easy to type past,
  and an exact collision is the case most likely to be a genuine mistake, so it
  stays as the last guard.

### Typing a name you already have

A title is a handle people reuse. Typing "Sprint 2" into the add field when a
"Sprint 2" already exists is usually a *reference* to that task — make it the
blocker of these three things — rather than a request for a second task with the
same name. So the field asks instead of guessing, and offers four answers: link
the existing one, create another anyway, fix the name, or go and look at the one
you have.

- **The match is exact and case-sensitive.** This dialog interrupts a keystroke
  you meant to be the end of the interaction, so a near-miss firing it would be
  worse than the odd duplicate slipping through. `Sprint 2` and `sprint 2` are
  two different tasks, because that is a distinction people make on purpose.
- **Completed tasks match too**, since wiring next sprint up against the last
  one is the point rather than an edge case. Note that a `Done` blocker holds
  nothing up — `Done` and `Dropped` both clear a dependency — so that arrow
  starts inert and begins to bite if you reopen it.
- **Titles are not identity.** Every task has its own `TaskId`, so "create
  another anyway" is a real answer and not a workaround. Two tasks with one name
  are legal; they are told apart in the dialog by the path they sit at.
- **Linking never moves a task that is already filed.** In blocker mode the
  arrow is purely additive. In subtask mode, nesting would have to re-parent the
  existing task — so it is only offered when the task has no parent to lose.
  Otherwise the dialog says why and offers the blocker link in its place. This is
  what stops typing `Work` from dragging an entire integration container, and
  everything imported under it, beneath whatever you had selected.
- **A refusal happens before the button, not after.** The links are tried
  against a clone, so a cycle or a parent↔child dependency is reported in the
  dialog with the model's own reason, all-or-nothing.
- **This is the `q` field only.** stdin and the paste box are unchanged: import
  still appends, still has no update path, and re-sending the same lines still
  creates duplicates. A piped import cannot ask you anything — the sender only
  ever gets back the word `queued`.

### Reviewing a sync before it lands

A sync runs at startup, on `y`, and on the way out. The first two stop and show
you what they are about to do: one row per box that would appear and per status
that would move under you, each with an `✕`. `⏎` takes the rest, `esc` takes
none of it.

- **Nothing is written until you accept.** The list comes from running the real
  merge against a *clone* of the graph and the snapshot, so it cannot drift from
  what actually happens — it is the same code, not a second implementation that
  predicts it.
- **An `✕` means "not now", never "never".** A held item is treated as though
  the tracker had not mentioned it: nothing is created, no status moves in
  either direction, no link is touched, and the last agreed state is carried
  forward untouched. The difference is therefore still there next sync, and it
  is offered again. Clicking `✕` again puts the row back.
- **`esc` is safe for the same reason.** The graph is untouched and the snapshot
  on disk still describes the previous sync, so the whole fetch is simply
  offered again — a dismissal costs a re-fetch, not a change.
- **A quiet sync does not ask.** No new boxes and no status moves means no
  dialog, because a prompt saying "nothing to accept" on every launch is how you
  teach someone to dismiss the one that mattered.
- **A queued status of your own is not up for review.** Ticking a ticket off
  locally still pushes on the next sync; the dialog is about what is arriving,
  not what is leaving. Holding an item does stop its push too, though — half a
  merge would leave the tracker disagreeing with the snapshot.
- **The exit sync never asks.** The window is already going away, so there is
  nobody to answer; it takes everything. This is the safe end of the choice —
  a dialog nobody can reach would strand the sync entirely.
- **Two trackers are listed separately**, because work item numbers are only
  unique within a tracker. An `✕` is remembered as `provider/key`, so one
  cannot strike out the other's row.
- **What you held back reaches the log.** The line reads `… 3 held back`, since
  "nothing changed" would be true and useless next to a review where three
  things were waved off.

---

## The `dagdo` CLI

`dagdo-app` is the window. **`dagdo`** is the same graph from a terminal, built
so an agent can drive it as comfortably as a person:

```bash
dagdo                                            # what is there right now
dagdo add "deploy" --blocked-by "write the docs"
dagdo done "write the docs"
dagdo list --actionable
dagdo view "deploy"
```

Install it alongside the app:

```bash
cargo install --path crates/dagdo-cli    # the `dagdo` binary
```

### It talks to the window when there is one

This is the part that matters, and it is not a convenience:

- **A window is open.** The window holds the graph in memory and autosaves, so
  anything written to `graph.json` underneath it is overwritten by its next
  save. `dagdo` sends the command over the same socket `cat tasks.md |
  dagdo-app` already uses, the window applies it to the live graph, and the
  change is on screen before the command returns. It also lands in the undo
  history, so `⌘Z` reverses an agent's edit like any other.
- **No window is open.** `dagdo` loads the file, applies the command and saves.

Nothing asks you which mode you are in, because the answer changes whenever the
window opens or closes. The one exception is deliberate: passing `--file` or
`--data-dir` means *that* graph, so the window is skipped entirely — it may well
have a different one open.

### One meaning, two callers

`dagdo-ops` holds every command as a pure function over a `TaskGraph`, and both
halves call it: the CLI when it owns the file, the app when a command arrives
over the socket. Neither has its own copy of what "make this a subtask of that"
means, so the two cannot drift, and the rules are tested without a socket, a
file or a renderer.

```
dagdo (CLI) ──┐
              ├──► dagdo-ops::apply(&mut TaskGraph, Command) -> Outcome
dagdo-app  ───┘
```

### Written for agents

It follows the [AXI](https://github.com/kunchenguid/axi) conventions, which
mostly amount to being unambiguous:

- **Content first.** `dagdo` with no arguments prints live tasks, not a manual.
- **Compact structured output**, with a `help:` section suggesting the next
  command — carrying real ids, not placeholders.
- **Definite empty states.** `0 tasks matched` rather than silence, so nothing
  re-runs the query to check the absence was real.
- **Idempotent.** Marking a done task done is `(no-op)` and exit 0. Only
  genuinely unsatisfiable intent fails.
- **Unknown flags are refused**, never ignored — a dropped `--actionable` would
  hand back the whole graph as though it had been filtered.
- **Errors go to stdout** in the same format as everything else, and name the
  command that fixes them. An ambiguous title lists the candidates with their
  ids, so the correction takes one turn instead of a search.
- **Exit codes**: `0` success and no-ops, `1` refused, `2` bad usage.

`--json` swaps the compact format for raw JSON if you would rather parse that.

Agents get the same surface through the vendored [skill](#agent-skill).


## File formats

Four formats, and it is worth being clear that they are four different things:

| file / channel | format | direction | lossless? |
|---|---|---|---|
| stdin, paste box | **Markdown task list** | in | no — no ids, no notes |
| stdin, paste box | **JSONL** | in | no — no `TaskId`, no notes, no goal flag |
| `graph.json` | versioned JSON document | in + out | **yes** — this is the storage format |
| `feedback.log` | **JSON Lines** | out | n/a |

### Markdown task lists — the hand-written format

Markdown task lists already cover hierarchy and completion and are what people
have in their notes. DAG-do extends them with exactly one tag, for the thing
Markdown cannot say: dependencies.

```markdown
# sprint notes            <- headings are skipped

- [ ] ship v1
  - [ ] backend
    - [x] design schema {#schema}
    - [ ] build API @after(#schema)
  - [ ] frontend
    - [ ] graph canvas @after(build API, research dagre)
- [ ] buy a plant
```

| syntax | meaning |
|---|---|
| indentation | containment — an indented bullet is a subtask of the one above it |
| `- `, `* `, `+ ` | bullet markers, all equivalent (the trailing space is required) |
| `[x]` / `[X]` | done |
| `[-]` / `[~]` | dropped (abandoned — does *not* count toward a parent's rollup) |
| `[ ]` or no box | open |
| `@after(a, b)` | dependencies, comma-separated for fan-in |
| `{#label}` | an optional stable name to reference the task by |
| anything else | **skipped** |

Details that bite:

- **A tab counts as 4 columns** for nesting. Mixing tabs and spaces in one
  document nests in ways you did not intend.
- **`{#label}` is import-local.** The model has no notion of labels; they only
  resolve within the same document. `@after(#schema)` will never match a task
  already in your graph.
- **A bare title in `@after(...)` resolves within the import first, then falls
  back to titles already in the graph** — first match wins. This is the
  supported way to hang new work off existing tasks. Copy the title exactly.
- **A document with no bullets anywhere is treated as a plain list**, one task
  per line — the "paste some names in" case. As soon as a single bullet
  appears, unmarked lines become prose and are skipped. Headings (`#`) are
  never tasks either way.
- **Empty titles are skipped**, so `- [ ] {#x}` produces nothing.

### JSONL — the machine format

One JSON object per line. Meant for export and scripting, not typing.

```jsonl
{"id":"backend","title":"backend"}
{"id":"schema","title":"design schema","status":"done","parent":"backend"}
{"id":"api","title":"build API","parent":"backend","after":["schema"]}
{"title":"ship v1","after":["api"]}
```

| field | type | required | meaning |
|---|---|---|---|
| `title` | string | **yes** | the task text; the only required field |
| `id` | string | no | handle for `parent` / `after`. **Import-local — never stored** |
| `status` | string | no | `done`/`complete`/`completed`/`x` → done; `dropped`/`cancelled`/`canceled`/`abandoned` → dropped; **absent or anything else → open** |
| `parent` | string | no | an `id` or exact `title` **of another record in this same import** |
| `after` | string[] | no | `id`s or exact `title`s this task waits on; list several for fan-in |

Parser tolerances, because a pasted array is a natural thing to hand it:

- Bare `[` and `]` lines are skipped, and one trailing comma per line is
  stripped — so a pretty-printed JSON array pasted whole parses fine.
- Blank lines are skipped.
- **Records may appear in any order.** `parent` is resolved after the entire
  input is read, so a child may be listed before its parent.
- **Unrecognised fields are ignored silently.** So are `notes` and the goal
  flag — neither can be set through import.
- A malformed line is a **hard error reporting the 1-based line number**, and
  it rejects the whole import.

Rules that bite:

- **`parent` only ever looks inside the import.** Naming a task that already
  exists in the graph creates an orphan, with **no error and no warning**. To
  attach new work to something existing, use `after` (which *does* fall back to
  the graph) and re-parent in the UI.
- **Import always appends. There is no update path.** Re-sending the same lines
  creates duplicates. Never re-pipe to "fix" something.
- **A cycle rejects the entire import**, all-or-nothing, and the check spans
  containment and dependencies *together*. One unresolvable `after` is much
  milder: that single link is dropped with a warning and every task still
  lands.
- Import is built against a **clone** of the graph and only swapped in on
  success, so a rejected import leaves no trace.

### `graph.json` — the storage format

Not the import format. JSONL is deliberately lossy — it carries no `TaskId`, so
round-tripping through it would mint fresh ids on every load and break task
identity across sessions. `graph.json` keeps everything:

```json
{
  "version": 1,
  "tasks": [
    {
      "id": "3f2b…",
      "title": "build API",
      "notes": "",
      "status": "Open",
      "is_goal": false,
      "created_at": 12,
      "external": null
    }
  ],
  "edges": [{ "from": "3f2b…", "to": "9a1c…", "kind": "SubtaskOf" }],
  "view": { "collapsed": [], "offsets": [], "flow": null }
}
```

- `version` is a format number, currently `1`. **A file written by a newer
  build is refused, not guessed at.**
- `status` is `Open` | `Done` | `Dropped`. `created_at` is the graph's stable
  sort key — layout ties are broken by insertion order, so ordering by random
  UUID bytes would reshuffle the whole diagram on every add.
- `edges` are `{from, to, kind}` over task ids. `SubtaskOf` is child→parent,
  `Blocks` is blocker→blocked.
- `view` is UI state (collapsed nodes, manual nudges, flow direction, filters).
  Enum-valued fields are stored as strings so an unknown value from a future
  version degrades to a default instead of failing the whole load.
- **Writes are atomic**: temp file in the same directory → `write` → `sync_all`
  → `rename` over the target. A crash mid-save leaves the previous version
  intact. The `sync_all` matters — without it the rename can land before the
  contents do.
- **A read failure never starts you empty.** A blank canvas looks exactly like
  having lost everything, so a malformed or unreadable file surfaces the error,
  shows it on the canvas, and **disables saving** so the file survives for
  inspection.
- **Read-only from outside.** The running app owns this file and will overwrite
  anything you write into it. Query it, do not edit it:

  ```bash
  jq -r '.tasks[] | "\(.status)\t\(.title)"' \
    "${DAGDO_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/dagdo}/graph.json"
  ```

### `feedback.log` — JSON Lines

Covered in [the feedback loop](#the-feedback-loop--feedbacklog-and-polling-it).

---

## Where data lives (and the config gotchas)

There is no `dagdo.toml`. Configuration is entirely flags plus two environment
variables, resolved **most-specific first**:

```
--file <PATH>          exact file, wins over everything
--data-dir <DIR>       directory; the file inside is always graph.json
DAGDO_DATA_DIR         directory (ignored when empty)
$XDG_DATA_HOME/dagdo   only if XDG_DATA_HOME is an absolute path
~/.local/share/dagdo   the fallback
```

`feedback.log` is always written **beside** the graph file, whichever of these
won. With `--file ~/notes/work.json`, feedback goes to
`~/notes/feedback.log` — not to the default data directory.

### Gotchas

- **`~/.local/share`, not `~/Library/Application Support`.** DAG-do follows the
  XDG spec on macOS too. The platform convention is the other path, but one
  predictable location across macOS and Linux beats two. If you go looking in
  `~/Library` you will not find it.
- **A relative `XDG_DATA_HOME` is ignored, per the spec.** Setting
  `XDG_DATA_HOME=.local/share` silently gets you `~/.local/share/dagdo`, not
  what you meant.
- **An empty `DAGDO_DATA_DIR` is ignored**, so `DAGDO_DATA_DIR= dagdo-app`
  falls through to XDG rather than writing to the current directory.
- **`--file` and `--data-dir` are not interchangeable.** `--data-dir` always
  appends `graph.json`; `--file` uses the path verbatim. `--data-dir foo.json`
  creates a *directory* called `foo.json`.
- **`--no-save` still resolves the feedback path.** Submitting feedback is a
  deliberate act, not the background autosave that flag turns off — so `!`
  writes even in a scratch session.
- **No `$HOME` and no `$XDG_DATA_HOME` means no saving at all.** The app runs
  and says so on the canvas rather than refusing to start.
- **Autosave is derived from signal changes**, so anything that mutates the
  graph or the view writes the file. There is no explicit save.
- **Two data directories is the classic failure**, and it is almost always the
  Dock. Read on.

### `Dioxus.toml` (build-time config)

`crates/dagdo-app/Dioxus.toml` configures the bundle: the app name (`DAG-do`),
identifier `dev.dagdo.app`, category, and the descriptions that end up in
`Info.plist`. Two gotchas:

- **It is per-crate, so `dx` must run from `crates/dagdo-app/`.** Running `dx`
  from the workspace root does not find it. `install-macos.sh` already `cd`s in.
- **Exactly one renderer feature at a time.** `dx` derives the Rust target from
  the enabled feature, so `desktop`, `web` and `mobile` are mutually exclusive
  and `--platform` must match. Only `desktop` is exercised; `web` and `mobile`
  are declared to keep the path open, not because they work.

---

## Putting it in the macOS Dock

```bash
./install-macos.sh            # → ~/Applications/DAG-do.app
```

Then open it once from Spotlight or Launchpad, right-click its Dock icon, and
choose **Options → Keep in Dock**.

### The gotcha this script exists to solve

**An app launched from the Dock does not inherit your shell.** Nothing in
`.zshrc` is visible to it. So if you set `XDG_DATA_HOME` or `DAGDO_DATA_DIR`
there:

- launched from the terminal → your configured directory
- launched from the Dock → `~/.local/share/dagdo`

Two graphs. Same app. Neither one wrong, and nothing tells you. Tasks you added
this morning are simply absent this afternoon.

`install-macos.sh` fixes this by writing those variables into the bundle's
`Info.plist` under **`LSEnvironment`**, which LaunchServices applies to
Dock/Spotlight/Launchpad launches. Only the two variables that decide where data
lives are passed through — anything the app resolves for itself is left alone.

The consequences:

- **Re-run `install-macos.sh` after changing `XDG_DATA_HOME` or
  `DAGDO_DATA_DIR`.** The plist is a snapshot taken at install time; your shell
  moving on does not move the bundle with it.
- **Re-run it after changing the code**, obviously — it rebuilds and reinstalls.
- **`LSEnvironment` is deleted and rewritten on every install**, so removing a
  variable from your shell and reinstalling correctly removes it from the
  bundle.
- If neither variable is set, the script says so and both launch paths agree on
  `~/.local/share/dagdo`.

To check what a bundle actually recorded:

```bash
/usr/libexec/PlistBuddy -c "Print :LSEnvironment" \
  ~/Applications/DAG-do.app/Contents/Info.plist
```

### Other macOS specifics

- **The install replaces rather than merges.** The old bundle is `rm -rf`'d
  first, because copying over it leaves stale files from the previous build.
- **`ditto`, not `cp -R`** — it preserves bundle structure and resource forks.
- **`lsregister -f` is run afterwards.** LaunchServices caches bundle metadata,
  and without this the old name or a stale icon lingers in Spotlight and the
  Dock. If a rename does not take, that cache is the first suspect.
- **`DEST_DIR` defaults to `~/Applications`** because it needs no `sudo` and
  still appears in Spotlight, Launchpad and the Dock. Use
  `sudo DEST_DIR=/Applications ./install-macos.sh` for all users.
- **Gatekeeper**: the bundle is unsigned. First launch may need
  right-click → Open, or an approval in System Settings → Privacy & Security.
- **Piping still works while the Dock app is running** and lands in that same
  window, via the Unix socket:

  ```bash
  cat tasks.md | dagdo-app
  ```

---

## Development lifecycle

### 1. Build and test

```bash
cargo test --workspace          # 188 tests, all green as of this writing
cargo clippy --workspace --all-targets
cargo fmt --all
```

Tests are unit tests beside the code plus integration tests in
`crates/*/tests/`, including property tests (`proptest`) over the model's
invariants. `crates/dagdo-app/src/canvas.rs` carries its own substantial test
module.

**WASM safety is a real constraint, not an aspiration.** `dagdo-model` and
`dagdo-layout` must keep compiling for `wasm32-unknown-unknown`. Persistence and
HTTP dependencies are deliberately declared by the crates that need them and
never hoisted to workspace level where the model could reach them. Before adding
a dependency to either crate:

```bash
cargo build -p dagdo-model -p dagdo-layout --target wasm32-unknown-unknown
cargo tree -p dagdo-model      # a guard, not a formality
```

(`uuid` needs its `js` feature on wasm32 for exactly this reason — without it
the web build fails on a missing RNG, which would only surface at bundle time.)

### 2. Iterate on the UI

```bash
cd crates/dagdo-app
dx serve --platform desktop
```

Hot reload for `rsx!` and the inline `STYLE` string. Point it at a scratch graph
so you are not editing real tasks while you debug:

```bash
cargo run -p dagdo-app -- --demo --no-save
cargo run -p dagdo-app -- --data-dir /tmp/dagdo-scratch
```

`--demo` starts from the built-in fixture, and it is **opt-in** on purpose:
filling a fresh data file with sample tasks would be presumptuous.

### 3. Exercise the import paths

Both the paste box (`i`) and stdin go through the same `dagdo-import` parser, so
a fixture tested one way is tested both:

```bash
printf '{"id":"a","title":"first"}\n{"title":"second","after":["a"]}\n' \
  | cargo run -p dagdo-app -- --data-dir /tmp/dagdo-scratch
```

### 4. Install the build you want to live with

```bash
cargo install --path crates/dagdo-app     # the CLI
./install-macos.sh                        # the Dock app
```

### 5. Use it, and press `!` when something is wrong

Which is the next section.

---

## The feedback loop: `!`, `feedback.log`, and polling it

The development lifecycle closes through a log the app writes and you (or an
agent) read back.

### Writing: the `!` key

Press **`!`** anywhere on the canvas. A sheet opens with two chips — **bug** or
**idea** — a textarea, and the target path shown at the bottom. `⌘⏎` or `⌃⏎`
sends; `esc` or clicking outside cancels.

Two chips and no more, deliberately: a longer list mostly produces mis-filed
entries.

The sheet swallows every keystroke while it is open, so canvas shortcuts cannot
fire while you are typing a report *about* those shortcuts.

### The file

`feedback.log`, written **beside `graph.json`**, one JSON object per line:

```jsonl
{"at":"2026-07-27T16:41:03Z","kind":"idea","version":"0.1.0","text":"fit-to-view should respect the help pane"}
{"at":"2026-07-27T16:52:18Z","kind":"bug","version":"0.1.0","text":"dragging out of a collapsed parent\ndrops the edge"}
```

| field | meaning |
|---|---|
| `at` | UTC ISO 8601, second resolution |
| `kind` | `bug` or `idea` |
| `version` | `CARGO_PKG_VERSION` of the build that wrote it — so you can tell a fixed report from a live one |
| `text` | the note, trimmed, verbatim |

Why this shape:

- **`.log` says what it is** — append-only, chronological, never rewritten. A
  crash mid-write can cost at most the entry being added.
- **JSON per line, rather than a delimited text log.** Feedback is free text: a
  plain log with a `--- date ---` separator falls apart the first time someone
  writes that separator inside a bug report. There is a test for exactly this —
  multi-line feedback containing a fake delimiter *and* a fake JSON object
  stays on one line and reads back whole.
- **Blank notes write nothing** — an empty submission does not even create the
  file.
- **One entry is always exactly one line**, which is what makes `tail -f` a
  legitimate event stream.

### Reading: `./read-feedback.sh`

```bash
./read-feedback.sh          # everything
./read-feedback.sh bug      # only bugs
./read-feedback.sh idea     # only ideas
```

Resolves the same `DAGDO_DATA_DIR` → `XDG_DATA_HOME` → `~/.local/share` chain
the app does, and prints each entry as a header line plus indented body:

```
[bug ] 2026-07-27T16:52:18Z  v0.1.0
       dragging out of a collapsed parent
       drops the edge

2 entries
```

A line that is not valid JSON is reported and skipped rather than aborting the
read — a partial write from a crash should not hide everything after it. No log
yet is a normal exit, not an error.

This is the script to point an agent at: *"read `./read-feedback.sh bug` and fix
the top one."*

### Polling: `./watch-feedback.sh`

```bash
./watch-feedback.sh
```

Emits exactly one line per entry, as it is written:

```
FEEDBACK [bug] dragging out of a collapsed parent / drops the edge
FEEDBACK [idea] fit-to-view should respect the help pane
```

It is a plain event source, meant to be the input to a background watcher — a
`while read` loop, a notifier, or an agent session that reacts to each line.

The implementation details are all about not missing events:

- **`tail -F`, not `-f`.** The log may not exist yet; `-F` retries instead of
  failing, so you can start the watcher before ever pressing `!`.
- **`-n +1` replays the whole file**, so nothing written before the watcher
  started is missed. If you only want *new* entries, note the current line count
  first and skip that many.
- **`mkdir -p` on the data directory**, so `tail -F` has something to watch.
- **`python3 -u` plus `flush=True` on every line.** A buffered stage here would
  hold events until the buffer filled, which for occasional feedback could be
  hours. This is the difference between a live stream and a daily digest.
- **Newlines in an entry are collapsed to ` / `**, so one entry is always
  exactly one event and a downstream `while read line` cannot desynchronise.
- **Unparseable lines are emitted as `FEEDBACK [unparseable] …`** rather than
  dropped — a corrupted line is itself worth knowing about.

A minimal reactor:

```bash
./watch-feedback.sh | while IFS= read -r line; do
    case "$line" in
        "FEEDBACK [bug]"*) osascript -e "display notification \"$line\"" ;;
    esac
done
```

### The whole loop

```
use the app  →  press !  →  feedback.log (append-only JSONL)
      ↑                              │
      │                    read-feedback.sh (batch)
 install-macos.sh                    │  watch-feedback.sh (stream)
 cargo install                       ↓
      ↑                          fix it
      └────── cargo test ────────────┘
```

The `version` field is what makes this work over time: an entry written by
`v0.1.0` against a `v0.2.0` build is very likely already fixed.

---

## Agent skill

This repository vendors the DAG-do [agent
skill](https://code.claude.com/docs/en/skills) at **[`.skills/dagdo/`](.skills/dagdo/)**,
so an agent working in this checkout can change the graph without being told how.

It is written around [the `dagdo` CLI](#the-dagdo-cli), which is the whole
surface it needs: adding, completing, editing and linking, with placement done
in the same call that creates a task. It deliberately says nothing about
[bulk import](#bulk-import-scripts) — import only ever *appends*, so an agent
that reached for it could not fix its own mistakes.

```
.skills/dagdo/
├── SKILL.md      what the agent reads: the commands, and how to build a tree
└── REFERENCE.md  the constraints behind a refusal, state vs status, exit codes
```

`SKILL.md` stays short enough to be worth loading in full; `REFERENCE.md` is
where an agent looks after a command is refused. If you change what the CLI
enforces, change `REFERENCE.md` with it.

To make it available outside this repository, link it into your skills
directory:

```bash
ln -s "$PWD/.skills/dagdo" ~/.claude/skills/dagdo
```

### Bulk import scripts

`scripts/` holds the JSONL import path, which is still the fastest way to get a
document's worth of tasks in by hand. It appends only — anything that changes an
existing task goes through the CLI.

```
scripts/
├── dagdo-add.sh      validate → ensure a window is up → pipe in
├── validate.py       check JSONL before it reaches the app
└── dagdo_paths.py    resolve the data directory exactly as the app does
```

Use it:

```bash
cat <<'EOF' | scripts/dagdo-add.sh
{"id":"schema","title":"design the schema"}
{"id":"api","title":"build the API","after":["schema"]}
{"title":"ship v1","after":["api"]}
EOF
```

`dagdo-add.sh` wraps `... | dagdo-app` with the two things that make it safe to
run unattended:

1. **It validates first**, because a running window swallows every warning (see
   [forwarding](#forwarding-to-a-running-window-unix-only)). `validate.py`
   re-implements the importer's resolution rules — id-then-title lookup,
   import-local `parent`, `after` falling back to titles in `graph.json`, and a
   cycle check spanning both edge kinds together — and reports what *will*
   silently vanish. Markdown is passed through untouched; the validator only
   understands the JSON side.
2. **It starts the app detached when no window is up**, via `open -a "DAG-do"`
   with a `nohup dagdo-app` fallback, then waits up to 30s for the socket. This
   is what stops a cold pipe from blocking the shell on a foreground GUI. It
   probes the socket by actually connecting, because a socket file left by a
   crash still exists but refuses connections.

The [File formats](#file-formats) section is the authority on what the importer
accepts. If you change the import parser, change `validate.py` with it.

---

## Repository layout

```
crates/
├── dagdo-model/     pure domain: Task, TaskId, EdgeKind, TaskGraph, invariants, queries
│                    no I/O, no async, no persistence — WASM-safe, and kept that way
├── dagdo-layout/    TaskGraph → positioned boxes and edge polylines (dagre). Pure, WASM-safe
├── dagdo-import/    Markdown + JSONL parsing and application. Pure — shared by stdin and the paste box
├── dagdo-ops/       every command as a pure function over a TaskGraph. Pure — shared by the CLI and the app,
│                    which is what stops the two from meaning different things by the same name
├── dagdo-store/     versioned JSON document, atomic writes, XDG path resolution
├── dagdo-config/    integrations config file
├── dagdo-creds/     token storage, and where it is read from
├── dagdo-sync/      provider-agnostic merge: the Base snapshot, reconcile, the review plan
├── dagdo-ado/       the Azure DevOps provider (optional, behind a feature)
├── dagdo-cli/       the `dagdo` binary
│   ├── main.rs      clap surface: subcommands, flags, exit codes
│   ├── transport.rs window-or-file: the socket when one is up, graph.json when not
│   ├── render.rs    outcomes → what an agent reads, plus the next-step suggestions
│   └── toon.rs      the compact output format
└── dagdo-app/       Dioxus desktop UI
    ├── canvas.rs    the whole interface: layout, gestures, undo, autosave, dialogs
    ├── cli.rs       hand-parsed flags (four of them; an arg crate would be overkill)
    ├── seed.rs      resolve opening state from flags + stdin, park it for first render
    ├── ipc.rs       the Unix socket: forwards pipes, and answers `dagdo` commands
    ├── integrations.rs  assembling providers, fetching, applying, writing back
    ├── feedback.rs  the `!` key's log writer
    ├── search.rs    fuzzy find and the add-field picker's ranking
    └── fixture.rs   the --demo graph

install-macos.sh     build + install the Dock app, recording the data directory
read-feedback.sh     print feedback.log
watch-feedback.sh    stream feedback.log, one line per entry
.skills/dagdo/       the agent skill
```

The dependency direction is strict: `model` knows nothing about `layout`,
`import`, `store` or the UI. Layout is presentation and lives outside the model;
persistence is I/O and lives outside both. `ops` is the same discipline applied
to commands — it depends on `model` alone, which is what lets the CLI and the app
share it without either dragging the other in.

### Known direction

- SQLite is the eventual home for storage — the incremental change log that
  bidirectional sync needs is genuinely awkward in a flat file. It is not there
  yet because nothing reads a change log until that sync exists, and a schema
  with no reader is a schema to migrate for no reason.
- `ExternalRef` on `Task` is the hook for provider sync (Todoist first).
  `SubtaskOf` round-trips to a provider's `parent_id`; `Blocks` has no
  representation upstream, which is why dependency arrows are drawn dashed —
  if it does not sync, the UI says so.
