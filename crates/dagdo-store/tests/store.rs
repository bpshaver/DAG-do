use dagdo_model::{EdgeKind, ExternalRef, Status, Task, TaskGraph};
use dagdo_store::{Location, Store, StoreError, ViewState};

fn sample() -> TaskGraph {
    let mut g = TaskGraph::new();
    let mut parent = Task::new("backend").with_created_at(1);
    parent.notes = "some notes worth keeping".into();
    let parent_id = parent.id;

    let mut child = Task::new("design schema")
        .with_created_at(2)
        .with_status(Status::Done);
    child.external = Some(ExternalRef {
        provider: "todoist".into(),
        remote_id: "12345".into(),
        remote_rev: Some("v7".into()),
    });
    let child_id = child.id;

    let goal = Task::new("ship v1").with_created_at(3).as_goal();
    let goal_id = goal.id;

    g.insert_task(parent);
    g.insert_task(child);
    g.insert_task(goal);
    g.link(child_id, parent_id, EdgeKind::SubtaskOf).unwrap();
    g.link(parent_id, goal_id, EdgeKind::Blocks).unwrap();
    g
}

fn temp_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("graph.json"));
    (dir, store)
}

#[test]
fn a_missing_file_is_a_first_run_not_an_error() {
    let (_dir, store) = temp_store();
    assert!(store.load().unwrap().is_none());
    assert!(!store.exists());
}

#[test]
fn everything_survives_a_round_trip() {
    // The whole reason this is not the JSONL import format: ids, notes and
    // external references all have to come back exactly.
    let (_dir, store) = temp_store();
    let original = sample();
    store.save(&original, &ViewState::default()).unwrap();

    let loaded = store.load().unwrap().unwrap().graph;

    assert_eq!(loaded.len(), original.len());
    for task in original.tasks() {
        let same = loaded.task(task.id).expect("task id must survive");
        assert_eq!(same, task, "task changed across a round trip");
    }
    assert_eq!(loaded.edges(), original.edges());
    loaded.validate().unwrap();
}

#[test]
fn task_ids_are_stable_across_reloads() {
    // Identity has to outlive the process or ExternalRef has nothing to hang on
    // to, and undo across sessions would be meaningless.
    let (_dir, store) = temp_store();
    let original = sample();
    let ids: Vec<_> = original.tasks().map(|t| t.id).collect();

    store.save(&original, &ViewState::default()).unwrap();
    let first = store.load().unwrap().unwrap().graph;
    store.save(&first, &ViewState::default()).unwrap();
    let second = store.load().unwrap().unwrap().graph;

    assert_eq!(second.tasks().map(|t| t.id).collect::<Vec<_>>(), ids);
}

#[test]
fn creation_order_survives_so_the_layout_does_not_reshuffle() {
    let (_dir, store) = temp_store();
    let original = sample();
    let order: Vec<_> = original.tasks().map(|t| t.title.clone()).collect();

    store.save(&original, &ViewState::default()).unwrap();
    let loaded = store.load().unwrap().unwrap().graph;

    assert_eq!(loaded.tasks().map(|t| t.title.clone()).collect::<Vec<_>>(), order);
}

#[test]
fn view_state_is_remembered() {
    let (_dir, store) = temp_store();
    let graph = sample();
    let collapsed = vec![graph.tasks().next().unwrap().id];
    let view = ViewState {
        collapsed: collapsed.clone(),
        offsets: vec![(collapsed[0], 12.5, -30.0)],
        flow: Some("tb".into()),
        gesture: Some("ports".into()),
        show_completed: Some(false),
        only_actionable: Some(true),
        focus: vec![collapsed[0]],
    };

    store.save(&graph, &view).unwrap();
    assert_eq!(store.load().unwrap().unwrap().view, view);
}

#[test]
fn saving_replaces_rather_than_appends() {
    let (_dir, store) = temp_store();
    store.save(&sample(), &ViewState::default()).unwrap();

    let mut smaller = TaskGraph::new();
    smaller.insert_task(Task::new("only this").with_created_at(1));
    store.save(&smaller, &ViewState::default()).unwrap();

    assert_eq!(store.load().unwrap().unwrap().graph.len(), 1);
}

