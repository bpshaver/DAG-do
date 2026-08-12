//! What can be done to a graph from outside the window.
//!
//! One [`Command`] enum, one [`apply`] function, no I/O. That shape is the whole
//! point: the CLI applies commands to a file when no window is up, and the app
//! applies the *same* commands to its live graph when one is, so the two cannot
//! drift into meaning different things by the same name. A bug fixed here is
//! fixed in both.
//!
//! Purity also makes the interesting part testable without a socket, a
//! filesystem or a renderer — every rule below is checked in this crate.
//!
//! ## What is deliberately not here
//!
//! Reading and writing `graph.json`, talking to a socket, printing anything.
//! Those belong to the callers, which differ; the meaning of "make this a
//! subtask of that" does not.

mod reference;

pub use reference::{Candidate, Ref, RefError, SHORT_ID, resolve, short};

use dagdo_model::{EdgeKind, GraphError, Status, Task, TaskGraph, TaskId};
use serde::{Deserialize, Serialize};

/// Which way a link runs, in the words a caller would use.
///
/// `EdgeKind` says `SubtaskOf` and `Blocks`; those are the model's words and
/// they take a direction that is easy to get backwards from a command line. This
/// spells the relationship out from the subject's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Relation {
    /// The subject nests inside the object.
    SubtaskOf,
    /// The subject must finish before the object can start.
    Blocks,
    /// The object must finish before the subject can start.
    BlockedBy,
}

impl Relation {
    /// The edge this relation asks for, as `(from, to, kind)` in model terms.
    fn edge(self, subject: TaskId, object: TaskId) -> (TaskId, TaskId, EdgeKind) {
        match self {
            Relation::SubtaskOf => (subject, object, EdgeKind::SubtaskOf),
            Relation::Blocks => (subject, object, EdgeKind::Blocks),
            Relation::BlockedBy => (object, subject, EdgeKind::Blocks),
        }
    }
}

/// What to filter a listing down to.
///
/// All of these compose by intersection, so `--actionable --search deploy` means
/// both rather than either.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Filter {
    /// Only work that could be started right now.
    pub actionable: bool,
    /// Only work waiting on something unfinished.
    pub blocked: bool,
    /// Exact statuses to keep. Empty means every status.
    pub status: Vec<Status>,
    /// Only the children of this task.
    pub parent: Option<Ref>,
    /// Case-insensitive substring of the title.
    pub search: Option<String>,
    /// How many rows to return. `None` means the caller's default.
    pub limit: Option<usize>,
}

/// Everything that can be asked of a graph.
///
/// Reads are commands too, so that an agent can ask the *running* window what it
/// currently holds rather than a file that may be a few seconds stale.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Command {
    Add {
        title: String,
        #[serde(default)]
        notes: String,
        #[serde(default)]
        link: Option<String>,
        /// Where it goes, and what it holds up, in one call — an agent should
        /// not have to create a task and then place it in a second round trip.
        #[serde(default)]
        parent: Option<Ref>,
        #[serde(default)]
        blocks: Vec<Ref>,
        #[serde(default)]
        blocked_by: Vec<Ref>,
        #[serde(default)]
        goal: bool,
    },
    Edit {
        task: Ref,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        notes: Option<String>,
        /// `Some(None)` clears the link; `None` leaves it alone. The two are
        /// different intents and a single `Option` cannot tell them apart.
        #[serde(default)]
        link: Option<Option<String>>,
    },
    SetStatus {
        task: Ref,
        status: Status,
    },
    Link {
        task: Ref,
        relation: Relation,
        other: Ref,
    },
    Unlink {
        task: Ref,
        relation: Relation,
        other: Ref,
    },
    Remove {
        task: Ref,
        /// Delete its subtasks too. Without this a task holding work is refused,
        /// so an agent cannot erase a branch by naming its root.
        #[serde(default)]
        recursive: bool,
    },
    List(Filter),
    View {
        task: Ref,
    },
}

