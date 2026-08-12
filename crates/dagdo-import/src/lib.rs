//! Bulk task import.
//!
//! No existing format covers all three of hierarchy, completion and
//! dependencies. Markdown task lists cover the first two and are what people
//! already have in their notes, so that is the hand-written format, extended
//! with one tag for dependencies:
//!
//! ```markdown
//! - [ ] ship v1
//!   - [ ] backend
//!     - [x] design schema {#schema}
//!     - [ ] build API @after(#schema)
//!   - [ ] frontend
//!     - [ ] graph canvas @after(build API, research dagre)
//! - [ ] buy a plant
//! ```
//!
//! - **Indentation** is containment, which matches the model's one-parent rule.
//! - **`[x]`** is done, **`[-]`** dropped, **`[ ]`** or no box open.
//! - **`@after(a, b)`** is a dependency, comma-separated for fan-in — the case
//!   the DAG exists to serve.
//! - **`{#label}`** is an optional stable name, for when titles repeat or are
//!   too long to reference comfortably.
//! - Anything else — headings, prose, blank lines — is skipped, so a page of
//!   notes can be pasted whole.
//!
//! [JSONL](jsonl) is the lossless machine format, for export and scripting
//! rather than typing.
//!
//! Importing always appends. Re-importing the same text produces new tasks
//! rather than trying to guess which existing ones you meant.

mod apply;
mod jsonl;
mod markdown;

pub use apply::{Applied, ImportError, apply};

use dagdo_model::Status;

/// A reference to another task, before it is known which one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ref {
    /// `#label` — resolves only within the same import.
    Label(String),
    /// A bare title — resolves within the import first, then against tasks
    /// already in the graph.
    Title(String),
}

impl Ref {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        Some(match text.strip_prefix('#') {
            Some(label) => Ref::Label(label.trim().to_string()),
            None => Ref::Title(text.to_string()),
        })
    }
}

/// One task as written, with references still unresolved.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedTask {
    pub title: String,
    pub status: Status,
    pub label: Option<String>,
    /// Index into [`Import::tasks`] of the containing task.
    pub parent: Option<usize>,
    pub after: Vec<Ref>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Import {
    pub tasks: Vec<ImportedTask>,
}

/// Which syntax a chunk of text is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Markdown,
    Jsonl,
}

/// Guess the format.
///
/// JSON objects are the only thing that starts with `{`, so a single character
/// is enough — no need to make the caller declare it.
pub fn sniff(text: &str) -> Format {
    match text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .and_then(|line| line.chars().next())
    {
        Some('{') | Some('[') => Format::Jsonl,
        _ => Format::Markdown,
    }
}

/// Parse text in whichever format it appears to be.
pub fn parse(text: &str) -> Result<Import, ImportError> {
    match sniff(text) {
        Format::Markdown => Ok(markdown::parse(text)),
        Format::Jsonl => jsonl::parse(text),
    }
}
