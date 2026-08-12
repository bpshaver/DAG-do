//! Startup options.
//!
//! Hand-parsed rather than pulling in an argument crate: there are four flags,
//! and none of them need subcommands or value validation.

use std::path::PathBuf;

pub const USAGE: &str = "\
DAG-do — a dependency-graph task manager

USAGE:
    dagdo-app [OPTIONS]
    cat tasks.md | dagdo-app        import, or forward to a running window

OPTIONS:
    --config <PATH>     integrations config (default ~/.config/dagdo/config.toml)
    --file <PATH>       read and write this exact file
    --data-dir <DIR>    keep graph.json in this directory
    --demo              start from the demo graph instead of your data
    --no-save           never write to disk (scratch session)
    -h, --help          show this

Without --file or --data-dir, DAGDO_DATA_DIR is used if set, otherwise
$XDG_DATA_HOME/dagdo (default ~/.local/share/dagdo).
";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Options {
    pub config: Option<PathBuf>,
    pub file: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub demo: bool,
    pub no_save: bool,
    pub help: bool,
}

#[derive(Debug, PartialEq)]
pub struct BadUsage(pub String);

pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Options, BadUsage> {
    let mut options = Options::default();
    let mut args = args.into_iter();

    while let Some(arg) = args.next() {
        let mut take_value = |flag: &str| {
            args.next()
                .ok_or_else(|| BadUsage(format!("{flag} needs a path")))
        };
        match arg.as_str() {
            "--config" => options.config = Some(take_value("--config")?.into()),
            "--file" => options.file = Some(take_value("--file")?.into()),
            "--data-dir" => options.data_dir = Some(take_value("--data-dir")?.into()),
            "--demo" => options.demo = true,
            "--no-save" => options.no_save = true,
            "-h" | "--help" => options.help = true,
            // Accept `--flag=value` too, since it is the form people reach for.
            other => match other.split_once('=') {
                Some(("--config", value)) => options.config = Some(value.into()),
                Some(("--file", value)) => options.file = Some(value.into()),
                Some(("--data-dir", value)) => options.data_dir = Some(value.into()),
                _ => return Err(BadUsage(format!("unknown option {other}"))),
            },
        }
    }

    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Options, BadUsage> {
        parse(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn no_arguments_means_all_defaults() {
        assert_eq!(parse_args(&[]).unwrap(), Options::default());
    }

    #[test]
    fn paths_are_read_in_both_spellings() {
        let spaced = parse_args(&["--data-dir", "/tmp/x"]).unwrap();
        let equals = parse_args(&["--data-dir=/tmp/x"]).unwrap();
        assert_eq!(spaced, equals);
        assert_eq!(spaced.data_dir, Some("/tmp/x".into()));
    }

    #[test]
    fn flags_combine() {
        let options = parse_args(&["--demo", "--no-save", "--file", "/tmp/a.json"]).unwrap();
        assert!(options.demo && options.no_save);
        assert_eq!(options.file, Some("/tmp/a.json".into()));
    }

    #[test]
    fn a_path_flag_without_a_path_is_an_error() {
        assert!(parse_args(&["--file"]).is_err());
    }

    #[test]
    fn unknown_options_are_refused_rather_than_ignored() {
        // Silently ignoring a typo'd flag is how people lose data to the wrong
        // default location.
        assert!(parse_args(&["--flie", "/tmp/a"]).is_err());
    }
}
