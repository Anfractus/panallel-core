//! Logs for the background processes.
//!
//! Never log what goes in or out of a terminal (people type passwords there),
//! environment values or tokens. Log ids, sizes, pids and errors.

use std::fs::{File, OpenOptions};
use std::sync::Mutex;

use tracing_subscriber::EnvFilter;

use crate::paths::Paths;

/// Sets the log level, for example `debug`.
pub const LOG_ENV: &str = "PANALLEL_CORE_LOG";

const MAX_LOG_BYTES: u64 = 4 << 20;

/// Sends logs to `<home>/logs/<role>.log`, keeping one older file.
pub fn init(paths: &Paths, role: &str) {
    let dir = paths.logs();
    let path = dir.join(format!("{role}.log"));
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(&path, dir.join(format!("{role}.old.log")));
    }
    let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let filter = EnvFilter::try_from_env(LOG_ENV).unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(Mutex::<File>::new(file))
        .try_init();
}
