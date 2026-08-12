use dagdo_model::{EdgeKind, Status, Task, TaskGraph, TaskId};
use dagdo_sync::{Base, ChangeKind, Policy, RemoteItem, reconcile};

fn item(key: &str, title: &str, status: Status) -> RemoteItem {
    RemoteItem {
        key: key.into(),
        title: title.into(),
        notes: String::new(),
        status,
        parent: None,
        blockers: Vec::new(),
        url: Some(format!("https://tracker.example/{key}")),
        skip_if_new: false,
    }
}

/// Most tests predate the skip rule and assert on import behaviour directly.
fn keep_everything() -> Policy {
    Policy {
        skip_already_finished: false,
        ..Default::default()
    }
}

/// `keep_everything`, plus a set of tracker keys to leave alone.
fn holding(keys: &[&str]) -> Policy {
    Policy {
        hold: keys.iter().map(|k| k.to_string()).collect(),
        ..keep_everything()
    }
}

fn container(graph: &mut TaskGraph) -> TaskId {
    let task = Task::new("Work / Compilation Agent").with_created_at(1);
    let id = task.id;
    graph.insert_task(task);
    id
}

fn find(graph: &TaskGraph, title: &str) -> TaskId {
    graph.tasks().find(|t| t.title == title).unwrap().id
}

// ---- import --------------------------------------------------------------

#[test]
fn new_items_land_under_the_configured_container() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "Set up Gitlab", Status::Open)],
        Some(under),
        &keep_everything(),
    );

    assert_eq!(report.imported, 1);
    let task = find(&graph, "Set up Gitlab");
    assert_eq!(graph.parent(task), Some(under));
    graph.validate().unwrap();
}

#[test]
fn imported_items_carry_a_reference_back_to_the_tracker() {
    // Without it there is no way to push a status change to the right item.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    let external = graph.task(find(&graph, "A")).unwrap().external.clone().unwrap();
    assert_eq!(external.provider, "ado");
    assert_eq!(external.remote_id, "81");
}

#[test]
fn syncing_twice_imports_nothing_the_second_time() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    let remote = [item("81", "A", Status::Open)];

    reconcile(&mut graph, &mut base, &remote, Some(under), &keep_everything());
    let second = reconcile(&mut graph, &mut base, &remote, Some(under), &keep_everything());

    assert_eq!(second.imported, 0);
    assert_eq!(graph.len(), 2, "the container and one task");
}

#[test]
fn the_tracker_owns_the_wording() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    reconcile(&mut graph, &mut base, &[item("81", "Old title", Status::Open)], Some(under), &keep_everything());
    reconcile(&mut graph, &mut base, &[item("81", "Renamed upstream", Status::Open)], Some(under), &keep_everything());

    assert!(graph.tasks().any(|t| t.title == "Renamed upstream"));
    assert!(!graph.tasks().any(|t| t.title == "Old title"));
}

// ---- status, three ways --------------------------------------------------

#[test]
fn a_remote_close_lands_locally() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Done)], Some(under), &keep_everything());

    assert_eq!(report.updated, 1);
    assert_eq!(graph.task(find(&graph, "A")).unwrap().status, Status::Done);
    assert!(report.push.is_empty(), "nothing to tell the tracker");
}

#[test]
fn a_local_close_is_queued_for_the_tracker() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    let task = find(&graph, "A");
    graph.modify(task, |t| t.status = Status::Done).unwrap();

    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    assert_eq!(report.push, vec![("81".to_string(), Status::Done)]);
    assert_eq!(graph.task(task).unwrap().status, Status::Done, "not reverted");
}

#[test]
fn a_local_reopen_is_pushed_too() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Done)], Some(under), &keep_everything());

    graph.modify(find(&graph, "A"), |t| t.status = Status::Open).unwrap();
    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Done)], Some(under), &keep_everything());

    assert_eq!(report.push, vec![("81".to_string(), Status::Open)]);
}

#[test]
fn when_both_sides_moved_differently_the_tracker_wins_and_says_so() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    graph.modify(find(&graph, "A"), |t| t.status = Status::Dropped).unwrap();
    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Done)], Some(under), &keep_everything());

    assert_eq!(graph.task(find(&graph, "A")).unwrap().status, Status::Done);
    assert!(report.push.is_empty());
    assert_eq!(report.warnings.len(), 1, "a discarded local decision is worth saying");
}

