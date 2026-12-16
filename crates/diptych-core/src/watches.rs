//! Watching files and folders for a client. Each watching connection has its
//! own system watcher, so connections never disturb each other; the changes
//! under the paths it asked for are gathered for a moment and sent together.
//! Only paths are sent, never contents.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::event::{AccessKind, AccessMode, EventKindMask};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::Notify;

use crate::files;
use crate::protocol::error as code;
use crate::protocol::{RpcError, WatchEvent};

/// The most paths one connection may watch.
pub const MAX_PATHS: usize = 1000;
/// Changes kept for a client before it is told to read everything again.
const MAX_PENDING: usize = 10_000;
/// How long changes are gathered before they are sent.
const GATHER: Duration = Duration::from_millis(100);

/// A connection's watch. Dropping it stops watching.
pub struct Watch {
    _watcher: RecommendedWatcher,
    changes: Arc<Changes>,
}

/// What the client asked for, and what changed since it was last told.
pub struct Changes {
    roots: Vec<Root>,
    pending: Mutex<Pending>,
    wake: Notify,
}

#[derive(Default)]
struct Pending {
    paths: BTreeSet<PathBuf>,
    resync: bool,
}

struct Root {
    /// The path as the client named it, made absolute. Changes are reported
    /// under it.
    given: PathBuf,
    /// The same with links resolved: some systems report changes under it.
    real: Option<PathBuf>,
    scope: Scope,
    /// The folder the system watches for it.
    folder: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// A file: only it, watched through its folder so that replacing it, as
    /// editors and `file.write` do, is seen too.
    File,
    /// A folder and what is directly in it.
    Folder,
    /// A folder and everything inside it.
    Tree,
}

impl Watch {
    /// Starts watching absolute `paths`. It may take a while for a large tree.
    pub fn start(paths: &[PathBuf], recursive: bool) -> Result<Self, RpcError> {
        let roots = paths
            .iter()
            .map(|path| Root::new(path, recursive))
            .collect::<Result<Vec<_>, _>>()?;
        // One system watch per folder; none inside a folder watched at any depth.
        let mut plan: Vec<(PathBuf, bool)> = Vec::new();
        for root in &roots {
            let deep = root.scope == Scope::Tree;
            match plan.iter_mut().find(|(folder, _)| *folder == root.folder) {
                Some(entry) => entry.1 |= deep,
                None => plan.push((root.folder.clone(), deep)),
            }
        }
        let trees: Vec<PathBuf> = plan
            .iter()
            .filter(|(_, deep)| *deep)
            .map(|(folder, _)| folder.clone())
            .collect();
        plan.retain(|(folder, _)| !trees.iter().any(|t| folder != t && folder.starts_with(t)));

        let changes = Arc::new(Changes {
            roots,
            pending: Mutex::new(Pending::default()),
            wake: Notify::new(),
        });
        let sink = changes.clone();
        // Opening and reading files are not changes: a client that reads what
        // changed must not cause another change.
        let config = Config::default()
            .with_event_kinds(EventKindMask::CORE)
            .with_follow_symlinks(false);
        let mut watcher = RecommendedWatcher::new(move |event| sink.offer(event), config)
            .map_err(|e| RpcError::new(code::FILE_FAILED, format!("cannot watch files: {e}")))?;
        for (folder, deep) in &plan {
            let mode = if *deep {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            watcher
                .watch(folder, mode)
                .map_err(|e| watch_failed(folder, e))?;
        }
        Ok(Self {
            _watcher: watcher,
            changes,
        })
    }

    pub fn changes(&self) -> Arc<Changes> {
        self.changes.clone()
    }
}

impl Changes {
    /// Waits for changes, gathers them for a moment and returns them.
    pub async fn next(&self) -> WatchEvent {
        loop {
            self.wake.notified().await;
            tokio::time::sleep(GATHER).await;
            let pending = std::mem::take(&mut *self.pending.lock().unwrap());
            if pending.resync {
                return WatchEvent::Resync;
            }
            if !pending.paths.is_empty() {
                let paths = pending
                    .paths
                    .into_iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                return WatchEvent::Changed { paths };
            }
        }
    }

    /// Called by the system watcher, on its own thread.
    fn offer(&self, event: notify::Result<notify::Event>) {
        let event = match event {
            Ok(event) if !event.need_rescan() => event,
            // The system lost track, or watching failed: start over.
            _ => return self.resync(),
        };
        if let EventKind::Access(kind) = event.kind
            && kind != AccessKind::Close(AccessMode::Write)
        {
            return;
        }
        let found: Vec<PathBuf> = event
            .paths
            .iter()
            .flat_map(|path| self.roots.iter().filter_map(|root| root.reported(path)))
            .collect();
        if found.is_empty() {
            return;
        }
        {
            let mut pending = self.pending.lock().unwrap();
            if !pending.resync {
                pending.paths.extend(found);
                if pending.paths.len() > MAX_PENDING {
                    pending.paths.clear();
                    pending.resync = true;
                }
            }
        }
        self.wake.notify_one();
    }

