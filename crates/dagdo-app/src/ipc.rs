//! Handing piped input to an already-running window.
//!
//! Without this, `cat tasks.md | dagdo-app` starts a *second* process with its
//! own window and its own graph, and the instance you were looking at never
//! hears about it. So on startup we try to connect to a socket first: if
//! something answers, the text goes there and this process exits; if nothing
//! does, we are the first instance and take the socket ourselves.
//!
//! Unix-only. The whole module compiles away elsewhere, and forwarding simply
//! is not offered.

#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Held between binding the socket in `main` and starting the accept loop once
/// the UI exists.
static LISTENER: OnceLock<Mutex<Option<UnixListener>>> = OnceLock::new();

/// Per-user so two accounts on one machine do not collide.
fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let user = std::env::var("USER").unwrap_or_else(|_| "default".into());
    dir.join(format!("dagdo-{user}.sock"))
}

/// Try to hand `text` to a running instance.
///
/// Returns true when it was delivered, in which case the caller should exit
/// without opening a window.
pub fn try_forward(text: &str) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket_path()) else {
        return false;
    };
    if stream.write_all(text.as_bytes()).is_err() {
        return false;
    }
    // Half-close so the reader sees EOF rather than waiting for more.
    let _ = stream.shutdown(std::net::Shutdown::Write);

    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply);
    let reply = reply.trim();
    eprintln!(
        "dagdo: sent to the running window{}",
        if reply.is_empty() {
            String::new()
        } else {
            format!(" ({reply})")
        }
    );
    true
}

/// Claim the socket, becoming the instance that receives forwarded text.
///
/// A socket file left behind by a crash cannot be connected to, so failing to
/// connect and then failing to bind means it is stale and safe to remove —
/// otherwise every future launch would be locked out by a dead file.
pub fn claim() {
    let path = socket_path();
    let listener = UnixListener::bind(&path).or_else(|_| {
        let _ = std::fs::remove_file(&path);
        UnixListener::bind(&path)
    });

    match listener {
        Ok(listener) => {
            let _ = LISTENER.set(Mutex::new(Some(listener)));
        }
        // Not fatal: the app still works, it just cannot receive pipes.
        Err(e) => eprintln!("dagdo: not accepting piped input ({e})"),
    }
}

/// Take the bound listener, if this process claimed one.
pub fn take_listener() -> Option<UnixListener> {
    LISTENER.get()?.lock().ok()?.take()
}

/// One command from `dagdo`, as it arrives.
///
/// The `dagdo` field is what tells a command apart from someone piping a task
/// list: a payload that parses as this is a command, and anything else is text
/// to import. Without a marker, a JSON file piped in would be imported as a task
/// titled `{"op":...}` — or worse, executed.
#[derive(serde::Deserialize)]
struct Request {
    #[allow(dead_code)]
    dagdo: u32,
    command: dagdo_ops::Command,
}

/// Serve forever.
///
/// `import` takes piped text, as before. `run` takes a command and returns what
/// happened — it blocks until the UI thread has actually applied it, because the
/// caller is a process waiting on a socket for an answer it will print. That is
/// the difference from `import`, which is answered "queued" because nothing on
/// the other end is waiting to hear the result.
///
/// Meant to be run on its own thread: `incoming()` blocks.
pub fn serve(
    listener: UnixListener,
    import: impl Fn(String),
    run: impl Fn(dagdo_ops::Command) -> String,
) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let mut text = String::new();
        if stream.read_to_string(&mut text).is_err() || text.trim().is_empty() {
            continue;
        }

        match serde_json::from_str::<Request>(&text) {
            Ok(request) => {
                let reply = run(request.command);
                let _ = stream.write_all(reply.as_bytes());
            }
            Err(_) => {
                // Answered before the UI has applied it, so the wording says
                // "queued" rather than claiming a result this side cannot know.
                let _ = stream.write_all(b"queued");
                import(text);
            }
        }
    }
}

/// Remove the socket file on the way out, so the next launch is not met by a
/// stale one.
pub fn release() {
    let _ = std::fs::remove_file(socket_path());
}
