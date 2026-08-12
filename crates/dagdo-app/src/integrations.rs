//! Assembling the configured integrations, and running a sync.
//!
//! Each provider is behind a Cargo feature, so a build can leave one out
//! entirely. A config naming an integration the binary was not built with is a
//! warning rather than an error — the file is portable, the binary decides what
//! it can act on.
//!
//! Network work happens on a background thread; the graph is only ever touched
//! on the UI thread. Fetching takes a second or two against a real tracker,
//! which is long enough to freeze a window.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use dagdo_config::Config;
use dagdo_creds::{FileStore, Origin, resolve};
use dagdo_model::{Status, TaskGraph};
use dagdo_sync::{Base, Change, Integration, Policy, RemoteItem, reconcile};



/// One configured integration, ready to run.
pub struct Ready {
    pub provider: &'static str,
    pub label: String,
    pub parent_path: String,
    inner: Box<dyn Integration + Send>,
}

impl Ready {
    pub fn fetch(&self, known: &[String]) -> Result<Vec<RemoteItem>, String> {
        self.inner.fetch(known).map_err(|e| e.to_string())
    }

    pub fn push(&self, key: &str, status: Status) -> Result<(), String> {
        self.inner.push_status(key, status).map_err(|e| e.to_string())
    }
}

/// What an integration needs before it can run.
#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    pub provider: &'static str,
    pub label: String,
    /// Key its token is filed under in the credentials file.
    pub account: String,
    /// Environment variables consulted when nothing is saved.
    pub env_vars: Vec<String>,
    /// How the token was found, if at all.
    pub credential: Option<Origin>,
    /// Set when the config mentions this integration but the binary was built
    /// without it.
    pub unavailable: bool,
}

/// The credentials file, in its fixed location.
///
/// A missing `HOME` leaves a store pointed at a relative path, which simply
/// fails to save — a headless environment with no home directory is not one
/// where a credentials pane means anything.
fn store() -> FileStore {
    FileStore::new(dagdo_creds::default_path().unwrap_or_else(|| "credentials.toml".into()))
}

/// Where credentials are kept, for the pane to show.
pub fn credentials_path() -> String {
    store().path().display().to_string()
}

/// Everything the config asks for, whether or not it can currently run.
///
/// Drives the credentials pane, which has to show integrations that are
/// configured but missing a token — that is the whole reason to open it.
pub fn slots(config: &Config) -> Vec<Slot> {
    let store = store();
    let mut slots = Vec::new();

    for azure in config.active_azure() {
        let label = format!("{}/{}", azure.organization, azure.project);

        #[cfg(feature = "azure")]
        let (account, env_vars) = (
            dagdo_ado::CREDENTIAL.to_string(),
            dagdo_ado::ENV_VARS.iter().map(|v| v.to_string()).collect::<Vec<_>>(),
        );
        #[cfg(not(feature = "azure"))]
        let (account, env_vars) = ("azure-devops".to_string(), Vec::<String>::new());

        let borrowed: Vec<&str> = env_vars.iter().map(String::as_str).collect();
        slots.push(Slot {
            provider: "ado",
            label,
            credential: resolve(&store, &account, &borrowed).map(|s| s.origin),
            account,
            env_vars,
            unavailable: !cfg!(feature = "azure"),
        });
    }

    slots
}

/// Save a token, or clear it when the text is empty.
pub fn set_credential(account: &str, secret: &str) -> Result<(), String> {
    use dagdo_creds::Store;
    let store = store();
    if secret.trim().is_empty() {
        store.delete(account).map_err(|e| e.to_string())
    } else {
        store.set(account, secret).map_err(|e| e.to_string())
    }
}

/// Build every integration that is configured, enabled, compiled in, and has a
/// token. Anything else is reported instead.
pub fn ready(config: &Config) -> (Vec<Ready>, Vec<String>) {
    let store = store();
    let mut out = Vec::new();
    let mut problems = Vec::new();

    for azure in config.active_azure() {
        let label = format!("{}/{}", azure.organization, azure.project);

        #[cfg(not(feature = "azure"))]
        {
            let _ = &store;
            problems.push(format!(
                "{label}: this build has no Azure support (rebuild with --features azure)"
            ));
        }

        #[cfg(feature = "azure")]
        match resolve(&store, dagdo_ado::CREDENTIAL, dagdo_ado::ENV_VARS) {
            Some(secret) => out.push(Ready {
                provider: "ado",
                label,
                parent_path: azure.parent.clone(),
                inner: Box::new(dagdo_ado::Ado::new(azure.clone(), &secret)),
            }),
            None => problems.push(format!("{label}: no token — press k to add one")),
        }
    }

    (out, problems)
}

/// Every edge the trackers currently assert, across all providers.
///
/// These are theirs, not yours: the app refuses edits that would diverge from
/// what a tracker says about its own work items. Structure you add around them
/// never appears here and stays fully editable.
pub fn locked_edges(config: &Config, graph_path: &Path) -> HashSet<dagdo_sync::Link> {
    let mut locked = HashSet::new();
    if config.active_azure().count() > 0 {
        let path = Base::path_beside(graph_path, "ado");
        if let Ok(base) = Base::load(&path, "ado") {
            locked.extend(base.locked());
        }
    }
    locked
}

/// The half of a sync that touches the network. Safe to run off the UI thread.
pub struct Fetched {
    pub provider: &'static str,
    pub label: String,
    pub parent_path: String,
    pub base_path: PathBuf,
    pub base: Base,
    pub items: Vec<RemoteItem>,
}

