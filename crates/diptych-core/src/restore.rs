//! Terminals saved to disk, so they come back after the computer restarts.
//!
//! The server keeps `terminals.json` in the state folder up to date: every
//! terminal that runs, or waits to run again, with what a program in it asked
//! to run after a restart (see [`crate::resume`]). The file is private to the
//! user. Environment values and tokens are never saved.
//!
//! When the server starts with a fresh holder (after a restart of the
//! computer, or `server stop --all --keep`), terminals that ran the user's
//! shell start it again on their own. Every other terminal comes back waiting:
//! nothing runs until the user asks for it with `terminal.resume`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::paths::Paths;

const FILE: &str = "terminals.json";
const VERSION: u32 = 1;

/// What a program in a terminal asked to run after a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The process that asked. The record goes when it ends.
    pub owner: u32,
    /// When that process started, to tell it from a later one with the same id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_start: Option<u64>,
}

/// One terminal as saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub id: u32,
    pub argv: Vec<String>,
    /// It ran the user's shell, so it can start again on its own.
    #[serde(default)]
    pub shell: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<Record>,
    /// It came back after a restart and has not run again yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
}

#[derive(Serialize, Deserialize)]
struct SavedFile {
    version: u32,
    /// Records are only ever run as the user who accepted them.
    user: String,
    terminals: Vec<Saved>,
}

fn path(paths: &Paths) -> PathBuf {
    paths.home.join(FILE)
}

/// The saved terminals. A missing file means none; an unreadable one is moved
/// aside so it is not overwritten, and counts as none.
pub fn load(paths: &Paths) -> Vec<Saved> {
    let file = path(paths);
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            warn!("cannot read the saved terminals: {e}");
            return Vec::new();
        }
    };
    match serde_json::from_slice::<SavedFile>(&bytes) {
        Ok(saved) if saved.version == VERSION && saved.user == crate::platform::user_id() => {
            saved.terminals
        }
        Ok(_) => {
            warn!("the saved terminals belong to another user or version; not using them");
            Vec::new()
        }
        Err(_) => {
            let aside = paths.home.join(format!("{FILE}.unreadable-{}", now_secs()));
            warn!("the saved terminals cannot be read; moving the file aside");
            let _ = std::fs::rename(&file, aside);
            Vec::new()
        }
    }
}

/// Whether any terminal is saved, so that starting the server brings it back.
pub fn any(paths: &Paths) -> bool {
    !load(paths).is_empty()
}

/// Replaces the saved terminals, all at once.
pub fn save(paths: &Paths, terminals: &[Saved]) -> Result<()> {
    let file = path(paths);
    if terminals.is_empty() {
        return match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("cannot remove {}", file.display()))
            }
            _ => Ok(()),
        };
    }
    let json = serde_json::to_vec_pretty(&SavedFile {
        version: VERSION,
        user: crate::platform::user_id(),
        terminals: terminals.to_vec(),
    })?;
    let temp = paths.home.join(format!("{FILE}.new"));
    let mut options = std::fs::File::options();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options
        .open(&temp)
        .with_context(|| format!("cannot write {}", temp.display()))?;
    out.write_all(&json)?;
    out.sync_all()?;
    drop(out);
    std::fs::rename(&temp, &file).with_context(|| format!("cannot replace {}", file.display()))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(id: u32) -> Saved {
        Saved {
            id,
            argv: vec!["sh".into()],
            shell: true,
            cwd: Some("/tmp".into()),
            name: None,
            labels: BTreeMap::new(),
            cols: 80,
            rows: 24,
            created_at: 1,
            record: Some(Record {
                argv: vec!["vim".into(), "-S".into(), "x".into()],
                cwd: None,
                owner: 42,
                owner_start: Some(7),
            }),
            waiting: false,
        }
    }

    #[test]
    fn terminals_are_saved_and_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path()).unwrap();
        assert!(load(&paths).is_empty());
        save(&paths, &[saved(1), saved(3)]).unwrap();
        assert_eq!(load(&paths), [saved(1), saved(3)]);
        assert!(any(&paths));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path(&paths))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        save(&paths, &[]).unwrap();
        assert!(!path(&paths).exists());
        assert!(!any(&paths));
    }

    #[test]
    fn an_unreadable_file_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path()).unwrap();
        std::fs::write(path(&paths), b"{ not json").unwrap();
        assert!(load(&paths).is_empty());
        assert!(!path(&paths).exists());
        let aside = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("terminals.json.unreadable-")
            });
        assert!(aside);
    }

    #[test]
    fn another_users_file_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path()).unwrap();
        let json =
            serde_json::json!({"version": 1, "user": "someone-else", "terminals": [saved(1)]});
        std::fs::write(path(&paths), json.to_string()).unwrap();
        assert!(load(&paths).is_empty());
    }
}