#[test]
fn agreeing_on_a_change_is_not_a_conflict() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    graph.modify(find(&graph, "A"), |t| t.status = Status::Done).unwrap();
    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Done)], Some(under), &keep_everything());

    assert!(report.warnings.is_empty());
    assert!(report.push.is_empty());
}

// ---- structure -----------------------------------------------------------

#[test]
fn hierarchy_from_the_tracker_is_reproduced() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let mut child = item("83", "Set up Gitlab", Status::Open);
    child.parent = Some("81".into());

    reconcile(
        &mut graph,
        &mut base,
        &[item("81", "Epic", Status::Open), child],
        Some(under),
        &keep_everything(),
    );

    assert_eq!(graph.parent(find(&graph, "Set up Gitlab")), Some(find(&graph, "Epic")));
    graph.validate().unwrap();
}

#[test]
fn a_link_the_tracker_drops_is_dropped_here_too() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let mut child = item("83", "Child", Status::Open);
    child.parent = Some("81".into());
    reconcile(&mut graph, &mut base, &[item("81", "Epic", Status::Open), child], Some(under), &keep_everything());

    // Reparented away upstream.
    reconcile(
        &mut graph,
        &mut base,
        &[item("81", "Epic", Status::Open), item("83", "Child", Status::Open)],
        Some(under),
        &keep_everything(),
    );

    assert_ne!(graph.parent(find(&graph, "Child")), Some(find(&graph, "Epic")));
}

#[test]
fn structure_you_added_yourself_is_never_touched() {
    // The whole point of the tool: two tickets the tracker thinks are unrelated
    // can be given a dependency, and a sync must not undo it.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    let remote = [
        item("81", "One", Status::Open),
        item("82", "Two", Status::Open),
    ];
    reconcile(&mut graph, &mut base, &remote, Some(under), &keep_everything());

    let (one, two) = (find(&graph, "One"), find(&graph, "Two"));
    graph.link(one, two, EdgeKind::Blocks).unwrap();

    reconcile(&mut graph, &mut base, &remote, Some(under), &keep_everything());

    assert_eq!(graph.blockers(two), vec![one], "your dependency survived");
    graph.validate().unwrap();
}

#[test]
fn a_local_task_hanging_off_an_imported_one_survives() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    let remote = [item("81", "Ticket", Status::Open)];
    reconcile(&mut graph, &mut base, &remote, Some(under), &keep_everything());

    let mine = Task::new("my breakdown step").with_created_at(500);
    let mine_id = mine.id;
    graph.insert_task(mine);
    graph.link(mine_id, find(&graph, "Ticket"), EdgeKind::SubtaskOf).unwrap();

    reconcile(&mut graph, &mut base, &remote, Some(under), &keep_everything());

    assert!(graph.contains(mine_id), "never created upstream, never removed here");
    assert_eq!(graph.parent(mine_id), Some(find(&graph, "Ticket")));
}

#[test]
fn a_parent_outside_the_imported_scope_leaves_the_item_in_its_container() {
    // #82's parent is #130, which is not in the area being imported.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let mut orphaned = item("82", "Test feature", Status::Open);
    orphaned.parent = Some("130".into());

    reconcile(&mut graph, &mut base, &[orphaned], Some(under), &keep_everything());

    assert_eq!(graph.parent(find(&graph, "Test feature")), Some(under));
    graph.validate().unwrap();
}

// ---- disappearance -------------------------------------------------------

#[test]
fn an_item_the_tracker_forgets_is_kept_and_flagged() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "Ticket", Status::Open)], Some(under), &keep_everything());

    let report = reconcile(&mut graph, &mut base, &[], Some(under), &keep_everything());

    assert!(graph.tasks().any(|t| t.title == "Ticket"), "not deleted");
    assert_eq!(report.warnings.len(), 1);
    assert!(report.warnings[0].contains("no longer in ado"));
}

#[test]
fn nothing_is_ever_queued_for_creation_in_the_tracker() {
    // A purely local task must never turn into a work item.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let mine = Task::new("just mine").with_created_at(9);
    graph.insert_task(mine);

    let report = reconcile(&mut graph, &mut base, &[], Some(under), &keep_everything());

    assert!(report.push.is_empty());
    assert_eq!(report.imported, 0);
}

