//! The half of an integration that is the same whatever it talks to.
//!
//! A provider's job is narrow: fetch [`RemoteItem`]s and push a status back.
//! Everything else — deciding what changed, what to create, which edges are the
//! tracker's and which are yours — happens here, once, and is tested without a
//! network.
//!
//! ## The contract
//!
//! DAG-do is a superstructure over its trackers, not a mirror of them:
//!
//! - **Nothing is ever created in the tracker.** Import is one-way for
//!   existence; only status is pushed back.
//! - **Structure you add is yours.** Linking two tickets the tracker thinks are
//!   unrelated is the point of the tool.
//! - **Structure the tracker asserts is its own.** Imported edges are recorded
//!   in the [`Base`] so they can be updated when the tracker changes them, and
//!   so they can be told apart from yours.
//! - **Contradicting the tracker is impossible** — reversing an imported parent
//!   or dependency is a two-node cycle, which the model already refuses.

mod base;
mod reconcile;

pub use base::{Base, BaseItem, Link};
pub use reconcile::{Change, ChangeKind, Policy, Report, reconcile};

use dagdo_model::Status;

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("{provider}: {detail}")]
    Provider { provider: String, detail: String },

    #[error("reading {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path} is not valid sync state: {source}")]
    Malformed {
        path: std::path::PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

/// Prefix an imported title so its origin is visible at a glance.
///
/// `template` may contain `{key}`, so `"ADO #{key}"` becomes `"ADO #853 …"`.
/// An empty template leaves the title alone.
///
/// Idempotent: a title already carrying the prefix is returned unchanged. That
/// matters because the tracker owns the wording and titles are rewritten on
/// every sync — without the check, each run would stack another prefix on.
pub fn prefixed(template: &str, key: &str, title: &str) -> String {
    let template = template.trim();
    if template.is_empty() {
        return title.to_string();
    }
    let marker = template.replace("{key}", key);
    if title.starts_with(&marker) {
        return title.to_string();
    }
    format!("{marker} {title}")
}

/// One item as the tracker currently sees it.
///
/// Keys are the tracker's own identifiers as strings — work item numbers, issue
/// numbers, whatever — so this type does not have to know which tracker it came
/// from.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteItem {
    pub key: String,
    pub title: String,
    pub notes: String,
    pub status: Status,
    /// Containment the tracker asserts.
    pub parent: Option<String>,
    /// Dependencies the tracker asserts: keys that must finish first.
    pub blockers: Vec<String>,
    /// Where to open this item in a browser, when the provider offers one.
    ///
    /// Refreshed on every sync like the title: it belongs to the tracker, and a
    /// project that moves organisation would otherwise leave dead links behind.
    pub url: Option<String>,
    /// The provider judges this not worth importing — a configured ignored
    /// state, say. Only applies to items not already tracked: something already
    /// in the graph keeps being updated, or closing it upstream would look
    /// exactly like deletion.
    pub skip_if_new: bool,
}

/// What a provider has to be able to do. Deliberately small — two methods —
/// so that adding a tracker is mostly mapping, not machinery.
pub trait Integration {
    /// Stable name, used for [`dagdo_model::ExternalRef::provider`] and in
    /// messages.
    fn provider(&self) -> &str;

    /// Where imported items should land, as a `/`-separated path of titles.
    fn parent_path(&self) -> &str;

    /// Everything in scope, plus anything already tracked, whatever its state.
    ///
    /// Both halves matter: the scope query finds new work, and re-fetching known
    /// items catches one that has been closed and dropped out of scope — which
    /// would otherwise be indistinguishable from deletion.
    fn fetch(&self, known: &[String]) -> Result<Vec<RemoteItem>, SyncError>;

    /// Push a status change back. The only write any integration performs.
    fn push_status(&self, key: &str, status: Status) -> Result<(), SyncError>;
}
