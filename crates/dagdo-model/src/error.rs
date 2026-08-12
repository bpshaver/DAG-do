use crate::task::{EdgeKind, TaskId};

pub type Result<T> = std::result::Result<T, GraphError>;

/// Why a link was refused.
///
/// These are all user-facing: the UI shows the explanation inline rather than
/// silently declining the drag, so the variants carry enough context to say
/// *which* tasks were involved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphError {
    #[error("no task with id {0:?} in this graph")]
    UnknownTask(TaskId),

    #[error("a task cannot link to itself")]
    SelfEdge(TaskId),

    #[error("that {kind:?} link already exists")]
    DuplicateEdge {
        from: TaskId,
        to: TaskId,
        kind: EdgeKind,
    },

    /// Invariant 2. Containment is a forest, so a task gets one parent.
    /// A dependency on several things is a `Blocks` edge, not a second parent.
    #[error("task is already a subtask of another task; remove that link first")]
    AlreadyHasParent {
        child: TaskId,
        existing_parent: TaskId,
    },

    /// Invariant 1, checked across *all* edge kinds at once — a cycle mixing
    /// `SubtaskOf` and `Blocks` is just as broken as a pure one.
    #[error("that link would create a cycle")]
    WouldCreateCycle { from: TaskId, to: TaskId },

    /// Invariant 4. A subtask and the thing it is part of are already ordered
    /// by containment; a dependency arrow between them states nothing further
    /// and, since blockers are inherited downwards, would leave the pair
    /// waiting on itself.
    #[error("a subtask and its parent are already related; no arrow needed between them")]
    RelatedByContainment { blocker: TaskId, blocked: TaskId },

    #[error("no {kind:?} link exists between those tasks")]
    NoSuchEdge {
        from: TaskId,
        to: TaskId,
        kind: EdgeKind,
    },
}
