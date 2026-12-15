//! Starting the background processes.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::paths::{HOME_ENV, Paths};

/// Starts `panallel-core <args>` in the background, detached from this process.
///
/// On Windows a running program file cannot be replaced, so the background
/// processes run from a copy in the state folder. Updating or rebuilding
/// panallel-core then works while they run.
pub fn spawn_background(paths: &Paths, args: &[&str]) -> Result<()> {
    let exe = runnable_exe(paths)?;
    let mut cmd = Command::new(&exe);
    cmd.args(args)
        .env(HOME_ENV, &paths.home)
        // Do not keep the caller's folder busy.
        .current_dir(&paths.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::platform::spawn_detached(&mut cmd)
        .with_context(|| format!("cannot start {}", exe.display()))?;
    Ok(())
}

/// This program, which must be panallel-core itself. Another program using
/// the library, such as a test, would otherwise start copies of itself, and
/// they would start more.
fn this_program() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot find the panallel-core program")?;
    let name = exe
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name != "panallel-core" {
        bail!(
            "{} is not panallel-core and cannot start its server; run `panallel-core server start`",
            exe.display()
        );
    }
    Ok(exe)
}

#[cfg(unix)]
fn runnable_exe(_paths: &Paths) -> Result<PathBuf> {
    this_program()
}

#[cfg(windows)]
fn runnable_exe(paths: &Paths) -> Result<PathBuf> {
    let exe = this_program()?;
    let bin = paths.bin();
    if exe.starts_with(&bin) {
        return Ok(exe);
    }
    let meta = std::fs::metadata(&exe).with_context(|| format!("cannot read {}", exe.display()))?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stamp = format!("{}-{}", meta.len(), modified);
    let dir = bin.join(format!(
        "{}-{:012x}",
        crate::VERSION,
        crate::paths::fnv1a(stamp.as_bytes()) & 0xffff_ffff_ffff
    ));
    let copy = dir.join("panallel-core.exe");
    if !copy.is_file() {
        std::fs::create_dir_all(&dir)?;
        let partial = dir.join(format!("panallel-core.{}.partial", std::process::id()));
        std::fs::copy(&exe, &partial)
            .with_context(|| format!("cannot copy panallel-core to {}", dir.display()))?;
        if let Err(e) = std::fs::rename(&partial, &copy) {
            let _ = std::fs::remove_file(&partial);
            if !copy.is_file() {
                return Err(e).context("cannot place the panallel-core copy");
            }
        }
        remove_old_copies(&bin, &dir);
    }
    Ok(copy)
}

/// Removes copies no process runs anymore; copies in use fail to delete and stay.
#[cfg(windows)]
fn remove_old_copies(bin: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(bin) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path != keep && path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[cfg(unix)]
#[allow(dead_code)]
fn remove_old_copies(_bin: &Path, _keep: &Path) {}

#[cfg(test)]
mod tests {
    #[test]
    fn only_panallel_core_starts_the_server() {
        // Tests run from their own program, which must never start copies of itself.
        let err = super::this_program().unwrap_err().to_string();
        assert!(err.contains("is not panallel-core"), "{err}");
    }
}
