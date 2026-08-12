//! Invariant and query tests, written against the public API only.

use dagdo_model::{EdgeKind::*, GraphError, Status, Task, TaskGraph, TaskId};

/// Build a graph from titles, returning the ids in the same order.
fn graph_of<const N: usize>(titles: [&str; N]) -> (TaskGraph, [TaskId; N]) {
    let mut g = TaskGraph::new();
    let ids = titles.map(|t| {
        let task = Task::new(t);
        let id = task.id;
        g.insert_task(task);
        id
    });
    (g, ids)
}

fn complete(g: &mut TaskGraph, id: TaskId) {
    g.modify(id, |t| t.status = Status::Done).unwrap();
}

// ---- Blocks fan-in: the case the DAG exists for -------------------------

#[test]
fn a_task_can_be_blocked_by_many_things() {
    let (mut g, [release, docs, ci, legal]) =
        graph_of(["ship release", "write docs", "fix CI", "legal signoff"]);

    for blocker in [docs, ci, legal] {
        g.link(blocker, release, Blocks).unwrap();
    }

    assert_eq!(g.blockers(release).len(), 3);
    assert_eq!(g.stalled(), vec_sorted([release]));
    assert_eq!(g.actionable(), vec_sorted([docs, ci, legal]));
}

#[test]
fn diamond_stays_blocked_until_both_branches_finish() {
    let (mut g, [a, b, c, d]) = graph_of(["a", "b", "c", "d"]);
    g.link(a, b, Blocks).unwrap();
    g.link(a, c, Blocks).unwrap();
    g.link(b, d, Blocks).unwrap();
    g.link(c, d, Blocks).unwrap();

    assert_eq!(g.actionable(), vec_sorted([a]));
    assert_eq!(g.stalled(), vec_sorted([b, c, d]));

    complete(&mut g, a);
    assert_eq!(g.actionable(), vec_sorted([b, c]));
    assert_eq!(g.stalled(), vec_sorted([d]));

    // One branch done is not enough — this is the whole point of fan-in.
    complete(&mut g, b);
    assert_eq!(g.actionable(), vec_sorted([c]));
    assert_eq!(g.stalled(), vec_sorted([d]));

    complete(&mut g, c);
    assert_eq!(g.actionable(), vec_sorted([d]));
    assert!(g.stalled().is_empty());
}

#[test]
fn dropping_a_blocker_unblocks_its_dependents() {
    let (mut g, [chore, goal]) = graph_of(["chore", "goal"]);
    g.link(chore, goal, Blocks).unwrap();
    assert_eq!(g.stalled(), vec_sorted([goal]));

    g.modify(chore, |t| t.status = Status::Dropped).unwrap();
    assert_eq!(g.actionable(), vec_sorted([goal]));
}

// ---- Invariant 2: containment is a forest --------------------------------

#[test]
fn a_task_cannot_be_a_subtask_of_two_parents() {
    let (mut g, [milk, breakfast, errands]) =
        graph_of(["buy milk", "make breakfast", "weekly errands"]);

    g.link(milk, breakfast, SubtaskOf).unwrap();
    let err = g.link(milk, errands, SubtaskOf).unwrap_err();

    assert_eq!(
        err,
        GraphError::AlreadyHasParent {
            child: milk,
            existing_parent: breakfast
        }
    );
    assert_eq!(g.parent(milk), Some(breakfast));
}

#[test]
fn but_it_can_block_two_things_it_is_not_a_subtask_of() {
    let (mut g, [milk, breakfast, errands]) =
        graph_of(["buy milk", "make breakfast", "weekly errands"]);

    g.link(milk, breakfast, Blocks).unwrap();
    g.link(milk, errands, Blocks).unwrap();

    assert_eq!(g.blocking(milk).len(), 2);
}

