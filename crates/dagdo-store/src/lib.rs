//! Persistence: one versioned JSON document per graph.
//!
//! Not the JSONL import format, which is deliberately lossy — it carries no
//! [`TaskId`], so a round trip through it would mint fresh ids every load,
//! breaking `ExternalRef` and any notion of a task's identity across sessions.
//! This document keeps everything.
//!
//! Writes are atomic: a temp file in the same directory, flushed, then renamed
//! over the target. A crash mid-save leaves the previous version intact rather
//! than a half-written file where your tasks used to be.
//!
//! SQLite is the eventual home — the incremental change log that bidirectional
//! sync needs is genuinely awkward in a flat file. It is not here yet because
//! nothing reads a change log until that sync exists, and a schema with no
//! reader is a schema to migrate for no reason.

mod paths;

pub use paths::{Location, default_data_dir};

use std::path::{Path, PathBuf};

use dagdo_model::{EdgeKind, Task, TaskGraph, TaskId};
use serde::{Deserialize, Serialize};

/// Bumped when the on-disk shape changes incompatibly. Read back so a future
/// version can migrate rather than guess.
const FORMAT_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("writing {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path} is not valid DAG-do data: {source}")]
    Malformed {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("{path} was written by a newer version of DAG-do (format {found}, this build reads {supported})")]
    TooNew {
        path: PathBuf,
        found: u32,
        supported: u32,
    },

    #[error("{path} contains an invalid graph: {detail}")]
    Invalid { path: PathBuf, detail: String },
}

/// How the canvas was left. Not part of the task data, but losing it on every
/// restart would be irritating.
///
/// Enum-valued fields are stored as strings so this crate need not depend on
/// the UI's types, and so an unknown value from a future version degrades to a
/// default instead of failing the whole load.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewState {
    pub collapsed: Vec<TaskId>,
    /// Manual nudges, as (task, dx, dy).
    pub offsets: Vec<(TaskId, f64, f64)>,
    pub flow: Option<String>,
    pub gesture: Option<String>,
    pub show_completed: Option<bool>,
    pub only_actionable: Option<bool>,
    /// Path of tasks focused into, outermost first. Empty means the whole graph.
    pub focus: Vec<TaskId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EdgeRecord {
    from: TaskId,
    to: TaskId,
    kind: EdgeKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Document {
    version: u32,
    tasks: Vec<Task>,
    edges: Vec<EdgeRecord>,
    #[serde(default)]
    view: ViewState,
}

/// A graph plus how it was being looked at.
#[derive(Debug, Clone, Default)]
pub struct Saved {
    pub graph: TaskGraph,
    pub view: ViewState,
}

/// A file on disk holding one graph.
#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Read the graph back.
    ///
    /// `Ok(None)` means the file simply is not there yet — a first run, not a
    /// failure. Anything else is a real problem and is reported rather than
    /// swallowed, because silently starting empty would look exactly like
    /// losing all your data.
    pub fn load(&self) -> Result<Option<Saved>, StoreError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(StoreError::Read {
                    path: self.path.clone(),
                    source,
                });
            }
        };

        let document: Document =
            serde_json::from_str(&text).map_err(|source| StoreError::Malformed {
                path: self.path.clone(),
                source,
            })?;

        if document.version > FORMAT_VERSION {
            return Err(StoreError::TooNew {
                path: self.path.clone(),
                found: document.version,
                supported: FORMAT_VERSION,
            });
        }

        let mut graph = TaskGraph::new();
        for task in document.tasks {
            graph.insert_task(task);
        }
        for edge in document.edges {
            graph
                .link(edge.from, edge.to, edge.kind)
                .map_err(|e| StoreError::Invalid {
                    path: self.path.clone(),
                    detail: e.to_string(),
                })?;
        }
        // The edges were checked one at a time on the way in; this catches a
        // file that is wrong in some way `link` would not notice.
        graph.validate().map_err(|e| StoreError::Invalid {
            path: self.path.clone(),
            detail: e.to_string(),
        })?;

        Ok(Some(Saved {
            graph,
            view: document.view,
        }))
    }

    /// Write the graph out atomically.
    ///
    /// Temp file in the same directory — a rename is only atomic within one
    /// filesystem — then flush, then rename over the target.
    pub fn save(&self, graph: &TaskGraph, view: &ViewState) -> Result<(), StoreError> {
        use std::io::Write;

        let document = Document {
            version: FORMAT_VERSION,
            tasks: graph.tasks().cloned().collect(),
            edges: graph
                .edges()
                .into_iter()
                .map(|(from, to, kind)| EdgeRecord { from, to, kind })
                .collect(),
            view: view.clone(),
        };

        let json = serde_json::to_string_pretty(&document).map_err(|e| StoreError::Write {
            path: self.path.clone(),
            source: std::io::Error::other(e),
        })?;

        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| StoreError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let temp = self.path.with_extension("json.tmp");
        let write = |path: &Path| -> std::io::Result<()> {
            let mut file = std::fs::File::create(path)?;
            file.write_all(json.as_bytes())?;
            // Without this the rename can land before the contents do, which is
            // how a crash turns a save into an empty file.
            file.sync_all()
        };

        write(&temp).map_err(|source| StoreError::Write {
            path: temp.clone(),
            source,
        })?;

        std::fs::rename(&temp, &self.path).map_err(|source| {
            let _ = std::fs::remove_file(&temp);
            StoreError::Write {
                path: self.path.clone(),
                source,
            }
        })
    }
}
