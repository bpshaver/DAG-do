//! Resolving an integration's `parent` path to a real task.
//!
//! Every integration lands its imported work under one task. That task is
//! addressed by a `/`-separated path of titles rather than an id, because a
//! hand-edited config file cannot reasonably contain UUIDs.
//!
//! Missing levels are created. They are ordinary local tasks — nothing about
//! them is pushed to the tracker they hold work from.

use dagdo_model::{EdgeKind, Task, TaskGraph, TaskId};

/// Split a configured path into its levels, discarding empties so `"a //b/"`
/// and `"a / b"` mean the same thing.
pub fn split_path(path: &str) -> Vec<&str> {
    path.split('/')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect()
}

/// Find, or create, the task a path names. Returns `None` for an empty path,
/// which means "leave imported items at the top level".
///
/// Matching is by exact title among the children of the level above, so two
/// integrations pointing at `Work / X` and `Work / Y` share one `Work`.
pub fn ensure_path(graph: &mut TaskGraph, path: &str) -> Option<TaskId> {
    let levels = split_path(path);
    if levels.is_empty() {
        return None;
    }

    let mut parent: Option<TaskId> = None;
    for title in levels {
        parent = Some(match child_named(graph, parent, title) {
            Some(existing) => existing,
            None => create_under(graph, parent, title),
        });
    }
    parent
}

/// A task with this exact title directly inside `parent` — or at the top level
/// when `parent` is `None`.
fn child_named(graph: &TaskGraph, parent: Option<TaskId>, title: &str) -> Option<TaskId> {
    match parent {
        Some(parent) => graph
            .children(parent)
            .into_iter()
            .find(|id| graph.task(*id).is_some_and(|t| t.title == title)),
        None => graph
            .tasks()
            .find(|t| t.title == title && graph.parent(t.id).is_none())
            .map(|t| t.id),
    }
}

fn create_under(graph: &mut TaskGraph, parent: Option<TaskId>, title: &str) -> TaskId {
    let ordinal = graph.tasks().map(|t| t.created_at).max().unwrap_or(0) + 1;
    // Marked as a goal so it does not clutter the "rootless" count: a container
    // for an integration is meant to sit at the top of a tree.
    let task = Task::new(title).with_created_at(ordinal).as_goal();
    let id = task.id;
    graph.insert_task(task);

    if let Some(parent) = parent {
        // Freshly created, so this cannot close a cycle.
        let _ = graph.link(id, parent, EdgeKind::SubtaskOf);
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_splits_on_slashes_and_ignores_padding() {
        assert_eq!(split_path("Work / Compilation Agent"), ["Work", "Compilation Agent"]);
        assert_eq!(split_path("  a //b/ "), ["a", "b"]);
        assert!(split_path("").is_empty());
        assert!(split_path("  /  ").is_empty());
    }

    #[test]
    fn missing_levels_are_created_as_a_chain() {
        let mut graph = TaskGraph::new();
        let leaf = ensure_path(&mut graph, "Work / Compilation Agent").unwrap();

        assert_eq!(graph.task(leaf).unwrap().title, "Compilation Agent");
        let parent = graph.parent(leaf).unwrap();
        assert_eq!(graph.task(parent).unwrap().title, "Work");
        assert_eq!(graph.parent(parent), None, "the top level is the top");
        graph.validate().unwrap();
    }

    #[test]
    fn calling_twice_does_not_duplicate_anything() {
        let mut graph = TaskGraph::new();
        let first = ensure_path(&mut graph, "Work / Compilation Agent").unwrap();
        let again = ensure_path(&mut graph, "Work / Compilation Agent").unwrap();

        assert_eq!(first, again);
        assert_eq!(graph.len(), 2, "one Work, one Compilation Agent");
    }

    #[test]
    fn integrations_sharing_a_prefix_share_the_container() {
        let mut graph = TaskGraph::new();
        let ado = ensure_path(&mut graph, "Work / Azure").unwrap();
        let gh = ensure_path(&mut graph, "Work / GitHub").unwrap();

        assert_eq!(graph.parent(ado), graph.parent(gh));
        assert_eq!(graph.len(), 3, "one shared Work plus two children");
    }

    #[test]
    fn an_existing_task_is_adopted_rather_than_shadowed() {
        // Someone may already have a "Work" task; the integration should hang
        // its imports off that, not make a second one beside it.
        let mut graph = TaskGraph::new();
        let mine = Task::new("Work").with_created_at(1);
        let mine_id = mine.id;
        graph.insert_task(mine);

        let leaf = ensure_path(&mut graph, "Work / Azure").unwrap();
        assert_eq!(graph.parent(leaf), Some(mine_id));
        assert_eq!(graph.len(), 2);
    }

    #[test]
    fn a_matching_title_nested_elsewhere_is_not_mistaken_for_the_container() {
        // Titles are only unique within a level, so the search has to be
        // scoped to the children of the level above.
        let mut graph = TaskGraph::new();
        let decoy_parent = Task::new("Personal").with_created_at(1);
        let decoy_parent_id = decoy_parent.id;
        let decoy = Task::new("Azure").with_created_at(2);
        let decoy_id = decoy.id;
        graph.insert_task(decoy_parent);
        graph.insert_task(decoy);
        graph.link(decoy_id, decoy_parent_id, EdgeKind::SubtaskOf).unwrap();

        let leaf = ensure_path(&mut graph, "Work / Azure").unwrap();

        assert_ne!(leaf, decoy_id, "the one inside Personal is a different task");
        assert_eq!(graph.task(graph.parent(leaf).unwrap()).unwrap().title, "Work");
    }

    #[test]
    fn an_empty_path_means_the_top_level() {
        let mut graph = TaskGraph::new();
        assert_eq!(ensure_path(&mut graph, ""), None);
        assert_eq!(graph.len(), 0, "and creates nothing");
    }

    #[test]
    fn containers_do_not_count_as_rootless() {
        // They are meant to sit at the top of a tree, so flagging them as
        // unfiled would be noise.
        let mut graph = TaskGraph::new();
        ensure_path(&mut graph, "Work / Azure");
        assert!(graph.rootless().is_empty());
    }
}
