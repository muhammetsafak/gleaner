//! Platform directories for config and data.
//!
//! The defaults come from the `directories` crate (XDG on Linux, Application Support on
//! macOS, Roaming/Local AppData on Windows). `GLEANER_CONFIG_DIR` and `GLEANER_DATA_DIR`
//! override them, which is what tests and the QA environment use.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;

use crate::error::{Error, Result};

/// Environment variable overriding the config directory.
pub const CONFIG_DIR_ENV: &str = "GLEANER_CONFIG_DIR";
/// Environment variable overriding the data directory.
pub const DATA_DIR_ENV: &str = "GLEANER_DATA_DIR";

const CONFIG_FILE_NAME: &str = "config.toml";
const DATABASE_FILE_NAME: &str = "gleaner.sqlite";

/// Resolved locations of Gleaner's on-disk state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    config_dir: PathBuf,
    data_dir: PathBuf,
}

impl AppPaths {
    /// Resolves the directories from the process environment and platform defaults.
    pub fn discover() -> Result<Self> {
        Self::discover_with(|key| std::env::var_os(key))
    }

    /// Like [`AppPaths::discover`], with an injectable environment lookup.
    pub fn discover_with(env: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let config_override = non_empty(env(CONFIG_DIR_ENV));
        let data_override = non_empty(env(DATA_DIR_ENV));

        if let (Some(config_dir), Some(data_dir)) = (&config_override, &data_override) {
            return Ok(Self::from_dirs(config_dir, data_dir));
        }

        let dirs = ProjectDirs::from("dev", "gleaner", "Gleaner")
            .ok_or_else(|| Error::Paths("no home directory could be determined".to_owned()))?;
        Ok(Self {
            config_dir: config_override.unwrap_or_else(|| dirs.config_dir().to_path_buf()),
            data_dir: data_override.unwrap_or_else(|| dirs.data_local_dir().to_path_buf()),
        })
    }

    /// Builds paths from explicit directories.
    pub fn from_dirs(config_dir: impl AsRef<Path>, data_dir: impl AsRef<Path>) -> Self {
        Self {
            config_dir: config_dir.as_ref().to_path_buf(),
            data_dir: data_dir.as_ref().to_path_buf(),
        }
    }

    /// Directory holding `config.toml`.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Directory holding the database and other runtime data.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Path of the TOML config file (may not exist yet).
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join(CONFIG_FILE_NAME)
    }

    /// Path of the SQLite database file (may not exist yet).
    pub fn database_file(&self) -> PathBuf {
        self.data_dir.join(DATABASE_FILE_NAME)
    }

    /// Creates the config and data directories if they are missing.
    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [&self.config_dir, &self.data_dir] {
            std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        Ok(())
    }
}

fn non_empty(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|v| !v.is_empty()).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_overrides_win_over_platform_defaults() {
        let paths = AppPaths::discover_with(|key| match key {
            CONFIG_DIR_ENV => Some(OsString::from("cfg-root")),
            DATA_DIR_ENV => Some(OsString::from("data-root")),
            _ => None,
        })
        .expect("paths");

        assert_eq!(paths.config_dir(), Path::new("cfg-root"));
        assert_eq!(paths.data_dir(), Path::new("data-root"));
        assert_eq!(
            paths.config_file(),
            Path::new("cfg-root").join("config.toml")
        );
        assert_eq!(
            paths.database_file(),
            Path::new("data-root").join("gleaner.sqlite")
        );
    }

    #[test]
    fn empty_override_is_ignored() {
        let paths = AppPaths::discover_with(|key| match key {
            CONFIG_DIR_ENV => Some(OsString::new()),
            _ => None,
        })
        .expect("paths");

        assert!(!paths.config_dir().as_os_str().is_empty());
        assert!(!paths.data_dir().as_os_str().is_empty());
    }

    #[test]
    fn ensure_dirs_creates_both_directories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = AppPaths::from_dirs(tmp.path().join("a/config"), tmp.path().join("b/data"));
        paths.ensure_dirs().expect("ensure");
        assert!(paths.config_dir().is_dir());
        assert!(paths.data_dir().is_dir());
    }
}
