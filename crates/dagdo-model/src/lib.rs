//! Pure domain model for DAG-do.
//!
//! Tasks form a directed acyclic graph with two kinds of edge, distinguished by
//! their multiplicity:
//!
//! ```text
//!   child  --SubtaskOf-->  parent      at most one per task (containment is a forest)
//!   blocker --Blocks-->   blocked      unlimited in both directions
//! ```
//!
//! A task can therefore be blocked by B *and* C, but is a subtask of B *or* C.
//! That asymmetry is deliberate: it keeps the outline view well-defined, lets
//! containment round-trip losslessly to Todoist's single `parent_id` field, and
//! stops a shared child from double-counting in a parent's progress rollup.
//! Dependencies on several things are `Blocks` edges — the case the DAG exists
//! to serve.
//!
//! Because the two kinds mean different things, they also *render* differently:
//! `SubtaskOf` as spatial nesting (no arrow — containment is the visual), and
//! `Blocks` as dashed arrows between peers, dashed because they never sync.
//!
//! This crate performs no I/O and holds no async runtime, so it builds for
//! `wasm32-unknown-unknown` — load-bearing for the eventual web target. Two
//! things keep it that way, and both are checked rather than assumed:
//!
//! - `cargo tree -p dagdo-model` must show no `rusqlite`/`reqwest`/`tokio`.
//! - `cargo build -p dagdo-model --target wasm32-unknown-unknown` must pass.
//!   It does *not* come for free: `uuid`'s v4 generator needs a random source,
//!   which on wasm32 means its `js` feature. See the target-specific stanza in
//!   this crate's manifest.

mod error;
mod graph;
mod queries;
mod task;

pub use error::{GraphError, Result};
pub use graph::TaskGraph;
pub use task::{EdgeKind, ExternalRef, Status, Task, TaskId};
