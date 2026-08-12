//! Getting a command to whatever currently owns the graph.
//!
//! Two things can own it, never both:
//!
//! - **A running window.** It holds the graph in memory and autosaves, so
//!   writing `graph.json` underneath it would be overwritten by its next save —
//!   the edit would appear to work and then vanish. Commands go to it over the
//!   socket instead, and it answers with what actually happened.
//! - **The file**, when no window is up. Load, apply, save.
//!
//! Which one is decided by trying the socket, exactly as `dagdo-app` already
//! does for piped input. Nothing here asks the user to know which mode they are
//! in, because the answer changes whenever they open or close the window.

use std::path::PathBuf;

use dagdo_ops::{Command, OpError, Outcome};
use dagdo_store::Store;
use serde::{Deserialize, Serialize};

/// One command on the wire.
///
/// Versioned because the app and the CLI are installed separately and can be
/// upgraded apart: a new CLI must be able to tell an old window that it does not
/// understand, rather than have its JSON silently imported as a task titled
/// `{"dagdo":1,...}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    /// Protocol version. Present so the field itself identifies the payload.
    pub dagdo: u32,
    pub command: Command,
}

pub const PROTOCOL: u32 = 1;

/// What a window sends back.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Response {
    Ok { ok: bool, outcome: Outcome },
    Failed { ok: bool, error: OpError },
}

/// Where the command was carried out, for the caller to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Where {
    /// A window applied it, so it is already on screen.
    Window,
    /// No window was up, so the file was edited directly.
    File,
}

#[derive(Debug)]
pub enum SendError {
    /// The command itself was refused. Not a transport problem.
    Op(OpError),
    /// Everything else: no data file, a malformed graph, a broken socket.
    Trouble { message: String, help: Vec<String> },
}

impl From<OpError> for SendError {
    fn from(error: OpError) -> Self {
        SendError::Op(error)
    }
}

/// Per-user, and identical to the app's own — this is the same socket.
pub fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let user = std::env::var("USER").unwrap_or_else(|_| "default".into());
    dir.join(format!("dagdo-{user}.sock"))
}

/// Carry out a command wherever the graph currently lives.
///
/// `named` says whether the caller pointed at a specific file. When they did,
/// the window is not consulted at all: it has *its* graph open, which may not be
/// the one that was named, and applying a command to the wrong graph because a
/// window happened to be running would be silent and wrong. An explicit path
/// means that path.
pub fn send(
    store_path: &PathBuf,
    command: &Command,
    named: bool,
) -> Result<(Outcome, Where), SendError> {
    if !named && let Some(answer) = try_window(command) {
        return answer.map(|outcome| (outcome, Where::Window));
    }
    apply_to_file(store_path, command).map(|outcome| (outcome, Where::File))
}

/// Try the running window. `None` means there isn't one.
///
/// A socket that exists but does not answer is treated as absent: a crashed app
/// leaves its file behind, and refusing to fall back would make the CLI useless
/// until someone deleted it by hand.
#[cfg(unix)]
fn try_window(command: &Command) -> Option<Result<Outcome, SendError>> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(socket_path()).ok()?;
    // Long enough for a window busy with a sync, short enough that a wedged
    // process does not hang a script forever.
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));

    let request = Request {
        dagdo: PROTOCOL,
        command: command.clone(),
    };
    let payload = serde_json::to_string(&request).ok()?;
    stream.write_all(payload.as_bytes()).ok()?;
    // Half-close so the reader sees the end of the request rather than waiting.
    let _ = stream.shutdown(std::net::Shutdown::Write);

    let mut reply = String::new();
    if stream.read_to_string(&mut reply).is_err() {
        return None;
    }
    let reply = reply.trim();

    // An older window answers piped *text* with "queued" and never parses JSON.
    // That is a real possibility — the two binaries install separately — so it
    // is reported as a version mismatch rather than as a mysterious failure.
    if reply == "queued" || reply.is_empty() {
        return Some(Err(SendError::Trouble {
            message: "the running DAG-do window is older than this CLI and cannot take commands"
                .into(),
            help: vec![
                "Quit the window and run this again to edit the file directly".into(),
                "Or reinstall the app so both halves match: ./install-macos.sh".into(),
            ],
        }));
    }

    Some(match serde_json::from_str::<Response>(reply) {
        Ok(Response::Ok { outcome, .. }) => Ok(outcome),
        Ok(Response::Failed { error, .. }) => Err(SendError::Op(error)),
        Err(e) => Err(SendError::Trouble {
            message: format!("the running window sent a reply this CLI could not read: {e}"),
            help: vec!["Reinstall the app so both halves match".into()],
        }),
    })
}

