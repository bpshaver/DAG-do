//! Naming a task from outside the app.
//!
//! The canvas has a pointer; a command line has a string. Everything a caller
//! might reasonably type is accepted, in a fixed order of preference, and
//! anything that could mean two tasks is refused rather than guessed:
//! picking one of two "Sprint 2"s would quietly wire an arrow to the wrong
//! half of someone's graph.

use dagdo_model::{TaskGraph, TaskId};
use serde::{Deserialize, Serialize};

/// How many characters of a `TaskId` are shown in listings, and the fewest that
/// may be typed back.
///
/// Eight hex characters is 4 billion values. A personal task list that collides
/// there has other problems — and a collision is reported, never resolved by
/// guessing, so the cost of being wrong is a message rather than a bad edit.
pub const SHORT_ID: usize = 8;

/// A task named by id, by a leading piece of one, or by its exact title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ref(pub String);

impl Ref {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Ref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Ref {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

/// Why a reference did not name exactly one task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum RefError {
    #[error("no task matches {reference:?}")]
    NotFound { reference: String },

    /// Carries the candidates so the caller can print them: an agent told only
    /// "ambiguous" has to go and search, which is a second round trip for
    /// information this side already had.
    #[error("{reference:?} matches {} tasks", candidates.len())]
    Ambiguous {
        reference: String,
        candidates: Vec<Candidate>,
    },
}

/// One task a reference could have meant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub title: String,
}

/// The short form of an id, as listings print it and references accept it.
pub fn short(id: TaskId) -> String {
    id.as_uuid().simple().to_string()[..SHORT_ID].to_string()
}

