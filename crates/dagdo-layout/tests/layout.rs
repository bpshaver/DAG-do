//! Geometry and collapse-projection tests.
//!
//! The fixture is deliberately awkward: nesting two deep, an edge inside a
//! cluster, an edge crossing clusters, an edge landing on a cluster rather than
//! a leaf, and a disconnected node.
//!
//! ```text
//!   ship v1                      (goal; cluster of clusters)
//!   ├── backend
//!   │   ├── schema               schema blocks api      (inside a cluster)
//!   │   └── api                  api blocks canvas      (crosses clusters)
//!   └── frontend
//!       ├── canvas
//!       └── inbox
//!   research blocks backend      (edge onto a cluster)
//!   loose                        (orphan)
//! ```

use std::collections::{HashMap, HashSet};

use dagdo_layout::{Options, layout};
use dagdo_model::{EdgeKind, Task, TaskGraph, TaskId};

const NAMES: [&str; 9] = [
    "ship v1", "backend", "frontend", "schema", "api", "canvas", "inbox", "research", "loose",
];

fn fixture() -> (TaskGraph, HashMap<&'static str, TaskId>) {
    let mut g = TaskGraph::new();
    let mut ids = HashMap::new();

    for (n, title) in NAMES.into_iter().enumerate() {
        // created_at drives ordering, which drives layout stability. Ids stay
        // random, as they are in the real app.
        let task = Task::new(title).with_created_at(n as u64);
        ids.insert(title, task.id);
        g.insert_task(task);
    }

    for (child, parent) in [
        ("backend", "ship v1"),
        ("frontend", "ship v1"),
        ("schema", "backend"),
        ("api", "backend"),
        ("canvas", "frontend"),
        ("inbox", "frontend"),
    ] {
        g.link(ids[child], ids[parent], EdgeKind::SubtaskOf).unwrap();
    }
    for (blocker, blocked) in [
        ("schema", "api"),
        ("api", "canvas"),
        ("research", "backend"),
    ] {
        g.link(ids[blocker], ids[blocked], EdgeKind::Blocks).unwrap();
    }

    g.validate().unwrap();
    (g, ids)
}

fn collapsed_of(ids: &HashMap<&str, TaskId>, names: &[&str]) -> HashSet<TaskId> {
    names.iter().map(|n| ids[*n]).collect()
}

// ---- expanded ------------------------------------------------------------

#[test]
fn every_child_is_geometrically_inside_its_parent() {
    let (g, ids) = fixture();
    let l = layout(&g, &Options::default());

    for (child, parent) in [
        ("schema", "backend"),
        ("api", "backend"),
        ("canvas", "frontend"),
        ("inbox", "frontend"),
        ("backend", "ship v1"),
        ("frontend", "ship v1"),
    ] {
        let c = l.node(ids[child]).unwrap();
        let p = l.node(ids[parent]).unwrap();
        assert!(
            p.rect.contains_rect(&c.rect),
            "{child} {:?} escapes {parent} {:?}",
            c.rect,
            p.rect
        );
    }
}

#[test]
fn nesting_depth_and_cluster_flags_are_reported() {
    let (g, ids) = fixture();
    let l = layout(&g, &Options::default());

    assert_eq!(l.node(ids["ship v1"]).unwrap().depth, 0);
    assert_eq!(l.node(ids["backend"]).unwrap().depth, 1);
    assert_eq!(l.node(ids["schema"]).unwrap().depth, 2);

    assert!(l.node(ids["backend"]).unwrap().is_cluster);
    assert!(!l.node(ids["schema"]).unwrap().is_cluster);
    assert!(!l.node(ids["backend"]).unwrap().is_collapsed);
}

#[test]
fn parents_are_emitted_before_their_children() {
    // A renderer drawing in order must get containers first, or children end up
    // underneath the box that holds them.
    let (g, ids) = fixture();
    let l = layout(&g, &Options::default());

    let position = |id: TaskId| l.nodes.iter().position(|n| n.id == id).unwrap();
    assert!(position(ids["ship v1"]) < position(ids["backend"]));
    assert!(position(ids["backend"]) < position(ids["schema"]));
}

