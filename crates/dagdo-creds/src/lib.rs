//! Credentials for integrations.
//!
//! Entered in the app and kept in a file the app owns, not in the OS keystore.
//!
//! The keystore was the first choice and it was the wrong one. macOS ties a
//! keychain item to the exact binary that created it, so every rebuild — and
//! this app is rebuilt constantly — produced a new identity the item did not
//! recognise, and the OS asked for the login password on startup, on every
//! sync, and again on quit. A prompt that frequent trains people to type their
//! password into whatever asks, which is worse for security than the file it was
//! protecting against.
//!
//! So: a plain file, `0600`, that only this app writes. That is the same
//! protection `~/.ssh/id_rsa` and `~/.aws/credentials` rely on. It is readable
//! by anything already running as you — but so is the keychain once unlocked,
//! and unlike the keychain it never interrupts.
//!
//! It also solves the problem an environment variable does not. An app launched
//! from the Dock inherits none of your shell, so `CF_AZURE_DEVOPS_PAT` is
//! invisible to it — the same trap that made the data directory diverge between
//! terminal and Dock launches. A file is reachable either way, and an
//! environment variable is still honoured as a fallback so an existing shell
//! setup keeps working with nothing to re-enter.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum CredError {
    #[error("could not read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not save to {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path} is not valid TOML: {source}")]
    Malformed {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

/// Where a secret in use actually came from.
///
/// Surfaced in the UI: "it works in my terminal but not from the Dock" is
/// exactly the confusion this prevents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// Entered in the app and written to its credentials file.
    Saved,
    /// Inherited from the environment, naming the variable.
    Environment(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Secret {
    pub value: String,
    pub origin: Origin,
}

impl Secret {
    /// Enough to recognise a token without revealing it.
    pub fn hint(&self) -> String {
        let visible: String = self.value.chars().rev().take(4).collect();
        let visible: String = visible.chars().rev().collect();
        format!("{} chars, ending {visible}", self.value.len())
    }
}

/// Somewhere secrets can be kept. A trait so the resolution rules can be tested
/// without touching a real keystore, and so a headless build can opt out.
pub trait Store {
    fn get(&self, account: &str) -> Option<String>;
    fn set(&self, account: &str, secret: &str) -> Result<(), CredError>;
    fn delete(&self, account: &str) -> Result<(), CredError>;
}

/// Find the secret for an account: what was saved in the app first, then the
/// environment.
///
/// Saved wins deliberately. Preferring the environment would make the app
/// behave differently depending on how it was started, which is the failure
/// this whole module exists to avoid.
pub fn resolve(store: &dyn Store, account: &str, env_vars: &[&str]) -> Option<Secret> {
    if let Some(value) = store.get(account).filter(|v| !v.trim().is_empty()) {
        return Some(Secret {
            value,
            origin: Origin::Saved,
        });
    }
    for name in env_vars {
        if let Some(value) = std::env::var(name).ok().filter(|v| !v.trim().is_empty()) {
            return Some(Secret {
                value,
                origin: Origin::Environment((*name).to_string()),
            });
        }
    }
    None
}

/// Where the credentials file lives: `$XDG_DATA_HOME/dagdo/credentials.toml`,
/// or `~/.local/share/dagdo/credentials.toml`.
///
/// Data rather than config, and deliberately not beside `config.toml`: that
/// file is meant to be readable, shareable and checked into a dotfiles repo,
/// and a token has no business travelling with it.
///
/// Fixed rather than following `--file`, because a token belongs to you and not
/// to a particular graph.
#[cfg(not(target_arch = "wasm32"))]
pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("share"))
        })?;
    Some(base.join("dagdo").join("credentials.toml"))
}

