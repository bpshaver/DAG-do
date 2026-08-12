//! Turning an outcome into what an agent reads.
//!
//! Two rules shape everything here, both from the standard this CLI follows:
//!
//! - **Say what happened, then what could follow.** A bare confirmation makes an
//!   agent guess at the next command; one or two concrete suggestions let it act
//!   without a round trip through `--help`.
//! - **Suggestions carry their own arguments.** "Run 'dagdo view a1b2c3d4'" is
//!   usable; "see the view command" is a second lookup.

use dagdo_ops::{Detail, OpError, Outcome, RefError, Relation, Row};

use crate::toon::Doc;
use crate::transport::Where;

/// Columns every listing prints. Four, because each one multiplies across the
/// whole list — the long-form fields live in `view`.
const COLUMNS: &[&str] = &["id", "title", "state", "status"];

fn row_cells(row: &Row) -> Vec<String> {
    vec![
        row.id.clone(),
        row.title.clone(),
        row.state.clone(),
        format!("{:?}", row.status).to_lowercase(),
    ]
}

fn relation_words(relation: Relation) -> &'static str {
    match relation {
        Relation::SubtaskOf => "subtask of",
        Relation::Blocks => "blocks",
        Relation::BlockedBy => "blocked by",
    }
}

/// Render a successful outcome.
pub fn outcome(outcome: &Outcome, at: Where, limit_used: Option<usize>, full: bool) -> String {
    let mut doc = Doc::new();
    match outcome {
        Outcome::Added { id, title, placed } => {
            doc.fields(
                "added",
                &[
                    ("id", id.clone()),
                    ("title", title.clone()),
                    ("placed", placed.join("; ")),
                ],
            );
            doc.list(
                "help",
                &[
                    format!("Run 'dagdo view {id}' to see it in context"),
                    format!("Run 'dagdo link {id} --blocked-by \"<task>\"' to say what it waits on"),
                ],
            );
        }

        Outcome::Edited { id, title, changed } => {
            if changed.is_empty() {
                // Idempotence, stated rather than implied: an agent that cannot
                // tell a no-op from a change will re-send the command.
                doc.line("edited", format!("{id} already had those values (no-op)"));
            } else {
                doc.fields(
                    "edited",
                    &[
                        ("id", id.clone()),
                        ("title", title.clone()),
                        ("changed", changed.join(",")),
                    ],
                );
            }
        }

        Outcome::StatusSet {
            id,
            title,
            from,
            to,
            changed,
        } => {
            let word = |s: &dagdo_model::Status| format!("{s:?}").to_lowercase();
            if *changed {
                doc.fields(
                    "status",
                    &[
                        ("id", id.clone()),
                        ("title", title.clone()),
                        ("from", word(from)),
                        ("to", word(to)),
                    ],
                );
                if matches!(to, dagdo_model::Status::Done) {
                    doc.list(
                        "help",
                        &[
                            "Run 'dagdo list --actionable' to see what that unblocked".to_string(),
                        ],
                    );
                }
            } else {
                doc.line("status", format!("{id} is already {} (no-op)", word(to)));
            }
        }

        Outcome::Linked {
            id,
            title,
            relation,
            other,
            already,
        } => {
            let phrase = format!("{title} {} {other}", relation_words(*relation));
            if *already {
                doc.line("linked", format!("{phrase} already (no-op)"));
            } else {
                doc.fields("linked", &[("id", id.clone()), ("now", phrase)]);
            }
        }

        Outcome::Unlinked {
            id,
            title,
            relation,
            other,
            already,
        } => {
            let phrase = format!("{title} {} {other}", relation_words(*relation));
            if *already {
                doc.line("unlinked", format!("{phrase} was not linked (no-op)"));
            } else {
                doc.fields("unlinked", &[("id", id.clone()), ("removed", phrase)]);
            }
        }

        Outcome::Removed { id, title, also } => {
            doc.fields(
                "removed",
                &[
                    ("id", id.clone()),
                    ("title", title.clone()),
                    (
                        "subtasks",
                        if *also > 0 { also.to_string() } else { String::new() },
                    ),
                ],
            );
        }

        Outcome::Listed { rows, total } => {
            let cells: Vec<Vec<String>> = rows.iter().map(row_cells).collect();
            doc.table("tasks", COLUMNS, &cells);

            if rows.is_empty() {
                // A definite empty state, so nothing re-runs the same query with
                // different flags to check the absence was real.
                doc.line("note", "0 tasks matched — nothing to do here");
                doc.list(
                    "help",
                    &[
                        "Run 'dagdo list' with no filters to see everything".to_string(),
                        "Run 'dagdo add \"<title>\"' to create one".to_string(),
                    ],
                );
            } else {
                if *total > rows.len() {
                    doc.line("note", format!("showing {} of {total}", rows.len()));
                }
                let mut help = vec![format!(
                    "Run 'dagdo view {}' for the full detail of a row",
                    rows[0].id
                )];
                if *total > rows.len() {
                    let shown = limit_used.unwrap_or(rows.len());
                    help.push(format!(
                        "Run 'dagdo list --limit {}' to see all {total}",
                        total.max(&shown)
                    ));
                }
                if rows.iter().any(|r| r.state == "actionable") {
                    help.push("Run 'dagdo done \"<title>\"' to close one".to_string());
                }
                doc.list("help", &help);
            }
        }

        Outcome::Viewed(detail) => return view(detail, full),
    }

    // Where it landed matters: through a window the change is already on screen,
    // and against the file it will be there next time the app opens.
    if at == Where::Window && outcome.changed_something() {
        doc.line("at", "the running window (already on screen)");
    }
    doc.render()
}

