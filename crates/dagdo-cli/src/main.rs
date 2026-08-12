//! `dagdo` — the command line into a DAG-do graph.
//!
//! Built to be driven by an agent as much as by a person, which decides most of
//! the shape: every operation is completable with flags alone, output is
//! structured on stdout, unknown flags are refused rather than ignored, and
//! asking for a state that already holds is a success.
//!
//! The meaning of every command lives in `dagdo-ops`, not here. This crate
//! parses, routes and prints.

mod render;
mod toon;
mod transport;

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use dagdo_model::Status;
use dagdo_ops::{Command as Op, Filter, Ref, Relation};

use transport::{SendError, Where};

/// Exit codes, as agents are entitled to expect them.
const OK: i32 = 0;
const FAILED: i32 = 1;
const MISUSE: i32 = 2;

// Debug is for the tests, which assert on parse failures — `unwrap_err` needs it.
#[derive(Parser, Debug)]
#[command(
    name = "dagdo",
    about = "Read and change a DAG-do task graph — a dependency-graph todo list",
    version,
    // Refuse anything unrecognised rather than dropping it. A silently ignored
    // flag hands back plausible output that an agent believes was filtered.
    disable_help_subcommand = true,
    arg_required_else_help = false
)]
struct Cli {
    /// Read and write this exact graph file.
    #[arg(long, global = true, value_name = "PATH")]
    file: Option<PathBuf>,

    /// Keep graph.json in this directory.
    #[arg(long, global = true, value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// Print raw JSON instead of the default token-efficient format.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Option<Sub>,
}

#[derive(Subcommand, Debug)]
enum Sub {
    /// Create a task, optionally placing it in one call.
    Add(AddArgs),
    /// Change a task's title, notes or link.
    Edit(EditArgs),
    /// Mark a task finished.
    Done(TaskArgs),
    /// Reopen a finished task.
    Reopen(TaskArgs),
    /// Abandon a task without doing it.
    Drop(TaskArgs),
    /// Relate two tasks.
    Link(LinkArgs),
    /// Remove a relationship, leaving both tasks in place.
    Unlink(LinkArgs),
    /// Delete a task.
    Rm(RemoveArgs),
    /// List tasks.
    List(ListArgs),
    /// Everything about one task.
    View(ViewArgs),
}

#[derive(Args, Debug)]
struct AddArgs {
    /// What the task is called.
    title: String,
    /// Longer description.
    #[arg(long, default_value = "")]
    notes: String,
    /// A URL to open with `o` in the app. A bare host gains https://.
    #[arg(long, value_name = "URL")]
    link: Option<String>,
    /// Nest it inside this task.
    #[arg(long, value_name = "TASK")]
    parent: Option<String>,
    /// This task must finish before those can start. Repeatable.
    #[arg(long, value_name = "TASK")]
    blocks: Vec<String>,
    /// Those must finish before this can start. Repeatable.
    #[arg(long, value_name = "TASK")]
    blocked_by: Vec<String>,
    /// Mark it as the top of a tree, so nothing re-parents it by accident.
    #[arg(long)]
    goal: bool,
}

#[derive(Args, Debug)]
struct EditArgs {
    /// Id, short id, or exact title.
    task: String,
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    notes: Option<String>,
    /// Set the link. A bare host gains https://.
    #[arg(long, value_name = "URL", conflicts_with = "clear_link")]
    link: Option<String>,
    /// Remove the link.
    #[arg(long)]
    clear_link: bool,
}

#[derive(Args, Debug)]
struct TaskArgs {
    /// Id, short id, or exact title.
    task: String,
}

#[derive(Args, Debug)]
struct ViewArgs {
    /// Id, short id, or exact title.
    task: String,
    /// Print long fields in full instead of a preview.
    #[arg(long)]
    full: bool,
}

#[derive(Args, Debug)]
struct RemoveArgs {
    /// Id, short id, or exact title.
    task: String,
    /// Delete its subtasks too.
    #[arg(long)]
    recursive: bool,
}

