//! Operating system specific code lives here and nowhere else.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;

/// The program a new terminal runs when none is given.
pub fn default_shell(env: Option<&std::collections::BTreeMap<String, String>>) -> Vec<String> {
    #[cfg(windows)]
    {
        let path = env
            .and_then(|e| e.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH")))
            .map(|(_, v)| std::ffi::OsString::from(v))
            .or_else(|| std::env::var_os("PATH"));
        let has_pwsh = path
            .map(|p| std::env::split_paths(&p).any(|dir| dir.join("pwsh.exe").is_file()))
            .unwrap_or(false);
        let shell = if has_pwsh {
            "pwsh.exe"
        } else {
            "powershell.exe"
        };
        vec![shell.to_owned(), "-NoLogo".to_owned()]
    }
    #[cfg(unix)]
    {
        let shell = env
            .and_then(|e| e.get("SHELL").cloned())
            .or_else(|| std::env::var("SHELL").ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned());
        vec![shell]
    }
}

/// The user's home folder, where terminals start when no folder is given.
pub fn home_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    let var = "USERPROFILE";
    #[cfg(unix)]
    let var = "HOME";
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
}

/// Bytes that put the outer terminal back in its usual state after an attach.
/// Leaving the alternate screen is separate: sent when it is not active, it
/// moves the cursor.
pub const RESET_MODES: &[u8] = b"\x1b[?9001l\x1b[?1004l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?25h\x1b[0m";