/// A detail view. Self-contained by design, so it carries no suggestions.
fn view(detail: &Detail, full: bool) -> String {
    let mut doc = Doc::new();
    doc.fields(
        "task",
        &[
            ("id", detail.id.clone()),
            ("title", detail.title.clone()),
            ("state", detail.state.clone()),
            ("status", format!("{:?}", detail.status).to_lowercase()),
            ("path", detail.path.join(" / ")),
            ("link", detail.link.clone().unwrap_or_default()),
            ("tracker", detail.external.clone().unwrap_or_default()),
            (
                "notes",
                match full {
                    true => detail.notes.clone(),
                    false => preview(&detail.notes, &detail.id),
                },
            ),
        ],
    );

    for (name, rows) in [
        ("subtasks", &detail.subtasks),
        ("blockers", &detail.blockers),
        ("blocking", &detail.blocking),
    ] {
        if !rows.is_empty() {
            let cells: Vec<Vec<String>> = rows.iter().map(row_cells).collect();
            doc.table(name, COLUMNS, &cells);
        }
    }
    doc.render()
}

/// How much of a long field to show inline.
const PREVIEW: usize = 800;

/// Show the start of a long field and say how much was left.
///
/// Never omitted entirely: an agent that cannot see whether notes exist has to
/// spend a call finding out.
fn preview(text: &str, id: &str) -> String {
    if text.chars().count() <= PREVIEW {
        return text.to_string();
    }
    let head: String = text.chars().take(PREVIEW).collect();
    format!(
        "{head}… (truncated, {} chars total — run 'dagdo view {id} --full')",
        text.chars().count()
    )
}

