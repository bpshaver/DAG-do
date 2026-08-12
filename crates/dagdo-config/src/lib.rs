//! `config.toml` — which trackers to import from, and where their work lands.
//!
//! Plain text and hand-edited, so it lives under `$XDG_CONFIG_HOME` rather than
//! with the data: it is something you write, not something the app maintains.
//!
//! ```toml
//! [[azure]]
//! organization = "ClearFracture"
//! project      = "Belvedere"
//! area_path    = 'Belvedere\Compilation Agent Team'
//! parent       = "Work / Compilation Agent"
//!
//! [[github]]
//! repo   = "ClearFracture/belvedere"
//! parent = "Work / Belvedere issues"
//! ```
//!
//! Every integration names a `parent`: the task imported items become subtasks
//! of. That task is local — DAG-do never creates anything in the tracker it
//! imported from — and it is what makes the graph a superstructure over several
//! trackers rather than a flat merge of them.

mod parent;

pub use parent::{ensure_path, split_path};

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path} is not valid TOML: {source}")]
    Malformed {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

/// How a project's states map onto the three DAG-do statuses.
///
/// Process templates disagree — Agile uses New/Active/Resolved/Closed, Scrum
/// uses To Do/Doing/Done — so rather than guess at a project's vocabulary, both
/// directions are configurable. The defaults cover every stock template.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StateMap {
    pub done: Vec<String>,
    pub dropped: Vec<String>,
    /// States never worth importing in the first place.
    ///
    /// Separate from `done` on purpose. This is about whether an item is worth
    /// pulling in at all, not about what its status means — you might well want
    /// `Resolved` understood as unfinished when it is already in the graph, yet
    /// not want the backlog of resolved items arriving as new work.
    pub ignore: Vec<String>,
    /// Written when closing an item from DAG-do.
    pub close_as: String,
    /// Written when reopening one.
    pub reopen_as: String,
}

impl Default for StateMap {
    fn default() -> Self {
        Self {
            // `Resolved` is deliberately absent. In the Agile template it means
            // "fixed, awaiting verification" — counting it as finished would
            // hide work that still needs someone to look at it.
            done: ["Closed", "Done", "Completed"].map(String::from).to_vec(),
            dropped: ["Removed", "Cancelled", "Canceled", "Abandoned"]
                .map(String::from)
                .to_vec(),
            ignore: Vec::new(),
            close_as: "Closed".into(),
            reopen_as: "Active".into(),
        }
    }
}

impl StateMap {
    /// Whether an item in this state should be left alone entirely when it is
    /// not already tracked.
    pub fn is_ignored(&self, state: &str) -> bool {
        self.ignore.iter().any(|s| s.eq_ignore_ascii_case(state))
    }

    pub fn status_of(&self, state: &str) -> dagdo_model::Status {
        let listed = |set: &[String]| set.iter().any(|s| s.eq_ignore_ascii_case(state));
        if listed(&self.dropped) {
            dagdo_model::Status::Dropped
        } else if listed(&self.done) {
            dagdo_model::Status::Done
        } else {
            // Anything unrecognised counts as open: it shows up as work rather
            // than silently disappearing as finished.
            dagdo_model::Status::Open
        }
    }