#[test]
fn imported_work_sorts_after_what_is_already_there() {
    // Creation order is the layout's stability key; an import must not
    // reshuffle the existing diagram.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Open), item("82", "B", Status::Open)],
        Some(under),
        &keep_everything(),
    );

    let order: Vec<String> = graph.tasks().map(|t| t.title.clone()).collect();
    assert_eq!(order[0], "Work / Compilation Agent");
    let _ = under;
}

// ---- what is worth importing at all --------------------------------------

#[test]
fn work_already_finished_when_first_seen_is_not_imported() {
    // A tracker's closed backlog is history, not work. Importing it as closed
    // just buries the open items.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let report = reconcile(
        &mut graph,
        &mut base,
        &[
            item("81", "Long done", Status::Done),
            item("82", "Still open", Status::Open),
        ],
        Some(under),
        &Policy::default(),
    );

    assert_eq!(report.imported, 1);
    assert_eq!(report.skipped, 1);
    assert!(!graph.tasks().any(|t| t.title == "Long done"));
    assert!(graph.tasks().any(|t| t.title == "Still open"));
}

#[test]
fn an_item_already_tracked_still_follows_the_tracker_when_it_closes() {
    // The other half of the rule, and the one that matters: something already
    // in the graph must be seen closing, not silently ignored — it may have
    // local work hanging off it.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &Policy::default());

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Done)],
        Some(under),
        &Policy::default(),
    );

    assert_eq!(report.skipped, 0, "not new, so the skip rule does not apply");
    assert_eq!(report.updated, 1);
    assert_eq!(graph.task(find(&graph, "A")).unwrap().status, Status::Done);
}

#[test]
fn a_configured_ignored_state_is_left_alone_when_new() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    // The provider marks it; reconcile enforces it.
    let mut resolved = item("81", "Awaiting verification", Status::Open);
    resolved.skip_if_new = true;

    let report = reconcile(&mut graph, &mut base, &[resolved], Some(under), &Policy::default());

    assert_eq!(report.skipped, 1);
    assert!(!graph.tasks().any(|t| t.title == "Awaiting verification"));
}

#[test]
fn an_ignored_state_still_updates_something_already_tracked() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &Policy::default());

    let mut later = item("81", "A renamed", Status::Open);
    later.skip_if_new = true;
    let report = reconcile(&mut graph, &mut base, &[later], Some(under), &Policy::default());

    assert_eq!(report.skipped, 0);
    assert!(graph.tasks().any(|t| t.title == "A renamed"));
}

#[test]
fn skipping_leaves_no_trace_so_reopening_upstream_brings_it_in() {
    // A skipped item is not recorded, so if it later reopens it looks new —
    // which is exactly right.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Done)], Some(under), &Policy::default());
    assert!(base.items.is_empty(), "nothing remembered about a skipped item");

    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &Policy::default());
    assert_eq!(report.imported, 1);
}

// ---- title prefixes ------------------------------------------------------

#[test]
fn a_prefix_marks_where_a_task_came_from() {
    assert_eq!(
        dagdo_sync::prefixed("ADO #{key}", "853", "Fix the exporter"),
        "ADO #853 Fix the exporter"
    );
    assert_eq!(
        dagdo_sync::prefixed("GH #{key}", "412", "Retry on timeout"),
        "GH #412 Retry on timeout"
    );
}

#[test]
fn prefixing_twice_does_not_stack() {
    // The tracker owns the wording, so titles are rewritten on every sync.
    // Without this the prefix would grow by one each time.
    let once = dagdo_sync::prefixed("ADO #{key}", "853", "Fix the exporter");
    let twice = dagdo_sync::prefixed("ADO #{key}", "853", &once);
    assert_eq!(once, twice);
}

#[test]
fn an_empty_template_leaves_the_title_alone() {
    assert_eq!(dagdo_sync::prefixed("", "853", "Fix it"), "Fix it");
    assert_eq!(dagdo_sync::prefixed("   ", "853", "Fix it"), "Fix it");
}

#[test]
fn a_template_without_a_placeholder_is_used_literally() {
    assert_eq!(dagdo_sync::prefixed("[work]", "853", "Fix it"), "[work] Fix it");
}

#[test]
fn a_title_that_merely_mentions_the_number_is_still_prefixed() {
    // Only a leading marker counts; "see ADO #853" in the middle is prose.
    let out = dagdo_sync::prefixed("ADO #{key}", "853", "see ADO #853 for context");
    assert_eq!(out, "ADO #853 see ADO #853 for context");
}

