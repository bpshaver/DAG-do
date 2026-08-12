//! Increment 2a — retire the layout risk before any UI depends on it.
//!
//! `dagre` v0.1.1 is young and thinly documented, and compound (cluster)
//! support is exactly the corner the nesting design leans on. So before writing
//! a single SVG element, feed a deliberately awkward nested fixture through it
//! and check the output is actually usable.
//!
//! The mapping under test is the crux of the whole rendering model:
//!
//! - `SubtaskOf` becomes `set_parent` — **containment, not an edge**. Nothing
//!   is drawn between a child and its parent; the box does the talking.
//! - `Blocks` becomes `set_edge` — the only thing that becomes an arrow.
//!
//! Run with: `cargo run -p dagdo-model --example layout_spike`
//!
//! Exits non-zero if any check fails, so it doubles as a smoke test.

use std::collections::HashMap;

use dagdo_model::{EdgeKind, Task, TaskGraph, TaskId};
use dagre::graph::{Graph, GraphOptions};
use dagre::{EdgeLabel, LayoutOptions, NodeLabel, RankDir, layout};

const NODE_W: f64 = 160.0;
const NODE_H: f64 = 44.0;
/// Breathing room inside a cluster box, so nested children do not touch the
/// parent's border.
const CLUSTER_PADDING: f64 = 24.0;

/// A rectangle in dagre's coordinate space, which reports node *centres*.
#[derive(Debug, Clone, Copy)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn left(&self) -> f64 {
        self.x - self.w / 2.0
    }
    fn right(&self) -> f64 {
        self.x + self.w / 2.0
    }
    fn top(&self) -> f64 {
        self.y - self.h / 2.0
    }
    fn bottom(&self) -> f64 {
        self.y + self.h / 2.0
    }

    /// Whether `self` fully encloses `inner`, allowing a little slack for
    /// floating point.
    fn contains(&self, inner: &Rect) -> bool {
        const EPS: f64 = 0.01;
        self.left() - EPS <= inner.left()
            && self.right() + EPS >= inner.right()
            && self.top() - EPS <= inner.top()
            && self.bottom() + EPS >= inner.bottom()
    }

    fn overlaps(&self, other: &Rect) -> bool {
        self.left() < other.right()
            && other.left() < self.right()
            && self.top() < other.bottom()
            && other.top() < self.bottom()
    }
}

/// The fixture, chosen to be awkward on purpose:
///
/// ```text
///   ship v1                        (goal; cluster containing two clusters)
///   ├── backend                    (cluster)
///   │   ├── schema
///   │   └── api                    schema blocks api      (within a cluster)
///   └── frontend                   (cluster)
///       ├── canvas
///       └── inbox                  api blocks canvas      (crosses clusters)
///
///   research blocks backend        (edge incident on a cluster node)
///   loose                          (orphan, no edges, no parent)
/// ```
///
/// That covers nesting two deep, an intra-cluster edge, a cross-cluster edge,
/// an edge landing on a cluster rather than a leaf, and a disconnected node.
fn fixture() -> (TaskGraph, HashMap<&'static str, TaskId>) {
    let mut g = TaskGraph::new();
    let mut ids = HashMap::new();

    for (n, title) in [
        "ship v1", "backend", "frontend", "schema", "api", "canvas", "inbox", "research", "loose",
    ]
    .into_iter()
    .enumerate()
    {
        // Ids stay random, as they will in the real app. Stability comes from
        // `created_at` instead: `tasks()` orders by it, that order becomes
        // dagre's node insertion order, and dagre breaks ties by insertion
        // order. Before this field existed, ordering fell back to the random v4
        // bytes of the id and the entire diagram reshuffled between runs.
        let task = Task::new(title).with_created_at(n as u64);
        let task = if title == "ship v1" { task.as_goal() } else { task };
        ids.insert(title, task.id);
        g.insert_task(task);
    }

    let id = |k: &str| ids[k];

    for (child, parent) in [
        ("backend", "ship v1"),
        ("frontend", "ship v1"),
        ("schema", "backend"),
        ("api", "backend"),
        ("canvas", "frontend"),
        ("inbox", "frontend"),
    ] {
        g.link(id(child), id(parent), EdgeKind::SubtaskOf)
            .expect("fixture containment should be valid");
    }

    for (blocker, blocked) in [
        ("schema", "api"),
        ("api", "canvas"),
        ("research", "backend"),
    ] {
        g.link(id(blocker), id(blocked), EdgeKind::Blocks)
            .expect("fixture dependencies should be valid");
    }

    g.validate().expect("fixture must satisfy every invariant");
    (g, ids)
}

