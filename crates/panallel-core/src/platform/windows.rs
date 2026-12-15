//! Windows: pipe security, detached processes and the console.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, WriteFile,
};
use windows_sys::Win32::System::Console::{
    CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, DISABLE_NEWLINE_AUTO_RETURN, ENABLE_EXTENDED_FLAGS,
    ENABLE_PROCESSED_OUTPUT, ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_INPUT,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleCP, GetConsoleMode, GetConsoleOutputCP,
    GetConsoleScreenBufferInfo, GetStdHandle, ReadConsoleW, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    SetConsoleCP, SetConsoleCtrlHandler, SetConsoleMode, SetConsoleOutputCP,
};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_UNICODE_ENVIRONMENT,
    CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetCurrentProcess, GetProcessTimes, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess, OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
    UpdateProcThreadAttribute, WaitForSingleObject,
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
/// one runs inside a job that ends with its window. It takes the program,
/// arguments, environment changes and folder of `cmd`; its standard input and
/// output go to the null device, and it inherits no other handle.
///
/// `Command::spawn` would pass on every inheritable handle, among them ones
/// this process got from its parent and never uses, such as the pipes of a
/// program that started us with pipes of its own. A long-lived process
/// holding them would keep whoever reads those pipes waiting for an end that
/// never comes.
pub fn spawn_detached(cmd: &mut Command) -> io::Result<()> {
    let program = wide_nul(cmd.get_program())?;
    let line = command_line(cmd)?;
    let environment = environment_block(cmd)?;
    let folder = cmd
        .get_current_dir()
        .map(|dir| wide_nul(dir.as_os_str()))
        .transpose()?;
    // The only handles the process inherits: its standard ones.
    let devices = [
        open_null(GENERIC_READ)?,
        open_null(GENERIC_WRITE)?,
        open_null(GENERIC_WRITE)?,
    ];
    let handles = devices.each_ref().map(|h| h.0);
    let attributes = InheritOnly::new(&handles)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = handles;
    startup.lpAttributeList = attributes.as_ptr();

    let create = |flags: PROCESS_CREATION_FLAGS| {
        // CreateProcessW may write to the command line.
        let mut line = line.clone();
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: the strings are NUL-terminated, the environment block ends in
        // two NULs, and the handles and attribute list live until the call returns.
        let ok = unsafe {
            CreateProcessW(
                program.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                // Inherit, but only the handles in the attribute list.
                1,
                flags | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ptr().cast(),
                folder.as_ref().map_or(null(), |f| f.as_ptr()),
                (&raw const startup).cast::<STARTUPINFOW>(),
                &mut info,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        drop((OwnedHandle(info.hProcess), OwnedHandle(info.hThread)));
        Ok(())
    };
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    match create(base | CREATE_BREAKAWAY_FROM_JOB) {
        // The job does not allow breaking away: start inside it.
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => create(base),
        other => other,
    }
}

/// A list of attributes for a new process that names the only handles it
/// inherits. The handles must stay open until the process has started.
struct InheritOnly<'a> {
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    /// Where the list lives, aligned for it.
    _storage: Vec<u64>,
    _handles: PhantomData<&'a [HANDLE]>,
}

impl<'a> InheritOnly<'a> {
    fn new(handles: &'a [HANDLE]) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: a size query with no list; it fails by design and sets `size`.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0u64; size.div_ceil(8)];
        let ptr: LPPROC_THREAD_ATTRIBUTE_LIST = storage.as_mut_ptr().cast();
        // SAFETY: `storage` holds at least `size` bytes.
        if unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &mut size) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // From here on, dropping the list deletes it.
        let list = Self {
            list: ptr,
            _storage: storage,
            _handles: PhantomData,
        };
        // SAFETY: the list was initialized above; it keeps a pointer to
        // `handles`, which the lifetime keeps alive for as long as the list.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list.as_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                null_mut(),
                null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(list)
    }

    fn as_ptr(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.list
    }
}

impl Drop for InheritOnly<'_> {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `new` and is deleted once.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

/// An inheritable handle to the null device, as the list of handles to
/// inherit requires. A program started meanwhile from another thread may get
/// it too; it keeps nothing open that anyone waits on.
fn open_null(access: u32) -> io::Result<OwnedHandle> {
    let name = wide_nul(OsStr::new("NUL"))?;
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    // SAFETY: `name` is NUL-terminated and `security` lives through the call.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &security,
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedHandle(handle))
}

fn invalid_input(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{what} holds a NUL"))
}

/// `text` as UTF-16 with a closing NUL.
fn wide_nul(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(invalid_input("a program, path or argument"));
    }
    wide.push(0);
    Ok(wide)
}

const QUOTE: u16 = b'"' as u16;
const BACKSLASH: u16 = b'\\' as u16;

/// The command line of `cmd`, quoted so that programs split it back into the
/// same arguments, and NUL-terminated.
fn command_line(cmd: &Command) -> io::Result<Vec<u16>> {
    let program: Vec<u16> = cmd.get_program().encode_wide().collect();
    // The program comes first and its quotes take no escapes; paths hold no quotes.
    if program.contains(&QUOTE) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the program path holds a quote",
        ));
    }
    let mut line = vec![QUOTE];
    line.extend(program);
    line.push(QUOTE);
    for arg in cmd.get_args() {
        line.push(u16::from(b' '));
        push_arg(&mut line, arg);
    }
    if line.contains(&0) {
        return Err(invalid_input("a program or argument"));
    }
    line.push(0);
    Ok(line)
}