#[test]
fn a_parent_may_have_many_children() {
    let (mut g, [parent, x, y, z]) = graph_of(["parent", "x", "y", "z"]);
    for child in [x, y, z] {
        g.link(child, parent, SubtaskOf).unwrap();
    }
    assert_eq!(g.children(parent), vec_sorted([x, y, z]));
    assert_eq!(g.parent(x), Some(parent));
}

// ---- Invariant 1: acyclicity across all edge kinds -----------------------

#[test]
fn a_blocks_cycle_is_refused() {
    let (mut g, [a, b, c]) = graph_of(["a", "b", "c"]);
    g.link(a, b, Blocks).unwrap();
    g.link(b, c, Blocks).unwrap();

    let err = g.link(c, a, Blocks).unwrap_err();
    assert_eq!(err, GraphError::WouldCreateCycle { from: c, to: a });

    // Rejection must leave the graph untouched.
    assert!(!g.are_linked(c, a, Blocks));
    g.validate().unwrap();
}

#[test]
fn a_cycle_mixing_edge_kinds_is_also_refused() {
    // Three tasks, so the loop is a genuine mixed cycle rather than the
    // parent/child pair invariant 4 rejects on sight.
    let (mut g, [a, b, c]) = graph_of(["a", "b", "c"]);
    g.link(a, b, SubtaskOf).unwrap();
    g.link(b, c, Blocks).unwrap();

    // c -> a via Blocks closes the loop a -> b -> c.
    let err = g.link(c, a, Blocks).unwrap_err();
    assert_eq!(err, GraphError::WouldCreateCycle { from: c, to: a });
}

#[test]
fn self_links_and_duplicates_are_refused() {
    let (mut g, [a, b]) = graph_of(["a", "b"]);

    assert_eq!(g.link(a, a, Blocks).unwrap_err(), GraphError::SelfEdge(a));

    g.link(a, b, Blocks).unwrap();
    assert_eq!(
        g.link(a, b, Blocks).unwrap_err(),
        GraphError::DuplicateEdge {
            from: a,
            to: b,
            kind: Blocks
        }
    );

    // Different kind between the same pair is a distinct edge rather than a
    // duplicate — so this is refused for its own reason, not as a repeat.
    assert!(matches!(
        g.link(a, b, SubtaskOf).unwrap_err(),
        GraphError::RelatedByContainment { .. }
    ));
}

#[test]
fn linking_an_unknown_task_is_refused() {
    let (mut g, [a]) = graph_of(["a"]);
    let ghost = TaskId::new();
    assert_eq!(
        g.link(a, ghost, Blocks).unwrap_err(),
        GraphError::UnknownTask(ghost)
    );
}

// ---- dangling queries ---------------------------------------------------

#[test]
fn orphans_are_tasks_with_no_edges_at_all() {
    let (mut g, [linked_a, linked_b, loner]) = graph_of(["a", "b", "loner"]);
    g.link(linked_a, linked_b, Blocks).unwrap();
    assert_eq!(g.orphans(), vec_sorted([loner]));
}

#[test]
fn rootless_excludes_declared_goals_but_not_blocks_wired_tasks() {
    let mut g = TaskGraph::new();

    let goal = Task::new("ship v1").as_goal();
    let goal_id = goal.id;
    g.insert_task(goal);

    let (unfiled, blocker) = (Task::new("unfiled"), Task::new("blocker"));
    let (unfiled_id, blocker_id) = (unfiled.id, blocker.id);
    g.insert_task(unfiled);
    g.insert_task(blocker);
    g.link(blocker_id, unfiled_id, Blocks).unwrap();

    // Both `unfiled` and `blocker` lack a parent. Having Blocks edges does not
    // rescue them — they still have no stated purpose.
    assert_eq!(g.rootless(), vec_sorted([unfiled_id, blocker_id]));
    assert!(!g.rootless().contains(&goal_id));
}

