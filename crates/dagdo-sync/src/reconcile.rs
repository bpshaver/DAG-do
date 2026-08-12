//! Merging a tracker's current state into the graph.
//!
//! Provider-agnostic and pure — it decides *what* to push but never pushes, so
//! the whole merge can be tested without a network.

use std::collections::BTreeSet;

use dagdo_model::{EdgeKind, ExternalRef, Status, Task, TaskGraph, TaskId};

use crate::base::{Base, BaseItem};
use crate::RemoteItem;

/// Choices about what to bring in, separate from how the merge works.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    /// Skip items that were already finished the first time they were seen.
    ///
    /// Note this is about *importing*, not fetching. Closed items are still
    /// fetched, because an item that has been tracked and then closed must be
    /// seen closing — dropping it from the query instead would be
    /// indistinguishable from deletion, and would strand any local work hanging
    /// off it. What this skips is the backlog of things that were already done
    /// before DAG-do ever heard of them, which is noise rather than history.
    pub skip_already_finished: bool,

    /// Tracker keys to leave entirely alone this run.
    ///
    /// A held item is treated as though the tracker had never mentioned it:
    /// nothing is created, no status moves in either direction, no link is
    /// touched, and the last agreed state is carried forward unchanged — so
    /// whatever difference was going to be reported is still there to be
    /// reported next time.
    ///
    /// Unlike [`Self::skip_already_finished`], this is a per-run answer rather
    /// than a standing choice: it is what an X in the review dialog means.
    pub hold: BTreeSet<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            skip_already_finished: true,
            hold: BTreeSet::new(),
        }
    }
}

/// One consequence of a merge that someone might want to refuse.
///
/// Only what would be noticed on the canvas: a box appearing, or a status
/// moving underneath you. Link churn and the bookkeeping repair in
/// [`reconcile`] are deliberately absent — they are not decisions anyone can
/// usefully answer yes or no to, and listing them would bury the two that are.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// The tracker's own identifier, which is also what [`Policy::hold`] takes.
    pub key: String,
    pub title: String,
    pub kind: ChangeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// Nothing local stands for it yet, so the merge would import it.
    Create,
    /// The tracker moved it, and the merge would follow. `from` is what the
    /// task shows now, which after a local edit is not always what the last
    /// sync agreed on.
    Status { from: Status, to: Status },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub imported: usize,
    /// Already finished when first seen, so never brought in.
    pub skipped: usize,
    /// Items whose status the tracker changed.
    pub updated: usize,
    /// Items the state file had lost track of, matched back to the task already
    /// carrying their identity instead of being imported a second time.
    pub adopted: usize,
    /// Items [`Policy::hold`] named, so this run did nothing at all for them.
    pub held: usize,
    pub links_added: usize,
    pub links_removed: usize,
    /// Everything this merge would do that a person could reasonably veto, in
    /// the order the items were seen.
    ///
    /// Populated on every run, not only previews: it costs nothing, and it means
    /// the same code path produces the list that is reviewed and the list that
    /// is carried out.
    pub changes: Vec<Change>,
    /// Statuses to write back, as (tracker key, status). The caller performs
    /// these — keeping the merge free of I/O is what makes it testable.
    pub push: Vec<(String, Status)>,
    pub warnings: Vec<String>,
}

impl Report {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.imported > 0 {
            parts.push(format!("{} imported", self.imported));
        }
        if self.updated > 0 {
            parts.push(format!("{} updated", self.updated));
        }
        if self.adopted > 0 {
            // Worth saying out loud rather than folding into "updated": it
            // means the state file was wrong, which is a thing to look at.
            parts.push(format!("{} re-matched", self.adopted));
        }
        if self.links_added + self.links_removed > 0 {
            parts.push(format!(
                "{} links",
                self.links_added + self.links_removed
            ));
        }
        if self.skipped > 0 {
            parts.push(format!("{} already finished, skipped", self.skipped));
        }
        if self.held > 0 {
            // Named in the log because it is the one part of a sync's outcome
            // that was chosen by hand: "nothing changed" would be true and
            // useless next to a review where five things were waved off.
            parts.push(format!("{} held back", self.held));
        }
        if !self.push.is_empty() {
            // Queued, not written — the network half happens after this line is
            // built, and it can be refused. Saying "pushed" here printed a
            // success directly above the failure that contradicted it.
            parts.push(format!("{} to push", self.push.len()));
        }
        if parts.is_empty() {
            parts.push("nothing changed".into());
        }
        if !self.warnings.is_empty() {
            parts.push(format!("{} to review", self.warnings.len()));
        }
        parts.join(", ")
    }
}