#[derive(Args, Debug)]
struct LinkArgs {
    /// The task the relationship is about.
    task: String,
    /// Nest it inside this one.
    #[arg(long, value_name = "TASK", group = "relation")]
    subtask_of: Option<String>,
    /// This task must finish before that one can start.
    #[arg(long, value_name = "TASK", group = "relation")]
    blocks: Option<String>,
    /// That task must finish before this one can start.
    #[arg(long, value_name = "TASK", group = "relation")]
    blocked_by: Option<String>,
}

impl LinkArgs {
    /// Exactly one relation flag, resolved. Missing is a usage error rather
    /// than a silent default, because guessing which link was meant would draw
    /// an arrow nobody asked for.
    fn relation(&self) -> Result<(Relation, Ref), String> {
        match (&self.subtask_of, &self.blocks, &self.blocked_by) {
            (Some(other), None, None) => Ok((Relation::SubtaskOf, Ref::new(other))),
            (None, Some(other), None) => Ok((Relation::Blocks, Ref::new(other))),
            (None, None, Some(other)) => Ok((Relation::BlockedBy, Ref::new(other))),
            (None, None, None) => Err(
                "say how the two are related: --subtask-of, --blocks or --blocked-by".into(),
            ),
            _ => Err("only one of --subtask-of, --blocks or --blocked-by".into()),
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum, Debug)]
enum StatusArg {
    Open,
    Done,
    Dropped,
}

impl From<StatusArg> for Status {
    fn from(arg: StatusArg) -> Self {
        match arg {
            StatusArg::Open => Status::Open,
            StatusArg::Done => Status::Done,
            StatusArg::Dropped => Status::Dropped,
        }
    }
}

#[derive(Args, Debug)]
struct ListArgs {
    /// Only work that could be started right now.
    #[arg(long)]
    actionable: bool,
    /// Only work waiting on something unfinished.
    #[arg(long)]
    blocked: bool,
    /// Keep only these statuses. Repeatable.
    #[arg(long, value_enum)]
    status: Vec<StatusArg>,
    /// Only the children of this task.
    #[arg(long, value_name = "TASK")]
    parent: Option<String>,
    /// Case-insensitive substring of the title.
    #[arg(long, value_name = "TEXT")]
    search: Option<String>,
    /// How many rows to print. High by default, since one call beating three is
    /// the point.
    #[arg(long, default_value_t = 100)]
    limit: usize,
}

fn main() {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        // `--help` and `--version` arrive here as "errors" but are successful
        // output, and belong on stdout with exit 0.
        Err(e)
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp
                    | clap::error::ErrorKind::DisplayVersion
                    | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            ) =>
        {
            print!("{e}");
            std::process::exit(OK);
        }
        Err(e) => {
            // clap writes to stderr in its own format; agents read one stream,
            // and it is stdout.
            print!("{}", parse_error(&e));
            std::process::exit(MISUSE);
        }
    };
    let path = transport::default_store_path(cli.file.clone(), cli.data_dir.clone());
    // Pointing at a graph means that graph, never whatever a window happens to
    // have open.
    let named = cli.file.is_some() || cli.data_dir.is_some();

    let full = matches!(&cli.command, Some(Sub::View(args)) if args.full);
    let (op, limit) = match build(&cli) {
        Ok(built) => built,
        Err(message) => {
            // A usage problem, printed structurally like everything else.
            print!("{}", usage_error(&message));
            std::process::exit(MISUSE);
        }
    };

    match transport::send(&path, &op, named) {
        Ok((outcome, at)) => {
            print!("{}", finished(&cli, &outcome, at, limit, full));
            std::process::exit(OK);
        }
        Err(SendError::Op(error)) => {
            print!("{}", failed(&cli, &error));
            std::process::exit(FAILED);
        }
        Err(SendError::Trouble { message, help }) => {
            let mut doc = toon::Doc::new();
            doc.line("error", &message).list("help", &help);
            print!("{}", doc.render());
            std::process::exit(FAILED);
        }
    }
}