/// Adds one argument, quoted when it needs to be. Backslashes are plain
/// characters except right before a quote, where they escape.
fn push_arg(line: &mut Vec<u16>, arg: &OsStr) {
    let arg: Vec<u16> = arg.encode_wide().collect();
    let plain = !arg.is_empty()
        && !arg
            .iter()
            .any(|&c| matches!(c, 0x20 | 0x09 | 0x0A | 0x0B) || c == QUOTE);
    if plain {
        line.extend(arg);
        return;
    }
    line.push(QUOTE);
    let mut backslashes = 0;
    for c in arg {
        if c == BACKSLASH {
            backslashes += 1;
        } else {
            if c == QUOTE {
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(c);
    }
    line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
    line.push(QUOTE);
}

/// This process's environment with the changes made on `cmd`, as a block of
/// `NAME=value` strings sorted by name, each ending in a NUL, then one more NUL.
fn environment_block(cmd: &Command) -> io::Result<Vec<u16>> {
    let mut vars: BTreeMap<Vec<u16>, (OsString, OsString)> = std::env::vars_os()
        .map(|(name, value)| (env_key(&name), (name, value)))
        .collect();
    for (name, value) in cmd.get_envs() {
        match value {
            Some(value) => vars.insert(env_key(name), (name.to_owned(), value.to_owned())),
            None => vars.remove(&env_key(name)),
        };
    }
    let mut block = Vec::new();
    for (name, value) in vars.values() {
        let start = block.len();
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        if block[start..].contains(&0) {
            return Err(invalid_input("an environment variable"));
        }
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// Windows compares names of environment variables without case.
fn env_key(name: &OsStr) -> Vec<u16> {
    let mut key = Vec::new();
    for unit in char::decode_utf16(name.encode_wide()) {
        match unit {
            Ok(c) => {
                // Only one-to-one case mappings, as Windows uses.
                let mut upper = c.to_uppercase();
                let c = match (upper.next(), upper.next()) {
                    (Some(u), None) => u,
                    _ => c,
                };
                key.extend_from_slice(c.encode_utf16(&mut [0; 2]));
            }
            Err(e) => key.push(e.unpaired_surrogate()),
        }
    }
    key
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

#[cfg(test)]
mod tests {
    use super::*;

    fn line_of(args: &[&str]) -> String {
        let mut cmd = Command::new(r"C:\Program Files\panallel-core.exe");
        cmd.args(args);
        let line = command_line(&cmd).unwrap();
        assert_eq!(line.last(), Some(&0));
        String::from_utf16(&line[..line.len() - 1]).unwrap()
    }

    #[test]
    fn command_lines_keep_arguments_apart() {
        let program = r#""C:\Program Files\panallel-core.exe""#;
        assert_eq!(line_of(&["server", "run"]), format!("{program} server run"));
        assert_eq!(line_of(&[""]), format!(r#"{program} """#));
        assert_eq!(
            line_of(&["a b", r"C:\dir\", r"C:\my dir\", r"a\\b"]),
            format!(r#"{program} "a b" C:\dir\ "C:\my dir\\" a\\b"#)
        );
        assert_eq!(
            line_of(&[r#"say "hi""#, r#"a\"b"#, "tab\there"]),
            format!(r#"{program} "say \"hi\"" "a\\\"b" "tab	here""#)
        );
    }

    #[test]
    fn nul_characters_are_refused() {
        let mut cmd = Command::new("panallel-core.exe");
        cmd.arg("a\0b");
        assert_eq!(
            command_line(&cmd).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let mut cmd = Command::new("panallel-core.exe");
        cmd.env("PANALLEL_CORE_TEST", "a\0b");
        assert_eq!(
            environment_block(&cmd).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn the_environment_takes_changes_whatever_the_case() {
        let mut cmd = Command::new("panallel-core.exe");
        cmd.env("pAtH", "changed")
            .env("Panallel_Core_Test_Var", "1")
            .env_remove("panallel_core_test_var")
            .env("PANALLEL_CORE_TEST_SET", "2");
        let block = environment_block(&cmd).unwrap();
        assert!(block.ends_with(&[0, 0]));
        let text = String::from_utf16_lossy(&block[..block.len() - 2]);
        let entries: Vec<&str> = text.split('\0').collect();
        // A name may start with `=`, as in `=C:=C:\folder`.
        let name = |entry: &str| entry[..1 + entry[1..].find('=').unwrap()].to_uppercase();
        let paths: Vec<&&str> = entries.iter().filter(|e| name(e) == "PATH").collect();
        assert_eq!(paths, [&"pAtH=changed"]);
        assert!(!entries.iter().any(|e| name(e) == "PANALLEL_CORE_TEST_VAR"));
        assert!(entries.contains(&"PANALLEL_CORE_TEST_SET=2"));
        let keys: Vec<Vec<u16>> = entries
            .iter()
            .map(|e| env_key(OsStr::new(&name(e))))
            .collect();
        assert!(keys.is_sorted(), "{entries:?}");
    }
}
