//! OSC 7577 Program Resume: programs ask to be started again after a restart.
//!
//! Every terminal gets its own random token in `OSC7577_TOKEN`, given only to
//! the first program in it. A program that holds the token reports the command
//! that brings it back:
//!
//! ```text
//! ESC ] 7577 ; pid=<pid>:time=<seconds>:argv=<b64>,<b64>[:cwd=<b64>]:mac=<hex> ST
//! ESC ] 7577 ; pid=<pid>:time=<seconds>:clear=1:mac=<hex> ST
//! ```
//!
//! `mac` is the SHA-256 of the body before `:mac=`, a `:` and the token. A
//! report that fails the mac or the time is ignored: nothing changes, since
//! anyone could have sent it. A report that passes both but breaks any other
//! rule is rejected, and the records of the process it names are removed.
//!
//! This module only checks reports. What is kept, and how terminals come back,
//! is in [`crate::restore`] and the server.

use std::fmt;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::status::decode_base64;

/// The variable that carries a terminal's token to its first program.
pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
/// Reports whose time is further than this from the server's clock are ignored.
pub const TIME_WINDOW_SECS: u64 = 60;
/// Most arguments accepted in one report; at least 64 must be.
pub const MAX_ARGS: usize = 256;
/// The keys this server understands, for `need`.
const KNOWN_KEYS: [&[u8]; 7] = [b"pid", b"time", b"mac", b"argv", b"cwd", b"clear", b"need"];

/// A terminal's secret. It is never logged or shown, and goes nowhere but to
/// the holder and into the environment of the terminal's first program.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Token(String);

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

impl Token {
    /// A new token: 32 characters from `[A-Za-z0-9_-]`, 192 random bits.
    pub fn generate() -> Result<Self> {
        let mut bytes = [0u8; 24];
        getrandom::fill(&mut bytes).map_err(|e| anyhow!("cannot get random bytes: {e}"))?;
        Ok(Self(base64url(&bytes)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    fn from(text: &str) -> Self {
        Self(text.to_owned())
    }
}

/// What a program asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Run this after a restart: the program, then its arguments.
    Command {
        argv: Vec<String>,
        cwd: Option<String>,
    },
    /// Run nothing for this program any more.
    Clear,
}

/// What to do with a report.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Failed the mac or the time: as if it was never sent.
    Ignored,
    /// Genuine but not acceptable: the records of `pid` go. `None` when the
    /// report names no usable process.
    Rejected { pid: Option<u32> },
    Accepted {
        pid: u32,
        time: u64,
        request: Request,
    },
}

/// Checks a report: `body` is the text after `7577;`, `now` the time in
/// seconds since the Unix epoch.
pub fn check(body: &[u8], token: &Token, now: u64) -> Verdict {
    check_as(body, token, now, cfg!(windows))
}

/// [`check`], with Windows or POSIX rules for paths.
fn check_as(body: &[u8], token: &Token, now: u64, windows: bool) -> Verdict {
    // The mac and the time come first; a report failing either changes nothing.
    let Some(at) = body.windows(5).rposition(|w| w == b":mac=") else {
        return Verdict::Ignored;
    };
    let (signed, mac) = (&body[..at], &body[at + 5..]);
    if mac.len() != 64 || !mac.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Verdict::Ignored;
    }
    if !same(mac_of(signed, token.as_str()).as_bytes(), mac) {
        return Verdict::Ignored;
    }
    let pairs: Vec<&[u8]> = signed.split(|&b| b == b':').collect();
    let value_of = |key: &[u8]| -> Option<&[u8]> {
        let mut found = pairs.iter().filter_map(|pair| {
            pair.strip_prefix(key)
                .and_then(|rest| rest.strip_prefix(b"="))
        });
        let first = found.next()?;
        found.next().is_none().then_some(first)
    };
    let Some(time) = value_of(b"time").and_then(number) else {
        return Verdict::Ignored;
    };
    if time.abs_diff(now) > TIME_WINDOW_SECS {
        return Verdict::Ignored;
    }