/// Render a refusal. Goes to stdout like everything else, so an agent parsing
/// one stream sees it.
pub fn error(error: &OpError) -> String {
    let mut doc = Doc::new();
    doc.line("error", error.to_string());

    let help: Vec<String> = match error {
        OpError::Reference(RefError::NotFound { reference }) => vec![
            format!("Run 'dagdo list --search \"{reference}\"' to find the right task"),
            "Run 'dagdo list' to see everything".to_string(),
        ],
        // The candidates were resolved on the other side, so naming them here
        // turns two round trips into one.
        OpError::Reference(RefError::Ambiguous { candidates, .. }) => {
            let mut lines = vec!["Use an id instead of a title:".to_string()];
            lines.extend(
                candidates
                    .iter()
                    .map(|c| format!("  {} — {}", c.id, c.title)),
            );
            lines
        }
        OpError::HasSubtasks { title, .. } => vec![format!(
            "Run 'dagdo rm \"{title}\" --recursive' to delete it and its subtasks"
        )],
        OpError::TrackerOwned { .. } => vec![
            "Change it in the tracker; the next sync brings it back".to_string(),
            "Notes are still yours: 'dagdo edit <task> --notes \"...\"'".to_string(),
        ],
        OpError::BadLink(_) => {
            vec!["Links must be http:// or https:// — a bare host gets https://".to_string()]
        }
        OpError::EmptyTitle => vec!["Run 'dagdo add \"<title>\"' with a non-empty title".to_string()],
        OpError::Refused { .. } => vec![
            "Run 'dagdo view <task>' to see what it is already linked to".to_string(),
        ],
    };
    doc.list("help", &help);
    doc.render()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dagdo_model::Status;

    fn row(id: &str, title: &str, state: &str) -> Row {
        Row {
            id: id.into(),
            title: title.into(),
            status: Status::Open,
            state: state.into(),
        }
    }

    #[test]
    fn an_empty_list_says_so_definitively() {
        // Otherwise an agent re-runs with different flags to check whether the
        // absence was real.
        let out = outcome(
            &Outcome::Listed {
                rows: vec![],
                total: 0,
            },
            Where::File,
            None,
            false,
        );
        assert!(out.contains("tasks[0]"), "{out}");
        assert!(out.contains("0 tasks matched"), "{out}");
    }

    #[test]
    fn a_truncated_list_says_how_many_there_are() {
        let out = outcome(
            &Outcome::Listed {
                rows: vec![row("a1", "one", "actionable")],
                total: 40,
            },
            Where::File,
            Some(1),
            false,
        );
        assert!(out.contains("showing 1 of 40"), "{out}");
        assert!(out.contains("--limit"), "suggests how to see the rest: {out}");
    }

    #[test]
    fn suggestions_carry_a_usable_id_rather_than_a_placeholder() {
        let out = outcome(
            &Outcome::Listed {
                rows: vec![row("a1b2c3d4", "one", "actionable")],
                total: 1,
            },
            Where::File,
            None,
            false,
        );
        assert!(out.contains("dagdo view a1b2c3d4"), "{out}");
    }

    #[test]
    fn a_no_op_is_reported_as_one() {
        let out = outcome(
            &Outcome::StatusSet {
                id: "a1".into(),
                title: "done already".into(),
                from: Status::Done,
                to: Status::Done,
                changed: false,
            },
            Where::File,
            None,
            false,
        );
        assert!(out.contains("no-op"), "{out}");
    }

    #[test]
    fn an_ambiguous_reference_lists_the_candidates_with_their_ids() {
        // The fix has to be one command away, not a search.
        let out = error(&OpError::Reference(RefError::Ambiguous {
            reference: "deploy".into(),
            candidates: vec![
                dagdo_ops::Candidate {
                    id: "a1b2c3d4".into(),
                    title: "deploy".into(),
                },
                dagdo_ops::Candidate {
                    id: "e5f6a7b8".into(),
                    title: "deploy".into(),
                },
            ],
        }));
        assert!(out.contains("a1b2c3d4"), "{out}");
        assert!(out.contains("e5f6a7b8"), "{out}");
    }

    #[test]
    fn a_missing_task_suggests_how_to_find_the_right_one() {
        let out = error(&OpError::Reference(RefError::NotFound {
            reference: "wat".into(),
        }));
        assert!(out.contains("--search \"wat\""), "{out}");
    }

    #[test]
    fn long_notes_are_previewed_rather_than_dropped() {
        let long = "x".repeat(PREVIEW + 500);
        let shown = preview(&long, "a1");
        assert!(shown.contains("truncated"), "{shown}");
        assert!(shown.contains(&(PREVIEW + 500).to_string()));
        assert!(shown.len() < long.len());
    }

    #[test]
    fn short_notes_are_shown_whole() {
        assert_eq!(preview("just this", "a1"), "just this");
    }

    #[test]
    fn a_detail_view_carries_no_suggestions() {
        // It is self-contained: everything it could point at is already on it.
        let out = view(&Detail {
            id: "a1".into(),
            title: "one".into(),
            status: Status::Open,
            state: "actionable".into(),
            notes: String::new(),
            link: None,
            path: vec![],
            parent: None,
            subtasks: vec![],
            blockers: vec![],
            blocking: vec![],
            external: None,
        }, false);
        assert!(!out.contains("help["), "{out}");
    }

    #[test]
    fn a_change_made_through_the_window_says_so() {
        let out = outcome(
            &Outcome::Removed {
                id: "a1".into(),
                title: "gone".into(),
                also: 0,
            },
            Where::Window,
            None,
            false,
        );
        assert!(out.contains("already on screen"), "{out}");
    }

    #[test]
    fn a_read_never_claims_to_have_changed_anything() {
        let out = outcome(
            &Outcome::Listed {
                rows: vec![row("a1", "one", "actionable")],
                total: 1,
            },
            Where::Window,
            None,
            false,
        );
        assert!(!out.contains("already on screen"), "{out}");
    }
}
