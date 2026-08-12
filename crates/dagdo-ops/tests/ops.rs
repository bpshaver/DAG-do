//! What the CLI and the app both promise, checked once for both.

use dagdo_model::{EdgeKind, Status, Task, TaskGraph, TaskId};
use dagdo_ops::{Command, Filter, OpError, Outcome, Ref, Relation, apply, short};

fn empty() -> TaskGraph {
    TaskGraph::new()
}

/// Create a task through the same path a caller would, returning its id.
fn add(graph: &mut TaskGraph, title: &str) -> TaskId {
    let outcome = apply(
        graph,
        &Command::Add {
            title: title.into(),
            notes: String::new(),
            link: None,
            parent: None,
            blocks: vec![],
            blocked_by: vec![],
            goal: false,
        },
    )
    .expect("plain add always works");
    match outcome {
        Outcome::Added { id, .. } => find(graph, &id),
        other => panic!("expected Added, got {other:?}"),
    }
}

fn find(graph: &TaskGraph, short_id: &str) -> TaskId {
    graph
        .tasks()
        .find(|t| short(t.id) == short_id)
        .unwrap_or_else(|| panic!("no task with short id {short_id}"))
        .id
}

fn titled(title: &str) -> Ref {
    Ref::new(title)
}

// ---- adding ---------------------------------------------------------------

#[test]
fn adding_a_task_puts_it_in_the_graph() {
    let mut graph = empty();
    let outcome = apply(
        &mut graph,
        &Command::Add {
            title: "write the docs".into(),
            notes: "with examples".into(),
            link: None,
            parent: None,
            blocks: vec![],
            blocked_by: vec![],
            goal: false,
        },
    )
    .unwrap();

    assert!(matches!(outcome, Outcome::Added { .. }));
    let task = graph.tasks().next().unwrap();
    assert_eq!(task.title, "write the docs");
    assert_eq!(task.notes, "with examples");
    graph.validate().unwrap();
}

#[test]
fn a_task_can_be_created_and_placed_in_one_call() {
    // An agent should not have to add a task and then wire it up in a second
    // round trip, which is also a window in which the first half is visible.
    let mut graph = empty();
    let parent = add(&mut graph, "backend");
    let downstream = add(&mut graph, "ship it");

    let outcome = apply(
        &mut graph,
        &Command::Add {
            title: "design schema".into(),
            notes: String::new(),
            link: None,
            parent: Some(titled("backend")),
            blocks: vec![titled("ship it")],
            blocked_by: vec![],
            goal: false,
        },
    )
    .unwrap();

    let Outcome::Added { id, placed, .. } = outcome else {
        panic!("expected Added")
    };
    let new = find(&graph, &id);
    assert_eq!(graph.parent(new), Some(parent));
    assert!(graph.are_linked(new, downstream, EdgeKind::Blocks));
    assert_eq!(placed.len(), 2, "both placements reported: {placed:?}");
    graph.validate().unwrap();
}

#[test]
fn a_refused_placement_leaves_no_half_created_task() {
    // Tried on a clone precisely so this cannot happen: a stray task with no
    // links is worse than a rejection, because nothing says which half ran.
    let mut graph = empty();
    add(&mut graph, "backend");

    let error = apply(
        &mut graph,
        &Command::Add {
            title: "design schema".into(),
            notes: String::new(),
            link: None,
            parent: Some(titled("backend")),
            blocks: vec![titled("nothing called this")],
            blocked_by: vec![],
            goal: false,
        },
    )
    .unwrap_err();

    assert!(matches!(error, OpError::Reference(_)));
    assert_eq!(graph.len(), 1, "only 'backend' survives");
    assert!(graph.tasks().all(|t| t.title != "design schema"));
}

#[test]
fn a_task_with_no_title_is_refused() {
    let mut graph = empty();
    let error = apply(
        &mut graph,
        &Command::Add {
            title: "   ".into(),
            notes: String::new(),
            link: None,
            parent: None,
            blocks: vec![],
            blocked_by: vec![],
            goal: false,
        },
    )
    .unwrap_err();
    assert_eq!(error, OpError::EmptyTitle);
    assert!(graph.is_empty());
}

