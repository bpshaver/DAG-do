//! The views that make a pile of tasks legible.
//!
//! "Dangling" turns out to be several different questions, so each gets its own
//! query rather than one fuzzy notion. All of them return ids sorted by
//! [`TaskId`] so results are reproducible; presentation order is the UI's call.

use crate::graph::TaskGraph;
use crate::task::TaskId;

impl TaskGraph {
    /// Tasks with no edges at all — the "I dumped this in and never filed it"
    /// pile. Includes completed tasks; filter by status if that is unwanted.
    pub fn orphans(&self) -> Vec<TaskId> {
        self.collect(|g, id| g.total_degree(id) == 0)
    }

    /// Open tasks with no parent that were not declared goals.
    ///
    /// A task with `is_goal` set is *supposed* to sit at the top of a tree, so
    /// it is not evidence of a filing gap. Unlike [`Self::orphans`] this
    /// includes tasks that have `Blocks` edges — being wired into a dependency
    /// chain does not mean you have said what larger thing it serves.
    pub fn rootless(&self) -> Vec<TaskId> {
        self.collect(|g, id| {
            g.task(id).is_some_and(|t| t.is_open() && !t.is_goal) && g.parent(id).is_none()
        })
    }

    /// Open tasks you could start right now.
    ///
    /// Two conditions: nothing [`blocked`](Self::blocked) upstream, and no
    /// *open* subtask.
    ///
    /// The second condition is a judgement call worth stating. A parent whose
    /// children are unfinished is not itself actionable — the work lives in the
    /// children, and listing the parent alongside them would double-report it.
    /// So a parent mid-progress is neither actionable nor
    /// [`stalled`](Self::stalled); it is simply in flight.
    ///
    /// Note that `Done` and `Dropped` both clear a dependency: abandoning a
    /// blocker unblocks whatever it held up, which is usually the point of
    /// abandoning it.
    pub fn actionable(&self) -> Vec<TaskId> {
        self.collect(|g, id| {
            g.task(id).is_some_and(|t| t.is_open())
                && !g.blocked(id)
                && !g.has_open(&g.children(id))
        })
    }

    /// Open tasks held up by an unfinished blocker, theirs or an ancestor's.
    ///
    /// This is the queue to attack indirectly: nothing here moves until
    /// something upstream does.
    pub fn stalled(&self) -> Vec<TaskId> {
        self.collect(|g, id| g.task(id).is_some_and(|t| t.is_open()) && g.blocked(id))
    }

    /// Whether anything unfinished stands in this task's way.
    ///
    /// Blockers are inherited down the containment tree: a subtask of a blocked
    /// parent is blocked too, however deep it sits. "Deploy" being blocked by
    /// "sign the contract" means none of deploy's steps can start either — the
    /// child does not escape its parent's dependency by being smaller than it.
    ///
    /// Only `SubtaskOf` inherits. `Blocks` does not chain here because it does
    /// not need to: a blocker that is itself blocked is still open, so it still
    /// counts against whatever it holds up.
    ///
    /// An ancestor's own status is not consulted. A finished parent with an open
    /// blocker is a contradiction the UI flags for review; treating that state as
    /// clear to work on would paper over it.
    pub fn blocked(&self, id: TaskId) -> bool {
        std::iter::once(id)
            .chain(self.ancestors(id))
            .any(|task| self.has_open(&self.blockers(task)))
    }

    fn has_open(&self, ids: &[TaskId]) -> bool {
        ids.iter()
            .any(|id| self.task(*id).is_some_and(|t| t.is_open()))
    }

    fn collect<F>(&self, pred: F) -> Vec<TaskId>
    where
        F: Fn(&Self, TaskId) -> bool,
    {
        let mut out: Vec<TaskId> = self
            .tasks()
            .map(|t| t.id)
            .filter(|id| pred(self, *id))
            .collect();
        out.sort_unstable();
        out
    }
}