    fn resync(&self) {
        {
            let mut pending = self.pending.lock().unwrap();
            pending.paths.clear();
            pending.resync = true;
        }
        self.wake.notify_one();
    }
}

impl Root {
    fn new(path: &Path, recursive: bool) -> Result<Self, RpcError> {
        match fs::metadata(path) {
            Ok(meta) if meta.is_dir() => Ok(Self {
                given: path.to_owned(),
                real: fs::canonicalize(path).ok(),
                scope: if recursive {
                    Scope::Tree
                } else {
                    Scope::Folder
                },
                folder: path.to_owned(),
            }),
            Ok(_) => Self::file(path),
            // A file that is not there yet is watched for.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::file(path),
            Err(e) => Err(files::failed(path, "watch", e)),
        }
    }

    fn file(path: &Path) -> Result<Self, RpcError> {
        let missing = || {
            RpcError::new(
                code::NOT_FOUND,
                format!("no folder holds {}", path.display()),
            )
        };
        let folder = path.parent().filter(|f| !f.as_os_str().is_empty());
        let (Some(folder), Some(name)) = (folder, path.file_name()) else {
            return Err(missing());
        };
        if !fs::metadata(folder).is_ok_and(|m| m.is_dir()) {
            return Err(missing());
        }
        Ok(Self {
            given: path.to_owned(),
            real: fs::canonicalize(folder).ok().map(|f| f.join(name)),
            scope: Scope::File,
            folder: folder.to_owned(),
        })
    }

    /// The path to report for a change at `path`, if this root covers it.
    fn reported(&self, path: &Path) -> Option<PathBuf> {
        let rel = path
            .strip_prefix(&self.given)
            .ok()
            .or_else(|| path.strip_prefix(self.real.as_ref()?).ok())?;
        let depth = rel.components().count();
        let covered = match self.scope {
            Scope::File => depth == 0,
            Scope::Folder => depth <= 1,
            Scope::Tree => true,
        };
        covered.then(|| {
            if depth == 0 {
                self.given.clone()
            } else {
                self.given.join(rel)
            }
        })
    }
}

fn watch_failed(folder: &Path, e: notify::Error) -> RpcError {
    match e.kind {
        notify::ErrorKind::PathNotFound => RpcError::new(
            code::NOT_FOUND,
            format!("nothing is at {}", folder.display()),
        ),
        notify::ErrorKind::Io(e) => files::failed(folder, "watch", e),
        notify::ErrorKind::MaxFilesWatch => RpcError::new(
            code::FILE_FAILED,
            format!(
                "the system cannot watch more folders than it does, so {} is not watched; \
                 watch fewer folders{}",
                folder.display(),
                if cfg!(target_os = "linux") {
                    ", or raise fs.inotify.max_user_watches"
                } else {
                    ""
                }
            ),
        ),
        _ => RpcError::new(
            code::FILE_FAILED,
            format!("cannot watch {}: {e}", folder.display()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(given: &str, real: Option<&str>, scope: Scope) -> Root {
        Root {
            given: PathBuf::from(given),
            real: real.map(PathBuf::from),
            scope,
            folder: PathBuf::new(),
        }
    }

    #[test]
    fn roots_cover_what_they_should() {
        let reported = |root: &Root, path: &str| {
            root.reported(Path::new(path))
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        };
        let file = root("/w/a.txt", None, Scope::File);
        assert_eq!(reported(&file, "/w/a.txt").as_deref(), Some("/w/a.txt"));
        assert_eq!(reported(&file, "/w/a.txt.partial"), None);
        assert_eq!(reported(&file, "/w/b.txt"), None);

        let folder = root("/w", None, Scope::Folder);
        assert_eq!(reported(&folder, "/w").as_deref(), Some("/w"));
        assert_eq!(reported(&folder, "/w/sub").as_deref(), Some("/w/sub"));
        assert_eq!(reported(&folder, "/w/sub/deep.txt"), None);
        assert_eq!(reported(&folder, "/work"), None);

        let tree = root("/w", None, Scope::Tree);
        assert_eq!(
            reported(&tree, "/w/sub/deep.txt").as_deref(),
            Some("/w/sub/deep.txt")
        );

        // Changes reported under the real path come back under the given one.
        let linked = root("/var/w", Some("/private/var/w"), Scope::Tree);
        assert_eq!(
            reported(&linked, "/private/var/w/x/y").as_deref(),
            Some("/var/w/x/y")
        );
    }
}