/// Turn parsed arguments into the one command that expresses them.
fn build(cli: &Cli) -> Result<(Op, Option<usize>), String> {
    Ok(match &cli.command {
        // Content first: with no arguments, show live state rather than a
        // manual. An agent that sees actual tasks acts immediately; one that
        // sees help text needs a second call.
        None => (
            Op::List(Filter {
                limit: Some(20),
                ..Default::default()
            }),
            Some(20),
        ),

        Some(Sub::Add(args)) => (
            Op::Add {
                title: args.title.clone(),
                notes: args.notes.clone(),
                link: args.link.clone(),
                parent: args.parent.as_deref().map(Ref::new),
                blocks: args.blocks.iter().map(Ref::new).collect(),
                blocked_by: args.blocked_by.iter().map(Ref::new).collect(),
                goal: args.goal,
            },
            None,
        ),

        Some(Sub::Edit(args)) => {
            if args.title.is_none() && args.notes.is_none() && args.link.is_none() && !args.clear_link
            {
                return Err("nothing to change: pass --title, --notes, --link or --clear-link".into());
            }
            (
                Op::Edit {
                    task: Ref::new(&args.task),
                    title: args.title.clone(),
                    notes: args.notes.clone(),
                    link: match (&args.link, args.clear_link) {
                        (Some(url), _) => Some(Some(url.clone())),
                        (None, true) => Some(None),
                        (None, false) => None,
                    },
                },
                None,
            )
        }

        Some(Sub::Done(args)) => (status_op(&args.task, Status::Done), None),
        Some(Sub::Reopen(args)) => (status_op(&args.task, Status::Open), None),
        Some(Sub::Drop(args)) => (status_op(&args.task, Status::Dropped), None),

        Some(Sub::Link(args)) => {
            let (relation, other) = args.relation()?;
            (
                Op::Link {
                    task: Ref::new(&args.task),
                    relation,
                    other,
                },
                None,
            )
        }
        Some(Sub::Unlink(args)) => {
            let (relation, other) = args.relation()?;
            (
                Op::Unlink {
                    task: Ref::new(&args.task),
                    relation,
                    other,
                },
                None,
            )
        }

        Some(Sub::Rm(args)) => (
            Op::Remove {
                task: Ref::new(&args.task),
                recursive: args.recursive,
            },
            None,
        ),

        Some(Sub::List(args)) => (
            Op::List(Filter {
                actionable: args.actionable,
                blocked: args.blocked,
                status: args.status.iter().map(|s| Status::from(*s)).collect(),
                parent: args.parent.as_deref().map(Ref::new),
                search: args.search.clone(),
                limit: Some(args.limit),
            }),
            Some(args.limit),
        ),

        Some(Sub::View(args)) => (
            Op::View {
                task: Ref::new(&args.task),
            },
            None,
        ),
    })
}

fn status_op(task: &str, status: Status) -> Op {
    Op::SetStatus {
        task: Ref::new(task),
        status,
    }
}

fn finished(
    cli: &Cli,
    outcome: &dagdo_ops::Outcome,
    at: Where,
    limit: Option<usize>,
    full: bool,
) -> String {
    if cli.json {
        return serde_json::to_string_pretty(outcome).unwrap_or_default() + "\n";
    }
    let body = render::outcome(outcome, at, limit, full);
    match cli.command {
        // The home view identifies the tool, so a reader knows what they are
        // looking at and where it came from.
        None => format!("{}{body}", home_header()),
        Some(_) => body,
    }
}

fn failed(cli: &Cli, error: &dagdo_ops::OpError) -> String {
    if cli.json {
        return serde_json::to_string_pretty(error).unwrap_or_default() + "\n";
    }
    render::error(error)
}

/// Who this is and where it lives, for the no-arguments view.
fn home_header() -> String {
    let mut doc = toon::Doc::new();
    let binary = std::env::current_exe()
        .ok()
        .map(|p| collapse_home(&p))
        .unwrap_or_else(|| "dagdo".into());
    doc.line("dagdo", "a dependency-graph todo list — tasks that block other tasks")
        .line("bin", binary);
    doc.render()
}

