//! Windows: pipe security, detached processes and the console.

use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::process::{Child, Command};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::WriteFile;
use windows_sys::Win32::System::Console::{
    CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, DISABLE_NEWLINE_AUTO_RETURN, ENABLE_EXTENDED_FLAGS,
    ENABLE_PROCESSED_OUTPUT, ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_INPUT,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleCP, GetConsoleMode, GetConsoleOutputCP,
    GetConsoleScreenBufferInfo, GetStdHandle, ReadConsoleW, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleCP, SetConsoleCtrlHandler, SetConsoleMode, SetConsoleOutputCP,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS, GetCurrentProcess,
    GetProcessTimes, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

const CP_UTF8: u32 = 65001;
const ERROR_ACCESS_DENIED: i32 = 5;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by us and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// A process's TOKEN_USER, kept in a buffer aligned for the struct.
struct TokenUserBuf(Vec<u64>);

impl TokenUserBuf {
    fn of_process(process: HANDLE) -> io::Result<Self> {
        let mut token: HANDLE = null_mut();
        // SAFETY: `token` is a valid out pointer.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle(token);
        let mut len = 0u32;
        // SAFETY: a size query with no buffer.
        unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` holds at least `len` bytes.
        let ok = unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buf.as_mut_ptr().cast::<c_void>(),
                (buf.len() * 8) as u32,
                &mut len,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(buf))
    }

    fn sid(&self) -> PSID {
        // SAFETY: the buffer holds a TOKEN_USER written by GetTokenInformation.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }
}

fn current_user() -> io::Result<TokenUserBuf> {
    // SAFETY: GetCurrentProcess returns a pseudo handle that needs no closing.
    TokenUserBuf::of_process(unsafe { GetCurrentProcess() })
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut wide: *mut u16 = null_mut();
    // SAFETY: `sid` is valid; `wide` is freed with LocalFree below.
    if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the API returns a NUL-terminated string.
    let text = unsafe {
        let mut len = 0;
        while *wide.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(wide, len))
    };
    // SAFETY: allocated by ConvertSidToStringSidW.
    unsafe { LocalFree(wide.cast()) };
    Ok(text)
}

/// The user name, made safe for pipe names.
pub fn user_name() -> String {
    let name: String = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    if name.is_empty() {
        "user".to_owned()
    } else {
        name
    }
}

/// Security attributes that let only this user and the system open a pipe.
pub struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
    attributes: SECURITY_ATTRIBUTES,
}

// SAFETY: the descriptor is only read by the system after creation.
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    pub fn current_user_only() -> io::Result<Box<Self>> {
        let user = current_user()?;
        let sid = sid_string(user.sid())?;
        // Protected DACL: full access for SYSTEM and this user, nobody else.
        let sddl: Vec<u16> = format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `sddl` is NUL-terminated; `descriptor` is freed on drop.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Box::new(Self {
            descriptor,
            attributes: SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            },
        }))
    }

    pub fn as_ptr(&mut self) -> *mut c_void {
        (&raw mut self.attributes).cast()
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.descriptor) };
    }
}

/// Whether the process serving a pipe runs as this user. Guards against
/// another user creating our pipe name first.
pub fn pipe_server_is_current_user(pipe: std::os::windows::io::RawHandle) -> io::Result<bool> {
    let mut pid = 0u32;
    // SAFETY: `pipe` is an open client end of a named pipe.
    if unsafe { GetNamedPipeServerProcessId(pipe as HANDLE, &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: plain query access to another process.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = OwnedHandle(process);
    let theirs = TokenUserBuf::of_process(process.0)?;
    let mine = current_user()?;
    // SAFETY: both SIDs live in their buffers.
    Ok(unsafe { EqualSid(theirs.sid(), mine.sid()) } != 0)
}

/// Starts a process with no console that outlives this one, even when this
/// one runs inside a job that ends with its window.
pub fn spawn_detached(cmd: &mut Command) -> io::Result<Child> {
    use std::os::windows::process::CommandExt;
    // A started process inherits every inheritable handle, including the pipes
    // this process writes its output to. A long-lived child holding them would
    // keep whoever reads our output waiting for an end that never comes.
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let handle = std_handle(which);
        if !handle.is_null() {
            // SAFETY: changes only the inherit flag of our own handle; fails harmlessly on console handles.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
    }
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    cmd.creation_flags(base | CREATE_BREAKAWAY_FROM_JOB);
    match cmd.spawn() {
        // The job does not allow breaking away: start inside it.
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
            cmd.creation_flags(base);
            cmd.spawn()
        }
        other => other,
    }
}

/// Lets the programs started from here be stopped with Ctrl+C. A process
/// started in a new process group ignores Ctrl+C, as `spawn_detached` does, and
/// every program it starts would inherit that.
pub fn allow_ctrl_c() {
    // SAFETY: changes only this process's own Ctrl+C setting, which its children inherit.
    unsafe { SetConsoleCtrlHandler(None, 0) };
}

/// Nothing to do on Windows: the folder lives in the user's own profile.
pub fn secure_dir(_dir: &Path) -> anyhow::Result<()> {
    Ok(())
}

fn std_handle(which: u32) -> HANDLE {
    // SAFETY: returns a process-wide handle that must not be closed.
    unsafe { GetStdHandle(which) }
}

/// The size of the console this process writes to.
pub fn terminal_size() -> Option<(u16, u16)> {
    let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid out pointer.
    if unsafe { GetConsoleScreenBufferInfo(std_handle(STD_OUTPUT_HANDLE), &mut info) } == 0 {
        return None;
    }
    let cols = info.srWindow.Right - info.srWindow.Left + 1;
    let rows = info.srWindow.Bottom - info.srWindow.Top + 1;
    (cols > 0 && rows > 0).then_some((cols as u16, rows as u16))
}

/// The console in raw mode, with keys as VT sequences, until dropped.
pub struct RawTerminal {
    in_mode: CONSOLE_MODE,
    out_mode: CONSOLE_MODE,
    in_cp: u32,
    out_cp: u32,
}

impl RawTerminal {
    pub fn enable() -> io::Result<Self> {
        let (input, output) = (std_handle(STD_INPUT_HANDLE), std_handle(STD_OUTPUT_HANDLE));
        let (mut in_mode, mut out_mode) = (0, 0);
        // SAFETY: valid out pointers.
        if unsafe { GetConsoleMode(input, &mut in_mode) } == 0
            || unsafe { GetConsoleMode(output, &mut out_mode) } == 0
        {
            return Err(io::Error::other("attach needs a console"));
        }
        // SAFETY: plain getters.
        let (in_cp, out_cp) = unsafe { (GetConsoleCP(), GetConsoleOutputCP()) };
        let raw_in = ENABLE_VIRTUAL_TERMINAL_INPUT
            | (in_mode & (ENABLE_EXTENDED_FLAGS | ENABLE_QUICK_EDIT_MODE));
        let raw_out = out_mode
            | ENABLE_PROCESSED_OUTPUT
            | ENABLE_VIRTUAL_TERMINAL_PROCESSING
            | DISABLE_NEWLINE_AUTO_RETURN;
        // SAFETY: handles are the process's console handles.
        unsafe {
            if SetConsoleMode(input, raw_in) == 0 || SetConsoleMode(output, raw_out) == 0 {
                let err = io::Error::last_os_error();
                SetConsoleMode(input, in_mode);
                SetConsoleMode(output, out_mode);
                return Err(err);
            }
            SetConsoleCP(CP_UTF8);
            SetConsoleOutputCP(CP_UTF8);
        }
        Ok(Self {
            in_mode,
            out_mode,
            in_cp,
            out_cp,
        })
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        // SAFETY: restores what `enable` saved.
        unsafe {
            SetConsoleMode(std_handle(STD_INPUT_HANDLE), self.in_mode);
            SetConsoleMode(std_handle(STD_OUTPUT_HANDLE), self.out_mode);
            SetConsoleCP(self.in_cp);
            SetConsoleOutputCP(self.out_cp);
        }
    }
}

/// Reads key input from the console as UTF-8.
#[derive(Default)]
pub struct InputReader {
    pending_surrogate: Option<u16>,
}

impl InputReader {
    /// Blocks until input arrives. Returns an empty vector only at end of input.
    pub fn read(&mut self) -> io::Result<Vec<u8>> {
        let mut wide = [0u16; 2048];
        loop {
            let mut read = 0u32;
            // SAFETY: `wide` holds `wide.len()` u16s.
            let ok = unsafe {
                ReadConsoleW(
                    std_handle(STD_INPUT_HANDLE),
                    wide.as_mut_ptr().cast(),
                    wide.len() as u32,
                    &mut read,
                    std::ptr::null(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut units: Vec<u16> = self.pending_surrogate.take().into_iter().collect();
            units.extend_from_slice(&wide[..read as usize]);
            if let Some(&last) = units.last()
                && (0xD800..0xDC00).contains(&last)
            {
                self.pending_surrogate = units.pop();
            }
            if !units.is_empty() {
                return Ok(String::from_utf16_lossy(&units).into_bytes());
            }
            if read == 0 && self.pending_surrogate.is_none() {
                return Ok(Vec::new());
            }
        }
    }
}

/// Writes bytes to the console as they are: VT sequences and UTF-8 text.
pub fn write_output(mut data: &[u8]) -> io::Result<()> {
    let handle = std_handle(STD_OUTPUT_HANDLE);
    while !data.is_empty() {
        let mut written = 0u32;
        let len = data.len().min(1 << 20) as u32;
        // SAFETY: `data` holds at least `len` bytes.
        if unsafe { WriteFile(handle, data.as_ptr(), len, &mut written, null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        data = &data[written as usize..];
    }
    Ok(())
}

/// Who this process runs as, to keep records to the user who made them.
pub fn user_id() -> String {
    current_user()
        .and_then(|user| sid_string(user.sid()))
        .unwrap_or_else(|_| user_name())
}

/// Whether this process runs with administrator rights.
pub fn is_elevated() -> bool {
    let mut token: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo handle; `token` is a valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let token = OwnedHandle(token);
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    // SAFETY: `elevation` is a valid buffer of the given size.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            (&raw mut elevation).cast::<c_void>(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    ok != 0 && elevation.TokenIsElevated != 0
}

/// When the process `pid` started, or `None` when no such process runs.
/// Telling start times apart detects a pid used again by a later process.
pub fn process_start(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    // SAFETY: plain call; the handle is closed by OwnedHandle.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return None;
    }
    let handle = OwnedHandle(handle);
    // An ended process stays open while someone holds a handle to it.
    // SAFETY: a valid handle and no wait.
    if unsafe { WaitForSingleObject(handle.0, 0) } != WAIT_TIMEOUT {
        return None;
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: valid out pointers.
    if unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) } == 0
    {
        return None;
    }
    Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}