/// Translate a `TaskGraph` into a dagre compound graph.
///
/// This function is the actual deliverable of the spike — if the checks below
/// pass, this is the shape the UI layer will use.
fn to_dagre(tg: &TaskGraph) -> Graph<NodeLabel, EdgeLabel> {
    let mut dg: Graph<NodeLabel, EdgeLabel> = Graph::with_options(GraphOptions {
        directed: true,
        multigraph: true,
        compound: true,
    });

    for task in tg.tasks() {
        let is_cluster = !tg.children(task.id).is_empty();
        let label = NodeLabel {
            // A cluster's own size is computed by dagre from its contents, so
            // seeding width/height would only fight it.
            width: if is_cluster { 0.0 } else { NODE_W },
            height: if is_cluster { 0.0 } else { NODE_H },
            padding: if is_cluster { CLUSTER_PADDING } else { 0.0 },
            label: Some(task.title.clone()),
            ..NodeLabel::default()
        };
        dg.set_node(key(task.id), Some(label));
    }

    // Containment: set_parent, never an edge.
    for task in tg.tasks() {
        if let Some(parent) = tg.parent(task.id) {
            dg.set_parent(&key(task.id), Some(&key(parent)));
        }
    }

    // Dependencies: the only edges that exist as far as dagre is concerned.
    for (from, to, kind) in tg.edges() {
        if kind == EdgeKind::Blocks {
            dg.set_edge(key(from), key(to), Some(EdgeLabel::default()), None);
        }
    }

    dg
}

fn key(id: TaskId) -> String {
    id.as_uuid().to_string()
}

fn main() {
    let (tg, ids) = fixture();
    let mut dg = to_dagre(&tg);

    layout(
        &mut dg,
        Some(LayoutOptions {
            // Dependencies read left-to-right: blockers sit left of what they block.
            rankdir: RankDir::LR,
            nodesep: 40.0,
            ranksep: 80.0,
            marginx: 16.0,
            marginy: 16.0,
            ..Default::default()
        }),
    );

    let rects: HashMap<&str, Rect> = ids
        .iter()
        .map(|(title, id)| {
            let n = dg
                .node(&key(*id))
                .unwrap_or_else(|| panic!("{title} missing from laid-out graph"));
            let rect = Rect {
                x: n.x.unwrap_or(f64::NAN),
                y: n.y.unwrap_or(f64::NAN),
                w: n.width,
                h: n.height,
            };
            (*title, rect)
        })
        .collect();

    println!("--- laid out ---");
    let mut names: Vec<&&str> = rects.keys().collect();
    names.sort();
    for name in names {
        let r = &rects[*name];
        println!(
            "{:<10} centre=({:>7.1},{:>7.1})  size={:>6.1}x{:<6.1} bounds=[{:.1}..{:.1}, {:.1}..{:.1}]",
            name,
            r.x,
            r.y,
            r.w,
            r.h,
            r.left(),
            r.right(),
            r.top(),
            r.bottom()
        );
    }

    let mut failures: Vec<String> = Vec::new();

    // Check 1: no NaN. A cluster left unpositioned is the most likely failure
    // mode for immature compound support, and it would poison the SVG silently.
    for (name, r) in &rects {
        if [r.x, r.y, r.w, r.h].iter().any(|v| v.is_nan() || *v == 0.0) {
            failures.push(format!("{name} has degenerate geometry: {r:?}"));
        }
    }

    // Check 2: every child sits inside its parent's box, at both nesting depths.
    for (child, parent) in [
        ("schema", "backend"),
        ("api", "backend"),
        ("canvas", "frontend"),
        ("inbox", "frontend"),
        ("backend", "ship v1"),
        ("frontend", "ship v1"),
    ] {
        if !rects[parent].contains(&rects[child]) {
            failures.push(format!(
                "{child} escapes {parent}: child={:?} parent={:?}",
                rects[child], rects[parent]
            ));
        }
    }

    // Check 3: sibling clusters must not overlap, or nesting is unreadable.
    if rects["backend"].overlaps(&rects["frontend"]) {
        failures.push("sibling clusters backend/frontend overlap".into());
    }

    // Check 4: the intra-cluster dependency ordered correctly (schema before api
    // under rankdir=LR means a smaller x).
    if rects["schema"].x >= rects["api"].x {
        failures.push("schema should be left of api (schema blocks api)".into());
    }

    // Check 5: the orphan was placed rather than dropped.
    if !rects.contains_key("loose") {
        failures.push("orphan node vanished".into());
    }

    // Observations that are not failures but shape the UI design. Reported
    // rather than asserted, so a green run cannot quietly bury them.
    let mut notes: Vec<String> = Vec::new();

    // Edges landing on a cluster rather than a leaf. dagre.js has never ranked
    // these well and this port faithfully reproduces that: `research` blocks
    // `backend`, yet under rankdir=LR it is not placed left of the backend box —
    // it lands horizontally *inside* backend's span, saved from overlapping only
    // by being on a different row. Consequence for the UI: prefer attaching
    // Blocks edges to leaves, and treat cluster-incident edges as a case where
    // the arrow may enter through the side of the box rather than its edge.
    if rects["research"].right() > rects["backend"].left() {
        notes.push(format!(
            "cluster-incident edge ranks imperfectly: research (x {:.0}..{:.0}) blocks \
             backend (x {:.0}..{:.0}) but is not left of it",
            rects["research"].left(),
            rects["research"].right(),
            rects["backend"].left(),
            rects["backend"].right(),
        ));
    }

    println!("\n--- verdict ---");
    if failures.is_empty() {
        println!("PASS: dagre compound layout is usable. Keep clusters; skip the fallback.");
        for n in &notes {
            println!("  note: {n}");
        }
    } else {
        println!("FAIL ({} problems) -> adopt recursive box-packing:", failures.len());
        for f in &failures {
            println!("  - {f}");
        }
        std::process::exit(1);
    }
}
