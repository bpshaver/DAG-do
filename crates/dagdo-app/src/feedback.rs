//! Notes to whoever works on this next.
//!
//! Written to `feedback.log` beside `graph.json`, one JSON object per line.
//! The `.log` name says what it is; JSON per line is so it can be read back
//! reliably — feedback is free text, and a plain-text log with a delimiter line
//! falls apart the moment someone writes that delimiter in a bug report.
//!
//! Append-only. Nothing here ever rewrites the file, so a crash mid-write can
//! cost at most the entry being added.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Where feedback goes, given where the graph lives.
pub fn path_beside(graph: &Path) -> PathBuf {
    graph.with_file_name("feedback.log")
}

/// What a note is about. Kept to two, since a longer list mostly produces
/// mis-filed entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bug,
    Idea,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Bug => "bug",
            Kind::Idea => "idea",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Bug => "bug",
            Kind::Idea => "idea",
        }
    }

    /// The other one. With two kinds, cycling and toggling are the same thing —
    /// named `toggled` to match the other two-state settings in the UI.
    pub fn toggled(self) -> Self {
        match self {
            Kind::Bug => Kind::Idea,
            Kind::Idea => Kind::Bug,
        }
    }
}

/// Add an entry.
pub fn append(path: &Path, kind: Kind, text: &str) -> std::io::Result<()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let entry = serde_json::json!({
        "at": now_iso8601(),
        "kind": kind.as_str(),
        "version": env!("CARGO_PKG_VERSION"),
        "text": text,
    });

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{entry}")
}

pub fn now_iso8601() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    iso8601_utc(seconds)
}

/// Format epoch seconds as UTC ISO 8601.
///
/// Hand-rolled rather than pulling in a date library for one timestamp. The
/// calendar conversion below is Howard Hinnant's `civil_from_days`, which is
/// exact for any date this will ever see.
fn iso8601_utc(epoch_seconds: u64) -> String {
    let days = (epoch_seconds / 86_400) as i64;
    let rest = epoch_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        (rest / 60) % 60,
        rest % 60
    )
}

/// Days since the Unix epoch to a civil (year, month, day).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Shift the epoch to 0000-03-01 so leap days land at the end of the cycle.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_zero_is_the_unix_epoch() {
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn known_timestamps_convert_exactly() {
        assert_eq!(iso8601_utc(1_000_000_000), "2001-09-09T01:46:40Z");
        assert_eq!(iso8601_utc(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn leap_days_are_handled() {
        // 2024-02-29, the case naive date maths gets wrong.
        assert_eq!(iso8601_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn feedback_sits_next_to_the_graph() {
        assert_eq!(
            path_beside(Path::new("/home/me/.local/share/dagdo/graph.json")),
            PathBuf::from("/home/me/.local/share/dagdo/feedback.log")
        );
    }

    #[test]
    fn entries_append_rather_than_replace() {
        let dir = std::env::temp_dir().join(format!("dagdo-fb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("feedback.log");

        append(&path, Kind::Bug, "first").unwrap();
        append(&path, Kind::Idea, "second").unwrap();

        let lines: Vec<String> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines.len(), 2);

        let first: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(first["kind"], "bug");
        assert_eq!(first["text"], "first");
        assert!(first["at"].as_str().unwrap().ends_with('Z'));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_line_feedback_stays_on_one_line_and_reads_back_whole() {
        // The reason for JSON rather than a delimited text log: a report can
        // contain anything, including whatever delimiter was chosen.
        let dir = std::env::temp_dir().join(format!("dagdo-fb-ml-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("feedback.log");

        let awkward = "line one\nline two\n--- 2026-01-01 ---\n{\"not\":\"json\"}";
        append(&path, Kind::Bug, awkward).unwrap();

        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.lines().count(), 1, "must be exactly one line");

        let parsed: serde_json::Value = serde_json::from_str(contents.trim()).unwrap();
        assert_eq!(parsed["text"], awkward);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blank_feedback_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("dagdo-fb-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("feedback.log");

        append(&path, Kind::Idea, "   \n  ").unwrap();
        assert!(!path.exists(), "an empty note should not create the file");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod kind_tests {
    use super::*;

    #[test]
    fn toggling_swaps_the_two_kinds() {
        assert_eq!(Kind::Bug.toggled(), Kind::Idea);
        assert_eq!(Kind::Idea.toggled(), Kind::Bug);
    }

    #[test]
    fn toggling_twice_is_where_you_started() {
        // ⇥ cycles rather than latching, so a mis-hit costs one more press.
        for kind in [Kind::Bug, Kind::Idea] {
            assert_eq!(kind.toggled().toggled(), kind);
        }
    }
}