    // Everything else is checked strictly.
    let pid = value_of(b"pid")
        .and_then(number)
        .and_then(|p| u32::try_from(p).ok());
    let reject = Verdict::Rejected { pid };
    let mut keys: Vec<&[u8]> = Vec::new();
    let mut argv = None;
    let mut cwd = None;
    let mut clear = None;
    let mut need = None;
    for pair in &pairs {
        let Some(eq) = pair.iter().position(|&b| b == b'=') else {
            return reject;
        };
        let (key, value) = (&pair[..eq], &pair[eq + 1..]);
        if key.is_empty()
            || !key.iter().all(u8::is_ascii_lowercase)
            || !value.iter().all(|&b| is_value_byte(b))
            || keys.contains(&key)
            || key == b"mac"
        {
            return reject;
        }
        keys.push(key);
        match key {
            b"argv" => argv = Some(value),
            b"cwd" => cwd = Some(value),
            b"clear" => clear = Some(value),
            b"need" => need = Some(value),
            // `pid` and `time` were read above; unknown keys are ignored.
            _ => {}
        }
    }
    let Some(pid) = pid else {
        return reject;
    };
    if let Some(need) = need
        && !need
            .split(|&b| b == b',')
            .all(|name| KNOWN_KEYS.contains(&name))
    {
        return reject;
    }
    let cwd = match cwd {
        None => None,
        Some(value) => match text(value) {
            Some(dir) if is_absolute(&dir, windows) => Some(dir),
            _ => return reject,
        },
    };
    let request = match (argv, clear) {
        (Some(argv), None) => {
            let parts: Vec<&[u8]> = argv.split(|&b| b == b',').collect();
            if parts.len() > MAX_ARGS {
                return reject;
            }
            let Some(argv) = parts.into_iter().map(text).collect::<Option<Vec<_>>>() else {
                return reject;
            };
            let program = &argv[0];
            if !(is_absolute(program, windows) || is_command_name(program, windows)) {
                return reject;
            }
            Request::Command { argv, cwd }
        }
        (None, Some(b"1")) => Request::Clear,
        _ => return reject,
    };
    Verdict::Accepted { pid, time, request }
}

/// The mac a program sends for `signed`, the body before `:mac=`.
pub fn mac_of(signed: &[u8], token: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(signed);
    hash.update(b":");
    hash.update(token.as_bytes());
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Compares without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `[1-9][0-9]*` that fits a u64.
fn number(value: &[u8]) -> Option<u64> {
    if value.first().is_none_or(|b| !matches!(b, b'1'..=b'9'))
        || !value.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn is_value_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
}

/// Base64 of UTF-8 text without control characters.
fn text(value: &[u8]) -> Option<String> {
    let bytes = decode_base64(std::str::from_utf8(value).ok()?)?;
    let text = String::from_utf8(bytes).ok()?;
    (!text.chars().any(char::is_control)).then_some(text)
}

/// An absolute path: `/…` on POSIX; `C:\…`, `C:/…` or `\\server\share…` on Windows.
pub fn is_absolute(path: &str, windows: bool) -> bool {
    if !windows {
        return path.starts_with('/');
    }
    let b = path.as_bytes();
    let sep = |c: u8| c == b'\\' || c == b'/';
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && sep(b[2]) {
        return true;
    }
    // A share: two separators, a server name, a separator and a share name.
    if b.len() >= 5 && sep(b[0]) && sep(b[1]) {
        let mut parts = path[2..].split(['\\', '/']);
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        return !server.is_empty() && !share.is_empty();
    }
    false
}

/// A program name looked up on `PATH`: no separator, no drive, no leading `-`.
fn is_command_name(name: &str, windows: bool) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains('/')
        && !(windows && (name.contains('\\') || name.contains(':')))
}

/// Standard base64 with padding, as reports carry text.
pub fn encode_base64(bytes: &[u8]) -> String {
    let mut out = encode(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
    );
    while !out.len().is_multiple_of(4) {
        out.push('=');
    }
    out
}

fn base64url(bytes: &[u8]) -> String {
    encode(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
    )
}

