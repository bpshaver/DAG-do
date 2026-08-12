use dagdo_import::{Format, ImportError, apply, parse, sniff};
use dagdo_model::{EdgeKind, Status, Task, TaskGraph, TaskId};

fn graph_of(text: &str) -> TaskGraph {
    let import = parse(text).expect("parses");
    apply(&TaskGraph::new(), &import).expect("applies").graph
}

fn id(graph: &TaskGraph, title: &str) -> TaskId {
    graph
        .tasks()
        .find(|t| t.title == title)
        .unwrap_or_else(|| panic!("no task titled {title:?}"))
        .id
}

// ---- markdown ------------------------------------------------------------

#[test]
fn indentation_becomes_containment() {
    let g = graph_of(
        "\
- [ ] ship v1
  - [ ] backend
    - [ ] design schema
  - [ ] frontend",
    );

    assert_eq!(g.len(), 4);
    assert_eq!(g.parent(id(&g, "backend")), Some(id(&g, "ship v1")));
    assert_eq!(g.parent(id(&g, "design schema")), Some(id(&g, "backend")));
    assert_eq!(g.parent(id(&g, "frontend")), Some(id(&g, "ship v1")));
    g.validate().unwrap();
}

#[test]
fn dedenting_returns_to_the_right_level() {
    // The stack has to pop back past two levels, not just one.
    let g = graph_of(
        "\
- [ ] a
  - [ ] b
    - [ ] c
- [ ] d",
    );
    assert_eq!(g.parent(id(&g, "c")), Some(id(&g, "b")));
    assert_eq!(g.parent(id(&g, "d")), None);
}

#[test]
fn checkboxes_set_status() {
    let g = graph_of(
        "\
- [x] done thing
- [ ] open thing
- [-] dropped thing
- no checkbox",
    );
    let status = |t: &str| g.task(id(&g, t)).unwrap().status;
    assert_eq!(status("done thing"), Status::Done);
    assert_eq!(status("open thing"), Status::Open);
    assert_eq!(status("dropped thing"), Status::Dropped);
    assert_eq!(status("no checkbox"), Status::Open);
}

#[test]
fn after_creates_a_dependency_and_takes_several() {
    let g = graph_of(
        "\
- [ ] docs
- [ ] ci
- [ ] ship @after(docs, ci)",
    );

    let ship = id(&g, "ship");
    assert_eq!(g.blockers(ship).len(), 2, "fan-in is the point");
    assert!(g.stalled().contains(&ship));
    assert!(g.actionable().contains(&id(&g, "docs")));
}

