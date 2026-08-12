//! JSONL parsing — one task per line.
//!
//! The lossless side of the pair: everything the markdown format expresses,
//! stated explicitly rather than inferred from indentation. Meant for export
//! and scripting, not for typing by hand.
//!
//! ```jsonl
//! {"id":"backend","title":"backend"}
//! {"id":"schema","title":"design schema","status":"done","parent":"backend"}
//! {"id":"api","title":"build API","parent":"backend","after":["schema"]}
//! ```
//!
//! Records may appear in any order: `parent` is resolved after the whole file
//! is read, so a child can be listed before its parent.

use dagdo_model::Status;
use serde::Deserialize;

use crate::{Import, ImportError, ImportedTask, Ref};

#[derive(Debug, Deserialize)]
struct Record {
    title: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    after: Vec<String>,
}

pub fn parse(text: &str) -> Result<Import, ImportError> {
    let mut records = Vec::new();

    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // A whole-file JSON array is a natural thing to paste, so accept it
        // rather than insisting on strict line-delimited JSON.
        if line == "[" || line == "]" {
            continue;
        }
        let line = line.strip_suffix(',').unwrap_or(line);

        let record: Record = serde_json::from_str(line).map_err(|e| ImportError::BadJson {
            line: n + 1,
            detail: e.to_string(),
        })?;
        records.push(record);
    }

    // Resolve `parent` by index once every record is known, so ordering in the
    // file does not matter.
    let position = |needle: &str| {
        records.iter().position(|r| {
            r.id.as_deref() == Some(needle) || r.title == needle
        })
    };

    let tasks = records
        .iter()
        .map(|r| ImportedTask {
            title: r.title.clone(),
            status: parse_status(r.status.as_deref()),
            label: r.id.clone(),
            parent: r.parent.as_deref().and_then(position),
            // In JSONL an `after` entry names an `id` when one matches, since
            // that is the natural key here; a title is the fallback so
            // hand-edited files still work.
            after: r
                .after
                .iter()
                .map(|a| {
                    if records.iter().any(|other| other.id.as_deref() == Some(a.as_str())) {
                        Ref::Label(a.clone())
                    } else {
                        Ref::parse(a).unwrap_or_else(|| Ref::Title(a.clone()))
                    }
                })
                .collect(),
        })
        .collect();

    Ok(Import { tasks })
}

fn parse_status(raw: Option<&str>) -> Status {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("done" | "complete" | "completed" | "x") => Status::Done,
        Some("dropped" | "cancelled" | "canceled" | "abandoned") => Status::Dropped,
        _ => Status::Open,
    }
}