pub fn fetch_all(config: &Config, graph_path: &Path) -> (Vec<Fetched>, Vec<String>) {
    let (integrations, mut problems) = ready(config);
    let mut fetched = Vec::new();

    for integration in integrations {
        let base_path = Base::path_beside(graph_path, integration.provider);
        let base = match Base::load(&base_path, integration.provider) {
            Ok(base) => base,
            Err(e) => {
                problems.push(format!("{}: {e}", integration.label));
                continue;
            }
        };

        let known: Vec<String> = base.items.keys().cloned().collect();
        match integration.fetch(&known) {
            Ok(items) => fetched.push(Fetched {
                provider: integration.provider,
                label: integration.label.clone(),
                parent_path: integration.parent_path.clone(),
                base_path,
                base,
                items,
            }),
            Err(e) => problems.push(format!("{}: {e}", integration.label)),
        }
    }

    (fetched, problems)
}

/// What a sync is about to do, worked out without doing any of it.
///
/// Run against clones of both the graph and the snapshot, so the real merge is
/// still the one that decides — this cannot drift from it, because it *is* it.
/// The alternative, a second function that predicts what [`reconcile`] would do,
/// would be wrong the first time either changed.
///
/// Cloning the graph is how undo already works here, so it is a cost the app
/// pays routinely rather than a new one.
pub fn preview(graph: &TaskGraph, fetched: &Fetched) -> Vec<Change> {
    let mut graph = graph.clone();
    let mut base = fetched.base.clone();
    let parent = dagdo_config::ensure_path(&mut graph, &fetched.parent_path);
    reconcile(
        &mut graph,
        &mut base,
        &fetched.items,
        parent,
        &Policy::default(),
    )
    .changes
}

/// The half that touches the graph. Must run on the UI thread.
///
/// `hold` names tracker keys to leave alone — the rows X-ed out in the review
/// dialog. Empty means take everything, which is what the paths that never ask
/// pass.
///
/// Returns what to push and a line to show; the caller performs the pushes off
/// the thread again.
pub fn apply(
    graph: &mut TaskGraph,
    fetched: &mut Fetched,
    hold: &BTreeSet<String>,
) -> (Vec<(String, Status)>, String, Vec<String>) {
    let parent = dagdo_config::ensure_path(graph, &fetched.parent_path);
    let report = reconcile(
        graph,
        &mut fetched.base,
        &fetched.items,
        parent,
        &Policy {
            hold: hold.clone(),
            ..Policy::default()
        },
    );

    let line = format!("{}: {}", fetched.label, report.summary());
    (report.push, line, report.warnings)
}

/// What the write-back half of a sync actually managed to do.
///
/// Per work item rather than one flat list of strings: a refused write belongs
/// on the task it concerns, where whoever ticked it off will see it, not only in
/// a log line that scrolls past.
#[derive(Debug, Default, Clone)]
pub struct Written {
    pub provider: &'static str,
    pub label: String,
    /// Work items whose new status reached the tracker.
    pub done: Vec<String>,
    /// Work items the tracker refused, and why.
    pub failed: Vec<(String, String)>,
    /// Trouble not tied to any one item — saving the snapshot, mainly.
    pub problems: Vec<String>,
}

/// Perform the queued status writes, then record the new agreed state.
///
/// The snapshot is saved last and only if it can be: writing it before the
/// pushes would claim agreement that had not happened yet.
///
/// Note that a failed push is *not* excluded from the snapshot. The snapshot
/// records what the tracker last said, and the tracker still says the old
/// status — so the difference survives and the next sync tries again. That is
/// what makes a refusal recoverable by fixing the token rather than by
/// re-ticking every task.
pub fn finish(config: &Config, fetched: &Fetched, pushes: &[(String, Status)]) -> Written {
    let mut written = Written {
        provider: fetched.provider,
        label: fetched.label.clone(),
        ..Default::default()
    };
    let (integrations, _) = ready(config);

    if let Some(integration) = integrations.iter().find(|i| i.label == fetched.label) {
        for (key, status) in pushes {
            match integration.push(key, *status) {
                Ok(()) => written.done.push(key.clone()),
                Err(e) => written.failed.push((key.clone(), e)),
            }
        }
    }

    if let Err(e) = fetched.base.save(&fetched.base_path) {
        written.problems.push(format!("{}: {e}", fetched.label));
    }
    written
}

impl Written {
    /// A line for the log and the corner of the screen.
    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.done.is_empty() {
            parts.push(format!("{} pushed", self.done.len()));
        }
        for (key, why) in &self.failed {
            parts.push(format!("#{key} refused: {why}"));
        }
        parts.extend(self.problems.iter().cloned());
        (!parts.is_empty()).then(|| format!("{}: {}", self.label, parts.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(done: &[&str], failed: &[(&str, &str)]) -> Written {
        Written {
            provider: "ado",
            label: "Org/Project".into(),
            done: done.iter().map(|s| s.to_string()).collect(),
            failed: failed
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            problems: Vec::new(),
        }
    }

    #[test]
    fn a_quiet_sync_says_nothing() {
        // Every sync writes a line already; a second one saying "0 pushed"
        // after each is noise in a log people only read when something broke.
        assert_eq!(written(&[], &[]).summary(), None);
    }

    #[test]
    fn a_refusal_names_the_item_and_the_reason() {
        let line = written(&[], &[("467", "HTTP 401 — the token was rejected")])
            .summary()
            .unwrap();
        assert!(line.contains("#467"), "{line}");
        assert!(line.contains("401"), "{line}");
    }

    #[test]
    fn a_partial_push_reports_both_halves() {
        // The failure must not be swallowed by the successes next to it — that
        // is exactly how a refused close went unnoticed.
        let line = written(&["12", "13"], &[("467", "HTTP 401")]).summary().unwrap();
        assert!(line.contains("2 pushed"), "{line}");
        assert!(line.contains("#467 refused"), "{line}");
    }
}
