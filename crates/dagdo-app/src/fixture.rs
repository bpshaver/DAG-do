//! Demo data for increment 2b. No storage exists yet, so the canvas is driven
//! by a hardcoded graph.
//!
//! Chosen to exercise the awkward cases rather than to look tidy: nesting two
//! deep, a dependency inside a cluster, one crossing between clusters, one
//! landing on a cluster instead of a leaf, a completed task, and an orphan.

use dagdo_model::{EdgeKind, Status, Task, TaskGraph};
use std::collections::HashMap;

pub fn build() -> TaskGraph {
    let names = [
        "ship v1",
        "backend",
        "frontend",
        "design schema",
        "build API",
        "graph canvas",
        "quick capture",
        "research dagre",
        "buy a plant",
    ];

    let mut graph = TaskGraph::new();
    let mut by_name = HashMap::new();

    for (n, title) in names.into_iter().enumerate() {
        // `created_at` is the stable layout ordering key — without it the whole
        // diagram reshuffles whenever a task is added.
        let task = Task::new(title).with_created_at(n as u64);
        let task = if title == "ship v1" { task.as_goal() } else { task };
        by_name.insert(title, task.id);
        graph.insert_task(task);
    }

    for (child, parent) in [
        ("backend", "ship v1"),
        ("frontend", "ship v1"),
        ("design schema", "backend"),
        ("build API", "backend"),
        ("graph canvas", "frontend"),
        ("quick capture", "frontend"),
    ] {
        graph
            .link(by_name[child], by_name[parent], EdgeKind::SubtaskOf)
            .expect("fixture containment is valid");
    }

    for (blocker, blocked) in [
        ("design schema", "build API"),
        ("build API", "graph canvas"),
        ("research dagre", "graph canvas"),
    ] {
        graph
            .link(by_name[blocker], by_name[blocked], EdgeKind::Blocks)
            .expect("fixture dependencies are valid");
    }

    // One task already done, so the actionable/stalled colouring has something
    // to show rather than every card looking the same.
    graph
        .modify(by_name["research dagre"], |t| t.status = Status::Done)
        .unwrap();

    graph.validate().expect("fixture satisfies every invariant");

    graph
}