#[test]
fn a_bare_host_becomes_a_usable_link() {
    let mut graph = empty();
    apply(
        &mut graph,
        &Command::Add {
            title: "read the RFC".into(),
            notes: String::new(),
            link: Some("example.com/rfc".into()),
            parent: None,
            blocks: vec![],
            blocked_by: vec![],
            goal: false,
        },
    )
    .unwrap();

    assert_eq!(
        graph.tasks().next().unwrap().url.as_deref(),
        Some("https://example.com/rfc")
    );
}

#[test]
fn a_link_the_opener_cannot_use_is_refused() {
    let mut graph = empty();
    let error = apply(
        &mut graph,
        &Command::Add {
            title: "read it".into(),
            notes: String::new(),
            link: Some("ftp://files.example.com".into()),
            parent: None,
            blocks: vec![],
            blocked_by: vec![],
            goal: false,
        },
    )
    .unwrap_err();

    assert!(matches!(error, OpError::BadLink(_)));
    assert!(graph.is_empty(), "nothing created for a rejected link");
}

// ---- editing --------------------------------------------------------------

#[test]
fn editing_changes_only_what_was_asked_for() {
    let mut graph = empty();
    let id = add(&mut graph, "write the docs");
    graph.modify(id, |t| t.notes = "keep me".into()).unwrap();

    let outcome = apply(
        &mut graph,
        &Command::Edit {
            task: titled("write the docs"),
            title: Some("write the manual".into()),
            notes: None,
            link: None,
        },
    )
    .unwrap();

    let Outcome::Edited { changed, .. } = outcome else {
        panic!("expected Edited")
    };
    assert_eq!(changed, vec!["title"]);
    assert_eq!(graph.task(id).unwrap().title, "write the manual");
    assert_eq!(graph.task(id).unwrap().notes, "keep me");
}

#[test]
fn an_edit_that_changes_nothing_reports_nothing_changed() {
    // Not an error: asking for a state that already holds is a no-op, and a
    // caller that retries must not be told it failed.
    let mut graph = empty();
    add(&mut graph, "write the docs");

    let outcome = apply(
        &mut graph,
        &Command::Edit {
            task: titled("write the docs"),
            title: Some("write the docs".into()),
            notes: None,
            link: None,
        },
    )
    .unwrap();

    assert!(!outcome.changed_something());
}

#[test]
fn a_link_can_be_added_and_then_cleared() {
    let mut graph = empty();
    let id = add(&mut graph, "read the RFC");

    apply(
        &mut graph,
        &Command::Edit {
            task: titled("read the RFC"),
            title: None,
            notes: None,
            link: Some(Some("example.com/rfc".into())),
        },
    )
    .unwrap();
    assert!(graph.task(id).unwrap().url.is_some());

    // `Some(None)` is "remove it", which a plain Option could not express.
    apply(
        &mut graph,
        &Command::Edit {
            task: titled("read the RFC"),
            title: None,
            notes: None,
            link: Some(None),
        },
    )
    .unwrap();
    assert_eq!(graph.task(id).unwrap().url, None);
}

#[test]
fn a_tracker_owned_task_refuses_a_typed_title_or_link() {
    // Every sync rewrites both from the tracker, so an edit here would last
    // until the next one — the same rule the canvas enforces.
    let mut graph = empty();
    let mut task = Task::new("ADO #467 Fix the parser").with_created_at(1);
    task.external = Some(dagdo_model::ExternalRef {
        provider: "ado".into(),
        remote_id: "467".into(),
        remote_rev: None,
    });
    let id = task.id;
    graph.insert_task(task);

    let error = apply(
        &mut graph,
        &Command::Edit {
            task: Ref::new(short(id)),
            title: Some("my own name".into()),
            notes: None,
            link: None,
        },
    )
    .unwrap_err();

    assert!(matches!(error, OpError::TrackerOwned { .. }));
    assert_eq!(graph.task(id).unwrap().title, "ADO #467 Fix the parser");
}

#[test]
fn notes_on_a_tracker_owned_task_are_still_yours_to_write() {
    // Only the title and link are rewritten by a sync. Refusing notes as well
    // would take away the one field you can use to annotate imported work.
    let mut graph = empty();
    let mut task = Task::new("ADO #467").with_created_at(1);
    task.external = Some(dagdo_model::ExternalRef {
        provider: "ado".into(),
        remote_id: "467".into(),
        remote_rev: None,
    });
    let id = task.id;
    graph.insert_task(task);

    apply(
        &mut graph,
        &Command::Edit {
            task: Ref::new(short(id)),
            title: None,
            notes: Some("ask Sam about the parser".into()),
            link: None,
        },
    )
    .unwrap();

    assert_eq!(graph.task(id).unwrap().notes, "ask Sam about the parser");
}