#[test]
fn a_parent_with_open_children_is_neither_actionable_nor_stalled() {
    let (mut g, [parent, child]) = graph_of(["parent", "child"]);
    g.link(child, parent, SubtaskOf).unwrap();

    assert_eq!(g.actionable(), vec_sorted([child]));
    assert!(g.stalled().is_empty());

    // Once the work in the children is done, the parent becomes actionable.
    complete(&mut g, child);
    assert_eq!(g.actionable(), vec_sorted([parent]));
}

#[test]
fn a_blocked_parent_blocks_its_subtasks_too() {
    let (mut g, [contract, deploy, provision]) =
        graph_of(["sign the contract", "deploy", "provision hosts"]);
    g.link(provision, deploy, SubtaskOf).unwrap();
    g.link(contract, deploy, Blocks).unwrap();

    // Provisioning has no blocker of its own, but you still cannot start it:
    // the thing it is part of is waiting on something.
    assert_eq!(g.actionable(), vec_sorted([contract]));
    // Both the parent and the subtask are waiting on the contract.
    assert_eq!(g.stalled(), vec_sorted([deploy, provision]));

    complete(&mut g, contract);
    assert_eq!(g.actionable(), vec_sorted([provision]));
    assert!(g.stalled().is_empty());
}

#[test]
fn inherited_blocking_reaches_the_whole_subtree() {
    // Depth matters: a grandchild is no less part of the blocked work than a
    // child, so the walk goes all the way up rather than one level.
    let (mut g, [blocker, top, middle, leaf]) = graph_of(["blocker", "top", "middle", "leaf"]);
    g.link(middle, top, SubtaskOf).unwrap();
    g.link(leaf, middle, SubtaskOf).unwrap();
    g.link(blocker, top, Blocks).unwrap();

    assert!(g.blocked(leaf));
    assert_eq!(g.actionable(), vec_sorted([blocker]));
    assert_eq!(g.stalled(), vec_sorted([top, middle, leaf]));

    complete(&mut g, blocker);
    assert_eq!(g.actionable(), vec_sorted([leaf]));
}

#[test]
fn a_sibling_subtree_is_untouched_by_a_blocked_one() {
    // The blocker attaches to one branch; the other must stay workable, or the
    // rule would quietly freeze half a plan.
    let (mut g, [blocker, root, left, right]) = graph_of(["blocker", "root", "left", "right"]);
    g.link(left, root, SubtaskOf).unwrap();
    g.link(right, root, SubtaskOf).unwrap();
    g.link(blocker, left, Blocks).unwrap();

    assert!(g.blocked(left));
    assert!(!g.blocked(right));
    assert_eq!(g.actionable(), vec_sorted([blocker, right]));
}

// ---- Invariant 4: containment and dependency are not both ----------------

#[test]
fn a_child_cannot_block_its_own_parent() {
    let (mut g, [child, parent]) = graph_of(["child", "parent"]);
    g.link(child, parent, SubtaskOf).unwrap();

    // Without this rule the pair deadlocks: the parent waits on the child, and
    // the child inherits that wait from the parent.
    assert!(matches!(
        g.link(child, parent, Blocks),
        Err(GraphError::RelatedByContainment { .. })
    ));
    // The other direction closes a loop, so it was already impossible; what
    // matters is that both are refused.
    assert!(g.link(parent, child, Blocks).is_err());
    assert!(g.blockers(parent).is_empty());
}

#[test]
fn the_rule_reaches_past_the_immediate_parent() {
    let (mut g, [leaf, middle, top]) = graph_of(["leaf", "middle", "top"]);
    g.link(leaf, middle, SubtaskOf).unwrap();
    g.link(middle, top, SubtaskOf).unwrap();

    assert!(matches!(
        g.link(leaf, top, Blocks),
        Err(GraphError::RelatedByContainment { .. })
    ));
}

