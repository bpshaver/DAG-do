//! What the canvas opens with, and where it saves.
//!
//! Resolved in `main` before the window exists, so it is parked in a process
//! global for the component to collect at first render. That is the honest
//! shape: it really is process-wide startup state, decided once.

use std::sync::Mutex;

use dagdo_model::TaskGraph;
use dagdo_store::{Saved, Store, ViewState};

use crate::cli::Options;
use crate::fixture;

static START: Mutex<Option<Startup>> = Mutex::new(None);

/// Everything the canvas needs to open.
#[derive(Debug, Clone, Default)]
pub struct Startup {
    pub graph: TaskGraph,
    pub view: ViewState,
    /// `None` under `--no-save`, which is the only way to run without a file.
    pub store: Option<Store>,
    /// Integrations, so the canvas can sync without re-reading the file.
    pub config: dagdo_config::Config,
    pub config_path: std::path::PathBuf,
    /// Needed to find each provider's snapshot, which sits beside the graph.
    pub graph_path: std::path::PathBuf,
    /// Edges the trackers assert, so the canvas can refuse to edit them.
    pub locked: std::collections::HashSet<dagdo_sync::Link>,
    /// Where `!` writes. Resolved even under `--no-save`: submitting feedback
    /// is a deliberate act, not the background autosave that flag turns off.
    pub feedback_path: Option<std::path::PathBuf>,
    /// Shown once on the canvas — how many tasks a pipe brought in, or why the
    /// saved data could not be read.
    pub note: String,
}

/// Work out the opening state from the options and anything piped in.
///
/// Order matters: existing data is the base, and a pipe adds to it. Replacing
/// your graph because you piped a file at it would be a bad surprise.
pub fn resolve(options: &Options, piped: Option<&str>) -> Startup {
    let mut startup = Startup::default();
    let mut notes: Vec<String> = Vec::new();

    if let Some(path) = options
        .config
        .clone()
        .or_else(dagdo_config::Config::default_path)
    {
        match dagdo_config::Config::load(&path) {
            Ok(config) => startup.config = config,
            Err(e) => {
                eprintln!("dagdo: {e}");
                notes.push(format!("config ignored: {e}"));
            }
        }
        startup.config_path = path;
    }

    match dagdo_store::Location::resolve(options.file.clone(), options.data_dir.clone()) {
        Some(location) => {
            let path = location.file_path();
            startup.graph_path = path.clone();
            startup.feedback_path = Some(crate::feedback::path_beside(&path));
            if !options.no_save {
                startup.store = Some(Store::new(path));
            }
        }
        None => notes.push("no HOME or XDG_DATA_HOME — running without saving".into()),
    }

    match startup.store.as_ref().map(|s| s.load()) {
        Some(Ok(Some(Saved { graph, view }))) => {
            startup.graph = graph;
            startup.view = view;
        }
        Some(Ok(None)) | None => {
            // Nothing saved yet. The demo is opt-in: filling a fresh data file
            // with sample tasks would be presumptuous.
            if options.demo {
                startup.graph = fixture::build();
            }
        }
        Some(Err(e)) => {
            // Never quietly start empty on a read failure — a blank canvas
            // looks exactly like having lost everything. Refuse to save over it
            // too, so the file survives for inspection.
            eprintln!("dagdo: {e}");
            notes.push(format!("could not read your data, so nothing will be saved: {e}"));
            startup.store = None;
        }
    }

    if let Some(text) = piped {
        match dagdo_import::parse(text)
            .and_then(|parsed| dagdo_import::apply(&startup.graph, &parsed))
        {
            Ok(applied) => {
                startup.graph = applied.graph;
                for warning in &applied.warnings {
                    eprintln!("dagdo: {warning}");
                }
                let plural = |n: usize| if n == 1 { "" } else { "s" };
                let note = format!(
                    "imported {} task{}, {} link{}",
                    applied.added,
                    plural(applied.added),
                    applied.links,
                    plural(applied.links)
                );
                eprintln!("dagdo: {note}");
                notes.push(note);
            }
            Err(e) => {
                eprintln!("dagdo: could not import from stdin: {e}");
                notes.push(format!("piped input rejected: {e}"));
            }
        }
    }

    startup.locked = crate::integrations::locked_edges(&startup.config, &startup.graph_path);
    startup.note = notes.join(" · ");
    startup
}

/// Read stdin, unless it is a terminal — where reading would block forever
/// waiting for input that is never coming.
pub fn read_stdin() -> Option<String> {
    use std::io::{IsTerminal, Read};

    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return None;
    }
    let mut text = String::new();
    stdin.read_to_string(&mut text).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

pub fn install(startup: Startup) {
    if let Ok(mut slot) = START.lock() {
        *slot = Some(startup);
    }
}

pub fn take() -> Startup {
    START
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
        .unwrap_or_default()
}