/// Bring `remote` into `graph`, updating `base` to match.
///
/// Nothing is ever created in the tracker, so items present locally but unknown
/// to it are simply left alone — that is the superstructure the whole design is
/// for.
pub fn reconcile(
    graph: &mut TaskGraph,
    base: &mut Base,
    remote: &[RemoteItem],
    parent: Option<TaskId>,
    policy: &Policy,
) -> Report {
    let mut report = Report::default();
    let provider = base.provider.clone();
    let mut ordinal = graph.tasks().map(|t| t.created_at).max().unwrap_or(0);

    // The state as of the last sync, captured before anything is written.
    // Pass two compares against this to work out what the tracker changed, so
    // it must not already contain what the tracker is saying now.
    let before = base.items.clone();
    let mut tasks: std::collections::BTreeMap<String, TaskId> = before
        .iter()
        .map(|(key, item)| (key.clone(), item.task))
        .collect();

    // Anything the tracker no longer returns. Never deleted: it may carry local
    // structure, and losing that silently would be worse than a stale box.
    let still_there: std::collections::HashSet<&str> =
        remote.iter().map(|r| r.key.as_str()).collect();
    for (key, item) in &before {
        if !still_there.contains(key.as_str())
            && let Some(task) = graph.task(item.task)
        {
            report.warnings.push(format!(
                "\"{}\" is no longer in {provider} — kept, since it may hold local work",
                task.title
            ));
        }
    }

    // Pass one: make sure every remote item has a local task, and settle status.
    for item in remote {
        // Answered before anything is looked up, because holding an item means
        // behaving as though this fetch had not included it.
        if policy.hold.contains(&item.key) {
            report.held += 1;
            continue;
        }

        match before.get(&item.key) {
            Some(known) if graph.contains(known.task) => {
                settle(graph, known.task, item, known.status, &provider, &mut report);
            }
            // The state file does not name a live task for this item. That is
            // not the same as the work being absent from the graph: a state
            // file can lose entries, be replaced, or predate the tasks it ought
            // to describe. So look for a task already carrying this identity
            // before minting a second one.
            //
            // Without this, one missing entry produces two boxes for one
            // tracker item — and the state file then tracks the new one,
            // orphaning whatever parents and blockers were set on the original.
            _ if adoptable(graph, &provider, &item.key).is_some() => {
                let existing = adoptable(graph, &provider, &item.key)
                    .expect("just checked in the guard");
                // `was` is this task's own status, so the merge sees no local
                // divergence and queues nothing to push. Adopting is a
                // bookkeeping repair; it must not send anything upstream.
                let was = graph.task(existing).map(|t| t.status).unwrap_or(item.status);
                settle(graph, existing, item, was, &provider, &mut report);
                tasks.insert(item.key.clone(), existing);
                report.adopted += 1;
            }

            // Genuinely new, or deleted locally since the last sync — re-import
            // rather than resurrect an id nothing points at any more.
            _ => {
                let finished = policy.skip_already_finished && item.status != Status::Open;
                if finished || item.skip_if_new {
                    report.skipped += 1;
                    continue;
                }
                ordinal += 1;
                let task = create(graph, item, ordinal, parent, &provider);
                tasks.insert(item.key.clone(), task);
                report.imported += 1;
                report.changes.push(Change {
                    key: item.key.clone(),
                    title: item.title.clone(),
                    kind: ChangeKind::Create,
                });
            }
        }
    }

    // Pass two: structure, once every task exists to be linked.
    for item in remote {
        // A held item keeps the structure it has. `tasks` still names its task
        // — the map is seeded from the last agreed state — so without this the
        // tracker's edges would be applied to something we just declined.
        if policy.hold.contains(&item.key) {
            continue;
        }
        let Some(task) = tasks.get(&item.key).copied() else {
            continue;
        };
        apply_links(
            graph,
            &tasks,
            task,
            item,
            before.get(&item.key),
            parent,
            &mut report,
        );
    }

    // The snapshot now describes what the tracker just told us — except where
    // we declined to listen.
    base.items = remote
        .iter()
        .filter_map(|item| {
            if policy.hold.contains(&item.key) {
                // Carry the last agreed state forward verbatim. Recording what
                // the tracker said would claim an agreement that was refused,
                // and the difference would never be offered again; dropping the
                // entry instead would lose which task the item stands for. A
                // held item this sync has never heard of has nothing to carry,
                // so it stays out and arrives as new next time.
                return before
                    .get(&item.key)
                    .map(|previous| (item.key.clone(), previous.clone()));
            }
            let task = tasks.get(&item.key)?;
            Some((item.key.clone(), snapshot(*task, item)))
        })
        .collect();

    report
}

/// Title and notes come from the tracker; status is a three-way merge.
/// A task already carrying this tracker identity, if the graph holds one.
///
/// Identity is `(provider, remote_id)` — the same pair [`create`] stamps on.
/// Deliberately not matched on title: two items can share wording, and a
/// renamed item would stop matching exactly when adopting matters most.
fn adoptable(graph: &TaskGraph, provider: &str, key: &str) -> Option<TaskId> {
    graph
        .tasks()
        .find(|t| {
            t.external
                .as_ref()
                .is_some_and(|e| e.provider == provider && e.remote_id == key)
        })
        .map(|t| t.id)
}