/// Find the one task a reference names.
///
/// Tried in this order, stopping at the first that matches anything:
///
/// 1. A full id, which is unambiguous by construction.
/// 2. A leading piece of an id, at least [`SHORT_ID`] characters — what
///    listings print, so what a caller has in front of them.
/// 3. An exact, case-sensitive title. "Sprint 2" and "sprint 2" are two tasks
///    on purpose, the same call the duplicate-title dialog makes.
/// 4. A case-insensitive title, for a caller typing from memory rather than
///    copying. Last because it is the only step that guesses at intent.
///
/// The order matters more than any single step: an id-shaped string is never
/// interpreted as a title, so a task titled with a hex string cannot shadow a
/// real id.
pub fn resolve(graph: &TaskGraph, reference: &Ref) -> Result<TaskId, RefError> {
    let text = reference.as_str().trim();
    let found = |matches: Vec<TaskId>| -> Option<Result<TaskId, RefError>> {
        match matches.len() {
            0 => None,
            1 => Some(Ok(matches[0])),
            _ => Some(Err(RefError::Ambiguous {
                reference: text.to_string(),
                candidates: matches
                    .iter()
                    .map(|id| Candidate {
                        id: short(*id),
                        title: graph
                            .task(*id)
                            .map(|t| t.title.clone())
                            .unwrap_or_default(),
                    })
                    .collect(),
            })),
        }
    };

    let by_full_id: Vec<TaskId> = graph
        .tasks()
        .filter(|t| t.id.as_uuid().simple().to_string() == text.replace('-', ""))
        .map(|t| t.id)
        .collect();
    if let Some(answer) = found(by_full_id) {
        return answer;
    }

    if text.len() >= SHORT_ID && text.chars().all(|c| c.is_ascii_hexdigit()) {
        let by_prefix: Vec<TaskId> = graph
            .tasks()
            .filter(|t| {
                t.id.as_uuid()
                    .simple()
                    .to_string()
                    .starts_with(&text.to_ascii_lowercase())
            })
            .map(|t| t.id)
            .collect();
        if let Some(answer) = found(by_prefix) {
            return answer;
        }
    }

    let exact: Vec<TaskId> = graph
        .tasks()
        .filter(|t| t.title == text)
        .map(|t| t.id)
        .collect();
    if let Some(answer) = found(exact) {
        return answer;
    }

    let loose: Vec<TaskId> = graph
        .tasks()
        .filter(|t| t.title.eq_ignore_ascii_case(text))
        .map(|t| t.id)
        .collect();
    found(loose).unwrap_or(Err(RefError::NotFound {
        reference: text.to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dagdo_model::Task;

    fn graph_with(titles: &[&str]) -> (TaskGraph, Vec<TaskId>) {
        let mut graph = TaskGraph::new();
        let mut ids = Vec::new();
        for (n, title) in titles.iter().enumerate() {
            let task = Task::new(*title).with_created_at(n as u64);
            ids.push(task.id);
            graph.insert_task(task);
        }
        (graph, ids)
    }

    #[test]
    fn a_full_id_names_its_task() {
        let (graph, ids) = graph_with(&["write the docs"]);
        let full = ids[0].as_uuid().to_string();
        assert_eq!(resolve(&graph, &Ref::new(full)), Ok(ids[0]));
    }

    #[test]
    fn a_full_id_works_with_or_without_dashes() {
        let (graph, ids) = graph_with(&["write the docs"]);
        let hyphenated = ids[0].as_uuid().to_string();
        let plain = ids[0].as_uuid().simple().to_string();
        assert_eq!(resolve(&graph, &Ref::new(hyphenated)), Ok(ids[0]));
        assert_eq!(resolve(&graph, &Ref::new(plain)), Ok(ids[0]));
    }

    #[test]
    fn the_short_id_a_listing_prints_can_be_typed_back() {
        // The whole point of printing one: an agent reads a list, then acts on a
        // row without a second lookup.
        let (graph, ids) = graph_with(&["write the docs"]);
        assert_eq!(resolve(&graph, &Ref::new(short(ids[0]))), Ok(ids[0]));
    }

    #[test]
    fn a_short_id_is_matched_whatever_case_it_is_typed_in() {
        let (graph, ids) = graph_with(&["write the docs"]);
        let shouted = short(ids[0]).to_ascii_uppercase();
        assert_eq!(resolve(&graph, &Ref::new(shouted)), Ok(ids[0]));
    }

    #[test]
    fn an_exact_title_names_its_task() {
        let (graph, ids) = graph_with(&["write the docs", "ship it"]);
        assert_eq!(resolve(&graph, &Ref::new("ship it")), Ok(ids[1]));
    }

    #[test]
    fn title_matching_is_case_sensitive_first() {
        // Two tasks differing only in case are a distinction people make on
        // purpose, so the exact one wins rather than being called ambiguous.
        let (graph, ids) = graph_with(&["Sprint 2", "sprint 2"]);
        assert_eq!(resolve(&graph, &Ref::new("Sprint 2")), Ok(ids[0]));
        assert_eq!(resolve(&graph, &Ref::new("sprint 2")), Ok(ids[1]));
    }

    #[test]
    fn a_title_typed_from_memory_still_resolves_when_it_is_the_only_one() {
        let (graph, ids) = graph_with(&["Write The Docs"]);
        assert_eq!(resolve(&graph, &Ref::new("write the docs")), Ok(ids[0]));
    }

    #[test]
    fn two_tasks_with_one_name_are_refused_rather_than_guessed() {
        // Picking one would quietly wire an arrow to the wrong half of a graph.
        let (graph, _) = graph_with(&["deploy", "deploy"]);
        let error = resolve(&graph, &Ref::new("deploy")).unwrap_err();
        match error {
            RefError::Ambiguous { candidates, .. } => {
                assert_eq!(candidates.len(), 2);
                assert!(candidates.iter().all(|c| c.title == "deploy"));
                assert!(
                    candidates.iter().all(|c| c.id.len() == SHORT_ID),
                    "candidates carry usable ids, so the fix is one command away"
                );
            }
            other => panic!("expected ambiguity, got {other:?}"),
        }
    }

    #[test]
    fn nothing_matching_says_so() {
        let (graph, _) = graph_with(&["write the docs"]);
        assert_eq!(
            resolve(&graph, &Ref::new("nope")),
            Err(RefError::NotFound {
                reference: "nope".into()
            })
        );
    }

    #[test]
    fn a_task_titled_like_an_id_cannot_shadow_a_real_one() {
        // Ids are tried first, so a mischievous title never captures a lookup.
        let (mut graph, ids) = graph_with(&["real"]);
        let disguise = short(ids[0]);
        let impostor = Task::new(disguise.clone()).with_created_at(9);
        let impostor_id = impostor.id;
        graph.insert_task(impostor);

        assert_eq!(resolve(&graph, &Ref::new(disguise)), Ok(ids[0]));
        assert_ne!(resolve(&graph, &Ref::new(short(ids[0]))), Ok(impostor_id));
    }

    #[test]
    fn a_short_string_is_a_title_not_an_id_prefix() {
        // "beef" is hex, but too short to be an id someone copied — treating it
        // as one would make a real title unreachable.
        let (graph, ids) = graph_with(&["beef"]);
        assert_eq!(resolve(&graph, &Ref::new("beef")), Ok(ids[0]));
    }

    #[test]
    fn surrounding_space_does_not_matter() {
        let (graph, ids) = graph_with(&["ship it"]);
        assert_eq!(resolve(&graph, &Ref::new("  ship it  ")), Ok(ids[0]));
    }

    #[test]
    fn an_empty_graph_finds_nothing() {
        let graph = TaskGraph::new();
        assert!(resolve(&graph, &Ref::new("anything")).is_err());
    }
}
