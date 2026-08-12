//! Property tests: no sequence of accepted links can break an invariant.
//!
//! The unit tests check the rejections we thought of. These check that we did
//! not miss a path — throw arbitrary link attempts at the graph, let it accept
//! or refuse each one as it sees fit, and assert the invariants hold throughout.

use dagdo_model::{EdgeKind, Task, TaskGraph, TaskId};
use proptest::prelude::*;

const NODES: usize = 12;

fn seeded_graph() -> (TaskGraph, Vec<TaskId>) {
    let mut g = TaskGraph::new();
    let ids = (0..NODES)
        .map(|i| {
            let task = Task::new(format!("t{i}"));
            let id = task.id;
            g.insert_task(task);
            id
        })
        .collect();
    (g, ids)
}

/// A link attempt as indices into the seeded id list, plus an edge kind.
fn attempts() -> impl Strategy<Value = Vec<(usize, usize, bool)>> {
    prop::collection::vec(
        (0..NODES, 0..NODES, any::<bool>()),
        0..80,
    )
}

proptest! {
    #[test]
    fn arbitrary_link_attempts_never_break_an_invariant(ops in attempts()) {
        let (mut g, ids) = seeded_graph();

        for (from, to, is_subtask) in ops {
            let kind = if is_subtask { EdgeKind::SubtaskOf } else { EdgeKind::Blocks };
            // Ignore the outcome: a refusal is a valid outcome, and the point
            // is that whichever way it goes, the graph stays well-formed.
            let _ = g.link(ids[from], ids[to], kind);
            prop_assert!(g.validate().is_ok());
        }
    }

    /// Invariant 2 stated directly, in case `validate` and `parent` ever drift
    /// apart in how they count parents.
    #[test]
    fn no_task_ever_gains_a_second_parent(ops in attempts()) {
        let (mut g, ids) = seeded_graph();

        for (from, to, is_subtask) in ops {
            let kind = if is_subtask { EdgeKind::SubtaskOf } else { EdgeKind::Blocks };
            let parent_before = g.parent(ids[from]);
            let accepted = g.link(ids[from], ids[to], kind).is_ok();

            if parent_before.is_some() && kind == EdgeKind::SubtaskOf {
                prop_assert!(!accepted, "a second parent was accepted");
                prop_assert_eq!(g.parent(ids[from]), parent_before);
            }
        }
    }

    /// `actionable` and `stalled` are mutually exclusive by construction: one
    /// requires no open blocker, the other requires at least one.
    #[test]
    fn actionable_and_stalled_never_overlap(ops in attempts()) {
        let (mut g, ids) = seeded_graph();
        for (from, to, is_subtask) in ops {
            let kind = if is_subtask { EdgeKind::SubtaskOf } else { EdgeKind::Blocks };
            let _ = g.link(ids[from], ids[to], kind);
        }

        let actionable = g.actionable();
        for id in g.stalled() {
            prop_assert!(!actionable.contains(&id));
        }
    }
}