#[test]
fn containment_never_becomes_an_edge() {
    // SubtaskOf is drawn as nesting. If it also produced an arrow, every parent
    // would sprout redundant lines to its children.
    let (g, ids) = fixture();
    let l = layout(&g, &Options::default());

    assert!(
        !l.edges
            .iter()
            .any(|e| e.from == ids["schema"] && e.to == ids["backend"]),
        "a SubtaskOf relationship leaked into the edge list"
    );
    // Only the three Blocks edges.
    assert_eq!(l.edges.len(), 3);
    for e in &l.edges {
        assert!(e.points.len() >= 2, "edge has no routed polyline: {e:?}");
    }
}

#[test]
fn blockers_are_ranked_before_what_they_block() {
    let (g, ids) = fixture();
    let l = layout(&g, &Options::default());
    let x = |n: &str| l.node(ids[n]).unwrap().rect.x;
    assert!(x("schema") < x("api"), "schema blocks api, so it sits left");
}

#[test]
fn layout_is_stable_across_runs() {
    // Ids are random per run; created_at ordering is what keeps this stable.
    let (g1, _) = fixture();
    let (g2, _) = fixture();
    let (a, b) = (
        layout(&g1, &Options::default()),
        layout(&g2, &Options::default()),
    );

    let shape = |l: &dagdo_layout::Layout| {
        let mut v: Vec<(usize, i64, i64, i64, i64)> = l
            .nodes
            .iter()
            .map(|n| {
                (
                    n.depth,
                    n.rect.x as i64,
                    n.rect.y as i64,
                    n.rect.w as i64,
                    n.rect.h as i64,
                )
            })
            .collect();
        v.sort_unstable();
        v
    };
    assert_eq!(shape(&a), shape(&b));
}

// ---- collapsed -----------------------------------------------------------