impl Command {
    /// Whether carrying this out could change the graph.
    ///
    /// The caller uses it to decide whether to save, and to decide whether a
    /// no-op still needs a write. Reads never do.
    pub fn is_mutation(&self) -> bool {
        !matches!(self, Command::List(_) | Command::View { .. })
    }
}

/// One task, as a listing shows it.
///
/// Four fields, because every extra one multiplies across the whole list. The
/// long-form content lives in [`Detail`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub id: String,
    pub title: String,
    pub status: Status,
    /// `actionable`, `blocked`, `in-progress` or `done` — the state a caller
    /// would otherwise have to derive by fetching blockers and children.
    ///
    /// Owned rather than `&'static str` because these cross a socket: the app
    /// answers a command the CLI sent, and the reply has to deserialise.
    pub state: String,
}

/// Everything about one task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Detail {
    pub id: String,
    pub title: String,
    pub status: Status,
    pub state: String,
    pub notes: String,
    pub link: Option<String>,
    /// Ancestor titles, outermost first.
    pub path: Vec<String>,
    pub parent: Option<Row>,
    pub subtasks: Vec<Row>,
    pub blockers: Vec<Row>,
    pub blocking: Vec<Row>,
    /// Set when a tracker owns this task, naming it — the same fields the app
    /// refuses to let you edit.
    pub external: Option<String>,
}

/// What carrying out a command did.
///
/// Every mutating variant reports whether anything actually changed, because
/// asking for a state that already holds is not an error and must not be
/// reported as one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "kebab-case")]
pub enum Outcome {
    Added {
        id: String,
        title: String,
        /// Links made while creating it, as human-readable phrases.
        placed: Vec<String>,
    },
    Edited {
        id: String,
        title: String,
        /// Field names that actually changed. Empty means nothing did.
        changed: Vec<String>,
    },
    StatusSet {
        id: String,
        title: String,
        from: Status,
        to: Status,
        changed: bool,
    },
    Linked {
        id: String,
        title: String,
        relation: Relation,
        other: String,
        /// True when the link was already there.
        already: bool,
    },
    Unlinked {
        id: String,
        title: String,
        relation: Relation,
        other: String,
        /// True when there was no such link to begin with.
        already: bool,
    },
    Removed {
        id: String,
        title: String,
        /// Subtasks that went with it.
        also: usize,
    },
    Listed {
        rows: Vec<Row>,
        /// How many matched before any limit, so a caller knows whether it is
        /// looking at everything without asking again.
        total: usize,
    },
    Viewed(Box<Detail>),
}

impl Outcome {
    /// Whether this changed anything, as opposed to confirming what was already
    /// true. A caller that saves files uses this to skip a pointless write.
    pub fn changed_something(&self) -> bool {
        match self {
            Outcome::Added { .. } | Outcome::Removed { .. } => true,
            Outcome::Edited { changed, .. } => !changed.is_empty(),
            Outcome::StatusSet { changed, .. } => *changed,
            Outcome::Linked { already, .. } | Outcome::Unlinked { already, .. } => !already,
            Outcome::Listed { .. } | Outcome::Viewed(_) => false,
        }
    }
}