#[cfg(not(unix))]
fn try_window(_command: &Command) -> Option<Result<Outcome, SendError>> {
    // The socket is Unix-only, exactly as the app's own forwarding is. Elsewhere
    // the file is always the authority.
    None
}

/// Apply to `graph.json` directly, for when no window is up.
///
/// The view state is read and written back untouched: it belongs to the window,
/// and a CLI edit must not move somebody's camera or forget which boxes they had
/// collapsed.
fn apply_to_file(path: &PathBuf, command: &Command) -> Result<Outcome, SendError> {
    let store = Store::new(path);
    let saved = store.load().map_err(|e| SendError::Trouble {
        message: format!("could not read {}: {e}", path.display()),
        help: vec!["Check --file, or open the app once to create it".into()],
    })?;

    let (mut graph, view) = match saved {
        Some(saved) => (saved.graph, saved.view),
        // A first run before the app has ever been opened. Starting from an
        // empty graph is friendlier than refusing, and is what the app itself
        // does with a missing file.
        None => Default::default(),
    };

    let outcome = dagdo_ops::apply(&mut graph, command)?;

    // Reads never write, and a mutation that changed nothing has nothing to
    // save — rewriting the file would churn its mtime and, worse, would make a
    // no-op indistinguishable from a real edit to anything watching it.
    if command.is_mutation() && outcome.changed_something() {
        store.save(&graph, &view).map_err(|e| SendError::Trouble {
            message: format!("could not save {}: {e}", path.display()),
            help: vec!["Check the file is writable and the disk is not full".into()],
        })?;
    }
    Ok(outcome)
}

/// Where the graph lives, following the same rules the app follows.
///
/// Duplicated from the app deliberately: making `dagdo-cli` depend on the whole
/// GUI crate to read two environment variables would drag a renderer into a
/// command-line tool.
pub fn default_store_path(file: Option<PathBuf>, data_dir: Option<PathBuf>) -> PathBuf {
    if let Some(file) = file {
        return file;
    }
    let dir = data_dir
        .or_else(|| std::env::var_os("DAGDO_DATA_DIR").map(PathBuf::from))
        .or_else(|| {
            std::env::var_os("XDG_DATA_HOME").map(|base| PathBuf::from(base).join("dagdo"))
        })
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default();
            home.join(".local/share/dagdo")
        });
    dir.join("graph.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_file_wins_over_everything() {
        let path = default_store_path(Some("/tmp/x/graph.json".into()), Some("/ignored".into()));
        assert_eq!(path, PathBuf::from("/tmp/x/graph.json"));
    }

    #[test]
    fn a_data_dir_gets_the_standard_filename() {
        let path = default_store_path(None, Some("/tmp/scratch".into()));
        assert_eq!(path, PathBuf::from("/tmp/scratch/graph.json"));
    }

    #[test]
    fn the_socket_is_per_user_so_two_accounts_do_not_collide() {
        let path = socket_path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("dagdo-"), "{name}");
        assert!(name.ends_with(".sock"), "{name}");
    }

    #[test]
    fn a_request_is_recognisable_as_one_rather_than_as_task_text() {
        // The app decides between "a command" and "someone piped a task list"
        // by parsing this, so the marker field has to be present and named.
        let request = Request {
            dagdo: PROTOCOL,
            command: Command::View {
                task: dagdo_ops::Ref::new("x"),
            },
        };
        let text = serde_json::to_string(&request).unwrap();
        assert!(text.contains("\"dagdo\":1"), "{text}");
        assert!(serde_json::from_str::<Request>(&text).is_ok());
    }

    #[test]
    fn a_response_round_trips_in_both_shapes() {
        let ok = Response::Ok {
            ok: true,
            outcome: Outcome::Removed {
                id: "a1b2c3d4".into(),
                title: "gone".into(),
                also: 0,
            },
        };
        let text = serde_json::to_string(&ok).unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&text).unwrap(),
            Response::Ok { .. }
        ));

        let failed = Response::Failed {
            ok: false,
            error: OpError::EmptyTitle,
        };
        let text = serde_json::to_string(&failed).unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&text).unwrap(),
            Response::Failed { .. }
        ));
    }
}
