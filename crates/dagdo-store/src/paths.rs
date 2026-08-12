//! Where the data file lives.
//!
//! Follows the [XDG Base Directory
//! spec](https://specifications.freedesktop.org/basedir-spec/latest/): data
//! belongs in `$XDG_DATA_HOME`, defaulting to `~/.local/share`. This holds on
//! macOS too — `~/Library/Application Support` is the platform convention, but
//! a tool that is also going to run on Linux is better off with one predictable
//! location than two.

use std::path::PathBuf;

/// Filename inside whichever directory is chosen.
pub const FILE_NAME: &str = "graph.json";

const APP_DIR: &str = "dagdo";

/// `$XDG_DATA_HOME/dagdo`, or `~/.local/share/dagdo`.
///
/// The spec says a relative `$XDG_DATA_HOME` must be ignored, so it is.
pub fn default_data_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("share"))
        })?;
    Some(base.join(APP_DIR))
}

/// Where to read and write, and how that was decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// An exact file, from `--file`.
    File(PathBuf),
    /// A directory holding [`FILE_NAME`], from `--data-dir` or the environment.
    Dir(PathBuf),
}

impl Location {
    pub fn file_path(&self) -> PathBuf {
        match self {
            Location::File(path) => path.clone(),
            Location::Dir(dir) => dir.join(FILE_NAME),
        }
    }

    /// Resolve from explicit choices, then the environment, then the XDG
    /// default. Returns `None` only when there is no `$HOME` to fall back on.
    ///
    /// Precedence runs most-specific first: a flag beats an environment
    /// variable, which beats the default.
    pub fn resolve(file: Option<PathBuf>, dir: Option<PathBuf>) -> Option<Self> {
        if let Some(path) = file {
            return Some(Location::File(path));
        }
        if let Some(dir) = dir {
            return Some(Location::Dir(dir));
        }
        if let Some(dir) = std::env::var_os("DAGDO_DATA_DIR")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
        {
            return Some(Location::Dir(dir));
        }
        default_data_dir().map(Location::Dir)
    }
}
