//! Atomic TOML/JSON persistence and platform-specific directory resolution.

use crate::model::{Config, RuntimeState};
use directories::BaseDirs;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;

const APP_DIR_NAME: &str = "steam-status-scheduler";
const CONFIG_FILE_NAME: &str = "config.toml";
const CONFIG_BACKUP_FILE_NAME: &str = "config.toml.bak";
const STATE_FILE_NAME: &str = "state.json";
const LOG_FILE_NAME: &str = "app.log";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("failed to resolve standard user directories")]
    NoBaseDirs,

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to parse config TOML at {path}: {source}")]
    ConfigDeserialize {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },

    #[error("failed to serialize config TOML: {0}")]
    ConfigSerialize(#[from] toml::ser::Error),

    #[error("failed to parse state JSON at {path}: {source}")]
    StateDeserialize {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("failed to serialize state JSON: {0}")]
    StateSerialize(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl AppPaths {
    /// Resolves `%APPDATA%\steam-status-scheduler` and `%LOCALAPPDATA%\steam-status-scheduler`
    /// on Windows (and XDG equivalents on Linux/macOS).
    pub fn resolve() -> Result<Self, StorageError> {
        let base = BaseDirs::new().ok_or(StorageError::NoBaseDirs)?;
        Ok(Self {
            config_dir: base.config_dir().join(APP_DIR_NAME),
            data_dir: base.data_local_dir().join(APP_DIR_NAME),
        })
    }

    #[cfg(test)]
    pub fn from_dirs(config_dir: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            config_dir,
            data_dir,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join(CONFIG_FILE_NAME)
    }

    pub fn config_backup_file(&self) -> PathBuf {
        self.config_dir.join(CONFIG_BACKUP_FILE_NAME)
    }

    pub fn state_file(&self) -> PathBuf {
        self.data_dir.join(STATE_FILE_NAME)
    }

    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join(LOG_FILE_NAME)
    }

    pub fn load_config(&self) -> Result<Option<Config>, StorageError> {
        let path = self.config_file();
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StorageError::Io { path, source }),
        };

        let config = toml::from_str(&raw).map_err(|source| StorageError::ConfigDeserialize {
            path,
            source: Box::new(source),
        })?;
        Ok(Some(config))
    }

    /// Loads `config.toml` if present; otherwise writes `Config::default_sample()` atomically
    /// and returns `(config, true)`.
    pub fn load_or_create_config(&self) -> Result<(Config, bool), StorageError> {
        if let Some(config) = self.load_config()? {
            return Ok((config, false));
        }

        let sample = Config::default_sample();
        self.save_config(&sample)?;
        Ok((sample, true))
    }

    /// Backs up an existing `config.toml` to `config.toml.bak` (best-effort) and writes
    /// `Config::default_sample()` atomically. Returns `(sample_config, backed_up)`.
    pub fn reset_config_to_default(&self) -> Result<(Config, bool), StorageError> {
        let config_path = self.config_file();
        let backed_up = if config_path.exists() {
            fs::copy(&config_path, self.config_backup_file()).is_ok()
        } else {
            false
        };

        let sample = Config::default_sample();
        self.save_config(&sample)?;
        Ok((sample, backed_up))
    }

    pub fn save_config(&self, config: &Config) -> Result<(), StorageError> {
        let serialized = toml::to_string_pretty(config)?;
        write_atomic(&self.config_file(), serialized.as_bytes())
    }

    pub fn load_state(&self) -> Result<RuntimeState, StorageError> {
        let path = self.state_file();
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(RuntimeState::default());
            }
            Err(source) => return Err(StorageError::Io { path, source }),
        };

        serde_json::from_str(&raw).map_err(|source| StorageError::StateDeserialize { path, source })
    }

    pub fn save_state(&self, state: &RuntimeState) -> Result<(), StorageError> {
        let serialized = serde_json::to_string_pretty(state)?;
        write_atomic(&self.state_file(), serialized.as_bytes())
    }
}

/// Writes `contents` to a unique sibling temporary file, flushes it to disk, closes the file
/// handle (required on Windows prior to rename), and atomically replaces `target`.
/// Retries briefly on transient Windows sharing/AV-scanner lock errors.
fn write_atomic(target: &Path, contents: &[u8]) -> Result<(), StorageError> {
    let parent = target.parent().ok_or_else(|| StorageError::Io {
        path: target.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidInput, "target path has no parent"),
    })?;

    fs::create_dir_all(parent).map_err(|source| StorageError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(StorageError::Io {
            path: tmp_path,
            source,
        });
    }

    let mut last_err = None;
    for attempt in 0..4 {
        match fs::rename(&tmp_path, target) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let retryable = err.kind() == io::ErrorKind::PermissionDenied
                    || matches!(err.raw_os_error(), Some(5 | 32));
                last_err = Some(err);
                if retryable && attempt < 3 {
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }
                break;
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err(StorageError::Io {
        path: target.to_path_buf(),
        source: last_err.expect("rename loop exited without error"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Rule, Status, Weekday};
    use chrono::NaiveDate;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "steam_sched_test_{label}_{}_{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn config_roundtrip_and_overwrite() {
        let tmp = TestDir::new("config");
        let paths = AppPaths::from_dirs(tmp.0.join("roaming"), tmp.0.join("local"));

        assert_eq!(paths.load_config().unwrap(), None);

        let (sample, created) = paths.load_or_create_config().unwrap();
        assert!(created);
        assert_eq!(sample, Config::default_sample());

        let (reloaded, created_again) = paths.load_or_create_config().unwrap();
        assert!(!created_again);
        assert_eq!(reloaded, sample);

        let updated = Config {
            rules: vec![Rule {
                enabled: true,
                at: "08:30".to_string(),
                status: Status::Away,
                days: vec![Weekday::Sat, Weekday::Sun],
            }],
            ..Config::default()
        };
        paths.save_config(&updated).unwrap();
        assert_eq!(paths.load_config().unwrap(), Some(updated));
    }

    #[test]
    fn state_roundtrip_defaults_when_missing() {
        let tmp = TestDir::new("state");
        let paths = AppPaths::from_dirs(tmp.0.join("roaming"), tmp.0.join("local"));

        assert_eq!(paths.load_state().unwrap(), RuntimeState::default());

        let state = RuntimeState {
            last_steam_pid: Some(4242),
            last_applied_occurrence: Some("2026-12-03T03:00".to_string()),
            last_applied_status: Some(Status::Invisible),
            paused_until: Some(
                NaiveDate::from_ymd_opt(2026, 12, 3)
                    .unwrap()
                    .and_hms_opt(15, 30, 0)
                    .unwrap(),
            ),
            paused_indefinitely: false,
            skipped_occurrence: Some("2026-12-03T17:00".to_string()),
        };
        paths.save_state(&state).unwrap();
        assert_eq!(paths.load_state().unwrap(), state);
    }

    #[test]
    fn reset_config_backs_up_broken_file_and_writes_sample() {
        let tmp = TestDir::new("reset");
        let paths = AppPaths::from_dirs(tmp.0.join("roaming"), tmp.0.join("local"));

        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(paths.config_file(), "[[rules]\nbroken = true").unwrap();
        assert!(paths.load_config().is_err());

        let (sample, backed_up) = paths.reset_config_to_default().unwrap();
        assert!(backed_up);
        assert_eq!(sample, Config::default_sample());
        assert_eq!(paths.load_config().unwrap(), Some(sample));
        assert_eq!(
            fs::read_to_string(paths.config_backup_file()).unwrap(),
            "[[rules]\nbroken = true"
        );
    }
}