#[test]
fn nesting_cannot_smuggle_in_a_dependency_it_would_refuse_head_on() {
    // Drawing the arrow first and re-parenting afterwards must land in the
    // same place as drawing it last, or the rule is just a speed bump.
    let (mut g, [step, other, goal]) = graph_of(["step", "other work", "goal"]);
    g.link(step, other, Blocks).unwrap();

    assert!(matches!(
        g.link(step, other, SubtaskOf),
        Err(GraphError::RelatedByContainment { .. })
    ));

    // Depth does not let it through either. The check looks past the task
    // being moved to everything hanging beneath it: "step" has a sub-step that
    // blocks "goal", so "step" cannot move under "goal".
    let deep = Task::new("sub-step");
    let deep_id = deep.id;
    g.insert_task(deep);
    g.link(deep_id, step, SubtaskOf).unwrap();
    g.link(deep_id, goal, Blocks).unwrap();

    assert!(matches!(
        g.link(step, goal, SubtaskOf),
        Err(GraphError::RelatedByContainment { .. })
    ));
}

#[test]
fn a_dependency_between_siblings_is_still_fine() {
    // The rule is about containment lines, not about shared parents — ordering
    // two steps of the same job is the ordinary case.
    let (mut g, [first, second, job]) = graph_of(["first", "second", "job"]);
    g.link(first, job, SubtaskOf).unwrap();
    g.link(second, job, SubtaskOf).unwrap();

    g.link(first, second, Blocks).unwrap();
    assert_eq!(g.blockers(second), vec![first]);
    g.validate().unwrap();
}

#[test]
fn completed_tasks_are_never_actionable_or_stalled() {
    let (mut g, [a, b]) = graph_of(["a", "b"]);
    g.link(a, b, Blocks).unwrap();
    complete(&mut g, a);
    complete(&mut g, b);
    assert!(g.actionable().is_empty());
    assert!(g.stalled().is_empty());
}

// ---- structural bookkeeping --------------------------------------------

#[test]
fn removing_a_task_removes_its_edges() {
    let (mut g, [a, b, c]) = graph_of(["a", "b", "c"]);
    g.link(a, b, Blocks).unwrap();
    g.link(b, c, Blocks).unwrap();

    g.remove_task(b).unwrap();

    assert_eq!(g.len(), 2);
    assert!(g.blockers(c).is_empty());
    assert!(g.blocking(a).is_empty());
    assert_eq!(g.orphans(), vec_sorted([a, c]));
    g.validate().unwrap();
}

#[test]
fn reinserting_a_task_updates_data_without_dropping_edges() {
    let (mut g, [a, b]) = graph_of(["a", "b"]);
    g.link(a, b, Blocks).unwrap();

    // What a sync pull does when upstream renames a task.
    let renamed = Task::new("renamed").with_id(a);
    g.insert_task(renamed);

    assert_eq!(g.task(a).unwrap().title, "renamed");
    assert_eq!(g.blocking(a), vec_sorted([b]));
    assert_eq!(g.len(), 2);
}

#[test]
fn unlink_removes_only_the_edge_it_names() {
    // Both edges start at `a`, so removing one by kind must not disturb the
    // other. (The same pair cannot carry both kinds — see invariant 4.)
    let (mut g, [a, b, c]) = graph_of(["a", "b", "c"]);
    g.link(a, b, Blocks).unwrap();
    g.link(a, c, SubtaskOf).unwrap();

    g.unlink(a, b, Blocks).unwrap();

    assert!(!g.are_linked(a, b, Blocks));
    assert!(g.are_linked(a, c, SubtaskOf));
    assert_eq!(
        g.unlink(a, b, Blocks).unwrap_err(),
        GraphError::NoSuchEdge {
            from: a,
            to: b,
            kind: Blocks
        }
    );
}

#[test]
fn modify_cannot_desynchronise_the_id_index() {
    let (mut g, [a]) = graph_of(["a"]);
    let impostor = TaskId::new();

    g.modify(a, |t| t.id = impostor).unwrap();

    assert!(g.contains(a));
    assert!(!g.contains(impostor));
    assert_eq!(g.task(a).unwrap().id, a);
}