// ---- what a tracker owns -------------------------------------------------

#[test]
fn imported_structure_is_reported_as_the_trackers() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let mut child = item("83", "Child", Status::Open);
    child.parent = Some("81".into());
    child.blockers = vec!["81".into()];
    reconcile(
        &mut graph,
        &mut base,
        &[item("81", "Epic", Status::Open), child],
        Some(under),
        &Policy::default(),
    );

    let epic = base.task_for("81").unwrap();
    let kid = base.task_for("83").unwrap();
    let locked = base.locked();

    assert!(locked.contains(&dagdo_sync::Link {
        from: kid,
        to: epic,
        kind: EdgeKind::SubtaskOf
    }));
    assert!(locked.contains(&dagdo_sync::Link {
        from: epic,
        to: kid,
        kind: EdgeKind::Blocks
    }));
}

#[test]
fn an_edge_you_drew_is_never_reported_as_the_trackers() {
    // The distinction the whole superset model rests on.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(
        &mut graph,
        &mut base,
        &[item("81", "One", Status::Open), item("82", "Two", Status::Open)],
        Some(under),
        &Policy::default(),
    );

    let (one, two) = (base.task_for("81").unwrap(), base.task_for("82").unwrap());
    graph.link(one, two, EdgeKind::Blocks).unwrap();

    assert!(!base.locked().contains(&dagdo_sync::Link {
        from: one,
        to: two,
        kind: EdgeKind::Blocks
    }));
}

#[test]
fn a_link_the_tracker_drops_stops_being_locked() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let mut child = item("83", "Child", Status::Open);
    child.parent = Some("81".into());
    let remote = [item("81", "Epic", Status::Open), child];
    reconcile(&mut graph, &mut base, &remote, Some(under), &Policy::default());
    assert_eq!(base.locked().len(), 1);

    // Reparented away upstream: no longer theirs to own.
    reconcile(
        &mut graph,
        &mut base,
        &[item("81", "Epic", Status::Open), item("83", "Child", Status::Open)],
        Some(under),
        &Policy::default(),
    );
    assert!(base.locked().is_empty());
}

#[test]
fn an_imported_task_keeps_a_way_back_to_its_source() {
    let mut graph = TaskGraph::new();
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("7", "ticket", Status::Open)], None, &keep_everything());

    let task = graph.tasks().next().expect("imported");
    assert_eq!(task.url.as_deref(), Some("https://tracker.example/7"));
}

#[test]
fn a_moved_item_does_not_leave_a_dead_link_behind() {
    // The tracker owns the URL as much as the title: an organisation rename
    // would otherwise strand every task pointing at the old address.
    let mut graph = TaskGraph::new();
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("7", "ticket", Status::Open)], None, &keep_everything());

    let mut moved = item("7", "ticket", Status::Open);
    moved.url = Some("https://tracker.example/new-home/7".into());
    reconcile(&mut graph, &mut base, &[moved], None, &keep_everything());

    let task = graph.tasks().next().expect("still there");
    assert_eq!(task.url.as_deref(), Some("https://tracker.example/new-home/7"));
}

// ---- a state file that lost track of tasks the graph still holds ----------

#[test]
fn an_item_missing_from_the_state_is_re_matched_not_imported_twice() {
    // This is the failure it was written for: 28 ADO items already in the graph
    // were absent from the state file, so a startup sync created a second copy
    // of every one of them and then tracked the copy — orphaning the parents and
    // blockers that had been set on the originals.
    let mut graph = TaskGraph::new();
    let mut base = Base::new("ado");
    let remote = [item("85", "export code to a DAG file", Status::Open)];

    reconcile(&mut graph, &mut base, &remote, None, &keep_everything());
    let original = find(&graph, "export code to a DAG file");

    // The state loses its entry while the task stays put, exactly as on disk.
    base.items.clear();

    let report = reconcile(&mut graph, &mut base, &remote, None, &keep_everything());

    assert_eq!(graph.len(), 1, "one tracker item is one task");
    assert_eq!(report.imported, 0, "nothing new to import");
    assert_eq!(report.adopted, 1);
    assert_eq!(
        base.items["85"].task, original,
        "the state must point back at the task that was already there"
    );
}