/// The credentials file: a flat `account = "secret"` table.
///
/// TOML because the rest of the app's settings already are, and because a
/// person who needs to fix something by hand can.
#[cfg(not(target_arch = "wasm32"))]
pub struct FileStore {
    path: PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
impl FileStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<BTreeMap<String, String>, CredError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            // Nothing saved yet is the normal state before the pane is used.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(source) => {
                return Err(CredError::Read {
                    path: self.path.clone(),
                    source,
                });
            }
        };
        toml::from_str(&text).map_err(|source| CredError::Malformed {
            path: self.path.clone(),
            source,
        })
    }

    /// Write the table back, owner-readable only.
    ///
    /// Through a temporary file so an interrupted write cannot leave a
    /// half-written token behind, and the permissions are set on the temporary
    /// file *before* the secret goes into it — creating it world-readable and
    /// tightening afterwards would leave a window where it was not.
    fn write(&self, entries: &BTreeMap<String, String>) -> Result<(), CredError> {
        let failed = |source| CredError::Write {
            path: self.path.clone(),
            source,
        };

        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(failed)?;
        }
        let text = toml::to_string_pretty(entries).unwrap_or_default();
        let temporary = self.path.with_extension("toml.tmp");

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        {
            use std::io::Write;
            let mut file = options.open(&temporary).map_err(failed)?;
            file.write_all(text.as_bytes()).map_err(failed)?;
            file.sync_all().map_err(failed)?;
        }
        std::fs::rename(&temporary, &self.path).map_err(failed)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Store for FileStore {
    fn get(&self, account: &str) -> Option<String> {
        self.read().ok()?.get(account).cloned()
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), CredError> {
        let mut entries = self.read()?;
        entries.insert(account.to_string(), secret.to_string());
        self.write(&entries)
    }

    fn delete(&self, account: &str) -> Result<(), CredError> {
        let mut entries = self.read()?;
        // Deleting something that was never there is the outcome asked for.
        if entries.remove(account).is_none() {
            return Ok(());
        }
        self.write(&entries)
    }
}

/// An in-memory store, for tests and for `--no-save` style runs where nothing
/// should be persisted.
#[derive(Default)]
pub struct Memory {
    entries: Mutex<BTreeMap<String, String>>,
}

