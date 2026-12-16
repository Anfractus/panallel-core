//! Unix: private folders, detached processes and the terminal.

use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

/// Makes the state folder private to this user and refuses one owned by someone else.
pub fn secure_dir(dir: &Path) -> anyhow::Result<()> {
    let meta = std::fs::metadata(dir).with_context(|| format!("cannot read {}", dir.display()))?;
    // SAFETY: plain getter.
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        bail!("{} belongs to another user", dir.display());
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("cannot make {} private", dir.display()))?;
    }
    Ok(())
}

/// Starts a process in its own session so it outlives this one and its
/// terminal. Its standard input and output go to the null device.
pub fn spawn_detached(cmd: &mut Command) -> io::Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Not waited for: it runs on after this process.
    cmd.spawn().map(drop)
}

/// Nothing to do on Unix: the terminal library resets signal handling for
/// every program it starts, so Ctrl+C works there.
pub fn allow_ctrl_c() {}

/// The size of the terminal this process runs in.
pub fn terminal_size() -> Option<(u16, u16)> {
    for fd in [libc::STDOUT_FILENO, libc::STDIN_FILENO] {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: `size` is a valid out pointer.
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0
            && size.ws_col > 0
            && size.ws_row > 0
        {
            return Some((size.ws_col, size.ws_row));
        }
    }
    None
}

/// The terminal in raw mode until dropped.
pub struct RawTerminal {
    saved: libc::termios,
}

impl RawTerminal {
    pub fn enable() -> io::Result<Self> {
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: valid out pointer.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut term) } != 0 {
            return Err(io::Error::other("attach needs a terminal"));
        }
        let saved = term;
        // SAFETY: `term` was filled by tcgetattr.
        unsafe {
            libc::cfmakeraw(&mut term);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &term) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self { saved })
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        // SAFETY: restores what `enable` saved.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.saved) };
    }
}

/// Reads key input from the terminal.
pub struct InputReader {
    buf: Box<[u8]>,
}

impl Default for InputReader {
    fn default() -> Self {
        Self {
            buf: vec![0u8; 4096].into_boxed_slice(),
        }
    }
}

impl InputReader {
    /// Blocks until input arrives. Returns an empty vector only at end of input.
    pub fn read(&mut self) -> io::Result<Vec<u8>> {
        let buf = &mut self.buf;
        loop {
            // SAFETY: `buf` holds `buf.len()` bytes.
            let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(buf[..n as usize].to_vec());
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

/// Writes bytes to the terminal as they are.
pub fn write_output(data: &[u8]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(data)?;
    out.flush()
}

/// Who this process runs as, to keep records to the user who made them.
pub fn user_id() -> String {
    // SAFETY: plain getter.
    format!("uid:{}", unsafe { libc::geteuid() })
}

/// Whether this process runs as root.
pub fn is_elevated() -> bool {
    // SAFETY: plain getter.
    unsafe { libc::geteuid() == 0 }
}

/// When the process `pid` started, in a unit of the system's choosing, or
/// `None` when no such process runs (an ended process not yet collected by
/// its parent counts as ended). Telling start times apart detects a pid used
/// again by a later process.
pub fn process_start(pid: u32) -> Option<u64> {
    let pid = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0)?;
    process_start_of(pid)
}

#[cfg(target_os = "linux")]
fn process_start_of(pid: libc::pid_t) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name may hold spaces and parentheses; the fields follow the last `)`.
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    // Field 3 is the state, field 22 the start time.
    if matches!(fields.first(), Some(&"Z") | Some(&"X") | None) {
        return None;
    }
    fields.get(19)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn process_start_of(pid: libc::pid_t) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a valid buffer of `size` bytes.
    let got =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if got != size || info.pbi_status == libc::SZOMB {
        return None;
    }
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_start_of(pid: libc::pid_t) -> Option<u64> {
    // SAFETY: signal 0 only checks that the process exists.
    let alive = unsafe { libc::kill(pid, 0) } == 0
        || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    alive.then_some(0)
}
