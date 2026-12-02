//! The graph canvas.
//!
//! Increment 2b: the go/no-go gate on Dioxus. It renders the fixture graph as
//! SVG and supports pan, zoom, node dragging, selection and collapse.
//!
//! The reason SVG is a good fit here: **every node is a DOM element with its own
//! `onmousedown`, so the browser does hit-testing.** There is no manual
//! rect-containment scan on the interaction path, and nested boxes get
//! innermost-wins behaviour for free from event ordering.
//!
//! Two rendering rules follow from the model's two edge kinds:
//!
//! - `SubtaskOf` is drawn as **containment** — a child sits inside its parent's
//!   box, smaller. No arrow: the nesting *is* the relationship.
//! - `Blocks` is drawn as a **dashed arrow**. Dashed because these edges are
//!   local-only and will never sync to Todoist; the styling is a standing
//!   reminder rather than decoration.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use dioxus::prelude::*;
use futures_util::StreamExt;

use dagdo_layout::{Flow, Layout, Options, Point, PositionedNode, Rect, layout};
use dagdo_model::{EdgeKind, Status, Task, TaskGraph, TaskId};


type Offsets = HashMap<TaskId, (f64, f64)>;

/// A restore point for undo.
///
/// The whole graph is cloned rather than recording an inverse operation per
/// edit. A personal task list is small, `TaskGraph` is cheap to clone, and
/// hand-written inverses are a standing source of bugs — get one wrong and undo
/// quietly corrupts the graph instead of failing loudly.
///
/// Offsets ride along because a drag can end in either a move or a restructure,
/// and undo should reverse whichever happened. View state — zoom, collapse,
/// selection — is deliberately excluded: those are ways of looking at the tasks,
/// not changes to them.
#[derive(Clone)]
struct Snapshot {
    graph: TaskGraph,
    offsets: Offsets,
}

/// Plenty for hand editing, and bounded so a long session cannot grow without
/// limit.
const UNDO_LIMIT: usize = 100;

fn capture(graph: Signal<TaskGraph>, offsets: Signal<Offsets>) -> Snapshot {
    Snapshot {
        graph: graph.read().clone(),
        offsets: offsets.read().clone(),
    }
}

fn remember(mut history: Signal<Vec<Snapshot>>, snapshot: Snapshot) {
    let mut h = history.write();
    h.push(snapshot);
    let excess = h.len().saturating_sub(UNDO_LIMIT);
    if excess > 0 {
        h.drain(0..excess);
    }
}

/// Room left for the chrome that floats over the canvas, so fitting does not
/// tuck boxes under the HUD or behind the help pane.
const CHROME_TOP: f64 = 96.0;
const CHROME_EDGE: f64 = 24.0;

/// Frame the whole graph in the window.
///
/// A chain costs one rank per dependency and nothing wraps, so any long chain
/// eventually leaves the viewport. This is the escape hatch.
fn fit_to_view(
    root: Signal<Option<std::rc::Rc<MountedData>>>,
    bounds: Rect,
    mut view: Signal<View>,
) {
    let Some(handle) = root.read().clone() else {
        return;
    };
    if bounds.w <= 0.0 || bounds.h <= 0.0 {
        return;
    }
    // The viewport size has to be asked for, so this lands a frame later.
    spawn(async move {
        let Ok(rect) = handle.get_client_rect().await else {
            return;
        };
        // A zero measurement means the element is not laid out yet; fitting to
        // it would zoom to the minimum for no reason.
        if rect.size.width < 1.0 || rect.size.height < 1.0 {
            return;
        }
        let usable_w = (rect.size.width - CHROME_EDGE * 2.0).max(120.0);
        let usable_h = (rect.size.height - CHROME_TOP - CHROME_EDGE).max(120.0);

        // Never magnify: blowing a two-box graph up to fill the window looks
        // broken, and 1.0 is the size everything was designed at.
        let zoom = (usable_w / bounds.w).min(usable_h / bounds.h).clamp(0.15, 1.0);

        view.set(View {
            zoom,
            pan_x: CHROME_EDGE + (usable_w - bounds.w * zoom) / 2.0 - bounds.x * zoom,
            pan_y: CHROME_TOP + (usable_h - bounds.h * zoom) / 2.0 - bounds.y * zoom,
        });
    });
}

/// A line for the corner of the screen, and how it should read.
///
/// Carried rather than inferred: a refusal and a confirmation are both just
/// strings, and colouring them the same makes "that is not allowed" look like
/// "that worked".
#[derive(Clone, PartialEq, Default)]
struct Note {
    text: String,
    problem: bool,
}

impl Note {
    fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), problem: false }
    }

    /// Something was refused, or failed.
    fn problem(text: impl Into<String>) -> Self {
        Self { text: text.into(), problem: true }
    }

    fn clear() -> Self {
        Self::default()
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

type SyncOutcome = (Vec<crate::integrations::Fetched>, Vec<String>);

use crate::integrations::Written;

/// The task carrying a given tracker's work item, if it is still in the graph.
fn task_for_key(graph: &TaskGraph, provider: &str, key: &str) -> Option<TaskId> {
    graph
        .tasks()
        .find(|t| {
            t.external
                .as_ref()
                .is_some_and(|x| x.provider == provider && x.remote_id == key)
        })
        .map(|t| t.id)
}

/// CloseRequested and Destroyed can both arrive for one quit, and a sync is
/// slow enough that running it twice would be obvious.
fn already_synced_out() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static DONE: AtomicBool = AtomicBool::new(false);
    DONE.swap(true, Ordering::SeqCst)
}

/// Kick off a sync on a background thread.
///
/// Free-standing rather than a closure so both the mount handler and the
/// keypress can call it — a closure capturing the config could only be moved
/// into one of them.
fn begin_sync(
    config: dagdo_config::Config,
    graph_path: std::path::PathBuf,
    tx: futures_channel::mpsc::UnboundedSender<SyncOutcome>,
    mut syncing: Signal<bool>,
    mut note: Signal<Note>,
) {
    if syncing() {
        return;
    }
    if config.active_azure().count() == 0 {
        note.set(Note::problem("no integrations configured — see ~/.config/dagdo/config.toml"));
        return;
    }
    syncing.set(true);
    note.set(Note::ok("syncing…"));

    std::thread::spawn(move || {
        let _ = tx.unbounded_send(crate::integrations::fetch_all(&config, &graph_path));
    });
}

/// One task the tracker refused to update, as the unsynced pane shows it.
#[derive(Clone, PartialEq, Debug)]
struct Unsynced {
    id: TaskId,
    title: String,
    /// What the tracker said, so the fix is obvious rather than guessed at.
    why: String,
    /// Where to open it. `None` means there is nowhere to send you, which is
    /// worth saying rather than offering a dead link.
    url: Option<String>,
}

/// Failures under one status heading, and the trackers they are grouped under.
///
/// Named because the nesting is three deep and reads as noise inline: one
/// tracker holds several statuses, and each status holds its tasks.
type StatusGroup = (Status, Vec<Unsynced>);
type TrackerGroup = (String, Vec<StatusGroup>);

/// Tasks whose status DAG-do could not write back, grouped for the pane.
///
/// Grouped by tracker first and status second, both because that is how you act
/// on them: one browser tab per tracker, and a list of things to close is a
/// different job from a list of things to reopen.
///
/// Returned as sorted `Vec`s rather than maps so the pane does not reshuffle
/// between renders while someone is working down it.
fn unsynced(graph: &TaskGraph, failures: &HashMap<TaskId, String>) -> Vec<TrackerGroup> {
    let mut by_tracker: BTreeMap<String, BTreeMap<String, Vec<Unsynced>>> = BTreeMap::new();

    for (id, why) in failures {
        let Some(task) = graph.task(*id) else {
            // Deleted since the sync failed. Nothing to open and nothing to fix.
            continue;
        };
        let tracker = task
            .external
            .as_ref()
            .map(|x| x.provider.to_uppercase())
            .unwrap_or_else(|| "unknown".into());
        by_tracker
            .entry(tracker)
            .or_default()
            .entry(status_word(task.status).to_string())
            .or_default()
            .push(Unsynced {
                id: *id,
                title: task.title.clone(),
                why: why.clone(),
                url: task.url.clone(),
            });
    }

    by_tracker
        .into_iter()
        .map(|(tracker, statuses)| {
            let mut groups: Vec<StatusGroup> = statuses
                .into_iter()
                .map(|(word, mut rows)| {
                    rows.sort_by(|a, b| a.title.cmp(&b.title));
                    let status = match word.as_str() {
                        "done" => Status::Done,
                        "dropped" => Status::Dropped,
                        _ => Status::Open,
                    };
                    (status, rows)
                })
                .collect();
            // Done first: closing a ticket the tracker refused to close is the
            // case this exists for, and the one people act on.
            groups.sort_by_key(|(status, _)| match status {
                Status::Done => 0,
                Status::Dropped => 1,
                Status::Open => 2,
            });
            (tracker, groups)
        })
        .collect()
}

/// A dependency with a new task going into the middle of it.
///
/// `A blocks B` becomes `A blocks NEW blocks B`: the step you realised was
/// missing between two things you had already ordered.
#[derive(Clone, PartialEq)]
struct Insertion {
    blocker: TaskId,
    blocked: TaskId,
    /// Both titles, resolved when the dialog opened, so the question can be
    /// asked in the words on screen rather than in ids.
    names: (String, String),
    draft: String,
}

/// Put a new task between two that already depend on each other.
///
/// Applied to a clone, all-or-nothing. Half of this — the old arrow gone but the
/// new task not yet wired in — would quietly drop a dependency the graph was
/// relying on, and nothing on screen would say so.
///
/// The new task inherits the blocked task's parent, so it lands beside the work
/// it was carved out of rather than at the top level.
fn insert_between(
    graph: &TaskGraph,
    blocker: TaskId,
    blocked: TaskId,
    title: &str,
) -> Result<(TaskGraph, TaskId), String> {
    let mut next = graph.clone();
    let ordinal = next_ordinal(&next);
    let task = Task::new(title.trim()).with_created_at(ordinal);
    let id = task.id;
    next.insert_task(task);

    if let Some(parent) = graph.parent(blocked) {
        // A refusal here is not fatal: the task simply stays at the top level,
        // which is visible and fixable, unlike a dropped dependency.
        let _ = next.link(id, parent, EdgeKind::SubtaskOf);
    }

    next.unlink(blocker, blocked, EdgeKind::Blocks)
        .map_err(|e| e.to_string())?;
    next.link(blocker, id, EdgeKind::Blocks)
        .map_err(|e| e.to_string())?;
    next.link(id, blocked, EdgeKind::Blocks)
        .map_err(|e| e.to_string())?;
    Ok((next, id))
}

/// A fetched sync waiting on someone to look at it.
///
/// The fetch is kept whole rather than reduced to the rows on screen: accepting
/// re-runs the real merge against the live graph, so nothing here is trusted to
/// still be true — the rows are what to show, not what to do.
struct SyncReview {
    batch: Vec<crate::integrations::Fetched>,
    /// Trouble from the fetch, held back so it reaches the log and the corner
    /// with the rest of the outcome rather than before it.
    problems: Vec<String>,
    groups: Vec<ReviewGroup>,
}

impl SyncReview {
    /// The tracker keys to hold back, from the rows that have been X-ed out.
    ///
    /// Derived rather than kept alongside the rows: one source of truth means a
    /// row that looks struck through cannot be a row that is still applied.
    fn held(&self) -> BTreeSet<String> {
        self.groups
            .iter()
            .flat_map(|group| {
                group
                    .rows
                    .iter()
                    .filter(|row| row.excluded)
                    .map(move |row| held_key(group.provider, &row.key))
            })
            .collect()
    }

    fn rows(&self) -> impl Iterator<Item = &ReviewRow> {
        self.groups.iter().flat_map(|group| group.rows.iter())
    }
}

/// One provider's share of a pending sync.
#[derive(Clone, PartialEq)]
struct ReviewGroup {
    label: String,
    provider: &'static str,
    rows: Vec<ReviewRow>,
}

/// One change, flattened for display.
#[derive(Clone, PartialEq)]
struct ReviewRow {
    /// The tracker's key, shown so a row can be matched against the tracker.
    key: String,
    title: String,
    /// What would happen, already worded: "new" or "Open → Done".
    what: String,
    /// True for an import, so the two kinds can be told apart at a glance.
    creating: bool,
    excluded: bool,
}

/// Namespaced key for the held set, since keys are only unique per tracker.
fn held_key(provider: &str, key: &str) -> String {
    format!("{provider}/{key}")
}

/// A status as the dialog says it, lower case to read as prose in a row.
fn status_word(status: Status) -> &'static str {
    match status {
        Status::Open => "open",
        Status::Done => "done",
        Status::Dropped => "dropped",
    }
}

/// Work out what each fetched provider would change, without changing anything.
fn plan_of(graph: &TaskGraph, batch: &[crate::integrations::Fetched]) -> Vec<ReviewGroup> {
    batch
        .iter()
        .map(|fetched| ReviewGroup {
            label: fetched.label.clone(),
            provider: fetched.provider,
            rows: crate::integrations::preview(graph, fetched)
                .into_iter()
                .map(|change| ReviewRow {
                    what: match change.kind {
                        dagdo_sync::ChangeKind::Create => "new".to_string(),
                        dagdo_sync::ChangeKind::Status { from, to } => {
                            format!("{} → {}", status_word(from), status_word(to))
                        }
                    },
                    creating: matches!(change.kind, dagdo_sync::ChangeKind::Create),
                    key: change.key,
                    title: change.title,
                    excluded: false,
                })
                .collect(),
        })
        .collect()
}

/// Everything landing a sync needs to touch.
///
/// Grouped into a struct because it is eight signals and a channel: passing them
/// positionally invites a silent mix-up between two of the same type, and the
/// two callers here are far apart.
///
/// Clone rather than Copy: the signals are Copy, but the write-back channel is
/// not, and it belongs with them.
#[derive(Clone)]
struct SyncLanding {
    graph: Signal<TaskGraph>,
    offsets: Signal<Offsets>,
    history: Signal<Vec<Snapshot>>,
    locked: Signal<HashSet<dagdo_sync::Link>>,
    config: Signal<dagdo_config::Config>,
    graph_path: Signal<std::path::PathBuf>,
    note: Signal<Note>,
    syncing: Signal<bool>,
    back: futures_channel::mpsc::UnboundedSender<Written>,
}

/// Merge a fetched sync into the graph and start the write-back half.
///
/// This is the whole second half of a sync, and it runs unchanged whether the
/// review dialog was shown or not — only `hold` differs, so an accepted review
/// cannot take a different path from an unremarkable sync.
fn land_sync(
    mut at: SyncLanding,
    mut batch: Vec<crate::integrations::Fetched>,
    problems: Vec<String>,
    hold: &BTreeSet<String>,
) {
    let mut lines = problems;
    let before = capture(at.graph, at.offsets);
    let mut touched = false;

    for item in &mut batch {
        // The held set is namespaced for the dialog's benefit; the merge wants
        // this tracker's bare keys.
        let mine: BTreeSet<String> = item
            .items
            .iter()
            .map(|remote| remote.key.clone())
            .filter(|key| hold.contains(&held_key(item.provider, key)))
            .collect();

        let (pushes, line, warnings) =
            crate::integrations::apply(&mut at.graph.write(), item, &mine);
        lines.push(line);
        lines.extend(warnings.into_iter().map(|w| format!("! {w}")));
        touched = true;

        // Writing back is network again, so off the UI thread.
        let config = at.config.read().clone();
        let snapshot = std::mem::replace(
            item,
            crate::integrations::Fetched {
                provider: item.provider,
                label: item.label.clone(),
                parent_path: item.parent_path.clone(),
                base_path: item.base_path.clone(),
                base: Default::default(),
                items: Vec::new(),
            },
        );
        let back = at.back.clone();
        std::thread::spawn(move || {
            let written = crate::integrations::finish(&config, &snapshot, &pushes);
            let _ = back.unbounded_send(written);
        });
    }

    if touched {
        remember(at.history, before);
        at.locked.set(crate::integrations::locked_edges(
            &at.config.read(),
            &at.graph_path.read(),
        ));
    }
    at.syncing.set(false);
    for line in &lines {
        crate::journal::write(&at.graph_path.read(), line);
    }
    at.note.set(if lines.is_empty() {
        Note::problem("no integrations configured")
    } else {
        Note::ok(lines.join(" · "))
    });
}

/// Carry out a reviewed sync, minus whatever was X-ed out.
fn accept_review(at: SyncLanding, mut review: Signal<Option<SyncReview>>) {
    let Some(pending) = review.write().take() else {
        return;
    };
    let hold = pending.held();
    land_sync(at, pending.batch, pending.problems, &hold);
}

/// Walk away from a fetched sync without applying any of it.
///
/// Safe to do at all only because nothing has been written yet: the graph is
/// untouched, and the snapshot on disk still describes the last sync — so the
/// next one fetches the same differences and offers them again.
fn discard_review(mut review: Signal<Option<SyncReview>>, mut note: Signal<Note>) {
    let Some(pending) = review.write().take() else {
        return;
    };
    let n = pending.rows().count();
    note.set(Note::ok(format!(
        "sync dismissed — {n} change{} left for next time",
        if n == 1 { "" } else { "s" }
    )));
}

/// A refusal in the shape `dagdo` expects, for the cases that never reach the
/// command layer — the window going away, or failing to answer at all.
fn error_reply(message: &str) -> String {
    serde_json::json!({
        "ok": false,
        "error": { "error": "refused", "message": message }
    })
    .to_string()
}

/// A one-line note for the corner of the screen, so a change arriving from a
/// command line is as visible as one made by hand.
fn describe(outcome: &dagdo_ops::Outcome) -> String {
    use dagdo_ops::Outcome;
    match outcome {
        Outcome::Added { title, .. } => format!("added “{title}” from the command line"),
        Outcome::Edited { title, .. } => format!("edited “{title}” from the command line"),
        Outcome::StatusSet { title, to, .. } => {
            format!("“{title}” is now {:?} — from the command line", to).to_lowercase()
        }
        Outcome::Linked { title, other, .. } => format!("linked “{title}” to “{other}”"),
        Outcome::Unlinked { title, other, .. } => format!("unlinked “{title}” from “{other}”"),
        Outcome::Removed { title, .. } => format!("deleted “{title}” from the command line"),
        Outcome::Listed { .. } | Outcome::Viewed(_) => String::new(),
    }
}

/// Whether a tracker asserted this edge, making it not ours to change.
fn is_locked(locked: &HashSet<dagdo_sync::Link>, from: TaskId, to: TaskId, kind: EdgeKind) -> bool {
    locked.contains(&dagdo_sync::Link { from, to, kind })
}

/// The containment link holding a task in place, when a tracker owns it.
fn locked_parent(
    graph: &TaskGraph,
    locked: &HashSet<dagdo_sync::Link>,
    task: TaskId,
) -> Option<TaskId> {
    let parent = graph.parent(task)?;
    is_locked(locked, task, parent, EdgeKind::SubtaskOf).then_some(parent)
}

/// Dependencies whose direction now contradicts where the boxes sit.
///
/// The layout always places a blocker upstream of what it blocks, so dragging a
/// task fully past its neighbour is a legible way of saying "actually, the other
/// way round" — no mode, no modifier, and it reads the same on either axis
/// because it follows the flow rather than the screen.
///
/// Both boxes must be completely clear of each other before it counts. Anything
/// looser and nudging a box a few pixels would silently rewrite the graph.
fn crossed_dependencies(
    graph: &TaskGraph,
    laid_out: &Layout,
    offsets: &Offsets,
    vertical: bool,
    moved: TaskId,
) -> Vec<(TaskId, TaskId)> {
    // Leading and trailing edge along the flow axis.
    let span = |id: TaskId| {
        screen_rect(graph, laid_out, offsets, id).map(|r| {
            if vertical {
                (r.y, r.bottom())
            } else {
                (r.x, r.right())
            }
        })
    };
    let Some((moved_start, moved_end)) = span(moved) else {
        return Vec::new();
    };

    let mut flips = Vec::new();

    // Where this task blocks another but now sits entirely after it.
    for other in graph.blocking(moved) {
        if let Some((other_start, _)) = span(other)
            && moved_start > other_start
            && span(other).is_some_and(|(_, other_end)| moved_start >= other_end)
        {
            flips.push((moved, other));
        }
    }

    // And the mirror: blocked by another, but now entirely before it.
    for other in graph.blockers(moved) {
        if let Some((other_start, _)) = span(other)
            && moved_end <= other_start
        {
            flips.push((other, moved));
        }
    }

    flips
}

/// Put a task in the middle of the screen, at a zoom that shows its context.
///
/// A new box lands wherever layout puts it, which is very likely outside the
/// current viewport: the view is wherever it was left, and the new task sorts to
/// the end. It was created, just not anywhere anyone was looking.
///
/// This centres unconditionally rather than only when the box is off-screen.
/// Creating a task moves every other box too, so "it was already visible" is not
/// the same as "you can still find it" — and a view that behaves the same way
/// every time is easier to trust than one that sometimes moves.
///
/// The zoom is chosen so the task's immediate neighbours fit around it. Those
/// are what you just made a decision about; seeing the task alone in an empty
/// field does not tell you whether the link went where you meant it to.
///
/// If a filter is hiding it outright — a task made off a selection arrives
/// blocked, which the actionable filter removes — panning would find nothing, so
/// say that instead of moving the view for no reason.
fn reveal(
    root: Signal<Option<std::rc::Rc<MountedData>>>,
    laid_out: Memo<Layout>,
    graph: Signal<TaskGraph>,
    mut view: Signal<View>,
    mut note: Signal<Note>,
    id: TaskId,
) {
    let Some(handle) = root.read().clone() else {
        return;
    };
    // Read on the UI thread; the spawned task only needs the ids.
    let neighbours = neighbourhood(&graph.read(), id);

    spawn(async move {
        // Awaiting the measurement also gives the layout memo a chance to catch
        // up with the graph write that just happened.
        let Ok(rect) = handle.get_client_rect().await else {
            return;
        };
        let layout = laid_out();
        let Some(node) = layout.node(id).cloned() else {
            note.set(Note::problem("created — the active filter is hiding it"));
            return;
        };
        if rect.size.width < 1.0 || rect.size.height < 1.0 {
            return;
        }

        let usable_w = (rect.size.width - CHROME_EDGE * 2.0).max(120.0);
        let usable_h = (rect.size.height - CHROME_TOP - CHROME_EDGE).max(120.0);
        let centre = node.rect.centre();

        // How far the neighbourhood reaches from the centred task, measured
        // symmetrically: the view stays centred on the new task, so it is the
        // furthest side that decides how far out to zoom.
        let mut reach_x: f64 = node.rect.w / 2.0;
        let mut reach_y: f64 = node.rect.h / 2.0;
        for other in neighbours.iter().filter_map(|n| layout.node(*n)) {
            reach_x = reach_x
                .max((centre.x - other.rect.x).abs())
                .max((other.rect.x + other.rect.w - centre.x).abs());
            reach_y = reach_y
                .max((centre.y - other.rect.y).abs())
                .max((other.rect.y + other.rect.h - centre.y).abs());
        }
        let margin = 40.0;
        let zoom = (usable_w / (reach_x * 2.0 + margin))
            .min(usable_h / (reach_y * 2.0 + margin))
            // Never magnify past the size everything was designed at, and never
            // shrink so far that the task you just typed is unreadable.
            .clamp(0.35, 1.0);

        view.set(View {
            zoom,
            pan_x: CHROME_EDGE + usable_w / 2.0 - centre.x * zoom,
            pan_y: CHROME_TOP + usable_h / 2.0 - centre.y * zoom,
        });
    });
}

/// Whether a link is safe to hand to the operating system.
///
/// Task URLs arrive from a remote tracker, and "open this in the browser"
/// becomes "run whatever this says" the moment the scheme is something like
/// `file:`, `javascript:` or an app's custom handler. Only the two schemes that
/// mean a web page are allowed through.
fn is_openable(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        // A newline would let a crafted URL become a second argument.
        && !url.contains(['\n', '\r'])
        && url.trim().len() > "https://".len()
}

/// Hand a link to the OS browser.
///
/// Spawned rather than waited on: the browser can take a second to come up, and
/// nothing here needs its exit status.
#[cfg(not(target_arch = "wasm32"))]
fn open_in_browser(url: &str) -> Result<(), String> {
    if !is_openable(url) {
        return Err(format!("not a web link: {url}"));
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    // Passed as an argument to a program, never through a shell, so nothing in
    // the URL can be interpreted as anything but a URL.
    std::process::Command::new(opener)
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not open a browser: {e}"))
}

#[cfg(target_arch = "wasm32")]
fn open_in_browser(_url: &str) -> Result<(), String> {
    Err("opening links is not wired up in the web build".into())
}

/// Why a task cannot be renamed here, when it cannot.
///
/// A tracker owns the wording of the items it sends, on the same footing as the
/// structure it asserts — and every sync writes the remote title back over the
/// local one. Allowing the edit would mean typing a name that survives until the
/// next sync and no longer, which is worse than not offering it.
fn rename_refusal(task: &Task) -> Option<String> {
    task.external.as_ref().map(|external| {
        format!(
            "{} owns this title — rename it there",
            external.provider.to_uppercase()
        )
    })
}

/// Why a task's link cannot be edited here, when it cannot.
///
/// Same rule as the title, for the same reason: an imported task's `url` is
/// rewritten from the tracker on every sync, so a link typed here would last
/// until the next one and no longer. An imported task already has a link that
/// goes somewhere useful — its own work item.
fn link_refusal(task: &Task) -> Option<String> {
    task.external.as_ref().map(|external| {
        format!(
            "{} owns this link — it points at the work item",
            external.provider.to_uppercase()
        )
    })
}

/// Turn typed text into a link `o` can open, or say why it cannot.
///
/// `Ok(None)` means clear the link — an emptied field removes it, the same
/// answer an emptied credentials field gives.
///
/// A bare host gains `https://`, because that is what pasting half an address
/// bar gives you and refusing it would be pedantry. Anything that names a scheme
/// keeps it and is then judged on merit: `o` hands the link to the OS opener, so
/// a scheme it cannot open has to be refused here rather than failing later at
/// the one moment the link is supposed to work.
fn parse_link(text: &str) -> Result<Option<String>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let candidate = match text.contains("://") {
        true => text.to_string(),
        false => format!("https://{text}"),
    };
    if is_openable(&candidate) {
        Ok(Some(candidate))
    } else {
        Err(format!("not a web link: {text}"))
    }
}

/// A task title that is itself a link, if it is one.
///
/// Pasting a URL as the name is how "look at this later" gets captured, and a
/// task captured that way should not be a dead end just because nobody went
/// back and filled the link field in as well.
///
/// Stricter than `parse_link`, deliberately. Typing into the link field is an
/// answer to "where does this go", so a bare host can be completed with
/// `https://`; a title is prose until it says otherwise, and prose is full of
/// things that look like hosts — `canvas.rs`, `README.md`, `notes.txt`. Anything
/// with whitespace in it is a sentence that mentions a link rather than a link,
/// and guessing which word was meant is worse than doing nothing.
fn link_in_title(title: &str) -> Option<String> {
    let text = title.trim();
    (!text.contains(char::is_whitespace) && is_openable(text)).then(|| text.to_string())
}

/// Where `o` sends you for this task: its own link, or its name when the name is
/// a URL. `None` means there is nowhere to go.
///
/// The stored link wins. If both exist they are two answers to the same
/// question, and the one someone typed into the field is the deliberate one.
fn open_target(task: &Task) -> Option<String> {
    task.url
        .clone()
        .filter(|u| is_openable(u))
        .or_else(|| link_in_title(&task.title))
}

/// Where a newly typed task attaches: its parent, and what it blocks.
///
/// Lifted out of the capture handler so both modes can be checked without
/// standing up a window. `Err` carries the reason to show instead of creating
/// anything.
fn attachment(
    role: NewTaskRole,
    selection: &[TaskId],
    frame: Option<TaskId>,
) -> Result<(Option<TaskId>, Vec<TaskId>), &'static str> {
    match role {
        // While focused, the frame is the root: a new task goes inside it.
        // Otherwise it would be filed outside the view that created it and
        // disappear on arrival.
        NewTaskRole::Blocker => Ok((frame, selection.to_vec())),

        // Nothing selected means there is nothing to nest under, so this
        // behaves like plain capture rather than doing nothing.
        NewTaskRole::Subtask if selection.is_empty() => Ok((frame, Vec::new())),

        // The selection *is* the parent here, and a task has only one — so
        // several selected is a question with no answer. Picking one out of an
        // unordered selection would be a coin toss.
        NewTaskRole::Subtask if selection.len() > 1 => {
            Err("a task nests inside one parent — select a single task")
        }
        NewTaskRole::Subtask => Ok((selection.first().copied(), Vec::new())),
    }
}

/// Create a task from a typed title and attach it per the current mode.
///
/// Shared by plain capture and by the "create another anyway" arm of the
/// duplicate-title dialog, so the second one cannot drift from the first.
fn create_attached(
    graph: &mut TaskGraph,
    title: String,
    role: NewTaskRole,
    selection: &[TaskId],
    frame: Option<TaskId>,
) -> Result<TaskId, &'static str> {
    let (parent, downstream) = attachment(role, selection, frame)?;

    let ordinal = next_ordinal(graph);
    let task = Task::new(title).with_created_at(ordinal);
    let id = task.id;
    graph.insert_task(task);
    if let Some(parent) = parent {
        let _ = graph.link(id, parent, EdgeKind::SubtaskOf);
    }
    // A brand-new task has no edges of its own, so blocking several things at
    // once cannot cycle.
    for blocked in downstream {
        let _ = graph.link(id, blocked, EdgeKind::Blocks);
    }
    Ok(id)
}

/// What stays selected once the newly typed task exists.
///
/// Subtask mode already pointed at its parent — jumping onto the child
/// instead would mean the *next* task typed lands one level deeper, nesting
/// under what was just created rather than filing alongside it. Blocker mode
/// has no such parent to return to, so it moves on to what was just made.
fn selection_after_creating(
    role: NewTaskRole,
    selection: &[TaskId],
    frame: Option<TaskId>,
    created: TaskId,
) -> TaskId {
    match role {
        NewTaskRole::Subtask => attachment(role, selection, frame)
            .ok()
            .and_then(|(parent, _)| parent)
            .unwrap_or(created),
        NewTaskRole::Blocker => created,
    }
}

/// Tasks whose title is *exactly* the typed text.
///
/// Exact and case-sensitive on purpose. This check interrupts a keystroke you
/// meant to be the end of the interaction, so a near-miss firing the dialog
/// would be worse than a genuine duplicate slipping through — and "Sprint 2"
/// versus "sprint 2" is a distinction people make deliberately.
///
/// Status is not consulted: reusing a finished task as a blocker is the point
/// of the feature, not an edge case.
fn same_title(graph: &TaskGraph, title: &str) -> Vec<TaskId> {
    graph
        .tasks()
        .filter(|t| t.title == title)
        .map(|t| t.id)
        .collect()
}

/// Where a task sits, as a `/`-separated path of its ancestors' titles.
///
/// This is how two tasks with the same name are told apart in the duplicate
/// dialog. `ancestors` walks upwards, so it is reversed to read outside-in the
/// way the canvas draws it.
fn where_it_lives(graph: &TaskGraph, id: TaskId) -> String {
    let mut parts: Vec<&str> = graph
        .ancestors(id)
        .iter()
        .filter_map(|a| graph.task(*a).map(|t| t.title.as_str()))
        .collect();
    parts.reverse();
    if parts.is_empty() {
        "at the top level".into()
    } else {
        parts.join(" / ")
    }
}

/// What linking an existing task, rather than creating a second one, would do.
///
/// Derived from the live graph each render rather than decided when the dialog
/// opens, so moving between several matches re-answers the question for each.
#[derive(Debug, Clone, PartialEq)]
enum Offer {
    /// Make it a blocker of these tasks. Additive — it stays where it lives.
    Blocks(Vec<TaskId>),
    /// Nest it under this task. Only ever offered when it has no parent to
    /// lose.
    Nests(TaskId),
    /// Nesting is not available, so the blocker action is offered in its
    /// place, along with the reason.
    NestingUnavailable { why: String, blocks: Vec<TaskId> },
    /// There is a match, but nothing is selected to attach it to.
    Nothing,
}

/// Decide what to offer for one match.
///
/// The asymmetry with [`attachment`] is the whole point. A *new* task is filed
/// into the current frame because it has nowhere else to be; an *existing* one
/// already lives somewhere, so blocker mode adds arrows and touches nothing
/// else. Re-parenting is only ever offered when there is no parent to destroy.
fn offer_for(
    graph: &TaskGraph,
    existing: TaskId,
    role: NewTaskRole,
    selection: &[TaskId],
) -> Offer {
    if selection.is_empty() {
        return Offer::Nothing;
    }
    let blocks = selection.to_vec();

    match role {
        NewTaskRole::Blocker => Offer::Blocks(blocks),

        // Containment is a forest, so nesting needs exactly one target.
        NewTaskRole::Subtask if selection.len() > 1 => Offer::NestingUnavailable {
            why: "a task nests inside one parent, and several are selected".into(),
            blocks,
        },

        // A goal is a deliberate top of a tree — today, the container an
        // integration lands its imports under. Nesting one would drag every
        // imported item under the selection, which is never what typing a
        // short name meant.
        NewTaskRole::Subtask if graph.task(existing).is_some_and(|t| t.is_goal) => {
            Offer::NestingUnavailable {
                why: "it sits at the top of a tree by design".into(),
                blocks,
            }
        }

        NewTaskRole::Subtask => match graph.parent(existing) {
            Some(parent) => Offer::NestingUnavailable {
                why: format!(
                    "it is already filed under “{}”",
                    graph
                        .task(parent)
                        .map(|t| t.title.as_str())
                        .unwrap_or("another task")
                ),
                blocks,
            },
            None => Offer::Nests(selection[0]),
        },
    }
}

impl Offer {
    /// The edges this offer would add, as `(from, to, kind)`.
    fn edges(&self, existing: TaskId) -> Vec<(TaskId, TaskId, EdgeKind)> {
        match self {
            Offer::Blocks(targets)
            | Offer::NestingUnavailable {
                blocks: targets, ..
            } => targets
                .iter()
                .map(|t| (existing, *t, EdgeKind::Blocks))
                .collect(),
            Offer::Nests(parent) => vec![(existing, *parent, EdgeKind::SubtaskOf)],
            Offer::Nothing => Vec::new(),
        }
    }

    /// The label for the button that carries it out.
    fn verb(&self, title: &str) -> String {
        match self {
            Offer::Blocks(targets)
            | Offer::NestingUnavailable {
                blocks: targets, ..
            } => match targets.len() {
                1 => format!("Make “{title}” a blocker"),
                n => format!("Make “{title}” a blocker of {n} tasks"),
            },
            Offer::Nests(_) => format!("Nest “{title}” here"),
            Offer::Nothing => String::new(),
        }
    }
}

/// Apply a set of links to a clone, all-or-nothing.
///
/// Against a clone for the same reason import is: a refusal partway through
/// must not leave half the arrows drawn. Returning the reason lets the dialog
/// state it before you commit, rather than offering an action and then
/// declining it.
fn with_links(
    graph: &TaskGraph,
    edges: &[(TaskId, TaskId, EdgeKind)],
) -> Result<TaskGraph, String> {
    let mut next = graph.clone();
    for (from, to, kind) in edges {
        next.link(*from, *to, *kind).map_err(|e| e.to_string())?;
    }
    Ok(next)
}

/// A typed title that already names at least one task.
///
/// Holds ids and a cursor rather than a resolved decision: the offer, and
/// whether it would be refused, are recomputed from the graph as the choice
/// moves between matches.
#[derive(Clone, PartialEq)]
struct DuplicateTitle {
    title: String,
    /// Never empty — the dialog does not open without a match.
    matches: Vec<TaskId>,
    chosen: usize,
}

impl DuplicateTitle {
    fn chosen(&self) -> TaskId {
        self.matches[self.chosen]
    }
}

/// The task `]` would focus into, if any.
///
/// Exactly one has to be selected. Focusing is a claim about which subtree
/// becomes the whole canvas, and a multi-selection is that question with no
/// answer — the same reason nesting refuses to pick one of several parents.
///
/// Lifted out of the key handler so the rule can be checked without standing up
/// a window.
fn focus_target(selection: &HashSet<TaskId>) -> Option<TaskId> {
    match selection.len() {
        1 => selection.iter().copied().next(),
        _ => None,
    }
}

/// The boxes at the top of the current frame, in the order they were added.
///
/// "One level" is the focused task's own children, or the tasks with no parent
/// when nothing is focused. Deliberately not "everything on screen": `⇥` and the
/// brackets are meant to be orthogonal, one choosing among siblings and the other
/// changing level. A `⇥` that wandered into nested children would collapse that
/// distinction.
///
/// Membership is read off the layout rather than recomputed, so "visible" means
/// exactly what is drawn — whatever combination of focus, completed, actionable
/// and search filters produced it. This is why `⇥` does not filter on
/// actionability itself: the `a` toggle already does, and doing it twice would
/// mean a cycle that skips boxes you can plainly see.
///
/// Ordered by `created_at` rather than by position: the cycle must not reshuffle
/// when the layout reflows, and insertion order is the order you added them.
fn navigable(graph: &TaskGraph, layout: &Layout, frame: Option<TaskId>) -> Vec<TaskId> {
    let mut level: Vec<&Task> = match frame {
        Some(id) => graph
            .children(id)
            .into_iter()
            .filter_map(|child| graph.task(child))
            .collect(),
        None => graph.tasks().filter(|t| graph.parent(t.id).is_none()).collect(),
    };
    level.retain(|t| layout.node(t.id).is_some());
    level.sort_by_key(|t| (t.created_at, t.id));
    level.into_iter().map(|t| t.id).collect()
}

/// Where `]` leaves the selection after going into `frame`.
///
/// Work first: the point of landing on something is that `]` can be pressed
/// again immediately, and a box that either is actionable or contains actionable
/// work is the one worth continuing into. Failing that, the first visible box, so
/// a branch full of blocked work can still be walked rather than dead-ending.
fn landing(graph: &TaskGraph, layout: &Layout, frame: TaskId) -> Option<TaskId> {
    let level = navigable(graph, layout, Some(frame));
    let worth_it = actionable_with_ancestors(graph);
    level
        .iter()
        .find(|id| worth_it.contains(id))
        .or(level.first())
        .copied()
}

/// The next box to select when `⇥` is pressed, cycling round at the end.
///
/// `back` runs the cycle the other way, for `⇧⇥`. Landing on the first entry
/// when nothing here is selected is what makes `⇥` work as a way in, not only a
/// way along.
fn cycle_to(level: &[TaskId], selection: &HashSet<TaskId>, back: bool) -> Option<TaskId> {
    if level.is_empty() {
        return None;
    }
    // Only a single selection has a "next". With several selected — or with the
    // selection somewhere else entirely, off in another subtree — there is no
    // position to advance from, so start at the beginning.
    let at = match selection.len() {
        1 => selection
            .iter()
            .next()
            .and_then(|id| level.iter().position(|c| c == id)),
        _ => None,
    };
    let next = match (at, back) {
        (Some(at), false) => (at + 1) % level.len(),
        (Some(at), true) => (at + level.len() - 1) % level.len(),
        // Backwards from nowhere lands on the last, so ⇧⇥ reaches the far end
        // in one press rather than needing a lap.
        (None, false) => 0,
        (None, true) => level.len() - 1,
    };
    Some(level[next])
}

/// At most this many suggestions under the add field.
///
/// A picker is a glance, not a results page — `s` is there for searching. Six
/// fits under the field without covering the canvas it is describing.
const SUGGEST_LIMIT: usize = 6;

/// Shortest draft that earns a picker.
///
/// One character fuzzy-matches most of a graph, which is a wall of noise rather
/// than a suggestion, and it would appear on the first keystroke of every task
/// anyone ever types.
const SUGGEST_MIN: usize = 2;

/// One existing task offered while you type a new one.
#[derive(Clone, PartialEq)]
struct SuggestRow {
    id: TaskId,
    title: String,
    /// Ancestor path, so two similar names are told apart by where they sit.
    where_it_lives: String,
    /// Shown only when it is not open, since open is the unremarkable case.
    status: Option<String>,
    /// What choosing it would do, in a word.
    verb: &'static str,
    /// Why choosing it would be refused, when it would be. On the row rather
    /// than after the keystroke: a dead end should be visible before ⏎.
    refusal: Option<String>,
}

/// Existing tasks that look like what is being typed, best first.
///
/// Derived from the live graph on every keystroke rather than cached, for the
/// same reason the duplicate dialog recomputes its offer: the graph moves under
/// it — a sync can land mid-word.
fn suggestions_for(
    graph: &TaskGraph,
    draft: &str,
    role: NewTaskRole,
    selection: &[TaskId],
) -> Vec<SuggestRow> {
    let (_, term) = crate::search::parse(draft);
    if term.chars().count() < SUGGEST_MIN {
        return Vec::new();
    }

    let chosen: HashSet<TaskId> = selection.iter().copied().collect();
    let mut scored: Vec<(i32, &Task)> = graph
        .tasks()
        // A selected task would be offered as a blocker of itself, which is a
        // one-node cycle and always refused — a row that can never be taken.
        .filter(|t| !chosen.contains(&t.id))
        .filter_map(|t| crate::search::score(draft, &t.title).map(|score| (score, t)))
        .collect();

    // Best first, then by title: equal scores must not reshuffle between
    // keystrokes, or the row under the cursor changes without the cursor moving.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(&b.1.title)));
    scored.truncate(SUGGEST_LIMIT);

    scored
        .into_iter()
        .map(|(_, task)| {
            let offer = offer_for(graph, task.id, role, selection);
            SuggestRow {
                id: task.id,
                title: task.title.clone(),
                where_it_lives: where_it_lives(graph, task.id),
                status: match task.status {
                    Status::Done => Some("done".into()),
                    Status::Dropped => Some("dropped".into()),
                    Status::Open => None,
                },
                verb: match &offer {
                    Offer::Nests(_) => "nest",
                    Offer::Blocks(_) | Offer::NestingUnavailable { .. } => "blocker",
                    // With nothing selected there is no link to make, so
                    // choosing a row goes and looks at it instead. That is the
                    // useful answer to "this already exists?" when you were not
                    // attaching it to anything.
                    Offer::Nothing => "go to",
                },
                refusal: with_links(graph, &offer.edges(task.id)).err(),
            }
        })
        .collect()
}

/// A task and everything one edge away from it, in either direction.
fn neighbourhood(graph: &TaskGraph, id: TaskId) -> Vec<TaskId> {
    let mut out = graph.blockers(id);
    out.extend(graph.blocking(id));
    out.extend(graph.children(id));
    out.extend(graph.parent(id));
    out
}

fn focus_element(element: Signal<Option<std::rc::Rc<MountedData>>>) {
    let Some(handle) = element.read().clone() else {
        return;
    };
    // Focusing is async in Dioxus because it has to cross into the renderer.
    spawn(async move {
        let _ = handle.set_focus(true).await;
    });
}

fn undo(
    mut history: Signal<Vec<Snapshot>>,
    mut graph: Signal<TaskGraph>,
    mut offsets: Signal<Offsets>,
    mut selected: Signal<HashSet<TaskId>>,
) {
    let Some(previous) = history.write().pop() else {
        return;
    };
    graph.set(previous.graph);
    offsets.set(previous.offsets);
    // The selection may name a task the restored graph no longer contains.
    selected.write().clear();
}

/// Whether a key toggles completion on the selection.
///
/// Enter is safe to claim on the canvas because the capture field stops its own
/// keys from reaching here; `x` stays as the touch-typist's version.
fn is_complete(key: &Key) -> bool {
    matches!(key, Key::Enter) || matches!(key, Key::Character(c) if c == "x")
}

/// Whether a key event is an undo request.
///
/// Both chords are accepted: Ctrl+Z as asked for, and Cmd+Z because this is a
/// Mac app and muscle memory will reach for it.
fn is_undo(key: &Key, modifiers: Modifiers) -> bool {
    matches!(key, Key::Character(c) if c.eq_ignore_ascii_case("z"))
        && (modifiers.ctrl() || modifiers.meta())
}

fn is_paste(key: &Key, modifiers: Modifiers) -> bool {
    matches!(key, Key::Character(c) if c.eq_ignore_ascii_case("v"))
        && (modifiers.ctrl() || modifiers.meta())
}

/// The zoom command a keystroke asks for: a factor, or `None` for "reset".
///
/// ⌘+ is really ⌘⇧= on most layouts, and plenty of keyboards send the bare `=`
/// regardless, so both spellings count. Same for `-` and `_`.
fn zoom_command(key: &Key, modifiers: Modifiers) -> Option<Option<f64>> {
    if !(modifiers.ctrl() || modifiers.meta()) {
        return None;
    }
    let Key::Character(c) = key else { return None };
    match c.as_str() {
        "+" | "=" => Some(Some(1.15)),
        "-" | "_" => Some(Some(1.0 / 1.15)),
        "0" => Some(None),
        _ => None,
    }
}

/// How far manual zoom may go. Matches the wheel, so the two controls cannot
/// disagree about where the limit is.
const ZOOM_RANGE: std::ops::RangeInclusive<f64> = 0.2..=3.0;

/// The clipboard as text.
///
/// Asked of the OS rather than taken from a paste event: Dioxus's
/// `ClipboardData` is an empty struct and carries nothing.
#[cfg(not(target_arch = "wasm32"))]
fn read_clipboard() -> Result<String, String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_text())
        .map_err(|e| format!("could not read the clipboard: {e}"))
}

#[cfg(target_arch = "wasm32")]
fn read_clipboard() -> Result<String, String> {
    Err("reading the clipboard is not wired up in the web build".into())
}

/// Zoom to a given level about the middle of the window.
///
/// The wheel anchors on the pointer instead, which is right for a gesture that
/// already has a position. A keystroke or a slider has none, so the centre of
/// what you are looking at is the only sensible fixed point.
fn zoom_about_centre(
    root: Signal<Option<std::rc::Rc<MountedData>>>,
    mut view: Signal<View>,
    target: f64,
) {
    let Some(handle) = root.read().clone() else {
        return;
    };
    spawn(async move {
        let Ok(rect) = handle.get_client_rect().await else {
            return;
        };
        let current = view();
        let next = target.clamp(*ZOOM_RANGE.start(), *ZOOM_RANGE.end());
        if (next - current.zoom).abs() < f64::EPSILON {
            return;
        }
        let (cx, cy) = (
            rect.size.width / 2.0,
            (CHROME_TOP + rect.size.height - CHROME_EDGE) / 2.0,
        );
        // A point sits at `p * zoom + pan` on screen; holding the centre fixed
        // across a zoom change gives this.
        let scale = next / current.zoom;
        view.set(View {
            zoom: next,
            pan_x: cx - (cx - current.pan_x) * scale,
            pan_y: cy - (cy - current.pan_y) * scale,
        });
    });
}

/// Set the status of several tasks as a single undoable edit.
fn set_status(
    mut graph: Signal<TaskGraph>,
    offsets: Signal<Offsets>,
    history: Signal<Vec<Snapshot>>,
    ids: &[TaskId],
    status: Status,
) {
    if ids.is_empty() {
        return;
    }
    let before = capture(graph, offsets);
    {
        let mut g = graph.write();
        for id in ids {
            let _ = g.modify(*id, |t| t.status = status);
        }
    }
    remember(history, before);
}

/// What toggling completion on this set should do.
///
/// A mixed selection completes fully rather than flipping each task
/// individually — per-task flipping would leave a mixed set mixed, so pressing
/// the key twice would not return you to where you started.
fn toggle_target(graph: &TaskGraph, ids: &[TaskId]) -> Status {
    let any_open = ids
        .iter()
        .any(|id| graph.task(*id).is_some_and(|t| t.is_open()));
    if any_open { Status::Done } else { Status::Open }
}

/// Which way collapsing should go for a set of boxes.
///
/// `true` means shut them. A mixed selection shuts fully rather than flipping
/// each box, for the same reason completion does: flipping per box would leave a
/// mixed set mixed, so pressing the key twice would not return you to where you
/// started.
///
/// Judged by what is drawn rather than by the collapse marks, because a search
/// forces boxes open regardless of their mark — so a box that *looks* open must
/// answer to a key that says "shut it".
fn collapse_target(layout: &Layout, ids: &[TaskId]) -> bool {
    ids.iter()
        .any(|id| layout.node(*id).is_some_and(|n| !n.is_collapsed))
}

/// Every box `⇧space` should act on: the ones with something inside to fold.
///
/// Scoped to the current frame, because focusing already means "this subtree is
/// the whole canvas" — folding boxes you cannot see would leave the view
/// unchanged and then surprise you on the way back out.
///
/// Read from the graph rather than the layout, unlike the per-box toggle. Once
/// the top level is shut, everything below it stops being drawn — and a
/// layout-derived set would then have nothing left to *un*fold.
fn foldable(graph: &TaskGraph, frame: Option<TaskId>) -> Vec<TaskId> {
    let inside = frame.map(|id| descendants_of(graph, id));
    let mut ids: Vec<TaskId> = graph
        .tasks()
        .filter(|t| inside.as_ref().is_none_or(|set| set.contains(&t.id)))
        .filter(|t| !graph.children(t.id).is_empty())
        .map(|t| t.id)
        .collect();
    ids.sort_unstable();
    ids
}

/// Shut or open a set of boxes.
///
/// The `kept_shut` mark rides along with the collapse mark: it records that the
/// choice was made by hand, so a search does not immediately prise the box back
/// open. Setting one without the other is what made collapsed boxes spring open
/// mid-search, so they are only ever written together.
fn set_collapsed(
    mut collapsed: Signal<HashSet<TaskId>>,
    mut kept_shut: Signal<HashSet<TaskId>>,
    ids: &[TaskId],
    shut: bool,
) {
    let mut c = collapsed.write();
    let mut k = kept_shut.write();
    for id in ids {
        if shut {
            c.insert(*id);
            k.insert(*id);
        } else {
            c.remove(id);
            k.remove(id);
        }
    }
}

/// Blockers of `id` that have not themselves been finished.
///
/// Only these actually hold anything up — a done or dropped blocker already
/// cleared the way.
fn open_blockers(graph: &TaskGraph, id: TaskId) -> Vec<TaskId> {
    graph
        .blockers(id)
        .into_iter()
        .filter(|b| graph.task(*b).is_some_and(|t| t.is_open()))
        .collect()
}

/// Whether `id` has subtasks that are still open.
fn has_open_children(graph: &TaskGraph, id: TaskId) -> bool {
    graph
        .children(id)
        .iter()
        .any(|c| graph.task(*c).is_some_and(|t| t.is_open()))
}

/// A finished task that no longer adds up: its prerequisites came back, or it
/// contains work that is not done.
///
/// Reopening a blocker deliberately does *not* reopen what depended on it —
/// finishing early may well have been right, and the tool should not overrule
/// that. It flags the situation for a human instead.
///
/// Derived rather than stored, so it appears and clears on its own as the
/// surrounding state changes. A stored flag would go stale the moment the
/// blocker was finished again.
fn needs_review(graph: &TaskGraph, id: TaskId) -> bool {
    graph.task(id).is_some_and(|t| !t.is_open())
        && (!open_blockers(graph, id).is_empty() || has_open_children(graph, id))
}

/// Everything that completing `ids` must close: the tasks themselves, plus
/// every unfinished task beneath them.
///
/// The walk descends through already-finished subtasks rather than stopping at
/// them, since a done parent can still be hiding an open grandchild.
fn completion_closure(graph: &TaskGraph, ids: &[TaskId]) -> Vec<TaskId> {
    let mut closing: HashSet<TaskId> = ids.iter().copied().collect();
    let mut seen: HashSet<TaskId> = ids.iter().copied().collect();
    let mut stack: Vec<TaskId> = ids.to_vec();

    while let Some(id) = stack.pop() {
        for child in graph.children(id) {
            if !seen.insert(child) {
                continue;
            }
            if graph.task(child).is_some_and(|t| t.is_open()) {
                closing.insert(child);
            }
            stack.push(child);
        }
    }

    let mut out: Vec<TaskId> = closing.into_iter().collect();
    out.sort_unstable();
    out
}

/// Dependencies that completing `closing` would violate.
///
/// A blocker that is itself inside `closing` is ignored: it is about to be
/// finished, so it will be satisfied rather than overridden.
fn blockers_violated(graph: &TaskGraph, closing: &[TaskId]) -> Vec<(TaskId, Vec<TaskId>)> {
    let within: HashSet<TaskId> = closing.iter().copied().collect();
    closing
        .iter()
        .filter_map(|id| {
            let outstanding: Vec<TaskId> = open_blockers(graph, *id)
                .into_iter()
                .filter(|b| !within.contains(b))
                .collect();
            (!outstanding.is_empty()).then_some((*id, outstanding))
        })
        .collect()
}

/// Finished ancestors of `ids`.
///
/// Reopening a task has to reopen these as well, or a done parent would be left
/// holding an open child — the same invariant, seen from the other side.
fn finished_ancestors(graph: &TaskGraph, ids: &[TaskId]) -> Vec<TaskId> {
    let mut out = HashSet::new();
    for id in ids {
        let mut cursor = graph.parent(*id);
        while let Some(ancestor) = cursor {
            if graph.task(ancestor).is_some_and(|t| !t.is_open()) {
                out.insert(ancestor);
            }
            cursor = graph.parent(ancestor);
        }
    }
    let mut v: Vec<TaskId> = out.into_iter().collect();
    v.sort_unstable();
    v
}

/// Bring imported text into the graph as one undoable edit.
///
/// Returns the line to show the user, whether it worked or not.
fn absorb_import(
    mut graph: Signal<TaskGraph>,
    offsets: Signal<Offsets>,
    history: Signal<Vec<Snapshot>>,
    text: &str,
) -> Result<String, String> {
    let applied = dagdo_import::parse(text)
        .and_then(|parsed| dagdo_import::apply(&graph.read(), &parsed))
        .map_err(|e| e.to_string())?;

    let before = capture(graph, offsets);
    graph.set(applied.graph);
    remember(history, before);

    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let mut note = format!(
        "imported {} task{}, {} link{}",
        applied.added,
        plural(applied.added),
        applied.links,
        plural(applied.links)
    );
    if !applied.warnings.is_empty() {
        note.push_str(&format!(" · {}", applied.warnings.join("; ")));
    }
    Ok(note)
}

/// Complete or reopen tasks, asking first when completion reaches further than
/// what was named.
///
/// Reopening never asks: it neither deletes an edge nor closes anything, so
/// there is nothing to warn about.
///
/// Returns what was closed, so the caller can move on to whatever that unlocked.
/// `None` when nothing was: a reopen, or a question now waiting on the dialog —
/// which answers itself, and moves on from there.
fn request_completion(
    graph: Signal<TaskGraph>,
    offsets: Signal<Offsets>,
    history: Signal<Vec<Snapshot>>,
    mut pending: Signal<Option<PendingCompletion>>,
    ids: Vec<TaskId>,
) -> Option<Vec<TaskId>> {
    if toggle_target(&graph.read(), &ids) != Status::Done {
        // Reopening drags its finished ancestors open too, so a done parent is
        // never left containing an open child.
        let g = graph.read();
        let mut reopening = ids.clone();
        reopening.extend(finished_ancestors(&g, &ids));
        drop(g);
        set_status(graph, offsets, history, &reopening, Status::Open);
        return None;
    }

    let request = {
        let g = graph.read();
        let closing = completion_closure(&g, &ids);
        let requested: HashSet<TaskId> = ids.iter().copied().collect();
        PendingCompletion {
            cascading: closing
                .iter()
                .copied()
                .filter(|id| !requested.contains(id))
                .collect(),
            blocked: blockers_violated(&g, &closing),
            closing,
        }
    };

    if request.needs_asking() {
        pending.set(Some(request));
        None
    } else {
        set_status(graph, offsets, history, &request.closing, Status::Done);
        Some(request.closing)
    }
}

/// Where to go after finishing `closed`: the nearest task downstream that the
/// completion has just cleared the way for.
///
/// Breadth-first from what the finished tasks were holding up, since the question
/// being answered is "what can I start now" and the shallowest answer is the most
/// direct one. Anything still not startable is descended into rather than
/// dismissed: clearing a blocker of a container unlocks the work inside it, not
/// the container, which is never actionable while its own children are open.
///
/// What counts as startable comes from the model rather than being worked out
/// again here — the same list the HUD counts and the boxes colour themselves by,
/// so "unlocked" cannot come to mean two different things in one app.
///
/// `None` means nothing opened up: the end of a chain, or the next task along is
/// still waiting on something else. The selection then stays where it is instead
/// of jumping somewhere arbitrary.
fn next_unlocked(graph: &TaskGraph, closed: &[TaskId]) -> Option<TaskId> {
    let unlocked: HashSet<TaskId> = graph.actionable().into_iter().collect();
    let mut seen: HashSet<TaskId> = closed.iter().copied().collect();
    let mut frontier: Vec<TaskId> = closed
        .iter()
        .flat_map(|id| graph.blocking(*id))
        .filter(|id| seen.insert(*id))
        .collect();

    while !frontier.is_empty() {
        // Creation order, so which of several downstream tasks is picked reads
        // the same way the diagram is drawn.
        frontier.sort_by_key(|id| graph.task(*id).map(|t| (t.created_at, t.id)));
        if let Some(next) = frontier.iter().copied().find(|id| unlocked.contains(id)) {
            return Some(next);
        }
        frontier = frontier
            .iter()
            .flat_map(|id| graph.children(*id))
            .filter(|id| seen.insert(*id))
            .collect();
    }
    None
}

/// Move on after a completion: select what it unlocked, and bring it into view.
///
/// Selecting without revealing would be no use — the next task is very often
/// off-screen, and a selection you cannot see is indistinguishable from none.
fn advance_after_completing(
    graph: Signal<TaskGraph>,
    mut selected: Signal<HashSet<TaskId>>,
    root_el: Signal<Option<std::rc::Rc<MountedData>>>,
    laid_out: Memo<Layout>,
    view: Signal<View>,
    note: Signal<Note>,
    closed: &[TaskId],
) {
    let Some(next) = next_unlocked(&graph.read(), closed) else {
        return;
    };
    {
        let mut s = selected.write();
        s.clear();
        s.insert(next);
    }
    reveal(root_el, laid_out, graph, view, note, next);
}

/// The work that can be started now on the way to finishing `id`.
///
/// Focus Mode only takes a task you can start, so this is what it offers when
/// asked for one you cannot. An actionable task answers with itself. Anything
/// else answers with the actionable tasks among its subtasks and blockers,
/// followed all the way down. A blocker on an ancestor counts: it holds up
/// `id` as well.
///
/// Finished tasks are not followed. Nothing behind one is in the way.
fn ways_in(graph: &TaskGraph, id: TaskId) -> Vec<TaskId> {
    let is_open = |id: &TaskId| graph.task(*id).is_some_and(|t| t.is_open());
    if !is_open(&id) {
        return Vec::new();
    }

    let mut seen = HashSet::new();
    let mut stack = vec![id];
    stack.extend(graph.ancestors(id).iter().flat_map(|a| graph.blockers(*a)));
    while let Some(at) = stack.pop() {
        if is_open(&at) && seen.insert(at) {
            stack.extend(graph.children(at));
            stack.extend(graph.blockers(at));
        }
    }

    let mut startable: Vec<TaskId> = graph
        .actionable()
        .into_iter()
        .filter(|id| seen.contains(id))
        .collect();
    // Creation order, the same order the diagram is drawn in.
    startable.sort_by_key(|id| graph.task(*id).map(|t| (t.created_at, t.id)));
    startable
}

/// The startable task before or after `id` among everything startable under its
/// parent, however deep. A task with no parent cycles through everything
/// startable. Wraps at both ends. `None` when `id` is the only one.
fn focus_neighbour(graph: &TaskGraph, id: TaskId, back: bool) -> Option<TaskId> {
    let mut ring = graph.actionable();
    if let Some(parent) = graph.parent(id) {
        let inside = descendants_of(graph, parent);
        ring.retain(|id| inside.contains(id));
    }
    ring.sort_by_key(|id| graph.task(*id).map(|t| (t.created_at, t.id)));
    let at = ring.iter().position(|other| *other == id)?;
    let step = if back { ring.len() - 1 } else { 1 };
    let next = ring[(at + step) % ring.len()];
    (next != id).then_some(next)
}

/// The picker Focus Mode shows when there is more than one task to choose from.
#[derive(Clone, PartialEq)]
struct FocusChoice {
    options: Vec<TaskId>,
    chosen: usize,
}

/// The signals Focus Mode reads and writes, bundled because every way in and
/// out of the mode needs all of them.
#[derive(Clone, Copy)]
struct FocusMode {
    /// The one task being worked on. `None` is Plan Mode.
    doing: Signal<Option<TaskId>>,
    choosing: Signal<Option<FocusChoice>>,
    /// `Some` while a new task is being named from Focus Mode: how it will
    /// attach to the focused task, and the text so far.
    adding: Signal<Option<(NewTaskRole, String)>>,
    selected: Signal<HashSet<TaskId>>,
    note: Signal<Note>,
}

impl FocusMode {
    /// Focus on `id`. It is selected as well, so the keys that act on the
    /// selection act on it, and leaving the mode lands on it.
    fn enter(mut self, id: TaskId) {
        self.choosing.set(None);
        self.adding.set(None);
        self.selected.set(HashSet::from([id]));
        self.doing.set(Some(id));
    }

    /// Focus on the only option, or ask which of several. `false` when there
    /// is nothing to offer, so the caller can say why.
    fn offer(mut self, options: Vec<TaskId>) -> bool {
        match options.as_slice() {
            [] => return false,
            [only] => self.enter(*only),
            _ => self.choosing.set(Some(FocusChoice { options, chosen: 0 })),
        }
        true
    }

    /// `m` in Plan Mode: focus on the selection, or on whatever startable work
    /// leads to it. With nothing selected, offer everything startable in the
    /// frame.
    fn start(mut self, graph: &TaskGraph, frame: Option<TaskId>) {
        let selection: Vec<TaskId> = self.selected.read().iter().copied().collect();
        let (options, nothing) = match selection.as_slice() {
            [] => {
                let mut all = graph.actionable();
                if let Some(frame) = frame {
                    let inside = descendants_of(graph, frame);
                    all.retain(|id| inside.contains(id));
                }
                all.sort_by_key(|id| graph.task(*id).map(|t| (t.created_at, t.id)));
                (all, "nothing here can be started")
            }
            [one] if graph.task(*one).is_some_and(|t| !t.is_open()) => {
                (Vec::new(), "that task is finished — pick an open one to focus on")
            }
            [one] => (ways_in(graph, *one), "nothing on the way to that task can be started"),
            _ => (Vec::new(), "select one task to focus on"),
        };
        if !self.offer(options) {
            self.note.set(Note::problem(nothing));
        }
    }

    /// Create the task being named, attached to the focused one, and focus on
    /// it. A new blocker or subtask can always be started: the focused task
    /// could be, and the new one sits beside or inside it with nothing in its
    /// way. A blocker goes beside the task it blocks, under the same parent.
    fn add(
        mut self,
        mut graph: Signal<TaskGraph>,
        offsets: Signal<Offsets>,
        history: Signal<Vec<Snapshot>>,
    ) {
        let Some(id) = *self.doing.read() else { return };
        let Some((role, text)) = self.adding.read().clone() else { return };
        let title = text.trim().to_string();
        // The field stays open, so it is clear nothing was created.
        if title.is_empty() {
            self.note.set(Note::problem("a task needs a title"));
            return;
        }
        let before = capture(graph, offsets);
        let parent = graph.read().parent(id);
        let created = create_attached(&mut graph.write(), title, role, &[id], parent);
        match created {
            Ok(new) => {
                remember(history, before);
                self.enter(new);
            }
            Err(why) => self.note.set(Note::problem(why)),
        }
    }

    /// Finish the focused task and move to the next one: what it unlocked, or
    /// failing that, what is left to start under the same parent. Back to Plan
    /// Mode when there is neither.
    fn complete(
        mut self,
        graph: Signal<TaskGraph>,
        offsets: Signal<Offsets>,
        history: Signal<Vec<Snapshot>>,
    ) {
        let Some(id) = *self.doing.read() else { return };
        self.doing.set(None);
        set_status(graph, offsets, history, &[id], Status::Done);

        let g = graph.read();
        let next = match next_unlocked(&g, &[id]) {
            Some(unlocked) => vec![unlocked],
            None => g.parent(id).map(|p| ways_in(&g, p)).unwrap_or_default(),
        };
        drop(g);
        if !self.offer(next) {
            self.note.set(Note::ok("done — nothing else to start here, so back to Plan Mode"));
        }
    }
}

/// Apply a confirmed completion: drop the dependencies that turned out not to
/// be real, then close everything.
///
/// Both happen inside one snapshot so a single undo restores the edges *and*
/// the statuses.
fn confirm_completion(
    mut graph: Signal<TaskGraph>,
    offsets: Signal<Offsets>,
    history: Signal<Vec<Snapshot>>,
    confirmed: &PendingCompletion,
) {
    let before = capture(graph, offsets);
    {
        let mut g = graph.write();
        for (blocked, blockers) in &confirmed.blocked {
            for blocker in blockers {
                let _ = g.unlink(*blocker, *blocked, EdgeKind::Blocks);
            }
        }
        for id in &confirmed.closing {
            let _ = g.modify(*id, |t| t.status = Status::Done);
        }
    }
    remember(history, before);
}

/// Carry out the duplicate dialog's link, and report the task to reveal.
///
/// Shared by `⏎` and the primary button so the keyboard and the mouse cannot
/// diverge. `reveal` is left to the caller rather than pulled in here, which
/// keeps three more signals out of the signature.
///
/// The offer is recomputed from the live graph rather than trusting what was
/// rendered: the dialog may have been sitting open while a sync landed.
/// `None` means nothing happened — no link was available, or it was refused.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a distinct signal; bundling them into a struct \
              would only move the list somewhere less obvious"
)]
fn confirm_duplicate_link(
    graph: Signal<TaskGraph>,
    offsets: Signal<Offsets>,
    history: Signal<Vec<Snapshot>>,
    selected: Signal<HashSet<TaskId>>,
    mut duplicate: Signal<Option<DuplicateTitle>>,
    mut draft: Signal<String>,
    note: Signal<Note>,
    role: NewTaskRole,
) -> Option<TaskId> {
    let existing = duplicate()?.chosen();
    let linked = link_existing(graph, offsets, history, selected, note, existing, role)?;
    duplicate.set(None);
    draft.set(String::new());
    Some(linked)
}

/// Attach an existing task per the current mode, as an alternative to creating a
/// second one with the same name.
///
/// Shared by the duplicate dialog and the add-field's picker, which are two ways
/// of noticing the same thing: the task you are typing already exists. Neither
/// may attach it differently from the other.
///
/// The offer is recomputed from the live graph rather than trusting what was
/// rendered — a dialog can sit open while a sync lands, and a picker is rebuilt
/// on every keystroke. `None` means nothing happened: no link was available, or
/// the model refused it.
fn link_existing(
    mut graph: Signal<TaskGraph>,
    offsets: Signal<Offsets>,
    history: Signal<Vec<Snapshot>>,
    mut selected: Signal<HashSet<TaskId>>,
    mut note: Signal<Note>,
    existing: TaskId,
    role: NewTaskRole,
) -> Option<TaskId> {
    let selection: Vec<TaskId> = selected.read().iter().copied().collect();
    let edges = offer_for(&graph.read(), existing, role, &selection).edges(existing);

    // Nothing to attach it to. Reporting success here would look like the link
    // had been made, so the caller is told nothing happened and leaves its
    // question on screen.
    if edges.is_empty() {
        return None;
    }

    let before = capture(graph, offsets);
    let linked = with_links(&graph.read(), &edges);
    match linked {
        Ok(next) => {
            graph.set(next);
            remember(history, before);
            let mut s = selected.write();
            s.clear();
            s.insert(existing);
            drop(s);
            Some(existing)
        }
        Err(why) => {
            note.set(Note::problem(why));
            None
        }
    }
}

/// Members of `selection` that have no selected ancestor.
///
/// Grouping must move only these. Re-parenting every selected task would
/// flatten the selection's own structure — a child caught in the marquee
/// alongside its parent should stay under that parent, not become its sibling.
fn selection_roots(graph: &TaskGraph, selection: &HashSet<TaskId>) -> Vec<TaskId> {
    let mut roots: Vec<TaskId> = selection
        .iter()
        .copied()
        .filter(|id| {
            let mut cursor = graph.parent(*id);
            while let Some(ancestor) = cursor {
                if selection.contains(&ancestor) {
                    return false;
                }
                cursor = graph.parent(ancestor);
            }
            true
        })
        .collect();
    roots.sort_unstable();
    roots
}

/// The parent every root shares, if they all share one.
///
/// A group carved out of one container should stay inside it rather than
/// escaping to the top level.
fn common_parent(graph: &TaskGraph, roots: &[TaskId]) -> Option<TaskId> {
    let first = graph.parent(*roots.first()?)?;
    roots
        .iter()
        .all(|id| graph.parent(*id) == Some(first))
        .then_some(first)
}

/// Creation order doubles as the layout's stable sort key, so a new task takes
/// the next ordinal and lands at the end — leaving every existing box where it
/// already is. Real timestamps arrive with persistence; until then an ordinal
/// carries the same ordering guarantee without needing a clock, which
/// `wasm32-unknown-unknown` would not give us anyway.
fn next_ordinal(graph: &TaskGraph) -> u64 {
    graph.tasks().map(|t| t.created_at).max().unwrap_or(0) + 1
}

/// What a mouse drag is currently doing.
#[derive(Clone, Copy, PartialEq)]
enum Drag {
    /// Moving the whole viewport.
    Pan { x: f64, y: f64 },
    /// Moving one box. Dragging a container carries its children, because a
    /// child's on-screen position adds its ancestors' offsets.
    Node {
        id: TaskId,
        x: f64,
        y: f64,
        /// Whether the pointer has travelled far enough to count as a drag.
        ///
        /// Without this a plain click would register as a zero-distance drag
        /// onto empty space and silently detach the task from its parent.
        moved: bool,
    },
    /// Rubber-banding a dependency out of a box's port.
    Edge {
        from: TaskId,
        /// Started from the right-hand port, meaning `from` blocks whatever it
        /// lands on. The left-hand port means the reverse.
        outgoing: bool,
    },
    /// Sweeping a selection rectangle across the canvas. Corners are in world
    /// coordinates so the box stays anchored to the graph while panning.
    Marquee { start: Point, current: Point },
}

/// A completion waiting on confirmation.
///
/// Two things can make completing a task more than it appears, and both may
/// apply at once:
///
/// - It contains unfinished subtasks. A done parent must not hold open
///   children, so those close too.
/// - It has unfinished blockers. Finishing it claims the wait was not real, so
///   those dependencies are dropped.
///
/// Either one deletes or closes something the user did not name, which is why
/// it is worth asking.
#[derive(Clone, PartialEq)]
struct PendingCompletion {
    /// Everything that will end up `Done`.
    closing: Vec<TaskId>,
    /// Subtasks pulled in that were not asked for directly.
    cascading: Vec<TaskId>,
    /// Dependencies to drop, as (blocked task, its blockers).
    blocked: Vec<(TaskId, Vec<TaskId>)>,
}

impl PendingCompletion {
    /// Whether anything beyond the literal request is happening.
    fn needs_asking(&self) -> bool {
        !self.cascading.is_empty() || !self.blocked.is_empty()
    }
}

/// What pressing Enter in the capture field will do.
#[derive(Clone, Copy, PartialEq)]
enum CaptureMode {
    /// Create a loose task.
    Task,
    /// Wrap the current selection in a new parent, named by what you type.
    /// Reuses the capture field rather than inventing a second text input.
    Group,
}

/// What a newly typed task becomes, relative to whatever is selected.
///
/// Two motions come up about equally often — breaking a task down into the
/// things that must happen *before* it, and filing smaller pieces *inside* it —
/// and neither is a sane guess for the other. So it is a mode you set, on `t`,
/// rather than something inferred from the task.
#[derive(Clone, Copy, PartialEq)]
enum NewTaskRole {
    /// Upstream: the new task blocks everything selected.
    Blocker,
    /// Inside: the new task becomes a subtask of the selected one.
    Subtask,
}

impl NewTaskRole {
    fn toggled(self) -> Self {
        match self {
            NewTaskRole::Blocker => NewTaskRole::Subtask,
            NewTaskRole::Subtask => NewTaskRole::Blocker,
        }
    }

    fn label(self) -> &'static str {
        match self {
            NewTaskRole::Blocker => "new: blocker",
            NewTaskRole::Subtask => "new: subtask",
        }
    }
}

/// How dependencies get drawn. Both work; this is a preference, not a mode the
/// model knows about.
#[derive(Clone, Copy, PartialEq)]
enum EdgeGesture {
    /// Drag a box over the intended blocker and pull it back out. One gesture
    /// covers move, re-parent, detach and link, at the cost of being invisible
    /// until you know it exists.
    HoverOut,
    /// Drag from a dot on a box's edge to another box. Conventional and
    /// discoverable; dragging a box then only ever moves it.
    Ports,
}

impl EdgeGesture {
    fn label(self) -> &'static str {
        match self {
            EdgeGesture::HoverOut => "links: hover-out",
            EdgeGesture::Ports => "links: ports",
        }
    }

    fn toggled(self) -> Self {
        match self {
            EdgeGesture::HoverOut => EdgeGesture::Ports,
            EdgeGesture::Ports => EdgeGesture::HoverOut,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct View {
    pan_x: f64,
    pan_y: f64,
    zoom: f64,
}

impl Default for View {
    fn default() -> Self {
        Self {
            pan_x: 40.0,
            pan_y: 90.0,
            zoom: 1.0,
        }
    }
}

/// Text form of the flow direction, for the saved view state.
fn flow_name(flow: Flow) -> &'static str {
    match flow {
        Flow::LeftToRight => "lr",
        Flow::TopToBottom => "tb",
    }
}

fn flow_from(name: Option<&str>) -> Flow {
    match name {
        Some("tb") => Flow::TopToBottom,
        _ => Flow::LeftToRight,
    }
}

#[component]
pub fn Canvas() -> Element {
    let startup = use_hook(crate::seed::take);

    let mut graph = use_signal(|| startup.graph.clone());
    let store = use_hook(|| startup.store.clone());
    // Shown in the help pane. Which file is live depends on the environment,
    // and a Dock launch does not see your shell's — so never leave it a guess.
    let feedback_path = use_hook(|| startup.feedback_path.clone());
    // `Some` while the sheet is open, holding the draft and its kind.
    let mut feedback = use_signal(|| Option::<(String, crate::feedback::Kind)>::None);
    // Set when clicking an arrow would remove more than the one dependency it
    // appears to be.
    let mut pending_unlink = use_signal(|| Option::<Vec<(TaskId, TaskId)>>::None);
    let mut delete_prompt = use_signal(|| Option::<DeletePrompt>::None);
    // `Some` while a new task is being named to go between two others.
    let mut inserting = use_signal(|| Option::<Insertion>::None);
    let mut insert_el = use_signal(|| Option::<std::rc::Rc<MountedData>>::None);
    // `Some` while the search box is open; the text may still be empty.
    let mut query = use_signal(|| Option::<String>::None);
    // Path focused into, outermost first. The last entry is the current frame.
    let mut focus = use_signal(|| startup.view.focus.clone());
    // Boxes shut by hand while a search had forced them open. Cleared when the
    // search closes, so re-searching starts from a clean slate.
    let mut kept_shut = use_signal(HashSet::<TaskId>::new);
    // Edges the trackers assert. Refreshed after every sync, since a tracker
    // may have added or dropped links since the last one.
    let locked = use_signal(|| startup.locked.clone());

    let mut search_el = use_signal(|| Option::<std::rc::Rc<MountedData>>::None);
    let store_label = use_hook(|| match &startup.store {
        Some(store) => store.path().display().to_string(),
        None => "not saving (--no-save, or your data could not be read)".to_string(),
    });

    let mut collapsed = use_signal(|| startup.view.collapsed.iter().copied().collect::<HashSet<_>>());
    let mut selected = use_signal(HashSet::<TaskId>::new);
    let mut offsets = use_signal(|| {
        startup
            .view
            .offsets
            .iter()
            .map(|(id, dx, dy)| (*id, (*dx, *dy)))
            .collect::<Offsets>()
    });
    let mut view = use_signal(View::default);
    let mut drag = use_signal(|| Option::<Drag>::None);
    // The box a drop would land in, tracked live so the target can be
    // highlighted — dropping blind is guesswork.
    let mut drop_target = use_signal(|| Option::<TaskId>::None);
    // The box the drag has entered and then left, which releasing outside will
    // turn into a blocker.
    //
    // "Hover over it, then pull it out" is an enter-then-exit transition, not a
    // duration — so this needs no dwell timer, and it fires the moment the
    // pointer leaves rather than after an invisible wait.
    let mut armed = use_signal(|| Option::<TaskId>::None);
    let mut gesture = use_signal(|| match startup.view.gesture.as_deref() {
        Some("ports") => EdgeGesture::Ports,
        _ => EdgeGesture::HoverOut,
    });
    let history = use_signal(Vec::<Snapshot>::new);
    let mut draft = use_signal(String::new);
    // Where the picker's highlight sits: 0 is "create what I typed", so the
    // default behaviour of ⏎ is untouched until you deliberately arrow into the
    // suggestions. Reset on every keystroke, since the list is rebuilt then.
    let mut picked = use_signal(|| 0usize);
    let mut capture_mode = use_signal(|| CaptureMode::Task);
    let mut new_role = use_signal(|| NewTaskRole::Blocker);
    // The task being renamed, and the text so far. `None` when not editing.
    let mut editing = use_signal(|| Option::<(TaskId, String)>::None);
    let mut edit_el = use_signal(|| Option::<std::rc::Rc<MountedData>>::None);
    // The same again for the link. A parallel pair rather than one field with a
    // mode: the two are edited in different places in the pane and can be open
    // independently, and threading a discriminant through every rename handler
    // would complicate the path that already works.
    let mut linking = use_signal(|| Option::<(TaskId, String)>::None);
    let mut link_el = use_signal(|| Option::<std::rc::Rc<MountedData>>::None);
    // Tasks whose status DAG-do could not write back, and the tracker's reason.
    // Not persisted: every sync re-attempts the write, so this refills itself if
    // the problem is still there and clears itself the moment it is fixed.
    let mut push_failures = use_signal(HashMap::<TaskId, String>::new);
    let mut show_help = use_signal(|| false);
    let mut show_completed = use_signal(|| startup.view.show_completed.unwrap_or(true));
    let mut only_actionable = use_signal(|| startup.view.only_actionable.unwrap_or(false));
    let mut flow = use_signal(|| flow_from(startup.view.flow.as_deref()));
    // Bulk paste. `None` when the sheet is closed.
    let mut paste = use_signal(|| Option::<String>::None);
    let mut import_note = use_signal(|| Note::ok(startup.note.clone()));
    // Focus Mode: the one task being worked on, and the picker that asks which.
    // Not saved. A new session starts in Plan Mode.
    let mut doing = use_signal(|| Option::<TaskId>::None);
    let mut choosing = use_signal(|| Option::<FocusChoice>::None);
    let mut adding = use_signal(|| Option::<(NewTaskRole, String)>::None);
    let focus_mode = FocusMode { doing, choosing, adding, selected, note: import_note };
    // You cannot focus on a task you cannot start. An undo, a sync or a `dagdo`
    // command can take that away from under the mode, so check on every change.
    use_effect(move || {
        if let Some(id) = doing()
            && !graph.read().actionable().contains(&id)
        {
            doing.set(None);
            import_note.set(Note::problem(
                "that task can no longer be started — back to Plan Mode",
            ));
        }
    });
    // Text forwarded by `cat tasks.md | dagdo-app` while this window is up.
    // The socket lives on a blocking thread, so it hands work over a channel
    // rather than touching signals from off the UI thread.
    // Signals rather than plain values: they are Copy, so every event handler
    // can capture them without fighting over ownership.
    let config = use_signal(|| startup.config.clone());
    let graph_path = use_signal(|| startup.graph_path.clone());
    let mut syncing = use_signal(|| false);
    // `Some` while the credentials sheet is open: the slots, and the draft text
    // for whichever one is being edited.
    let mut creds_sheet = use_signal(|| Option::<(Vec<crate::integrations::Slot>, usize, String)>::None);
    // `Some` while a fetched sync is waiting to be accepted. Nothing has touched
    // the graph yet at that point — the fetch is parked here in full.
    let mut review = use_signal(|| Option::<SyncReview>::None);

    // Fetching talks to the network and takes a second or two, which is long
    // enough to freeze a window — so it happens on a thread and comes back
    // here. The graph is only ever touched on this side.
    // The write-back half reports separately, because it finishes later: the
    // graph is already updated and on screen while the tracker is still being
    // told about it.
    let write_results = use_coroutine(move |mut rx: UnboundedReceiver<Written>| async move {
        while let Some(written) = rx.next().await {
            if let Some(line) = written.summary() {
                crate::journal::write(&graph_path.read(), &line);
                import_note.set(if written.failed.is_empty() && written.problems.is_empty() {
                    Note::ok(line)
                } else {
                    Note::problem(line)
                });
            }
            // Replace this provider's failures wholesale: a key that pushed
            // cleanly this time must stop being marked, and one that is still
            // refused stays marked without needing to be re-detected.
            let g = graph.read();
            let mut marks = push_failures.write();
            marks.retain(|id, _| {
                g.task(*id)
                    .and_then(|t| t.external.as_ref())
                    .is_none_or(|x| x.provider != written.provider)
            });
            for (key, why) in &written.failed {
                if let Some(id) = task_for_key(&g, written.provider, key) {
                    marks.insert(id, why.clone());
                }
            }
        }
    });

    let sync_results = use_coroutine(
        move |mut rx: UnboundedReceiver<(Vec<crate::integrations::Fetched>, Vec<String>)>| {
            async move {
                while let Some((batch, problems)) = rx.next().await {
                    // What this would do, worked out before any of it happens.
                    // A sync that changes nothing visible is landed straight
                    // away: a dialog saying "nothing to accept" on every launch
                    // would train people to dismiss the one that matters.
                    let plan = plan_of(&graph.read(), &batch);
                    if plan.iter().all(|group| group.rows.is_empty()) {
                        land_sync(
                            SyncLanding {
                                graph,
                                offsets,
                                history,
                                locked,
                                config,
                                graph_path,
                                note: import_note,
                                syncing,
                                back: write_results.tx(),
                            },
                            batch,
                            problems,
                            &BTreeSet::new(),
                        );
                        continue;
                    }

                    // Fetching is over, so the spinner should stop even though
                    // the sync has not finished: what it is waiting on now is a
                    // person, and `y` should be able to start over.
                    syncing.set(false);
                    review.set(Some(SyncReview {
                        batch,
                        problems,
                        groups: plan,
                    }));
                }
            }
        },
    );



    let inbox = use_coroutine(move |mut rx: UnboundedReceiver<String>| async move {
        while let Some(text) = rx.next().await {
            import_note.set(match absorb_import(graph, offsets, history, &text) {
                Ok(note) => Note::ok(note),
                Err(e) => Note::problem(format!("piped import failed: {e}")),
            });
        }
    });

    // Commands from `dagdo`, applied here rather than against the file: this
    // window holds the graph and autosaves, so an edit written underneath it
    // would be overwritten by the next save.
    //
    // Each request carries the channel to answer on, because the sender is a
    // process blocked on a socket waiting to print the result — unlike a pipe,
    // which nobody is waiting on.
    let commands = use_coroutine(
        move |mut rx: UnboundedReceiver<(dagdo_ops::Command, std::sync::mpsc::Sender<String>)>| async move {
            while let Some((command, reply)) = rx.next().await {
                let mutating = command.is_mutation();
                let before = capture(graph, offsets);

                let answer = match dagdo_ops::apply(&mut graph.write(), &command) {
                    Ok(outcome) => {
                        // One undo step per command, so a mistaken agent edit is
                        // reversed the same way a mistaken drag is.
                        if mutating && outcome.changed_something() {
                            remember(history, before);
                            import_note.set(Note::ok(describe(&outcome)));
                        }
                        serde_json::json!({ "ok": true, "outcome": outcome })
                    }
                    Err(error) => serde_json::json!({ "ok": false, "error": error }),
                };
                let _ = reply.send(answer.to_string());
            }
        },
    );

    // Sync on the way out, so a ticket closed in this session reaches the
    // tracker without waiting for the next launch.
    //
    // A window-close handler rather than code after `launch`: on macOS the
    // process is terminated by Cocoa rather than unwinding, so nothing after
    // `launch` ever runs. Blocking here is acceptable — the window is going
    // away, and a couple of seconds is better than a change sitting unsent.
    #[cfg(feature = "desktop")]
    dioxus::desktop::use_wry_event_handler(move |event, _| {
        use dioxus::desktop::tao::event::{Event as TaoEvent, WindowEvent};
        if !matches!(
            event,
            TaoEvent::WindowEvent {
                event: WindowEvent::CloseRequested | WindowEvent::Destroyed,
                ..
            }
        ) {
            return;
        }
        if already_synced_out() {
            return;
        }


        let config = config.read().clone();
        let path = graph_path.read().clone();
        crate::journal::write(&path, "window closing — running a final sync");
        if config.active_azure().count() == 0 {
            crate::journal::write(&path, "no integrations configured; nothing to sync");
            return;
        }

        // Read the graph back from disk: autosave has already written it, so
        // the file is the authority and there is no in-memory state to smuggle
        // out of a closing component.
        let store = dagdo_store::Store::new(&path);
        let Ok(Some(saved)) = store.load() else {
            return;
        };
        let mut on_disk = saved.graph;

        let (mut fetched, problems) = crate::integrations::fetch_all(&config, &path);
        for problem in problems {
            crate::journal::write(&path, &problem);
        }
        for item in &mut fetched {
            // Nothing is held back here, and nothing is reviewed: the window is
            // already going away, so there is nobody to ask. Taking everything
            // is also the safe end of the choice — a held item would be offered
            // again next launch, but a dialog nobody can answer would strand the
            // whole sync.
            let (pushes, line, warnings) =
                crate::integrations::apply(&mut on_disk, item, &BTreeSet::new());
            crate::journal::write(&path, &line);
            for warning in warnings {
                crate::journal::write(&path, &format!("  ! {warning}"));
            }
            // Nothing to mark up on the way out — the window is going. The log
            // is the only place a refusal can land, and the next launch will
            // re-attempt the write and colour the node then.
            if let Some(line) = crate::integrations::finish(&config, item, &pushes).summary() {
                crate::journal::write(&path, &line);
            }
        }
        if on_disk.validate().is_ok() {
            match store.save(&on_disk, &saved.view) {
                Ok(()) => crate::journal::write(&path, "exit sync saved"),
                Err(e) => crate::journal::write(&path, &format!("could not save on exit: {e}")),
            }
        }
    });

    use_hook(move || {
        #[cfg(unix)]
        if let Some(listener) = crate::ipc::take_listener() {
            let tx = inbox.tx();
            let commands = commands.tx();
            std::thread::spawn(move || {
                crate::ipc::serve(
                    listener,
                    |text| {
                        let _ = tx.unbounded_send(text);
                    },
                    move |command| {
                        let (back, wait) = std::sync::mpsc::channel();
                        if commands.unbounded_send((command, back)).is_err() {
                            return error_reply("the window is shutting down");
                        }
                        // Bounded so a wedged UI cannot hold a caller forever;
                        // a command that takes this long has gone wrong anyway.
                        match wait.recv_timeout(std::time::Duration::from_secs(9)) {
                            Ok(reply) => reply,
                            Err(_) => error_reply("the window did not answer in time"),
                        }
                    },
                );
            });
        }
        #[cfg(not(unix))]
        let _ = inbox;
    });
    let pending = use_signal(|| Option::<PendingCompletion>::None);
    // Set when the capture field is asked to create a title that already
    // exists; cleared by whichever way the question gets answered.
    let mut duplicate = use_signal(|| Option::<DuplicateTitle>::None);
    // Handle to the capture input so `q` can focus it without the mouse.
    let mut capture_el = use_signal(|| Option::<std::rc::Rc<MountedData>>::None);
    // Escape hands focus back here rather than merely blurring the field:
    // a bare blur leaves focus on the body, where canvas shortcuts stop firing.
    let mut root_el = use_signal(|| Option::<std::rc::Rc<MountedData>>::None);
    // Tracked so the wheel can zoom about the pointer: Dioxus's wheel event
    // carries a delta but no coordinates.
    let mut pointer = use_signal(|| (0.0_f64, 0.0_f64));

    let laid_out = use_memo(move || {
        let g = graph.read();
        let mut hidden: HashSet<TaskId> = HashSet::new();
        // Focus first: it decides what the other filters even apply to.
        if let Some(frame) = focus().last().copied() {
            let inside = descendants_of(&g, frame);
            hidden.extend(g.tasks().map(|t| t.id).filter(|id| !inside.contains(id)));
        }
        if !show_completed() {
            hidden.extend(g.tasks().filter(|t| !t.is_open()).map(|t| t.id));
        }
        if only_actionable() {
            let keep = actionable_with_ancestors(&g);
            hidden.extend(g.tasks().map(|t| t.id).filter(|id| !keep.contains(id)));
        }
        // Filters compose by intersection of what they keep, which is the same
        // as the union of what they hide — so a search does not resurrect
        // anything the completed or actionable filters had already put away.
        if let Some(text) = query()
            && !text.trim().is_empty()
        {
            let keep = search_keep(&g, &text);
            hidden.extend(g.tasks().map(|t| t.id).filter(|id| !keep.contains(id)));
        }
        // Worked out before layout so the box can be widened to hold it.
        let badges: HashMap<TaskId, String> = g
            .tasks()
            .filter_map(|task| {
                let hidden_children = collapsed.read().contains(&task.id)
                    && !g.children(task.id).is_empty();
                let review =
                    needs_review(&g, task.id) || push_failures.read().contains_key(&task.id);
                let badge = match (review, hidden_children) {
                    (true, true) => format!("! +{}", g.children(task.id).len()),
                    (true, false) => "!".to_string(),
                    (false, true) => format!("+{}", g.children(task.id).len()),
                    (false, false) => return None,
                };
                Some((task.id, badge))
            })
            .collect();

        let mut shut = collapsed.read().clone();
        for id in forced_open(&g, query().as_deref(), &kept_shut.read()) {
            shut.remove(&id);
        }
        // A collapse mark on the frame — or on anything above it — would anchor
        // the whole focused subtree to a box that the focus filter has already
        // hidden, leaving a blank canvas. Those marks are meaningless here:
        // nothing at or above the frame is drawn to be collapsed.
        if let Some(frame) = focus().last().copied() {
            for id in frame_and_ancestors(&g, frame) {
                shut.remove(&id);
            }
        }

        layout(
            &g,
            &Options {
                collapsed: shut,
                hidden,
                flow: flow(),
                badges,
                ..Default::default()
            },
        )
    });

    // Autosave. `use_effect` re-runs whenever a signal it reads changes, so
    // simply reading everything worth keeping is the whole subscription.
    //
    // Skipped mid-drag: offsets change on every mouse move, and a drag is one
    // change in progress rather than hundreds of them. Ending the drag clears
    // `drag`, which re-runs this and writes once.
    let mut save_error = use_signal(String::new);
    use_effect(move || {
        let Some(store) = store.as_ref() else {
            return;
        };
        if drag().is_some() {
            return;
        }

        let view = dagdo_store::ViewState {
            collapsed: collapsed.read().iter().copied().collect(),
            offsets: offsets
                .read()
                .iter()
                .map(|(id, (dx, dy))| (*id, *dx, *dy))
                .collect(),
            focus: focus.read().clone(),
            flow: Some(flow_name(flow()).to_string()),
            gesture: Some(
                match gesture() {
                    EdgeGesture::Ports => "ports",
                    EdgeGesture::HoverOut => "hover-out",
                }
                .to_string(),
            ),
            show_completed: Some(show_completed()),
            only_actionable: Some(only_actionable()),
        };

        match store.save(&graph.read(), &view) {
            Ok(()) => {
                if !save_error.read().is_empty() {
                    save_error.set(String::new());
                }
            }
            // Silence here would mean losing work without knowing it.
            Err(e) => {
                eprintln!("dagdo: {e}");
                save_error.set(format!("not saving: {e}"));
            }
        }
    });

    let selection = use_memo(move || {
        let g = graph.read();
        let mut ids: Vec<TaskId> = selected.read().iter().copied().collect();
        // Creation order, so a multi-selection reads the same way the diagram does.
        ids.sort_by_key(|id| g.task(*id).map(|t| (t.created_at, t.id)));
        let names = ids.iter().filter_map(|id| g.task(*id).map(|t| t.title.clone()));
        match ids.len() {
            1 => (
                details_of(&g, ids[0], push_failures.read().get(&ids[0]).cloned()),
                Vec::new(),
            ),
            _ => (None, names.collect()),
        }
    });

    let stats = use_memo(move || {
        let g = graph.read();
        Stats {
            actionable: g.actionable().len(),
            stalled: g.stalled().len(),
            review: g
                .tasks()
                .filter(|t| needs_review(&g, t.id) || push_failures.read().contains_key(&t.id))
                .count(),
            orphans: g.orphans().len(),
            rootless: g.rootless().len(),
        }
    });

    // Show what releasing right now would create. Both gestures are otherwise
    // invisible until after the fact, which is the main thing wrong with them.
    let pending_link: Option<(Point, Point)> = match drag() {
        Some(Drag::Edge { from, outgoing }) => {
            screen_rect(&graph.read(), &laid_out(), &offsets.read(), from).map(|r| {
                let start = Point {
                    x: if outgoing { r.right() } else { r.x },
                    y: r.centre().y,
                };
                let (px, py) = pointer();
                (start, to_world(view(), px, py))
            })
        }
        Some(Drag::Node { id, moved: true, .. }) => armed().and_then(|blocker| {
            let g = graph.read();
            let l = laid_out();
            let o = offsets.read();
            Some((
                screen_rect(&g, &l, &o, blocker)?.centre(),
                screen_rect(&g, &l, &o, id)?.centre(),
            ))
        }),
        _ => None,
    };

    rsx! {
        style { {STYLE} }

        // Focus lives here so the canvas has somewhere to receive key events;
        // an <svg> is not focusable on its own.
        div {
            class: "app-root",
            tabindex: "0",
            autofocus: true,
            onmounted: move |e| {
                root_el.set(Some(e.data()));
                fit_to_view(root_el, laid_out().bounds, view);
                // Open with what the trackers currently say.
                crate::journal::write(&graph_path.read(), "starting up");
                begin_sync(
                    config.read().clone(),
                    graph_path.read().clone(),
                    sync_results.tx(),
                    syncing,
                    import_note,
                );
            },
            onkeydown: move |e: Event<KeyboardData>| {
                // A sync waiting to be accepted answers first, because it can
                // land on top of anything: the fetch that produced it finished
                // on its own schedule. Whatever was already open stays open
                // underneath and gets the keyboard back when this closes.
                if review.read().is_some() {
                    e.prevent_default();
                    match e.key() {
                        Key::Enter => accept_review(
                            SyncLanding {
                                graph,
                                offsets,
                                history,
                                locked,
                                config,
                                graph_path,
                                note: import_note,
                                syncing,
                                back: write_results.tx(),
                            },
                            review,
                        ),
                        Key::Escape => discard_review(review, import_note),
                        _ => {}
                    }
                    return;
                }

                // The duplicate question owns the keyboard while it is up. It
                // has to, rather than relying on a focused button: the capture
                // field keeps focus after committing, so ⏎ would otherwise go
                // straight back to it and re-ask the same question forever.
                // Every other key is swallowed so canvas shortcuts cannot fire
                // behind a dialog that is asking about the selection.
                if duplicate().is_some() {
                    e.prevent_default();
                    match e.key() {
                        Key::Enter => {
                            if let Some(id) = confirm_duplicate_link(
                                graph,
                                offsets,
                                history,
                                selected,
                                duplicate,
                                draft,
                                import_note,
                                new_role(),
                            ) {
                                reveal(root_el, laid_out, graph, view, import_note, id);
                            }
                        }
                        // Backing out keeps the draft, so the name can be
                        // adjusted rather than retyped.
                        Key::Escape => {
                            duplicate.set(None);
                            focus_element(capture_el);
                        }
                        _ => {}
                    }
                    return;
                }

                if let Some(mut choice) = choosing() {
                    e.prevent_default();
                    let last = choice.options.len() - 1;
                    let back = matches!(e.key(), Key::ArrowUp)
                        || (matches!(e.key(), Key::Tab) && e.modifiers().shift());
                    match e.key() {
                        Key::Enter => focus_mode.enter(choice.options[choice.chosen]),
                        Key::Escape => choosing.set(None),
                        Key::ArrowUp | Key::ArrowDown | Key::Tab => {
                            // Wraps, like ⇥ on the canvas.
                            choice.chosen = match (back, choice.chosen) {
                                (true, 0) => last,
                                (true, n) => n - 1,
                                (false, n) if n == last => 0,
                                (false, n) => n + 1,
                            };
                            choosing.set(Some(choice));
                        }
                        _ => {}
                    }
                    return;
                }

                if let Some(mut prompt) = delete_prompt() {
                    e.prevent_default();
                    let advances = matches!(&e.key(), Key::Enter)
                        || matches!(&e.key(), Key::Character(c) if c == "d");
                    if matches!(e.key(), Key::Escape) || !advances {
                        delete_prompt.set(None);
                        return;
                    }

                    prompt.gates_passed += 1;
                    if !prompt.ready() {
                        delete_prompt.set(Some(prompt));
                        return;
                    }

                    let before = capture(graph, offsets);
                    {
                        let mut g = graph.write();
                        for id in &prompt.doomed {
                            g.remove_task(*id);
                        }
                    }
                    // Prune view state for tasks that no longer exist, inside the
                    // same snapshot so undo brings their positions back too.
                    offsets.write().retain(|id, _| !prompt.doomed.contains(id));
                    collapsed.write().retain(|id| !prompt.doomed.contains(id));
                    remember(history, before);

                    let surviving = prune_focus(&graph.read(), &focus.read());
                    focus.set(surviving);
                    selected.write().clear();
                    delete_prompt.set(None);
                    import_note.set(Note::ok(format!(
                        "deleted {} task{}",
                        prompt.doomed.len(),
                        if prompt.doomed.len() == 1 { "" } else { "s" }
                    )));
                    return;
                }

                if is_undo(&e.key(), e.modifiers()) {
                    e.prevent_default();
                    undo(history, graph, offsets, selected);
                    return;
                }
                // Focus Mode has a few keys of its own. `o` and `!` carry on to
                // the arms below, where they mean what they always mean; every
                // other key stops here, because planning is what the mode is
                // for getting away from. Stood down while the feedback sheet is
                // open, so esc closes the sheet and not the mode.
                if doing().is_some() && feedback().is_none() {
                    match e.key() {
                        ref k if is_complete(k) => {
                            e.prevent_default();
                            focus_mode.complete(graph, offsets, history);
                            return;
                        }
                        // The naming field first, if it is open: esc closes
                        // the topmost thing.
                        Key::Escape => {
                            if adding().is_some() {
                                adding.set(None);
                            } else {
                                doing.set(None);
                            }
                            return;
                        }
                        Key::Character(c) if c == "m" => {
                            adding.set(None);
                            doing.set(None);
                            return;
                        }
                        Key::Character(c) if c == "b" || c == "s" => {
                            e.prevent_default();
                            let role = if c == "b" {
                                NewTaskRole::Blocker
                            } else {
                                NewTaskRole::Subtask
                            };
                            adding.set(Some((role, String::new())));
                            return;
                        }
                        Key::Character(c) if c == "[" || c == "]" => {
                            e.prevent_default();
                            let next = doing()
                                .and_then(|id| focus_neighbour(&graph.read(), id, c == "["));
                            match next {
                                Some(id) => focus_mode.enter(id),
                                None => import_note.set(Note::ok(
                                    "this is the only task you can start here",
                                )),
                            }
                            return;
                        }
                        Key::Character(c) if c == "o" || c == "!" => {}
                        _ => return,
                    }
                }
                // ⌘V on the canvas means "these lines are tasks". Inside a text
                // field the keystroke never gets here — the field stops
                // propagation and the platform pastes into it as usual.
                if is_paste(&e.key(), e.modifiers()) {
                    e.prevent_default();
                    match read_clipboard() {
                        Ok(text) if !text.trim().is_empty() => {
                            import_note.set(Note::clear());
                            // Into the import sheet rather than straight into
                            // the graph: a paste can be dozens of tasks, and
                            // seeing them before they land is the difference
                            // between a preview and an accident.
                            paste.set(Some(text));
                        }
                        Ok(_) => import_note.set(Note::problem("the clipboard is empty")),
                        Err(why) => import_note.set(Note::problem(why)),
                    }
                    return;
                }

                if let Some(command) = zoom_command(&e.key(), e.modifiers()) {
                    e.prevent_default();
                    match command {
                        Some(factor) => {
                            zoom_about_centre(root_el, view, view().zoom * factor)
                        }
                        // ⌘0 is "show me everything" elsewhere; fit is the
                        // closest thing that means something in a graph.
                        None => fit_to_view(root_el, laid_out().bounds, view),
                    }
                    return;
                }

                // Any other command or control modifier means the keystroke
                // belongs to the platform, not to us. Every shortcut below is a
                // bare letter, so without this ⌘C reached the `c` arm and
                // toggled completed tasks — while `prevent_default` ate the
                // copy. Same for ⌘A, ⌘X and the rest.
                if e.modifiers().meta() || e.modifiers().ctrl() {
                    return;
                }
                // Shortcuts only reach here when the capture field does not have
                // focus — it stops propagation so typing stays typing.
                match e.key() {
                    Key::Character(c) if c == "q" => {
                        e.prevent_default();
                        capture_mode.set(CaptureMode::Task);
                        focus_element(capture_el);
                    }
                    Key::Character(c) if c == "e" && selected.read().len() == 1 => {
                        e.prevent_default();
                        let id = *selected.read().iter().next().expect("just checked");
                        let g = graph.read();
                        let Some(task) = g.task(id) else { return };
                        if let Some(why) = rename_refusal(task) {
                            import_note.set(Note::problem(why));
                            return;
                        }
                        editing.set(Some((id, task.title.clone())));
                        // The field lives in the details pane, so it has to be
                        // open for there to be anything to type into.
                        show_help.set(true);
                        focus_element(edit_el);
                    }
                    // `o` opens the link, `O` sets it — adjacent keys for the two
                    // halves of the same idea.
                    Key::Character(c) if c == "O" && selected.read().len() == 1 => {
                        e.prevent_default();
                        let id = *selected.read().iter().next().expect("just checked");
                        let g = graph.read();
                        let Some(task) = g.task(id) else { return };
                        if let Some(why) = link_refusal(task) {
                            import_note.set(Note::problem(why));
                            return;
                        }
                        // Prefilled with whatever is stored, not with the pane's
                        // filtered view of it: something unopenable in there is
                        // exactly what you would want to correct rather than
                        // retype from nothing.
                        linking.set(Some((id, task.url.clone().unwrap_or_default())));
                        drop(g);
                        // The field lives in the details pane, so it has to be
                        // open for there to be anything to type into.
                        show_help.set(true);
                        focus_element(link_el);
                    }
                    Key::Character(c) if c == "o" && selected.read().len() == 1 => {
                        e.prevent_default();
                        let id = *selected.read().iter().next().expect("just checked");
                        let link = graph.read().task(id).and_then(open_target);
                        match link {
                            Some(url) => import_note.set(match open_in_browser(&url) {
                                Ok(()) => Note::ok("opened in your browser"),
                                Err(why) => Note::problem(why),
                            }),
                            // Most tasks are local and have nowhere to go, so
                            // this is a normal answer rather than a failure.
                            None => import_note.set(Note::problem(
                                "nothing to open — no link on this task, and its name is not one",
                            )),
                        }
                    }
                    Key::Character(c) if c == "l" => {
                        e.prevent_default();
                        let next = gesture().toggled();
                        gesture.set(next);
                        import_note.set(Note::ok(match next {
                            EdgeGesture::HoverOut => "links: hover a box and pull out",
                            EdgeGesture::Ports => "links: drag from a dot on the edge",
                        }));
                    }
                    Key::Character(c) if c == "t" => {
                        e.prevent_default();
                        let next = new_role().toggled();
                        new_role.set(next);
                        import_note.set(Note::ok(match next {
                            NewTaskRole::Blocker => "new tasks block the selection",
                            NewTaskRole::Subtask => "new tasks nest inside the selection",
                        }));
                    }
                    Key::Character(c) if c == "g" && !selected.read().is_empty() => {
                        e.prevent_default();
                        capture_mode.set(CaptureMode::Group);
                        draft.set(String::new());
                        focus_element(capture_el);
                    }
                    ref k if is_complete(k) && !selected.read().is_empty() => {
                        e.prevent_default();
                        let ids: Vec<TaskId> = selected.read().iter().copied().collect();
                        if let Some(closed) =
                            request_completion(graph, offsets, history, pending, ids)
                        {
                            advance_after_completing(
                                graph, selected, root_el, laid_out, view, import_note, &closed,
                            );
                        }
                    }
                    Key::Character(c) if c == "d" && !selected.read().is_empty() => {
                        e.prevent_default();
                        let ids: Vec<TaskId> = selected.read().iter().copied().collect();
                        delete_prompt.set(build_delete_prompt(&graph.read(), &ids));
                    }
                    // Shut or open boxes: `space` the selection, `⇧space`
                    // everything at and below the current frame.
                    //
                    // `space` because it is the one large unbound key left, and
                    // because "toggle whatever is selected" is what it does in
                    // every tree that has one. Unlike the double-click it takes
                    // the whole selection, so a marquee folds away in one press.
                    Key::Character(c) if c == " " => {
                        e.prevent_default();
                        let everything = e.modifiers().shift();

                        // Only boxes with something inside. Shutting a leaf marks
                        // it collapsed, draws no differently, and then needs a
                        // press to undo something that never looked like it
                        // happened.
                        let ids: Vec<TaskId> = if everything {
                            foldable(&graph.read(), focus().last().copied())
                        } else {
                            selected
                                .read()
                                .iter()
                                .copied()
                                .filter(|id| !graph.read().children(*id).is_empty())
                                .collect()
                        };

                        if ids.is_empty() {
                            import_note.set(Note::problem(if everything {
                                "nothing here has subtasks to fold away"
                            } else {
                                "select a box with subtasks, or ⇧space for all of them"
                            }));
                        } else {
                            let shut = collapse_target(&laid_out(), &ids);
                            set_collapsed(collapsed, kept_shut, &ids, shut);
                        }
                    }
                    // Down a level: the selected task becomes the whole canvas.
                    //
                    // A key rather than a second click: the click had to wait out
                    // a grace period to see whether a double-click was coming, so
                    // it felt unresponsive and shared a gesture with
                    // collapse/expand. Nothing here waits for anything.
                    //
                    // A task with nothing in it focuses to an empty canvas on
                    // purpose — that is how you get a clean surface to break it
                    // down on.
                    Key::Character(c) if c == "]" => {
                        e.prevent_default();
                        // Resolved before the arms, so the read guard is gone by
                        // the time one of them writes to the selection.
                        let target = focus_target(&selected.read());
                        match target {
                            Some(id) => {
                                focus.write().push(id);
                                // Land on something inside, so `]` can be
                                // pressed again straight away — that is what
                                // makes walking down a branch one key. An empty
                                // box leaves the selection empty and the descent
                                // stops there.
                                let next = landing(&graph.read(), &laid_out(), id);
                                let mut s = selected.write();
                                s.clear();
                                s.extend(next);
                                drop(s);
                                fit_to_view(root_el, laid_out().bounds, view);
                            }
                            // Saying so beats a key that silently does nothing.
                            None => import_note.set(Note::problem(
                                "select a task to go into — ⇥ picks one",
                            )),
                        }
                    }
                    // Back up a level, landing on the task just left rather than
                    // on nothing: `[` then `]` has to return you where you were,
                    // or walking back up loses your place in the tree.
                    //
                    // `[` mirrors `]`; `u` predates both and is kept, since it is
                    // in people's fingers and costs nothing to honour.
                    ref k if matches!(k, Key::Character(c) if c == "[")
                        || matches!(k, Key::Character(c) if c.eq_ignore_ascii_case("u")) =>
                    {
                        e.prevent_default();
                        if let Some(left) = focus.write().pop() {
                            let mut s = selected.write();
                            s.clear();
                            s.insert(left);
                        }
                        fit_to_view(root_el, laid_out().bounds, view);
                    }
                    // Cycle the boxes at this level.
                    //
                    // The other half of bracket navigation: `[` and `]` change
                    // level, `⇥` chooses which sibling to change level on. Every
                    // visible box is a stop — narrowing that is what the `a` and
                    // `c` filters are for, and filtering again here would skip
                    // boxes that are plainly on screen.
                    Key::Tab => {
                        e.prevent_default();
                        let frame = focus().last().copied();
                        let level = navigable(&graph.read(), &laid_out(), frame);
                        let next = cycle_to(&level, &selected.read(), e.modifiers().shift());
                        match next {
                            Some(id) => {
                                {
                                    let mut s = selected.write();
                                    s.clear();
                                    s.insert(id);
                                }
                                // A highlight off the edge of the window looks
                                // like nothing happened.
                                reveal(root_el, laid_out, graph, view, import_note, id);
                            }
                            None => import_note
                                .set(Note::ok("nothing at this level to cycle")),
                        }
                    }
                    Key::Character(c) if c == "y" => {
                        e.prevent_default();
                        begin_sync(
                            config.read().clone(),
                            graph_path.read().clone(),
                            sync_results.tx(),
                            syncing,
                            import_note,
                        );
                    }
                    Key::Character(c) if c == "k" => {
                        e.prevent_default();
                        let slots = crate::integrations::slots(&config.read());
                        creds_sheet.set(Some((slots, 0, String::new())));
                    }
                    Key::Character(c) if c == "s" => {
                        e.prevent_default();
                        if query().is_none() {
                            query.set(Some(String::new()));
                        }
                        focus_element(search_el);
                    }
                    Key::Character(c) if c == "m" => {
                        e.prevent_default();
                        focus_mode.start(&graph.read(), focus().last().copied());
                    }
                    Key::Character(c) if c == "a" => {
                        e.prevent_default();
                        only_actionable.set(!only_actionable());
                    }
                    Key::Character(c) if c == "c" => {
                        e.prevent_default();
                        show_completed.set(!show_completed());
                    }
                    Key::Character(c) if c == "!" => {
                        e.prevent_default();
                        feedback.set(Some((String::new(), crate::feedback::Kind::Idea)));
                    }
                    Key::Character(c) if c == "i" => {
                        e.prevent_default();
                        import_note.set(Note::clear());
                        paste.set(Some(String::new()));
                    }
                    Key::Character(c) if c == "f" => {
                        e.prevent_default();
                        fit_to_view(root_el, laid_out().bounds, view);
                    }
                    Key::Character(c) if c == "r" => {
                        e.prevent_default();
                        flow.set(flow().toggled());
                        // Manual nudges are meaningless against the other axis.
                        offsets.write().clear();
                    }
                    Key::Character(c) if c == "?" => {
                        e.prevent_default();
                        show_help.set(!show_help());
                    }
                    Key::Escape => {
                        if creds_sheet().is_some() {
                            creds_sheet.set(None);
                        } else if query().is_some() {
                            query.set(None);
                            kept_shut.write().clear();
                        } else if pending_unlink().is_some() {
                            pending_unlink.set(None);
                        } else if feedback().is_some() {
                            feedback.set(None);
                        } else if paste().is_some() {
                            paste.set(None);
                        } else {
                            show_help.set(false);
                            selected.write().clear();
                        }
                    }
                    _ => {}
                }
            },

        svg {
            class: "canvas",
            onmousemove: move |e| {
                let p = e.client_coordinates();
                pointer.set((p.x, p.y));
                let Some(current) = drag() else { return };
                match current {
                    Drag::Pan { x, y } => {
                        let mut v = view();
                        v.pan_x += p.x - x;
                        v.pan_y += p.y - y;
                        view.set(v);
                        drag.set(Some(Drag::Pan { x: p.x, y: p.y }));
                    }
                    Drag::Node { id, x, y, moved } => {
                        let v = view();
                        let (dx, dy) = (p.x - x, p.y - y);
                        let now_moved = moved || dx.abs() + dy.abs() > DRAG_THRESHOLD;

                        if now_moved && !moved {
                            // The drag has begun in earnest. Snapshot here, at
                            // the single point every drag passes through, so one
                            // undo reverses whatever it turns into — a move, a
                            // re-parent, a detach, or a new dependency.
                            remember(history, capture(graph, offsets));
                        }

                        {
                            // Divide by zoom so a drag tracks the cursor rather
                            // than outrunning it when zoomed out.
                            let mut o = offsets.write();
                            let entry = o.entry(id).or_insert((0.0, 0.0));
                            entry.0 += dx / v.zoom;
                            entry.1 += dy / v.zoom;
                        }

                        let moved = now_moved;
                        drag.set(Some(Drag::Node {
                            id,
                            x: p.x,
                            y: p.y,
                            moved,
                        }));

                        if moved {
                            let world = to_world(v, p.x, p.y);
                            let was_inside = drop_target();
                            let now_inside = drop_target_at(
                                &graph.read(),
                                &laid_out(),
                                &offsets.read(),
                                id,
                                world,
                            );

                            if was_inside != now_inside && gesture() == EdgeGesture::HoverOut {
                                // Leaving a box arms it as a blocker...
                                if let Some(left) = was_inside
                                    && arms_blocker(&graph.read(), id, left)
                                {
                                    armed.set(Some(left));
                                }
                                // ...and entering one disarms, because releasing
                                // inside means "make me a subtask" instead.
                                if now_inside.is_some() {
                                    armed.set(None);
                                }
                            }
                            drop_target.set(now_inside);
                        }
                    }
                    Drag::Marquee { start, .. } => {
                        drag.set(Some(Drag::Marquee {
                            start,
                            current: to_world(view(), p.x, p.y),
                        }));
                    }
                    // Nothing to accumulate: the rubber band is drawn from the
                    // live pointer position each frame.
                    Drag::Edge { .. } => {}
                }
            },
            onmouseup: move |_| {
                let finished = drag();
                let target = drop_target();
                let blocker = armed();
                drag.set(None);
                drop_target.set(None);
                armed.set(None);

                match finished {
                    // Released a rubber band pulled from a port.
                    Some(Drag::Edge { from, outgoing }) => {
                        let (px, py) = pointer();
                        let world = to_world(view(), px, py);
                        let landed = box_at(
                            &graph.read(),
                            &laid_out(),
                            &offsets.read(),
                            world,
                            |candidate| candidate == from,
                        );
                        if let Some(other) = landed {
                            let (blocks, blocked) =
                                if outgoing { (from, other) } else { (other, from) };
                            let before = capture(graph, offsets);
                            // A refusal here is the model rejecting a cycle or a
                            // duplicate. Nothing changed, so nothing to record —
                            // an undo entry that restores identical state just
                            // makes Ctrl+Z look broken.
                            if graph.write().link(blocks, blocked, EdgeKind::Blocks).is_ok() {
                                remember(history, before);
                            }
                        }
                    }

                    // A click on an already-selected box used to focus into it,
                    // after a grace period spent waiting to see whether a second
                    // click was coming. That is gone: the wait made a plain click
                    // feel unresponsive, and sharing one gesture with
                    // double-click-to-collapse left neither predictable. `>` does
                    // it now, with no timer to lose a race with — so a click that
                    // never moved simply selects, and falls through here.

                    // Only a real drag restructures anything. `moved: true` is
                    // what stops a plain click from detaching a task.
                    Some(Drag::Node { id, moved: true, .. }) => {
                        // Containment a tracker asserts is not ours to rearrange.
                        // Only the move is refused — the box still sits where it
                        // was dragged until layout reclaims it.
                        if let Some(owner) = locked_parent(&graph.read(), &locked.read(), id) {
                            let name = graph
                                .read()
                                .task(owner)
                                .map(|t| t.title.clone())
                                .unwrap_or_default();
                            offsets.write().remove(&id);
                            import_note.set(Note::problem(format!(
                                "Azure DevOps puts this inside \"{name}\" — change it there"
                            )));
                            return;
                        }

                        let old_parent = graph.read().parent(id);

                        // Shuffled around inside its own parent: a reposition,
                        // not a restructure. Keep the offset so it stays put.
                        if target.is_some() && target == old_parent {
                            return;
                        }

                        // A dependency this release invented, which the flip pass
                        // below then has to leave alone. One gesture means one
                        // thing: coming out of a box already settles the
                        // direction, and letting the same drag's landing spot
                        // reverse it would put the outcome down to a few pixels
                        // nobody was aiming at — reinstating exactly the "blocked
                        // by its former parent" this is meant to avoid. A later
                        // drag past the former parent still flips it.
                        let mut just_linked: Option<(TaskId, TaskId)> = None;

                        if let Some(new_parent) = target {
                            let mut g = graph.write();
                            if let Some(previous) = old_parent {
                                let _ = g.unlink(id, previous, EdgeKind::SubtaskOf);
                            }

                            // Dropping a dependent into the very thing it waits
                            // on *converts* the relationship. The dependency has
                            // to go first: `A blocks B` plus `B subtask of A` is
                            // a two-edge loop, and the model would refuse the
                            // move outright. The other direction is merely
                            // redundant — containment already implies a parent
                            // is unfinished while its children are.
                            let was_blocking = g.are_linked(new_parent, id, EdgeKind::Blocks);
                            let was_blocked = g.are_linked(id, new_parent, EdgeKind::Blocks);
                            if was_blocking {
                                let _ = g.unlink(new_parent, id, EdgeKind::Blocks);
                            }
                            if was_blocked {
                                let _ = g.unlink(id, new_parent, EdgeKind::Blocks);
                            }

                            if g.link(id, new_parent, EdgeKind::SubtaskOf).is_err() {
                                // Refused for some other reason — a longer cycle.
                                // Restore everything, rather than leaving the task
                                // stripped of edges by a move that did not happen.
                                if was_blocking {
                                    let _ = g.link(new_parent, id, EdgeKind::Blocks);
                                }
                                if was_blocked {
                                    let _ = g.link(id, new_parent, EdgeKind::Blocks);
                                }
                                if let Some(previous) = old_parent {
                                    let _ = g.link(id, previous, EdgeKind::SubtaskOf);
                                }
                            }
                        } else if let Some(blocks) = blocker {
                            // Hovered over a box and pulled back out. This is a
                            // link, not a move, so containment is left alone.
                            let _ = graph.write().link(blocks, id, EdgeKind::Blocks);
                        } else if let Some(previous) = old_parent {
                            // Pulled clear of its parent. Dropping a dependent
                            // *into* its blocker turns the dependency into
                            // containment, so pulling one back out has to turn
                            // containment into a dependency — otherwise the
                            // round trip loses the relationship in one direction
                            // and the two gestures are not inverses.
                            //
                            // The task becomes the blocker, not the blocked: it
                            // was a piece of the larger work it fed into, so
                            // taking it out leaves that work waiting on it. The
                            // other direction would strand the task behind an
                            // unfinished parent it had just been lifted out of,
                            // which is the opposite of what moving it out is for.
                            let landing = landing_outside(focus().last().copied(), previous);
                            match landing {
                                // Already a direct child of the frame, so there
                                // is no box left to come out of. Containment
                                // stands; whether the new position means the
                                // dependencies now point the wrong way is
                                // settled below, exactly as for a top-level box.
                                Landing::Unmoved => {}
                                Landing::TopLevel | Landing::Frame(_) => {
                                    let mut g = graph.write();
                                    if g.unlink(id, previous, EdgeKind::SubtaskOf).is_ok() {
                                        if let Landing::Frame(frame) = landing {
                                            // Cannot be refused: the frame was
                                            // already an ancestor of this task,
                                            // so nesting it one step nearer
                                            // closes no loop and crosses no
                                            // dependency that invariant 4 was
                                            // not already keeping out.
                                            let _ =
                                                g.link(id, frame, EdgeKind::SubtaskOf);
                                        }
                                        // Also cannot be refused: this edge runs
                                        // the same way round the graph as the
                                        // containment edge just removed, so it
                                        // closes no loop that one did not, and
                                        // invariant 4 kept the pair free of any
                                        // dependency while one was the other's
                                        // parent — so there is nothing to
                                        // duplicate either.
                                        let _ = g.link(id, previous, EdgeKind::Blocks);
                                        just_linked = Some((id, previous));
                                    }
                                }
                            }
                        }

                        // Dragging a task past something it is linked to means
                        // the dependency now points the wrong way round.
                        let flips = crossed_dependencies(
                            &graph.read(),
                            &laid_out(),
                            &offsets.read(),
                            flow() == Flow::TopToBottom,
                            id,
                        );
                        let flips: Vec<_> = flips
                            .into_iter()
                            .filter(|(a, b)| {
                                !is_locked(&locked.read(), *a, *b, EdgeKind::Blocks)
                                    && just_linked != Some((*a, *b))
                            })
                            .collect();
                        if !flips.is_empty() {
                            let mut reversed = 0usize;
                            {
                                let mut g = graph.write();
                                for (blocker, blocked) in &flips {
                                    if g.unlink(*blocker, *blocked, EdgeKind::Blocks).is_ok() {
                                        // Can fail: the reverse may close a loop
                                        // through some longer path. Put it back
                                        // rather than drop the dependency.
                                        if g.link(*blocked, *blocker, EdgeKind::Blocks).is_ok() {
                                            reversed += 1;
                                        } else {
                                            let _ =
                                                g.link(*blocker, *blocked, EdgeKind::Blocks);
                                        }
                                    }
                                }
                            }
                            if reversed > 0 {
                                import_note.set(Note::ok(format!(
                                    "reversed {reversed} dependenc{}",
                                    if reversed == 1 { "y" } else { "ies" }
                                )));
                            }
                        }

                        // Layout owns the position again, so a leftover manual
                        // offset would double-count against it.
                        offsets.write().remove(&id);
                    }

                    Some(Drag::Marquee { start, current }) => {
                        let swept = Rect::between(start, current);
                        let g = graph.read();
                        let l = laid_out();
                        let o = offsets.read();
                        // Intersection, not containment: a box the rubber band
                        // merely clips should still be caught.
                        let caught: HashSet<TaskId> = l
                            .nodes
                            .iter()
                            .filter(|n| {
                                screen_rect(&g, &l, &o, n.id)
                                    .is_some_and(|r| r.intersects(&swept))
                            })
                            .map(|n| n.id)
                            .collect();
                        drop(g);
                        drop(o);
                        selected.set(caught);
                    }

                    _ => {}
                }
            },
            onmouseleave: move |_| {
                drag.set(None);
                drop_target.set(None);
                armed.set(None);
            },
            oncontextmenu: move |e: Event<MouseData>| {
                // Suppress the webview menu; this is the "go up" gesture.
                e.prevent_default();
                focus.write().pop();
                fit_to_view(root_el, laid_out().bounds, view);
            },
            onwheel: move |e| {
                let dy = e.delta().strip_units().y;
                let mut v = view();
                let factor = if dy > 0.0 { 0.92 } else { 1.08 };
                let new_zoom = (v.zoom * factor).clamp(0.2, 3.0);
                // Anchor the zoom on the pointer: keep whatever world point is
                // under the cursor fixed, otherwise zooming feels like it drifts.
                let (px, py) = pointer();
                let wx = (px - v.pan_x) / v.zoom;
                let wy = (py - v.pan_y) / v.zoom;
                v.pan_x = px - wx * new_zoom;
                v.pan_y = py - wy * new_zoom;
                v.zoom = new_zoom;
                view.set(v);
            },

            defs {
                marker {
                    id: "arrow",
                    "viewBox": "0 0 10 10",
                    "refX": "10",
                    "refY": "5",
                    "markerWidth": "5",
                    "markerHeight": "5",
                    "orient": "auto-start-reverse",
                    path { d: "M 0 0 L 10 5 L 0 10 z", fill: "#7c8598" }
                }
                marker {
                    id: "arrow-pending",
                    "viewBox": "0 0 10 10",
                    "refX": "10",
                    "refY": "5",
                    "markerWidth": "5",
                    "markerHeight": "5",
                    "orient": "auto-start-reverse",
                    path { d: "M 0 0 L 10 5 L 0 10 z", fill: "#fbbf24" }
                }
            }

            // Background: starts a pan, and a plain click clears the selection.
            rect {
                x: "0", y: "0", width: "100%", height: "100%",
                fill: "transparent",
                onmousedown: move |e: Event<MouseData>| {
                    let p = e.client_coordinates();
                    if e.modifiers().shift() {
                        let start = to_world(view(), p.x, p.y);
                        drag.set(Some(Drag::Marquee { start, current: start }));
                    } else {
                        drag.set(Some(Drag::Pan { x: p.x, y: p.y }));
                        selected.write().clear();
                    }
                }
            }

            g {
                transform: "translate({view().pan_x} {view().pan_y}) scale({view().zoom})",

                for edge in laid_out().edges.iter() {
                    EdgeArrow {
                        key: "{edge.from:?}-{edge.to:?}",
                        edge: edge.clone(),
                        ondelete: move |sources: Vec<(TaskId, TaskId)>| {
                            if sources
                                .iter()
                                .any(|(a, b)| is_locked(&locked.read(), *a, *b, EdgeKind::Blocks))
                            {
                                import_note.set(Note::problem(
                                    "that dependency comes from Azure DevOps — change it there",
                                ));
                                return;
                            }
                            // One arrow, one dependency: just do it, undo covers
                            // a misclick. Several means a collapsed box is
                            // hiding what would go, so ask.
                            if sources.len() > 1 {
                                pending_unlink.set(Some(sources));
                                return;
                            }
                            let before = capture(graph, offsets);
                            let mut removed = false;
                            {
                                let mut g = graph.write();
                                for (blocker, blocked) in &sources {
                                    removed |= g
                                        .unlink(*blocker, *blocked, EdgeKind::Blocks)
                                        .is_ok();
                                }
                            }
                            if removed {
                                remember(history, before);
                            }
                        },
                        onreverse: move |(blocker, blocked): (TaskId, TaskId)| {
                            if is_locked(&locked.read(), blocker, blocked, EdgeKind::Blocks) {
                                import_note.set(Note::problem(
                                    "that dependency comes from Azure DevOps — change it there",
                                ));
                                return;
                            }
                            let before = capture(graph, offsets);
                            let turned = {
                                let mut g = graph.write();
                                g.unlink(blocker, blocked, EdgeKind::Blocks).is_ok()
                                    && match g.link(blocked, blocker, EdgeKind::Blocks) {
                                        Ok(()) => true,
                                        // The other direction closes a loop
                                        // through some longer path. Put the
                                        // original back rather than leave the
                                        // dependency deleted by a button that
                                        // does not delete.
                                        Err(_) => {
                                            let _ = g.link(
                                                blocker, blocked, EdgeKind::Blocks,
                                            );
                                            false
                                        }
                                    }
                            };
                            if turned {
                                remember(history, before);
                            } else {
                                import_note.set(Note::problem(
                                    "that dependency cannot be turned around — \
                                     the other way closes a loop",
                                ));
                            }
                        },
                        oninsert: move |(blocker, blocked): (TaskId, TaskId)| {
                            let g = graph.read();
                            let name = |id: TaskId| {
                                g.task(id).map(|t| t.title.clone()).unwrap_or_default()
                            };
                            let pair = (name(blocker), name(blocked));
                            drop(g);
                            inserting.set(Some(Insertion {
                                blocker,
                                blocked,
                                names: pair,
                                draft: String::new(),
                            }));
                        },
                        from_offset: accumulated_offset(&graph.read(), &offsets.read(), edge.from),
                        to_offset: accumulated_offset(&graph.read(), &offsets.read(), edge.to),
                        owned_by_tracker: edge.sources.iter().any(|(a, b)| {
                            is_locked(&locked.read(), *a, *b, EdgeKind::Blocks)
                        }),
                    }
                }

                // `nodes` arrives parents-first, so containers are painted before
                // the children that sit on top of them.
                for node in laid_out().nodes.iter() {
                    NodeBox {
                        key: "{node.id:?}",
                        node: node.clone(),
                        title: title_of(&graph.read(), node.id),
                        state: state_of(
                            &graph.read(),
                            node.id,
                            push_failures.read().contains_key(&node.id),
                        ),
                        status: graph.read().task(node.id).map(|t| t.status).unwrap_or_default(),
                        oncomplete: move |id: TaskId| {
                            if let Some(closed) =
                                request_completion(graph, offsets, history, pending, vec![id])
                            {
                                advance_after_completing(
                                    graph, selected, root_el, laid_out, view, import_note, &closed,
                                );
                            }
                        },
                        child_count: graph.read().children(node.id).len(),
                        offset: accumulated_offset(&graph.read(), &offsets.read(), node.id),
                        selected: selected.read().contains(&node.id),
                        is_drop_target: drop_target() == Some(node.id),
                        is_armed: armed() == Some(node.id),
                        show_ports: gesture() == EdgeGesture::Ports && drag().is_none(),
                        vertical: flow() == Flow::TopToBottom,
                        onport: move |(id, outgoing): (TaskId, bool)| {
                            drag.set(Some(Drag::Edge { from: id, outgoing }));
                        },
                        onpick: move |(id, additive): (TaskId, bool)| {
                            editing.set(None);
                            let mut s = selected.write();
                            if !additive { s.clear(); }
                            if !s.insert(id) { s.remove(&id); }
                        },
                        ongrab: move |(id, x, y): (TaskId, f64, f64)| {
                            drag.set(Some(Drag::Node { id, x, y, moved: false }));
                        },
                        // One box, through the same call the key uses, so a
                        // double-click and `space` cannot mean different things.
                        ontoggle: move |id: TaskId| {
                            let shut = collapse_target(&laid_out(), &[id]);
                            set_collapsed(collapsed, kept_shut, &[id], shut);
                        },
                    }
                }

                if let Some(Drag::Marquee { start, current }) = drag() {
                    {
                        let swept = Rect::between(start, current);
                        rsx! {
                            rect {
                                x: "{swept.x}", y: "{swept.y}",
                                width: "{swept.w}", height: "{swept.h}",
                                fill: "rgba(96,165,250,0.10)",
                                stroke: "#60a5fa",
                                "stroke-width": "1",
                                "stroke-dasharray": "4 3",
                                "pointer-events": "none",
                            }
                        }
                    }
                }

                // Drawn last so it sits above the boxes it connects.
                if let Some((from, to)) = pending_link {
                    line {
                        x1: "{from.x}", y1: "{from.y}",
                        x2: "{to.x}", y2: "{to.y}",
                        stroke: "#fbbf24",
                        "stroke-width": "2",
                        "stroke-dasharray": "6 4",
                        "marker-end": "url(#arrow-pending)",
                        "pointer-events": "none",
                    }
                }
            }
        }

        Hud {
            stats: stats(),
            zoom: view().zoom,
            selected: selected.read().len(),
            gesture: gesture(),
            flow: flow(),
            only_actionable: only_actionable(),
            hiding_completed: !show_completed(),
            searching: query().filter(|t| !t.trim().is_empty()).map(|t| {
                graph.read().tasks().filter(|task| crate::search::matches(&t, &task.title)).count()
            }),
            undo_depth: history.read().len(),
            draft: draft(),
            // Only while adding a task: naming a group has nothing to do with
            // the tasks that already exist.
            suggestions: if capture_mode() == CaptureMode::Task {
                suggestions_for(
                    &graph.read(),
                    &draft(),
                    new_role(),
                    &selected.read().iter().copied().collect::<Vec<_>>(),
                )
            } else {
                Vec::new()
            },
            picked: picked(),
            onnavigate: move |delta: i32| {
                let rows = if capture_mode() == CaptureMode::Task {
                    suggestions_for(
                        &graph.read(),
                        &draft(),
                        new_role(),
                        &selected.read().iter().copied().collect::<Vec<_>>(),
                    )
                    .len()
                } else {
                    0
                };
                // Clamped rather than wrapped: arrowing off the end should stop,
                // not silently jump back to "create a new one" — which is the
                // one row where ⏎ has an irreversible-ish effect.
                let last = rows as i32;
                let next = (picked() as i32 + delta).clamp(0, last);
                picked.set(next as usize);
            },
            // A click moves the highlight and then commits, through the same
            // path ⏎ takes, so the mouse and the keyboard cannot drift apart.
            onpick: move |nth: usize| picked.set(nth),
            oncycle: move |_| gesture.set(gesture().toggled()),
            role: new_role(),
            onrole: move |_| new_role.set(new_role().toggled()),
            onzoom: move |target: f64| zoom_about_centre(root_el, view, target),
            onflow: move |_| {
                flow.set(flow().toggled());
                offsets.write().clear();
            },
            onfit: move |_| fit_to_view(root_el, laid_out().bounds, view),
            onhandback: move |_| focus_element(root_el),
            ondraft: move |text: String| {
                draft.set(text);
                // The list is different now, so a highlight into it means
                // nothing. Landing back on "create what I typed" also keeps ⏎
                // predictable: it does what it has always done unless you have
                // just pressed an arrow.
                picked.set(0);
            },
            mode: capture_mode(),
            can_group: !selected.read().is_empty(),
            ongroup: move |_| {
                capture_mode.set(CaptureMode::Group);
                draft.set(String::new());
                focus_element(capture_el);
            },
            oncancel: move |_| {
                // Abandoning a group name discards it; a half-typed task name is
                // kept, since Escape here means "stop typing", not "throw away".
                if capture_mode() == CaptureMode::Group {
                    capture_mode.set(CaptureMode::Task);
                    draft.set(String::new());
                }
                focus_element(root_el);
            },
            onmount: move |el: std::rc::Rc<MountedData>| capture_el.set(Some(el)),
            oncommit: move |_| {
                let title = draft().trim().to_string();
                if title.is_empty() {
                    return;
                }

                // A highlight in the picker means "this one, not a new one".
                // Rebuilt from the live graph rather than trusting the render
                // the arrow key moved through.
                if let Some(nth) = picked().checked_sub(1) {
                    let chosen: Vec<TaskId> = selected.read().iter().copied().collect();
                    let rows = suggestions_for(&graph.read(), &draft(), new_role(), &chosen);
                    picked.set(0);

                    let Some(row) = rows.get(nth) else {
                        // The list shrank under the cursor. Do nothing rather
                        // than fall through and create a task the keystroke was
                        // not asking for.
                        return;
                    };
                    if let Some(why) = &row.refusal {
                        import_note.set(Note::problem(why.clone()));
                        return;
                    }

                    match link_existing(
                        graph,
                        offsets,
                        history,
                        selected,
                        import_note,
                        row.id,
                        new_role(),
                    ) {
                        Some(id) => {
                            draft.set(String::new());
                            reveal(root_el, laid_out, graph, view, import_note, id);
                        }
                        // Nothing was selected, so there was no link to make.
                        // Going to look at the task is the useful answer, and
                        // the draft is spent either way — the interaction ended
                        // in "it already exists" rather than in a new task.
                        None => {
                            draft.set(String::new());
                            selected.write().clear();
                            selected.write().insert(row.id);
                            import_note.set(Note::ok(format!(
                                "“{}” already exists — went to it",
                                row.title
                            )));
                            reveal(root_el, laid_out, graph, view, import_note, row.id);
                        }
                    }
                    return;
                }

                // A ⏎ that arrives here while the duplicate question is open
                // means focus never left the field, so the root handler that
                // normally answers it never saw the key. Answer it here instead
                // rather than asking the same question a second time.
                //
                // Only when the text still matches what is being asked about: if
                // it was edited behind the dialog, the question is stale and the
                // new text deserves a fresh look.
                if let Some(open) = duplicate() {
                    if open.title == title {
                        if let Some(id) = confirm_duplicate_link(
                            graph,
                            offsets,
                            history,
                            selected,
                            duplicate,
                            draft,
                            import_note,
                            new_role(),
                        ) {
                            reveal(root_el, laid_out, graph, view, import_note, id);
                        }
                        return;
                    }
                    duplicate.set(None);
                }

                let before = capture(graph, offsets);

                let focus_on = match capture_mode() {
                    CaptureMode::Task => {
                        // Read before inserting, since the new task takes over
                        // the selection afterwards.
                        let chosen: Vec<TaskId> = selected.read().iter().copied().collect();
                        let frame = focus().last().copied();

                        // A title you already have is usually a reference to
                        // that task rather than a request for a second one with
                        // the same name — so ask before assuming either. The
                        // draft survives, because every answer except "create
                        // another" needs it back.
                        let existing = same_title(&graph.read(), &title);
                        if !existing.is_empty() {
                            duplicate.set(Some(DuplicateTitle {
                                title,
                                matches: existing,
                                chosen: 0,
                            }));
                            // The field would otherwise keep focus and swallow
                            // the ⏎ that answers the question.
                            focus_element(root_el);
                            return;
                        }

                        // Refusing keeps the draft and the sheet, so the
                        // selection can be narrowed and ⏎ pressed again.
                        let created =
                            create_attached(&mut graph.write(), title, new_role(), &chosen, frame);
                        match created {
                            Ok(id) => selection_after_creating(new_role(), &chosen, frame, id),
                            Err(why) => {
                                import_note.set(Note::problem(why));
                                return;
                            }
                        }
                    }
                    CaptureMode::Group => {
                        let roots = selection_roots(&graph.read(), &selected.read());
                        if roots.is_empty() {
                            capture_mode.set(CaptureMode::Task);
                            return;
                        }

                        // Inherit the earliest member's ordinal so the new box
                        // sorts where the group already sits, rather than
                        // jumping to the end of the layout's insertion order.
                        let ordinal = roots
                            .iter()
                            .filter_map(|id| graph.read().task(*id).map(|t| t.created_at))
                            .min()
                            .unwrap_or(0);
                        let inherited = common_parent(&graph.read(), &roots);

                        let parent = Task::new(title).with_created_at(ordinal);
                        let parent_id = parent.id;
                        {
                            let mut g = graph.write();
                            g.insert_task(parent);
                            for id in &roots {
                                if let Some(old) = g.parent(*id) {
                                    let _ = g.unlink(*id, old, EdgeKind::SubtaskOf);
                                }
                                // The new parent has no other edges, so this can
                                // never close a cycle.
                                let _ = g.link(*id, parent_id, EdgeKind::SubtaskOf);
                            }
                            // A group carved out of a single container stays
                            // inside it instead of escaping to the top level.
                            if let Some(outer) = inherited {
                                let _ = g.link(parent_id, outer, EdgeKind::SubtaskOf);
                            }
                        }
                        capture_mode.set(CaptureMode::Task);
                        parent_id
                    }
                };

                remember(history, before);
                draft.set(String::new());
                {
                    let mut s = selected.write();
                    s.clear();
                    s.insert(focus_on);
                }
                // Selecting it is not enough on its own — a highlighted box off
                // the edge of the window still looks like nothing happened.
                reveal(root_el, laid_out, graph, view, import_note, focus_on);
            },
            onundo: move |_| undo(history, graph, offsets, selected),
            onhelp: move |_| show_help.set(!show_help()),
            onactionable: move |_| only_actionable.set(!only_actionable()),
            oncompleted: move |_| show_completed.set(!show_completed()),
            onsearch: move |_| {
                if query().is_some() {
                    query.set(None);
                    kept_shut.write().clear();
                } else {
                    query.set(Some(String::new()));
                    focus_element(search_el);
                }
            },
            onmode: move |_| focus_mode.start(&graph.read(), focus().last().copied()),
        }

        if let Some(request) = pending() {
            {
                let g = graph.read();
                let describe =
                    |id: &TaskId| g.task(*id).map(|t| t.title.clone()).unwrap_or_default();

                let subtasks: Vec<String> = request.cascading.iter().map(describe).collect();
                let rows: Vec<(String, Vec<String>)> = request
                    .blocked
                    .iter()
                    .map(|(id, blockers)| (describe(id), blockers.iter().map(describe).collect()))
                    .collect();
                let dropping: usize = request.blocked.iter().map(|(_, b)| b.len()).sum();
                drop(g);

                let title = match (subtasks.is_empty(), rows.is_empty()) {
                    (false, true) => "Complete subtasks too?",
                    (true, false) => "Complete blocked work?",
                    _ => "Complete anyway?",
                };

                rsx! {
                    ConfirmCompletion {
                        title: title.to_string(),
                        subtasks,
                        rows,
                        dropping,
                        onconfirm: move |_| {
                            if let Some(confirmed) = pending() {
                                confirm_completion(graph, offsets, history, &confirmed);
                                // After the dialog, not before: the answer is
                                // what decided which tasks closed, and dropped
                                // dependencies can unlock things too.
                                advance_after_completing(
                                    graph,
                                    selected,
                                    root_el,
                                    laid_out,
                                    view,
                                    import_note,
                                    &confirmed.closing,
                                );
                            }
                            let mut p = pending;
                            p.set(None);
                        },
                        oncancel: move |_| {
                            let mut p = pending;
                            p.set(None);
                        },
                    }
                }
            }
        }

        if let Some(dupe) = duplicate() {
            {
                let existing = dupe.chosen();
                let chosen_role = new_role();
                let selection: Vec<TaskId> = selected.read().iter().copied().collect();

                let g = graph.read();
                let offer = offer_for(&g, existing, chosen_role, &selection);
                // Trying it on a clone here is what lets the dialog refuse
                // before you press the button rather than after.
                let refusal = with_links(&g, &offer.edges(existing)).err();
                let rows: Vec<DuplicateRow> = dupe
                    .matches
                    .iter()
                    .enumerate()
                    .map(|(n, id)| DuplicateRow {
                        where_it_lives: where_it_lives(&g, *id),
                        status: match g.task(*id).map(|t| t.status) {
                            Some(Status::Done) => Some("done".into()),
                            Some(Status::Dropped) => Some("dropped".into()),
                            _ => None,
                        },
                        chosen: n == dupe.chosen,
                    })
                    .collect();
                let instead = match &offer {
                    Offer::NestingUnavailable { why, .. } => Some(why.clone()),
                    _ => None,
                };
                let verb = offer.verb(&dupe.title);
                drop(g);

                rsx! {
                    ConfirmDuplicate {
                        title: dupe.title.clone(),
                        rows,
                        verb,
                        instead,
                        refusal,
                        onchoose: move |n: usize| {
                            if let Some(mut d) = duplicate() {
                                d.chosen = n;
                                duplicate.set(Some(d));
                            }
                        },
                        onlink: move |_| {
                            if let Some(id) = confirm_duplicate_link(
                                graph,
                                offsets,
                                history,
                                selected,
                                duplicate,
                                draft,
                                import_note,
                                new_role(),
                            ) {
                                reveal(root_el, laid_out, graph, view, import_note, id);
                            }
                        },
                        oncreate: move |_| {
                            let Some(d) = duplicate() else { return };
                            let chosen: Vec<TaskId> = selected.read().iter().copied().collect();
                            let frame = focus().last().copied();
                            let before = capture(graph, offsets);
                            let created = create_attached(
                                &mut graph.write(),
                                d.title.clone(),
                                new_role(),
                                &chosen,
                                frame,
                            );
                            match created {
                                Ok(id) => {
                                    remember(history, before);
                                    duplicate.set(None);
                                    draft.set(String::new());
                                    let target =
                                        selection_after_creating(new_role(), &chosen, frame, id);
                                    let mut s = selected.write();
                                    s.clear();
                                    s.insert(target);
                                    drop(s);
                                    reveal(root_el, laid_out, graph, view, import_note, target);
                                }
                                Err(why) => import_note.set(Note::problem(why)),
                            }
                        },
                        onjump: move |_| {
                            let Some(d) = duplicate() else { return };
                            let existing = d.chosen();
                            // Going to look at it abandons the capture: you
                            // came here to add a task and found you already
                            // had it.
                            duplicate.set(None);
                            draft.set(String::new());
                            let mut s = selected.write();
                            s.clear();
                            s.insert(existing);
                            drop(s);
                            reveal(root_el, laid_out, graph, view, import_note, existing);
                        },
                        onedit: move |_| {
                            // The draft is deliberately left alone, so the name
                            // can be adjusted rather than retyped.
                            duplicate.set(None);
                            focus_element(capture_el);
                        },
                    }
                }
            }
        }

        if let Some(text) = paste() {
            ImportSheet {
                text,
                note: import_note().text,
                onedit: move |t: String| paste.set(Some(t)),
                onclose: move |_| paste.set(None),
                onimport: move |_| {
                    let Some(source) = paste() else { return };
                    match absorb_import(graph, offsets, history, &source) {
                        Ok(note) => {
                            paste.set(None);
                            import_note.set(Note::ok(note));
                            fit_to_view(root_el, laid_out().bounds, view);
                        }
                        // The sheet stays open holding the text, so a typo can
                        // be fixed without retyping the whole paste.
                        Err(e) => import_note.set(Note::problem(e)),
                    }
                },
            }
        }

        if !save_error.read().is_empty() {
            // Sits above the transient note: a save failure is not something to
            // dismiss by clicking past it.
            div { class: "toast danger persistent", "{save_error}" }
        }

        if paste().is_none() && !import_note.read().is_empty() {
            {
                let note = import_note();
                rsx! {
                    div {
                        class: if note.problem { "toast danger" } else { "toast" },
                        // Hand the keyboard back. The toast sits outside the
                        // focusable root, so dismissing it drops focus to the
                        // document body — where no canvas shortcut fires, and
                        // the app looks frozen until you click bare canvas. An
                        // error you were told to read must not cost you `q`.
                        onclick: move |_| {
                            import_note.set(Note::clear());
                            focus_element(root_el);
                        },
                        "{note.text}"
                    }
                }
            }
        }

        if let Some((text, kind)) = feedback() {
            FeedbackSheet {
                text,
                kind,
                target: feedback_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "nowhere — no data directory".into()),
                onedit: move |t: String| {
                    let kind = feedback().map(|(_, k)| k).unwrap_or(crate::feedback::Kind::Idea);
                    feedback.set(Some((t, kind)));
                },
                onkind: move |k: crate::feedback::Kind| {
                    let text = feedback().map(|(t, _)| t).unwrap_or_default();
                    feedback.set(Some((text, k)));
                },
                onclose: move |_| feedback.set(None),
                onsend: move |_| {
                    let Some((text, kind)) = feedback() else { return };
                    let Some(path) = feedback_path.as_ref() else {
                        import_note.set(Note::problem("no data directory, so feedback has nowhere to go"));
                        feedback.set(None);
                        return;
                    };
                    import_note.set(match crate::feedback::append(path, kind, &text) {
                        Ok(()) if text.trim().is_empty() => Note::problem("nothing to send"),
                        Ok(()) => Note::ok(format!("{} noted in {}", kind.label(), path.display())),
                        Err(e) => Note::problem(format!("could not write feedback: {e}")),
                    });
                    feedback.set(None);
                },
            }
        }

        if let Some(task) = doing().and_then(|id| details_of(&graph.read(), id, None)) {
            FocusView {
                task,
                ondone: move |_| focus_mode.complete(graph, offsets, history),
                onopen: move |url: String| {
                    import_note.set(match open_in_browser(&url) {
                        Ok(()) => Note::ok("opened in your browser"),
                        Err(why) => Note::problem(why),
                    });
                },
                onleave: move |_| {
                    adding.set(None);
                    doing.set(None);
                },
                onhandback: move |_| focus_element(root_el),
                adding: adding(),
                onadd: move |role: NewTaskRole| adding.set(Some((role, String::new()))),
                onaddedit: move |text: String| {
                    if let Some((role, _)) = adding() {
                        adding.set(Some((role, text)));
                    }
                },
                onaddsave: move |_| {
                    focus_mode.add(graph, offsets, history);
                    // The field is gone once the task exists, and the keyboard
                    // would go with it.
                    if adding().is_none() {
                        focus_element(root_el);
                    }
                },
                onaddcancel: move |_| {
                    adding.set(None);
                    focus_element(root_el);
                },
            }
        }

        if let Some(choice) = choosing() {
            {
                let g = graph.read();
                let rows: Vec<(String, String)> = choice
                    .options
                    .iter()
                    .map(|id| (title_of(&g, *id), where_it_lives(&g, *id)))
                    .collect();
                drop(g);
                rsx! {
                    FocusPicker {
                        rows,
                        chosen: choice.chosen,
                        onpick: move |n: usize| {
                            if let Some(id) = choosing().and_then(|c| c.options.get(n).copied()) {
                                focus_mode.enter(id);
                            }
                            focus_element(root_el);
                        },
                        oncancel: move |_| {
                            choosing.set(None);
                            focus_element(root_el);
                        },
                    }
                }
            }
        }

        if !focus.read().is_empty() {
            {
                let g = graph.read();
                let trail: Vec<(usize, String)> = focus
                    .read()
                    .iter()
                    .enumerate()
                    .map(|(depth, id)| {
                        (depth, g.task(*id).map(|t| t.title.clone()).unwrap_or_default())
                    })
                    .collect();
                drop(g);
                rsx! {
                    div {
                        class: "crumbs",
                        // Same reason as the HUD: these are buttons outside the
                        // focusable root, and walking up a level should not cost
                        // you the keyboard.
                        onclick: move |_| focus_element(root_el),
                        button {
                            class: "crumb crumb-all",
                            onclick: move |_| {
                                focus.write().clear();
                                fit_to_view(root_el, laid_out().bounds, view);
                            },
                            "all tasks"
                        }
                        for (depth, title) in trail {
                            span { class: "crumb-sep", "›" }
                            button {
                                class: "crumb",
                                // Clicking a crumb drops back to that level.
                                onclick: move |_| {
                                    focus.write().truncate(depth + 1);
                                    fit_to_view(root_el, laid_out().bounds, view);
                                },
                                "{title}"
                            }
                        }
                        span { class: "crumb-hint", "new tasks land here · ] in, [ out, ⇥ to cycle" }
                    }
                }
            }
        }

        if let Some(text) = query() {
            div { class: "search-bar",
                span { class: "search-icon", "⌕" }
                if crate::search::parse(&text).0 == crate::search::Mode::Exact {
                    span { class: "search-mode", "exact · case-sensitive" }
                }
                input {
                    class: "search-input",
                    r#type: "text",
                    placeholder: "fuzzy find — dsch finds \"design schema\", !Term for exact",
                    value: "{text}",
                    onmounted: move |e| search_el.set(Some(e.data())),
                    oninput: move |e| query.set(Some(e.value())),
                    onkeydown: move |e: Event<KeyboardData>| {
                        // Typing must not reach the canvas shortcuts.
                        e.stop_propagation();
                        match e.key() {
                            // Leave the filter in place and hand the keyboard
                            // back, so results can be acted on.
                            Key::Enter => {
                                e.prevent_default();
                                focus_element(root_el);
                            }
                            Key::Escape => {
                                e.prevent_default();
                                query.set(None);
                                kept_shut.write().clear();
                                focus_element(root_el);
                            }
                            _ => {}
                        }
                    },
                }
                button {
                    class: "search-clear",
                    onclick: move |_| {
                        query.set(None);
                        kept_shut.write().clear();
                        focus_element(root_el);
                    },
                    "✕"
                }
            }
        }

        if let Some((slots, editing, draft)) = creds_sheet() {
            CredentialsSheet {
                slots,
                editing,
                draft,
                onselect: move |index: usize| {
                    if let Some((slots, _, _)) = creds_sheet() {
                        creds_sheet.set(Some((slots, index, String::new())));
                    }
                },
                onedit: move |text: String| {
                    if let Some((slots, index, _)) = creds_sheet() {
                        creds_sheet.set(Some((slots, index, text)));
                    }
                },
                onsave: move |_| {
                    let Some((slots, index, draft)) = creds_sheet() else { return };
                    let Some(slot) = slots.get(index) else { return };
                    match crate::integrations::set_credential(&slot.account, &draft) {
                        Ok(()) => {
                            import_note.set(Note::ok(if draft.trim().is_empty() {
                                format!("cleared the saved token for {}", slot.label)
                            } else {
                                format!("saved a token for {}", slot.label)
                            }));
                            // Closing *is* the confirmation. A pane that stays
                            // put with the field wiped reads as "that did not
                            // work", which is the opposite of what happened.
                            creds_sheet.set(None);
                            focus_element(root_el);
                        }
                        Err(e) => {
                            import_note.set(Note::problem(format!("could not save: {e}")));
                            // Keep the pane *and* the text: something needs
                            // fixing, and asking someone to re-paste a token
                            // they just pasted is a poor way to say so.
                            creds_sheet.set(Some((slots, index, draft)));
                        }
                    }
                },
                onclose: move |_| {
                    creds_sheet.set(None);
                    focus_element(root_el);
                },
            }
        }

        if let Some(prompt) = delete_prompt() {
            ConfirmDelete {
                prompt: prompt.clone(),
                onadvance: move |_| {
                    // Mouse users get the same gates as the keyboard.
                    let Some(mut prompt) = delete_prompt() else { return };
                    prompt.gates_passed += 1;
                    if !prompt.ready() {
                        delete_prompt.set(Some(prompt));
                        return;
                    }
                    let before = capture(graph, offsets);
                    {
                        let mut g = graph.write();
                        for id in &prompt.doomed {
                            g.remove_task(*id);
                        }
                    }
                    offsets.write().retain(|id, _| !prompt.doomed.contains(id));
                    collapsed.write().retain(|id| !prompt.doomed.contains(id));
                    remember(history, before);
                    selected.write().clear();
                    delete_prompt.set(None);
                },
                oncancel: move |_| delete_prompt.set(None),
            }
        }

        if let Some(open) = inserting() {
            InsertBetween {
                blocker: open.names.0.clone(),
                blocked: open.names.1.clone(),
                draft: open.draft.clone(),
                onmount: move |el| insert_el.set(Some(el)),
                onedit: move |text: String| {
                    if let Some(mut open) = inserting() {
                        open.draft = text;
                        inserting.set(Some(open));
                    }
                },
                onconfirm: move |_| {
                    let Some(open) = inserting() else { return };
                    let title = open.draft.trim().to_string();
                    if title.is_empty() {
                        import_note.set(Note::problem("a task needs a title"));
                        return;
                    }
                    let before = capture(graph, offsets);
                    // Resolved before the arms so the read guard is gone by the
                    // time the success arm replaces the graph.
                    let attempt =
                        insert_between(&graph.read(), open.blocker, open.blocked, &title);
                    match attempt {
                        Ok((next, id)) => {
                            graph.set(next);
                            remember(history, before);
                            inserting.set(None);
                            selected.write().clear();
                            selected.write().insert(id);
                            focus_element(root_el);
                            reveal(root_el, laid_out, graph, view, import_note, id);
                        }
                        // Keeps the dialog and the text: the reason is worth
                        // reading, and retyping the title to see it again is not.
                        Err(why) => import_note.set(Note::problem(why)),
                    }
                },
                oncancel: move |_| {
                    inserting.set(None);
                    focus_element(root_el);
                },
            }
        }

        if let Some(sources) = pending_unlink() {
            {
                let g = graph.read();
                let name = |id: &TaskId| {
                    g.task(*id).map(|t| t.title.clone()).unwrap_or_default()
                };
                let pairs: Vec<(String, String)> = sources
                    .iter()
                    .map(|(blocker, blocked)| (name(blocker), name(blocked)))
                    .collect();
                drop(g);
                rsx! {
                    ConfirmUnlink {
                        pairs,
                        onconfirm: move |_| {
                            let Some(sources) = pending_unlink() else { return };
                            let before = capture(graph, offsets);
                            let mut removed = false;
                            {
                                let mut g = graph.write();
                                for (blocker, blocked) in &sources {
                                    removed |= g
                                        .unlink(*blocker, *blocked, EdgeKind::Blocks)
                                        .is_ok();
                                }
                            }
                            if removed {
                                remember(history, before);
                            }
                            pending_unlink.set(None);
                        },
                        oncancel: move |_| pending_unlink.set(None),
                    }
                }
            }
        }

        if show_help() {
            {
                let (one, many) = selection();
                rsx! {
                    DetailsPane {
                        task: one,
                        others: many,
                        // Tied to the task it started on: selecting something
                        // else must not leave a field that renames the wrong
                        // box, whatever route the selection changed by.
                        editing: editing()
                            .filter(|(id, _)| {
                                selected.read().len() == 1 && selected.read().contains(id)
                            })
                            .map(|(_, text)| text),
                        // Same staleness guard as the title, for the same reason.
                        linking: linking()
                            .filter(|(id, _)| {
                                selected.read().len() == 1 && selected.read().contains(id)
                            })
                            .map(|(_, text)| text),
                        onlinkopen: move |_| {
                            let Some(id) = focus_target(&selected.read()) else { return };
                            let stored = graph.read().task(id).and_then(|t| t.url.clone());
                            linking.set(Some((id, stored.unwrap_or_default())));
                            focus_element(link_el);
                        },
                        onlinkmount: move |el| link_el.set(Some(el)),
                        onlinkedit: move |text: String| {
                            if let Some((id, _)) = linking() {
                                linking.set(Some((id, text)));
                            }
                        },
                        onlinksave: move |_| {
                            let Some((id, text)) = linking() else { return };
                            match parse_link(&text) {
                                Ok(url) => {
                                    let before = capture(graph, offsets);
                                    let _ = graph.write().modify(id, |t| t.url = url.clone());
                                    remember(history, before);
                                    linking.set(None);
                                    import_note.set(Note::ok(match url {
                                        Some(_) => "link saved",
                                        None => "link removed",
                                    }));
                                    focus_element(root_el);
                                }
                                // Keep the field and the text: something needs
                                // fixing, and asking for the URL again is a poor
                                // way to say so.
                                Err(why) => import_note.set(Note::problem(why)),
                            }
                        },
                        onlinkcancel: move |_| {
                            linking.set(None);
                            focus_element(root_el);
                        },
                        onmount: move |el| edit_el.set(Some(el)),
                        onedit: move |text: String| {
                            if let Some((id, _)) = editing() {
                                editing.set(Some((id, text)));
                            }
                        },
                        onsave: move |_| {
                            let Some((id, text)) = editing() else { return };
                            let title = text.trim().to_string();
                            // An empty title makes an unfindable box. Keep the
                            // field open rather than silently keeping the old
                            // name, so it is clear nothing was saved.
                            if title.is_empty() {
                                import_note.set(Note::problem("a task needs a title"));
                                return;
                            }
                            let before = capture(graph, offsets);
                            let _ = graph.write().modify(id, |t| t.title = title);
                            remember(history, before);
                            editing.set(None);
                            focus_element(root_el);
                        },
                        oncancel: move |_| {
                            editing.set(None);
                            focus_element(root_el);
                        },
                        onopen: move |_| {
                            let ids: Vec<TaskId> = selected.read().iter().copied().collect();
                            let link = ids
                                .first()
                                .and_then(|id| graph.read().task(*id).and_then(open_target));
                            if let Some(url) = link {
                                import_note.set(match open_in_browser(&url) {
                                    Ok(()) => Note::ok("opened in your browser"),
                                    Err(why) => Note::problem(why),
                                });
                            }
                        },
                    }
                }
            }
            HelpPane { gesture: gesture(), store_label: store_label.clone() }

            // Only when something is actually wrong: an empty box permanently
            // taking up a corner is how a warning stops being read.
            {
                let g = graph.read();
                let groups = unsynced(&g, &push_failures.read());
                drop(g);
                rsx! {
                    if !groups.is_empty() {
                        UnsyncedPane {
                            groups,
                            onopen: move |url: String| {
                                import_note.set(match open_in_browser(&url) {
                                    Ok(()) => Note::ok("opened in your browser"),
                                    Err(why) => Note::problem(why),
                                });
                            },
                            onreveal: move |id: TaskId| {
                                selected.write().clear();
                                selected.write().insert(id);
                                reveal(root_el, laid_out, graph, view, import_note, id);
                            },
                        }
                    }
                }
            }
        }

        // Last in the tree, so a sync that lands while something else is open
        // draws over it — matching the key handler, which answers first.
        {
        // Only the rows are copied out, not the parked fetch behind them — and
        // the guard is dropped before rendering, since a toggle writes to the
        // same signal.
        let showing = review.read().as_ref().map(|p| p.groups.clone());
        rsx! {
        if let Some(groups) = showing {
            SyncReviewSheet {
                groups,
                ontoggle: move |(g, r): (usize, usize)| {
                    let mut held = review.write();
                    if let Some(row) = held
                        .as_mut()
                        .and_then(|p| p.groups.get_mut(g))
                        .and_then(|group| group.rows.get_mut(r))
                    {
                        // A toggle rather than a removal: an X hit by accident
                        // would otherwise mean waiting for the next sync.
                        row.excluded = !row.excluded;
                    }
                },
                onaccept: move |_| {
                    accept_review(
                        SyncLanding {
                            graph,
                            offsets,
                            history,
                            locked,
                            config,
                            graph_path,
                            note: import_note,
                            syncing,
                            back: write_results.tx(),
                        },
                        review,
                    );
                    focus_element(root_el);
                },
                oncancel: move |_| {
                    discard_review(review, import_note);
                    focus_element(root_el);
                },
            }
        }
        }
        }
        }
    }
}

/// Boxes a search should force open, so every match is actually on screen.
///
/// Only search does this. The actionable filter deliberately leaves boxes shut —
/// there, a closed box with a count is the useful signal that there is work
/// inside worth opening, whereas a search is a hunt for particular tasks and
/// hiding one behind a lid defeats it.
///
/// Nothing is written back to the user's collapse set: this is subtracted from
/// it at layout time, so clearing the search restores exactly what was shut
/// before without any save-and-restore bookkeeping to get wrong.
fn forced_open(
    graph: &TaskGraph,
    query: Option<&str>,
    kept_shut: &HashSet<TaskId>,
) -> HashSet<TaskId> {
    let Some(text) = query.filter(|t| !t.trim().is_empty()) else {
        return HashSet::new();
    };

    let mut open = HashSet::new();
    for task in graph.tasks() {
        if !crate::search::matches(text, &task.title) {
            continue;
        }
        let mut cursor = graph.parent(task.id);
        while let Some(ancestor) = cursor {
            // An explicit collapse outranks the automatic opening.
            if !kept_shut.contains(&ancestor) && !open.insert(ancestor) {
                break;
            }
            cursor = graph.parent(ancestor);
        }
    }
    open.retain(|id| !kept_shut.contains(id));
    open
}

/// Everything beneath `focused`, not including it.
///
/// The focused task becomes the frame rather than a box on screen — "as though
/// that node is now the root" — so its children sit at the top level and the
/// breadcrumb says where you are.
fn descendants_of(graph: &TaskGraph, focused: TaskId) -> HashSet<TaskId> {
    let mut inside = HashSet::new();
    let mut stack = vec![focused];
    while let Some(id) = stack.pop() {
        for child in graph.children(id) {
            if inside.insert(child) {
                stack.push(child);
            }
        }
    }
    inside
}

/// The focus frame together with everything above it.
///
/// None of these are drawn while focused — the frame is the window, its
/// ancestors are outside it — so a collapse mark on any of them cannot mean
/// anything, and must not be allowed to swallow the subtree.
fn frame_and_ancestors(graph: &TaskGraph, frame: TaskId) -> HashSet<TaskId> {
    let mut chain = HashSet::from([frame]);
    let mut cursor = graph.parent(frame);
    while let Some(ancestor) = cursor {
        if !chain.insert(ancestor) {
            break;
        }
        cursor = graph.parent(ancestor);
    }
    chain
}

/// Drop focus entries whose task no longer exists.
///
/// Deleting or undoing out from under the focus would otherwise leave the view
/// pointing at nothing, which looks exactly like an empty graph.
fn prune_focus(graph: &TaskGraph, path: &[TaskId]) -> Vec<TaskId> {
    let mut kept = Vec::new();
    for id in path {
        if !graph.contains(*id) {
            break;
        }
        kept.push(*id);
    }
    kept
}

/// What a search keeps on screen: the matches, plus enough around them to make
/// sense of the result.
///
/// A bare list of hits is not much use in a graph — you need to see where a task
/// lives and what is standing in its way. So ancestors come along for context,
/// and so do upstream blockers, transitively.
///
/// The blocker walk stops at anything finished. A completed blocker is no longer
/// holding the task up, and neither is whatever was behind it — that path is
/// already clear, so pulling it onto the screen would just be noise.
fn search_keep(graph: &TaskGraph, query: &str) -> HashSet<TaskId> {
    let mut keep: HashSet<TaskId> = HashSet::new();

    let hits: Vec<TaskId> = graph
        .tasks()
        .filter(|t| crate::search::matches(query, &t.title))
        .map(|t| t.id)
        .collect();

    // Unfinished work upstream of a hit, however far back it goes.
    let mut frontier = hits.clone();
    let mut seen: HashSet<TaskId> = hits.iter().copied().collect();
    while let Some(id) = frontier.pop() {
        keep.insert(id);
        for blocker in graph.blockers(id) {
            if !graph.task(blocker).is_some_and(|t| t.is_open()) {
                continue;
            }
            if seen.insert(blocker) {
                frontier.push(blocker);
            }
        }
    }

    // Then the containment path to everything kept, so nothing floats
    // contextless at the top level.
    for id in keep.clone() {
        let mut cursor = graph.parent(id);
        while let Some(ancestor) = cursor {
            if !keep.insert(ancestor) {
                break;
            }
            cursor = graph.parent(ancestor);
        }
    }

    keep
}

/// A pending deletion, waiting on however many confirmations it needs.
#[derive(Clone, PartialEq)]
struct DeletePrompt {
    /// Everything that would go: the chosen tasks and all their descendants.
    doomed: Vec<TaskId>,
    names: Vec<String>,
    /// How many of those are unfinished. Non-zero earns an extra confirmation.
    unfinished: usize,
    /// Dependencies that would be cut because only one end is being deleted.
    severed: usize,
    /// Confirmations given so far.
    gates_passed: u8,
}

impl DeletePrompt {
    /// One press to open, one to confirm — and a third when unfinished work is
    /// involved, since that is the case where a stray keypress costs something
    /// that cannot be reconstructed from the rest of the graph.
    fn gates_needed(&self) -> u8 {
        if self.unfinished > 0 { 2 } else { 1 }
    }

    fn ready(&self) -> bool {
        self.gates_passed >= self.gates_needed()
    }
}

/// Everything deleting `ids` takes with it.
///
/// Deleting a container removes what it contains: leaving orphaned subtasks
/// floating at the top level is rarely what anyone means, and undo is right
/// there if it was.
fn deletion_closure(graph: &TaskGraph, ids: &[TaskId]) -> Vec<TaskId> {
    let mut doomed: HashSet<TaskId> = HashSet::new();
    let mut stack: Vec<TaskId> = ids.to_vec();

    while let Some(id) = stack.pop() {
        if !doomed.insert(id) {
            continue;
        }
        stack.extend(graph.children(id));
    }

    let mut out: Vec<TaskId> = doomed.into_iter().collect();
    // Creation order, so the list reads the way the diagram does.
    out.sort_by_key(|id| graph.task(*id).map(|t| (t.created_at, t.id)));
    out
}

/// Dependencies with exactly one end inside `doomed` — the ones that would be
/// cut rather than simply removed along with both their tasks.
fn severed_dependencies(graph: &TaskGraph, doomed: &[TaskId]) -> usize {
    let going: HashSet<TaskId> = doomed.iter().copied().collect();
    graph
        .edges()
        .into_iter()
        .filter(|(from, to, kind)| {
            *kind == EdgeKind::Blocks && going.contains(from) != going.contains(to)
        })
        .count()
}

fn build_delete_prompt(graph: &TaskGraph, selected: &[TaskId]) -> Option<DeletePrompt> {
    let doomed = deletion_closure(graph, selected);
    if doomed.is_empty() {
        return None;
    }
    Some(DeletePrompt {
        names: doomed
            .iter()
            .filter_map(|id| graph.task(*id).map(|t| t.title.clone()))
            .collect(),
        unfinished: doomed
            .iter()
            .filter(|id| graph.task(**id).is_some_and(|t| t.is_open()))
            .count(),
        severed: severed_dependencies(graph, &doomed),
        gates_passed: 0,
        doomed,
    })
}

/// What survives the actionable-only filter: work you could start now, plus
/// every ancestor of it.
///
/// Ancestors matter because a collapsed box is not itself actionable — a
/// container never is, the work lives in its children. Filtering on
/// actionability alone therefore hid the box *and* the work inside it, so a
/// collapsed parent full of ready tasks simply vanished. Keeping the ancestors
/// leaves the box on screen as the signal that there is something worth opening.
fn actionable_with_ancestors(graph: &TaskGraph) -> HashSet<TaskId> {
    let doable: Vec<TaskId> = graph.actionable();
    let mut keep: HashSet<TaskId> = doable.iter().copied().collect();

    for id in &doable {
        let mut cursor = graph.parent(*id);
        while let Some(ancestor) = cursor {
            // Already walked this chain from another task; the rest is covered.
            if !keep.insert(ancestor) {
                break;
            }
            cursor = graph.parent(ancestor);
        }
    }
    keep
}

/// Everything the details pane reports about one task.
#[derive(Clone, PartialEq)]
struct Details {
    title: String,
    state: NodeState,
    /// Why the tracker refused this task's last status write, if it did.
    sync_error: Option<String>,
    /// The link stored on this task, when it has one worth offering.
    url: Option<String>,
    /// Where `o` would actually send you — the stored link, or the title when the
    /// title is a URL. Kept apart from `url` because only `url` is editable: a
    /// link that came from the name is changed by renaming.
    open_link: Option<String>,
    /// Why the link cannot be edited here, when a tracker owns it.
    link_refusal: Option<String>,
    status: Status,
    /// Ancestor titles, outermost first — where this sits in the structure.
    path: Vec<String>,
    subtasks_done: usize,
    subtasks_total: usize,
    /// (title, still open) for each thing this waits on.
    blockers: Vec<(String, bool)>,
    blocking: Vec<String>,
    notes: String,
    /// The parent's title, and how many of its subtasks are done, out of how many.
    siblings: Option<(String, usize, usize)>,
}

fn details_of(graph: &TaskGraph, id: TaskId, sync_error: Option<String>) -> Option<Details> {
    let task = graph.task(id)?;
    let name = |i: TaskId| graph.task(i).map(|t| t.title.clone()).unwrap_or_default();

    let mut path = Vec::new();
    let mut cursor = graph.parent(id);
    while let Some(ancestor) = cursor {
        path.push(name(ancestor));
        cursor = graph.parent(ancestor);
    }
    path.reverse();

    let children = graph.children(id);
    Some(Details {
        title: task.title.clone(),
        state: state_of(graph, id, sync_error.is_some()),
        sync_error,
        url: task.url.clone().filter(|u| is_openable(u)),
        open_link: open_target(task),
        link_refusal: link_refusal(task),
        status: task.status,
        path,
        subtasks_done: children
            .iter()
            .filter(|c| graph.task(**c).is_some_and(|t| !t.is_open()))
            .count(),
        subtasks_total: children.len(),
        blockers: graph
            .blockers(id)
            .into_iter()
            .map(|b| (name(b), graph.task(b).is_some_and(|t| t.is_open())))
            .collect(),
        blocking: graph.blocking(id).into_iter().map(name).collect(),
        notes: task.notes.clone(),
        siblings: graph.parent(id).map(|parent| {
            let all = graph.children(parent);
            let done = all
                .iter()
                .filter(|c| graph.task(**c).is_some_and(|t| !t.is_open()))
                .count();
            (name(parent), done, all.len())
        }),
    })
}

#[derive(Clone, Copy, PartialEq)]
struct Stats {
    actionable: usize,
    stalled: usize,
    review: usize,
    orphans: usize,
    rootless: usize,
}

/// Visual state, derived from the model's own queries rather than invented here.
#[derive(Clone, Copy, PartialEq)]
enum NodeState {
    Actionable,
    Stalled,
    /// Finished, but something underneath it came undone. See [`needs_review`].
    NeedsReview,
    Done,
    Container,
    Idle,
}

fn state_of(g: &TaskGraph, id: TaskId, sync_failed: bool) -> NodeState {
    // A refused write-back outranks everything else a node could be saying.
    // The graph and the tracker now disagree about this item, and no amount of
    // tidying up locally will settle it.
    if sync_failed {
        return NodeState::NeedsReview;
    }
    match g.task(id).map(|t| t.status) {
        Some(Status::Done) | Some(Status::Dropped) => {
            return if needs_review(g, id) {
                NodeState::NeedsReview
            } else {
                NodeState::Done
            };
        }
        None => return NodeState::Idle,
        _ => {}
    }
    if g.actionable().contains(&id) {
        NodeState::Actionable
    } else if g.stalled().contains(&id) {
        NodeState::Stalled
    } else if !g.children(id).is_empty() {
        NodeState::Container
    } else {
        NodeState::Idle
    }
}

fn title_of(g: &TaskGraph, id: TaskId) -> String {
    g.task(id).map(|t| t.title.clone()).unwrap_or_default()
}

/// How far the pointer must travel before a press counts as a drag rather than
/// a click. Guards against a stray click silently detaching a task.
const DRAG_THRESHOLD: f64 = 3.0;

/// Screen position of a laid-out box, including any drag offsets it inherits.
fn screen_rect(
    graph: &TaskGraph,
    laid_out: &Layout,
    offsets: &HashMap<TaskId, (f64, f64)>,
    id: TaskId,
) -> Option<Rect> {
    let node = laid_out.node(id)?;
    let (dx, dy) = accumulated_offset(graph, offsets, id);
    let mut rect = node.rect;
    rect.x += dx;
    rect.y += dy;
    Some(rect)
}

fn to_world(view: View, client_x: f64, client_y: f64) -> Point {
    Point {
        x: (client_x - view.pan_x) / view.zoom,
        y: (client_y - view.pan_y) / view.zoom,
    }
}

/// Innermost box containing `point`, skipping any the caller rules out.
fn box_at(
    graph: &TaskGraph,
    laid_out: &Layout,
    offsets: &HashMap<TaskId, (f64, f64)>,
    point: Point,
    skip: impl Fn(TaskId) -> bool,
) -> Option<TaskId> {
    // `nodes` is ordered parents-first, so reversing tests the innermost box
    // first — landing on a nested child should target the child, not the
    // container it happens to sit in.
    laid_out
        .nodes
        .iter()
        .rev()
        .find(|n| {
            !skip(n.id)
                && screen_rect(graph, laid_out, offsets, n.id)
                    .is_some_and(|r| r.contains_point(point))
        })
        .map(|n| n.id)
}

/// The box a drop would land in: the innermost one containing `point` that is
/// neither the dragged box itself nor anything inside it.
///
/// Excluding descendants matters for more than tidiness — dropping a parent into
/// its own child is exactly the cycle the model would refuse, and refusing it
/// here means the pointer never suggests a move that cannot happen.
fn drop_target_at(
    graph: &TaskGraph,
    laid_out: &Layout,
    offsets: &HashMap<TaskId, (f64, f64)>,
    dragged: TaskId,
    point: Point,
) -> Option<TaskId> {
    box_at(graph, laid_out, offsets, point, |candidate| {
        candidate == dragged || is_descendant_of(graph, candidate, dragged)
    })
}

/// Where a box pulled clear of `previous` and released over empty space lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Landing {
    /// Out of `previous` and parentless, at the top level.
    TopLevel,
    /// Out of `previous` and directly inside the focus frame.
    Frame(TaskId),
    /// Nowhere left to go — it is already a direct child of the frame — so
    /// containment is left alone and the drag was only a reposition.
    Unmoved,
}

/// What empty space means for containment, which depends on what is on screen.
///
/// Unfocused, it is the top level: there is nothing enclosing the canvas, so a
/// box dropped outside every other box belongs to nothing.
///
/// Focused, the frame *is* the canvas — it is not drawn, and neither is anything
/// above it (see `frame_and_ancestors`). So the empty space inside the view is
/// the frame's own interior, and dropping there means "directly inside the
/// frame", one level out rather than all the way out. Detaching would fling the
/// task clean out of the view it was dragged in, where it reads as lost.
fn landing_outside(frame: Option<TaskId>, previous: TaskId) -> Landing {
    match frame {
        None => Landing::TopLevel,
        Some(frame) if frame == previous => Landing::Unmoved,
        Some(frame) => Landing::Frame(frame),
    }
}

/// Whether leaving `left` should arm it as a blocker for the dragged box.
///
/// Ancestors are excluded — all of them, not just the immediate parent. Pulling
/// a deeply nested task out to detach it passes through every ancestor on the
/// way, and none of those exits means "make this my blocker".
fn arms_blocker(graph: &TaskGraph, dragged: TaskId, left: TaskId) -> bool {
    left != dragged && !is_descendant_of(graph, dragged, left)
}

/// Whether `id` sits anywhere beneath `ancestor` in the containment forest.
fn is_descendant_of(graph: &TaskGraph, id: TaskId, ancestor: TaskId) -> bool {
    let mut cursor = graph.parent(id);
    while let Some(current) = cursor {
        if current == ancestor {
            return true;
        }
        cursor = graph.parent(current);
    }
    false
}

/// A box's total drag offset: its own, plus every ancestor's.
///
/// This is what makes dragging a container carry its children without the drag
/// handler needing to know anything about the subtree. Terminates because
/// containment is a forest.
fn accumulated_offset(
    g: &TaskGraph,
    offsets: &HashMap<TaskId, (f64, f64)>,
    id: TaskId,
) -> (f64, f64) {
    let mut total = (0.0, 0.0);
    let mut cursor = Some(id);
    while let Some(current) = cursor {
        if let Some((dx, dy)) = offsets.get(&current) {
            total.0 += dx;
            total.1 += dy;
        }
        cursor = g.parent(current);
    }
    total
}

#[component]
fn NodeBox(
    node: PositionedNode,
    title: String,
    state: NodeState,
    status: Status,
    oncomplete: EventHandler<TaskId>,
    child_count: usize,
    offset: (f64, f64),
    selected: bool,
    is_drop_target: bool,
    is_armed: bool,
    show_ports: bool,
    /// Flow runs top-to-bottom, so upstream is above rather than to the left.
    vertical: bool,
    onport: EventHandler<(TaskId, bool)>,
    onpick: EventHandler<(TaskId, bool)>,
    ongrab: EventHandler<(TaskId, f64, f64)>,
    ontoggle: EventHandler<TaskId>,
) -> Element {
    let (x, y) = (node.rect.x + offset.0, node.rect.y + offset.1);
    let id = node.id;

    let fill = match state {
        NodeState::NeedsReview => "#2e1618",
        _ if node.is_cluster => "rgba(255,255,255,0.028)",
        NodeState::Actionable => "#123528",
        NodeState::Stalled => "#2c2214",
        NodeState::Done => "#191920",
        _ => "#1d1f27",
    };
    let stroke = match state {
        // Amber: releasing outside will make this the blocker.
        _ if is_armed => "#fbbf24",
        // Purple: releasing here will make the dragged box a subtask of this.
        _ if is_drop_target => "#c084fc",
        _ if selected => "#60a5fa",
        // Red outranks the container styling: an inconsistent box should read as
        // wrong even when it is holding other boxes.
        NodeState::NeedsReview => "#f87171",
        _ if node.is_cluster => "rgba(255,255,255,0.16)",
        NodeState::Actionable => "#34d399",
        NodeState::Stalled => "#c2830a",
        NodeState::Done => "#3a3a48",
        _ => "#3f4457",
    };
    let stroke_width = if is_drop_target || is_armed {
        2.8
    } else if matches!(state, NodeState::NeedsReview) {
        2.0
    } else if selected {
        2.4
    } else if node.is_collapsed {
        2.0
    } else {
        1.2
    };

    let text_fill = match state {
        NodeState::Done => "#6d7080",
        NodeState::NeedsReview => "#fca5a5",
        _ => "#e6e8ef",
    };

    rsx! {
        g {
            class: "node",
            onmousedown: move |e: Event<MouseData>| {
                // Without this, the press also reaches the background and starts
                // a pan, so the node and the viewport would move together.
                e.stop_propagation();
                let p = e.client_coordinates();
                onpick.call((id, e.modifiers().shift()));
                ongrab.call((id, p.x, p.y));
            },
            ondoubleclick: move |e: Event<MouseData>| {
                e.stop_propagation();
                if child_count > 0 { ontoggle.call(id); }
            },

            rect {
                x: "{x}", y: "{y}",
                width: "{node.rect.w}", height: "{node.rect.h}",
                rx: "7",
                fill: "{fill}",
                stroke: "{stroke}",
                "stroke-width": "{stroke_width}",
                "stroke-dasharray": if node.is_collapsed { "5 3" } else { "" },
            }

            // Completion box. Sits on the title line, which is the top border for
            // a container and the middle for a leaf.
            {
                let cy = if node.is_cluster { y + 12.0 } else { y + node.rect.h / 2.0 };
                let done = matches!(status, Status::Done);
                let dropped = matches!(status, Status::Dropped);
                let review = matches!(state, NodeState::NeedsReview);
                let tick = if review { "#f87171" } else { "#34d399" };
                rsx! {
                    g {
                        class: "check",
                        // Both are needed: mousedown would otherwise begin a box
                        // drag, and click would bubble up to selection.
                        onmousedown: move |e: Event<MouseData>| e.stop_propagation(),
                        onclick: move |e: Event<MouseData>| {
                            e.stop_propagation();
                            oncomplete.call(id);
                        },
                        circle {
                            cx: "{x + 15.0}", cy: "{cy}", r: "6.5",
                            fill: if done { tick } else { "transparent" },
                            stroke: if done { tick } else if review { "#f87171" } else { "#5b6176" },
                            "stroke-width": "1.4",
                        }
                        if done {
                            path {
                                d: "M {x + 11.6} {cy} L {x + 14.2} {cy + 2.6} L {x + 18.4} {cy - 2.6}",
                                fill: "none", stroke: "#160d0d", "stroke-width": "1.8",
                                "stroke-linecap": "round", "stroke-linejoin": "round",
                            }
                        }
                        if dropped {
                            path {
                                d: "M {x + 11.5} {cy} L {x + 18.5} {cy}",
                                stroke: "#6d7080", "stroke-width": "1.8", "stroke-linecap": "round",
                            }
                        }
                    }
                }
            }

            // A cluster labels itself on its top border; a leaf centres its
            // label, wrapped over however many lines it was measured for.
            {
                let font = node.font_size;
                let line_h = font * 1.35;
                // A cluster's width comes from its children, not its label, so
                // its title is fitted to whatever room that left rather than to
                // the lines the layout measured.
                let lines: Vec<String> = if node.is_cluster {
                    // Clusters are sized by their contents, not their label, so
                    // the label is trimmed to whatever room is left — less the
                    // marker, if there is one.
                    let badge_room = node
                        .badge
                        .as_ref()
                        .map(|b| dagdo_layout::text_width(b, 11.0) + 10.0)
                        .unwrap_or(0.0);
                    let room = (node.rect.w - 46.0 - badge_room).max(24.0);
                    dagdo_layout::wrap(&title, font, room, 1)
                } else {
                    node.lines.clone()
                };
                let block = lines.len() as f64 * line_h;
                // Baseline of the first line: centre the block, then drop by
                // roughly the cap height so the text sits optically centred.
                let first = if node.is_cluster {
                    y + 16.0
                } else {
                    y + (node.rect.h - block) / 2.0 + font * 0.78
                };
                let struck = matches!(state, NodeState::Done | NodeState::NeedsReview);

                rsx! {
                    text {
                        x: "{x + 28.0}",
                        y: "{first}",
                        "font-size": "{font}",
                        fill: "{text_fill}",
                        "text-decoration": if struck { "line-through" } else { "" },
                        for (i, line) in lines.iter().enumerate() {
                            tspan {
                                x: "{x + 28.0}",
                                dy: if i == 0 { "0" } else { "{line_h}" },
                                "{line}"
                            }
                        }
                    }
                }
            }

            // The marker the box was widened for. Drawing anything else here
            // would reintroduce the overlap that widening prevents.
            if let Some(badge) = node.badge.as_ref() {
                {
                    let review = matches!(state, NodeState::NeedsReview);
                    let badge_y = if node.is_cluster {
                        y + 16.0
                    } else {
                        y + node.rect.h / 2.0 + node.font_size * 0.34
                    };
                    rsx! {
                        text {
                            x: "{x + node.rect.w - 11.0}",
                            y: "{badge_y}",
                            "text-anchor": "end",
                            "font-size": "11",
                            "font-weight": if review { "700" } else { "400" },
                            fill: if review { "#f87171" } else { "#8b91a3" },
                            "{badge}"
                        }
                    }
                }
            }

            // Ports. Left means "something blocks this", right means "this
            // blocks something", so the direction is read off which dot you
            // grab. Revealed on hover via CSS rather than tracked in state.
            if show_ports {
                {
                    // Upstream and downstream, on whichever axis the diagram is
                    // flowing. Fixed left/right ports would claim a direction
                    // the layout is not using the moment the flow is vertical.
                    let (ux, uy, dx, dy) = if vertical {
                        (x + node.rect.w / 2.0, y, x + node.rect.w / 2.0, y + node.rect.h)
                    } else {
                        (x, y + node.rect.h / 2.0, x + node.rect.w, y + node.rect.h / 2.0)
                    };
                    rsx! {
                        circle {
                            class: "port",
                            cx: "{ux}", cy: "{uy}", r: "5",
                            onmousedown: move |e: Event<MouseData>| {
                                e.stop_propagation();
                                onport.call((id, false));
                            },
                        }
                        circle {
                            class: "port",
                            cx: "{dx}", cy: "{dy}", r: "5",
                            onmousedown: move |e: Event<MouseData>| {
                                e.stop_propagation();
                                onport.call((id, true));
                            },
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn EdgeArrow(
    edge: dagdo_layout::EdgePath,
    from_offset: (f64, f64),
    to_offset: (f64, f64),
    /// Asserted by a tracker, so it cannot be deleted here. Drawn solid, which
    /// is the visual difference: dashed means the edge is yours.
    owned_by_tracker: bool,
    ondelete: EventHandler<Vec<(TaskId, TaskId)>>,
    /// Put a new task in the middle of this dependency. Only offered when the
    /// arrow stands for exactly one.
    oninsert: EventHandler<(TaskId, TaskId)>,
    /// Turn this dependency around. Only offered when the arrow stands for
    /// exactly one.
    onreverse: EventHandler<(TaskId, TaskId)>,
) -> Element {
    if edge.points.len() < 2 {
        return rsx! {};
    }

    // Drag offsets have to reach the polyline too, or arrows stay pinned where
    // dagre left them while their boxes move away.
    //
    // Translating the whole path by one offset is wrong: when only one end is
    // dragged, the path has to stretch rather than slide. So the first point
    // takes the source's offset, the last takes the target's, and the interior
    // points blend between them — endpoints stay welded to their boxes and
    // dagre's routing shape survives.
    let last = edge.points.len() - 1;
    let shifted: Vec<(f64, f64)> = edge
        .points
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let t = i as f64 / last as f64;
            (
                p.x + from_offset.0 + (to_offset.0 - from_offset.0) * t,
                p.y + from_offset.1 + (to_offset.1 - from_offset.1) * t,
            )
        })
        .collect();

    let d = shifted
        .iter()
        .enumerate()
        .map(|(i, (x, y))| {
            let cmd = if i == 0 { "M" } else { "L" };
            format!("{cmd} {x:.1} {y:.1}")
        })
        .collect::<Vec<_>>()
        .join(" ");

    let (mx, my) = shifted[shifted.len() / 2];
    let merged = edge.merged();
    let sources = edge.sources.clone();

    // A merged arrow stands for several dependencies, and neither control has an
    // answer for that: one new task cannot sit in the middle of all of them in
    // any way the person clicking could predict, and turning them all around at
    // once hides which ones just changed. Expand the box first. Deleting is the
    // exception — it asks before taking several.
    let single = !owned_by_tracker && sources.len() == 1;
    let pair = sources.first().copied();

    // A centred row: ✕ alone on a merged or tracker-owned arrow, otherwise
    // ✕ ⇄ + spread evenly about the arrow's midpoint. Growing symmetrically
    // beats holding ✕ still and hanging the others off one side, which reads as
    // two rows rather than one.
    let controls = if single { 3.0 } else { 1.0 };
    let slot = |i: f64| mx + (i - (controls - 1.0) / 2.0) * 22.0;
    let (x_at, flip_at, plus_at) = (slot(0.0), slot(1.0), slot(2.0));

    rsx! {
        g {
            class: if owned_by_tracker { "edge locked" } else { "edge" },

            // A 1.5px line is nearly impossible to hit. This invisible one is
            // wide enough to hover and carries the pointer events for the group.
            //
            // Deliberately no click handler: clicking the line used to delete
            // the dependency, which meant a click aimed anywhere near an arrow
            // destroyed it. Deleting is the ✕'s job now, and nothing else's.
            path {
                d: "{d}",
                fill: "none",
                stroke: "transparent",
                "stroke-width": "16",
                "pointer-events": "stroke",
            }

            path {
                class: "edge-line",
                d: "{d}",
                fill: "none",
                stroke: "#7c8598",
                "stroke-width": "1.5",
                // Dashed means the edge is yours; solid means a tracker asserts
                // it and it can only be changed there.
                "stroke-dasharray": if owned_by_tracker { "" } else { "5 4" },
                "marker-end": "url(#arrow)",
                "pointer-events": "none",
            }

            // Collapsing can merge several dependencies into one arrow. Say so,
            // rather than implying a single dependency where there are three.
            if merged > 1 {
                text {
                    x: "{mx}", y: "{my - 9.0}",
                    "text-anchor": "middle",
                    "font-size": "10",
                    fill: "#9aa1b3",
                    "pointer-events": "none",
                    "×{merged}"
                }
            }

            // Both controls are revealed on hover, so an arrow at rest is an
            // arrow rather than a permanently decorated one. They take pointer
            // events even while transparent — a target that only exists once you
            // are already on it is a target you cannot aim at, and the group is
            // hovered by the time the pointer reaches either.
            g {
                class: "edge-act delete",
                onclick: move |e: Event<MouseData>| {
                    e.stop_propagation();
                    ondelete.call(sources.clone());
                },
                circle { cx: "{x_at}", cy: "{my}", r: "8" }
                text {
                    x: "{x_at}", y: "{my + 3.8}",
                    "text-anchor": "middle",
                    "font-size": "13",
                    "pointer-events": "none",
                    "×"
                }
            }

            if let Some((blocker, blocked)) = pair
                && single
            {
                g {
                    class: "edge-act reverse",
                    onclick: move |e: Event<MouseData>| {
                        e.stop_propagation();
                        onreverse.call((blocker, blocked));
                    },
                    circle { cx: "{flip_at}", cy: "{my}", r: "8" }
                    text {
                        x: "{flip_at}", y: "{my + 3.6}",
                        "text-anchor": "middle",
                        "font-size": "11",
                        "pointer-events": "none",
                        "⇄"
                    }
                }
                g {
                    class: "edge-act insert",
                    onclick: move |e: Event<MouseData>| {
                        e.stop_propagation();
                        oninsert.call((blocker, blocked));
                    },
                    circle { cx: "{plus_at}", cy: "{my}", r: "8" }
                    text {
                        x: "{plus_at}", y: "{my + 4.0}",
                        "text-anchor": "middle",
                        "font-size": "14",
                        "pointer-events": "none",
                        "+"
                    }
                }
            }
        }
    }
}

#[component]
fn CredentialsSheet(
    slots: Vec<crate::integrations::Slot>,
    editing: usize,
    draft: String,
    onselect: EventHandler<usize>,
    onedit: EventHandler<String>,
    onsave: EventHandler<()>,
    onclose: EventHandler<()>,
) -> Element {
    rsx! {
        div { class: "scrim", onclick: move |_| onclose.call(()),
            div {
                class: "dialog wide",
                onclick: move |e: Event<MouseData>| e.stop_propagation(),

                div { class: "dialog-head", "Integration credentials" }

                if slots.is_empty() {
                    div { class: "dialog-note",
                        "No integrations configured yet. Add one to "
                        "~/.config/dagdo/config.toml and reopen the app."
                    }
                } else {
                    div { class: "dialog-body",
                        for (index, slot) in slots.iter().enumerate() {
                            div {
                                class: if index == editing { "cred-row on" } else { "cred-row" },
                                onclick: move |_| onselect.call(index),
                                div { class: "cred-head",
                                    span { class: "cred-name", "{slot.label}" }
                                    span {
                                        class: if slot.credential.is_some() { "tag good" } else { "tag warn" },
                                        {credential_summary(slot)}
                                    }
                                }
                                if slot.unavailable {
                                    div { class: "cred-note",
                                        "this build has no support for it — rebuild with --features azure"
                                    }
                                }
                                if index == editing && !slot.unavailable {
                                    input {
                                        class: "capture cred-input",
                                        // Masked, so a token is never on screen.
                                        r#type: "password",
                                        autofocus: true,
                                        placeholder: "paste a token, or leave empty to clear",
                                        value: "{draft}",
                                        oninput: move |e| onedit.call(e.value()),
                                        onkeydown: move |e: Event<KeyboardData>| {
                                            e.stop_propagation();
                                            if e.key() == Key::Enter {
                                                e.prevent_default();
                                                onsave.call(());
                                            }
                                        },
                                    }
                                    div { class: "cred-note",
                                        "Saved to {crate::integrations::credentials_path()}, "
                                        "readable only by you. A saved token takes precedence over "
                                        "an environment variable, so the app behaves the same "
                                        "launched from the Dock as from a terminal."
                                    }
                                }
                            }
                        }
                    }
                }

                div { class: "dialog-actions",
                    button { class: "btn", onclick: move |_| onclose.call(()), "Close" }
                    if !slots.is_empty() {
                        button { class: "btn primary", onclick: move |_| onsave.call(()), "Save  ⏎" }
                    }
                }
            }
        }
    }
}

/// Where a token came from, without revealing any of it.
fn credential_summary(slot: &crate::integrations::Slot) -> String {
    match &slot.credential {
        Some(dagdo_creds::Origin::Saved) => "saved".to_string(),
        Some(dagdo_creds::Origin::Environment(name)) => format!("from {name}"),
        None => "no token".to_string(),
    }
}

#[component]
fn ConfirmDelete(
    prompt: DeletePrompt,
    onadvance: EventHandler<()>,
    oncancel: EventHandler<()>,
) -> Element {
    let count = prompt.doomed.len();
    let final_gate = prompt.gates_passed + 1 >= prompt.gates_needed();
    // RSX interpolation takes names, not expressions, so the wording is decided
    // here rather than inline.
    let unfinished_line = format!(
        "{} of these {} unfinished.",
        prompt.unfinished,
        if prompt.unfinished == 1 { "is" } else { "are" }
    );
    let severed_line = format!(
        "{} dependenc{} pointing in or out will be cut. ",
        prompt.severed,
        if prompt.severed == 1 { "y" } else { "ies" }
    );
    let confirm_label = if final_gate { "Delete  d" } else { "Yes, unfinished  d" };
    rsx! {
        div { class: "scrim", onclick: move |_| oncancel.call(()),
            div {
                class: "dialog",
                onclick: move |e: Event<MouseData>| e.stop_propagation(),

                div { class: "dialog-head",
                    if count == 1 { "Delete this task?" } else { "Delete {count} tasks?" }
                }

                if prompt.unfinished > 0 && !final_gate {
                    div { class: "dialog-warn",
                        "{unfinished_line}"
                    }
                }

                div { class: "dialog-body",
                    for name in prompt.names.iter().take(12) {
                        div { class: "blocked-row",
                            div { class: "blocked-task", "{name}" }
                        }
                    }
                    if count > 12 {
                        div { class: "detail-line settled", "and {count - 12} more" }
                    }
                }

                div { class: "dialog-note",
                    if count > 1 { "Subtasks go with their parent. " }
                    if prompt.severed > 0 {
                        "{severed_line}"
                    }
                    "Ctrl+Z brings it all back."
                }

                div { class: "dialog-actions",
                    button { class: "btn", onclick: move |_| oncancel.call(()), "Cancel" }
                    button { class: "btn danger", autofocus: true,
                        onclick: move |_| onadvance.call(()),
                        "{confirm_label}"
                    }
                }
            }
        }
    }
}

/// One row per task sharing the typed title, plus what linking it would do.
///
/// Four ways out, because "you already have one of these" has four honest
/// answers and guessing which you meant is how a helpful prompt becomes a
/// tax on typing: link it, make a second one anyway, fix the name, or go and
/// look at the one you have.
#[component]
#[allow(clippy::too_many_arguments)]
fn ConfirmDuplicate(
    title: String,
    /// One entry per match: its path for context, status, and whether it is
    /// the one currently chosen.
    rows: Vec<DuplicateRow>,
    /// Label for the linking action; empty when there is nothing to link to.
    verb: String,
    /// Why nesting was not offered, when it was not.
    instead: Option<String>,
    /// Why the link cannot be made at all, when it cannot.
    refusal: Option<String>,
    onchoose: EventHandler<usize>,
    onlink: EventHandler<()>,
    oncreate: EventHandler<()>,
    onjump: EventHandler<()>,
    onedit: EventHandler<()>,
) -> Element {
    rsx! {
        div { class: "scrim", onclick: move |_| onedit.call(()),
            div {
                class: "dialog",
                onclick: move |e: Event<MouseData>| e.stop_propagation(),

                div { class: "dialog-head",
                    if rows.len() == 1 { "“{title}” already exists" }
                    else { "{rows.len()} tasks are already called “{title}”" }
                }

                div { class: "dialog-body",
                    for (n, row) in rows.iter().enumerate() {
                        div {
                            class: if row.chosen { "dupe-row chosen" } else { "dupe-row" },
                            onclick: move |_| onchoose.call(n),
                            div { class: "dupe-where", "{row.where_it_lives}" }
                            if let Some(status) = &row.status {
                                span { class: "dupe-status", "{status}" }
                            }
                        }
                    }
                }

                if let Some(instead) = instead {
                    div { class: "dialog-warn", "{instead} — offering the blocker link instead." }
                }
                if let Some(refusal) = &refusal {
                    div { class: "dialog-warn", "{refusal}" }
                } else if verb.is_empty() {
                    div { class: "dialog-note",
                        "Nothing is selected, so there is no connection to make."
                    }
                }

                // No autofocus anywhere in here. The canvas root holds focus
                // while this is open so that ⏎ and esc reach its key handler;
                // a focused button would answer ⏎ itself and race with it.
                div { class: "dialog-actions",
                    button { class: "btn", onclick: move |_| onedit.call(()), "Edit the name  esc" }
                    button { class: "btn", onclick: move |_| onjump.call(()), "Jump to it" }
                    button { class: "btn", onclick: move |_| oncreate.call(()), "Create another" }
                    if refusal.is_none() && !verb.is_empty() {
                        button { class: "btn primary",
                            onclick: move |_| onlink.call(()), "{verb}  ⏎" }
                    }
                }
            }
        }
    }
}

/// One match, flattened for display.
#[derive(Clone, PartialEq)]
struct DuplicateRow {
    /// Ancestor titles joined with `/`, so two tasks with the same name are
    /// told apart by where they sit rather than by an id nobody can read.
    where_it_lives: String,
    /// Shown only when it is not open, since open is the unremarkable case.
    status: Option<String>,
    chosen: bool,
}

/// What a sync is about to do, with a way to refuse any of it.
///
/// Shown before anything is written, so this is a decision rather than a report:
/// the tracker is the authority on its own work items, but which of them belong
/// on your canvas today is not the tracker's call.
#[component]
fn SyncReviewSheet(
    groups: Vec<ReviewGroup>,
    ontoggle: EventHandler<(usize, usize)>,
    onaccept: EventHandler<()>,
    oncancel: EventHandler<()>,
) -> Element {
    let rows = || groups.iter().flat_map(|group| group.rows.iter());
    let coming = rows().filter(|r| r.creating).count();
    let changing = rows().filter(|r| !r.creating).count();
    let excluded = rows().filter(|r| r.excluded).count();
    let taking = rows().count() - excluded;

    let mut summary = Vec::new();
    if coming > 0 {
        summary.push(format!("{coming} new"));
    }
    if changing > 0 {
        summary.push(format!("{changing} changing"));
    }

    rsx! {
        // No click-through on the scrim here. Every other dialog cancels on an
        // outside click because backing out is cheap; dropping a whole fetch on
        // a stray click is not, and re-fetching means waiting on the network.
        div { class: "scrim",
            div {
                class: "dialog wide",
                onclick: move |e: Event<MouseData>| e.stop_propagation(),

                div { class: "dialog-head", "Sync brings {summary.join(\", \")}" }
                div { class: "dialog-note",
                    "Nothing has been written yet. X anything you do not want — it stays in the tracker and is offered again next sync."
                }

                div { class: "dialog-body",
                    for (g, group) in groups.iter().enumerate() {
                        // One tracker needs no heading; two would be ambiguous
                        // without one, since keys are only unique per tracker.
                        if groups.len() > 1 {
                            div { class: "dialog-section", "{group.label}" }
                        }
                        for (r, row) in group.rows.iter().enumerate() {
                            div {
                                class: if row.excluded { "sync-row excluded" } else { "sync-row" },
                                button {
                                    class: "sync-x",
                                    title: if row.excluded { "put it back" } else { "leave it out of this sync" },
                                    onclick: move |_| ontoggle.call((g, r)),
                                    if row.excluded { "↺" } else { "✕" }
                                }
                                span {
                                    class: if row.creating { "sync-what new" } else { "sync-what" },
                                    "{row.what}"
                                }
                                span { class: "sync-title", "{row.title}" }
                                span { class: "sync-key", "#{row.key}" }
                            }
                        }
                    }
                }

                if excluded > 0 {
                    div { class: "dialog-warn",
                        "{excluded} held back — the rest of this sync still goes ahead."
                    }
                }

                // No autofocus: the canvas root holds focus so ⏎ and esc reach
                // its handler, same as the duplicate question.
                div { class: "dialog-actions",
                    button { class: "btn", onclick: move |_| oncancel.call(()), "Not now  esc" }
                    button { class: "btn primary", onclick: move |_| onaccept.call(()),
                        if taking == 0 { "Take nothing  ⏎" } else { "Take {taking}  ⏎" }
                    }
                }
            }
        }
    }
}

/// Work DAG-do finished that its tracker has not.
///
/// This is the one state the app cannot repair on its own: the graph is right,
/// the tracker disagrees, and the fix is a browser tab. So it lists exactly what
/// to open, grouped the way you would work through it.
///
/// It appears only when something is in it. A permanent empty box in the corner
/// is how a warning stops being read.
#[component]
fn UnsyncedPane(
    groups: Vec<TrackerGroup>,
    onopen: EventHandler<String>,
    onreveal: EventHandler<TaskId>,
) -> Element {
    let total: usize = groups
        .iter()
        .flat_map(|(_, statuses)| statuses.iter())
        .map(|(_, rows)| rows.len())
        .sum();

    rsx! {
        div { class: "pane unsynced",
            div { class: "pane-head",
                if total == 1 { "1 task not synced" } else { "{total} tasks not synced" }
            }
            div { class: "unsynced-note",
                "Right here, wrong there. Open each one and change it in the tracker — the next sync stops re-trying once it agrees."
            }

            for (tracker, statuses) in groups.iter() {
                div { class: "pane-group", "{tracker}" }
                for (status, rows) in statuses.iter() {
                    div { class: "unsynced-status",
                        // The wording is what you would do, not what the task is:
                        // "done here" is the instruction to go and close it.
                        {match status {
                            Status::Done => "done here — close it there",
                            Status::Dropped => "dropped here — cancel it there",
                            Status::Open => "reopened here — reopen it there",
                        }}
                    }
                    for row in rows.iter() {
                        div { class: "unsynced-row",
                            if let Some(url) = &row.url {
                                button {
                                    class: "unsynced-link",
                                    title: "{url}",
                                    onclick: {
                                        let url = url.clone();
                                        move |_| onopen.call(url.clone())
                                    },
                                    "↗  {row.title}"
                                }
                            } else {
                                // No link to follow, so the useful action is to
                                // go and look at the task on the canvas.
                                button {
                                    class: "unsynced-link plain",
                                    onclick: {
                                        let id = row.id;
                                        move |_| onreveal.call(id)
                                    },
                                    "{row.title}"
                                }
                            }
                            div { class: "unsynced-why", "{row.why}" }
                        }
                    }
                }
            }
        }
    }
}

/// Name the task going between two others.
///
/// States the whole sentence — "A blocks NEW blocks B" — rather than asking for
/// a title in the abstract, because the direction is the part people get
/// backwards and it is right there to be shown.
#[component]
fn InsertBetween(
    blocker: String,
    blocked: String,
    draft: String,
    onmount: EventHandler<std::rc::Rc<MountedData>>,
    onedit: EventHandler<String>,
    onconfirm: EventHandler<()>,
    oncancel: EventHandler<()>,
) -> Element {
    rsx! {
        div { class: "scrim", onclick: move |_| oncancel.call(()),
            div {
                class: "dialog",
                onclick: move |e: Event<MouseData>| e.stop_propagation(),

                div { class: "dialog-head", "A step in between" }
                div { class: "between",
                    span { class: "between-end", "{blocker}" }
                    span { class: "between-arrow", "→" }
                    span { class: "between-new", "the new task" }
                    span { class: "between-arrow", "→" }
                    span { class: "between-end", "{blocked}" }
                }
                input {
                    class: "detail-edit",
                    r#type: "text",
                    placeholder: "what has to happen first",
                    value: "{draft}",
                    autofocus: true,
                    onmounted: move |e| onmount.call(e.data()),
                    oninput: move |e| onedit.call(e.value()),
                    onkeydown: move |e: Event<KeyboardData>| {
                        e.stop_propagation();
                        match e.key() {
                            Key::Enter => {
                                e.prevent_default();
                                onconfirm.call(());
                            }
                            Key::Escape => {
                                e.prevent_default();
                                oncancel.call(());
                            }
                            _ => {}
                        }
                    },
                }
                div { class: "dialog-note",
                    "The existing arrow is replaced by two, so nothing stops waiting on anything it was already waiting on. The new task lands beside “{blocked}”."
                }
                div { class: "dialog-actions",
                    button { class: "btn", onclick: move |_| oncancel.call(()), "Cancel  esc" }
                    button { class: "btn primary", onclick: move |_| onconfirm.call(()),
                        "Insert it  ⏎" }
                }
            }
        }
    }
}

#[component]
fn ConfirmUnlink(
    pairs: Vec<(String, String)>,
    onconfirm: EventHandler<()>,
    oncancel: EventHandler<()>,
) -> Element {
    rsx! {
        div { class: "scrim", onclick: move |_| oncancel.call(()),
            div {
                class: "dialog",
                onclick: move |e: Event<MouseData>| e.stop_propagation(),

                div { class: "dialog-head", "Remove {pairs.len()} dependencies?" }
                div { class: "dialog-note",
                    "A collapsed box is standing in for these, so one arrow here is more than one dependency underneath."
                }
                div { class: "dialog-body",
                    for (blocker, blocked) in pairs.iter() {
                        div { class: "blocked-row",
                            div { class: "blocked-task", "{blocked}" }
                            div { class: "blocked-by", "no longer waits on ", span { class: "blocker", "{blocker}" } }
                        }
                    }
                }
                div { class: "dialog-actions",
                    button { class: "btn", onclick: move |_| oncancel.call(()), "Cancel" }
                    button { class: "btn primary", autofocus: true,
                        onclick: move |_| onconfirm.call(()), "Remove" }
                }
            }
        }
    }
}

#[component]
fn Hud(
    stats: Stats,
    zoom: f64,
    selected: usize,
    gesture: EdgeGesture,
    flow: Flow,
    only_actionable: bool,
    hiding_completed: bool,
    searching: Option<usize>,
    undo_depth: usize,
    draft: String,
    /// Existing tasks that look like the draft, best first. Empty when there is
    /// nothing to suggest, which is the usual case.
    suggestions: Vec<SuggestRow>,
    /// 0 is "create what I typed"; `n` is `suggestions[n - 1]`.
    picked: usize,
    mode: CaptureMode,
    role: NewTaskRole,
    can_group: bool,
    oncycle: EventHandler<()>,
    onrole: EventHandler<()>,
    onzoom: EventHandler<f64>,
    onflow: EventHandler<()>,
    onfit: EventHandler<()>,
    ondraft: EventHandler<String>,
    oncommit: EventHandler<()>,
    /// Give the keyboard back to the canvas.
    onhandback: EventHandler<()>,
    onnavigate: EventHandler<i32>,
    onpick: EventHandler<usize>,
    onundo: EventHandler<()>,
    ongroup: EventHandler<()>,
    oncancel: EventHandler<()>,
    onmount: EventHandler<std::rc::Rc<MountedData>>,
    onhelp: EventHandler<()>,
    onactionable: EventHandler<()>,
    oncompleted: EventHandler<()>,
    onsearch: EventHandler<()>,
    onmode: EventHandler<()>,
) -> Element {
    let grouping = mode == CaptureMode::Group;
    rsx! {
        div {
            class: "hud",
            // Every chip in here is a <button>, and the HUD sits outside the
            // focusable root — so clicking one moves focus off the canvas and
            // kills every shortcut until you click bare canvas again. Caught on
            // the container so a chip added later cannot forget it; the text
            // fields stop the click before it arrives, since they are the one
            // place focus is meant to stay.
            onclick: move |_| onhandback.call(()),
            div { class: "row",
                div { class: "title", "DAG-do" }
                // Wraps the field so the picker can be anchored under it. The
                // flex sizing lives here now; the input fills the wrapper.
                div { class: "capture-wrap",
                input {
                    class: if grouping { "capture grouping" } else { "capture" },
                    r#type: "text",
                    placeholder: match (grouping, role, selected) {
                        (true, _, _) => "name the group, press ⏎".to_string(),
                        (false, _, 0) => "add a task, press ⏎  (q)".to_string(),
                        (false, NewTaskRole::Blocker, 1) => {
                            "new task, blocking the selected one  (⏎)".to_string()
                        }
                        (false, NewTaskRole::Blocker, n) => {
                            format!("new task, blocking {n} selected  (⏎)")
                        }
                        (false, NewTaskRole::Subtask, 1) => {
                            "new subtask of the selected one  (⏎)".to_string()
                        }
                        (false, NewTaskRole::Subtask, _) => {
                            "select a single task to nest under  (t to switch)".to_string()
                        }
                    },
                    value: "{draft}",
                    onmounted: move |e| onmount.call(e.data()),
                    onclick: move |e: Event<MouseData>| e.stop_propagation(),
                    oninput: move |e| ondraft.call(e.value()),
                    // Every key is swallowed here so canvas shortcuts cannot
                    // fire mid-word — `q`, `g` and `?` must type as characters
                    // while the field has focus.
                    onkeydown: move |e: Event<KeyboardData>| {
                        e.stop_propagation();
                        match e.key() {
                            Key::Enter => {
                                e.prevent_default();
                                // Focus stays put so tasks can be dumped one
                                // after another without reaching for the mouse.
                                oncommit.call(());
                            }
                            // The field is one line, so the vertical arrows are
                            // free for the picker. Tab as well, since it would
                            // otherwise take focus out of the field entirely.
                            Key::ArrowDown | Key::Tab => {
                                e.prevent_default();
                                onnavigate.call(1);
                            }
                            Key::ArrowUp => {
                                e.prevent_default();
                                onnavigate.call(-1);
                            }
                            Key::Escape => {
                                e.prevent_default();
                                // Step out of the picker first: esc closes the
                                // topmost thing, and a highlight in the list is
                                // the topmost thing here. A second esc then
                                // stops typing, as it always did.
                                if picked > 0 {
                                    onpick.call(0);
                                } else {
                                    oncancel.call(());
                                }
                            }
                            _ => {}
                        }
                    },
                }

                if !suggestions.is_empty() {
                    div { class: "suggest",
                        div {
                            class: if picked == 0 { "suggest-row chosen" } else { "suggest-row" },
                            onclick: move |_| {
                                onpick.call(0);
                                oncommit.call(());
                            },
                            span { class: "suggest-verb new", "create" }
                            span { class: "suggest-title", "“{draft}”" }
                            if picked == 0 {
                                span { class: "suggest-hint", "⏎" }
                            }
                        }
                        for (n, row) in suggestions.iter().enumerate() {
                            div {
                                class: if picked == n + 1 { "suggest-row chosen" } else { "suggest-row" },
                                onclick: move |_| {
                                    onpick.call(n + 1);
                                    oncommit.call(());
                                },
                                span {
                                    class: if row.refusal.is_some() { "suggest-verb barred" } else { "suggest-verb" },
                                    "{row.verb}"
                                }
                                span { class: "suggest-title", "{row.title}" }
                                if let Some(status) = &row.status {
                                    span { class: "suggest-status", "{status}" }
                                }
                                span { class: "suggest-where", "{row.where_it_lives}" }
                            }
                            // Only under the highlighted row: six reasons at
                            // once is a wall, and only one of them is about the
                            // row you are actually on.
                            if picked == n + 1 && let Some(why) = &row.refusal {
                                div { class: "suggest-why", "{why}" }
                            }
                        }
                        div { class: "suggest-foot", "↑↓ or tab to pick · ⏎ takes it · esc back to create" }
                    }
                }
                }
                button {
                    class: "chip act",
                    disabled: !can_group,
                    onclick: move |_| ongroup.call(()),
                    "group (g)"
                }
                button {
                    class: "chip act",
                    disabled: undo_depth == 0,
                    onclick: move |_| onundo.call(()),
                    "undo ({undo_depth})"
                }
                // The instructions moved into the pane, so this is the only
                // remaining signpost to them.
                button {
                    class: "chip act",
                    onclick: move |_| onhelp.call(()),
                    "? keys"
                }
            }
            div { class: "chips",
                span { class: "chip actionable", "{stats.actionable} actionable" }
                span { class: "chip stalled", "{stats.stalled} stalled" }
                button {
                    class: if only_actionable { "chip filter on" } else { "chip filter" },
                    onclick: move |_| onactionable.call(()),
                    if only_actionable { "◐ actionable only" } else { "◯ all tasks" }
                }
                button {
                    class: if hiding_completed { "chip filter on" } else { "chip filter" },
                    onclick: move |_| oncompleted.call(()),
                    if hiding_completed { "◐ completed hidden" } else { "◯ completed shown" }
                }
                button {
                    class: if searching.is_some() { "chip filter on" } else { "chip filter" },
                    onclick: move |_| onsearch.call(()),
                    {match searching {
                        Some(1) => "◐ 1 match".to_string(),
                        Some(n) => format!("◐ {n} matches"),
                        None => "◯ no search".to_string(),
                    }}
                }
                if stats.review > 0 {
                    span { class: "chip review", "{stats.review} needs review" }
                }
                span { class: "chip", "{stats.orphans} orphaned" }
                span { class: "chip", "{stats.rootless} rootless" }
                if selected > 0 {
                    span { class: "chip sel", "{selected} selected" }
                }
                // A slider rather than a readout: the number was already here,
                // and dragging it is the one zoom control that does not need a
                // pointer over the canvas or a keystroke to be remembered.
                span { class: "chip zoomer",
                    input {
                        r#type: "range",
                        min: "20",
                        max: "300",
                        step: "5",
                        value: "{(zoom * 100.0) as i64}",
                        oninput: move |e| {
                            if let Ok(percent) = e.value().parse::<f64>() {
                                onzoom.call(percent / 100.0);
                            }
                        },
                    }
                    span { class: "zoomer-value", "{(zoom * 100.0) as i64}%" }
                }
                button {
                    class: "chip toggle",
                    onclick: move |_| onmode.call(()),
                    "plan mode (m)"
                }
                button {
                    class: "chip toggle",
                    onclick: move |_| onrole.call(()),
                    "{role.label()} (t)"
                }
                button {
                    class: "chip toggle",
                    onclick: move |_| oncycle.call(()),
                    "{gesture.label()} (l)"
                }
                button {
                    class: "chip toggle",
                    onclick: move |_| onflow.call(()),
                    // The key lives here rather than in `Flow::label`:
                    // `dagdo-layout` describes a layout direction and has no
                    // business knowing which key this app binds to it.
                    "{flow.label()} (r)"
                }
                button { class: "chip act", onclick: move |_| onfit.call(()), "fit (f)" }
            }
        }
    }
}

#[component]
fn ConfirmCompletion(
    title: String,
    subtasks: Vec<String>,
    rows: Vec<(String, Vec<String>)>,
    dropping: usize,
    onconfirm: EventHandler<()>,
    oncancel: EventHandler<()>,
) -> Element {
    let deps = if dropping == 1 { "dependency" } else { "dependencies" };
    rsx! {
        div { class: "scrim", onclick: move |_| oncancel.call(()),
            div {
                class: "dialog",
                // Clicks inside must not reach the scrim, which dismisses.
                onclick: move |e: Event<MouseData>| e.stop_propagation(),

                div { class: "dialog-head", "{title}" }
                div { class: "dialog-body",
                    if !subtasks.is_empty() {
                        div { class: "dialog-section", "unfinished subtasks — these will close too" }
                        for name in subtasks.iter() {
                            div { class: "blocked-row",
                                div { class: "blocked-task", "{name}" }
                            }
                        }
                    }
                    if !rows.is_empty() {
                        div { class: "dialog-section", "still waiting on something" }
                        for (task, blockers) in rows.iter() {
                            div { class: "blocked-row",
                                div { class: "blocked-task", "{task}" }
                                div { class: "blocked-by",
                                    "waiting on "
                                    for (i, b) in blockers.iter().enumerate() {
                                        if i > 0 { span { ", " } }
                                        span { class: "blocker", "{b}" }
                                    }
                                }
                            }
                        }
                    }
                }
                div { class: "dialog-note",
                    if dropping > 0 {
                        "Finishing this says the wait was not real, so the {dropping} {deps} above will be removed. "
                    }
                    "One undo reverses all of it."
                }
                div { class: "dialog-actions",
                    button { class: "btn", onclick: move |_| oncancel.call(()), "Cancel" }
                    button { class: "btn primary", autofocus: true,
                        onclick: move |_| onconfirm.call(()), "Complete" }
                }
            }
        }
    }
}

#[component]
fn FeedbackSheet(
    text: String,
    kind: crate::feedback::Kind,
    target: String,
    onedit: EventHandler<String>,
    onkind: EventHandler<crate::feedback::Kind>,
    onclose: EventHandler<()>,
    onsend: EventHandler<()>,
) -> Element {
    use crate::feedback::Kind;
    rsx! {
        div { class: "scrim", onclick: move |_| onclose.call(()),
            div {
                class: "dialog",
                onclick: move |e: Event<MouseData>| e.stop_propagation(),
                // ⇥ picks the kind rather than walking the focus ring. Caught
                // here as well as in the textarea because a click on a chip
                // leaves focus on that chip, and the textarea's keydown — which
                // stops everything — never sees it.
                onkeydown: move |e: Event<KeyboardData>| {
                    if e.key() == Key::Tab {
                        e.prevent_default();
                        onkind.call(kind.toggled());
                    }
                },

                div { class: "dialog-head", "Send feedback" }
                div { class: "row",
                    for option in [Kind::Bug, Kind::Idea] {
                        button {
                            class: if option == kind { "chip act picked" } else { "chip act" },
                            onclick: move |_| onkind.call(option),
                            "{option.label()}"
                        }
                    }
                }
                textarea {
                    class: "paste short",
                    autofocus: true,
                    placeholder: match kind {
                        Kind::Bug => "what happened, and what you expected instead",
                        Kind::Idea => "what would make this better",
                    },
                    value: "{text}",
                    oninput: move |e| onedit.call(e.value()),
                    onkeydown: move |e: Event<KeyboardData>| {
                        // Swallow everything: canvas shortcuts must not fire
                        // while typing a report about them.
                        e.stop_propagation();
                        let m = e.modifiers();
                        if e.key() == Key::Enter && (m.ctrl() || m.meta()) {
                            e.prevent_default();
                            onsend.call(());
                        }
                        // Switching kind mid-sentence is the common case — you
                        // start describing something and realise it is a bug,
                        // not an idea — so ⇥ must reach this without leaving the
                        // field or touching the mouse.
                        if e.key() == Key::Tab {
                            e.prevent_default();
                            onkind.call(kind.toggled());
                        }
                    },
                }
                div { class: "dialog-note", "appended to {target}" }
                div { class: "dialog-actions",
                    button { class: "btn", onclick: move |_| onclose.call(()), "Cancel" }
                    button { class: "btn primary", onclick: move |_| onsend.call(()),
                        "Send  ⌘⏎" }
                }
            }
        }
    }
}

#[component]
fn ImportSheet(
    text: String,
    note: String,
    onedit: EventHandler<String>,
    onclose: EventHandler<()>,
    onimport: EventHandler<()>,
) -> Element {
    rsx! {
        div { class: "scrim", onclick: move |_| onclose.call(()),
            div {
                class: "dialog wide",
                onclick: move |e: Event<MouseData>| e.stop_propagation(),

                div { class: "dialog-head", "Paste tasks" }
                div { class: "dialog-note",
                    "Indent for subtasks · [x] done, [-] dropped · @after(a, b) for dependencies · "
                    "{{#label}} to name one · other lines ignored. JSONL works too."
                }
                textarea {
                    class: "paste",
                    autofocus: true,
                    spellcheck: false,
                    placeholder: "- [ ] ship v1\n  - [x] design schema {{#schema}}\n  - [ ] build API @after(#schema)",
                    value: "{text}",
                    oninput: move |e| onedit.call(e.value()),
                    // Typing must not reach the canvas shortcuts.
                    onkeydown: move |e: Event<KeyboardData>| {
                        e.stop_propagation();
                        let m = e.modifiers();
                        if e.key() == Key::Enter && (m.ctrl() || m.meta()) {
                            e.prevent_default();
                            onimport.call(());
                        }
                    },
                }
                if !note.is_empty() {
                    div { class: "import-note", "{note}" }
                }
                div { class: "dialog-actions",
                    button { class: "btn", onclick: move |_| onclose.call(()), "Close" }
                    button { class: "btn primary", onclick: move |_| onimport.call(()),
                        "Import  ⌘⏎" }
                }
            }
        }
    }
}

#[component]
fn DetailsPane(
    task: Option<Details>,
    others: Vec<String>,
    /// The draft title while renaming; `None` when not editing.
    editing: Option<String>,
    /// The draft link while editing one; `None` when not editing.
    linking: Option<String>,
    onmount: EventHandler<std::rc::Rc<MountedData>>,
    onedit: EventHandler<String>,
    onsave: EventHandler<()>,
    oncancel: EventHandler<()>,
    onopen: EventHandler<()>,
    onlinkopen: EventHandler<()>,
    onlinkmount: EventHandler<std::rc::Rc<MountedData>>,
    onlinkedit: EventHandler<String>,
    onlinksave: EventHandler<()>,
    onlinkcancel: EventHandler<()>,
) -> Element {
    rsx! {
        div { class: "pane details",
            div { class: "pane-head", "selected" }

            if let Some(d) = task {
                if let Some(draft) = editing {
                    input {
                        class: "detail-edit",
                        r#type: "text",
                        value: "{draft}",
                        onmounted: move |e| onmount.call(e.data()),
                        oninput: move |e| onedit.call(e.value()),
                        // Swallowed for the same reason as the capture field:
                        // every shortcut is a letter, and this is a name.
                        onkeydown: move |e: Event<KeyboardData>| {
                            e.stop_propagation();
                            match e.key() {
                                Key::Enter => {
                                    e.prevent_default();
                                    onsave.call(());
                                }
                                Key::Escape => {
                                    e.prevent_default();
                                    oncancel.call(());
                                }
                                _ => {}
                            }
                        },
                    }
                } else {
                    div { class: "detail-title", "{d.title}" }
                }
                div { class: "detail-state",
                    span { class: match d.state {
                            NodeState::Actionable => "tag good",
                            NodeState::Stalled => "tag warn",
                            NodeState::NeedsReview => "tag bad",
                            _ => "tag",
                        },
                        {match d.state {
                            NodeState::Actionable => "actionable now",
                            NodeState::Stalled => "waiting on something",
                            NodeState::NeedsReview => "needs review",
                            NodeState::Done => match d.status {
                                Status::Dropped => "dropped",
                                _ => "done",
                            },
                            NodeState::Container => "in progress",
                            NodeState::Idle => "open",
                        }}
                    }
                }

                // Only here, never on the node: a box has room for one thing,
                // and that is the title.
                div { class: "pane-group", "link" }
                if let Some(draft) = linking {
                    input {
                        class: "detail-edit link",
                        r#type: "text",
                        placeholder: "paste a URL, or empty it to remove the link",
                        value: "{draft}",
                        onmounted: move |e| onlinkmount.call(e.data()),
                        oninput: move |e| onlinkedit.call(e.value()),
                        onkeydown: move |e: Event<KeyboardData>| {
                            e.stop_propagation();
                            match e.key() {
                                Key::Enter => {
                                    e.prevent_default();
                                    onlinksave.call(());
                                }
                                Key::Escape => {
                                    e.prevent_default();
                                    onlinkcancel.call(());
                                }
                                _ => {}
                            }
                        },
                    }
                } else {
                    // What `o` would open, which is not always what is stored:
                    // a task named after a URL is openable without anyone having
                    // filled the field in.
                    if let Some(url) = &d.open_link {
                        button {
                            class: "detail-link",
                            title: "{url}",
                            onclick: move |_| onopen.call(()),
                            "↗  open in browser  (o)"
                        }
                        // Shown as text, not only behind a key: the point of
                        // keeping a link is being able to tell where it goes.
                        div { class: "detail-url", "{url}" }
                        if d.url.is_none() {
                            // Nothing is stored, so "change it" below would open
                            // an empty field. Say where this came from instead of
                            // letting it look like a saved link.
                            div { class: "detail-line dim", "read off the task name" }
                        }
                    }
                    if let Some(why) = &d.link_refusal {
                        // An imported task, whether or not the tracker gave a
                        // URL. The field is still not ours to fill in.
                        div { class: "detail-line dim", "{why}" }
                    } else if d.url.is_some() {
                        button {
                            class: "detail-linkedit",
                            onclick: move |_| onlinkopen.call(()),
                            "change it  (O)"
                        }
                    } else {
                        button {
                            class: "detail-linkedit",
                            onclick: move |_| onlinkopen.call(()),
                            "＋ add a link  (O)"
                        }
                    }
                }

                // Ahead of the structure: the graph is right and the tracker
                // disagrees, which is not something to scroll past.
                if let Some(why) = d.sync_error {
                    div { class: "pane-group", "not synced" }
                    div { class: "detail-error", "{why}" }
                    div { class: "detail-line dim",
                        "kept locally — the next sync tries again"
                    }
                }

                if !d.path.is_empty() {
                    div { class: "pane-group", "inside" }
                    div { class: "detail-path", {d.path.join("  ›  ")} }
                }

                if d.subtasks_total > 0 {
                    div { class: "pane-group", "subtasks" }
                    div { class: "detail-line",
                        "{d.subtasks_done} of {d.subtasks_total} done"
                    }
                }

                if !d.blockers.is_empty() {
                    div { class: "pane-group", "waiting on" }
                    for (name, open) in d.blockers.iter() {
                        div { class: if *open { "detail-line pending" } else { "detail-line settled" },
                            {if *open { "○ " } else { "✓ " }}
                            "{name}"
                        }
                    }
                }

                if !d.blocking.is_empty() {
                    div { class: "pane-group", "holding up" }
                    for name in d.blocking.iter() {
                        div { class: "detail-line", "{name}" }
                    }
                }
            } else if !others.is_empty() {
                div { class: "detail-title", "{others.len()} tasks" }
                for name in others.iter().take(8) {
                    div { class: "detail-line", "{name}" }
                }
                if others.len() > 8 {
                    div { class: "detail-line settled", "and {others.len() - 8} more" }
                }
            } else {
                div { class: "detail-empty", "click a task to see its details" }
            }
        }
    }
}

/// Focus Mode: one task, filling the window, with only as much around it as
/// says why it matters. Everything else is Plan Mode's job.
#[component]
fn FocusView(
    task: Details,
    ondone: EventHandler<()>,
    onopen: EventHandler<String>,
    onleave: EventHandler<()>,
    onhandback: EventHandler<()>,
    /// The new task being named, if one is.
    adding: Option<(NewTaskRole, String)>,
    onadd: EventHandler<NewTaskRole>,
    onaddedit: EventHandler<String>,
    onaddsave: EventHandler<()>,
    onaddcancel: EventHandler<()>,
) -> Element {
    let link = task.open_link.clone();
    let path = task.path.join(" › ");
    rsx! {
        // The view sits outside the focusable root, so any click in it would
        // otherwise cost the keyboard.
        div { class: "focus-view", onclick: move |_| onhandback.call(()),
            div { class: "focus-card",
                div { class: "focus-motto", "Do One Thing at a Time" }
                if !task.path.is_empty() {
                    div { class: "focus-path", "{path}" }
                }
                div { class: "focus-title", "{task.title}" }
                if !task.notes.is_empty() {
                    div { class: "focus-notes", "{task.notes}" }
                }
                if let Some(url) = link {
                    button {
                        class: "detail-link",
                        onclick: move |_| onopen.call(url.clone()),
                        "↗ {url}"
                    }
                }
                if !task.blocking.is_empty() {
                    div { class: "dialog-section", "finishing this unblocks" }
                    for name in task.blocking.iter() {
                        div { class: "focus-context", "{name}" }
                    }
                }
                if let Some((parent, done, total)) = task.siblings.clone() {
                    div { class: "dialog-section", "part of" }
                    div { class: "focus-context", "{parent} — {done} of {total} done" }
                }
                if let Some((role, draft)) = adding {
                    input {
                        class: "detail-edit focus-add",
                        r#type: "text",
                        placeholder: match role {
                            NewTaskRole::Blocker => "a task that blocks this one — ⏎ adds it and focuses on it",
                            NewTaskRole::Subtask => "a subtask of this one — ⏎ adds it and focuses on it",
                        },
                        value: "{draft}",
                        // Focus is asked for here, not through the root's
                        // handle: the field only exists once this has rendered.
                        onmounted: move |e| {
                            let field = e.data();
                            spawn(async move {
                                let _ = field.set_focus(true).await;
                            });
                        },
                        // The view hands every click back to the canvas, which
                        // would take the keyboard out of the field.
                        onclick: move |e: Event<MouseData>| e.stop_propagation(),
                        oninput: move |e| onaddedit.call(e.value()),
                        onkeydown: move |e: Event<KeyboardData>| {
                            // Typing must not reach the Focus Mode keys.
                            e.stop_propagation();
                            match e.key() {
                                Key::Enter => {
                                    e.prevent_default();
                                    onaddsave.call(());
                                }
                                Key::Escape => {
                                    e.prevent_default();
                                    onaddcancel.call(());
                                }
                                _ => {}
                            }
                        },
                    }
                }
                div { class: "dialog-actions focus-actions",
                    button { class: "btn", onclick: move |_| onleave.call(()), "Plan Mode  m" }
                    button {
                        class: "btn",
                        onclick: move |e: Event<MouseData>| {
                            e.stop_propagation();
                            onadd.call(NewTaskRole::Blocker);
                        },
                        "＋ Blocker  b"
                    }
                    button {
                        class: "btn",
                        onclick: move |e: Event<MouseData>| {
                            e.stop_propagation();
                            onadd.call(NewTaskRole::Subtask);
                        },
                        "＋ Subtask  s"
                    }
                    button { class: "btn primary", onclick: move |_| ondone.call(()), "Done  ⏎" }
                    span { class: "focus-hint", "[ ] other tasks you can start here" }
                }
            }
        }
    }
}

/// Which task to focus on, when the one asked for cannot be started itself.
#[component]
fn FocusPicker(
    /// Title and where it lives, one per startable task.
    rows: Vec<(String, String)>,
    chosen: usize,
    onpick: EventHandler<usize>,
    oncancel: EventHandler<()>,
) -> Element {
    rsx! {
        div { class: "scrim", onclick: move |_| oncancel.call(()),
            div {
                class: "dialog focus-pick",
                onclick: move |e: Event<MouseData>| e.stop_propagation(),
                div { class: "dialog-head", "Which one will you do?" }
                div { class: "dialog-note",
                    "Focus Mode takes one task you can start now. These are the ones."
                }
                div { class: "dialog-body",
                    for (n, (title, place)) in rows.iter().enumerate() {
                        div {
                            class: if n == chosen { "dupe-row chosen" } else { "dupe-row" },
                            onclick: move |_| onpick.call(n),
                            div { "{title}" }
                            div { class: "dupe-where", "{place}" }
                        }
                    }
                }
                div { class: "dialog-note", "↑↓ or tab to move · ⏎ takes it · esc stays in Plan Mode" }
            }
        }
    }
}

#[component]
fn HelpPane(gesture: EdgeGesture, store_label: String) -> Element {
    // Grouped by what you are trying to do rather than by input device, since
    // the same drag means different things depending on where it ends.
    let sections: [(&str, Vec<(&str, &str)>); 4] = [
        (
            "capture",
            vec![
                ("q", "new task, related to the selection"),
                ("↑↓", "pick an existing task instead of creating one"),
                ("t", "whether that task blocks it or nests inside it"),
                ("e", "rename the selected task (not imported ones)"),
                ("o", "open the selected task's link — or its name, when that is one"),
                ("O", "add or change that link"),
                ("s", "fuzzy find by name"),
                ("!term", "exact, case-sensitive match"),
                ("i", "paste tasks in bulk"),
                ("⌘V", "the same, prefilled from the clipboard"),
                ("!", "send feedback — a bug or an idea"),
                ("y", "sync integrations now — asks before it lands"),
                ("k", "integration credentials"),
                ("⏎ / x", "complete / reopen selection — moves on to what it unlocked"),
                ("c", "show / hide completed"),
                ("a", "show only what is actionable"),
                ("m", "Focus Mode: one startable task, nothing else — m or esc comes back"),
                ("[ ] in Focus Mode", "previous / next startable task under the same parent"),
                ("b / s in Focus Mode", "new blocker / new subtask of this task, then focus on it"),
                ("click ○", "complete / reopen one task"),
                ("⏎", "create the task, stay focused"),
                ("esc", "leave the field, back to canvas"),
            ],
        ),
        (
            "structure",
            vec![
                ("drag into a box", "make it a subtask"),
                ("drag out of a parent", "one level out, and it blocks that parent"),
                ("drag past a linked task", "reverses that dependency"),
                (
                    match gesture {
                        EdgeGesture::HoverOut => "hover a box, pull out",
                        EdgeGesture::Ports => "drag an edge dot",
                    },
                    "create a dependency",
                ),
                ("l", "switch between those two ways of drawing one"),
                ("space", "fold the selection away / open it back up"),
                ("⇧space", "fold or open everything at this level and below"),
                ("double-click a parent", "the same, for one box"),
                (
                    "hover an arrow",
                    "✕ removes it · ⇄ turns it round · + adds a step in between",
                ),
                ("solid arrow", "a tracker owns it — change it there"),
            ],
        ),
        (
            "selection",
            vec![
                ("shift-drag canvas", "marquee select"),
                ("shift-click", "add or remove one"),
                ("g", "wrap selection in a new parent"),
                ("dd", "delete selection (ddd if unfinished)"),
            ],
        ),
        (
            "view",
            vec![
                ("drag canvas", "pan"),
                ("wheel", "zoom at pointer"),
                ("⌘+ / ⌘−", "zoom about the middle"),
                ("⌘0 / f", "fit everything on screen"),
                ("]", "go into the selected task"),
                ("[ / U / right-click", "come back up, landing where you were"),
                ("⇥ / ⇧⇥", "cycle the boxes at this level"),
                ("r", "flip flow → / ↓"),
                ("⌃Z / ⌘Z", "undo"),
                ("?", "toggle this pane"),
            ],
        ),
    ];

    rsx! {
        div { class: "pane",
            div { class: "pane-head", "keys & gestures" }
            for (heading, rows) in sections {
                div { class: "pane-group", "{heading}" }
                for (key, meaning) in rows {
                    div { class: "pane-row",
                        span { class: "key", "{key}" }
                        span { class: "meaning", "{meaning}" }
                    }
                }
            }
            div { class: "pane-group", "saving to" }
            div { class: "pane-path", "{store_label}" }

            div { class: "pane-note",
                "Nesting is containment — a box inside a box is a subtask, so no arrow is drawn. "
                "Dashed arrows are dependencies, dashed because they are local-only and never sync."
                br {}
                br {}
                "A dependency chain costs one rank per step and never wraps, so long chains run off "
                "the edge. Press f to reframe, or r to run the flow downward — boxes are much wider "
                "than they are tall, so a chain is roughly half as long that way."
                br {}
                br {}
                "A red box is finished but no longer adds up: something it waited on reopened, or it holds "
                "unfinished work. Reopening a blocker never reopens what came after it — finishing early "
                "may have been right, so it is flagged rather than overruled."
            }
        }
    }
}


const STYLE: &str = r#"
html, body { margin: 0; padding: 0; height: 100%; background: #0d0e13; overflow: hidden; }
* { font-family: ui-sans-serif, -apple-system, "SF Pro Text", system-ui, sans-serif; }

/* Full-bleed so client coordinates and SVG coordinates share an origin, which
   is what lets pointer-anchored zoom work without measuring the element. */
.canvas {
  position: fixed; inset: 0; width: 100vw; height: 100vh;
  background:
    radial-gradient(circle at 1px 1px, #1e2029 1px, transparent 0) 0 0 / 26px 26px,
    #0d0e13;
  cursor: grab;
}

/* Shift-click on a box was starting a native text selection instead of just
   selecting the box. Two things were wrong: WebKit — which is what wry renders
   with on macOS — needs the -webkit- prefix, and the rule has to reach the SVG
   <text> children rather than sitting on the container alone. */
.canvas,
.canvas *,
.hud,
.crumbs {
  -webkit-user-select: none;
  user-select: none;
  /* Stops a long press turning a label into a drag payload. */
  -webkit-user-drag: none;
}

/* Anything you type in has to stay selectable, or you cannot correct a typo. */
input,
textarea {
  -webkit-user-select: text;
  user-select: text;
}

/* Panes are for reading, so leave their text selectable — copying a task
   title out of the details pane is a reasonable thing to want. */
.pane,
.pane *,
.dialog,
.dialog * {
  -webkit-user-select: text;
  user-select: text;
}
.node { cursor: pointer; }
.node:hover rect { filter: brightness(1.22); }

/* Ports appear on hover rather than being tracked in state — CSS already knows
   which box the pointer is over. */
.port {
  fill: #60a5fa; stroke: #0d0e13; stroke-width: 1.5;
  opacity: 0; transition: opacity 120ms ease; cursor: crosshair;
}
.node:hover .port { opacity: 1; }
.check { cursor: pointer; }

/* The line itself is not a button any more — only the controls on it are. */
.edge { cursor: default; }
.edge-act { opacity: 0; transition: opacity 110ms ease; cursor: pointer; }
.edge-act text { font-weight: 700; pointer-events: none; }
.edge-act.delete circle { fill: #b91c1c; }
.edge-act.delete text { fill: #fecaca; }
.edge-act.insert circle { fill: #1d4ed8; }
.edge-act.insert text { fill: #dbeafe; }
/* Purple, the same colour the HUD gives the flow and role toggles: this button
   changes a direction rather than adding or removing anything. */
.edge-act.reverse circle { fill: #6d28d9; }
.edge-act.reverse text { fill: #e9d5ff; }
.edge:hover .edge-act { opacity: 1; }
/* Confirms the aim before the click, since one of these two is destructive. */
.edge-act:hover circle { stroke: #e6e8ef; stroke-width: 1.5; }
.edge:hover .edge-line { stroke: #f87171; }
/* No affordance at all on something this app cannot change. */
.edge.locked { cursor: not-allowed; }
.edge.locked:hover .edge-act { opacity: 0; }
.edge.locked .edge-act { pointer-events: none; }
.edge.locked:hover .edge-line { stroke: #9aa1b3; }
.check:hover circle { stroke: #34d399; }
.port:hover { fill: #93c5fd; }

.hud {
  position: fixed; top: 0; left: 0; right: 0;
  padding: 12px 16px;
  pointer-events: none;
  background: linear-gradient(#0d0e13f2, #0d0e1300);
  color: #e6e8ef;
}
/* Deliberately not called `.root`. It was, and the breadcrumb's `crumb root`
   button picked up `inset: 0` from it, stretched to the whole viewport and —
   with the pill radius from `.crumb` — rendered as a giant circle over the
   entire screen. One global stylesheet means generic class names collide. */
.app-root {
  /* Must fill the viewport, not just wrap its children: everything inside is
     position:fixed, so without this the element measures zero high and
     fit-to-view has no idea how much room it has. */
  position: fixed; inset: 0;
  outline: none;
}
.row { display: flex; align-items: center; gap: 10px; }
.title { font-size: 13px; font-weight: 640; letter-spacing: 0.02em; }

/* The flex basis lives on the wrapper so the picker below can be anchored to
   the field's own width rather than the whole HUD's. */
.capture-wrap { position: relative; flex: 0 1 300px; }
.capture-wrap .capture { flex: none; width: 100%; box-sizing: border-box; }

/* Absolute so appearing and disappearing between keystrokes cannot push the
   chips row up and down while you type. */
.suggest {
  position: absolute; top: calc(100% + 5px); left: 0; right: 0; z-index: 6;
  pointer-events: auto;
  padding: 4px; box-sizing: border-box;
  background: #14161d; border: 1px solid #333a4d; border-radius: 8px;
  box-shadow: 0 14px 40px #000000a0;
}
.suggest-row {
  display: flex; align-items: baseline; gap: 7px;
  padding: 4px 7px; border-radius: 5px; cursor: pointer;
  border: 1px solid transparent;
}
.suggest-row:hover { background: #1b1f29; }
.suggest-row.chosen { background: #1b2136; border-color: #4f7cff; }
.suggest-verb {
  flex: 0 0 auto; min-width: 44px;
  font-family: ui-monospace, "SF Mono", monospace; font-size: 9px;
  color: #93c5fd; text-transform: uppercase; letter-spacing: 0.05em;
}
.suggest-verb.new { color: #86efac; }
/* Dimmed rather than hidden: the row still says the task exists, which is worth
   knowing even when it cannot be linked from here. */
.suggest-verb.barred { color: #6d7080; text-decoration: line-through; }
.suggest-title {
  flex: 0 1 auto; font-size: 11.5px; color: #e6e8ef;
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
}
.suggest-status {
  flex: none; font-size: 8.5px; padding: 1px 6px; border-radius: 999px;
  color: #8b91a3; background: #23262f; text-transform: uppercase;
  letter-spacing: 0.06em;
}
.suggest-where {
  flex: 1 1 auto; text-align: right; font-size: 9.5px; color: #6d7080;
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
}
.suggest-hint {
  flex: none; font-family: ui-monospace, "SF Mono", monospace;
  font-size: 9.5px; color: #93c5fd;
}
.suggest-why {
  margin: 0 7px 3px; padding: 4px 7px; border-radius: 5px;
  font-size: 9.5px; line-height: 1.45; color: #fca5a5;
  background: #2e1618; border: 1px solid #6b2626;
}
.suggest-foot {
  margin-top: 3px; padding: 4px 7px 1px;
  border-top: 1px solid #23262f;
  font-size: 9px; color: #565b6b; letter-spacing: 0.02em;
}

.capture {
  pointer-events: auto;
  flex: 0 1 300px;
  padding: 5px 10px;
  font-size: 12px;
  color: #e6e8ef;
  background: #14161d;
  border: 1px solid #2c3040;
  border-radius: 7px;
  outline: none;
}
.capture:focus { border-color: #4d7ec8; background: #171a23; }
.capture::placeholder { color: #565b6b; }
.crumbs {
  position: fixed; top: 96px; left: 16px;
  display: flex; align-items: center; gap: 6px; flex-wrap: wrap;
  max-width: 60vw;
  pointer-events: auto;
  z-index: 4;
}
.crumb {
  font: inherit; font-size: 11px; cursor: pointer;
  padding: 3px 9px; border-radius: 999px;
  color: #c084fc; background: #221a33; border: 1px solid #43306b;
}
.crumb:hover { background: #2c2142; color: #ddb8ff; }
.crumb-all { color: #8b91a3; background: #1b1d26; border-color: #2c3040; }
.crumb-sep { font-size: 11px; color: #565b6b; }
.crumb-hint { font-size: 9.5px; color: #565b6b; margin-left: 4px; }

.search-bar {
  position: fixed; top: 12px; left: 50%; transform: translateX(-50%);
  display: flex; align-items: center; gap: 7px;
  padding: 5px 8px 5px 11px;
  background: #14161df2; border: 1px solid #3b6098; border-radius: 9px;
  box-shadow: 0 8px 26px #00000070;
  pointer-events: auto;
  z-index: 5;
}
.search-icon { font-size: 13px; color: #93c5fd; }
.search-mode {
  font-size: 9.5px; letter-spacing: 0.04em; white-space: nowrap;
  padding: 2px 7px; border-radius: 999px;
  color: #fcd34d; background: #2a2214; border: 1px solid #6b5326;
}
.search-input {
  width: 300px; font: inherit; font-size: 12px;
  color: #e6e8ef; background: transparent; border: none; outline: none;
}
.search-input::placeholder { color: #565b6b; }
.search-clear {
  font: inherit; font-size: 11px; cursor: pointer;
  color: #8b91a3; background: transparent; border: none; padding: 2px 4px;
}
.search-clear:hover { color: #e6e8ef; }

.capture.grouping { border-color: #7c4dc8; background: #1c1728; }

/* Covers the canvas and the HUD. Dialogs and the toast still sit above it. */
.focus-view {
  position: fixed; inset: 0; z-index: 8;
  display: flex; align-items: center; justify-content: center;
  background: #0d0e13;
}
.focus-card { width: min(1100px, calc(100vw - 80px)); max-height: calc(100vh - 80px); overflow-y: auto; color: #e6e8ef; }
.focus-motto {
  font-size: 10px; color: #6ee7b7; text-transform: uppercase;
  letter-spacing: 0.14em; margin-bottom: 26px;
}
.focus-path { font-size: 12px; color: #6d7080; margin-bottom: 8px; }
.focus-title { font-size: 30px; font-weight: 640; line-height: 1.25; margin-bottom: 16px; }
.focus-notes { font-size: 13px; line-height: 1.6; color: #aeb4c4; white-space: pre-wrap; margin-bottom: 16px; }
.focus-view .dialog-section { margin-top: 18px; }
.focus-context { font-size: 12px; color: #aeb4c4; padding: 2px 0; }
.focus-actions { margin-top: 30px; justify-content: flex-start; align-items: center; }
.detail-edit.focus-add { width: 100%; box-sizing: border-box; margin-top: 22px; font-size: 14px; padding: 8px 10px; }
.focus-hint { font-size: 11px; color: #6d7080; margin-left: 8px; }

.toast {
  z-index: 9;
  position: fixed; left: 16px; bottom: 16px; max-width: 420px;
  padding: 9px 13px; border-radius: 9px; cursor: pointer;
  font-size: 11px; line-height: 1.5;
  color: #d6ffe9; background: #16302680; border: 1px solid #2c8060;
  backdrop-filter: blur(6px);
  pointer-events: auto;
}
.toast:hover { background: #1a3a2c; }
.toast.persistent { bottom: 62px; cursor: default; }
.toast.danger {
  color: #fca5a5; background: #2e1618f2; border-color: #6b2626;
}
.toast.danger:hover { background: #3a1c1e; }

.pane {
  position: fixed; right: 16px; bottom: 16px; width: 310px;
  padding: 13px 15px;
  background: #12141bf7;
  border: 1px solid #2c3040;
  border-radius: 10px;
  color: #c3c8d6;
  box-shadow: 0 10px 34px #00000070;
  /* The keys pane grows upward from the bottom and the details pane comes down
     from the top, both on the right. This leaves room for the details pane's
     40vh below the HUD, so a long key list scrolls instead of running up off
     the top of the screen. Overridden below by the panes that own their own
     height. */
  max-height: calc(60vh - 124px);
  overflow-y: auto;
}
.cred-row {
  padding: 10px 12px; margin-bottom: 7px; cursor: pointer;
  background: #191c25; border: 1px solid #2a2f3e; border-radius: 8px;
}
.cred-row.on { border-color: #3b6098; background: #1a1f2c; }
.cred-head { display: flex; align-items: center; gap: 9px; }
.cred-name { font-size: 12px; color: #e6e8ef; }
.cred-input { width: 100%; margin-top: 9px; box-sizing: border-box; }
.cred-note { margin-top: 7px; font-size: 10px; line-height: 1.5; color: #6d7080; }

.pane.details { top: 96px; bottom: auto; max-height: 40vh; overflow-y: auto; }
/* Left, opposite the help and details panes, so it never covers them and is not
   somewhere the eye already goes for something else. */
.pane.unsynced {
  left: 16px; right: auto; bottom: 16px; width: 320px;
  max-height: 44vh; overflow-y: auto;
  border-color: #6b2626; background: #17121af7;
}
.pane.unsynced .pane-head { color: #fca5a5; }
.unsynced-note {
  font-size: 10px; line-height: 1.5; color: #8b91a3; margin-bottom: 4px;
}
.unsynced-status {
  font-size: 9.5px; color: #fbbf24; margin: 7px 0 3px;
  text-transform: uppercase; letter-spacing: 0.06em;
}
.unsynced-row { margin-bottom: 6px; }
.unsynced-link {
  display: block; width: 100%; text-align: left; cursor: pointer;
  font: inherit; font-size: 11px; color: #8fb0ff;
  background: #1a2033; border: 1px solid #2c3654;
  border-radius: 5px; padding: 4px 8px;
}
.unsynced-link:hover { background: #212a44; color: #b5cbff; }
.unsynced-link.plain { color: #aeb4c4; background: #191c25; border-color: #2a2f3e; }
.unsynced-why {
  font-size: 9.5px; line-height: 1.45; color: #6d7080; padding: 3px 8px 0;
}
.detail-title { font-size: 13px; color: #e6e8ef; line-height: 1.35; margin-bottom: 7px; }
.detail-state { margin-bottom: 2px; }
.tag {
  font-size: 10px; padding: 2px 7px; border-radius: 999px;
  background: #1b1d26; color: #aeb4c4; border: 1px solid #2c3040;
}
.tag.good { background: #123528; color: #6ee7b7; border-color: #1f5e46; }
.tag.warn { background: #2c2214; color: #fbbf24; border-color: #5c4514; }
.tag.bad { background: #2e1618; color: #fca5a5; border-color: #6b2626; }
.detail-path { font-size: 10.5px; color: #8b91a3; line-height: 1.5; }
.detail-line { font-size: 11px; color: #c3c8d6; line-height: 1.6; }
.detail-line.pending { color: #fbbf24; }
.detail-line.settled { color: #6d7080; }
.detail-line.dim { color: #6d7080; }
.detail-error { font-size: 11px; color: #fca5a5; line-height: 1.5; }
.detail-link {
  display: block; width: 100%; text-align: left;
  background: #1a2033; color: #8fb0ff; font: inherit; font-size: 11px;
  border: 1px solid #2c3654; border-radius: 5px; padding: 5px 8px; cursor: pointer;
}
.detail-link:hover { background: #212a44; color: #b5cbff; }
.detail-edit {
  width: 100%; box-sizing: border-box; margin-bottom: 7px;
  background: #12141c; color: #e6e8ef; font: inherit; font-size: 13px;
  border: 1px solid #4f7cff; border-radius: 5px; padding: 5px 7px;
}
.detail-edit:focus { outline: none; border-color: #6f95ff; }
/* Smaller and monospaced: a URL is read character by character when checking it,
   not skimmed like a title. */
.detail-edit.link {
  font-family: ui-monospace, "SF Mono", monospace; font-size: 11px;
}
.detail-edit.link::placeholder { color: #4a4f5e; }
/* Wraps rather than ellipsising: a truncated link cannot be checked, and this is
   the one place the whole thing is meant to be legible. */
.detail-url {
  margin: 5px 0 6px;
  font-family: ui-monospace, "SF Mono", monospace; font-size: 9.5px;
  line-height: 1.5; color: #6d7080; word-break: break-all;
}
.detail-linkedit {
  background: none; color: #8b91a3; font: inherit; font-size: 10.5px;
  border: 1px dashed #333a4d; border-radius: 5px;
  padding: 4px 8px; cursor: pointer; width: 100%; text-align: left;
}
.detail-linkedit:hover { color: #e6e8ef; border-color: #4f7cff; background: #171a23; }
.chip.zoomer { display: inline-flex; align-items: center; gap: 6px; padding-right: 8px; }
.chip.zoomer input[type="range"] {
  -webkit-appearance: none; appearance: none;
  width: 74px; height: 3px; margin: 0;
  background: #3a3f52; border-radius: 2px; cursor: pointer;
}
.chip.zoomer input[type="range"]::-webkit-slider-thumb {
  -webkit-appearance: none; appearance: none;
  width: 11px; height: 11px; border-radius: 50%;
  background: #8b91a3; border: none; cursor: pointer;
}
.chip.zoomer input[type="range"]:hover::-webkit-slider-thumb { background: #c3c8d6; }
/* Fixed width so the row does not jitter as the number changes. */
.zoomer-value { min-width: 30px; text-align: right; color: #8b91a3; }
.detail-empty { font-size: 11px; color: #6d7080; }

.pane-head {
  font-size: 11px; font-weight: 640; color: #e6e8ef;
  text-transform: uppercase; letter-spacing: 0.07em; margin-bottom: 9px;
}
.pane-group {
  font-size: 9.5px; color: #6d7080; text-transform: uppercase;
  letter-spacing: 0.09em; margin: 10px 0 4px;
}
.pane-row { display: flex; gap: 9px; align-items: baseline; font-size: 11px; padding: 1.5px 0; }
.key {
  flex: 0 0 auto; min-width: 34px;
  font-family: ui-monospace, "SF Mono", monospace; font-size: 10px;
  color: #93c5fd; background: #182031; border: 1px solid #26334d;
  border-radius: 4px; padding: 1px 5px; text-align: center;
}
.meaning { color: #aeb4c4; }
.scrim {
  position: fixed; inset: 0; z-index: 10;
  display: flex; align-items: center; justify-content: center;
  background: #05060acc;
}
.dialog {
  width: 400px; padding: 18px 20px;
  background: #14161d; border: 1px solid #333a4d; border-radius: 12px;
  box-shadow: 0 20px 60px #000000a0;
  color: #e6e8ef;
}
.dialog-head { font-size: 14px; font-weight: 640; margin-bottom: 12px; }
.dialog-body { max-height: 260px; overflow-y: auto; }
.dialog-section {
  font-size: 9.5px; color: #6d7080; text-transform: uppercase;
  letter-spacing: 0.08em; margin: 4px 0 6px;
}
.blocked-row {
  padding: 7px 10px; margin-bottom: 6px;
  background: #191c25; border: 1px solid #2a2f3e; border-radius: 7px;
}
.dupe-row {
  display: flex; align-items: baseline; justify-content: space-between; gap: 9px;
  padding: 7px 10px; margin-bottom: 6px; cursor: pointer;
  background: #191c25; border: 1px solid #2a2f3e; border-radius: 7px;
}
.dupe-row:hover { border-color: #3a4258; }
.dupe-row.chosen { border-color: #4f7cff; background: #1b2136; }
.dupe-where { font-size: 11.5px; color: #e6e8ef; }
.dupe-status {
  font-size: 9.5px; padding: 2px 7px; border-radius: 999px;
  color: #8b91a3; background: #23262f; text-transform: uppercase;
  letter-spacing: 0.06em; flex: none;
}
.sync-row {
  display: flex; align-items: baseline; gap: 9px;
  padding: 6px 10px; margin-bottom: 5px;
  background: #191c25; border: 1px solid #2a2f3e; border-radius: 7px;
}
/* Struck through and dimmed rather than removed: the row has to stay put so
   the X can put it back, and so the list does not reflow under the pointer. */
.sync-row.excluded { opacity: 0.42; }
.sync-row.excluded .sync-title { text-decoration: line-through; }
.sync-x {
  font: inherit; font-size: 10px; line-height: 1; cursor: pointer; flex: none;
  width: 20px; height: 20px; padding: 0; border-radius: 5px;
  color: #8b91a3; background: #23262f; border: 1px solid #333a4d;
}
.sync-x:hover { color: #fca5a5; border-color: #6b2626; background: #2e1618; }
.sync-row.excluded .sync-x:hover { color: #86efac; border-color: #2c8060; background: #16251d; }
.sync-what {
  flex: 0 0 auto; min-width: 86px;
  font-family: ui-monospace, "SF Mono", monospace; font-size: 9.5px;
  color: #8b91a3; text-transform: uppercase; letter-spacing: 0.05em;
}
.sync-what.new { color: #86efac; }
.sync-title { flex: 1 1 auto; font-size: 11.5px; color: #e6e8ef; }
.sync-key {
  flex: none; font-family: ui-monospace, "SF Mono", monospace;
  font-size: 9.5px; color: #6d7080;
}
.between {
  display: flex; align-items: center; justify-content: center; gap: 8px;
  flex-wrap: wrap; margin-bottom: 13px; padding: 10px;
  background: #191c25; border: 1px solid #2a2f3e; border-radius: 7px;
}
.between-end { font-size: 11px; color: #aeb4c4; }
.between-arrow { font-size: 11px; color: #6d7080; }
.between-new {
  font-size: 11px; color: #dbeafe; padding: 2px 8px; border-radius: 999px;
  background: #1d4ed8;
}
.blocked-task { font-size: 12px; color: #e6e8ef; }
.blocked-by { font-size: 10.5px; color: #6d7080; margin-top: 3px; }
.blocker { color: #fbbf24; }
.dialog-note {
  margin: 12px 0 15px; font-size: 10.5px; line-height: 1.55; color: #8b91a3;
}
.dialog-actions { display: flex; justify-content: flex-end; gap: 8px; }
.btn {
  font: inherit; font-size: 11.5px; cursor: pointer;
  padding: 6px 13px; border-radius: 7px;
  color: #c3c8d6; background: #1e222c; border: 1px solid #333a4d;
}
.btn:hover { background: #262b38; color: #e6e8ef; }
.btn.danger { background: #6b2626; border-color: #8f3535; color: #ffe0e0; }
.btn.danger:hover { background: #7d2d2d; }
.dialog-warn {
  margin-bottom: 11px; padding: 8px 11px; border-radius: 7px;
  font-size: 11px; color: #fca5a5;
  background: #2e1618; border: 1px solid #6b2626;
}
.btn.primary { background: #1f5e46; border-color: #2c8060; color: #d6ffe9; }
.btn.primary:hover { background: #276f53; }

.dialog.wide { width: 560px; }
/* Task titles are long, and so are the paths beside them. */
.dialog.focus-pick { width: min(900px, calc(100vw - 80px)); }
.dialog.focus-pick .dialog-body { max-height: calc(100vh - 240px); }
.dialog.focus-pick .dupe-where { color: #8b91a3; text-align: right; }
.paste {
  width: 100%; height: 230px; margin-top: 10px;
  padding: 10px 12px; box-sizing: border-box; resize: vertical;
  font-family: ui-monospace, "SF Mono", monospace; font-size: 11.5px; line-height: 1.6;
  color: #e6e8ef; background: #0f1117;
  border: 1px solid #2c3040; border-radius: 8px; outline: none;
}
.paste.short { height: 120px; }
.paste:focus { border-color: #4d7ec8; }
.paste::placeholder { color: #4a4f5e; }
.import-note {
  margin-top: 10px; padding: 8px 10px; border-radius: 7px;
  font-size: 10.5px; line-height: 1.5;
  color: #c3c8d6; background: #191c25; border: 1px solid #2a2f3e;
}

.pane-path {
  font-family: ui-monospace, "SF Mono", monospace; font-size: 9.5px;
  color: #8b91a3; word-break: break-all; line-height: 1.45;
}

.pane-note {
  margin-top: 11px; padding-top: 9px; border-top: 1px solid #23262f;
  font-size: 10px; line-height: 1.5; color: #6d7080;
}

.chip.act {
  pointer-events: auto; cursor: pointer; font: inherit; font-size: 11px;
}
.chip.act:hover:not(:disabled) { background: #262a36; color: #e6e8ef; }
.chip.act:disabled { opacity: 0.4; cursor: default; }
.chip.act.picked { background: #14243f; color: #93c5fd; border-color: #3b6098; }
.chips { display: flex; gap: 7px; margin-top: 7px; flex-wrap: wrap; }
.chip {
  font-size: 11px; padding: 2.5px 8px; border-radius: 999px;
  background: #1b1d26; color: #aeb4c4; border: 1px solid #2c3040;
}
.chip.actionable { background: #123528; color: #6ee7b7; border-color: #1f5e46; }
.chip.stalled { background: #2c2214; color: #fbbf24; border-color: #5c4514; }
.chip.filter {
  pointer-events: auto; cursor: pointer; font: inherit; font-size: 11px;
  color: #565b6b; background: transparent; border-color: #23262f;
}
.chip.filter:hover { color: #8b91a3; border-color: #333a4d; }
.chip.filter.on { color: #fcd34d; background: #2a2214; border-color: #6b5326; }
.chip.filter.on:hover { color: #fde68a; }
.chip.review { background: #2e1618; color: #fca5a5; border-color: #6b2626; }
.chip.sel { background: #14243f; color: #93c5fd; border-color: #24406b; }
.chip.dim { background: transparent; border-color: #23262f; color: #6d7080; }
/* The HUD ignores the pointer so it never steals canvas drags; the one control
   in it has to opt back in. */
.chip.toggle {
  pointer-events: auto; cursor: pointer; font: inherit; font-size: 11px;
  color: #c084fc; background: #221a33; border-color: #43306b;
}
.chip.toggle:hover { background: #2c2142; color: #ddb8ff; }
.help { margin-top: 7px; font-size: 10.5px; color: #5e6270; }

/* Nothing that floats over the canvas may run off the edge of it. Every pane
   and dialog above is sized in px against a window big enough to hold it, which
   a 16" laptop is not once the window is anything short of full height. */
.dialog { max-height: calc(100vh - 40px); overflow-y: auto; box-sizing: border-box; }

/* Then shrink the chrome on a short window rather than making it all scroll:
   scrolling hides content behind a gesture, whereas a slightly smaller pane
   still shows it. The canvas is untouched — it has its own zoom, and shrinking
   the boxes to fit the panes would be backwards.

   `zoom` rather than `transform: scale()` because it shrinks the box as well as
   the paint, so the caps above keep meaning what they say. A browser that
   ignores it falls back to the scrolling panes, which are still usable. */
@media (max-height: 900px) { .pane, .dialog { zoom: 0.92; } }
@media (max-height: 780px) { .pane, .dialog { zoom: 0.84; } }
@media (max-height: 660px) { .pane, .dialog { zoom: 0.76; } }
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture;
    use dagdo_layout::layout as run_layout;

    fn scene() -> (TaskGraph, Layout, HashMap<TaskId, (f64, f64)>) {
        let graph = fixture::build();
        let laid_out = run_layout(&graph, &Options::default());
        (graph, laid_out, HashMap::new())
    }

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph
            .tasks()
            .find(|t| t.title == title)
            .unwrap_or_else(|| panic!("no task titled {title}"))
            .id
    }

    #[test]
    fn dropping_onto_a_nested_child_targets_the_child_not_its_container() {
        let (graph, laid_out, offsets) = scene();
        let schema = id_of(&graph, "design schema");
        let centre = laid_out.node(schema).unwrap().rect.centre();

        let dragged = id_of(&graph, "buy a plant");
        let target = drop_target_at(&graph, &laid_out, &offsets, dragged, centre);

        assert_eq!(target, Some(schema), "innermost box should win");
    }

    #[test]
    fn a_box_is_never_a_drop_target_for_itself() {
        let (graph, laid_out, offsets) = scene();
        let schema = id_of(&graph, "design schema");
        let centre = laid_out.node(schema).unwrap().rect.centre();

        let target = drop_target_at(&graph, &laid_out, &offsets, schema, centre);
        assert_ne!(target, Some(schema));
    }

    #[test]
    fn a_parent_cannot_be_dropped_into_its_own_descendant() {
        // Dragging `backend` onto `design schema`, which sits inside it, would
        // be exactly the cycle the model refuses. The pointer should never even
        // offer it as a target.
        let (graph, laid_out, offsets) = scene();
        let backend = id_of(&graph, "backend");
        let schema = id_of(&graph, "design schema");
        let centre = laid_out.node(schema).unwrap().rect.centre();

        let target = drop_target_at(&graph, &laid_out, &offsets, backend, centre);

        assert!(
            target != Some(schema) && target != Some(backend),
            "a descendant was offered as a drop target: {target:?}"
        );
    }

    #[test]
    fn dropping_on_empty_space_targets_nothing() {
        let (graph, laid_out, offsets) = scene();
        let dragged = id_of(&graph, "buy a plant");
        let far_away = Point {
            x: laid_out.bounds.right() + 500.0,
            y: laid_out.bounds.bottom() + 500.0,
        };

        // No target means empty space, which `landing_outside` then reads as
        // either the top level or the focus frame.
        assert_eq!(
            drop_target_at(&graph, &laid_out, &offsets, dragged, far_away),
            None
        );
    }

    #[test]
    fn empty_space_is_the_top_level_when_nothing_is_focused() {
        let previous = TaskId::new();
        assert_eq!(landing_outside(None, previous), Landing::TopLevel);
    }

    #[test]
    fn empty_space_is_the_frame_when_focused() {
        // Focused on "work", dragging a task out of "work / errands" leaves it
        // in "work" — not at the real root, which is not even on screen.
        let frame = TaskId::new();
        let previous = TaskId::new();
        assert_eq!(landing_outside(Some(frame), previous), Landing::Frame(frame));
    }

    #[test]
    fn a_direct_child_of_the_frame_has_nowhere_further_to_go() {
        let frame = TaskId::new();
        assert_eq!(landing_outside(Some(frame), frame), Landing::Unmoved);
    }

    #[test]
    fn drop_targets_follow_a_box_that_has_been_dragged() {
        // A box that was moved earlier must be hit-tested where it now appears,
        // not where layout originally put it.
        let (graph, laid_out, mut offsets) = scene();
        let plant = id_of(&graph, "buy a plant");
        let original = laid_out.node(plant).unwrap().rect.centre();

        offsets.insert(plant, (600.0, 400.0));
        let moved_to = Point {
            x: original.x + 600.0,
            y: original.y + 400.0,
        };

        let dragged = id_of(&graph, "research dagre");
        assert_eq!(
            drop_target_at(&graph, &laid_out, &offsets, dragged, moved_to),
            Some(plant)
        );
        assert_ne!(
            drop_target_at(&graph, &laid_out, &offsets, dragged, original),
            Some(plant),
            "stale position should no longer be a target"
        );
    }

    #[test]
    fn pulling_out_of_an_unrelated_box_arms_it_as_a_blocker() {
        let graph = fixture::build();
        let plant = id_of(&graph, "buy a plant");
        let api = id_of(&graph, "build API");

        assert!(arms_blocker(&graph, plant, api));
    }

    #[test]
    fn pulling_out_of_your_own_ancestor_arms_nothing() {
        // Detaching a nested task means dragging it through every ancestor on
        // the way out. If any of those exits armed a blocker, detaching would
        // silently create a dependency instead.
        let graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let backend = id_of(&graph, "backend");
        let ship = id_of(&graph, "ship v1");

        assert!(!arms_blocker(&graph, schema, backend), "direct parent");
        assert!(!arms_blocker(&graph, schema, ship), "grandparent");
        assert!(!arms_blocker(&graph, schema, schema), "itself");
    }

    #[test]
    fn a_sibling_still_arms_even_inside_a_shared_parent() {
        // `build API` is not an ancestor of `design schema`, just a sibling, so
        // hovering out of it is a genuine link gesture.
        let graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let api = id_of(&graph, "build API");

        assert!(arms_blocker(&graph, schema, api));
    }

    #[test]
    fn ports_can_target_a_box_that_drag_reparenting_would_refuse() {
        // Port drags only exclude the source box: a dependency onto an
        // unrelated box is fine even where a containment move would not be.
        let graph = fixture::build();
        let laid_out = run_layout(&graph, &Options::default());
        let offsets = HashMap::new();
        let plant = id_of(&graph, "buy a plant");
        let api = id_of(&graph, "build API");
        let centre = laid_out.node(api).unwrap().rect.centre();

        let hit = box_at(&graph, &laid_out, &offsets, centre, |c| c == plant);
        assert_eq!(hit, Some(api));
    }

    #[test]
    fn a_new_task_sorts_after_every_existing_one() {
        // Creation order is the layout's stable sort key, so a new task must
        // take the next ordinal — otherwise adding one reshuffles the diagram.
        let mut graph = fixture::build();
        let highest = graph.tasks().map(|t| t.created_at).max().unwrap();

        let ordinal = next_ordinal(&graph);
        assert!(ordinal > highest);

        let task = Task::new("something new").with_created_at(ordinal);
        let id = task.id;
        graph.insert_task(task);

        assert_eq!(graph.tasks().last().map(|t| t.id), Some(id));
    }

    #[test]
    fn next_ordinal_handles_an_empty_graph() {
        assert_eq!(next_ordinal(&TaskGraph::new()), 1);
    }

    #[test]
    fn undo_is_recognised_on_both_ctrl_and_cmd() {
        let z = Key::Character("z".into());
        assert!(is_undo(&z, Modifiers::CONTROL));
        assert!(is_undo(&z, Modifiers::META));
        // Shift+Z should still register as undo, not be swallowed by casing.
        assert!(is_undo(&Key::Character("Z".into()), Modifiers::META));
    }

    #[test]
    fn a_bare_z_is_not_undo() {
        // Otherwise typing into the capture field would rewind the graph.
        assert!(!is_undo(&Key::Character("z".into()), Modifiers::empty()));
        assert!(!is_undo(&Key::Character("y".into()), Modifiers::CONTROL));
        assert!(!is_undo(&Key::Enter, Modifiers::CONTROL));
    }

    #[test]
    fn paste_is_recognised_on_both_ctrl_and_cmd() {
        let v = Key::Character("v".into());
        assert!(is_paste(&v, Modifiers::META));
        assert!(is_paste(&v, Modifiers::CONTROL));
        // A bare `v` is not bound to anything, and must stay that way — it is a
        // letter people type.
        assert!(!is_paste(&v, Modifiers::empty()));
    }

    #[test]
    fn zoom_keys_cover_the_spellings_a_keyboard_actually_sends() {
        // ⌘+ is ⌘⇧= on a US layout, and some keyboards send the bare `=`.
        for c in ["+", "="] {
            let command = zoom_command(&Key::Character(c.into()), Modifiers::META);
            assert!(matches!(command, Some(Some(f)) if f > 1.0), "{c} zooms in");
        }
        for c in ["-", "_"] {
            let command = zoom_command(&Key::Character(c.into()), Modifiers::META);
            assert!(matches!(command, Some(Some(f)) if f < 1.0), "{c} zooms out");
        }
        // ⌘0 resets rather than scaling.
        assert!(matches!(
            zoom_command(&Key::Character("0".into()), Modifiers::META),
            Some(None)
        ));
    }

    #[test]
    fn zoom_keys_need_their_modifier() {
        // `-` and `0` are characters people type into the capture field.
        for c in ["+", "=", "-", "_", "0"] {
            assert!(
                zoom_command(&Key::Character(c.into()), Modifiers::empty()).is_none(),
                "bare {c} is not a zoom command"
            );
        }
    }

    #[test]
    fn a_modified_letter_is_never_one_of_our_shortcuts() {
        // The bug this guards: ⌘C matched the `c` arm, toggled completed tasks,
        // and `prevent_default` ate the copy. Undo and paste are the deliberate
        // exceptions, and they are checked before the guard.
        for c in ["c", "a", "x", "d", "e", "t", "l", "q", "s", "y", "k", "f", "r"] {
            let key = Key::Character(c.into());
            assert!(!is_undo(&key, Modifiers::META), "{c} is not undo");
            assert!(!is_paste(&key, Modifiers::META), "{c} is not paste");
            assert!(
                zoom_command(&key, Modifiers::META).is_none(),
                "{c} is not a zoom command"
            );
        }
    }

    fn selection(graph: &TaskGraph, titles: &[&str]) -> HashSet<TaskId> {
        titles.iter().map(|t| id_of(graph, t)).collect()
    }

    #[test]
    fn grouping_moves_only_the_tops_of_the_selection() {
        // Marquee-ing a container inevitably catches its children too. Moving
        // all of them under the new box would flatten the structure you just
        // selected, so only the container itself should move.
        let graph = fixture::build();
        let sel = selection(&graph, &["backend", "design schema", "build API"]);

        assert_eq!(selection_roots(&graph, &sel), vec![id_of(&graph, "backend")]);
    }

    #[test]
    fn grouping_recognises_tops_across_several_levels() {
        let graph = fixture::build();
        let sel = selection(&graph, &["ship v1", "design schema", "graph canvas"]);

        // design schema is two levels under ship v1; both are subsumed.
        assert_eq!(selection_roots(&graph, &sel), vec![id_of(&graph, "ship v1")]);
    }

    #[test]
    fn unrelated_selections_all_count_as_tops() {
        let graph = fixture::build();
        let sel = selection(&graph, &["design schema", "build API", "buy a plant"]);

        let mut expected = vec![
            id_of(&graph, "design schema"),
            id_of(&graph, "build API"),
            id_of(&graph, "buy a plant"),
        ];
        expected.sort_unstable();
        assert_eq!(selection_roots(&graph, &sel), expected);
    }

    #[test]
    fn a_group_carved_from_one_container_stays_inside_it() {
        let graph = fixture::build();
        let roots = [id_of(&graph, "design schema"), id_of(&graph, "build API")];

        assert_eq!(common_parent(&graph, &roots), Some(id_of(&graph, "backend")));
    }

    #[test]
    fn a_group_spanning_containers_goes_to_the_top_level() {
        let graph = fixture::build();
        let spanning = [id_of(&graph, "design schema"), id_of(&graph, "graph canvas")];
        assert_eq!(common_parent(&graph, &spanning), None);

        // As does one built from tasks that had no parent to begin with.
        let loose = [id_of(&graph, "buy a plant"), id_of(&graph, "research dagre")];
        assert_eq!(common_parent(&graph, &loose), None);

        assert_eq!(common_parent(&graph, &[]), None);
    }

    #[test]
    fn completing_a_mixed_selection_completes_all_of_it() {
        // Flipping each task individually would leave a mixed set mixed, so
        // pressing the key twice would not return you to where you started.
        let graph = fixture::build();
        let open = id_of(&graph, "design schema");
        let done = id_of(&graph, "research dagre");

        assert_eq!(toggle_target(&graph, &[open, done]), Status::Done);
    }

    #[test]
    fn toggling_a_fully_complete_selection_reopens_it() {
        let mut graph = fixture::build();
        let a = id_of(&graph, "design schema");
        let b = id_of(&graph, "build API");
        for id in [a, b] {
            graph.modify(id, |t| t.status = Status::Done).unwrap();
        }

        assert_eq!(toggle_target(&graph, &[a, b]), Status::Open);
    }

    #[test]
    fn a_dropped_task_counts_as_closed_for_toggling() {
        // Dropped is not open, so a selection of dropped tasks reopens rather
        // than being completed again.
        let mut graph = fixture::build();
        let id = id_of(&graph, "buy a plant");
        graph.modify(id, |t| t.status = Status::Dropped).unwrap();

        assert_eq!(toggle_target(&graph, &[id]), Status::Open);
    }

    #[test]
    fn completing_a_blocker_makes_its_dependents_actionable() {
        // The point of marking things complete: it should move work downstream.
        let mut graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let api = id_of(&graph, "build API");

        assert!(graph.stalled().contains(&api));

        graph.modify(schema, |t| t.status = Status::Done).unwrap();
        assert!(graph.actionable().contains(&api));
        assert!(!graph.stalled().contains(&api));
    }

    #[test]
    fn only_unfinished_blockers_count_as_blocking() {
        // `research dagre` is already Done in the fixture, so it holds nothing
        // up and must not raise a question.
        let graph = fixture::build();
        let canvas = id_of(&graph, "graph canvas");

        let open = open_blockers(&graph, canvas);
        assert!(!open.contains(&id_of(&graph, "research dagre")));
        assert_eq!(open, vec![id_of(&graph, "build API")]);
    }

    #[test]
    fn completing_a_leaf_reaches_nothing_else() {
        let graph = fixture::build();
        let schema = id_of(&graph, "design schema");

        let closing = completion_closure(&graph, &[schema]);
        assert_eq!(closing, vec![schema]);
        assert!(blockers_violated(&graph, &closing).is_empty());
    }

    #[test]
    fn completing_a_parent_pulls_in_its_open_subtasks() {
        // A done parent must not hold open children, so the whole subtree closes.
        let graph = fixture::build();
        let backend = id_of(&graph, "backend");

        let closing = completion_closure(&graph, &[backend]);
        for name in ["backend", "design schema", "build API"] {
            assert!(closing.contains(&id_of(&graph, name)), "missing {name}");
        }
    }

    #[test]
    fn the_cascade_reaches_through_an_already_finished_subtask() {
        // A finished child can still hide an open grandchild, so the walk must
        // descend through it rather than stopping.
        let mut graph = fixture::build();
        let frontend = id_of(&graph, "frontend");
        let canvas = id_of(&graph, "graph canvas");
        let deep = Task::new("deep").with_created_at(99);
        let deep_id = deep.id;
        graph.insert_task(deep);
        graph.link(deep_id, canvas, EdgeKind::SubtaskOf).unwrap();
        graph.modify(canvas, |t| t.status = Status::Done).unwrap();

        let closing = completion_closure(&graph, &[frontend]);
        assert!(closing.contains(&deep_id), "open grandchild was missed");
    }

    #[test]
    fn a_blocker_inside_the_cascade_is_not_reported_as_violated() {
        // `design schema` blocks `build API` and both live in `backend`.
        // Completing `backend` satisfies that dependency rather than overriding
        // it, so it must not appear in the dialog.
        let graph = fixture::build();
        let backend = id_of(&graph, "backend");

        let closing = completion_closure(&graph, &[backend]);
        let violated = blockers_violated(&graph, &closing);

        assert!(
            !violated.iter().any(|(id, _)| *id == id_of(&graph, "build API")),
            "a dependency satisfied by the cascade was flagged: {violated:?}"
        );
    }

    #[test]
    fn a_blocker_outside_the_cascade_is_reported() {
        let graph = fixture::build();
        let api = id_of(&graph, "build API");

        let closing = completion_closure(&graph, &[api]);
        assert_eq!(
            blockers_violated(&graph, &closing),
            vec![(api, vec![id_of(&graph, "design schema")])]
        );
    }

    #[test]
    fn reopening_a_child_reopens_its_finished_ancestors() {
        // The same invariant from the other side: reopening deep work must not
        // leave a done parent holding an open child.
        let mut graph = fixture::build();
        let ship = id_of(&graph, "ship v1");
        let backend = id_of(&graph, "backend");
        let schema = id_of(&graph, "design schema");
        for id in [ship, backend, schema] {
            graph.modify(id, |t| t.status = Status::Done).unwrap();
        }

        let ancestors = finished_ancestors(&graph, &[schema]);
        assert!(ancestors.contains(&backend));
        assert!(ancestors.contains(&ship), "should walk all the way up");
    }

    #[test]
    fn reopening_reports_no_ancestors_when_the_parents_are_open() {
        let graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        assert!(finished_ancestors(&graph, &[schema]).is_empty());
    }

    #[test]
    fn clearing_the_blockers_makes_the_task_actionable() {
        // What confirming does: drop the edges, then complete. The dependency
        // must be gone, not merely satisfied.
        let mut graph = fixture::build();
        let api = id_of(&graph, "build API");
        let schema = id_of(&graph, "design schema");

        for blocker in open_blockers(&graph, api) {
            graph.unlink(blocker, api, EdgeKind::Blocks).unwrap();
        }
        graph.modify(api, |t| t.status = Status::Done).unwrap();

        assert!(graph.blockers(api).is_empty());
        // The blocker survives as a task; only the dependency went.
        assert!(graph.task(schema).is_some());
        graph.validate().unwrap();
    }

    #[test]
    fn reopening_a_blocker_flags_its_finished_dependent() {
        // The dependent is deliberately left alone — finishing early may have
        // been the right call — but the inconsistency is surfaced.
        let mut graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let api = id_of(&graph, "build API");

        graph.modify(schema, |t| t.status = Status::Done).unwrap();
        graph.modify(api, |t| t.status = Status::Done).unwrap();
        assert!(!needs_review(&graph, api), "consistent while the blocker is done");

        graph.modify(schema, |t| t.status = Status::Open).unwrap();
        assert!(needs_review(&graph, api));
        // The dependent stays done rather than being dragged back open.
        assert!(!graph.task(api).unwrap().is_open());
    }

    #[test]
    fn the_flag_clears_itself_when_the_blocker_is_finished_again() {
        // Derived, not stored — so resolving it either way needs no bookkeeping.
        let mut graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let api = id_of(&graph, "build API");
        graph.modify(api, |t| t.status = Status::Done).unwrap();
        assert!(needs_review(&graph, api));

        graph.modify(schema, |t| t.status = Status::Done).unwrap();
        assert!(!needs_review(&graph, api));
    }

    #[test]
    fn the_flag_also_clears_by_reopening_the_task_itself() {
        let mut graph = fixture::build();
        let api = id_of(&graph, "build API");
        graph.modify(api, |t| t.status = Status::Done).unwrap();
        assert!(needs_review(&graph, api));

        graph.modify(api, |t| t.status = Status::Open).unwrap();
        assert!(!needs_review(&graph, api), "an open task is never under review");
    }

    #[test]
    fn a_done_parent_holding_open_work_is_flagged() {
        // The cascade prevents this on completion and reopening walks up, but a
        // task dragged into a finished parent can still produce it.
        let mut graph = fixture::build();
        let backend = id_of(&graph, "backend");
        graph.modify(backend, |t| t.status = Status::Done).unwrap();

        assert!(has_open_children(&graph, backend));
        assert!(needs_review(&graph, backend));
    }

    #[test]
    fn an_open_task_is_never_under_review() {
        let graph = fixture::build();
        // `build API` is open and blocked — that is "stalled", not an error.
        assert!(!needs_review(&graph, id_of(&graph, "build API")));
    }

    #[test]
    fn a_dependent_cannot_become_a_subtask_while_the_dependency_stands() {
        // The workflow "make B depend on A, then decide B belongs inside A"
        // leaves a parent and its subtask wired together twice over.
        let mut graph = fixture::build();
        let a = id_of(&graph, "design schema");
        let b = Task::new("B").with_created_at(50);
        let b_id = b.id;
        graph.insert_task(b);
        graph.link(a, b_id, EdgeKind::Blocks).unwrap();

        assert!(
            matches!(
                graph.link(b_id, a, EdgeKind::SubtaskOf),
                Err(dagdo_model::GraphError::RelatedByContainment { .. })
            ),
            "expected the model to refuse the doubled-up relationship"
        );
    }

    #[test]
    fn dropping_the_dependency_first_makes_the_conversion_work() {
        // Which is what the drop handler does: convert, not add.
        let mut graph = fixture::build();
        let a = id_of(&graph, "design schema");
        let b = Task::new("B").with_created_at(50);
        let b_id = b.id;
        graph.insert_task(b);
        graph.link(a, b_id, EdgeKind::Blocks).unwrap();

        graph.unlink(a, b_id, EdgeKind::Blocks).unwrap();
        graph.link(b_id, a, EdgeKind::SubtaskOf).unwrap();

        assert_eq!(graph.parent(b_id), Some(a));
        assert!(graph.blockers(b_id).is_empty());
        graph.validate().unwrap();
    }

    #[test]
    fn a_new_task_can_depend_on_several_selected_tasks_at_once() {
        // Fan-in is the normal case for Blocks, and a fresh task has no edges,
        // so none of these links can close a cycle.
        let mut graph = fixture::build();
        let blockers = [id_of(&graph, "design schema"), id_of(&graph, "buy a plant")];

        let task = Task::new("dependent").with_created_at(next_ordinal(&graph));
        let id = task.id;
        graph.insert_task(task);
        for b in blockers {
            graph.link(b, id, EdgeKind::Blocks).unwrap();
        }

        assert_eq!(graph.blockers(id).len(), 2);
        assert!(graph.stalled().contains(&id));
        graph.validate().unwrap();
    }

    #[test]
    fn enter_and_x_both_toggle_completion() {
        assert!(is_complete(&Key::Enter));
        assert!(is_complete(&Key::Character("x".into())));
        assert!(!is_complete(&Key::Character("q".into())));
        assert!(!is_complete(&Key::Escape));
    }

    #[test]
    fn descendants_are_recognised_at_any_depth() {
        let graph = fixture::build();
        let ship = id_of(&graph, "ship v1");
        let schema = id_of(&graph, "design schema");
        let plant = id_of(&graph, "buy a plant");

        // schema -> backend -> ship v1: two levels up.
        assert!(is_descendant_of(&graph, schema, ship));
        assert!(!is_descendant_of(&graph, ship, schema));
        assert!(!is_descendant_of(&graph, plant, ship));
    }
}

#[cfg(test)]
mod feature_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    #[test]
    fn the_actionable_filter_hides_containers_and_blocked_work() {
        let graph = fixture::build();
        let doable: HashSet<TaskId> = graph.actionable().into_iter().collect();

        // A container is not itself actionable — the work is in its children.
        assert!(!doable.contains(&id_of(&graph, "backend")));
        // Nor is anything still waiting.
        assert!(!doable.contains(&id_of(&graph, "build API")));
        // Nor anything finished.
        assert!(!doable.contains(&id_of(&graph, "research dagre")));
        // What is left is work you could start right now.
        assert!(doable.contains(&id_of(&graph, "design schema")));
        assert!(!doable.is_empty(), "the filter must not hide everything");
    }

    #[test]
    fn details_report_where_a_task_sits() {
        let graph = fixture::build();
        let d = details_of(&graph, id_of(&graph, "design schema"), None).unwrap();

        assert_eq!(d.title, "design schema");
        // Outermost first, so it reads as a path.
        assert_eq!(d.path, vec!["ship v1".to_string(), "backend".to_string()]);
        assert!(matches!(d.state, NodeState::Actionable));
        assert_eq!(d.blocking, vec!["build API".to_string()]);
        assert!(d.blockers.is_empty());
    }

    #[test]
    fn a_web_link_is_openable() {
        assert!(is_openable("https://dev.azure.com/Org/Proj/_workitems/edit/467"));
        assert!(is_openable("http://localhost:3000/issues/1"));
    }

    #[test]
    fn only_web_schemes_are_handed_to_the_operating_system() {
        // These arrive from a remote tracker. "Open in the browser" must not be
        // able to become "run this" because a JSON field said so.
        for hostile in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "vscode://file/etc/passwd",
            "data:text/html,<script>x</script>",
            "ssh://host/-oProxyCommand=x",
            "",
            "   ",
            "https://",
        ] {
            assert!(!is_openable(hostile), "must refuse {hostile:?}");
        }
    }

    #[test]
    fn a_newline_cannot_smuggle_a_second_argument_in() {
        assert!(!is_openable("https://example.com\nhttps://evil.example"));
        assert!(!is_openable("https://example.com\r\n--flag"));
    }

    #[test]
    fn the_scheme_check_is_not_case_sensitive() {
        // A tracker that shouts its URLs should still work.
        assert!(is_openable("HTTPS://dev.azure.com/Org/_workitems/edit/1"));
        // ...but casing must not be a way around the rule either.
        assert!(!is_openable("JavaScript:alert(1)"));
    }

    #[test]
    fn the_details_pane_offers_a_link_only_when_there_is_a_usable_one() {
        let mut graph = fixture::build();
        let id = id_of(&graph, "design schema");
        assert_eq!(details_of(&graph, id, None).unwrap().url, None);

        graph
            .modify(id, |t| t.url = Some("https://dev.azure.com/o/p/_workitems/edit/9".into()))
            .unwrap();
        assert!(details_of(&graph, id, None).unwrap().url.is_some());

        // A link that would not be opened must not be offered, or the button
        // is a promise the app will refuse to keep.
        graph.modify(id, |t| t.url = Some("file:///etc/passwd".into())).unwrap();
        assert_eq!(details_of(&graph, id, None).unwrap().url, None);
    }

    #[test]
    fn a_task_named_after_a_url_gets_the_button_without_a_stored_link() {
        let mut graph = fixture::build();
        let id = id_of(&graph, "design schema");
        graph.modify(id, |t| t.title = "https://example.com/spec".into()).unwrap();

        let d = details_of(&graph, id, None).unwrap();
        assert_eq!(d.open_link, Some("https://example.com/spec".into()));
        // Still nothing stored, so the pane offers to add a link rather than
        // claiming there is one to change.
        assert_eq!(d.url, None);
    }

    #[test]
    fn a_task_you_wrote_yourself_can_be_renamed() {
        let graph = fixture::build();
        let task = graph.task(id_of(&graph, "design schema")).unwrap();
        assert_eq!(rename_refusal(task), None);
    }

    #[test]
    fn a_task_a_tracker_sent_cannot_be_renamed_here() {
        // Every sync writes the remote title back, so the edit would last until
        // the next one. Better to say where the name actually lives.
        let mut graph = fixture::build();
        let id = id_of(&graph, "design schema");
        graph
            .modify(id, |t| {
                t.external = Some(dagdo_model::ExternalRef {
                    provider: "ado".into(),
                    remote_id: "467".into(),
                    remote_rev: None,
                })
            })
            .unwrap();

        let why = rename_refusal(graph.task(id).unwrap()).expect("refused");
        assert!(why.contains("ADO"), "names the tracker: {why}");
    }

    #[test]
    fn a_refused_write_back_turns_the_node_red_whatever_else_it_is() {
        // `design schema` is actionable — the healthiest a node gets. A tracker
        // refusing its status still has to win, or the one node that needs a
        // human look would be the one showing green.
        let graph = fixture::build();
        let id = id_of(&graph, "design schema");
        assert!(matches!(state_of(&graph, id, false), NodeState::Actionable));
        assert!(matches!(state_of(&graph, id, true), NodeState::NeedsReview));
    }

    #[test]
    fn a_refused_write_back_says_what_the_tracker_said() {
        // "needs review" on its own sends someone hunting through the graph for
        // a broken dependency that is not there.
        let graph = fixture::build();
        let why = "HTTP 401 — the token was rejected (expired, or wrong scopes)";
        let d = details_of(&graph, id_of(&graph, "design schema"), Some(why.into())).unwrap();

        assert_eq!(d.sync_error.as_deref(), Some(why));
        assert!(matches!(d.state, NodeState::NeedsReview));
    }

    #[test]
    fn details_distinguish_settled_blockers_from_pending_ones() {
        // `graph canvas` waits on `build API` (open) and `research dagre` (done).
        // Showing both without marking which still counts would mislead.
        let graph = fixture::build();
        let d = details_of(&graph, id_of(&graph, "graph canvas"), None).unwrap();

        let by_name: HashMap<&str, bool> =
            d.blockers.iter().map(|(n, open)| (n.as_str(), *open)).collect();
        assert_eq!(by_name.get("build API"), Some(&true));
        assert_eq!(by_name.get("research dagre"), Some(&false));
    }

    #[test]
    fn details_count_subtask_progress() {
        let mut graph = fixture::build();
        let backend = id_of(&graph, "backend");
        let schema = id_of(&graph, "design schema");
        graph.modify(schema, |t| t.status = Status::Done).unwrap();

        let d = details_of(&graph, backend, None).unwrap();
        assert_eq!((d.subtasks_done, d.subtasks_total), (1, 2));
    }

    #[test]
    fn details_of_a_task_that_is_gone_returns_nothing() {
        // Selection can outlive a task across an undo.
        let graph = fixture::build();
        assert!(details_of(&graph, TaskId::new(), None).is_none());
    }
}

#[cfg(test)]
mod actionable_filter_tests {
    use super::*;
    use crate::fixture;
    use dagdo_layout::{Options, layout};

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    #[test]
    fn a_parent_of_actionable_work_survives_the_filter() {
        let graph = fixture::build();
        let keep = actionable_with_ancestors(&graph);

        // `design schema` is actionable and lives in backend, inside ship v1.
        assert!(keep.contains(&id_of(&graph, "design schema")));
        assert!(keep.contains(&id_of(&graph, "backend")), "direct parent");
        assert!(keep.contains(&id_of(&graph, "ship v1")), "and further up");
    }

    #[test]
    fn a_branch_with_nothing_ready_is_still_filtered_out() {
        // The filter has to keep meaning something.
        let mut graph = fixture::build();
        let plant = id_of(&graph, "buy a plant");
        graph.modify(plant, |t| t.status = Status::Done).unwrap();

        let keep = actionable_with_ancestors(&graph);
        assert!(!keep.contains(&plant), "finished work is not actionable");
        assert!(!keep.contains(&id_of(&graph, "build API")), "blocked work is not");
    }

    #[test]
    fn a_collapsed_parent_of_actionable_work_stays_on_screen() {
        // The reported bug: collapsing a box took its ready tasks off screen
        // with it, so there was no sign anything was in there.
        let graph = fixture::build();
        let backend = id_of(&graph, "backend");

        let hidden: HashSet<TaskId> = {
            let keep = actionable_with_ancestors(&graph);
            graph.tasks().map(|t| t.id).filter(|id| !keep.contains(id)).collect()
        };
        let laid_out = layout(
            &graph,
            &Options {
                collapsed: [backend].into_iter().collect(),
                hidden,
                ..Default::default()
            },
        );

        let box_ = laid_out
            .node(backend)
            .expect("a collapsed parent holding ready work must still be drawn");
        assert!(box_.is_collapsed);
        // Its contents stay hidden — that is what collapsed means — so the box
        // is the only clue, which is the point.
        assert!(laid_out.node(id_of(&graph, "design schema")).is_none());
    }

    #[test]
    fn an_expanded_parent_keeps_its_actionable_child_nested() {
        let graph = fixture::build();
        let keep = actionable_with_ancestors(&graph);
        let hidden: HashSet<TaskId> =
            graph.tasks().map(|t| t.id).filter(|id| !keep.contains(id)).collect();

        let laid_out = layout(&graph, &Options { hidden, ..Default::default() });
        let parent = laid_out.node(id_of(&graph, "backend")).unwrap();
        let child = laid_out.node(id_of(&graph, "design schema")).unwrap();

        assert_eq!(child.parent, Some(parent.id), "context is preserved");
        assert!(parent.rect.contains_rect(&child.rect));
    }
}

#[cfg(test)]
mod round_trip_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    /// What dropping a box inside another does.
    fn drop_inside(graph: &mut TaskGraph, id: TaskId, new_parent: TaskId) {
        if let Some(previous) = graph.parent(id) {
            let _ = graph.unlink(id, previous, EdgeKind::SubtaskOf);
        }
        let _ = graph.unlink(new_parent, id, EdgeKind::Blocks);
        let _ = graph.unlink(id, new_parent, EdgeKind::Blocks);
        graph.link(id, new_parent, EdgeKind::SubtaskOf).unwrap();
    }

    /// What dropping a box on empty space does. Returns whether the former
    /// parent ended up blocking it.
    fn drop_outside(graph: &mut TaskGraph, id: TaskId) -> bool {
        let Some(previous) = graph.parent(id) else {
            return false;
        };
        if graph.unlink(id, previous, EdgeKind::SubtaskOf).is_err() {
            return false;
        }
        graph.link(previous, id, EdgeKind::Blocks).is_ok()
    }

    #[test]
    fn dragging_out_of_a_parent_leaves_a_dependency_behind() {
        let mut graph = fixture::build();
        let frontend = id_of(&graph, "frontend");
        let capture = id_of(&graph, "quick capture");

        assert!(drop_outside(&mut graph, capture));

        assert_eq!(graph.parent(capture), None, "no longer contained");
        assert_eq!(
            graph.blockers(capture),
            vec![frontend],
            "the former parent now blocks it"
        );
        graph.validate().unwrap();
    }

    #[test]
    fn in_then_out_returns_to_where_it_started() {
        // The point of the change: the two gestures are inverses.
        let mut graph = fixture::build();
        let backend = id_of(&graph, "backend");
        let plant = id_of(&graph, "buy a plant");
        graph.link(backend, plant, EdgeKind::Blocks).unwrap();

        drop_inside(&mut graph, plant, backend);
        assert_eq!(graph.parent(plant), Some(backend));
        assert!(graph.blockers(plant).is_empty(), "dependency became containment");

        assert!(drop_outside(&mut graph, plant));
        assert_eq!(graph.parent(plant), None);
        assert_eq!(graph.blockers(plant), vec![backend], "and back again");
        graph.validate().unwrap();
    }

    #[test]
    fn out_then_in_also_returns_to_where_it_started() {
        let mut graph = fixture::build();
        let frontend = id_of(&graph, "frontend");
        let capture = id_of(&graph, "quick capture");

        assert!(drop_outside(&mut graph, capture));
        drop_inside(&mut graph, capture, frontend);

        assert_eq!(graph.parent(capture), Some(frontend));
        assert!(
            graph.blockers(capture).is_empty(),
            "the dependency must not linger alongside containment"
        );
        graph.validate().unwrap();
    }

    #[test]
    fn the_conversion_is_skipped_when_it_would_close_a_loop() {
        // `design schema` blocks `build API`, and both live in `backend`. Making
        // backend block design schema would loop back through build API's
        // containment edge, so the move happens without the dependency.
        let mut graph = fixture::build();
        let schema = id_of(&graph, "design schema");

        assert!(!drop_outside(&mut graph, schema), "the link must be refused");

        assert_eq!(graph.parent(schema), None, "but the move still happened");
        assert!(graph.blockers(schema).is_empty());
        graph.validate().unwrap();
    }

    #[test]
    fn a_task_with_no_parent_gains_nothing_when_dragged_around() {
        let mut graph = fixture::build();
        let plant = id_of(&graph, "buy a plant");
        let before = graph.edges().len();

        drop_outside(&mut graph, plant);

        assert_eq!(graph.edges().len(), before, "nothing to convert");
        assert!(graph.orphans().contains(&plant));
    }

    #[test]
    fn the_former_parent_now_gates_the_task() {
        // The relationship survives in a form the queries understand: the task
        // is not actionable until its former container is done.
        let mut graph = fixture::build();
        let capture = id_of(&graph, "quick capture");
        assert!(graph.actionable().contains(&capture));

        assert!(drop_outside(&mut graph, capture));

        assert!(graph.stalled().contains(&capture));
        assert!(!graph.actionable().contains(&capture));
    }
}

#[cfg(test)]
mod delete_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    #[test]
    fn deleting_a_container_takes_its_contents() {
        let graph = fixture::build();
        let doomed = deletion_closure(&graph, &[id_of(&graph, "backend")]);

        for name in ["backend", "design schema", "build API"] {
            assert!(doomed.contains(&id_of(&graph, name)), "missing {name}");
        }
        assert!(!doomed.contains(&id_of(&graph, "frontend")), "and nothing else");
    }

    #[test]
    fn the_closure_reaches_all_the_way_down() {
        let graph = fixture::build();
        let doomed = deletion_closure(&graph, &[id_of(&graph, "ship v1")]);
        // Two levels below the root.
        assert!(doomed.contains(&id_of(&graph, "design schema")));
        assert!(doomed.contains(&id_of(&graph, "quick capture")));
    }

    #[test]
    fn overlapping_selections_are_not_counted_twice() {
        // Marquee-ing a parent inevitably catches its children as well.
        let graph = fixture::build();
        let both = deletion_closure(
            &graph,
            &[id_of(&graph, "backend"), id_of(&graph, "design schema")],
        );
        let parent_only = deletion_closure(&graph, &[id_of(&graph, "backend")]);
        assert_eq!(both, parent_only);
    }

    #[test]
    fn one_gate_for_finished_work_and_two_when_something_is_unfinished() {
        let mut graph = fixture::build();
        let done = id_of(&graph, "research dagre");
        assert_eq!(
            build_delete_prompt(&graph, &[done]).unwrap().gates_needed(),
            1,
            "a finished leaf should not need the extra confirmation"
        );

        let backend = id_of(&graph, "backend");
        let prompt = build_delete_prompt(&graph, &[backend]).unwrap();
        assert!(prompt.unfinished > 0);
        assert_eq!(prompt.gates_needed(), 2);

        // Finish everything inside and the extra gate goes away.
        for name in ["backend", "design schema", "build API"] {
            let id = id_of(&graph, name);
            graph.modify(id, |t| t.status = Status::Done).unwrap();
        }
        assert_eq!(
            build_delete_prompt(&graph, &[backend]).unwrap().gates_needed(),
            1
        );
    }

    #[test]
    fn confirmations_accumulate_until_the_gates_are_met() {
        let graph = fixture::build();
        let mut prompt = build_delete_prompt(&graph, &[id_of(&graph, "backend")]).unwrap();

        assert!(!prompt.ready(), "opening the dialog is not consent");
        prompt.gates_passed += 1;
        assert!(!prompt.ready(), "unfinished work needs one more");
        prompt.gates_passed += 1;
        assert!(prompt.ready());
    }

    #[test]
    fn only_dependencies_crossing_the_boundary_count_as_cut() {
        let graph = fixture::build();
        let doomed = deletion_closure(&graph, &[id_of(&graph, "backend")]);

        // design schema -> build API lives entirely inside, so it just goes.
        // build API -> graph canvas crosses out, so it is cut.
        assert_eq!(severed_dependencies(&graph, &doomed), 1);
    }

    #[test]
    fn deleting_really_removes_the_tasks_and_leaves_a_valid_graph() {
        let mut graph = fixture::build();
        let doomed = deletion_closure(&graph, &[id_of(&graph, "backend")]);
        let before = graph.len();

        for id in &doomed {
            graph.remove_task(*id);
        }

        assert_eq!(graph.len(), before - doomed.len());
        // The dependency that pointed out of the deleted subtree went with it.
        assert!(graph.blockers(id_of(&graph, "graph canvas")).len() < 2);
        graph.validate().unwrap();
    }

    #[test]
    fn deleting_nothing_offers_no_prompt() {
        let graph = fixture::build();
        assert!(build_delete_prompt(&graph, &[]).is_none());
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    #[test]
    fn a_match_brings_its_containment_path_along() {
        // A hit floating with no context does not tell you where the work sits.
        let graph = fixture::build();
        let keep = search_keep(&graph, "dsch");

        assert!(keep.contains(&id_of(&graph, "design schema")), "the hit");
        assert!(keep.contains(&id_of(&graph, "backend")), "its parent");
        assert!(keep.contains(&id_of(&graph, "ship v1")), "and above that");
    }

    #[test]
    fn a_match_brings_unfinished_blockers_with_it() {
        // `build API` is blocked by `design schema`, which is still open.
        let graph = fixture::build();
        let keep = search_keep(&graph, "build api");

        assert!(keep.contains(&id_of(&graph, "build API")));
        assert!(
            keep.contains(&id_of(&graph, "design schema")),
            "what is holding it up has to be visible"
        );
    }

    #[test]
    fn finished_blockers_are_left_out() {
        // `graph canvas` waits on `build API` (open) and `research dagre`
        // (done). The finished one is not holding anything up any more.
        let graph = fixture::build();
        let keep = search_keep(&graph, "canvas");

        assert!(keep.contains(&id_of(&graph, "build API")), "still pending");
        assert!(
            !keep.contains(&id_of(&graph, "research dagre")),
            "already cleared, so it is not upstream work"
        );
    }

    #[test]
    fn the_blocker_walk_goes_back_as_far_as_the_chain_does() {
        let mut graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let deep = Task::new("write the RFC").with_created_at(50);
        let deep_id = deep.id;
        graph.insert_task(deep);
        graph.link(deep_id, schema, EdgeKind::Blocks).unwrap();

        // canvas <- build API <- design schema <- write the RFC
        let keep = search_keep(&graph, "canvas");
        assert!(keep.contains(&deep_id), "two hops upstream and still relevant");
    }

    #[test]
    fn a_finished_blocker_also_stops_the_walk_behind_it() {
        // If the nearer blocker is done, the path is clear and whatever sat
        // behind it is no longer upstream of anything.
        let mut graph = fixture::build();
        let done = id_of(&graph, "research dagre");
        let behind = Task::new("behind the finished one").with_created_at(51);
        let behind_id = behind.id;
        graph.insert_task(behind);
        graph.link(behind_id, done, EdgeKind::Blocks).unwrap();

        let keep = search_keep(&graph, "canvas");
        assert!(!keep.contains(&behind_id));
    }

    #[test]
    fn nothing_matching_keeps_nothing() {
        let graph = fixture::build();
        assert!(search_keep(&graph, "zzzzz").is_empty());
    }

    #[test]
    fn an_empty_query_keeps_the_whole_graph() {
        let graph = fixture::build();
        assert_eq!(search_keep(&graph, "").len(), graph.len());
    }

    #[test]
    fn search_does_not_resurrect_what_another_filter_hid() {
        // "Preserve all other filters": a task has to survive every active one,
        // so the hidden sets union rather than compete.
        let graph = fixture::build();
        let done = id_of(&graph, "research dagre");

        // Search alone would keep it.
        assert!(search_keep(&graph, "research").contains(&done));

        let mut hidden: HashSet<TaskId> = HashSet::new();
        hidden.extend(graph.tasks().filter(|t| !t.is_open()).map(|t| t.id));
        let keep = search_keep(&graph, "research");
        hidden.extend(graph.tasks().map(|t| t.id).filter(|id| !keep.contains(id)));

        assert!(hidden.contains(&done), "hide-completed still wins");
    }
}

#[cfg(test)]
mod new_task_visibility_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    #[test]
    fn a_task_created_during_a_search_matches_that_search() {
        let mut graph = fixture::build();
        let fresh = Task::new("plant food").with_created_at(next_ordinal(&graph));
        let fresh_id = fresh.id;
        graph.insert_task(fresh);

        assert!(search_keep(&graph, "plant").contains(&fresh_id));
    }

    #[test]
    fn a_new_task_created_off_a_selection_is_still_matched() {
        // `q` off a selected task makes the new one depend on it, so it arrives
        // blocked. That must not affect whether the search keeps it.
        let mut graph = fixture::build();
        let blocker = id_of(&graph, "design schema");
        let fresh = Task::new("plant food").with_created_at(next_ordinal(&graph));
        let fresh_id = fresh.id;
        graph.insert_task(fresh);
        graph.link(blocker, fresh_id, EdgeKind::Blocks).unwrap();

        assert!(search_keep(&graph, "plant").contains(&fresh_id));
    }

    #[test]
    fn a_new_task_arriving_blocked_is_hidden_by_the_actionable_filter() {
        // Not a bug — the filters compose by design — but it is the case where
        // "I made a task and it vanished" has a real cause worth reporting.
        let mut graph = fixture::build();
        let blocker = id_of(&graph, "design schema");
        let fresh = Task::new("plant food").with_created_at(next_ordinal(&graph));
        let fresh_id = fresh.id;
        graph.insert_task(fresh);
        graph.link(blocker, fresh_id, EdgeKind::Blocks).unwrap();

        assert!(!actionable_with_ancestors(&graph).contains(&fresh_id));
    }

}

#[cfg(test)]
mod focus_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    #[test]
    fn focusing_keeps_only_what_is_inside() {
        let graph = fixture::build();
        let inside = descendants_of(&graph, id_of(&graph, "backend"));

        assert!(inside.contains(&id_of(&graph, "design schema")));
        assert!(inside.contains(&id_of(&graph, "build API")));
        assert!(!inside.contains(&id_of(&graph, "graph canvas")), "other branch");
        assert!(!inside.contains(&id_of(&graph, "buy a plant")), "unrelated");
    }

    #[test]
    fn the_focused_task_becomes_the_frame_not_a_box() {
        // "As though that node is now the root": its children sit at the top
        // level rather than inside one enormous container.
        let graph = fixture::build();
        let backend = id_of(&graph, "backend");
        assert!(!descendants_of(&graph, backend).contains(&backend));
    }

    #[test]
    fn focus_reaches_all_the_way_down() {
        let graph = fixture::build();
        let inside = descendants_of(&graph, id_of(&graph, "ship v1"));
        for name in ["backend", "design schema", "frontend", "quick capture"] {
            assert!(inside.contains(&id_of(&graph, name)), "missing {name}");
        }
    }

    #[test]
    fn a_leaf_has_nothing_to_focus_into() {
        let graph = fixture::build();
        assert!(descendants_of(&graph, id_of(&graph, "buy a plant")).is_empty());
    }

    #[test]
    fn filters_apply_within_the_focus_not_across_it() {
        // The point of focusing: "actionable" should mean actionable *in here*.
        let graph = fixture::build();
        let inside = descendants_of(&graph, id_of(&graph, "backend"));
        let doable = actionable_with_ancestors(&graph);

        let visible: HashSet<TaskId> = inside.intersection(&doable).copied().collect();
        assert!(visible.contains(&id_of(&graph, "design schema")));
        assert!(
            !visible.contains(&id_of(&graph, "buy a plant")),
            "actionable, but outside the focus"
        );
    }

    #[test]
    fn a_blocker_outside_the_focus_still_counts_against_status() {
        // Hiding the outsider must not make a stalled task look startable —
        // status is computed on the whole graph, not the visible part.
        let graph = fixture::build();
        let api = id_of(&graph, "build API");
        let inside = descendants_of(&graph, id_of(&graph, "frontend"));

        assert!(!inside.contains(&api), "the blocker is out of frame");
        assert!(
            graph.stalled().contains(&id_of(&graph, "graph canvas")),
            "but what it blocks still reads as waiting"
        );
    }

    #[test]
    fn focus_survives_as_long_as_its_path_does() {
        let graph = fixture::build();
        let path = vec![id_of(&graph, "ship v1"), id_of(&graph, "backend")];
        assert_eq!(prune_focus(&graph, &path), path);
    }

    #[test]
    fn focus_is_dropped_at_the_first_task_that_is_gone() {
        // Deleting or undoing out from under the focus would otherwise leave
        // the view pointing at nothing, which looks like an empty graph.
        let mut graph = fixture::build();
        let ship = id_of(&graph, "ship v1");
        let backend = id_of(&graph, "backend");
        let schema = id_of(&graph, "design schema");
        let path = vec![ship, backend, schema];

        graph.remove_task(backend);

        assert_eq!(prune_focus(&graph, &path), vec![ship], "truncated at the gap");
    }
}

#[cfg(test)]
mod stylesheet_tests {
    use super::STYLE;

    /// Every class selector defined in the stylesheet.
    fn defined_classes() -> Vec<String> {
        // Comments mention class names in prose, including the one describing
        // the collision this guards against.
        let mut css = String::new();
        let mut rest = STYLE;
        while let Some(open) = rest.find("/*") {
            css.push_str(&rest[..open]);
            match rest[open..].find("*/") {
                Some(close) => rest = &rest[open + close + 2..],
                None => {
                    rest = "";
                    break;
                }
            }
        }
        css.push_str(rest);

        let mut found = Vec::new();
        for (index, _) in css.match_indices('.') {
            let rest = &css[index + 1..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            // Skip decimals in values like `1.35`.
            if name.is_empty() || name.chars().next().is_some_and(|c| c.is_numeric()) {
                continue;
            }
            found.push(name);
        }
        found.sort();
        found.dedup();
        found
    }

    #[test]
    fn no_class_is_a_bare_generic_word() {
        // One global stylesheet, so a generic name will eventually be applied to
        // two unrelated things. `.root` was both the viewport wrapper and a
        // breadcrumb modifier; the button inherited `inset: 0` and rendered as a
        // circle covering the whole window.
        const RESERVED: [&str; 6] = ["root", "item", "box", "text", "active", "small"];

        for class in defined_classes() {
            assert!(
                !RESERVED.contains(&class.as_str()),
                ".{class} is too generic for a global stylesheet — prefix it"
            );
        }
    }

}

#[cfg(test)]
mod focus_capture_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    /// Creating a task the way the capture field does, inside a focus frame.
    fn create(graph: &mut TaskGraph, title: &str, frame: Option<TaskId>) -> TaskId {
        let task = Task::new(title).with_created_at(next_ordinal(graph));
        let id = task.id;
        graph.insert_task(task);
        if let Some(parent) = frame {
            graph.link(id, parent, EdgeKind::SubtaskOf).unwrap();
        }
        id
    }

    #[test]
    fn blocker_mode_puts_the_new_task_upstream_and_leaves_the_frame_as_parent() {
        let graph = fixture::build();
        let one = id_of(&graph, "buy a plant");
        let two = id_of(&graph, "design schema");
        let frame = id_of(&graph, "ship v1");

        let (parent, blocks) =
            attachment(NewTaskRole::Blocker, &[one, two], Some(frame)).unwrap();

        // Several at once is the point of this mode: one prerequisite can hold
        // up any number of things.
        assert_eq!(parent, Some(frame));
        assert_eq!(blocks, vec![one, two]);
    }

    #[test]
    fn subtask_mode_makes_the_selection_the_parent_instead_of_the_frame() {
        let graph = fixture::build();
        let selected = id_of(&graph, "buy a plant");
        let frame = id_of(&graph, "ship v1");

        let (parent, blocks) =
            attachment(NewTaskRole::Subtask, &[selected], Some(frame)).unwrap();

        // The selection wins over the frame — you pointed at something more
        // specific than the view you happen to be inside.
        assert_eq!(parent, Some(selected));
        assert!(blocks.is_empty(), "nesting is not a dependency");
    }

    #[test]
    fn subtask_mode_keeps_the_parent_selected_so_the_next_task_lands_beside_it() {
        let graph = fixture::build();
        let parent = id_of(&graph, "buy a plant");
        let frame = id_of(&graph, "ship v1");
        let created = TaskId::new();

        // Jumping onto `created` instead would make it the parent's only
        // child before the next one exists — the second ⏎ would then nest
        // under it instead of filing beside it.
        assert_eq!(
            selection_after_creating(NewTaskRole::Subtask, &[parent], Some(frame), created),
            parent
        );
    }

    #[test]
    fn blocker_mode_moves_selection_onto_the_task_just_created() {
        let graph = fixture::build();
        let blocked = id_of(&graph, "buy a plant");
        let created = TaskId::new();

        // There is no parent to return to here — the new task is the point.
        assert_eq!(
            selection_after_creating(NewTaskRole::Blocker, &[blocked], None, created),
            created
        );
    }

    #[test]
    fn subtask_mode_with_nothing_selected_keeps_the_frame_selected() {
        // Nothing was pointed at, so the frame stood in as the parent — it
        // is what stays selected, the same as if it had been chosen directly.
        let frame = TaskId::new();
        let created = TaskId::new();

        assert_eq!(
            selection_after_creating(NewTaskRole::Subtask, &[], Some(frame), created),
            frame
        );
    }

    #[test]
    fn subtask_mode_refuses_rather_than_guessing_between_several_parents() {
        let graph = fixture::build();
        let one = id_of(&graph, "buy a plant");
        let two = id_of(&graph, "design schema");

        assert!(attachment(NewTaskRole::Subtask, &[one, two], None).is_err());
    }

    #[test]
    fn subtask_mode_with_nothing_selected_is_still_plain_capture() {
        // Otherwise leaving the toggle on would quietly break `q` for anyone
        // who then clicked empty space.
        let graph = fixture::build();
        let frame = id_of(&graph, "ship v1");

        let (parent, blocks) = attachment(NewTaskRole::Subtask, &[], Some(frame)).unwrap();
        assert_eq!(parent, Some(frame));
        assert!(blocks.is_empty());
    }

    // ---- typing a title that already exists ------------------------------

    #[test]
    fn a_title_matches_only_on_the_whole_string_and_the_exact_case() {
        let mut graph = fixture::build();
        let plant = id_of(&graph, "buy a plant");

        assert_eq!(same_title(&graph, "buy a plant"), vec![plant]);
        // The dialog interrupts a deliberate keystroke, so anything short of
        // identical has to go straight through.
        assert!(same_title(&graph, "Buy a plant").is_empty());
        assert!(same_title(&graph, "buy a plant ").is_empty());
        assert!(same_title(&graph, "buy a").is_empty());

        // Titles are not identity, so a second one is a legitimate match
        // rather than a corrupt graph.
        let twin = Task::new("buy a plant").with_created_at(99);
        let twin_id = twin.id;
        graph.insert_task(twin);
        assert_eq!(same_title(&graph, "buy a plant"), vec![plant, twin_id]);
    }

    #[test]
    fn a_completed_task_still_matches() {
        // Wiring the next sprint up against the last one is the use case, not
        // an edge case.
        let mut graph = fixture::build();
        let plant = id_of(&graph, "buy a plant");
        graph.modify(plant, |t| t.status = Status::Done).unwrap();

        assert_eq!(same_title(&graph, "buy a plant"), vec![plant]);
    }

    #[test]
    fn blocker_mode_offers_the_link_without_moving_the_existing_task() {
        let graph = fixture::build();
        let existing = id_of(&graph, "buy a plant");
        let target = id_of(&graph, "design schema");
        let home = graph.parent(existing);

        let offer = offer_for(&graph, existing, NewTaskRole::Blocker, &[target]);
        assert_eq!(offer, Offer::Blocks(vec![target]));

        let next = with_links(&graph, &offer.edges(existing)).unwrap();
        assert!(next.are_linked(existing, target, EdgeKind::Blocks));
        assert_eq!(next.parent(existing), home, "it stays where it lives");
    }

    #[test]
    fn subtask_mode_nests_only_when_there_is_no_parent_to_lose() {
        let mut graph = fixture::build();
        let target = id_of(&graph, "ship v1");

        let loose = Task::new("Sprint 2").with_created_at(99);
        let loose_id = loose.id;
        graph.insert_task(loose);

        assert_eq!(
            offer_for(&graph, loose_id, NewTaskRole::Subtask, &[target]),
            Offer::Nests(target)
        );
    }

    #[test]
    fn subtask_mode_offers_the_blocker_link_instead_of_stealing_a_filed_task() {
        // Re-parenting would pull the task out of wherever it already sits.
        // That is never what typing a name it happens to share meant.
        let graph = fixture::build();
        let filed = id_of(&graph, "design schema");
        let target = id_of(&graph, "buy a plant");
        let home = graph.parent(filed).expect("fixture files this one");

        let offer = offer_for(&graph, filed, NewTaskRole::Subtask, &[target]);
        let Offer::NestingUnavailable { why, blocks } = &offer else {
            panic!("expected the blocker fallback, got {offer:?}");
        };
        assert!(why.contains("already filed under"), "{why}");
        assert_eq!(blocks, &vec![target]);

        let next = with_links(&graph, &offer.edges(filed)).unwrap();
        assert_eq!(next.parent(filed), Some(home), "still filed where it was");
        assert!(next.are_linked(filed, target, EdgeKind::Blocks));
    }

    #[test]
    fn an_integration_container_is_never_re_parented_by_typing_its_name() {
        // Containers are goals with short, guessable titles — "Work", "Azure".
        // Nesting one would drag every imported ticket under the selection.
        let mut graph = fixture::build();
        let target = id_of(&graph, "buy a plant");
        let container = dagdo_config::ensure_path(&mut graph, "Work").unwrap();

        let offer = offer_for(&graph, container, NewTaskRole::Subtask, &[target]);
        let Offer::NestingUnavailable { why, .. } = &offer else {
            panic!("a goal must not be offered for nesting, got {offer:?}");
        };
        assert!(why.contains("top of a tree"), "{why}");

        let next = with_links(&graph, &offer.edges(container)).unwrap();
        assert_eq!(next.parent(container), None, "still a top-level container");
    }

    #[test]
    fn several_selected_falls_back_rather_than_picking_a_parent_at_random() {
        let mut graph = fixture::build();
        let one = id_of(&graph, "buy a plant");
        let two = id_of(&graph, "design schema");

        let loose = Task::new("Sprint 2").with_created_at(99);
        let loose_id = loose.id;
        graph.insert_task(loose);

        let offer = offer_for(&graph, loose_id, NewTaskRole::Subtask, &[one, two]);
        let Offer::NestingUnavailable { why, blocks } = &offer else {
            panic!("expected the blocker fallback, got {offer:?}");
        };
        assert!(why.contains("one parent"), "{why}");
        assert_eq!(blocks, &vec![one, two], "it can block both, though");
    }

    #[test]
    fn nothing_selected_leaves_nothing_to_link() {
        let graph = fixture::build();
        let existing = id_of(&graph, "buy a plant");

        for role in [NewTaskRole::Blocker, NewTaskRole::Subtask] {
            assert_eq!(offer_for(&graph, existing, role, &[]), Offer::Nothing);
            assert!(
                offer_for(&graph, existing, role, &[])
                    .edges(existing)
                    .is_empty()
            );
        }
    }

    #[test]
    fn an_illegal_link_is_refused_before_the_button_is_pressed() {
        // Selecting a task and typing its own name asks it to block itself.
        let graph = fixture::build();
        let existing = id_of(&graph, "buy a plant");

        let offer = offer_for(&graph, existing, NewTaskRole::Blocker, &[existing]);
        assert!(with_links(&graph, &offer.edges(existing)).is_err());
    }

    #[test]
    fn a_parent_is_not_offered_as_a_blocker_of_its_own_child() {
        // Invariant 4: containment already orders that pair.
        let graph = fixture::build();
        let parent = id_of(&graph, "backend");
        let child = id_of(&graph, "design schema");

        let offer = offer_for(&graph, parent, NewTaskRole::Blocker, &[child]);
        let refusal = with_links(&graph, &offer.edges(parent)).unwrap_err();
        assert!(refusal.contains("already related"), "{refusal}");
    }

    #[test]
    fn a_refused_link_leaves_the_graph_untouched() {
        // All-or-nothing: one bad target must not draw the arrows that came
        // before it in the same offer.
        let graph = fixture::build();
        let existing = id_of(&graph, "backend");
        let fine = id_of(&graph, "buy a plant");
        let child = id_of(&graph, "design schema");

        let offer = offer_for(&graph, existing, NewTaskRole::Blocker, &[fine, child]);
        assert!(with_links(&graph, &offer.edges(existing)).is_err());
        assert!(
            !graph.are_linked(existing, fine, EdgeKind::Blocks),
            "the original graph is never the thing being edited"
        );
    }

    #[test]
    fn matches_are_told_apart_by_where_they_sit() {
        let graph = fixture::build();
        assert_eq!(
            where_it_lives(&graph, id_of(&graph, "ship v1")),
            "at the top level"
        );
        assert_eq!(
            where_it_lives(&graph, id_of(&graph, "design schema")),
            "ship v1 / backend",
            "outermost first, the way the canvas draws it"
        );
    }

    #[test]
    fn creating_another_anyway_produces_a_second_task_with_its_own_id() {
        let mut graph = fixture::build();
        let existing = id_of(&graph, "buy a plant");
        let before = graph.len();

        let made = create_attached(
            &mut graph,
            "buy a plant".into(),
            NewTaskRole::Blocker,
            &[],
            None,
        )
        .unwrap();

        assert_ne!(made, existing, "identity is the id, not the title");
        assert_eq!(graph.len(), before + 1);
        assert_eq!(same_title(&graph, "buy a plant").len(), 2);
    }

    #[test]
    fn focusing_an_empty_task_gives_an_empty_canvas_not_an_error() {
        let graph = fixture::build();
        let leaf = id_of(&graph, "buy a plant");
        // Nothing to show yet — which is the point, it is a surface to fill.
        assert!(descendants_of(&graph, leaf).is_empty());
    }

    #[test]
    fn a_task_created_inside_a_focus_lands_inside_it() {
        let mut graph = fixture::build();
        let leaf = id_of(&graph, "buy a plant");

        let fresh = create(&mut graph, "choose a pot", Some(leaf));

        assert_eq!(graph.parent(fresh), Some(leaf));
        assert!(descendants_of(&graph, leaf).contains(&fresh), "and so is visible");
        graph.validate().unwrap();
    }

    #[test]
    fn without_a_focus_a_new_task_stays_at_the_top_level() {
        let mut graph = fixture::build();
        let fresh = create(&mut graph, "loose end", None);
        assert_eq!(graph.parent(fresh), None);
    }

    #[test]
    fn a_focused_leaf_becomes_a_container_once_filled() {
        // The whole flow: focus something empty, add to it, come back out and
        // it is now a box with contents.
        let mut graph = fixture::build();
        let leaf = id_of(&graph, "buy a plant");
        assert!(graph.children(leaf).is_empty());

        create(&mut graph, "choose a pot", Some(leaf));
        create(&mut graph, "buy soil", Some(leaf));

        assert_eq!(graph.children(leaf).len(), 2);
        // A parent with unfinished children is no longer actionable itself.
        assert!(!graph.actionable().contains(&leaf));
        graph.validate().unwrap();
    }

    #[test]
    fn a_new_task_can_be_both_inside_the_frame_and_blocked_by_a_selection() {
        // `q` off a selected task still makes a dependent; the frame decides
        // where it lives, the selection decides what it waits on.
        let mut graph = fixture::build();
        let frame = id_of(&graph, "backend");
        let blocker = id_of(&graph, "design schema");

        let fresh = create(&mut graph, "write migrations", Some(frame));
        graph.link(blocker, fresh, EdgeKind::Blocks).unwrap();

        assert_eq!(graph.parent(fresh), Some(frame));
        assert_eq!(graph.blockers(fresh), vec![blocker]);
        graph.validate().unwrap();
    }
}

#[cfg(test)]
mod forced_open_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    #[test]
    fn a_search_prises_open_the_boxes_hiding_its_matches() {
        let graph = fixture::build();
        let open = forced_open(&graph, Some("dsch"), &HashSet::new());

        assert!(open.contains(&id_of(&graph, "backend")), "the parent");
        assert!(open.contains(&id_of(&graph, "ship v1")), "and the one above");
    }

    #[test]
    fn boxes_with_no_match_inside_are_left_alone() {
        let graph = fixture::build();
        let open = forced_open(&graph, Some("dsch"), &HashSet::new());
        assert!(!open.contains(&id_of(&graph, "frontend")));
    }

    #[test]
    fn no_search_forces_nothing_open() {
        // The actionable filter deliberately leaves boxes shut: a closed box
        // with a count is the signal that there is work inside.
        let graph = fixture::build();
        assert!(forced_open(&graph, None, &HashSet::new()).is_empty());
        assert!(forced_open(&graph, Some("   "), &HashSet::new()).is_empty());
    }

    #[test]
    fn a_box_shut_by_hand_stays_shut() {
        // An explicit gesture outranks the automatic opening, even though it
        // hides a match.
        let graph = fixture::build();
        let backend = id_of(&graph, "backend");
        let by_hand: HashSet<TaskId> = [backend].into_iter().collect();

        let open = forced_open(&graph, Some("dsch"), &by_hand);
        assert!(!open.contains(&backend));
    }

    #[test]
    fn shutting_an_inner_box_does_not_shut_its_parent() {
        let graph = fixture::build();
        let by_hand: HashSet<TaskId> = [id_of(&graph, "backend")].into_iter().collect();

        let open = forced_open(&graph, Some("dsch"), &by_hand);
        assert!(
            open.contains(&id_of(&graph, "ship v1")),
            "the outer box still opens; only the one you shut stays shut"
        );
    }

    #[test]
    fn nothing_is_written_back_to_the_stored_collapse_set() {
        // Forcing open is subtracted at layout time, so clearing the search
        // restores exactly what was shut without any bookkeeping to get wrong.
        let graph = fixture::build();
        let stored: HashSet<TaskId> = [id_of(&graph, "backend")].into_iter().collect();

        let while_searching: HashSet<TaskId> = stored
            .difference(&forced_open(&graph, Some("dsch"), &HashSet::new()))
            .copied()
            .collect();
        assert!(while_searching.is_empty(), "open while the search is on");

        let after: HashSet<TaskId> = stored
            .difference(&forced_open(&graph, None, &HashSet::new()))
            .copied()
            .collect();
        assert_eq!(after, stored, "and shut again the moment it is cleared");
    }
}

#[cfg(test)]
mod focus_collapse_tests {
    use super::*;
    use crate::fixture;
    use dagdo_layout::{Options, layout};

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    /// The visible set for a focus, with the collapse marks the frame implies
    /// already discounted — mirroring what the layout memo does.
    fn focused_layout(
        graph: &TaskGraph,
        frame: TaskId,
        collapsed: &[TaskId],
    ) -> dagdo_layout::Layout {
        let inside = descendants_of(graph, frame);
        let hidden: HashSet<TaskId> = graph
            .tasks()
            .map(|t| t.id)
            .filter(|id| !inside.contains(id))
            .collect();

        let mut shut: HashSet<TaskId> = collapsed.iter().copied().collect();
        for id in frame_and_ancestors(graph, frame) {
            shut.remove(&id);
        }

        layout(
            graph,
            &Options {
                collapsed: shut,
                hidden,
                ..Default::default()
            },
        )
    }

    #[test]
    fn focusing_a_collapsed_task_still_shows_what_is_inside() {
        // The reported bug: the frame's own collapse mark anchored the whole
        // subtree to a box the focus filter had already hidden.
        let graph = fixture::build();
        let backend = id_of(&graph, "backend");

        let laid_out = focused_layout(&graph, backend, &[backend]);

        assert!(
            laid_out.node(id_of(&graph, "design schema")).is_some(),
            "the contents must appear, not vanish with the frame"
        );
        assert!(laid_out.node(id_of(&graph, "build API")).is_some());
    }

    #[test]
    fn a_collapsed_ancestor_of_the_frame_is_equally_harmless() {
        // Same failure one level up: `ship v1` is not drawn while focused on
        // backend, so its collapse mark must not swallow the subtree either.
        let graph = fixture::build();
        let backend = id_of(&graph, "backend");
        let ship = id_of(&graph, "ship v1");

        let laid_out = focused_layout(&graph, backend, &[ship]);
        assert!(laid_out.node(id_of(&graph, "design schema")).is_some());
    }

    #[test]
    fn collapse_marks_inside_the_frame_are_still_honoured() {
        // Only the frame and its ancestors are discounted. A box shut *within*
        // the focus should stay shut.
        let mut graph = fixture::build();
        let backend = id_of(&graph, "backend");
        let schema = id_of(&graph, "design schema");
        let deep = Task::new("write the migration").with_created_at(60);
        let deep_id = deep.id;
        graph.insert_task(deep);
        graph.link(deep_id, schema, EdgeKind::SubtaskOf).unwrap();

        let laid_out = focused_layout(&graph, backend, &[schema]);

        assert!(laid_out.node(schema).is_some(), "the shut box is drawn");
        assert!(laid_out.node(schema).unwrap().is_collapsed);
        assert!(laid_out.node(deep_id).is_none(), "its contents stay hidden");
    }

    #[test]
    fn the_chain_stops_at_the_top() {
        let graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let chain = frame_and_ancestors(&graph, schema);

        assert_eq!(chain.len(), 3, "schema, backend, ship v1");
        assert!(chain.contains(&schema));
        assert!(chain.contains(&id_of(&graph, "ship v1")));
        assert!(!chain.contains(&id_of(&graph, "buy a plant")));
    }
}

#[cfg(test)]
mod direction_tests {
    use super::*;
    use crate::fixture;
    use dagdo_layout::{Options, layout};

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    /// What `q` does now: the new task goes upstream of the selection.
    fn create_upstream(graph: &mut TaskGraph, title: &str, of: &[TaskId]) -> TaskId {
        let task = Task::new(title).with_created_at(next_ordinal(graph));
        let id = task.id;
        graph.insert_task(task);
        for downstream in of {
            graph.link(id, *downstream, EdgeKind::Blocks).unwrap();
        }
        id
    }

    #[test]
    fn a_typed_task_blocks_what_was_selected() {
        // Breaking a task into the smaller things that must happen first is the
        // common motion; queuing work behind it is the rarer one.
        let mut graph = fixture::build();
        let goal = id_of(&graph, "buy a plant");

        let step = create_upstream(&mut graph, "choose a pot", &[goal]);

        assert_eq!(graph.blockers(goal), vec![step]);
        assert!(graph.blocking(step).contains(&goal));
        assert!(!graph.actionable().contains(&goal), "the goal now waits");
        assert!(graph.actionable().contains(&step));
        graph.validate().unwrap();
    }

    #[test]
    fn several_selected_tasks_all_end_up_waiting_on_the_new_one() {
        let mut graph = fixture::build();
        let a = id_of(&graph, "buy a plant");
        let b = id_of(&graph, "design schema");

        let step = create_upstream(&mut graph, "shared prerequisite", &[a, b]);

        assert_eq!(graph.blocking(step).len(), 2);
        graph.validate().unwrap();
    }

    #[test]
    fn dragging_a_blocker_past_what_it_blocks_is_detected() {
        // The gesture: shove a task downstream of its neighbour to say the
        // dependency runs the other way.
        let mut graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let api = id_of(&graph, "build API");
        assert!(graph.blockers(api).contains(&schema));

        let laid_out = layout(&graph, &Options::default());
        let mut offsets: Offsets = HashMap::new();
        // Push it far past, on the horizontal axis the default flow uses.
        offsets.insert(schema, (2000.0, 0.0));

        let flips = crossed_dependencies(&graph, &laid_out, &offsets, false, schema);
        assert_eq!(flips, vec![(schema, api)]);
        let _ = &mut graph;
    }

    #[test]
    fn a_small_nudge_never_reverses_anything() {
        // Boxes have to clear each other completely, or moving a task a few
        // pixels would quietly rewrite the graph.
        let graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let laid_out = layout(&graph, &Options::default());

        let mut offsets: Offsets = HashMap::new();
        offsets.insert(schema, (12.0, 4.0));

        assert!(crossed_dependencies(&graph, &laid_out, &offsets, false, schema).is_empty());
    }

    #[test]
    fn staying_put_reverses_nothing() {
        let graph = fixture::build();
        let laid_out = layout(&graph, &Options::default());
        for task in graph.tasks() {
            assert!(
                crossed_dependencies(&graph, &laid_out, &HashMap::new(), false, task.id)
                    .is_empty(),
                "{} moved without being dragged",
                task.title
            );
        }
    }

    #[test]
    fn the_axis_follows_the_flow() {
        // A horizontal shove means nothing when the diagram runs downward.
        let graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        let laid_out = layout(&graph, &Options::default());

        let mut sideways: Offsets = HashMap::new();
        sideways.insert(schema, (2000.0, 0.0));

        assert!(
            crossed_dependencies(&graph, &laid_out, &sideways, true, schema).is_empty(),
            "moving sideways is not moving downstream when the flow is vertical"
        );
    }
}

#[cfg(test)]
mod sync_review_tests {
    use super::*;
    use dagdo_sync::{Base, RemoteItem};

    fn fetched(label: &str, provider: &'static str, items: Vec<RemoteItem>) -> crate::integrations::Fetched {
        crate::integrations::Fetched {
            provider,
            label: label.into(),
            parent_path: "Work".into(),
            base_path: std::path::PathBuf::from("/dev/null/sync.json"),
            base: Base::new(provider),
            items,
        }
    }

    fn remote(key: &str, title: &str, status: Status) -> RemoteItem {
        RemoteItem {
            key: key.into(),
            title: title.into(),
            notes: String::new(),
            status,
            parent: None,
            blockers: Vec::new(),
            url: None,
            skip_if_new: false,
        }
    }

    fn review(batch: Vec<crate::integrations::Fetched>) -> SyncReview {
        let graph = TaskGraph::new();
        let groups = plan_of(&graph, &batch);
        SyncReview { batch, problems: Vec::new(), groups }
    }

    #[test]
    fn an_incoming_item_is_listed_as_new() {
        let pending = review(vec![fetched(
            "Org/Project",
            "ado",
            vec![remote("467", "Fix the parser", Status::Open)],
        )]);

        let rows: Vec<&ReviewRow> = pending.rows().collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Fix the parser");
        assert_eq!(rows[0].key, "467");
        assert_eq!(rows[0].what, "new");
        assert!(rows[0].creating);
    }

    #[test]
    fn previewing_leaves_the_graph_alone() {
        // The whole point: the dialog is shown before anything is written, so
        // working out what to show must not be what writes it.
        let graph = TaskGraph::new();
        let batch = vec![fetched("Org/Project", "ado", vec![remote("467", "Fix it", Status::Open)])];

        let plan = plan_of(&graph, &batch);

        assert_eq!(plan[0].rows.len(), 1, "it found something to do");
        assert!(graph.is_empty(), "and did none of it");
    }

    #[test]
    fn nothing_is_held_back_until_a_row_is_x_ed_out() {
        let pending = review(vec![fetched(
            "Org/Project",
            "ado",
            vec![remote("467", "Fix it", Status::Open)],
        )]);

        assert!(pending.held().is_empty());
    }

    #[test]
    fn an_excluded_row_is_held_back_by_provider_and_key() {
        let mut pending = review(vec![fetched(
            "Org/Project",
            "ado",
            vec![remote("467", "Fix it", Status::Open), remote("468", "Other", Status::Open)],
        )]);
        pending.groups[0].rows[0].excluded = true;

        let held = pending.held();
        assert!(held.contains("ado/467"));
        assert_eq!(held.len(), 1, "the row left alone is not held");
    }

    #[test]
    fn two_trackers_sharing_a_key_do_not_hold_each_others_rows() {
        // Work item numbers are only unique within a tracker, so an unqualified
        // key would have one X strike out two different items.
        let mut pending = review(vec![
            fetched("Org/Project", "ado", vec![remote("12", "ADO twelve", Status::Open)]),
            fetched("me/repo", "github", vec![remote("12", "Issue twelve", Status::Open)]),
        ]);
        pending.groups[0].rows[0].excluded = true;

        let held = pending.held();
        assert_eq!(held.len(), 1);
        assert!(held.contains("ado/12"));
        assert!(!held.contains("github/12"));
    }

    #[test]
    fn each_tracker_gets_its_own_group() {
        let pending = review(vec![
            fetched("Org/Project", "ado", vec![remote("12", "A", Status::Open)]),
            fetched("me/repo", "github", vec![remote("13", "B", Status::Open)]),
        ]);

        assert_eq!(pending.groups.len(), 2);
        assert_eq!(pending.groups[0].label, "Org/Project");
        assert_eq!(pending.groups[1].label, "me/repo");
    }

    #[test]
    fn an_already_finished_item_is_not_offered() {
        // It would never have been imported, so listing it would ask about
        // something that was not going to happen.
        let pending = review(vec![fetched(
            "Org/Project",
            "ado",
            vec![remote("467", "long done", Status::Done)],
        )]);

        assert_eq!(pending.rows().count(), 0);
    }

    #[test]
    fn a_status_move_reads_as_one() {
        let mut graph = TaskGraph::new();
        let mut base = Base::new("ado");
        let open = [remote("467", "Fix it", Status::Open)];
        let parent = dagdo_config::ensure_path(&mut graph, "Work");
        dagdo_sync::reconcile(&mut graph, &mut base, &open, parent, &dagdo_sync::Policy::default());

        let mut item = fetched("Org/Project", "ado", vec![remote("467", "Fix it", Status::Done)]);
        item.base = base;
        let plan = plan_of(&graph, &[item]);

        assert_eq!(plan[0].rows[0].what, "open → done");
        assert!(!plan[0].rows[0].creating);
    }

    #[test]
    fn statuses_are_worded_the_same_way_everywhere() {
        assert_eq!(status_word(Status::Open), "open");
        assert_eq!(status_word(Status::Done), "done");
        assert_eq!(status_word(Status::Dropped), "dropped");
    }
}

#[cfg(test)]
mod suggest_tests {
    use super::*;

    fn task(graph: &mut TaskGraph, title: &str) -> TaskId {
        let ordinal = next_ordinal(graph);
        let task = Task::new(title).with_created_at(ordinal);
        let id = task.id;
        graph.insert_task(task);
        id
    }

    fn titles(rows: &[SuggestRow]) -> Vec<&str> {
        rows.iter().map(|r| r.title.as_str()).collect()
    }

    #[test]
    fn a_single_character_suggests_nothing() {
        // It fuzzy-matches most of a graph, so it would open a wall of noise on
        // the first keystroke of every task anyone types.
        let mut graph = TaskGraph::new();
        task(&mut graph, "design schema");

        let rows = suggestions_for(&graph, "d", NewTaskRole::Blocker, &[]);
        assert!(rows.is_empty());
    }

    #[test]
    fn two_characters_are_enough() {
        let mut graph = TaskGraph::new();
        task(&mut graph, "design schema");

        let rows = suggestions_for(&graph, "ds", NewTaskRole::Blocker, &[]);
        assert_eq!(titles(&rows), vec!["design schema"]);
    }

    #[test]
    fn matching_is_fuzzy_like_the_search_box() {
        let mut graph = TaskGraph::new();
        task(&mut graph, "design schema");
        task(&mut graph, "buy a plant");

        let rows = suggestions_for(&graph, "dsch", NewTaskRole::Blocker, &[]);
        assert_eq!(titles(&rows), vec!["design schema"]);
    }

    #[test]
    fn an_exact_query_is_honoured_here_too() {
        let mut graph = TaskGraph::new();
        task(&mut graph, "Sprint 2");
        task(&mut graph, "sprint 2");

        let rows = suggestions_for(&graph, "!Sprint", NewTaskRole::Blocker, &[]);
        assert_eq!(titles(&rows), vec!["Sprint 2"], "case must match");
    }

    #[test]
    fn the_closest_name_comes_first() {
        let mut graph = TaskGraph::new();
        task(&mut graph, "fix the parser tests");
        task(&mut graph, "parser");

        let rows = suggestions_for(&graph, "parser", NewTaskRole::Blocker, &[]);
        assert_eq!(titles(&rows), vec!["parser", "fix the parser tests"]);
    }

    #[test]
    fn the_list_is_capped() {
        let mut graph = TaskGraph::new();
        for n in 0..20 {
            task(&mut graph, &format!("parser {n}"));
        }

        let rows = suggestions_for(&graph, "parser", NewTaskRole::Blocker, &[]);
        assert_eq!(rows.len(), SUGGEST_LIMIT);
    }

    #[test]
    fn ties_are_broken_by_title_so_the_list_does_not_reshuffle() {
        // The cursor is an index into this list. If equal scores came back in
        // hash order, the row under the highlight would change between renders
        // without the highlight moving.
        let mut graph = TaskGraph::new();
        task(&mut graph, "parser b");
        task(&mut graph, "parser a");

        let once = suggestions_for(&graph, "parser", NewTaskRole::Blocker, &[]);
        let twice = suggestions_for(&graph, "parser", NewTaskRole::Blocker, &[]);
        assert_eq!(titles(&once), vec!["parser a", "parser b"]);
        assert_eq!(titles(&once), titles(&twice));
    }

    #[test]
    fn the_selected_task_is_never_suggested() {
        // It would be offered as a blocker of itself, which is a one-node cycle
        // and always refused — a row that can never be taken.
        let mut graph = TaskGraph::new();
        let schema = task(&mut graph, "design schema");
        task(&mut graph, "design schema tests");

        let rows = suggestions_for(&graph, "design", NewTaskRole::Blocker, &[schema]);
        assert_eq!(titles(&rows), vec!["design schema tests"]);
    }

    #[test]
    fn with_something_selected_a_row_offers_a_blocker_link() {
        let mut graph = TaskGraph::new();
        let target = task(&mut graph, "ship it");
        task(&mut graph, "design schema");

        let rows = suggestions_for(&graph, "design", NewTaskRole::Blocker, &[target]);
        assert_eq!(rows[0].verb, "blocker");
        assert!(rows[0].refusal.is_none());
    }

    #[test]
    fn with_nothing_selected_a_row_offers_to_go_and_look() {
        // There is no link to make, so the useful answer to "does this already
        // exist?" is to show you the one that does.
        let mut graph = TaskGraph::new();
        task(&mut graph, "design schema");

        let rows = suggestions_for(&graph, "design", NewTaskRole::Blocker, &[]);
        assert_eq!(rows[0].verb, "go to");
        assert!(rows[0].refusal.is_none(), "going to it is never refused");
    }

    #[test]
    fn subtask_mode_offers_nesting_when_there_is_no_parent_to_lose() {
        let mut graph = TaskGraph::new();
        let parent = task(&mut graph, "backend");
        task(&mut graph, "design schema");

        let rows = suggestions_for(&graph, "design", NewTaskRole::Subtask, &[parent]);
        assert_eq!(rows[0].verb, "nest");
    }

    #[test]
    fn subtask_mode_falls_back_to_a_blocker_for_a_task_already_filed() {
        // Same rule the duplicate dialog follows: nesting would re-parent it,
        // dragging whatever it contains along with it.
        let mut graph = TaskGraph::new();
        let target = task(&mut graph, "ship it");
        let container = task(&mut graph, "Work");
        let filed = task(&mut graph, "design schema");
        graph.link(filed, container, EdgeKind::SubtaskOf).unwrap();

        let rows = suggestions_for(&graph, "design", NewTaskRole::Subtask, &[target]);
        assert_eq!(rows[0].verb, "blocker");
    }

    #[test]
    fn a_link_that_would_cycle_says_so_on_the_row() {
        // `ship it` already waits on `design schema`, so making `design schema`
        // wait on `ship it` is a two-node cycle. The row has to say that before
        // ⏎, not after.
        let mut graph = TaskGraph::new();
        let schema = task(&mut graph, "design schema");
        let ship = task(&mut graph, "ship it");
        graph.link(schema, ship, EdgeKind::Blocks).unwrap();

        let rows = suggestions_for(&graph, "ship", NewTaskRole::Blocker, &[schema]);
        assert_eq!(titles(&rows), vec!["ship it"]);
        assert!(rows[0].refusal.is_some(), "a cycle must be reported");
    }

    #[test]
    fn a_finished_task_is_still_suggested_and_marked() {
        // Wiring next sprint against the last one is the point, not an edge
        // case — the same call the duplicate dialog makes.
        let mut graph = TaskGraph::new();
        let done = task(&mut graph, "Sprint 1");
        graph.modify(done, |t| t.status = Status::Done).unwrap();

        let rows = suggestions_for(&graph, "Sprint", NewTaskRole::Blocker, &[]);
        assert_eq!(titles(&rows), vec!["Sprint 1"]);
        assert_eq!(rows[0].status.as_deref(), Some("done"));
    }

    #[test]
    fn a_row_says_where_the_task_lives() {
        let mut graph = TaskGraph::new();
        let container = task(&mut graph, "Work");
        let filed = task(&mut graph, "design schema");
        graph.link(filed, container, EdgeKind::SubtaskOf).unwrap();

        let rows = suggestions_for(&graph, "design", NewTaskRole::Blocker, &[]);
        assert_eq!(rows[0].where_it_lives, "Work");
    }

    #[test]
    fn nothing_matching_means_no_picker() {
        let mut graph = TaskGraph::new();
        task(&mut graph, "design schema");

        let rows = suggestions_for(&graph, "zzzz", NewTaskRole::Blocker, &[]);
        assert!(rows.is_empty());
    }

    #[test]
    fn an_empty_graph_suggests_nothing() {
        let rows = suggestions_for(&TaskGraph::new(), "anything", NewTaskRole::Blocker, &[]);
        assert!(rows.is_empty());
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;
    use dagdo_layout::layout as run_layout;

    fn selection(ids: &[TaskId]) -> HashSet<TaskId> {
        ids.iter().copied().collect()
    }

    fn add(graph: &mut TaskGraph, title: &str) -> TaskId {
        let ordinal = next_ordinal(graph);
        let task = Task::new(title).with_created_at(ordinal);
        let id = task.id;
        graph.insert_task(task);
        id
    }

    /// Everything drawn, as the canvas draws it when no filter is on.
    fn shown(graph: &TaskGraph) -> Layout {
        run_layout(graph, &Options::default())
    }

    /// Drawn with `hidden` filtered out, standing in for the `a`, `c` and search
    /// filters — all of which reach the layout the same way.
    fn shown_without(graph: &TaskGraph, hidden: &[TaskId]) -> Layout {
        run_layout(
            graph,
            &Options {
                hidden: hidden.iter().copied().collect(),
                ..Default::default()
            },
        )
    }

    /// A container with two open children, and nothing else.
    fn tree() -> (TaskGraph, TaskId, Vec<TaskId>) {
        let mut graph = TaskGraph::new();
        let parent = add(&mut graph, "backend");
        let first = add(&mut graph, "design schema");
        let second = add(&mut graph, "build API");
        graph.link(first, parent, EdgeKind::SubtaskOf).unwrap();
        graph.link(second, parent, EdgeKind::SubtaskOf).unwrap();
        (graph, parent, vec![first, second])
    }

    // ---- what counts as a stop ---------------------------------------------

    #[test]
    fn the_top_level_boxes_are_the_stops() {
        let (graph, parent, _) = tree();
        assert_eq!(navigable(&graph, &shown(&graph), None), vec![parent]);
    }

    #[test]
    fn the_children_are_the_stops_one_level_down() {
        let (graph, parent, children) = tree();
        assert_eq!(navigable(&graph, &shown(&graph), Some(parent)), children);
    }

    #[test]
    fn nested_boxes_are_not_stops_at_the_level_above() {
        // What keeps ⇥ orthogonal to the brackets: it chooses a sibling, and the
        // brackets change level. Reaching a child means pressing `]` first.
        let (graph, parent, children) = tree();
        let level = navigable(&graph, &shown(&graph), None);
        assert_eq!(level, vec![parent]);
        for child in &children {
            assert!(!level.contains(child), "a child is not a stop up here");
        }
    }

    #[test]
    fn a_finished_task_is_still_a_stop_while_it_is_on_screen() {
        // The change asked for: ⇥ cycles what you can see. Narrowing that is the
        // `c` and `a` filters' job, and filtering twice would skip a box that is
        // plainly there.
        let (mut graph, parent, children) = tree();
        graph.modify(children[0], |t| t.status = Status::Done).unwrap();

        assert_eq!(navigable(&graph, &shown(&graph), Some(parent)), children);
    }

    #[test]
    fn a_blocked_task_is_still_a_stop() {
        let (mut graph, parent, children) = tree();
        graph.link(children[1], children[0], EdgeKind::Blocks).unwrap();

        assert_eq!(navigable(&graph, &shown(&graph), Some(parent)), children);
    }

    #[test]
    fn a_box_a_filter_has_hidden_is_not_a_stop() {
        // The other half of the same rule: hidden means hidden, whichever filter
        // did it. Cycling onto a box that is not drawn would select nothing
        // visible and look broken.
        let (graph, parent, children) = tree();
        let layout = shown_without(&graph, &[children[0]]);

        assert_eq!(navigable(&graph, &layout, Some(parent)), vec![children[1]]);
    }

    #[test]
    fn stops_are_ordered_by_when_they_were_added() {
        // Not by position: the cycle must not reshuffle when the layout reflows.
        let (graph, parent, children) = tree();
        assert_eq!(navigable(&graph, &shown(&graph), Some(parent)), children);
    }

    #[test]
    fn an_empty_frame_has_no_stops() {
        let (graph, _, children) = tree();
        assert!(navigable(&graph, &shown(&graph), Some(children[0])).is_empty());
    }

    // ---- cycling -----------------------------------------------------------

    #[test]
    fn cycling_starts_at_the_first_stop_when_nothing_is_selected() {
        // What makes ⇥ a way in as well as a way along.
        let (graph, parent, children) = tree();
        let level = navigable(&graph, &shown(&graph), Some(parent));
        assert_eq!(cycle_to(&level, &selection(&[]), false), Some(children[0]));
    }

    #[test]
    fn cycling_backwards_from_nothing_lands_on_the_last() {
        // So ⇧⇥ reaches the far end in one press rather than a full lap.
        let (graph, parent, children) = tree();
        let level = navigable(&graph, &shown(&graph), Some(parent));
        assert_eq!(cycle_to(&level, &selection(&[]), true), Some(children[1]));
    }

    #[test]
    fn cycling_advances_and_wraps_round() {
        let (graph, parent, children) = tree();
        let level = navigable(&graph, &shown(&graph), Some(parent));

        assert_eq!(
            cycle_to(&level, &selection(&[children[0]]), false),
            Some(children[1])
        );
        assert_eq!(
            cycle_to(&level, &selection(&[children[1]]), false),
            Some(children[0]),
            "past the end comes back to the start"
        );
    }

    #[test]
    fn cycling_backwards_wraps_the_other_way() {
        let (graph, parent, children) = tree();
        let level = navigable(&graph, &shown(&graph), Some(parent));
        assert_eq!(
            cycle_to(&level, &selection(&[children[0]]), true),
            Some(children[1])
        );
    }

    #[test]
    fn a_selection_from_another_subtree_starts_the_cycle_over() {
        // The selected task is not at this level, so there is no position to
        // advance from — beginning again beats doing nothing.
        let (graph, parent, children) = tree();
        let level = navigable(&graph, &shown(&graph), Some(parent));
        assert_eq!(cycle_to(&level, &selection(&[parent]), false), Some(children[0]));
    }

    #[test]
    fn several_selected_starts_the_cycle_over_too() {
        let (graph, parent, children) = tree();
        let level = navigable(&graph, &shown(&graph), Some(parent));
        assert_eq!(cycle_to(&level, &selection(&children), false), Some(children[0]));
    }

    #[test]
    fn cycling_an_empty_level_goes_nowhere() {
        assert_eq!(cycle_to(&[], &selection(&[]), false), None);
        assert_eq!(cycle_to(&[], &selection(&[]), true), None);
    }

    // ---- going down and coming back up -------------------------------------

    #[test]
    fn going_down_lands_on_work_rather_than_merely_the_first_box() {
        // `build API` blocks `design schema`, so the first box by insertion is
        // the blocked one and only the second can be started. Landing on the
        // work is what lets `]` be pressed again with intent.
        let (mut graph, parent, children) = tree();
        let (blocked, ready) = (children[0], children[1]);
        graph.link(ready, blocked, EdgeKind::Blocks).unwrap();

        assert_eq!(
            navigable(&graph, &shown(&graph), Some(parent)),
            vec![blocked, ready],
            "the blocked one is still first in the cycle"
        );
        assert_eq!(
            landing(&graph, &shown(&graph), parent),
            Some(ready),
            "but the descent skips it for something startable"
        );
    }

    #[test]
    fn going_down_into_blocked_work_still_lands_somewhere() {
        // A branch where nothing can be started is still worth walking, so the
        // descent must not dead-end.
        let (mut graph, parent, children) = tree();
        let outside = add(&mut graph, "sign the contract");
        graph.link(outside, parent, EdgeKind::Blocks).unwrap();

        let landed = landing(&graph, &shown(&graph), parent);
        assert_eq!(landed, Some(children[0]), "the first visible box");
    }

    #[test]
    fn going_down_into_an_empty_task_lands_on_nothing() {
        // Focusing an empty task is deliberate — it is how you get a clean
        // surface to break it down on — so there is nothing to select.
        let (graph, _, children) = tree();
        assert_eq!(landing(&graph, &shown(&graph), children[0]), None);
    }

    #[test]
    fn going_down_never_lands_on_something_a_filter_hid() {
        let (graph, parent, children) = tree();
        let layout = shown_without(&graph, &[children[0]]);
        assert_eq!(landing(&graph, &layout, parent), Some(children[1]));
    }

    #[test]
    fn coming_back_up_returns_to_the_task_just_left() {
        // `[` then `]` has to be a round trip, or walking back up loses your
        // place in the tree.
        let (_, parent, _) = tree();
        let mut focus = vec![parent];
        let left = focus.pop();
        assert_eq!(left, Some(parent), "the popped frame is what gets selected");
        assert!(focus.is_empty());
    }

    #[test]
    fn one_selected_task_is_what_going_down_descends_into() {
        let id = TaskId::new();
        assert_eq!(focus_target(&selection(&[id])), Some(id));
    }

    #[test]
    fn nothing_selected_means_there_is_nowhere_to_go_down_to() {
        assert_eq!(focus_target(&selection(&[])), None);
    }

    #[test]
    fn several_selected_is_a_question_with_no_answer() {
        // Picking one out of an unordered selection would be a coin toss, and
        // the wrong guess hides the rest of the graph behind the wrong subtree.
        let ids = [TaskId::new(), TaskId::new(), TaskId::new()];
        assert_eq!(focus_target(&selection(&ids)), None);
    }

    #[test]
    fn a_press_and_release_on_a_box_no_longer_carries_focus_intent() {
        // The regression guard for dropping click-to-focus: `Drag::Node` does
        // not even record whether the box was already selected, so nothing on
        // the release path can decide to focus. This would not compile if the
        // field came back.
        let drag = Drag::Node { id: TaskId::new(), x: 0.0, y: 0.0, moved: false };
        let Drag::Node { moved, .. } = drag else {
            panic!("wrong variant");
        };
        assert!(!moved, "a click that never moved is a selection, nothing more");
    }
}

#[cfg(test)]
mod collapse_tests {
    use super::*;
    use dagdo_layout::layout as run_layout;

    fn add(graph: &mut TaskGraph, title: &str) -> TaskId {
        let ordinal = next_ordinal(graph);
        let task = Task::new(title).with_created_at(ordinal);
        let id = task.id;
        graph.insert_task(task);
        id
    }

    /// `outer` contains `middle`, which contains `leaf`.
    fn nested() -> (TaskGraph, TaskId, TaskId, TaskId) {
        let mut graph = TaskGraph::new();
        let outer = add(&mut graph, "Work");
        let middle = add(&mut graph, "backend");
        let leaf = add(&mut graph, "design schema");
        graph.link(middle, outer, EdgeKind::SubtaskOf).unwrap();
        graph.link(leaf, middle, EdgeKind::SubtaskOf).unwrap();
        (graph, outer, middle, leaf)
    }

    fn drawn(graph: &TaskGraph, shut: &[TaskId]) -> Layout {
        run_layout(
            graph,
            &Options {
                collapsed: shut.iter().copied().collect(),
                ..Default::default()
            },
        )
    }

    // ---- which way a toggle goes -------------------------------------------

    #[test]
    fn an_open_box_gets_shut() {
        let (graph, outer, _, _) = nested();
        assert!(collapse_target(&drawn(&graph, &[]), &[outer]));
    }

    #[test]
    fn a_shut_box_gets_opened() {
        let (graph, outer, _, _) = nested();
        assert!(!collapse_target(&drawn(&graph, &[outer]), &[outer]));
    }

    #[test]
    fn a_mixed_selection_shuts_rather_than_flipping_each() {
        // Flipping per box would leave a mixed set mixed, so pressing the key
        // twice would not return you to where you started — the same call
        // completion makes.
        let (graph, outer, middle, _) = nested();
        let layout = drawn(&graph, &[middle]);
        assert!(
            collapse_target(&layout, &[outer, middle]),
            "one of them is open, so shut both"
        );
    }

    #[test]
    fn a_box_that_is_not_drawn_does_not_ask_to_be_shut() {
        // Nested under something already collapsed. Counting it as open would
        // make ⇧space collapse when it should expand.
        let (graph, outer, middle, _) = nested();
        let layout = drawn(&graph, &[outer]);
        assert!(
            !collapse_target(&layout, &[middle]),
            "invisible boxes do not vote"
        );
    }

    // ---- what ⇧space acts on ------------------------------------------------

    #[test]
    fn folding_everything_covers_boxes_with_something_inside() {
        let (graph, outer, middle, leaf) = nested();
        let all = foldable(&graph, None);

        assert!(all.contains(&outer));
        assert!(all.contains(&middle));
        assert!(!all.contains(&leaf), "a leaf has nothing to fold");
    }

    #[test]
    fn folding_everything_reaches_boxes_that_are_not_drawn() {
        // The reason this reads the graph and not the layout: once the top level
        // is shut, nothing below it is drawn, and a layout-derived set would
        // have nothing left to *un*fold.
        let (graph, outer, middle, _) = nested();
        let layout = drawn(&graph, &[outer]);
        assert!(layout.node(middle).is_none(), "hidden by the collapse above");

        assert!(
            foldable(&graph, None).contains(&middle),
            "still reachable, so ⇧space can open it again"
        );
    }

    #[test]
    fn folding_everything_stays_inside_the_focused_frame() {
        // Focusing means this subtree is the whole canvas. Folding boxes outside
        // it would change nothing on screen and surprise you on the way out.
        let (mut graph, outer, middle, _) = nested();
        let elsewhere = add(&mut graph, "personal");
        let its_child = add(&mut graph, "buy a plant");
        graph.link(its_child, elsewhere, EdgeKind::SubtaskOf).unwrap();

        let within = foldable(&graph, Some(outer));
        assert!(within.contains(&middle));
        assert!(!within.contains(&elsewhere), "another tree is not ours to fold");
        assert!(!within.contains(&outer), "the frame itself is not drawn");
    }

    #[test]
    fn a_graph_of_leaves_has_nothing_to_fold() {
        let mut graph = TaskGraph::new();
        add(&mut graph, "one");
        add(&mut graph, "two");
        assert!(foldable(&graph, None).is_empty());
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;

    #[test]
    fn a_full_url_is_kept_as_typed() {
        assert_eq!(
            parse_link("https://dev.azure.com/org/proj/_workitems/edit/467"),
            Ok(Some("https://dev.azure.com/org/proj/_workitems/edit/467".into()))
        );
    }

    #[test]
    fn a_bare_host_gains_https() {
        // What pasting half an address bar gives you. Refusing it would be
        // pedantry when the intent is unmistakable.
        assert_eq!(
            parse_link("example.com/thing"),
            Ok(Some("https://example.com/thing".into()))
        );
    }

    #[test]
    fn plain_http_is_allowed() {
        // An intranet ticket tracker is a real place to link to.
        assert_eq!(
            parse_link("http://wiki.internal/page"),
            Ok(Some("http://wiki.internal/page".into()))
        );
    }

    #[test]
    fn surrounding_space_is_trimmed() {
        assert_eq!(
            parse_link("  https://example.com/x  "),
            Ok(Some("https://example.com/x".into()))
        );
    }

    #[test]
    fn an_empty_field_clears_the_link() {
        assert_eq!(parse_link(""), Ok(None));
        assert_eq!(parse_link("   "), Ok(None));
    }

    #[test]
    fn a_scheme_the_opener_cannot_use_is_refused_now_rather_than_later() {
        // `o` hands the link to the OS opener. Storing this would fail at the one
        // moment the link is meant to work, which is the worst time to find out.
        assert!(parse_link("ftp://files.example.com").is_err());
        assert!(parse_link("javascript://alert(1)").is_err());
        assert!(parse_link("file:///etc/passwd").is_err());
    }

    #[test]
    fn a_newline_is_refused() {
        // It would let a crafted link become a second argument to the opener.
        assert!(parse_link("https://example.com\nhttps://evil.example").is_err());
        assert!(parse_link("https://example.com\r\nx").is_err());
    }

    #[test]
    fn a_scheme_with_nothing_after_it_is_refused() {
        assert!(parse_link("https://").is_err());
        assert!(parse_link("http://").is_err());
    }

    #[test]
    fn whatever_comes_back_is_openable() {
        // The property that matters: the pane never stores a link `o` will then
        // refuse, so the two cannot disagree about what a link is.
        for text in [
            "example.com",
            "https://example.com/x",
            "http://a.b/c",
            "  sub.domain.example/path?q=1  ",
        ] {
            let stored = parse_link(text).unwrap().unwrap();
            assert!(is_openable(&stored), "{text:?} produced {stored:?}");
        }
    }

    // ---- a name that is a link ---------------------------------------------

    #[test]
    fn a_task_named_after_a_url_opens_at_that_url() {
        // Pasting a URL as the name is how "look at this later" gets captured.
        let task = Task::new("https://dev.azure.com/org/proj/_workitems/edit/467");
        assert_eq!(
            open_target(&task),
            Some("https://dev.azure.com/org/proj/_workitems/edit/467".into())
        );
    }

    #[test]
    fn surrounding_space_in_a_name_does_not_hide_the_link() {
        let task = Task::new("  https://example.com/x  ");
        assert_eq!(open_target(&task), Some("https://example.com/x".into()));
    }

    #[test]
    fn a_stored_link_wins_over_the_name() {
        // Two answers to the same question. The one typed into the field is the
        // deliberate one.
        let mut task = Task::new("https://example.com/named");
        task.url = Some("https://example.com/stored".into());
        assert_eq!(open_target(&task), Some("https://example.com/stored".into()));
    }

    #[test]
    fn the_name_is_read_only_when_there_is_nothing_stored() {
        // An unopenable stored link falls through to the name rather than
        // leaving the task a dead end.
        let mut task = Task::new("https://example.com/named");
        task.url = Some("file:///etc/passwd".into());
        assert_eq!(open_target(&task), Some("https://example.com/named".into()));
    }

    #[test]
    fn an_ordinary_task_name_is_not_a_link() {
        for name in [
            "write the thing",
            // Prose is full of things that look like hosts. Completing these
            // with `https://` would turn most of the graph into links.
            "canvas.rs",
            "update README.md",
            "example.com",
            "v1.2",
            // A sentence that mentions a link is not a link: guessing which word
            // was meant is worse than doing nothing.
            "read https://example.com/spec later",
            "",
        ] {
            assert_eq!(open_target(&Task::new(name)), None, "{name:?} is not a link");
        }
    }

    #[test]
    fn a_hostile_name_is_never_handed_to_the_operating_system() {
        // A title is typed rather than fetched, but it is also pasted, imported
        // and synced — the same rule applies as to a tracker's URL.
        for name in ["file:///etc/passwd", "javascript:alert(1)", "vscode://file/etc/passwd"] {
            assert_eq!(open_target(&Task::new(name)), None, "must refuse {name:?}");
        }
    }

    #[test]
    fn whatever_a_name_yields_is_openable() {
        // Same property as the field: `o` never gets offered a link it will then
        // refuse.
        for name in ["https://example.com/x", "HTTP://a.b/c", "  https://example.com  "] {
            let link = link_in_title(name).expect("a link");
            assert!(is_openable(&link), "{name:?} produced {link:?}");
        }
    }

    // ---- who may edit one --------------------------------------------------

    #[test]
    fn a_local_task_may_have_a_link_added() {
        assert_eq!(link_refusal(&Task::new("write the thing")), None);
    }

    #[test]
    fn an_imported_task_keeps_the_trackers_link() {
        // The sync rewrites `url` on every run, so a link typed here would last
        // until the next sync and no longer — the same rule the title follows.
        let mut task = Task::new("ADO #467 Fix the parser");
        task.external = Some(dagdo_model::ExternalRef {
            provider: "ado".into(),
            remote_id: "467".into(),
            remote_rev: None,
        });

        let why = link_refusal(&task).expect("an imported task refuses");
        assert!(why.contains("ADO"), "{why}");
        assert!(rename_refusal(&task).is_some(), "and its title too");
    }
}

#[cfg(test)]
mod insert_between_tests {
    use super::*;

    fn add(graph: &mut TaskGraph, title: &str) -> TaskId {
        let ordinal = next_ordinal(graph);
        let task = Task::new(title).with_created_at(ordinal);
        let id = task.id;
        graph.insert_task(task);
        id
    }

    /// `sign` blocks `deploy`.
    fn pair() -> (TaskGraph, TaskId, TaskId) {
        let mut graph = TaskGraph::new();
        let sign = add(&mut graph, "sign the contract");
        let deploy = add(&mut graph, "deploy");
        graph.link(sign, deploy, EdgeKind::Blocks).unwrap();
        (graph, sign, deploy)
    }

    #[test]
    fn the_new_task_ends_up_in_the_middle_of_the_chain() {
        let (graph, sign, deploy) = pair();

        let (next, new) = insert_between(&graph, sign, deploy, "get it reviewed").unwrap();

        assert!(next.are_linked(sign, new, EdgeKind::Blocks), "sign → new");
        assert!(next.are_linked(new, deploy, EdgeKind::Blocks), "new → deploy");
        assert!(
            !next.are_linked(sign, deploy, EdgeKind::Blocks),
            "the arrow it replaced is gone"
        );
        next.validate().unwrap();
    }

    #[test]
    fn nothing_stops_waiting_on_what_it_was_waiting_on() {
        // The property that makes this safe: `deploy` is still downstream of
        // `sign`, just with a step in between. Losing that would silently make
        // blocked work look startable.
        let (graph, sign, deploy) = pair();
        let (next, _) = insert_between(&graph, sign, deploy, "get it reviewed").unwrap();

        assert!(next.blocked(deploy), "deploy still waits");
        assert!(!next.blocked(sign), "sign is still the head of the chain");
    }

    #[test]
    fn the_new_task_lands_beside_the_work_it_was_carved_out_of() {
        // Otherwise it appears at the top level, miles from the pair it belongs
        // between.
        let mut graph = TaskGraph::new();
        let container = add(&mut graph, "Work");
        let sign = add(&mut graph, "sign the contract");
        let deploy = add(&mut graph, "deploy");
        graph.link(deploy, container, EdgeKind::SubtaskOf).unwrap();
        graph.link(sign, deploy, EdgeKind::Blocks).unwrap();

        let (next, new) = insert_between(&graph, sign, deploy, "review").unwrap();
        assert_eq!(next.parent(new), Some(container));
    }

    #[test]
    fn a_top_level_pair_produces_a_top_level_task() {
        let (graph, sign, deploy) = pair();
        let (next, new) = insert_between(&graph, sign, deploy, "review").unwrap();
        assert_eq!(next.parent(new), None);
    }

    #[test]
    fn the_original_graph_is_untouched_whatever_happens() {
        // It works on a clone, so the caller decides whether to keep the result.
        let (graph, sign, deploy) = pair();
        let before = graph.len();

        let _ = insert_between(&graph, sign, deploy, "review").unwrap();

        assert_eq!(graph.len(), before);
        assert!(graph.are_linked(sign, deploy, EdgeKind::Blocks));
    }

    #[test]
    fn inserting_where_there_is_no_arrow_fails_without_creating_anything() {
        // Half of this — the task created but not wired in — would leave a
        // stray box and a dependency quietly dropped.
        let mut graph = TaskGraph::new();
        let a = add(&mut graph, "a");
        let b = add(&mut graph, "b");

        let error = insert_between(&graph, a, b, "middle").unwrap_err();
        assert!(!error.is_empty());
        assert_eq!(graph.len(), 2, "the original never gains the task");
    }

    #[test]
    fn the_title_is_trimmed_like_every_other_capture_path() {
        let (graph, sign, deploy) = pair();
        let (next, new) = insert_between(&graph, sign, deploy, "  review  ").unwrap();
        assert_eq!(next.task(new).unwrap().title, "review");
    }

    #[test]
    fn the_new_task_sorts_after_the_pair_it_came_from() {
        // It was added last, and the layout reads insertion order.
        let (graph, sign, deploy) = pair();
        let (next, new) = insert_between(&graph, sign, deploy, "review").unwrap();

        let ordinal = |id: TaskId| next.task(id).unwrap().created_at;
        assert!(ordinal(new) > ordinal(sign).max(ordinal(deploy)));
    }
}

#[cfg(test)]
mod unsynced_tests {
    use super::*;

    fn tracked(graph: &mut TaskGraph, title: &str, provider: &str, key: &str) -> TaskId {
        let ordinal = next_ordinal(graph);
        let mut task = Task::new(title).with_created_at(ordinal);
        task.external = Some(dagdo_model::ExternalRef {
            provider: provider.into(),
            remote_id: key.into(),
            remote_rev: None,
        });
        task.url = Some(format!("https://tracker.example/{key}"));
        let id = task.id;
        graph.insert_task(task);
        id
    }

    fn failures(pairs: &[(TaskId, &str)]) -> HashMap<TaskId, String> {
        pairs.iter().map(|(id, why)| (*id, why.to_string())).collect()
    }

    #[test]
    fn nothing_failing_means_no_pane_at_all() {
        // The pane is hidden on empty, so this is what decides whether it draws.
        let graph = TaskGraph::new();
        assert!(unsynced(&graph, &HashMap::new()).is_empty());
    }

    #[test]
    fn a_failure_is_listed_with_the_trackers_own_reason() {
        let mut graph = TaskGraph::new();
        let id = tracked(&mut graph, "ADO #695 fix it", "ado", "695");
        graph.modify(id, |t| t.status = Status::Done).unwrap();

        let groups = unsynced(&graph, &failures(&[(id, "HTTP 401 — the token was rejected")]));

        assert_eq!(groups.len(), 1);
        let (tracker, statuses) = &groups[0];
        assert_eq!(tracker, "ADO");
        assert_eq!(statuses.len(), 1);
        let (status, rows) = &statuses[0];
        assert_eq!(*status, Status::Done);
        assert_eq!(rows[0].title, "ADO #695 fix it");
        assert!(rows[0].why.contains("401"));
        assert!(rows[0].url.is_some(), "somewhere to go and fix it");
    }

    #[test]
    fn two_trackers_are_listed_separately() {
        // One browser tab per tracker is how you actually work through these.
        let mut graph = TaskGraph::new();
        let ado = tracked(&mut graph, "from ado", "ado", "1");
        let gh = tracked(&mut graph, "from github", "github", "2");

        let groups = unsynced(&graph, &failures(&[(ado, "401"), (gh, "403")]));

        let names: Vec<&str> = groups.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(names, vec!["ADO", "GITHUB"]);
    }

    #[test]
    fn done_comes_before_the_other_statuses() {
        // Closing a ticket the tracker refused to close is the case this exists
        // for, so it is the one at the top.
        let mut graph = TaskGraph::new();
        let done = tracked(&mut graph, "finished", "ado", "1");
        let reopened = tracked(&mut graph, "reopened", "ado", "2");
        graph.modify(done, |t| t.status = Status::Done).unwrap();

        let groups = unsynced(&graph, &failures(&[(done, "401"), (reopened, "401")]));

        let order: Vec<Status> = groups[0].1.iter().map(|(s, _)| *s).collect();
        assert_eq!(order, vec![Status::Done, Status::Open]);
    }

    #[test]
    fn rows_are_ordered_so_the_list_does_not_reshuffle_under_you() {
        // The pane is worked through top to bottom; hash order would move rows
        // between renders while someone is doing that.
        let mut graph = TaskGraph::new();
        let b = tracked(&mut graph, "b task", "ado", "2");
        let a = tracked(&mut graph, "a task", "ado", "1");
        let marks = failures(&[(a, "401"), (b, "401")]);

        let once = unsynced(&graph, &marks);
        let twice = unsynced(&graph, &marks);
        let titles: Vec<&str> = once[0].1[0].1.iter().map(|r| r.title.as_str()).collect();

        assert_eq!(titles, vec!["a task", "b task"]);
        assert_eq!(once, twice);
    }

    #[test]
    fn a_task_deleted_since_the_failure_is_dropped_quietly() {
        // Nothing to open and nothing to fix, so listing it would be a row that
        // cannot be acted on.
        let mut graph = TaskGraph::new();
        let id = tracked(&mut graph, "gone", "ado", "1");
        let marks = failures(&[(id, "401")]);
        graph.remove_task(id);

        assert!(unsynced(&graph, &marks).is_empty());
    }

    #[test]
    fn a_local_task_without_a_tracker_is_still_reported() {
        // It should not happen — only tracked items are pushed — but silently
        // swallowing a failure is the one outcome worse than an odd heading.
        let mut graph = TaskGraph::new();
        let ordinal = next_ordinal(&graph);
        let task = Task::new("local").with_created_at(ordinal);
        let id = task.id;
        graph.insert_task(task);

        let groups = unsynced(&graph, &failures(&[(id, "something went wrong")]));
        assert_eq!(groups[0].0, "unknown");
        assert!(groups[0].1[0].1[0].url.is_none(), "nowhere to send you");
    }
}

#[cfg(test)]
mod completion_advance_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    fn finish(graph: &mut TaskGraph, title: &str) -> TaskId {
        let id = id_of(graph, title);
        graph.modify(id, |t| t.status = Status::Done).unwrap();
        id
    }

    #[test]
    fn finishing_a_blocker_moves_on_to_what_it_was_holding_up() {
        let mut graph = fixture::build();
        let schema = finish(&mut graph, "design schema");

        assert_eq!(
            next_unlocked(&graph, &[schema]),
            Some(id_of(&graph, "build API")),
            "build API waited only on the schema"
        );
    }

    #[test]
    fn the_last_task_in_a_chain_leaves_the_selection_alone() {
        let mut graph = fixture::build();
        let capture = finish(&mut graph, "quick capture");

        assert_eq!(
            next_unlocked(&graph, &[capture]),
            None,
            "nothing downstream of it to move to"
        );
    }

    #[test]
    fn a_task_still_waiting_on_something_else_is_not_offered() {
        // graph canvas waits on two things. Clearing one of them is not progress
        // you can act on, and jumping there would say it was.
        let mut graph = fixture::build();
        let dagre = id_of(&graph, "research dagre");
        graph.modify(dagre, |t| t.status = Status::Open).unwrap();
        finish(&mut graph, "design schema");
        let api = finish(&mut graph, "build API");

        assert_eq!(next_unlocked(&graph, &[api]), None);
    }

    #[test]
    fn a_dependency_landing_on_a_container_descends_to_the_work_inside_it() {
        // Unblocking a container unlocks the work in it, never the container
        // itself: a parent with open children is not actionable, so stopping at
        // the frontier would find nothing and move nowhere.
        let mut graph = fixture::build();
        let plant = id_of(&graph, "buy a plant");
        let frontend = id_of(&graph, "frontend");
        graph.link(plant, frontend, EdgeKind::Blocks).unwrap();
        graph.modify(plant, |t| t.status = Status::Done).unwrap();

        assert_eq!(
            next_unlocked(&graph, &[plant]),
            Some(id_of(&graph, "quick capture")),
            "graph canvas still waits on build API; quick capture is ready"
        );
    }

    #[test]
    fn the_task_just_finished_is_never_where_it_moves_to() {
        // A goal is actionable the moment its last child closes, so without
        // excluding what was just completed the selection could land back on it.
        let mut graph = fixture::build();
        let plant = finish(&mut graph, "buy a plant");

        assert_eq!(next_unlocked(&graph, &[plant]), None);
    }
}

#[cfg(test)]
mod focus_mode_tests {
    use super::*;
    use crate::fixture;

    fn id_of(graph: &TaskGraph, title: &str) -> TaskId {
        graph.tasks().find(|t| t.title == title).unwrap().id
    }

    fn titles(graph: &TaskGraph, ids: &[TaskId]) -> Vec<String> {
        ids.iter().map(|id| title_of(graph, *id)).collect()
    }

    #[test]
    fn a_startable_task_is_its_own_way_in() {
        let graph = fixture::build();
        let schema = id_of(&graph, "design schema");
        assert_eq!(ways_in(&graph, schema), vec![schema]);
    }

    #[test]
    fn a_parent_offers_the_startable_work_inside_it() {
        let graph = fixture::build();
        let ship = id_of(&graph, "ship v1");
        assert_eq!(
            titles(&graph, &ways_in(&graph, ship)),
            ["design schema", "quick capture"],
            "the blocked tasks inside are left out"
        );
    }

    #[test]
    fn a_blocked_task_offers_what_stands_in_its_way() {
        // graph canvas waits on build API, which waits on design schema.
        let graph = fixture::build();
        let canvas = id_of(&graph, "graph canvas");
        assert_eq!(titles(&graph, &ways_in(&graph, canvas)), ["design schema"]);
    }

    #[test]
    fn a_blocker_on_an_ancestor_counts() {
        let mut graph = fixture::build();
        let plant = id_of(&graph, "buy a plant");
        let frontend = id_of(&graph, "frontend");
        graph.link(plant, frontend, EdgeKind::Blocks).unwrap();

        let capture = id_of(&graph, "quick capture");
        assert_eq!(titles(&graph, &ways_in(&graph, capture)), ["buy a plant"]);
    }

    #[test]
    fn the_brackets_cycle_what_can_be_started_under_the_parent() {
        // Under "ship v1" that is design schema and quick capture. buy a plant
        // is startable too, but it sits outside.
        let mut graph = fixture::build();
        let backend = id_of(&graph, "backend");
        let frontend = id_of(&graph, "frontend");
        let schema = id_of(&graph, "design schema");
        let capture = id_of(&graph, "quick capture");
        assert_eq!(focus_neighbour(&graph, schema, false), None, "alone under backend");

        // Lift both to be direct subtasks of ship v1.
        let ship = id_of(&graph, "ship v1");
        graph.unlink(schema, backend, EdgeKind::SubtaskOf).unwrap();
        graph.link(schema, ship, EdgeKind::SubtaskOf).unwrap();
        graph.unlink(capture, frontend, EdgeKind::SubtaskOf).unwrap();
        graph.link(capture, ship, EdgeKind::SubtaskOf).unwrap();

        assert_eq!(focus_neighbour(&graph, schema, false), Some(capture));
        assert_eq!(focus_neighbour(&graph, capture, false), Some(schema), "wraps");
        assert_eq!(focus_neighbour(&graph, schema, true), Some(capture), "and backwards");
    }

    #[test]
    fn a_task_with_no_parent_cycles_everything_startable() {
        let graph = fixture::build();
        let plant = id_of(&graph, "buy a plant");
        assert_eq!(
            focus_neighbour(&graph, plant, false),
            Some(id_of(&graph, "design schema"))
        );
    }

    #[test]
    fn a_task_added_from_focus_mode_can_be_started_and_the_old_one_cannot() {
        for role in [NewTaskRole::Blocker, NewTaskRole::Subtask] {
            let mut graph = fixture::build();
            let schema = id_of(&graph, "design schema");
            let parent = graph.parent(schema);
            let new = create_attached(&mut graph, "new".into(), role, &[schema], parent).unwrap();

            let startable = graph.actionable();
            assert!(startable.contains(&new));
            assert!(!startable.contains(&schema));
        }
    }

    #[test]
    fn a_finished_task_has_no_way_in() {
        let graph = fixture::build();
        let dagre = id_of(&graph, "research dagre");
        assert!(ways_in(&graph, dagre).is_empty());
    }
}