/// Why a command could not be carried out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "error", rename_all = "kebab-case")]
pub enum OpError {
    #[error("{0}")]
    Reference(#[from] RefError),

    #[error("{message}")]
    Refused { message: String },

    #[error("a task needs a title")]
    EmptyTitle,

    #[error("{0:?} is not a web link")]
    BadLink(String),

    #[error("{title:?} has {count} subtasks — pass --recursive to delete them too")]
    HasSubtasks { title: String, count: usize },

    #[error("{provider} owns this task — change it there")]
    TrackerOwned { provider: String },
}

impl From<GraphError> for OpError {
    fn from(error: GraphError) -> Self {
        OpError::Refused {
            message: error.to_string(),
        }
    }
}

/// Carry out a command.
///
/// The graph is left untouched when this returns `Err`: every refusal is
/// decided before anything is written, and the multi-step case ([`Command::Add`]
/// with links) is tried on a clone first. A half-placed task would be worse than
/// a rejected one, because nothing says which half succeeded.
pub fn apply(graph: &mut TaskGraph, command: &Command) -> Result<Outcome, OpError> {
    match command {
        Command::Add {
            title,
            notes,
            link,
            parent,
            blocks,
            blocked_by,
            goal,
        } => add(graph, title, notes, link, parent, blocks, blocked_by, *goal),

        Command::Edit {
            task,
            title,
            notes,
            link,
        } => edit(graph, task, title, notes, link),

        Command::SetStatus { task, status } => set_status(graph, task, *status),

        Command::Link {
            task,
            relation,
            other,
        } => link_tasks(graph, task, *relation, other),

        Command::Unlink {
            task,
            relation,
            other,
        } => unlink_tasks(graph, task, *relation, other),

        Command::Remove { task, recursive } => remove(graph, task, *recursive),

        Command::List(filter) => list(graph, filter),

        Command::View { task } => view(graph, task),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a field of Command::Add; bundling them into a \
              second struct would only restate the variant one layer down"
)]
fn add(
    graph: &mut TaskGraph,
    title: &str,
    notes: &str,
    link: &Option<String>,
    parent: &Option<Ref>,
    blocks: &[Ref],
    blocked_by: &[Ref],
    goal: bool,
) -> Result<Outcome, OpError> {
    let title = title.trim();
    if title.is_empty() {
        return Err(OpError::EmptyTitle);
    }
    let url = match link {
        Some(text) => Some(normalise_link(text)?),
        None => None,
    };

    // Resolve every reference before creating anything, so a typo in `--blocks`
    // does not leave a stray task behind.
    let parent_id = parent.as_ref().map(|r| resolve(graph, r)).transpose()?;
    let blocks: Vec<TaskId> = blocks
        .iter()
        .map(|r| resolve(graph, r))
        .collect::<Result<_, _>>()?;
    let blocked_by: Vec<TaskId> = blocked_by
        .iter()
        .map(|r| resolve(graph, r))
        .collect::<Result<_, _>>()?;

    let ordinal = graph.tasks().map(|t| t.created_at).max().unwrap_or(0) + 1;
    let mut task = Task::new(title).with_created_at(ordinal);
    task.notes = notes.to_string();
    task.url = url;
    if goal {
        task = task.as_goal();
    }
    let id = task.id;

    // On a clone, so a refused link leaves no half-placed task behind.
    let mut next = graph.clone();
    next.insert_task(task);
    let mut placed = Vec::new();

    if let Some(parent_id) = parent_id {
        next.link(id, parent_id, EdgeKind::SubtaskOf)?;
        placed.push(format!("subtask of {}", name_of(&next, parent_id)));
    }
    for other in blocks {
        next.link(id, other, EdgeKind::Blocks)?;
        placed.push(format!("blocks {}", name_of(&next, other)));
    }
    for other in blocked_by {
        next.link(other, id, EdgeKind::Blocks)?;
        placed.push(format!("blocked by {}", name_of(&next, other)));
    }

    *graph = next;
    Ok(Outcome::Added {
        id: short(id),
        title: title.to_string(),
        placed,
    })
}

fn edit(
    graph: &mut TaskGraph,
    task: &Ref,
    title: &Option<String>,
    notes: &Option<String>,
    link: &Option<Option<String>>,
) -> Result<Outcome, OpError> {
    let id = resolve(graph, task)?;
    let owned = graph
        .task(id)
        .and_then(|t| t.external.as_ref())
        .map(|x| x.provider.clone());

    // A tracker rewrites the title and link of its own items on every sync, so
    // an edit here would last until the next one — the same rule the canvas
    // enforces by refusing to open the field at all.
    if let Some(provider) = owned
        && (title.is_some() || link.is_some())
    {
        return Err(OpError::TrackerOwned {
            provider: provider.to_uppercase(),
        });
    }

    let new_url = match link {
        Some(Some(text)) => Some(Some(normalise_link(text)?)),
        Some(None) => Some(None),
        None => None,
    };
    if let Some(text) = title
        && text.trim().is_empty()
    {
        return Err(OpError::EmptyTitle);
    }

    let mut changed: Vec<String> = Vec::new();
    let current = graph.task(id).expect("resolved above");
    let title_changes = title.as_ref().is_some_and(|t| t.trim() != current.title);
    let notes_change = notes.as_ref().is_some_and(|n| n != &current.notes);
    let link_changes = new_url.as_ref().is_some_and(|u| u != &current.url);

    let _ = graph.modify(id, |t| {
        if title_changes && let Some(text) = title {
            t.title = text.trim().to_string();
        }
        if notes_change && let Some(text) = notes {
            t.notes = text.clone();
        }
        if link_changes && let Some(url) = &new_url {
            t.url = url.clone();
        }
    });

    if title_changes {
        changed.push("title".into());
    }
    if notes_change {
        changed.push("notes".into());
    }
    if link_changes {
        changed.push("link".into());
    }

    Ok(Outcome::Edited {
        id: short(id),
        title: name_of(graph, id),
        changed,
    })
}

fn set_status(graph: &mut TaskGraph, task: &Ref, status: Status) -> Result<Outcome, OpError> {
    let id = resolve(graph, task)?;
    let from = graph.task(id).map(|t| t.status).expect("resolved above");
    let changed = from != status;
    if changed {
        let _ = graph.modify(id, |t| t.status = status);
    }
    Ok(Outcome::StatusSet {
        id: short(id),
        title: name_of(graph, id),
        from,
        to: status,
        changed,
    })
}

fn link_tasks(
    graph: &mut TaskGraph,
    task: &Ref,
    relation: Relation,
    other: &Ref,
) -> Result<Outcome, OpError> {
    let subject = resolve(graph, task)?;
    let object = resolve(graph, other)?;
    let (from, to, kind) = relation.edge(subject, object);

    let already = graph.are_linked(from, to, kind);
    if !already {
        graph.link(from, to, kind)?;
    }
    Ok(Outcome::Linked {
        id: short(subject),
        title: name_of(graph, subject),
        relation,
        other: name_of(graph, object),
        already,
    })
}

fn unlink_tasks(
    graph: &mut TaskGraph,
    task: &Ref,
    relation: Relation,
    other: &Ref,
) -> Result<Outcome, OpError> {
    let subject = resolve(graph, task)?;
    let object = resolve(graph, other)?;
    let (from, to, kind) = relation.edge(subject, object);

    let already = !graph.are_linked(from, to, kind);
    if !already {
        graph.unlink(from, to, kind)?;
    }
    Ok(Outcome::Unlinked {
        id: short(subject),
        title: name_of(graph, subject),
        relation,
        other: name_of(graph, object),
        already,
    })
}

fn remove(graph: &mut TaskGraph, task: &Ref, recursive: bool) -> Result<Outcome, OpError> {
    let id = resolve(graph, task)?;
    let title = name_of(graph, id);
    let descendants = graph.descendants(id);

    if !descendants.is_empty() && !recursive {
        return Err(OpError::HasSubtasks {
            title,
            count: descendants.len(),
        });
    }

    for child in &descendants {
        graph.remove_task(*child);
    }
    graph.remove_task(id);
    Ok(Outcome::Removed {
        id: short(id),
        title,
        also: descendants.len(),
    })
}

fn list(graph: &TaskGraph, filter: &Filter) -> Result<Outcome, OpError> {
    let parent = filter.parent.as_ref().map(|r| resolve(graph, r)).transpose()?;
    let actionable = graph.actionable();
    let needle = filter.search.as_ref().map(|s| s.to_lowercase());

    let mut matched: Vec<&Task> = graph
        .tasks()
        .filter(|t| !filter.actionable || actionable.contains(&t.id))
        .filter(|t| !filter.blocked || graph.blocked(t.id))
        .filter(|t| filter.status.is_empty() || filter.status.contains(&t.status))
        .filter(|t| parent.is_none_or(|p| graph.parent(t.id) == Some(p)))
        .filter(|t| {
            needle
                .as_ref()
                .is_none_or(|n| t.title.to_lowercase().contains(n))
        })
        .collect();

    // Oldest first, so a list reads in the order things were added rather than
    // in whatever order the graph happens to hold them.
    matched.sort_by_key(|t| (t.created_at, t.id));
    let total = matched.len();
    if let Some(limit) = filter.limit {
        matched.truncate(limit);
    }

    Ok(Outcome::Listed {
        rows: matched.into_iter().map(|t| row(graph, t)).collect(),
        total,
    })
}

fn view(graph: &TaskGraph, task: &Ref) -> Result<Outcome, OpError> {
    let id = resolve(graph, task)?;
    let this = graph.task(id).expect("resolved above");

    let mut path: Vec<String> = graph
        .ancestors(id)
        .iter()
        .filter_map(|a| graph.task(*a).map(|t| t.title.clone()))
        .collect();
    path.reverse();

    let rows = |ids: Vec<TaskId>| -> Vec<Row> {
        let mut tasks: Vec<&Task> = ids.iter().filter_map(|i| graph.task(*i)).collect();
        tasks.sort_by_key(|t| (t.created_at, t.id));
        tasks.into_iter().map(|t| row(graph, t)).collect()
    };

    Ok(Outcome::Viewed(Box::new(Detail {
        id: short(id),
        title: this.title.clone(),
        status: this.status,
        state: state_of(graph, this).into(),
        notes: this.notes.clone(),
        link: this.url.clone(),
        path,
        parent: graph
            .parent(id)
            .and_then(|p| graph.task(p))
            .map(|t| row(graph, t)),
        subtasks: rows(graph.children(id)),
        blockers: rows(graph.blockers(id)),
        blocking: rows(graph.blocking(id)),
        external: this
            .external
            .as_ref()
            .map(|x| format!("{} #{}", x.provider.to_uppercase(), x.remote_id)),
    })))
}

fn row(graph: &TaskGraph, task: &Task) -> Row {
    Row {
        id: short(task.id),
        title: task.title.clone(),
        status: task.status,
        state: state_of(graph, task).into(),
    }
}

/// The one-word answer to "can I work on this?".
///
/// Computed here rather than left to the caller: deriving it needs the blockers,
/// the children and the inherited-blocker rule, which is three more calls for
/// anything asking over a socket.
fn state_of(graph: &TaskGraph, task: &Task) -> &'static str {
    if !task.is_open() {
        return match task.status {
            Status::Dropped => "dropped",
            _ => "done",
        };
    }
    if graph.blocked(task.id) {
        return "blocked";
    }
    if graph
        .children(task.id)
        .iter()
        .any(|c| graph.task(*c).is_some_and(|t| t.is_open()))
    {
        // A parent mid-progress is neither actionable nor blocked; the work is
        // in its children.
        return "in-progress";
    }
    "actionable"
}

fn name_of(graph: &TaskGraph, id: TaskId) -> String {
    graph.task(id).map(|t| t.title.clone()).unwrap_or_default()
}

/// The same rule the app's link field applies, for the same reason: a link that
/// the opener cannot use fails at the one moment it is meant to work.
fn normalise_link(text: &str) -> Result<String, OpError> {
    let text = text.trim();
    let candidate = match text.contains("://") {
        true => text.to_string(),
        false => format!("https://{text}"),
    };
    let lower = candidate.to_ascii_lowercase();
    let openable = (lower.starts_with("https://") || lower.starts_with("http://"))
        && !candidate.contains(['\n', '\r'])
        && candidate.len() > "https://".len();

    if openable {
        Ok(candidate)
    } else {
        Err(OpError::BadLink(text.to_string()))
    }
}