#[test]
fn re_matching_keeps_the_local_structure_on_the_original() {
    // The orphaning is the damage, not the duplicate box: re-importing loses
    // whatever the task had been filed under and what it was waiting on.
    let mut graph = TaskGraph::new();
    let mut base = Base::new("ado");
    let remote = [item("85", "ticket", Status::Open)];
    reconcile(&mut graph, &mut base, &remote, None, &keep_everything());
    let original = find(&graph, "ticket");

    let home = Task::new("my own grouping").with_created_at(99);
    let home_id = home.id;
    graph.insert_task(home);
    graph.link(original, home_id, EdgeKind::SubtaskOf).unwrap();

    base.items.clear();
    reconcile(&mut graph, &mut base, &remote, None, &keep_everything());

    assert_eq!(graph.parent(original), Some(home_id), "still filed where I put it");
    assert_eq!(graph.len(), 2, "no second copy at the top level");
}

#[test]
fn re_matching_never_pushes_anything_upstream() {
    // Adopting is a bookkeeping repair. Treating the adopted task's status as a
    // local change would write it to the tracker on the strength of a state
    // file that was wrong in the first place.
    let mut graph = TaskGraph::new();
    let mut base = Base::new("ado");
    let remote = [item("85", "ticket", Status::Open)];
    reconcile(&mut graph, &mut base, &remote, None, &keep_everything());
    let original = find(&graph, "ticket");
    graph.modify(original, |t| t.status = Status::Done).unwrap();

    base.items.clear();
    let report = reconcile(&mut graph, &mut base, &remote, None, &keep_everything());

    assert_eq!(report.adopted, 1);
    assert!(
        report.push.is_empty(),
        "a lost state entry is not evidence of a local decision to send"
    );
}

#[test]
fn a_task_deleted_locally_is_still_re_imported() {
    // The adopt path must not swallow the case the old comment was about: if the
    // task really is gone, a fresh one is correct.
    let mut graph = TaskGraph::new();
    let mut base = Base::new("ado");
    let remote = [item("85", "ticket", Status::Open)];
    reconcile(&mut graph, &mut base, &remote, None, &keep_everything());
    let original = find(&graph, "ticket");

    graph.remove_task(original);
    let report = reconcile(&mut graph, &mut base, &remote, None, &keep_everything());

    assert_eq!(report.imported, 1);
    assert_eq!(report.adopted, 0);
    assert_eq!(graph.len(), 1);
}

#[test]
fn another_providers_item_with_the_same_key_is_not_adopted() {
    // Keys are only unique within a tracker, so identity is the pair.
    let mut graph = TaskGraph::new();
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("85", "ado ticket", Status::Open)], None, &keep_everything());

    let mut other = Base::new("todoist");
    let report = reconcile(
        &mut graph,
        &mut other,
        &[item("85", "todoist task", Status::Open)],
        None,
        &keep_everything(),
    );

    assert_eq!(report.adopted, 0);
    assert_eq!(report.imported, 1);
    assert_eq!(graph.len(), 2, "two trackers, two tasks");
}

// ---- what a sync would do, before it does it ------------------------------

#[test]
fn a_new_item_is_reported_as_something_being_created() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "Set up Gitlab", Status::Open)],
        Some(under),
        &keep_everything(),
    );

    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].key, "81");
    assert_eq!(report.changes[0].title, "Set up Gitlab");
    assert_eq!(report.changes[0].kind, ChangeKind::Create);
}

#[test]
fn a_remote_close_is_reported_as_a_status_moving() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Done)], Some(under), &keep_everything());

    assert_eq!(
        report.changes.iter().map(|c| c.kind).collect::<Vec<_>>(),
        vec![ChangeKind::Status { from: Status::Open, to: Status::Done }]
    );
}

#[test]
fn a_status_move_is_reported_against_what_the_task_currently_shows() {
    // Not against the last agreed state: the dialog has to say what the person
    // reading it will see change, and a local edit has already moved that.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    graph.modify(find(&graph, "A"), |t| t.status = Status::Dropped).unwrap();
    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Done)], Some(under), &keep_everything());

    assert_eq!(
        report.changes[0].kind,
        ChangeKind::Status { from: Status::Dropped, to: Status::Done }
    );
}