    /// The state to write for a status, or `None` when nothing should be
    /// pushed — DAG-do has no business inventing a tracker's "abandoned" state.
    pub fn state_for(&self, status: dagdo_model::Status) -> Option<&str> {
        match status {
            dagdo_model::Status::Open => Some(&self.reopen_as),
            dagdo_model::Status::Done => Some(&self.close_as),
            dagdo_model::Status::Dropped => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Azure {
    pub organization: String,
    pub project: String,
    /// Area path to import. Everything under it comes in.
    pub area_path: String,
    /// Where imported items land, as a `/`-separated path of task titles.
    pub parent: String,
    /// Prepended to every imported title, with `{key}` replaced by the work
    /// item number. Set to "" for no prefix.
    pub title_prefix: String,
    pub states: StateMap,
    /// Turn the integration off without deleting its settings.
    pub enabled: bool,
}

impl Default for Azure {
    fn default() -> Self {
        Self {
            organization: String::new(),
            project: String::new(),
            area_path: String::new(),
            parent: "Azure DevOps".into(),
            title_prefix: "ADO #{key}".into(),
            states: StateMap::default(),
            enabled: true,
        }
    }
}

impl Azure {
    pub fn organization_url(&self) -> String {
        format!("https://dev.azure.com/{}", self.organization)
    }

    /// Work items to import.
    ///
    /// Deliberately not filtered by state: an item closed in ADO must still
    /// come back, or it would drop out of the results and be indistinguishable
    /// from one that was deleted — taking any local structure hanging off it
    /// with it.
    pub fn discovery_query(&self) -> String {
        format!(
            "SELECT [System.Id] FROM WorkItems \
             WHERE [System.TeamProject] = '{}' \
             AND [System.AreaPath] UNDER '{}' \
             ORDER BY [System.Id]",
            quote(&self.project),
            quote(&self.area_path)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHub {
    /// `owner/name`.
    pub repo: String,
    pub parent: String,
    /// As for Azure: `{key}` is the issue number.
    pub title_prefix: String,
    /// Only issues matching these labels, or all of them when empty.
    pub labels: Vec<String>,
    pub enabled: bool,
}

impl Default for GitHub {
    fn default() -> Self {
        Self {
            repo: String::new(),
            parent: "GitHub".into(),
            title_prefix: "GH #{key}".into(),
            labels: Vec::new(),
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Several are allowed: different projects or area paths can land under
    /// different parents.
    pub azure: Vec<Azure>,
    pub github: Vec<GitHub>,
}

impl Config {
    /// `$XDG_CONFIG_HOME/dagdo/config.toml`, or `~/.config/dagdo/config.toml`.
    ///
    /// Config, not data — this is a file you write, so it belongs where the XDG
    /// spec puts hand-edited settings rather than beside the graph.
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("dagdo").join("config.toml"))
    }

    /// Read the file. A missing one is not an error — it means no integrations,
    /// which is the correct state for someone who has not set any up.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        toml::from_str(&text).map_err(|source| ConfigError::Malformed {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn active_azure(&self) -> impl Iterator<Item = &Azure> {
        self.azure
            .iter()
            .filter(|a| a.enabled && !a.organization.is_empty() && !a.project.is_empty())
    }

    /// A starter file, written when none exists so there is something to edit
    /// rather than a blank page and a guess at the schema.
    pub const TEMPLATE: &'static str = r#"# DAG-do integrations.
#
# Every integration names a `parent`: the task its imported items become
# subtasks of. That task is local — DAG-do never creates work items in the
# tracker it imported from.
#
# `parent` is a "/"-separated path; missing levels are created.

# [[azure]]
# organization = "ClearFracture"
# project      = "Belvedere"
# area_path    = 'Belvedere\Compilation Agent Team'
# parent       = "Work / Compilation Agent"
# title_prefix = "ADO #{key}"   # "" for none
#
# States vary by process template; these are the defaults.
# [azure.states]
# done      = ["Closed", "Done", "Completed"]
# dropped   = ["Removed", "Cancelled"]
# States never imported as new work. `Resolved` is a common choice: in the
# Agile template it means "fixed, awaiting verification".
# ignore    = ["Resolved"]
# close_as  = "Closed"
# reopen_as = "Active"

# [[github]]
# repo   = "ClearFracture/belvedere"
# parent = "Work / Belvedere issues"
# labels = []
"#;
}

/// WIQL string literals are single-quoted, so an apostrophe has to be doubled.
/// Area paths and project names can contain them.
fn quote(value: &str) -> String {
    value.replace('\'', "''")
}