#[test]
fn labels_let_dependencies_reference_awkward_titles() {
    let g = graph_of(
        "\
- [ ] a really long title nobody wants to retype {#long}
- [ ] next @after(#long)",
    );

    let next = id(&g, "next");
    assert_eq!(
        g.blockers(next),
        vec![id(&g, "a really long title nobody wants to retype")]
    );
    // The label itself is not left in the title.
    assert!(!g.task(next).unwrap().title.contains('{'));
}

#[test]
fn tags_are_stripped_wherever_they_appear() {
    let g = graph_of("- [ ] build API {#api} @after(schema) ");
    assert_eq!(g.tasks().next().unwrap().title, "build API");
}

#[test]
fn prose_and_headings_are_skipped_when_a_list_is_present() {
    // The point of the format: paste a page of notes, get the tasks out.
    let g = graph_of(
        "\
# Sprint notes

We talked about the release. Some thoughts below.

- [ ] write docs
- [ ] fix CI

Anything else can wait.",
    );
    assert_eq!(g.len(), 2);
}

#[test]
fn a_document_with_no_bullets_is_one_task_per_line() {
    let g = graph_of("buy milk\nwalk the dog\ncall mum");
    assert_eq!(g.len(), 3);
    assert_eq!(g.orphans().len(), 3);
}

#[test]
fn tabs_and_spaces_both_nest() {
    let g = graph_of("- [ ] parent\n\t- [ ] child");
    assert_eq!(g.parent(id(&g, "child")), Some(id(&g, "parent")));
}

#[test]
fn bullet_styles_are_interchangeable() {
    let g = graph_of("* [ ] star\n+ [ ] plus\n- [ ] dash");
    assert_eq!(g.len(), 3);
}

// ---- resolving against the existing graph --------------------------------

#[test]
fn a_dependency_can_reference_a_task_already_in_the_graph() {
    // What makes it possible to paste new work hanging off existing tasks.
    let mut existing = TaskGraph::new();
    let anchor = Task::new("existing work").with_created_at(1);
    let anchor_id = anchor.id;
    existing.insert_task(anchor);

    let import = parse("- [ ] new thing @after(existing work)").unwrap();
    let applied = apply(&existing, &import).unwrap();

    let new_id = id(&applied.graph, "new thing");
    assert_eq!(applied.graph.blockers(new_id), vec![anchor_id]);
    assert!(applied.warnings.is_empty());
}

#[test]
fn an_unresolved_reference_warns_rather_than_failing() {
    // Losing ninety-nine good tasks over one bad reference would be unhelpful.
    let import = parse("- [ ] a\n- [ ] b @after(nothing by that name)").unwrap();
    let applied = apply(&TaskGraph::new(), &import).unwrap();

    assert_eq!(applied.added, 2);
    assert_eq!(applied.warnings.len(), 1);
    assert!(applied.warnings[0].contains("nothing by that name"));
}

#[test]
fn imported_tasks_sort_after_whatever_is_already_there() {
    // Ordering is the layout's stability key, so an import must not reshuffle
    // the existing diagram.
    let mut existing = TaskGraph::new();
    let first = Task::new("already here").with_created_at(7);
    let first_id = first.id;
    existing.insert_task(first);

    let applied = apply(&existing, &parse("- [ ] newcomer").unwrap()).unwrap();
    let order: Vec<TaskId> = applied.graph.tasks().map(|t| t.id).collect();

    assert_eq!(order.first(), Some(&first_id));
    assert_eq!(order.len(), 2);
}

// ---- failure modes -------------------------------------------------------

#[test]
fn a_dependency_loop_is_refused_outright() {
    // Structural nonsense fails the whole import: a half-applied task graph is
    // worse than none.
    let import = parse("- [ ] a @after(b)\n- [ ] b @after(a)").unwrap();
    let err = apply(&TaskGraph::new(), &import).unwrap_err();
    assert!(matches!(err, ImportError::DependencyLoop { .. }), "{err:?}");
}

#[test]
fn a_failed_import_leaves_the_original_graph_untouched() {
    let mut existing = TaskGraph::new();
    existing.insert_task(Task::new("untouched").with_created_at(1));

    let import = parse("- [ ] a @after(b)\n- [ ] b @after(a)").unwrap();
    assert!(apply(&existing, &import).is_err());

    assert_eq!(existing.len(), 1);
    existing.validate().unwrap();
}

#[test]
fn a_dependency_between_a_parent_and_its_subtask_is_dropped_with_a_warning() {
    // Containment already says everything the arrow would; the import keeps
    // the nesting and reports the arrow it left out, in both directions.
    for text in [
        "- [ ] parent @after(child)\n  - [ ] child",
        "- [ ] parent\n  - [ ] child @after(parent)",
    ] {
        let applied = apply(&TaskGraph::new(), &parse(text).unwrap()).unwrap();
        let g = &applied.graph;

        assert_eq!(g.parent(id(g, "child")), Some(id(g, "parent")));
        assert!(g.blockers(id(g, "parent")).is_empty());
        assert!(g.blockers(id(g, "child")).is_empty());
        // Silently dropping it would leave someone hunting for a missing arrow.
        assert_eq!(applied.warnings.len(), 1, "{:?}", applied.warnings);
        g.validate().unwrap();
    }
}

#[test]
fn empty_input_is_an_error_not_a_silent_no_op() {
    assert_eq!(
        apply(&TaskGraph::new(), &parse("\n\n# just a heading\n").unwrap()).unwrap_err(),
        ImportError::Empty
    );
}

// ---- jsonl ---------------------------------------------------------------

#[test]
fn format_is_sniffed_from_the_first_real_character() {
    assert_eq!(sniff("- [ ] a"), Format::Markdown);
    assert_eq!(sniff("\n\n{\"title\":\"a\"}"), Format::Jsonl);
    assert_eq!(sniff("plain line"), Format::Markdown);
}

#[test]
fn jsonl_expresses_the_same_structure() {
    let g = graph_of(
        r#"{"id":"backend","title":"backend"}
{"id":"schema","title":"design schema","status":"done","parent":"backend"}
{"id":"api","title":"build API","parent":"backend","after":["schema"]}"#,
    );

    assert_eq!(g.parent(id(&g, "build API")), Some(id(&g, "backend")));
    assert_eq!(g.blockers(id(&g, "build API")), vec![id(&g, "design schema")]);
    assert_eq!(g.task(id(&g, "design schema")).unwrap().status, Status::Done);
}

#[test]
fn jsonl_records_may_appear_before_their_parent() {
    let g = graph_of(
        r#"{"id":"child","title":"child","parent":"parent"}
{"id":"parent","title":"parent"}"#,
    );
    assert_eq!(g.parent(id(&g, "child")), Some(id(&g, "parent")));
}

#[test]
fn a_pasted_json_array_is_accepted_too() {
    let g = graph_of(
        r#"[
{"title":"a"},
{"title":"b"}
]"#,
    );
    assert_eq!(g.len(), 2);
}

#[test]
fn malformed_json_reports_its_line() {
    let err = parse("{\"title\":\"ok\"}\n{ nope").unwrap_err();
    match err {
        ImportError::BadJson { line, .. } => assert_eq!(line, 2),
        other => panic!("expected a line number, got {other:?}"),
    }
}

// ---- round trip ----------------------------------------------------------

#[test]
fn the_two_formats_produce_the_same_graph() {
    let from_markdown = graph_of(
        "\
- [ ] backend {#backend}
  - [x] design schema {#schema}
  - [ ] build API @after(#schema)",
    );
    let from_jsonl = graph_of(
        r#"{"id":"backend","title":"backend"}
{"id":"schema","title":"design schema","status":"done","parent":"backend"}
{"id":"api","title":"build API","parent":"backend","after":["schema"]}"#,
    );

    let shape = |g: &TaskGraph| {
        let mut v: Vec<(String, Option<String>, Vec<String>, bool)> = g
            .tasks()
            .map(|t| {
                let name = |i: TaskId| g.task(i).unwrap().title.clone();
                let mut blockers: Vec<String> = g.blockers(t.id).into_iter().map(name).collect();
                blockers.sort();
                (t.title.clone(), g.parent(t.id).map(name), blockers, t.is_open())
            })
            .collect();
        v.sort();
        v
    };
    assert_eq!(shape(&from_markdown), shape(&from_jsonl));
}

#[test]
fn edges_are_counted_for_the_caller() {
    let applied = apply(
        &TaskGraph::new(),
        &parse("- [ ] a\n  - [ ] b\n- [ ] c @after(a)").unwrap(),
    )
    .unwrap();

    assert_eq!(applied.added, 3);
    assert_eq!(applied.links, 2, "one containment, one dependency");
    let _ = EdgeKind::Blocks;
}