// ---- status ---------------------------------------------------------------

#[test]
fn marking_done_reports_the_move() {
    let mut graph = empty();
    let id = add(&mut graph, "write the docs");

    let outcome = apply(
        &mut graph,
        &Command::SetStatus {
            task: titled("write the docs"),
            status: Status::Done,
        },
    )
    .unwrap();

    let Outcome::StatusSet {
        from, to, changed, ..
    } = outcome
    else {
        panic!("expected StatusSet")
    };
    assert_eq!((from, to, changed), (Status::Open, Status::Done, true));
    assert_eq!(graph.task(id).unwrap().status, Status::Done);
}

#[test]
fn marking_an_already_done_task_done_is_a_no_op_not_a_failure() {
    // The idempotence rule: a caller retrying after a dropped connection must
    // not be told its second attempt failed.
    let mut graph = empty();
    add(&mut graph, "write the docs");
    let done = Command::SetStatus {
        task: titled("write the docs"),
        status: Status::Done,
    };

    apply(&mut graph, &done).unwrap();
    let again = apply(&mut graph, &done).unwrap();

    assert!(!again.changed_something());
    assert!(matches!(again, Outcome::StatusSet { changed: false, .. }));
}

// ---- linking --------------------------------------------------------------

#[test]
fn a_task_can_be_made_a_subtask_of_another() {
    let mut graph = empty();
    let parent = add(&mut graph, "backend");
    let child = add(&mut graph, "design schema");

    apply(
        &mut graph,
        &Command::Link {
            task: titled("design schema"),
            relation: Relation::SubtaskOf,
            other: titled("backend"),
        },
    )
    .unwrap();

    assert_eq!(graph.parent(child), Some(parent));
}

#[test]
fn blocks_and_blocked_by_are_the_same_edge_from_either_end() {
    // The direction is the easiest thing to get backwards from a command line,
    // so both spellings exist and must agree.
    let mut one = empty();
    let a = add(&mut one, "sign the contract");
    let b = add(&mut one, "deploy");
    apply(
        &mut one,
        &Command::Link {
            task: titled("sign the contract"),
            relation: Relation::Blocks,
            other: titled("deploy"),
        },
    )
    .unwrap();

    let mut two = empty();
    add(&mut two, "sign the contract");
    add(&mut two, "deploy");
    apply(
        &mut two,
        &Command::Link {
            task: titled("deploy"),
            relation: Relation::BlockedBy,
            other: titled("sign the contract"),
        },
    )
    .unwrap();

    assert!(one.are_linked(a, b, EdgeKind::Blocks));
    assert_eq!(
        one.edges().len(),
        two.edges().len(),
        "the same single edge either way round"
    );
    assert!(
        two.tasks()
            .find(|t| t.title == "sign the contract")
            .map(|t| two.blocking(t.id).len())
            .unwrap()
            == 1
    );
}

#[test]
fn linking_something_already_linked_is_a_no_op() {
    let mut graph = empty();
    add(&mut graph, "backend");
    add(&mut graph, "design schema");
    let link = Command::Link {
        task: titled("design schema"),
        relation: Relation::SubtaskOf,
        other: titled("backend"),
    };

    apply(&mut graph, &link).unwrap();
    let again = apply(&mut graph, &link).unwrap();

    assert!(!again.changed_something());
    assert!(matches!(again, Outcome::Linked { already: true, .. }));
}