/// `/Users/me/x` becomes `~/x`, which is shorter and does not leak a username
/// into anything an agent might quote back.
fn collapse_home(path: &std::path::Path) -> String {
    let shown = path.display().to_string();
    match std::env::var_os("HOME") {
        Some(home) => {
            let home = home.to_string_lossy().to_string();
            match shown.strip_prefix(&home) {
                Some(rest) => format!("~{rest}"),
                None => shown,
            }
        }
        None => shown,
    }
}

/// Turn a parser refusal into the same shape as every other message.
///
/// clap's own wording is kept — it is good, and it already suggests the near
/// miss — but it is re-emitted on stdout so an agent reading one stream sees it,
/// and the valid flags are named inline so the correction fits in one turn.
fn parse_error(error: &clap::Error) -> String {
    let rendered = error.render().to_string();
    let mut lines = rendered
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.trim_start_matches("error: ").to_string());

    let mut doc = toon::Doc::new();
    doc.line(
        "error",
        lines.next().unwrap_or_else(|| "invalid arguments".into()),
    );
    let mut help: Vec<String> = lines.collect();
    help.push("Run 'dagdo <command> --help' for that command's flags".into());
    doc.list("help", &help);
    doc.render()
}

/// A usage problem, in the same shape as every other message.
fn usage_error(message: &str) -> String {
    let mut doc = toon::Doc::new();
    doc.line("error", message).list(
        "help",
        &["Run 'dagdo <command> --help' for that command's flags".to_string()],
    );
    doc.render()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_argument_parser_is_internally_consistent() {
        // Catches conflicting flag names and broken groups at test time rather
        // than on an agent's first call.
        Cli::command().debug_assert();
    }

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("dagdo").chain(args.iter().copied()))
    }

    #[test]
    fn no_arguments_is_a_listing_rather_than_a_manual() {
        // Content first: an agent that sees state acts; one that sees help text
        // needs another call.
        let cli = parse(&[]).unwrap();
        let (op, _) = build(&cli).unwrap();
        assert!(matches!(op, Op::List(_)));
    }

    #[test]
    fn an_unknown_flag_is_refused_rather_than_ignored() {
        // The dangerous failure: a dropped filter returns everything, and the
        // caller believes it was scoped.
        let error = parse(&["list", "--stat", "open"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn an_unknown_subcommand_is_refused() {
        assert!(parse(&["frobnicate"]).is_err());
    }

    #[test]
    fn help_is_always_available() {
        let error = parse(&["--help"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn every_subcommand_has_its_own_help() {
        for name in [
            "add", "edit", "done", "reopen", "drop", "link", "unlink", "rm", "list", "view",
        ] {
            let error = parse(&[name, "--help"]).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp,
                "{name} --help"
            );
        }
    }

    #[test]
    fn adding_carries_placement_in_the_same_call() {
        let cli = parse(&[
            "add",
            "design schema",
            "--parent",
            "backend",
            "--blocks",
            "ship it",
            "--blocks",
            "tell Sam",
        ])
        .unwrap();
        let (op, _) = build(&cli).unwrap();

        let Op::Add {
            title,
            parent,
            blocks,
            ..
        } = op
        else {
            panic!("expected Add")
        };
        assert_eq!(title, "design schema");
        assert_eq!(parent, Some(Ref::new("backend")));
        assert_eq!(blocks.len(), 2, "repeatable");
    }

    #[test]
    fn the_three_relation_flags_map_to_the_three_relations() {
        for (flag, expected) in [
            ("--subtask-of", Relation::SubtaskOf),
            ("--blocks", Relation::Blocks),
            ("--blocked-by", Relation::BlockedBy),
        ] {
            let cli = parse(&["link", "a", flag, "b"]).unwrap();
            let (op, _) = build(&cli).unwrap();
            let Op::Link { relation, .. } = op else {
                panic!("expected Link")
            };
            assert_eq!(relation, expected, "{flag}");
        }
    }

    #[test]
    fn linking_without_saying_how_is_a_usage_error() {
        // Guessing would draw an arrow nobody asked for.
        let cli = parse(&["link", "a"]).unwrap();
        let error = build(&cli).unwrap_err();
        assert!(error.contains("--subtask-of"), "{error}");
        assert!(error.contains("--blocks"), "{error}");
    }

    #[test]
    fn two_relations_at_once_are_refused_by_the_parser() {
        assert!(parse(&["link", "a", "--blocks", "b", "--subtask-of", "c"]).is_err());
    }

    #[test]
    fn an_edit_that_asks_for_nothing_is_a_usage_error() {
        let cli = parse(&["edit", "a"]).unwrap();
        assert!(build(&cli).unwrap_err().contains("nothing to change"));
    }

    #[test]
    fn clearing_a_link_is_distinct_from_setting_one() {
        // `Some(None)` versus `None`: a plain Option could not tell them apart,
        // and conflating them would make --clear-link a no-op.
        let cleared = build(&parse(&["edit", "a", "--clear-link"]).unwrap()).unwrap().0;
        let Op::Edit { link, .. } = cleared else {
            panic!("expected Edit")
        };
        assert_eq!(link, Some(None));

        let set = build(&parse(&["edit", "a", "--link", "example.com"]).unwrap())
            .unwrap()
            .0;
        let Op::Edit { link, .. } = set else {
            panic!("expected Edit")
        };
        assert_eq!(link, Some(Some("example.com".into())));
    }

    #[test]
    fn setting_and_clearing_a_link_at_once_is_refused() {
        assert!(parse(&["edit", "a", "--link", "example.com", "--clear-link"]).is_err());
    }

    #[test]
    fn the_three_status_verbs_set_the_three_statuses() {
        for (verb, expected) in [
            ("done", Status::Done),
            ("reopen", Status::Open),
            ("drop", Status::Dropped),
        ] {
            let cli = parse(&[verb, "a"]).unwrap();
            let (op, _) = build(&cli).unwrap();
            let Op::SetStatus { status, .. } = op else {
                panic!("expected SetStatus")
            };
            assert_eq!(status, expected, "{verb}");
        }
    }

    #[test]
    fn listing_defaults_to_a_limit_high_enough_for_one_call() {
        // Most graphs fit under it, so the common case is a single invocation.
        let cli = parse(&["list"]).unwrap();
        let (op, _) = build(&cli).unwrap();
        let Op::List(filter) = op else {
            panic!("expected List")
        };
        assert_eq!(filter.limit, Some(100));
    }

    #[test]
    fn list_filters_reach_the_command_intact() {
        let cli = parse(&[
            "list",
            "--actionable",
            "--search",
            "deploy",
            "--status",
            "open",
            "--parent",
            "backend",
            "--limit",
            "5",
        ])
        .unwrap();
        let (op, limit) = build(&cli).unwrap();
        let Op::List(filter) = op else {
            panic!("expected List")
        };
        assert!(filter.actionable);
        assert_eq!(filter.search.as_deref(), Some("deploy"));
        assert_eq!(filter.status, vec![Status::Open]);
        assert_eq!(filter.parent, Some(Ref::new("backend")));
        assert_eq!(limit, Some(5));
    }

    #[test]
    fn an_unknown_status_value_is_refused_with_the_valid_ones() {
        let error = parse(&["list", "--status", "wat"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
        let text = error.to_string();
        assert!(text.contains("open"), "{text}");
    }

    #[test]
    fn the_home_view_says_what_this_is_and_where_it_lives() {
        let header = home_header();
        assert!(header.contains("dagdo:"), "{header}");
        assert!(header.contains("bin:"), "{header}");
    }

    #[test]
    fn a_home_directory_is_collapsed_rather_than_spelled_out() {
        // Shorter, and it keeps a username out of anything quoted back.
        let home = std::env::var("HOME").unwrap_or_default();
        if home.is_empty() {
            return;
        }
        let inside = std::path::PathBuf::from(&home).join("bin/dagdo");
        assert_eq!(collapse_home(&inside), "~/bin/dagdo");
    }

    #[test]
    fn global_flags_work_before_or_after_the_subcommand() {
        // Agents put them in either place; rejecting one spelling burns a turn.
        assert!(parse(&["--json", "list"]).unwrap().json);
        assert!(parse(&["list", "--json"]).unwrap().json);
    }
}
