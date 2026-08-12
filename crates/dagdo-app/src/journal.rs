//! A log file per session, beside the graph.
//!
//! An app launched from the Dock has no terminal, so `eprintln!` goes nowhere —
//! which is precisely when a sync problem needs explaining. Diagnostics go to a
//! file as well, and to stderr too when there happens to be one.
//!
//! One file per run rather than one growing file: "the log from the session I
//! just closed" is the question people actually have, and answering it from an
//! interleaved append-only log means hunting for a timestamp boundary.
//!
//! Deliberately small — no levels, no rotation within a run. Old sessions are
//! pruned so the directory cannot grow without bound.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Sessions kept before the oldest are removed.
const KEEP_SESSIONS: usize = 20;

static SESSION: OnceLock<PathBuf> = OnceLock::new();

pub fn directory(graph: &Path) -> PathBuf {
    graph
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("logs")
}

/// This run's file, created on first use.
///
/// Named for the start time, so the directory sorts chronologically and the
/// newest file is the one you want.
pub fn session_file(graph: &Path) -> &'static Path {
    SESSION.get_or_init(|| {
        let dir = directory(graph);
        let _ = std::fs::create_dir_all(&dir);
        prune(&dir);
        // Colons are legal on macOS but confuse plenty of tools, so the
        // timestamp is filename-safe rather than strictly ISO.
        let stamp = crate::feedback::now_iso8601().replace(':', "-");
        dir.join(format!("session-{stamp}.log"))
    })
}

/// Record a line. Never fails loudly — a log that panics is worse than no log.
pub fn write(graph: &Path, line: &str) {
    eprintln!("dagdo: {line}");

    let path = session_file(graph);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{} {line}", crate::feedback::now_iso8601());
    }
}

/// Drop the oldest sessions. Names sort chronologically, so this is a sort and
/// a truncate rather than reading timestamps back out of the files.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut sessions: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("session-") && n.ends_with(".log"))
        })
        .collect();

    if sessions.len() < KEEP_SESSIONS {
        return;
    }
    sessions.sort();
    let excess = sessions.len() + 1 - KEEP_SESSIONS;
    for old in sessions.into_iter().take(excess) {
        let _ = std::fs::remove_file(old);
    }
}
