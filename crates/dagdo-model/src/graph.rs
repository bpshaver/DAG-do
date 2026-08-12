use std::collections::HashMap;

use petgraph::Direction::{Incoming, Outgoing};
use petgraph::algo::has_path_connecting;
use petgraph::stable_graph::{NodeIndex, StableDiGraph};
use petgraph::visit::{EdgeRef, IntoEdgeReferences};

use crate::error::{GraphError, Result};
use crate::task::{EdgeKind, Task, TaskId};

/// A set of tasks and the typed edges between them, maintaining four
/// invariants at all times:
///
/// 1. **Acyclic over all edge kinds combined.** Enforced on insert, so the
///    graph is never transiently cyclic.
/// 2. **At most one outgoing `SubtaskOf` per task** — containment is a forest.
/// 3. **`Blocks` is unconstrained** between unrelated tasks, in both
///    directions. Fan-in is the normal case, not an exception.
/// 4. **No `Blocks` edge between a task and one of its own ancestors.**
///    Containment already orders that pair, and blockers are inherited down
///    the tree, so such an edge would leave the pair waiting on itself.
///
/// `StableDiGraph` is used so node indices survive deletion; the `index` map
/// would otherwise need rebuilding on every removal.
#[derive(Debug, Clone, Default)]
pub struct TaskGraph {
    graph: StableDiGraph<TaskId, EdgeKind>,
    tasks: HashMap<TaskId, Task>,
    index: HashMap<TaskId, NodeIndex>,
}

impl TaskGraph {
    pub fn new() -> Self {
        Self::default()
    }

    // ---- tasks ----------------------------------------------------------

    /// Insert a task, or replace the data of one already present.
    ///
    /// Replacing keeps the existing node and therefore all of its edges — this
    /// is what a sync pull does when upstream changes a title.
    pub fn insert_task(&mut self, task: Task) -> Option<Task> {
        let id = task.id;
        if !self.index.contains_key(&id) {
            let ix = self.graph.add_node(id);
            self.index.insert(id, ix);
        }
        self.tasks.insert(id, task)
    }

    /// Remove a task and every edge touching it.
    pub fn remove_task(&mut self, id: TaskId) -> Option<Task> {
        let ix = self.index.remove(&id)?;
        self.graph.remove_node(ix);
        self.tasks.remove(&id)
    }

    pub fn contains(&self, id: TaskId) -> bool {
        self.index.contains_key(&id)
    }

    pub fn task(&self, id: TaskId) -> Option<&Task> {
        self.tasks.get(&id)
    }