impl Store for Memory {
    fn get(&self, account: &str) -> Option<String> {
        self.entries.lock().ok()?.get(account).cloned()
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), CredError> {
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(account.to_string(), secret.to_string());
        }
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), CredError> {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(account);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEVER_SET: &str = "DAGDO_TEST_VAR_THAT_IS_NOT_SET";

    #[test]
    fn a_saved_secret_is_found() {
        let store = Memory::default();
        store.set("azure", "tok").unwrap();

        let found = resolve(&store, "azure", &[NEVER_SET]).unwrap();
        assert_eq!(found.value, "tok");
        assert_eq!(found.origin, Origin::Saved);
    }

    #[test]
    fn nothing_anywhere_resolves_to_nothing() {
        assert!(resolve(&Memory::default(), "azure", &[NEVER_SET]).is_none());
    }

    #[test]
    fn a_blank_saved_value_does_not_count_as_set() {
        // Clearing the field in the UI should fall through, not authenticate
        // with an empty string and produce a baffling 401.
        let store = Memory::default();
        store.set("azure", "   ").unwrap();
        assert!(resolve(&store, "azure", &[NEVER_SET]).is_none());
    }

    #[test]
    fn deleting_removes_it() {
        let store = Memory::default();
        store.set("azure", "tok").unwrap();
        store.delete("azure").unwrap();
        assert!(resolve(&store, "azure", &[NEVER_SET]).is_none());
    }

    #[test]
    fn deleting_something_absent_is_not_an_error() {
        assert!(Memory::default().delete("azure").is_ok());
    }

    #[test]
    fn the_hint_identifies_a_token_without_disclosing_it() {
        let secret = Secret {
            value: "abcdefghijklmnop".into(),
            origin: Origin::Saved,
        };
        let hint = secret.hint();
        assert!(hint.contains("16 chars"));
        assert!(hint.ends_with("mnop"));
        assert!(!hint.contains("abcdefghij"), "the body must not appear: {hint}");
    }

    #[test]
    fn an_environment_variable_is_honoured_when_nothing_is_saved() {
        // Keeps an existing shell setup working with nothing to re-enter.
        // SAFETY: single-threaded test, and the variable is scoped to this test.
        let name = "DAGDO_TEST_PAT_ENV_FALLBACK";
        unsafe { std::env::set_var(name, "from-shell") };

        let found = resolve(&Memory::default(), "azure", &[name]).unwrap();
        assert_eq!(found.value, "from-shell");
        assert_eq!(found.origin, Origin::Environment(name.to_string()));

        unsafe { std::env::remove_var(name) };
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod file_store {
        use super::*;

        fn store() -> (tempfile::TempDir, FileStore) {
            let dir = tempfile::tempdir().unwrap();
            let store = FileStore::new(dir.path().join("nested").join("credentials.toml"));
            (dir, store)
        }

        #[test]
        fn a_secret_survives_being_written_and_read_back() {
            let (_dir, store) = store();
            store.set("azure-devops", "tok").unwrap();
            assert_eq!(store.get("azure-devops").as_deref(), Some("tok"));
        }

        #[test]
        fn a_missing_file_reads_as_nothing_saved_rather_than_an_error() {
            // The state before the pane has ever been used, and by far the most
            // common one. It must not look like a failure.
            let (_dir, store) = store();
            assert_eq!(store.get("azure-devops"), None);
            assert!(!store.path().exists(), "and nothing is created by reading");
        }

        #[test]
        fn accounts_do_not_overwrite_each_other() {
            // One file holds every integration's token, so a second save must
            // merge rather than replace.
            let (_dir, store) = store();
            store.set("azure-devops", "a").unwrap();
            store.set("github", "b").unwrap();

            assert_eq!(store.get("azure-devops").as_deref(), Some("a"));
            assert_eq!(store.get("github").as_deref(), Some("b"));
        }

        #[test]
        fn deleting_leaves_the_others_alone() {
            let (_dir, store) = store();
            store.set("azure-devops", "a").unwrap();
            store.set("github", "b").unwrap();
            store.delete("azure-devops").unwrap();

            assert_eq!(store.get("azure-devops"), None);
            assert_eq!(store.get("github").as_deref(), Some("b"));
        }

        #[test]
        fn deleting_from_a_file_that_does_not_exist_writes_nothing() {
            let (_dir, store) = store();
            assert!(store.delete("azure-devops").is_ok());
            assert!(!store.path().exists());
        }

        #[cfg(unix)]
        #[test]
        fn the_file_is_readable_only_by_its_owner() {
            // The whole basis for keeping a token here rather than in a
            // keystore. If this slips, the trade-off stops being defensible.
            use std::os::unix::fs::PermissionsExt;
            let (_dir, store) = store();
            store.set("azure-devops", "tok").unwrap();

            let mode = std::fs::metadata(store.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "got {:o}", mode & 0o777);
        }

        #[test]
        fn no_temporary_file_is_left_behind() {
            // It would hold a copy of the token, and nothing would ever clean it.
            let (dir, store) = store();
            store.set("azure-devops", "tok").unwrap();

            let strays: Vec<_> = std::fs::read_dir(dir.path().join("nested"))
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".tmp"))
                .collect();
            assert!(strays.is_empty(), "{strays:?}");
        }

        #[test]
        fn a_corrupt_file_reads_as_nothing_rather_than_panicking() {
            let (_dir, store) = store();
            std::fs::create_dir_all(store.path().parent().unwrap()).unwrap();
            std::fs::write(store.path(), "this is not toml = = =").unwrap();
            assert_eq!(store.get("azure-devops"), None);
        }
    }

    #[test]
    fn a_saved_secret_beats_the_environment() {
        // Otherwise the app would behave differently depending on whether it was
        // started from a terminal or the Dock — which is the whole problem.
        let name = "DAGDO_TEST_PAT_PRECEDENCE";
        unsafe { std::env::set_var(name, "from-shell") };

        let store = Memory::default();
        store.set("azure", "from-app").unwrap();

        let found = resolve(&store, "azure", &[name]).unwrap();
        assert_eq!(found.value, "from-app");
        assert_eq!(found.origin, Origin::Saved);

        unsafe { std::env::remove_var(name) };
    }
}