/// Base64 without padding in the given alphabet.
fn encode(bytes: &[u8], alphabet: &[u8; 64]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, &b)| acc | (u32::from(b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(alphabet[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIME: u64 = 1_795_543_200;

    fn token() -> Token {
        Token::from("dummy-token-replace-me")
    }

    /// A report signed with the test token.
    fn signed(body: &str) -> Vec<u8> {
        format!("{body}:mac={}", mac_of(body.as_bytes(), token().as_str())).into_bytes()
    }

    /// Standard base64 without padding.
    fn b64(text: &str) -> String {
        encode_base64(text.as_bytes())
            .trim_end_matches('=')
            .to_owned()
    }

    fn posix(body: &[u8]) -> Verdict {
        check_as(body, &token(), TIME, false)
    }

    #[test]
    fn macs_match_the_published_examples() {
        let cases = [
            (
                "pid=74877:time=1795543200:clear=1",
                "c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93",
            ),
            (
                "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt",
                "9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b",
            ),
            (
                "pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==",
                "35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1",
            ),
            (
                "pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94",
                "e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65",
            ),
        ];
        for (body, mac) in cases {
            assert_eq!(mac_of(body.as_bytes(), token().as_str()), mac, "{body}");
        }
        assert_eq!(encode_base64(b"nvim"), "bnZpbQ==");
        assert_eq!(encode_base64(b"-S"), "LVM=");
    }

    #[test]
    fn good_reports_are_accepted() {
        assert_eq!(
            posix(&signed("pid=74877:time=1795543200:clear=1")),
            Verdict::Accepted {
                pid: 74877,
                time: TIME,
                request: Request::Clear
            }
        );
        let body = signed(
            "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt",
        );
        let Verdict::Accepted { request, .. } = posix(&body) else {
            panic!("not accepted");
        };
        assert_eq!(
            request,
            Request::Command {
                argv: vec![
                    "nvim".into(),
                    "-S".into(),
                    "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into()
                ],
                cwd: None
            }
        );
        let body = signed(
            "pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==",
        );
        let Verdict::Accepted { request, .. } = posix(&body) else {
            panic!("not accepted");
        };
        assert_eq!(
            request,
            Request::Command {
                argv: vec!["lazygit".into()],
                cwd: Some("/home/user/src/project".into())
            }
        );
        // Padding may be left out; empty arguments after the first are kept;
        // unknown keys are ignored; keys come in any order; the time may be
        // a little off.
        let body = signed(&format!(
            "argv={},,{}:later=x:time={}:pid=7",
            b64("prog"),
            b64("$(reboot); a"),
            TIME - 59
        ));
        let Verdict::Accepted { pid, request, .. } = posix(&body) else {
            panic!("not accepted");
        };
        assert_eq!(pid, 7);
        assert_eq!(
            request,
            Request::Command {
                argv: vec!["prog".into(), String::new(), "$(reboot); a".into()],
                cwd: None
            }
        );
    }

    #[test]
    fn unsigned_or_stale_reports_are_ignored() {
        let good = signed("pid=74877:time=1795543200:clear=1");
        let mut wrong = good.clone();
        let last = wrong.len() - 1;
        wrong[last] = if wrong[last] == b'0' { b'1' } else { b'0' };
        assert_eq!(posix(&wrong), Verdict::Ignored);
        // Another terminal's token.
        assert_eq!(
            check_as(&good, &Token::from("another-token-of-22chars"), TIME, false),
            Verdict::Ignored
        );
        assert_eq!(
            posix(b"pid=74877:time=1795543200:clear=1"),
            Verdict::Ignored
        );
        // The mac must be last.
        let mut not_last = good.clone();
        not_last.extend_from_slice(b":x=1");
        assert_eq!(posix(&not_last), Verdict::Ignored);
        assert_eq!(
            posix(&signed("pid=1:time=1000000000:clear=1")),
            Verdict::Ignored
        );
        assert_eq!(posix(&signed("pid=1:clear=1")), Verdict::Ignored);
        assert_eq!(
            posix(&signed(&format!("pid=1:time={}:clear=1", TIME + 61))),
            Verdict::Ignored
        );
        assert_eq!(
            posix(&signed("pid=1:time=1795543200:time=1795543200:clear=1")),
            Verdict::Ignored
        );
        assert_eq!(
            posix(&signed("pid=1:time=01795543200:clear=1")),
            Verdict::Ignored
        );
        assert_eq!(posix(b"?"), Verdict::Ignored);
    }

    #[test]
    fn genuine_but_broken_reports_are_rejected() {
        let rejected = Verdict::Rejected { pid: Some(5) };
        let cases = [
            format!("pid=5:time={TIME}:argv={}", b64("./run.sh")),
            format!("pid=5:time={TIME}:argv={}:clear=1", b64("ls")),
            format!("pid=5:time={TIME}"),
            format!(
                "pid=5:time={TIME}:argv={}:cwd={}",
                b64("ls"),
                b64("project")
            ),
            format!("pid=5:time={TIME}:argv={}:need=cwd,later", b64("ls")),
            format!("pid=5:time={TIME}:argv="),
            format!("pid=5:time={TIME}:argv=,{}", b64("x")),
            format!("pid=5:time={TIME}:argv={}", b64("-rf")),
            format!("pid=5:time={TIME}:argv={}", b64("tab\there")),
            format!("pid=5:time={TIME}:argv={}", b64("c1\u{85}")),
            format!("pid=5:time={TIME}:argv=bnZpbQ="),
            format!("pid=5:time={TIME}:argv=@@"),
            format!("pid=5:time={TIME}:argv={}:argv={}", b64("a"), b64("b")),
            format!("pid=5:time={TIME}:clear=2"),
            format!("pid=5:time={TIME}:Bad=1:clear=1"),
            format!("pid=5:time={TIME}:oops:clear=1"),
            format!("pid=5:time={TIME}:mac=00:clear=1"),
            format!(
                "pid=5:time={TIME}:argv={}",
                vec![b64("a"); MAX_ARGS + 1].join(",")
            ),
        ];
        for body in cases {
            assert_eq!(posix(&signed(&body)), rejected, "{body}");
        }
        // Without a usable pid, no process is named.
        for body in [
            format!("time={TIME}:clear=1"),
            format!("pid=0:time={TIME}:clear=1"),
            format!("pid=99999999999:time={TIME}:clear=1"),
        ] {
            assert_eq!(
                posix(&signed(&body)),
                Verdict::Rejected { pid: None },
                "{body}"
            );
        }
        // What `need` lists is fine when known.
        let body = signed(&format!(
            "pid=5:time={TIME}:argv={}:need=argv,cwd",
            b64("ls")
        ));
        assert!(matches!(posix(&body), Verdict::Accepted { .. }));
    }

    #[test]
    fn paths_follow_the_platform() {
        assert!(is_absolute("/usr/bin/vim", false));
        assert!(!is_absolute("bin/vim", false));
        assert!(!is_absolute("C:\\x", false));
        for path in [
            "C:\\code",
            "c:/code",
            "\\\\server\\share\\x",
            "//server/share",
        ] {
            assert!(is_absolute(path, true), "{path}");
        }
        for path in [
            "\\code",
            "/code",
            "C:code",
            "/C:/code",
            "\\\\server",
            "code",
        ] {
            assert!(!is_absolute(path, true), "{path}");
        }
        assert!(is_command_name("nvim", true));
        assert!(is_command_name("a\\b", false));
        for name in ["a\\b", "C:x", "a/b", "-x", ""] {
            assert!(!is_command_name(name, true), "{name}");
        }
    }

    #[test]
    fn tokens_are_random_and_well_formed() {
        let a = Token::generate().unwrap();
        let b = Token::generate().unwrap();
        assert_ne!(a, b);
        assert_eq!(a.as_str().len(), 32);
        assert!(
            a.as_str()
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
        assert_eq!(format!("{a:?}"), "Token(..)");
        assert_eq!(base64url(b"\xfb\xff"), "-_8");
    }
}
