//! Run one Azure DevOps sync against a DAG-do graph.
//!
//!     dagdo-ado-sync --data-dir /tmp/try            # a scratch graph
//!     dagdo-ado-sync --dry-run                      # look, change nothing
//!     dagdo-ado-sync                                # your real graph
//!
//! A standalone binary for now so the whole path can be exercised before it is
//! wired to a keypress in the app.

use std::path::PathBuf;

use dagdo_ado::{Ado, CREDENTIAL, ENV_VARS};
use dagdo_config::Config;
use dagdo_creds::{FileStore, Origin, resolve};
use dagdo_store::Store as GraphStore;
use dagdo_sync::{Base, Integration, Policy, reconcile};

fn main() -> std::process::ExitCode {
    let mut data_dir: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut dry_run = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => data_dir = args.next().map(PathBuf::from),
            "--config" => config_path = args.next().map(PathBuf::from),
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                println!(
                    "dagdo-ado-sync [--data-dir DIR] [--config FILE] [--dry-run]\n\n\
                     Imports Azure DevOps work items into a DAG-do graph and pushes\n\
                     status changes back. Never creates or deletes work items."
                );
                return std::process::ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown option {other}");
                return std::process::ExitCode::from(2);
            }
        }
    }

    match run(data_dir, config_path, dry_run) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(
    data_dir: Option<PathBuf>,
    config_path: Option<PathBuf>,
    dry_run: bool,
) -> Result<(), String> {
    let config_path = config_path
        .or_else(Config::default_path)
        .ok_or("no HOME or XDG_CONFIG_HOME to find a config in")?;
    let config = Config::load(&config_path).map_err(|e| e.to_string())?;

    let integrations: Vec<_> = config.active_azure().cloned().collect();
    if integrations.is_empty() {
        return Err(format!(
            "no usable [[azure]] section in {}\n\nAdd one:\n{}",
            config_path.display(),
            SAMPLE
        ));
    }

    let graph_path = dagdo_store::Location::resolve(None, data_dir)
        .ok_or("no HOME or XDG_DATA_HOME to find a graph in")?
        .file_path();
    let store = GraphStore::new(&graph_path);
    let saved = store.load().map_err(|e| e.to_string())?;
    let (mut graph, view) = match saved {
        Some(s) => (s.graph, s.view),
        None => Default::default(),
    };
    println!("graph:  {} ({} tasks)", graph_path.display(), graph.len());

    // The same file the app's credentials pane writes, so the two agree about
    // what is configured however you got here.
    let credentials = FileStore::new(
        dagdo_creds::default_path().ok_or("no HOME or XDG_DATA_HOME to find credentials in")?,
    );
    let where_saved = credentials.path().display().to_string();
    let secret = resolve(&credentials, CREDENTIAL, ENV_VARS).ok_or_else(|| {
        format!(
            "no Azure DevOps token.\n  Set one of {ENV_VARS:?}, \
             or add it in the app with `k` — it lands in {where_saved}"
        )
    })?;
    match &secret.origin {
        Origin::Saved => println!("token:  {where_saved} ({})", secret.hint()),
        Origin::Environment(name) => println!("token:  {name} ({})", secret.hint()),
    }

    for azure in integrations {
        println!(
            "\n=== {}/{} under {} ===",
            azure.organization, azure.project, azure.area_path
        );

        let base_path = Base::path_beside(&graph_path, "ado");
        let mut base = Base::load(&base_path, "ado").map_err(|e| e.to_string())?;

        let ado = Ado::new(azure.clone(), &secret);
        let known: Vec<String> = base.items.keys().cloned().collect();
        let remote = ado.fetch(&known).map_err(|e| e.to_string())?;
        println!("fetched {} work items", remote.len());

        // Created before reconciling so imported work has somewhere to land.
        let parent = dagdo_config::ensure_path(&mut graph, &azure.parent);
        let report = reconcile(&mut graph, &mut base, &remote, parent, &Policy::default());

        println!("{}", report.summary());
        for warning in &report.warnings {
            println!("  ! {warning}");
        }

        if dry_run {
            println!("(dry run — nothing written, nothing pushed)");
            continue;
        }

        for (key, status) in &report.push {
            match ado.push_status(key, *status) {
                Ok(()) => println!("  pushed #{key} -> {status:?}"),
                Err(e) => println!("  ! could not push #{key}: {e}"),
            }
        }

        graph.validate().map_err(|e| format!("refusing to save: {e}"))?;
        store.save(&graph, &view).map_err(|e| e.to_string())?;
        base.save(&base_path).map_err(|e| e.to_string())?;
        println!("saved.");
    }

    Ok(())
}

const SAMPLE: &str = r#"
[[azure]]
organization = "ClearFracture"
project      = "Belvedere"
area_path    = 'Belvedere\Compilation Agent Team'
parent       = "Work / Compilation Agent"
"#;
