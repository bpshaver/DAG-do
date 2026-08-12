//! The last agreed state, kept between syncs.
//!
//! This is what makes a superstructure possible. Without it there is no way to
//! tell an edge the tracker gave us from one you drew: both are just edges. With
//! it, a link that has disappeared upstream can be removed, while anything you
//! added — which never appears here — is left alone.
//!
//! It also removes the need for a local change log. Comparing current against
//! this gives your changes; comparing remote against it gives theirs. Same
//! three-way shape as a merge.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use dagdo_model::{EdgeKind, Status, TaskId};
use serde::{Deserialize, Serialize};

use crate::SyncError;

/// One tracker-asserted edge, in local ids.
///
/// The UI uses these to refuse edits that would diverge from the tracker: you
/// may add structure around imported work, but not rewrite what the tracker
/// itself says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Link {
    pub from: TaskId,
    pub to: TaskId,
    pub kind: EdgeKind,
}

/// What one item looked like at the end of the last sync.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BaseItem {
    /// The local task standing in for it.
    pub task: TaskId,
    pub status: Status,
    /// Tracker keys, not local ids: the tracker's own view of the structure.
    pub parent: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Base {
    pub provider: String,
    /// Keyed by the tracker's identifier.
    pub items: BTreeMap<String, BaseItem>,
}

impl Base {
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            items: BTreeMap::new(),
        }
    }

    /// Where this provider's snapshot sits, beside the graph.
    pub fn path_beside(graph: &Path, provider: &str) -> PathBuf {
        graph.with_file_name(format!("sync-{provider}.json"))
    }

    pub fn load(path: &Path, provider: &str) -> Result<Self, SyncError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            // No snapshot yet means a first sync, not a failure.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(provider));
            }
            Err(source) => {
                return Err(SyncError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        serde_json::from_str(&text).map_err(|source| SyncError::Malformed {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Written the same way as the graph: temp file, flushed, renamed — so a
    /// crash mid-write cannot leave a snapshot that half-describes reality.
    pub fn save(&self, path: &Path) -> Result<(), SyncError> {
        use std::io::Write;

        let json = serde_json::to_string_pretty(self).map_err(|e| SyncError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::other(e),
        })?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| SyncError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let temp = path.with_extension("json.tmp");
        let write = |p: &Path| -> std::io::Result<()> {
            let mut file = std::fs::File::create(p)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()
        };
        write(&temp).map_err(|source| SyncError::Io {
            path: temp.clone(),
            source,
        })?;

        std::fs::rename(&temp, path).map_err(|source| {
            let _ = std::fs::remove_file(&temp);
            SyncError::Io {
                path: path.to_path_buf(),
                source,
            }
        })
    }

    /// The local task standing in for a tracker key.
    pub fn task_for(&self, key: &str) -> Option<TaskId> {
        self.items.get(key).map(|item| item.task)
    }

    /// Every edge the tracker currently asserts, in local ids.
    ///
    /// Anything not in here is yours, and stays editable.
    pub fn locked(&self) -> HashSet<Link> {
        let mut links = HashSet::new();
        for item in self.items.values() {
            if let Some(parent) = item.parent.as_ref().and_then(|k| self.task_for(k)) {
                links.insert(Link {
                    from: item.task,
                    to: parent,
                    kind: EdgeKind::SubtaskOf,
                });
            }
            for blocker in item.blockers.iter().filter_map(|k| self.task_for(k)) {
                links.insert(Link {
                    from: blocker,
                    to: item.task,
                    kind: EdgeKind::Blocks,
                });
            }
        }
        links
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Base, TaskId, TaskId) {
        let (parent, child) = (TaskId::new(), TaskId::new());
        let mut base = Base::new("ado");
        base.items.insert(
            "1".into(),
            BaseItem {
                task: parent,
                status: Status::Open,
                parent: None,
                blockers: vec![],
            },
        );
        base.items.insert(
            "2".into(),
            BaseItem {
                task: child,
                status: Status::Open,
                parent: Some("1".into()),
                blockers: vec!["1".into()],
            },
        );
        (base, parent, child)
    }

    #[test]
    fn imported_edges_are_reported_in_local_ids() {
        let (base, parent, child) = sample();
        let locked = base.locked();

        assert!(locked.contains(&Link {
            from: child,
            to: parent,
            kind: EdgeKind::SubtaskOf
        }));
        assert!(locked.contains(&Link {
            from: parent,
            to: child,
            kind: EdgeKind::Blocks
        }));
        assert_eq!(locked.len(), 2);
    }

    #[test]
    fn a_link_to_something_outside_the_snapshot_is_not_reported() {
        // A parent outside the imported area has no local task, so there is no
        // edge to lock.
        let mut base = Base::new("ado");
        base.items.insert(
            "2".into(),
            BaseItem {
                task: TaskId::new(),
                status: Status::Open,
                parent: Some("999".into()),
                blockers: vec![],
            },
        );
        assert!(base.locked().is_empty());
    }

    #[test]
    fn an_empty_snapshot_locks_nothing() {
        assert!(Base::new("ado").locked().is_empty());
    }

    #[test]
    fn a_missing_snapshot_is_a_first_sync() {
        let dir = tempfile::tempdir().unwrap();
        let base = Base::load(&dir.path().join("sync-ado.json"), "ado").unwrap();
        assert_eq!(base.provider, "ado");
        assert!(base.items.is_empty());
    }

    #[test]
    fn a_snapshot_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync-ado.json");
        let (base, _, _) = sample();

        base.save(&path).unwrap();
        assert_eq!(Base::load(&path, "ado").unwrap(), base);

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind");
    }

    #[test]
    fn the_snapshot_sits_beside_the_graph() {
        assert_eq!(
            Base::path_beside(Path::new("/data/dagdo/graph.json"), "ado"),
            PathBuf::from("/data/dagdo/sync-ado.json")
        );
    }
}