#[test]
fn a_sync_that_changes_nothing_has_nothing_to_review() {
    // The dialog is skipped entirely on this, so an unchanged tracker must not
    // produce a list with one invisible row in it.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    let remote = [item("81", "A", Status::Open)];
    reconcile(&mut graph, &mut base, &remote, Some(under), &keep_everything());

    let report = reconcile(&mut graph, &mut base, &remote, Some(under), &keep_everything());

    assert!(report.changes.is_empty(), "{:?}", report.changes);
}

#[test]
fn a_local_close_waiting_to_be_pushed_is_not_offered_for_review() {
    // Nothing local changes, so there is nothing to say no to here — and the
    // dialog is about what is arriving, not what is leaving.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    graph.modify(find(&graph, "A"), |t| t.status = Status::Done).unwrap();
    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    assert!(!report.push.is_empty(), "still queued for the tracker");
    assert!(report.changes.is_empty(), "{:?}", report.changes);
}

#[test]
fn an_item_skipped_for_being_finished_is_not_offered_for_review() {
    let mut graph = TaskGraph::new();
    let mut base = Base::new("ado");

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "long done", Status::Done)],
        None,
        &Policy::default(),
    );

    assert_eq!(report.skipped, 1);
    assert!(report.changes.is_empty());
}

// ---- holding an item back -------------------------------------------------

#[test]
fn a_held_new_item_is_not_imported() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "wanted", Status::Open), item("82", "not wanted", Status::Open)],
        Some(under),
        &holding(&["82"]),
    );

    assert_eq!(report.imported, 1);
    assert_eq!(report.held, 1);
    assert!(graph.tasks().all(|t| t.title != "not wanted"));
    assert_eq!(graph.tasks().filter(|t| t.title == "wanted").count(), 1);
}

#[test]
fn a_held_new_item_is_offered_again_next_time() {
    // Holding is "not now", not "never": the state file must not record an item
    // that was never brought in, or it would look tracked and never come back.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    let remote = [item("82", "not yet", Status::Open)];

    reconcile(&mut graph, &mut base, &remote, Some(under), &holding(&["82"]));
    assert!(base.items.is_empty(), "nothing was agreed");

    let report = reconcile(&mut graph, &mut base, &remote, Some(under), &keep_everything());

    assert_eq!(report.imported, 1);
    assert_eq!(report.changes[0].kind, ChangeKind::Create);
}

#[test]
fn a_held_status_change_leaves_the_task_alone() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Done)],
        Some(under),
        &holding(&["81"]),
    );

    assert_eq!(graph.task(find(&graph, "A")).unwrap().status, Status::Open);
    assert_eq!(report.updated, 0);
    assert_eq!(report.held, 1);
    assert!(report.changes.is_empty(), "a held item is not a change");
}

#[test]
fn a_held_status_change_is_offered_again_next_time() {
    // The last agreed state has to survive the hold, or the difference the
    // tracker is reporting disappears and the close is silently lost.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    let closed = [item("81", "A", Status::Done)];
    reconcile(&mut graph, &mut base, &closed, Some(under), &holding(&["81"]));
    let report = reconcile(&mut graph, &mut base, &closed, Some(under), &keep_everything());

    assert_eq!(report.updated, 1);
    assert_eq!(
        report.changes[0].kind,
        ChangeKind::Status { from: Status::Open, to: Status::Done }
    );
    assert_eq!(graph.task(find(&graph, "A")).unwrap().status, Status::Done);
}

#[test]
fn a_held_item_keeps_pointing_at_the_task_it_already_had() {
    // Dropping the entry instead of carrying it forward would lose the link
    // between key and task, and the next sync would have to re-adopt it.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());
    let task = find(&graph, "A");

    reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Done)],
        Some(under),
        &holding(&["81"]),
    );

    assert_eq!(base.task_for("81"), Some(task));
}

#[test]
fn a_held_item_does_not_look_like_it_disappeared() {
    // It is still in the fetch; we simply chose not to act on it. Warning about
    // it would report a tracker problem that does not exist.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Done)],
        Some(under),
        &holding(&["81"]),
    );

    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[test]
fn a_held_item_does_not_have_the_trackers_wording_written_over_it() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "old title", Status::Open)], Some(under), &keep_everything());

    reconcile(
        &mut graph,
        &mut base,
        &[item("81", "new title", Status::Open)],
        Some(under),
        &holding(&["81"]),
    );

    assert!(graph.tasks().any(|t| t.title == "old title"));
}

