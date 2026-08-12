use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Stable identity for a task, independent of any provider's numbering.
///
/// Tasks imported from Todoist keep their own local `TaskId` and carry the
/// remote identity in [`ExternalRef`], so a task survives being deleted
/// upstream and re-imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskId(Uuid);

impl TaskId {
    #[expect(
        clippy::new_without_default,
        reason = "a Default that mints a fresh random id invites silently \
                  creating a new task where a lookup was meant"
    )]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Status {
    #[default]
    Open,
    Done,
    /// Abandoned rather than completed. Distinct from `Done` because it should
    /// not count toward a parent's progress rollup.
    Dropped,
}

impl Status {
    pub fn is_open(self) -> bool {
        matches!(self, Status::Open)
    }
}

/// A task's identity in an external system.
///
/// `provider` is a plain string rather than an enum because increment 7 turns
/// it into the key for a `Provider` trait; until a second provider exists,
/// an enum would be guessing at the variants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalRef {
    pub provider: String,
    pub remote_id: String,
    /// Provider-side revision, when it exposes one. Used by the sync
    /// reconciliation policy to tell "changed upstream" from "unchanged".
    pub remote_rev: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub title: String,
    pub notes: String,
    pub status: Status,
    /// Marks a deliberate top of a tree. A goal is expected to have no parent,
    /// so [`crate::TaskGraph::rootless`] excludes it from the "you forgot to
    /// file this" pile.
    pub is_goal: bool,
    /// Creation time in milliseconds since the Unix epoch, or `0` for unknown.
    ///
    /// This is the graph's **stable sort key**, and that is load-bearing rather
    /// than cosmetic. Layout feeds nodes to dagre in [`crate::TaskGraph::tasks`]
    /// order, and dagre breaks ties by insertion order — so ordering by the
    /// random v4 bytes of a [`TaskId`] makes the entire diagram reshuffle every
    /// time a task is added. Ordering by creation time keeps new tasks from
    /// disturbing the position of old ones.
    ///
    /// Supplied by the caller rather than read from the clock here, which keeps
    /// this crate free of I/O — and avoids `SystemTime::now()`, which panics on
    /// `wasm32-unknown-unknown`.
    pub created_at: u64,
    pub external: Option<ExternalRef>,
    /// Somewhere to open this task outside DAG-do — the work item or issue it
    /// came from.
    ///
    /// Set by whichever integration imported the task, so a graph node is never
    /// a dead end: whatever you cannot do here, you can go and do at the source.
    /// Deliberately not shown on the node itself, where it would compete with
    /// the title for the one thing a box has room to say.
    ///
    /// `serde(default)` so graphs written before this field existed still load.
    #[serde(default)]
    pub url: Option<String>,
}

impl Task {
    /// A new open task with a fresh id.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            id: TaskId::new(),
            title: title.into(),
            notes: String::new(),
            status: Status::Open,
            is_goal: false,
            created_at: 0,
            external: None,
            url: None,
        }
    }

    /// Set the creation timestamp, the graph's stable ordering key.
    /// See [`Task::created_at`] for why it matters.
    pub fn with_created_at(mut self, created_at: u64) -> Self {
        self.created_at = created_at;
        self
    }

    pub fn with_id(mut self, id: TaskId) -> Self {
        self.id = id;
        self
    }

    pub fn as_goal(mut self) -> Self {
        self.is_goal = true;
        self
    }

    pub fn with_status(mut self, status: Status) -> Self {
        self.status = status;
        self
    }

    pub fn is_open(&self) -> bool {
        self.status.is_open()
    }
}

/// The two relationships a pair of tasks can stand in.
///
/// They differ in multiplicity, and that difference is the whole design:
///
/// | kind        | direction              | multiplicity        |
/// |-------------|------------------------|---------------------|
/// | `SubtaskOf` | `child -> parent`      | at most one per task |
/// | `Blocks`    | `blocker -> blocked`   | unlimited both ways  |
///
/// So a task may be blocked by B *and* C, but is a subtask of B *or* C.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EdgeKind {
    /// Containment. Round-trips to Todoist's `parent_id`.
    SubtaskOf,
    /// Sequence. Local-only — Todoist has no representation for it.
    Blocks,
}

impl EdgeKind {
    /// Whether this edge kind can be pushed to an external provider.
    ///
    /// Drives the dashed-edge rendering: if it does not sync, say so visually.
    pub fn syncs_externally(self) -> bool {
        matches!(self, EdgeKind::SubtaskOf)
    }
}