    /// Mutate a task in place.
    ///
    /// The id is reasserted afterwards: letting a caller change it would
    /// desynchronise `index` from the graph, and that failure would surface far
    /// from its cause.
    pub fn modify<F>(&mut self, id: TaskId, f: F) -> Result<()>
    where
        F: FnOnce(&mut Task),
    {
        let task = self
            .tasks
            .get_mut(&id)
            .ok_or(GraphError::UnknownTask(id))?;
        f(task);
        task.id = id;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// All tasks in creation order, falling back to id to break ties.
    ///
    /// This is the ordering handed to the layout engine, and it is deliberately
    /// *not* id order: dagre breaks ties by node insertion order, so ordering by
    /// the random bytes of a v4 UUID would reshuffle the whole diagram whenever a
    /// task is added. See [`Task::created_at`].
    pub fn tasks(&self) -> impl Iterator<Item = &Task> {
        let mut tasks: Vec<&Task> = self.tasks.values().collect();
        tasks.sort_unstable_by_key(|t| (t.created_at, t.id));
        tasks.into_iter()
    }

    /// Every edge as `(from, to, kind)`, ordered for reproducibility.
    pub fn edges(&self) -> Vec<(TaskId, TaskId, EdgeKind)> {
        let mut out: Vec<_> = self
            .graph
            .edge_references()
            .map(|e| {
                (
                    self.graph[e.source()],
                    self.graph[e.target()],
                    *e.weight(),
                )
            })
            .collect();
        out.sort_unstable_by_key(|(from, to, _)| (*from, *to));
        out
    }

    // ---- edges ----------------------------------------------------------

    /// Link two tasks, refusing anything that would break an invariant.
    ///
    /// Direction follows [`EdgeKind`]: `link(child, parent, SubtaskOf)` and
    /// `link(blocker, blocked, Blocks)`.
    pub fn link(&mut self, from: TaskId, to: TaskId, kind: EdgeKind) -> Result<()> {
        if from == to {
            return Err(GraphError::SelfEdge(from));
        }
        let from_ix = self.node(from)?;
        let to_ix = self.node(to)?;

        if self.find_edge(from_ix, to_ix, kind).is_some() {
            return Err(GraphError::DuplicateEdge { from, to, kind });
        }

        // Invariant 2: containment is a forest.
        if kind == EdgeKind::SubtaskOf
            && let Some(existing_parent) = self.parent(from)
        {
            return Err(GraphError::AlreadyHasParent {
                child: from,
                existing_parent,
            });
        }

        // Invariant 4: containment and dependency never describe the same pair.
        if let Some((blocker, blocked)) = self.family_dependency(from, to, kind) {
            return Err(GraphError::RelatedByContainment { blocker, blocked });
        }

        // Invariant 1. Checking for a pre-existing `to -> from` path *before*
        // inserting is cheaper than inserting and then running a full cycle
        // detection, and it leaves the graph untouched on rejection. The check
        // spans every edge kind, which is exactly what invariant 1 requires.
        if has_path_connecting(&self.graph, to_ix, from_ix, None) {
            return Err(GraphError::WouldCreateCycle { from, to });
        }

        self.graph.add_edge(from_ix, to_ix, kind);
        Ok(())
    }

    pub fn unlink(&mut self, from: TaskId, to: TaskId, kind: EdgeKind) -> Result<()> {
        let from_ix = self.node(from)?;
        let to_ix = self.node(to)?;
        let edge = self
            .find_edge(from_ix, to_ix, kind)
            .ok_or(GraphError::NoSuchEdge { from, to, kind })?;
        self.graph.remove_edge(edge);
        Ok(())
    }

    pub fn are_linked(&self, from: TaskId, to: TaskId, kind: EdgeKind) -> bool {
        match (self.index.get(&from), self.index.get(&to)) {
            (Some(&a), Some(&b)) => self.find_edge(a, b, kind).is_some(),
            _ => false,
        }
    }

    // ---- neighbourhood --------------------------------------------------

    /// The task this one is a subtask of, if any. At most one by invariant 2.
    pub fn parent(&self, id: TaskId) -> Option<TaskId> {
        let ix = *self.index.get(&id)?;
        self.graph
            .edges_directed(ix, Outgoing)
            .find(|e| *e.weight() == EdgeKind::SubtaskOf)
            .map(|e| self.graph[e.target()])
    }

    /// Tasks that are subtasks of this one.
    pub fn children(&self, id: TaskId) -> Vec<TaskId> {
        self.neighbours(id, Incoming, EdgeKind::SubtaskOf)
    }

    /// The containment chain above this task, nearest parent first.
    pub fn ancestors(&self, id: TaskId) -> Vec<TaskId> {
        let mut out = Vec::new();
        let mut current = self.parent(id);
        // Invariant 1 makes containment acyclic, so this terminates on its own.
        // The membership check is there for edges that arrived without going
        // through `link` — a walk that never returns is a worse failure than a
        // truncated one.
        while let Some(task) = current {
            if out.contains(&task) {
                break;
            }
            out.push(task);
            current = self.parent(task);
        }
        out
    }

    /// Everything nested under this task, at any depth. Excludes the task.
    pub fn descendants(&self, id: TaskId) -> Vec<TaskId> {
        let mut out = Vec::new();
        let mut queue = self.children(id);
        while let Some(task) = queue.pop() {
            if task == id || out.contains(&task) {
                continue;
            }
            queue.extend(self.children(task));
            out.push(task);
        }
        out
    }

    /// Tasks that must be finished before this one can start.
    ///
    /// Unbounded: fan-in is the common case.
    pub fn blockers(&self, id: TaskId) -> Vec<TaskId> {
        self.neighbours(id, Incoming, EdgeKind::Blocks)
    }

    /// Tasks that this one is holding up.
    pub fn blocking(&self, id: TaskId) -> Vec<TaskId> {
        self.neighbours(id, Outgoing, EdgeKind::Blocks)
    }

    // ---- validation -----------------------------------------------------

    /// Re-check every invariant from scratch.
    ///
    /// [`Self::link`] maintains all three, so a failure here means edges
    /// arrived by some other route — which is exactly what loading from SQLite
    /// does. Cheap enough to run on every load.
    pub fn validate(&self) -> Result<()> {
        if petgraph::algo::is_cyclic_directed(&self.graph) {
            // Report a concrete offending edge rather than just "somewhere
            // there is a cycle", which is useless when staring at a database.
            for (from, to, _) in self.edges() {
                let (from_ix, to_ix) = (self.node(from)?, self.node(to)?);
                if has_path_connecting(&self.graph, to_ix, from_ix, None) {
                    return Err(GraphError::WouldCreateCycle { from, to });
                }
            }
            // is_cyclic_directed said yes but no single edge closes a loop:
            // only reachable if the graph mutated between the two checks.
            unreachable!("cycle detected but no edge closes it");
        }

        for task in self.tasks() {
            let ix = self.node(task.id)?;
            let mut parents = self
                .graph
                .edges_directed(ix, Outgoing)
                .filter(|e| *e.weight() == EdgeKind::SubtaskOf)
                .map(|e| self.graph[e.target()]);
            let first = parents.next();
            if let (Some(existing_parent), Some(_)) = (first, parents.next()) {
                return Err(GraphError::AlreadyHasParent {
                    child: task.id,
                    existing_parent,
                });
            }
        }

        // Invariant 4.
        for (from, to, kind) in self.edges() {
            if kind == EdgeKind::Blocks
                && (self.ancestors(from).contains(&to) || self.ancestors(to).contains(&from))
            {
                return Err(GraphError::RelatedByContainment {
                    blocker: from,
                    blocked: to,
                });
            }
        }

        Ok(())
    }

    // ---- internals ------------------------------------------------------

    /// The `Blocks` edge that adding `from -> to (kind)` would leave running
    /// between a task and one of its own ancestors, if any.
    ///
    /// Either edge kind can produce one: by drawing the dependency across a
    /// containment line, or by nesting one end of an existing dependency
    /// underneath the other.
    fn family_dependency(
        &self,
        from: TaskId,
        to: TaskId,
        kind: EdgeKind,
    ) -> Option<(TaskId, TaskId)> {
        match kind {
            EdgeKind::Blocks => (self.ancestors(from).contains(&to)
                || self.ancestors(to).contains(&from))
            .then_some((from, to)),

            // Everything that would hang below the new parent on this branch,
            // against the parent's whole line of ancestry.
            EdgeKind::SubtaskOf => {
                let mut above = vec![to];
                above.extend(self.ancestors(to));
                let mut below = vec![from];
                below.extend(self.descendants(from));

                above.iter().find_map(|&up| {
                    below.iter().find_map(|&down| {
                        if self.are_linked(down, up, EdgeKind::Blocks) {
                            Some((down, up))
                        } else if self.are_linked(up, down, EdgeKind::Blocks) {
                            Some((up, down))
                        } else {
                            None
                        }
                    })
                })
            }
        }
    }

    fn node(&self, id: TaskId) -> Result<NodeIndex> {
        self.index
            .get(&id)
            .copied()
            .ok_or(GraphError::UnknownTask(id))
    }

    fn find_edge(
        &self,
        from: NodeIndex,
        to: NodeIndex,
        kind: EdgeKind,
    ) -> Option<petgraph::stable_graph::EdgeIndex> {
        self.graph
            .edges_directed(from, Outgoing)
            .find(|e| e.target() == to && *e.weight() == kind)
            .map(|e| e.id())
    }

    fn neighbours(
        &self,
        id: TaskId,
        dir: petgraph::Direction,
        kind: EdgeKind,
    ) -> Vec<TaskId> {
        let Some(&ix) = self.index.get(&id) else {
            return Vec::new();
        };
        let mut out: Vec<TaskId> = self
            .graph
            .edges_directed(ix, dir)
            .filter(|e| *e.weight() == kind)
            .map(|e| {
                let other = if dir == Outgoing { e.target() } else { e.source() };
                self.graph[other]
            })
            .collect();
        out.sort_unstable();
        out
    }

    /// Degree across every edge kind and direction. Used by `orphans`.
    pub(crate) fn total_degree(&self, id: TaskId) -> usize {
        self.index
            .get(&id)
            .map(|&ix| self.graph.neighbors_undirected(ix).count())
            .unwrap_or(0)
    }
}
