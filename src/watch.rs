use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use crate::db::DbState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastSeen {
    Unset,
    Unavailable,
    Stamp(FileStamp),
}

#[derive(Debug)]
pub struct DbWatcher {
    path: PathBuf,
    state: Arc<DbState>,
    last_seen: Mutex<LastSeen>,
}

impl DbWatcher {
    pub fn new(path: impl Into<PathBuf>, state: impl Into<Arc<DbState>>) -> Self {
        let path = path.into();
        let last_seen = match file_stamp(&path) {
            Ok(stamp) => LastSeen::Stamp(stamp),
            Err(_) => LastSeen::Unset,
        };

        Self {
            path,
            state: state.into(),
            last_seen: Mutex::new(last_seen),
        }
    }

    pub fn check(&self) {
        let mut last_seen = self
            .last_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let before = match file_stamp(&self.path) {
            Ok(stamp) => stamp,
            Err(error) => {
                if *last_seen != LastSeen::Unavailable {
                    report_reload_error(&error);
                    *last_seen = LastSeen::Unavailable;
                }
                return;
            }
        };

        if matches!(*last_seen, LastSeen::Stamp(previous) if previous == before) {
            return;
        }

        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) => {
                if file_stamp(&self.path).ok() == Some(before) {
                    report_reload_error(&error);
                    *last_seen = LastSeen::Stamp(before);
                }
                return;
            }
        };

        if file_stamp(&self.path).ok() != Some(before) {
            return;
        }

        if let Err(error) = self.state.try_replace_from_bytes(&bytes) {
            report_reload_error(&error);
        }

        *last_seen = LastSeen::Stamp(before);
    }

    pub fn state(&self) -> &DbState {
        self.state.as_ref()
    }
}

fn file_stamp(path: &Path) -> std::io::Result<FileStamp> {
    let metadata = fs::metadata(path)?;
    Ok(FileStamp {
        modified: metadata.modified()?,
        len: metadata.len(),
    })
}

fn report_reload_error(error: &impl std::fmt::Display) {
    eprintln!("mockharbor: watch reload failed: {error}");
}
