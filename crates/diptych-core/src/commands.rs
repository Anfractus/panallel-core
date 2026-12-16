//! Programs run for clients outside any terminal, such as `git status` for a
//! file tree: their output and exit code come back in the reply. Output is
//! never written to logs.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::time::{Instant, timeout_at};

use crate::protocol::error as code;
use crate::protocol::{Encoding, RpcError, RunParams, RunResult};
use crate::{files, paths, resume};

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const MAX_TIMEOUT_MS: u64 = 3_600_000;
const DEFAULT_OUTPUT: u64 = 1 << 20;
const MAX_OUTPUT: u64 = 8 << 20;
/// How long output may keep coming after the program exits, from programs it
/// left running with the same output.
const AFTER_EXIT: Duration = Duration::from_secs(2);

/// What has been read of one output so far.
#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    truncated: bool,
}

/// Runs a program to its end. `home` is the user's home folder, `core_home`
/// the state folder of the server, so `diptych-core` commands reach it.
pub async fn run(
    params: RunParams,
    home: Option<&Path>,
    core_home: &Path,
) -> Result<RunResult, RpcError> {
    let Some((program, args)) = params.argv.split_first() else {
        return Err(RpcError::new(code::INVALID_PARAMS, "argv is empty"));
    };
    let cwd = match &params.cwd {
        Some(cwd) => files::resolve(cwd, home)?,
        None => home
            .map(Path::to_owned)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default(),
    };
    let limit = params.max_output.unwrap_or(DEFAULT_OUTPUT).min(MAX_OUTPUT) as usize;
    let deadline = Instant::now()
        + Duration::from_millis(
            params
                .timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .clamp(1, MAX_TIMEOUT_MS),
        );

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(&cwd)
        // Ours, not the program's: it runs in no terminal.
        .env_remove(paths::TERMINAL_ID_ENV)
        .env(paths::HOME_ENV, core_home)
        .envs(params.env.iter().flatten())
        // A token from our own environment belongs to a terminal.
        .env_remove(resume::TOKEN_ENV)
        .stdin(if params.input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Its own process group, so a timeout ends whatever it started too.
    #[cfg(unix)]
    cmd.process_group(0);
    // The server has no console; without this each program would open a window.
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = cmd.spawn().map_err(|e| {
        let why = if e.kind() == std::io::ErrorKind::NotFound {
            if cwd.is_dir() {
                format!("cannot find {program}")
            } else {
                format!("{} is not a folder", cwd.display())
            }
        } else {
            format!("cannot start {program}: {e}")
        };
        RpcError::new(code::START_FAILED, why)
    })?;

    if let (Some(input), Some(mut stdin)) = (params.input, child.stdin.take()) {
        tokio::spawn(async move {
            // A program that stops reading early is not an error here.
            let _ = stdin.write_all(input.as_bytes()).await;
        });
    }
    let stdout = Arc::new(Mutex::new(Output::default()));
    let stderr = Arc::new(Mutex::new(Output::default()));
    let mut readers: Vec<_> = [
        child
            .stdout
            .take()
            .map(|r| tokio::spawn(collect(r, stdout.clone(), limit))),
        child
            .stderr
            .take()
            .map(|r| tokio::spawn(collect(r, stderr.clone(), limit))),
    ]
    .into_iter()
    .flatten()
    .collect();

    let (status, timed_out) = match timeout_at(deadline, child.wait()).await {
        Ok(status) => (status.ok(), false),
        Err(_) => {
            end(&mut child).await;
            (None, true)
        }
    };
    // Programs it left running may hold its output open: wait a little, not forever.
    let wait_until = Instant::now() + AFTER_EXIT;
    for reader in &mut readers {
        let _ = timeout_at(wait_until, reader).await;
    }
    for reader in &readers {
        reader.abort();
    }
    let take = |output: &Arc<Mutex<Output>>| std::mem::take(&mut *output.lock().unwrap());
    let (out, err) = (take(&stdout), take(&stderr));
    let encode = |bytes: Vec<u8>| match params.encoding.unwrap_or_default() {
        Encoding::Utf8 => String::from_utf8_lossy(&bytes).into_owned(),
        Encoding::Base64 => STANDARD.encode(bytes),
    };
    Ok(RunResult {
        exit_code: status.and_then(|s| s.code()),
        timed_out,
        stdout_truncated: out.truncated,
        stderr_truncated: err.truncated,
        stdout: encode(out.bytes),
        stderr: encode(err.bytes),
    })
}

/// Keeps the first `limit` bytes of an output and reads the rest away.
async fn collect(mut reader: impl AsyncRead + Unpin, into: Arc<Mutex<Output>>, limit: usize) {
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let mut output = into.lock().unwrap();
        let room = limit.saturating_sub(output.bytes.len());
        output.bytes.extend_from_slice(&chunk[..n.min(room)]);
        if n > room {
            output.truncated = true;
        }
    }
}

/// Ends a program that ran out of time, with what it started.
async fn end(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: kill only sends a signal; the group is the one made for this program.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
}