fn settle(
    graph: &mut TaskGraph,
    task: TaskId,
    item: &RemoteItem,
    was: Status,
    provider: &str,
    report: &mut Report,
) {
    let local = graph.task(task).map(|t| t.status).unwrap_or(was);

    let _ = graph.modify(task, |t| {
        // The tracker owns the wording, on the same footing as the structure it
        // asserts. The UI refuses to rename a task carrying an `external` ref
        // precisely so this line cannot discard anything you typed.
        t.title = item.title.clone();
        t.notes = item.notes.clone();
        t.url = item.url.clone();
    });

    // Anything that moves a status locally is a change worth offering, and both
    // arms below do. `from` is `local` rather than `was` so the dialog names the
    // status actually on screen.
    let moved = |report: &mut Report| {
        report.changes.push(Change {
            key: item.key.clone(),
            title: item.title.clone(),
            kind: ChangeKind::Status {
                from: local,
                to: item.status,
            },
        });
    };

    match (local != was, item.status != was) {
        // Only the tracker moved.
        (false, true) => {
            let _ = graph.modify(task, |t| t.status = item.status);
            report.updated += 1;
            moved(report);
        }
        // Only we moved: the tracker should hear about it.
        (true, false) => report.push.push((item.key.clone(), local)),
        // Both moved. The tracker owns its own item, so it wins — but a
        // silently discarded local decision is exactly the kind of thing worth
        // saying out loud.
        (true, true) if local != item.status => {
            let _ = graph.modify(task, |t| t.status = item.status);
            report.updated += 1;
            report.warnings.push(format!(
                "\"{}\" changed in both places — kept {provider}'s {:?}",
                item.title, item.status
            ));
            moved(report);
        }
        _ => {}
    }
}

fn create(
    graph: &mut TaskGraph,
    item: &RemoteItem,
    ordinal: u64,
    parent: Option<TaskId>,
    provider: &str,
) -> TaskId {
    let mut task = Task::new(item.title.clone())
        .with_created_at(ordinal)
        .with_status(item.status);
    task.notes = item.notes.clone();
    task.url = item.url.clone();
    task.external = Some(ExternalRef {
        provider: provider.to_string(),
        remote_id: item.key.clone(),
        remote_rev: None,
    });
    let id = task.id;
    graph.insert_task(task);

    // Imported work lands under the integration's container. If the tracker
    // gives it a parent of its own, pass two moves it there.
    if let Some(parent) = parent {
        let _ = graph.link(id, parent, EdgeKind::SubtaskOf);
    }
    id
}

/// Bring the tracker's structure into line, touching only edges it asserted.
fn apply_links(
    graph: &mut TaskGraph,
    tasks: &std::collections::BTreeMap<String, TaskId>,
    task: TaskId,
    item: &RemoteItem,
    previous: Option<&BaseItem>,
    container: Option<TaskId>,
    report: &mut Report,
) {
    let resolve = |key: &String| tasks.get(key).copied();

    // Containment. A parent outside the imported scope has no local task, so
    // the item keeps the container it was created under.
    let wanted = item.parent.as_ref().and_then(resolve);
    let had = previous.and_then(|p| p.parent.as_ref()).and_then(resolve);

    // Where it should sit: what the tracker says, or the integration's
    // container when the tracker has nothing to say. Falling back matters —
    // a task reparented out of view upstream should return to the container,
    // not be left floating at the top level.
    let target = wanted.or(container);
    let current = graph.parent(task);

    if wanted != had && current != target {
        if let Some(current) = current {
            let _ = graph.unlink(task, current, EdgeKind::SubtaskOf);
            // Only the tracker's own links count as removed; the container is
            // bookkeeping, not structure it asserted.
            if had.is_some() {
                report.links_removed += 1;
            }
        }
        if let Some(target) = target {
            match graph.link(task, target, EdgeKind::SubtaskOf) {
                Ok(()) if wanted.is_some() => report.links_added += 1,
                Ok(()) => {}
                Err(e) => report.warnings.push(format!("\"{}\": {e}", item.title)),
            }
        }
    }

    // Dependencies. Only ones the tracker previously asserted are removed —
    // anything you drew yourself never appears in the snapshot.
    let wanted: Vec<TaskId> = item.blockers.iter().filter_map(resolve).collect();
    let had: Vec<TaskId> = previous
        .map(|p| p.blockers.iter().filter_map(resolve).collect())
        .unwrap_or_default();

    for gone in had.iter().filter(|b| !wanted.contains(b)) {
        if graph.unlink(*gone, task, EdgeKind::Blocks).is_ok() {
            report.links_removed += 1;
        }
    }
    for added in wanted.iter().filter(|b| !had.contains(b)) {
        match graph.link(*added, task, EdgeKind::Blocks) {
            Ok(()) => report.links_added += 1,
            Err(dagdo_model::GraphError::DuplicateEdge { .. }) => {}
            Err(e) => report.warnings.push(format!("\"{}\": {e}", item.title)),
        }
    }
}

fn snapshot(task: TaskId, item: &RemoteItem) -> BaseItem {
    BaseItem {
        task,
        status: item.status,
        parent: item.parent.clone(),
        blockers: item.blockers.clone(),
    }
}