#[test]
fn a_cycle_is_refused_with_the_models_own_reason() {
    let mut graph = empty();
    add(&mut graph, "a");
    add(&mut graph, "b");
    apply(
        &mut graph,
        &Command::Link {
            task: titled("a"),
            relation: Relation::Blocks,
            other: titled("b"),
        },
    )
    .unwrap();

    let error = apply(
        &mut graph,
        &Command::Link {
            task: titled("b"),
            relation: Relation::Blocks,
            other: titled("a"),
        },
    )
    .unwrap_err();

    match error {
        OpError::Refused { message } => assert!(message.contains("cycle"), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn unlinking_removes_the_edge_and_repeats_harmlessly() {
    let mut graph = empty();
    let parent = add(&mut graph, "backend");
    let child = add(&mut graph, "design schema");
    apply(
        &mut graph,
        &Command::Link {
            task: titled("design schema"),
            relation: Relation::SubtaskOf,
            other: titled("backend"),
        },
    )
    .unwrap();

    let unlink = Command::Unlink {
        task: titled("design schema"),
        relation: Relation::SubtaskOf,
        other: titled("backend"),
    };
    apply(&mut graph, &unlink).unwrap();
    assert_eq!(graph.parent(child), None);
    assert!(graph.contains(parent), "unlinking is not deleting");

    let again = apply(&mut graph, &unlink).unwrap();
    assert!(!again.changed_something());
}

// ---- removing -------------------------------------------------------------

#[test]
fn a_task_holding_work_is_not_deleted_by_naming_its_root() {
    let mut graph = empty();
    add(&mut graph, "backend");
    add(&mut graph, "design schema");
    apply(
        &mut graph,
        &Command::Link {
            task: titled("design schema"),
            relation: Relation::SubtaskOf,
            other: titled("backend"),
        },
    )
    .unwrap();

    let error = apply(
        &mut graph,
        &Command::Remove {
            task: titled("backend"),
            recursive: false,
        },
    )
    .unwrap_err();

    assert!(matches!(error, OpError::HasSubtasks { count: 1, .. }));
    assert_eq!(graph.len(), 2, "nothing removed");
}

#[test]
fn recursive_removal_takes_the_branch() {
    let mut graph = empty();
    add(&mut graph, "backend");
    add(&mut graph, "design schema");
    apply(
        &mut graph,
        &Command::Link {
            task: titled("design schema"),
            relation: Relation::SubtaskOf,
            other: titled("backend"),
        },
    )
    .unwrap();

    let outcome = apply(
        &mut graph,
        &Command::Remove {
            task: titled("backend"),
            recursive: true,
        },
    )
    .unwrap();

    assert!(matches!(outcome, Outcome::Removed { also: 1, .. }));
    assert!(graph.is_empty());
}

// ---- listing --------------------------------------------------------------

#[test]
fn listing_reports_the_total_even_when_it_returns_fewer() {
    // So a caller knows whether it is looking at everything without asking a
    // second time.
    let mut graph = empty();
    for n in 0..10 {
        add(&mut graph, &format!("task {n}"));
    }

    let outcome = apply(
        &mut graph,
        &Command::List(Filter {
            limit: Some(3),
            ..Default::default()
        }),
    )
    .unwrap();

    let Outcome::Listed { rows, total } = outcome else {
        panic!("expected Listed")
    };
    assert_eq!(rows.len(), 3);
    assert_eq!(total, 10);
}

#[test]
fn listing_is_oldest_first_so_it_reads_in_the_order_things_were_added() {
    let mut graph = empty();
    add(&mut graph, "first");
    add(&mut graph, "second");
    add(&mut graph, "third");

    let Outcome::Listed { rows, .. } =
        apply(&mut graph, &Command::List(Filter::default())).unwrap()
    else {
        panic!("expected Listed")
    };
    let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(titles, vec!["first", "second", "third"]);
}

#[test]
fn filters_compose_by_intersection() {
    let mut graph = empty();
    add(&mut graph, "deploy the thing");
    add(&mut graph, "deploy the other thing");
    add(&mut graph, "write the docs");
    apply(
        &mut graph,
        &Command::SetStatus {
            task: titled("deploy the other thing"),
            status: Status::Done,
        },
    )
    .unwrap();

    let Outcome::Listed { rows, .. } = apply(
        &mut graph,
        &Command::List(Filter {
            search: Some("deploy".into()),
            status: vec![Status::Open],
            ..Default::default()
        }),
    )
    .unwrap() else {
        panic!("expected Listed")
    };

    assert_eq!(rows.len(), 1, "both filters, not either: {rows:?}");
    assert_eq!(rows[0].title, "deploy the thing");
}

#[test]
fn a_row_says_whether_the_work_can_be_started() {
    // Derived here because working it out needs blockers, children and the
    // inherited-blocker rule — three more calls for anything asking remotely.
    let mut graph = empty();
    add(&mut graph, "sign the contract");
    add(&mut graph, "deploy");
    apply(
        &mut graph,
        &Command::Link {
            task: titled("sign the contract"),
            relation: Relation::Blocks,
            other: titled("deploy"),
        },
    )
    .unwrap();

    let Outcome::Listed { rows, .. } =
        apply(&mut graph, &Command::List(Filter::default())).unwrap()
    else {
        panic!("expected Listed")
    };
    let state = |title: &str| {
        rows.iter()
            .find(|r| r.title == title)
            .map(|r| r.state.as_str())
            .unwrap()
    };
    assert_eq!(state("sign the contract"), "actionable");
    assert_eq!(state("deploy"), "blocked");
}

#[test]
fn a_parent_mid_progress_is_neither_actionable_nor_blocked() {
    let mut graph = empty();
    add(&mut graph, "backend");
    add(&mut graph, "design schema");
    apply(
        &mut graph,
        &Command::Link {
            task: titled("design schema"),
            relation: Relation::SubtaskOf,
            other: titled("backend"),
        },
    )
    .unwrap();

    let Outcome::Listed { rows, .. } =
        apply(&mut graph, &Command::List(Filter::default())).unwrap()
    else {
        panic!("expected Listed")
    };
    let backend = rows.iter().find(|r| r.title == "backend").unwrap();
    assert_eq!(backend.state, "in-progress");
}

#[test]
fn an_empty_result_is_still_a_success() {
    // The caller says "0 found"; it is not an error, and treating it as one
    // would have agents retrying a question that was already answered.
    let mut graph = empty();
    add(&mut graph, "write the docs");

    let outcome = apply(
        &mut graph,
        &Command::List(Filter {
            search: Some("nothing like this".into()),
            ..Default::default()
        }),
    )
    .unwrap();

    assert!(matches!(
        outcome,
        Outcome::Listed { ref rows, total: 0 } if rows.is_empty()
    ));
}

// ---- viewing --------------------------------------------------------------

#[test]
fn a_view_carries_the_structure_around_a_task() {
    let mut graph = empty();
    add(&mut graph, "backend");
    add(&mut graph, "design schema");
    add(&mut graph, "sign the contract");
    apply(
        &mut graph,
        &Command::Link {
            task: titled("design schema"),
            relation: Relation::SubtaskOf,
            other: titled("backend"),
        },
    )
    .unwrap();
    apply(
        &mut graph,
        &Command::Link {
            task: titled("sign the contract"),
            relation: Relation::Blocks,
            other: titled("design schema"),
        },
    )
    .unwrap();

    let Outcome::Viewed(detail) = apply(
        &mut graph,
        &Command::View {
            task: titled("design schema"),
        },
    )
    .unwrap() else {
        panic!("expected Viewed")
    };

    assert_eq!(detail.title, "design schema");
    assert_eq!(detail.path, vec!["backend"]);
    assert_eq!(detail.parent.map(|p| p.title), Some("backend".into()));
    assert_eq!(detail.blockers.len(), 1);
    assert_eq!(detail.blockers[0].title, "sign the contract");
    assert_eq!(detail.state, "blocked");
}

// ---- the wire -------------------------------------------------------------

#[test]
fn commands_and_outcomes_survive_a_round_trip_as_json() {
    // They cross a socket to reach a running window, so this is load-bearing
    // rather than incidental.
    let command = Command::Add {
        title: "write the docs".into(),
        notes: "with examples".into(),
        link: Some("https://example.com".into()),
        parent: Some(titled("backend")),
        blocks: vec![titled("ship it")],
        blocked_by: vec![],
        goal: true,
    };
    let text = serde_json::to_string(&command).unwrap();
    assert_eq!(serde_json::from_str::<Command>(&text).unwrap(), command);

    let outcome = Outcome::StatusSet {
        id: "abcd1234".into(),
        title: "write the docs".into(),
        from: Status::Open,
        to: Status::Done,
        changed: true,
    };
    let text = serde_json::to_string(&outcome).unwrap();
    assert_eq!(serde_json::from_str::<Outcome>(&text).unwrap(), outcome);
}

#[test]
fn reads_are_marked_as_reads_so_a_caller_knows_not_to_save() {
    assert!(!Command::List(Filter::default()).is_mutation());
    assert!(
        !Command::View {
            task: titled("x")
        }
        .is_mutation()
    );
    assert!(
        Command::SetStatus {
            task: titled("x"),
            status: Status::Done
        }
        .is_mutation()
    );
}
