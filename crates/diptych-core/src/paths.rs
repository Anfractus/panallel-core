//! Where diptych-core keeps its files and how its processes find each other.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Overrides the state folder. Tests use it to run isolated servers.
pub const HOME_ENV: &str = "DIPTYCH_CORE_HOME";
/// Tells a program in a terminal which terminal it is in.
pub const TERMINAL_ID_ENV: &str = "DIPTYCH_CORE_TERMINAL_ID";

#[derive(Clone, Debug)]
pub struct Paths {
    /// The state folder: logs, locks, sockets and binary copies.
    pub home: PathBuf,
}

impl Paths {
    /// The state folder from `DIPTYCH_CORE_HOME`, or the platform default.
    pub fn resolve() -> Result<Self> {
        let home = match std::env::var_os(HOME_ENV) {
            Some(home) if !home.is_empty() => PathBuf::from(home),
            _ => default_home()?,
        };
        Self::with_home(home)
    }

    pub fn with_home(home: impl AsRef<Path>) -> Result<Self> {
        let home = std::path::absolute(home.as_ref())
            .with_context(|| format!("invalid state folder {}", home.as_ref().display()))?;
        Ok(Self { home })
    }

    /// Creates the state folder if needed. On Unix it must be private to this user.
    pub fn ensure(&self) -> Result<()> {
        std::fs::create_dir_all(&self.home)
            .with_context(|| format!("cannot create {}", self.home.display()))?;
        crate::platform::secure_dir(&self.home)?;
        std::fs::create_dir_all(self.logs())?;
        Ok(())
    }

    pub fn logs(&self) -> PathBuf {
        self.home.join("logs")
    }

    pub fn bin(&self) -> PathBuf {
        self.home.join("bin")
    }

    /// The API endpoint clients connect to.
    pub fn server_endpoint(&self) -> String {
        self.endpoint("server")
    }

    /// The private endpoint between the server and the holder.
    pub fn holder_endpoint(&self) -> String {
        self.endpoint("holder")
    }

    #[cfg(windows)]
    fn endpoint(&self, role: &str) -> String {
        // Pipe names are global to the machine: include the user and the state
        // folder so that users and isolated test servers never collide.
        let home = self.home.to_string_lossy().to_lowercase();
        format!(
            r"\\.\pipe\diptych-core-{}-{:016x}-{role}",
            crate::platform::user_name(),
            fnv1a(home.as_bytes())
        )
    }

    #[cfg(unix)]
    fn endpoint(&self, role: &str) -> String {
        self.home
            .join(format!("{role}.sock"))
            .to_string_lossy()
            .into_owned()
    }

    /// Takes the named lock for the life of the returned file. `Ok(None)` means
    /// another process holds it.
    pub fn try_lock(&self, name: &str) -> Result<Option<File>> {
        let path = self.home.join(format!("{name}.lock"));
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("cannot lock {}", path.display()))
            }
        }
    }
}

fn default_home() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        match std::env::var_os("LOCALAPPDATA") {
            Some(dir) if !dir.is_empty() => Ok(PathBuf::from(dir).join("diptych-core")),
            _ => bail!("LOCALAPPDATA is not set; set {HOME_ENV} to choose a state folder"),
        }
    }
    #[cfg(unix)]
    {
        if let Some(dir) = std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()) {
            return Ok(PathBuf::from(dir).join("diptych-core"));
        }
        match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => {
                Ok(PathBuf::from(home).join(".local/state/diptych-core"))
            }
            _ => bail!("HOME is not set; set {HOME_ENV} to choose a state folder"),
        }
    }
}

/// A small, stable hash for names derived from paths.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