#[test]
fn collapsing_hides_descendants_and_closes_the_box() {
    let (g, ids) = fixture();
    let opts = Options {
        collapsed: collapsed_of(&ids, &["backend"]),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    assert!(l.node(ids["schema"]).is_none());
    assert!(l.node(ids["api"]).is_none());

    let backend = l.node(ids["backend"]).unwrap();
    assert!(backend.is_collapsed);
    assert!(!backend.is_cluster, "a collapsed box is a card, not a container");

    // Siblings elsewhere are untouched.
    assert!(l.node(ids["canvas"]).is_some());
}

#[test]
fn an_edge_from_a_hidden_child_reattaches_to_the_collapsed_box() {
    // api blocks canvas. Collapse backend and api disappears — the dependency
    // must survive as backend -> canvas rather than dangling or vanishing.
    let (g, ids) = fixture();
    let opts = Options {
        collapsed: collapsed_of(&ids, &["backend"]),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    let rerouted = l
        .edges
        .iter()
        .find(|e| e.from == ids["backend"] && e.to == ids["canvas"])
        .expect("api->canvas should re-route to backend->canvas");
    assert!(rerouted.points.len() >= 2);

    assert!(
        !l.edges.iter().any(|e| e.from == ids["api"] || e.to == ids["api"]),
        "an edge still references the hidden task"
    );
}

#[test]
fn an_edge_wholly_inside_a_collapsed_box_disappears() {
    // schema blocks api, both inside backend. Collapsed, that would otherwise
    // draw as a self-loop on the backend box.
    let (g, ids) = fixture();
    let opts = Options {
        collapsed: collapsed_of(&ids, &["backend"]),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    assert!(
        !l.edges.iter().any(|e| e.from == e.to),
        "collapse produced a self-loop"
    );
}

#[test]
fn edges_that_merge_on_collapse_report_how_many_they_stand_for() {
    // Give frontend a second inbound dependency from inside backend, so
    // collapsing both ends merges two edges into one drawn arrow.
    let (mut g, ids) = fixture();
    g.link(ids["schema"], ids["inbox"], EdgeKind::Blocks).unwrap();

    let opts = Options {
        collapsed: collapsed_of(&ids, &["backend", "frontend"]),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    let merged = l
        .edges
        .iter()
        .find(|e| e.from == ids["backend"] && e.to == ids["frontend"])
        .expect("backend -> frontend should exist after collapsing both");
    assert_eq!(
        merged.merged(), 2,
        "api->canvas and schema->inbox both collapse to backend->frontend"
    );
}

#[test]
fn collapsing_an_outer_box_subsumes_a_collapsed_inner_one() {
    // Both ship v1 and backend collapsed: everything anchors to ship v1, the
    // outermost, not to the inner box.
    let (g, ids) = fixture();
    let opts = Options {
        collapsed: collapsed_of(&ids, &["ship v1", "backend"]),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    assert!(l.node(ids["backend"]).is_none(), "inner box is itself hidden");
    assert!(l.node(ids["ship v1"]).is_some());

    let rerouted = l
        .edges
        .iter()
        .find(|e| e.from == ids["research"] && e.to == ids["ship v1"])
        .expect("research->backend should anchor to the outermost collapsed box");
    assert!(rerouted.points.len() >= 2);
}

#[test]
fn hit_testing_prefers_the_innermost_box() {
    // Clicking a nested child must select the child, not the container it sits in.
    let (g, ids) = fixture();
    let l = layout(&g, &Options::default());

    let schema = l.node(ids["schema"]).unwrap().rect;
    let hit = l.hit(schema.centre()).unwrap();
    assert_eq!(hit.id, ids["schema"]);
}

#[test]
fn an_orphan_is_still_placed() {
    let (g, ids) = fixture();
    let l = layout(&g, &Options::default());
    let loose = l.node(ids["loose"]).unwrap();
    assert!(loose.rect.w > 0.0 && loose.rect.h > 0.0);
    assert_eq!(loose.depth, 0);
    assert!(loose.parent.is_none());
}

#[test]
fn bounds_enclose_everything_drawn() {
    let (g, _) = fixture();
    let l = layout(&g, &Options::default());
    for n in &l.nodes {
        assert!(
            l.bounds.contains_rect(&n.rect),
            "bounds {:?} exclude node {:?}",
            l.bounds,
            n.rect
        );
    }
}

// ---- hidden (filtered out) ----------------------------------------------

fn hidden_of(ids: &HashMap<&str, TaskId>, names: &[&str]) -> HashSet<TaskId> {
    names.iter().map(|n| ids[*n]).collect()
}

#[test]
fn a_hidden_task_and_its_edges_disappear_entirely() {
    // Unlike collapsing, nothing stands in for a filtered task, so its
    // dependencies must vanish rather than re-route.
    let (g, ids) = fixture();
    let opts = Options {
        hidden: hidden_of(&ids, &["research"]),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    assert!(l.node(ids["research"]).is_none());
    assert!(
        !l.edges
            .iter()
            .any(|e| e.from == ids["research"] || e.to == ids["research"]),
        "an edge survived its endpoint being filtered out"
    );
}

#[test]
fn hiding_a_container_promotes_its_children_rather_than_taking_them_along() {
    // A finished parent must not drag unfinished work off the diagram. The
    // children reattach to the nearest surviving ancestor.
    let (g, ids) = fixture();
    let opts = Options {
        hidden: hidden_of(&ids, &["backend"]),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    assert!(l.node(ids["backend"]).is_none());

    let schema = l.node(ids["schema"]).expect("child should survive");
    assert_eq!(
        schema.parent,
        Some(ids["ship v1"]),
        "child should reattach to the nearest drawn ancestor"
    );
    assert!(l.node(ids["ship v1"]).unwrap().rect.contains_rect(&schema.rect));
}

#[test]
fn hiding_every_child_stops_the_parent_being_a_container() {
    let (g, ids) = fixture();
    let opts = Options {
        hidden: hidden_of(&ids, &["canvas", "inbox"]),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    let frontend = l.node(ids["frontend"]).unwrap();
    assert!(
        !frontend.is_cluster,
        "a box with nothing left inside it is a card, not a container"
    );
    assert!(frontend.rect.w > 0.0 && frontend.rect.h > 0.0);
}

#[test]
fn hiding_and_collapsing_compose() {
    // `schema` is filtered out while `backend` is collapsed around it. The
    // collapsed box still stands in for what remains inside.
    let (g, ids) = fixture();
    let opts = Options {
        collapsed: collapsed_of(&ids, &["backend"]),
        hidden: hidden_of(&ids, &["schema"]),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    assert!(l.node(ids["schema"]).is_none());
    assert!(l.node(ids["api"]).is_none());
    assert!(l.node(ids["backend"]).unwrap().is_collapsed);

    // api -> canvas still re-routes onto the collapsed box.
    assert!(
        l.edges
            .iter()
            .any(|e| e.from == ids["backend"] && e.to == ids["canvas"])
    );
}

// ---- flow direction ------------------------------------------------------

#[test]
fn top_to_bottom_ranks_blockers_above_what_they_block() {
    use dagdo_layout::Flow;
    let (g, ids) = fixture();
    let l = layout(
        &g,
        &Options {
            flow: Flow::TopToBottom,
            ..Default::default()
        },
    );

    let schema = l.node(ids["schema"]).unwrap().rect;
    let api = l.node(ids["api"]).unwrap().rect;
    assert!(schema.y < api.y, "schema blocks api, so it sits above");
    // Containment survives the change of axis.
    assert!(l.node(ids["backend"]).unwrap().rect.contains_rect(&schema));
}

#[test]
fn a_chain_is_more_compact_running_downward() {
    use dagdo_layout::Flow;
    // The reason the option exists: boxes are much wider than they are tall, so
    // a chain laid out across the page is far longer than the same chain laid
    // out down it.
    let mut g = TaskGraph::new();
    let mut previous: Option<TaskId> = None;
    for n in 0..8u64 {
        let task = Task::new(format!("step {n}")).with_created_at(n);
        let id = task.id;
        g.insert_task(task);
        if let Some(p) = previous {
            g.link(p, id, EdgeKind::Blocks).unwrap();
        }
        previous = Some(id);
    }

    let across = layout(&g, &Options::default()).bounds;
    let down = layout(
        &g,
        &Options {
            flow: Flow::TopToBottom,
            ..Default::default()
        },
    )
    .bounds;

    assert!(
        down.w < across.w && down.h > across.h,
        "expected the long axis to swap: across={across:?} down={down:?}"
    );
    // The metric that matters is the long extent, not area: that is what runs
    // off the edge of the window. Area actually *grows*, because rank
    // separation (80) dwarfs a box's height (44) — so downward trades a much
    // shorter diagram for a slightly baggier one.
    assert!(
        down.h < across.w,
        "the long extent should shrink: across={:.0} down={:.0}",
        across.w,
        down.h
    );
}

// ---- text-fitted boxes ---------------------------------------------------

fn sized(title: &str) -> (Vec<String>, f64, f64) {
    Options::default().measure(title, 0, None)
}

#[test]
fn a_longer_title_gets_a_wider_box() {
    let (_, short, _) = sized("ci");
    let (_, medium, _) = sized("write the release notes");
    assert!(medium > short, "short={short} medium={medium}");
}

#[test]
fn tiny_titles_do_not_produce_slivers() {
    let opts = Options::default();
    let (_, width, height) = sized("a");
    assert_eq!(width, opts.min_node_width);
    // The height minimum is a floor, not a target: one line plus padding
    // already clears it.
    assert!(height >= opts.node_min_height);
}

#[test]
fn a_long_title_wraps_instead_of_stretching_forever() {
    let opts = Options::default();
    let (lines, width, height) = sized(
        "rewrite the reconciliation layer so incremental sync stops dropping edits",
    );

    assert!(lines.len() > 1, "expected wrapping, got {lines:?}");
    assert!(width <= opts.max_node_width, "width {width} exceeded the cap");
    assert!(height > opts.node_min_height, "a wrapped box should be taller");
}

#[test]
fn every_wrapped_line_fits_inside_the_box() {
    // The whole point: if a line were wider than what was measured, the text
    // would hang out of its own box.
    let opts = Options::default();
    let title = "rewrite the reconciliation layer so incremental sync stops dropping edits";
    let (lines, width, _) = sized(title);

    let usable = width - opts.node_padding_x;
    for line in &lines {
        let measured = dagdo_layout::text_width(line, opts.font_at(0));
        assert!(
            measured <= usable + 0.01,
            "line {line:?} is {measured:.1} wide but only {usable:.1} is available"
        );
    }
}

#[test]
fn an_unbroken_run_of_characters_is_split_rather_than_overflowing() {
    let opts = Options::default();
    let (lines, width, _) = sized("https://example.com/a/very/long/path/that/never/breaks");

    assert!(width <= opts.max_node_width);
    let usable = width - opts.node_padding_x;
    for line in &lines {
        assert!(dagdo_layout::text_width(line, opts.font_at(0)) <= usable + 0.01);
    }
}

#[test]
fn text_beyond_the_line_limit_is_marked_as_truncated() {
    let opts = Options::default();
    let (lines, _, _) = sized(&"word ".repeat(80));

    assert_eq!(lines.len(), opts.max_lines, "should stop at the cap");
    assert!(
        lines.last().unwrap().ends_with('…'),
        "truncation should be visible, got {:?}",
        lines.last()
    );
}

#[test]
fn short_titles_are_never_ellipsised() {
    let (lines, _, _) = sized("fix CI");
    assert_eq!(lines, vec!["fix CI".to_string()]);
}

#[test]
fn nested_boxes_use_a_smaller_font() {
    let opts = Options::default();
    assert!(opts.font_at(1) < opts.font_at(0));
    assert!(opts.font_at(9) >= opts.min_font_size, "must not vanish");
}

#[test]
fn laid_out_nodes_carry_the_lines_they_were_measured_with() {
    let (g, ids) = fixture();
    let l = layout(&g, &Options::default());
    let schema = l.node(ids["schema"]).unwrap();

    assert_eq!(schema.lines, vec!["schema".to_string()]);
    assert!(schema.font_size > 0.0);
    // Depth 2, so smaller than a top-level box.
    assert!(schema.font_size < l.node(ids["ship v1"]).unwrap().font_size);
}

#[test]
fn boxes_in_the_diagram_differ_in_width_by_their_labels() {
    let mut g = TaskGraph::new();
    for (n, title) in ["ci", "a considerably longer task name here"]
        .into_iter()
        .enumerate()
    {
        g.insert_task(Task::new(title).with_created_at(n as u64));
    }
    let l = layout(&g, &Options::default());

    let narrow = l.nodes.iter().find(|n| n.lines[0] == "ci").unwrap();
    let wide = l.nodes.iter().find(|n| n.lines[0] != "ci").unwrap();
    assert!(
        wide.rect.w > narrow.rect.w,
        "narrow={} wide={}",
        narrow.rect.w,
        wide.rect.w
    );
}

#[test]
fn a_wrapped_child_still_fits_inside_its_parent() {
    let mut g = TaskGraph::new();
    let parent = Task::new("parent").with_created_at(1);
    let parent_id = parent.id;
    let child = Task::new("a child whose title is long enough that it has to wrap onto lines")
        .with_created_at(2);
    let child_id = child.id;
    g.insert_task(parent);
    g.insert_task(child);
    g.link(child_id, parent_id, EdgeKind::SubtaskOf).unwrap();

    let l = layout(&g, &Options::default());
    assert!(
        l.node(parent_id)
            .unwrap()
            .rect
            .contains_rect(&l.node(child_id).unwrap().rect)
    );
}

// ---- arrows know which dependencies they stand for -----------------------

#[test]
fn a_plain_arrow_names_the_one_edge_behind_it() {
    let (g, ids) = fixture();
    let l = layout(&g, &Options::default());

    let arrow = l
        .edges
        .iter()
        .find(|e| e.from == ids["schema"] && e.to == ids["api"])
        .unwrap();
    assert_eq!(arrow.merged(), 1);
    assert_eq!(arrow.sources, vec![(ids["schema"], ids["api"])]);
}

#[test]
fn a_merged_arrow_names_every_edge_behind_it() {
    // Deleting an arrow acts on these, not on the drawn endpoints — which after
    // collapsing are boxes rather than tasks.
    let (mut g, ids) = fixture();
    g.link(ids["schema"], ids["inbox"], EdgeKind::Blocks).unwrap();

    let l = layout(
        &g,
        &Options {
            collapsed: collapsed_of(&ids, &["backend", "frontend"]),
            ..Default::default()
        },
    );

    let arrow = l
        .edges
        .iter()
        .find(|e| e.from == ids["backend"] && e.to == ids["frontend"])
        .unwrap();

    assert_eq!(arrow.merged(), 2);
    let mut behind = arrow.sources.clone();
    behind.sort();
    let mut expected = vec![(ids["api"], ids["canvas"]), (ids["schema"], ids["inbox"])];
    expected.sort();
    assert_eq!(behind, expected, "the real tasks, not the collapsed boxes");
    // The drawn endpoints are the boxes, which is exactly why sources exists.
    assert!(!arrow.sources.contains(&(ids["backend"], ids["frontend"])));
}

#[test]
fn removing_what_an_arrow_stands_for_makes_the_arrow_go_away() {
    let (mut g, ids) = fixture();
    let arrow = layout(&g, &Options::default())
        .edges
        .iter()
        .find(|e| e.from == ids["schema"])
        .unwrap()
        .clone();

    for (blocker, blocked) in &arrow.sources {
        g.unlink(*blocker, *blocked, EdgeKind::Blocks).unwrap();
    }

    let after = layout(&g, &Options::default());
    assert!(!after.edges.iter().any(|e| e.from == ids["schema"]));
    g.validate().unwrap();
}

// ---- badges get room of their own ----------------------------------------

#[test]
fn a_badged_box_is_wider_than_the_same_box_without_one() {
    let opts = Options::default();
    let title = "write the release notes and changelog";
    let (_, plain, _) = opts.measure(title, 0, None);
    let (_, badged, _) = opts.measure(title, 0, Some("! +12"));

    assert!(badged > plain, "plain={plain} badged={badged}");
}

#[test]
fn text_never_reaches_the_badge() {
    // The reported bug: the label ran underneath the count because the box was
    // sized from the text alone.
    let opts = Options::default();
    let badge = "! +12";
    let title = "rewrite the reconciliation layer so incremental sync stops dropping edits";
    let (lines, width, _) = opts.measure(title, 0, Some(badge));

    let usable = width - opts.node_padding_x - opts.badge_room(Some(badge));
    for line in &lines {
        let drawn = dagdo_layout::text_width(line, opts.font_at(0));
        assert!(
            drawn <= usable + 0.01,
            "line {line:?} is {drawn:.1} wide but only {usable:.1} clears the badge"
        );
    }
}

#[test]
fn a_wide_badge_reserves_more_than_a_narrow_one() {
    let opts = Options::default();
    assert!(opts.badge_room(Some("! +128")) > opts.badge_room(Some("+1")));
    assert_eq!(opts.badge_room(None), 0.0);
    assert_eq!(opts.badge_room(Some("")), 0.0, "an empty badge is no badge");
}

#[test]
fn a_badged_box_still_respects_the_maximum_width() {
    let opts = Options::default();
    let (_, width, _) = opts.measure(&"word ".repeat(60), 0, Some("! +99"));
    assert!(width <= opts.max_node_width);
}

#[test]
fn laid_out_nodes_carry_the_badge_they_were_measured_with() {
    let (g, ids) = fixture();
    let opts = Options {
        badges: [(ids["backend"], "+2".to_string())].into_iter().collect(),
        ..Default::default()
    };
    let l = layout(&g, &opts);

    assert_eq!(l.node(ids["backend"]).unwrap().badge.as_deref(), Some("+2"));
    assert_eq!(l.node(ids["schema"]).unwrap().badge, None);
}

#[test]
fn an_empty_badge_is_treated_as_absent() {
    let (g, ids) = fixture();
    let opts = Options {
        badges: [(ids["schema"], String::new())].into_iter().collect(),
        ..Default::default()
    };
    let l = layout(&g, &opts);
    assert_eq!(l.node(ids["schema"]).unwrap().badge, None);
}