#[test]
fn a_held_item_does_not_have_the_trackers_structure_applied() {
    // `81` is already tracked, so it is named in the snapshot and would be
    // reachable for linking even while held.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Open), item("82", "B", Status::Open)],
        Some(under),
        &keep_everything(),
    );
    let (a, b) = (find(&graph, "A"), find(&graph, "B"));

    let mut blocked = item("82", "B", Status::Open);
    blocked.blockers = vec!["81".into()];
    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Open), blocked],
        Some(under),
        &holding(&["82"]),
    );

    assert!(!graph.are_linked(a, b, EdgeKind::Blocks));
    assert_eq!(report.links_added, 0);
}

#[test]
fn a_held_item_that_moved_locally_is_still_not_pushed() {
    // Holding means this sync did not happen for the item, in both directions:
    // sending the local status while refusing the remote one would be half a
    // merge, and the tracker would then disagree with the snapshot.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());
    graph.modify(find(&graph, "A"), |t| t.status = Status::Done).unwrap();

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Open)],
        Some(under),
        &holding(&["81"]),
    );

    assert!(report.push.is_empty());
    assert_eq!(base.items["81"].status, Status::Open, "still disagreeing");
}

#[test]
fn holding_everything_changes_nothing_at_all() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    let before = graph.clone();

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Open), item("82", "B", Status::Done)],
        Some(under),
        &holding(&["81", "82"]),
    );

    assert_eq!(report.held, 2);
    assert_eq!(graph.len(), before.len());
    assert!(base.items.is_empty());
    assert!(report.changes.is_empty());
    assert_eq!(report.summary(), "2 held back");
}

#[test]
fn holding_a_key_no_tracker_mentioned_is_harmless() {
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    let report = reconcile(
        &mut graph,
        &mut base,
        &[item("81", "A", Status::Open)],
        Some(under),
        &holding(&["999"]),
    );

    assert_eq!(report.imported, 1);
    assert_eq!(report.held, 0);
}

// ---- a tracker state that already means "done" ----------------------------

#[test]
fn an_item_the_tracker_already_calls_done_is_never_pushed() {
    // The case behind mapping ADO's `Resolved` to done: once the tracker's own
    // state maps to Done, DAG-do has nothing to tell it, and writing `Closed`
    // over `Resolved` would change the tracker's state for no reason.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");

    // The provider maps whatever state it saw onto Done before we ever see it.
    let resolved = [item("81", "fixed, awaiting verification", Status::Done)];
    reconcile(&mut graph, &mut base, &resolved, Some(under), &keep_everything());

    let task = find(&graph, "fixed, awaiting verification");
    assert_eq!(graph.task(task).unwrap().status, Status::Done, "shown as done");

    // Sync again with the tracker unchanged: nothing to say in either direction.
    let report = reconcile(&mut graph, &mut base, &resolved, Some(under), &keep_everything());
    assert!(report.push.is_empty(), "{:?}", report.push);
    assert_eq!(report.updated, 0);
}

#[test]
fn completing_something_the_tracker_already_calls_done_pushes_nothing() {
    // Marking it done locally when it is already done both places is a no-op,
    // so no write goes out and the tracker keeps whichever done-ish state it had.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    let resolved = [item("81", "A", Status::Done)];
    reconcile(&mut graph, &mut base, &resolved, Some(under), &keep_everything());

    // Whatever the UI does, the graph ends up at Done — it already was.
    let task = find(&graph, "A");
    graph.modify(task, |t| t.status = Status::Done).unwrap();

    let report = reconcile(&mut graph, &mut base, &resolved, Some(under), &keep_everything());
    assert!(report.push.is_empty(), "{:?}", report.push);
}

#[test]
fn a_local_close_is_still_pushed_when_the_tracker_disagrees() {
    // The guard above must not swallow the case pushing exists for.
    let mut graph = TaskGraph::new();
    let under = container(&mut graph);
    let mut base = Base::new("ado");
    reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    graph.modify(find(&graph, "A"), |t| t.status = Status::Done).unwrap();
    let report = reconcile(&mut graph, &mut base, &[item("81", "A", Status::Open)], Some(under), &keep_everything());

    assert_eq!(report.push, vec![("81".to_string(), Status::Done)]);
}
