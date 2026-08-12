//! Turning a parsed [`Import`] into tasks and edges.

use dagdo_model::{EdgeKind, GraphError, Task, TaskGraph, TaskId};

use crate::{Import, Ref};

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ImportError {
    #[error("line {line}: {detail}")]
    BadJson { line: usize, detail: String },

    #[error("\"{child}\" cannot sit inside \"{parent}\" — that would form a loop")]
    ContainmentLoop { child: String, parent: String },

    #[error("\"{blocked}\" cannot wait on \"{blocker}\" — that would form a loop")]
    DependencyLoop { blocker: String, blocked: String },

    #[error("no tasks found")]
    Empty,
}

#[derive(Debug, Clone)]
pub struct Applied {
    /// The graph with the import in it. Nothing is committed until the caller
    /// takes this, which is what makes a failed import leave no trace.
    pub graph: TaskGraph,
    pub added: usize,
    pub links: usize,
    /// Things worth mentioning that did not justify refusing the import — an
    /// unresolved reference, mostly.
    pub warnings: Vec<String>,
}

/// Add an import to a graph.
///
/// Built against a clone and returned whole, so a structural failure leaves the
/// original untouched — a half-applied task graph is worse than none.
///
/// The split between error and warning is deliberate: a loop is refused because
/// the result would be invalid, whereas a reference to a task that does not
/// exist just means one edge is missing, and losing the other ninety-nine tasks
/// over it would be unhelpful.
pub fn apply(graph: &TaskGraph, import: &Import) -> Result<Applied, ImportError> {
    if import.tasks.is_empty() {
        return Err(ImportError::Empty);
    }

    let mut next = graph.clone();
    let mut warnings = Vec::new();
    let mut links = 0usize;

    // Continue the existing ordinals so imported tasks sort after what is
    // already there, leaving the current layout undisturbed.
    let mut ordinal = next.tasks().map(|t| t.created_at).max().unwrap_or(0);

    let ids: Vec<TaskId> = import
        .tasks
        .iter()
        .map(|imported| {
            ordinal += 1;
            let task = Task::new(imported.title.clone())
                .with_created_at(ordinal)
                .with_status(imported.status);
            let id = task.id;
            next.insert_task(task);
            id
        })
        .collect();

    // Containment first: indentation is unambiguous, so anything that fails
    // here is a genuinely malformed document.
    for (index, imported) in import.tasks.iter().enumerate() {
        let Some(parent) = imported.parent else {
            continue;
        };
        match next.link(ids[index], ids[parent], EdgeKind::SubtaskOf) {
            Ok(()) => links += 1,
            Err(GraphError::WouldCreateCycle { .. }) => {
                return Err(ImportError::ContainmentLoop {
                    child: imported.title.clone(),
                    parent: import.tasks[parent].title.clone(),
                });
            }
            Err(e) => warnings.push(format!("\"{}\": {e}", imported.title)),
        }
    }

    for (index, imported) in import.tasks.iter().enumerate() {
        for reference in &imported.after {
            let Some(blocker) = resolve(reference, import, &ids, graph) else {
                warnings.push(format!(
                    "\"{}\" waits on {}, which is not in this import or the graph",
                    imported.title,
                    describe(reference)
                ));
                continue;
            };
            match next.link(blocker, ids[index], EdgeKind::Blocks) {
                Ok(()) => links += 1,
                Err(GraphError::WouldCreateCycle { .. }) => {
                    return Err(ImportError::DependencyLoop {
                        blocker: describe(reference),
                        blocked: imported.title.clone(),
                    });
                }
                // A repeated dependency is harmless; say so and carry on.
                Err(e) => warnings.push(format!("\"{}\": {e}", imported.title)),
            }
        }
    }

    Ok(Applied {
        graph: next,
        added: ids.len(),
        links,
        warnings,
    })
}

/// Find what a reference points at.
///
/// Labels are import-local: the model has no notion of them, so they can only
/// name something in the same document. A bare title prefers the current import
/// — a document that repeats a name most likely means its own copy — and falls
/// back to what is already in the graph, which is what makes it possible to
/// paste new work that hangs off existing tasks.
fn resolve(
    reference: &Ref,
    import: &Import,
    ids: &[TaskId],
    existing: &TaskGraph,
) -> Option<TaskId> {
    match reference {
        Ref::Label(label) => import
            .tasks
            .iter()
            .position(|t| t.label.as_deref() == Some(label.as_str()))
            .map(|i| ids[i]),
        Ref::Title(title) => import
            .tasks
            .iter()
            .position(|t| t.title == *title)
            .map(|i| ids[i])
            .or_else(|| existing.tasks().find(|t| t.title == *title).map(|t| t.id)),
    }
}

fn describe(reference: &Ref) -> String {
    match reference {
        Ref::Label(l) => format!("#{l}"),
        Ref::Title(t) => format!("\"{t}\""),
    }
}