#[test]
fn task_order_follows_creation_time_not_random_id_bytes() {
    // Layout stability rests on this. Node order here becomes dagre's insertion
    // order, and dagre breaks ties by insertion order — so if this ever falls
    // back to sorting by TaskId, the whole diagram reshuffles every time a task
    // is added. With 25 tasks, random v4 ids agreeing with creation order by
    // chance is not a concern.
    let mut g = TaskGraph::new();
    let mut created_in_order = Vec::new();

    for n in 0..25u64 {
        let task = Task::new(format!("t{n}")).with_created_at(n);
        created_in_order.push(task.id);
        g.insert_task(task);
    }

    let observed: Vec<TaskId> = g.tasks().map(|t| t.id).collect();
    assert_eq!(observed, created_in_order);

    // A task inserted later must land last, not wherever its id happens to sort.
    let latecomer = Task::new("latecomer").with_created_at(100);
    let latecomer_id = latecomer.id;
    g.insert_task(latecomer);
    assert_eq!(g.tasks().last().map(|t| t.id), Some(latecomer_id));
}

fn vec_sorted<const N: usize>(ids: [TaskId; N]) -> Vec<TaskId> {
    let mut v = ids.to_vec();
    v.sort_unstable();
    v
}

// ---- imported structure cannot be contradicted --------------------------
//
// When a tracker asserts a relationship, DAG-do may add structure around it but
// must not state the opposite. That turns out to need no separate check: every
// direct contradiction is a two-node cycle, which invariant 1 already refuses.

#[test]
fn an_imported_parent_child_cannot_be_reversed() {
    let (mut g, [parent, child]) = graph_of(["epic", "task"]);
    // As imported: task is a subtask of epic.
    g.link(child, parent, SubtaskOf).unwrap();

    // Claiming the reverse would invert the tracker's own hierarchy.
    assert_eq!(
        g.link(parent, child, SubtaskOf).unwrap_err(),
        GraphError::WouldCreateCycle { from: parent, to: child }
    );
}

#[test]
fn an_imported_dependency_cannot_be_reversed() {
    let (mut g, [first, second]) = graph_of(["design", "build"]);
    g.link(first, second, Blocks).unwrap();

    assert_eq!(
        g.link(second, first, Blocks).unwrap_err(),
        GraphError::WouldCreateCycle { from: second, to: first }
    );
}

#[test]
fn a_parent_cannot_be_made_to_wait_on_its_own_child() {
    // Also contradictory: the container cannot come before its contents.
    let (mut g, [parent, child]) = graph_of(["epic", "task"]);
    g.link(child, parent, SubtaskOf).unwrap();

    assert!(matches!(
        g.link(parent, child, Blocks),
        Err(GraphError::RelatedByContainment { .. })
    ));
}

#[test]
fn structure_the_tracker_never_mentioned_is_allowed() {
    // The point of the tool: two tickets a tracker thinks are unrelated can be
    // given a dependency, or made subtasks of something local.
    let (mut g, [a, b, mine]) = graph_of(["ticket 1", "ticket 2", "my grouping"]);

    g.link(a, b, Blocks).unwrap();
    g.link(a, mine, SubtaskOf).unwrap();
    g.link(b, mine, SubtaskOf).unwrap();

    assert_eq!(g.blockers(b), vec![a]);
    assert_eq!(g.children(mine), vec_sorted([a, b]));
    g.validate().unwrap();
}

#[test]
fn a_tracker_relationship_is_not_a_licence_to_double_up() {
    // Imported containment binds the same as any other: the tracker saying
    // "task is part of epic" does not also permit an arrow between them.
    let (mut g, [parent, child]) = graph_of(["epic", "task"]);
    g.link(child, parent, SubtaskOf).unwrap();

    assert!(matches!(
        g.link(child, parent, Blocks),
        Err(GraphError::RelatedByContainment { .. })
    ));
    g.validate().unwrap();
}