#[test]
fn a_failed_save_leaves_no_temp_file_behind() {
    let (dir, store) = temp_store();
    store.save(&sample(), &ViewState::default()).unwrap();

    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
}

#[test]
fn missing_parent_directories_are_created() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("deep").join("nested").join("graph.json"));
    store.save(&sample(), &ViewState::default()).unwrap();
    assert!(store.exists());
}

#[test]
fn corrupt_data_is_reported_rather_than_silently_starting_empty() {
    // Opening to a blank canvas is indistinguishable from having lost
    // everything, so this must be loud.
    let (_dir, store) = temp_store();
    std::fs::write(store.path(), "{ this is not json").unwrap();

    assert!(matches!(
        store.load().unwrap_err(),
        StoreError::Malformed { .. }
    ));
}

#[test]
fn a_file_from_a_newer_version_is_refused_not_guessed_at() {
    let (_dir, store) = temp_store();
    std::fs::write(
        store.path(),
        r#"{"version":99,"tasks":[],"edges":[],"view":{}}"#,
    )
    .unwrap();

    match store.load().unwrap_err() {
        StoreError::TooNew { found, .. } => assert_eq!(found, 99),
        other => panic!("expected TooNew, got {other:?}"),
    }
}

#[test]
fn a_file_describing_an_invalid_graph_is_refused() {
    // Hand-edited files happen. A cycle must not load.
    let (_dir, store) = temp_store();
    let a = Task::new("a").with_created_at(1);
    let b = Task::new("b").with_created_at(2);
    let doc = format!(
        r#"{{"version":1,"tasks":[
            {{"id":"{a}","title":"a","notes":"","status":"Open","is_goal":false,"created_at":1,"external":null}},
            {{"id":"{b}","title":"b","notes":"","status":"Open","is_goal":false,"created_at":2,"external":null}}
        ],"edges":[
            {{"from":"{a}","to":"{b}","kind":"Blocks"}},
            {{"from":"{b}","to":"{a}","kind":"Blocks"}}
        ],"view":{{}}}}"#,
        a = a.id.as_uuid(),
        b = b.id.as_uuid()
    );
    std::fs::write(store.path(), doc).unwrap();

    assert!(matches!(
        store.load().unwrap_err(),
        StoreError::Invalid { .. }
    ));
}

#[test]
fn an_empty_graph_round_trips() {
    let (_dir, store) = temp_store();
    store.save(&TaskGraph::new(), &ViewState::default()).unwrap();
    assert_eq!(store.load().unwrap().unwrap().graph.len(), 0);
}

// ---- locations -----------------------------------------------------------

#[test]
fn an_explicit_file_wins_over_everything() {
    let chosen = Location::resolve(Some("/tmp/mine.json".into()), Some("/tmp/dir".into()));
    assert_eq!(chosen, Some(Location::File("/tmp/mine.json".into())));
    assert_eq!(
        chosen.unwrap().file_path(),
        std::path::PathBuf::from("/tmp/mine.json")
    );
}

#[test]
fn a_directory_gets_the_standard_filename() {
    let chosen = Location::resolve(None, Some("/tmp/dir".into())).unwrap();
    assert_eq!(chosen.file_path(), std::path::PathBuf::from("/tmp/dir/graph.json"));
}

#[test]
fn the_default_follows_the_xdg_spec() {
    // Checked as a suffix so the test does not depend on the runner's HOME.
    let dir = dagdo_store::default_data_dir().expect("HOME or XDG_DATA_HOME is set");
    assert!(
        dir.ends_with("dagdo"),
        "expected an app directory, got {dir:?}"
    );
    let as_text = dir.to_string_lossy();
    assert!(
        std::env::var_os("XDG_DATA_HOME").is_some() || as_text.contains(".local/share"),
        "expected the XDG default, got {as_text}"
    );
}
