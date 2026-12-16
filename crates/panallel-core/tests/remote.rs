//! Machines reached over SSH, end to end.
//!
//! Runs when `PANALLEL_CORE_SSH_TEST` names an SSH configuration file with a
//! host `panallel-test` that reaches this computer without asking anything, as
//! CI sets up. The "other machine" is then this computer, with panallel-core
//! installed and running in a folder of its own.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use panallel_core::mux;

const BIN: &str = env!("CARGO_BIN_EXE_panallel-core");

struct Setup {
    config: String,
    local: tempfile::TempDir,
    remote: tempfile::TempDir,
}

impl Setup {
    fn new() -> Option<Self> {
        let config = std::env::var("PANALLEL_CORE_SSH_TEST")
            .ok()
            .filter(|c| !c.is_empty())?;
        Some(Self {
            config,
            local: tempfile::tempdir().unwrap(),
            remote: tempfile::tempdir().unwrap(),
        })
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .env("PANALLEL_CORE_HOME", self.local.path())
            .env("PANALLEL_CORE_SSH_CONFIG", &self.config)
            .env_remove("PANALLEL_CORE_SSH");
        cmd
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.command(args).stdin(Stdio::null()).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.cli(args);
        assert!(
            out.status.success(),
            "{args:?} failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn folder(&self) -> &str {
        self.remote.path().to_str().unwrap()
    }
}

impl Drop for Setup {
    /// Whatever happened, nothing keeps running on the "other machine", which is this one.
    fn drop(&mut self) {
        let _ = Command::new(BIN)
            .args(["server", "stop", "--all"])
            .env("PANALLEL_CORE_HOME", Path::new(self.folder()).join("state"))
            .stdin(Stdio::null())
            .output();
    }
}

fn until(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn machines_run_terminals_over_ssh() {
    let Some(s) = Setup::new() else {
        eprintln!("skipped: set PANALLEL_CORE_SSH_TEST to run it");
        return;
    };
    let folder = s.folder().to_owned();
    let add = [
        "machine",
        "add",
        "panallel-test",
        "--name",
        "box",
        "--folder",
        &folder,
    ];
    let added = s.ok(&add);
    assert!(added.contains("Added box"), "{added}");
    assert!(s.ok(&["machine", "ls"]).contains("box"));
    // The same name twice is refused; updating finds the same program installed.
    assert!(!s.cli(&add).status.success());
    assert!(
        s.ok(&["machine", "update", "box"])
            .contains("is installed on box")
    );

    // A terminal there, started from here. Its name reaches it exactly as given.
    let name = "it's $(x) `y` \"z\" \\w";
    let id = s
        .ok(&[
            "run",
            "--bg",
            "--on",
            "box",
            "--name",
            name,
            "--",
            BIN,
            "__test-program",
        ])
        .trim()
        .to_owned();
    until("the program to start", || {
        s.ok(&["read", "--on", "box", &id]).contains("ready")
    });
    let list: serde_json::Value =
        serde_json::from_str(&s.ok(&["--on=box", "ls", "--json"])).unwrap();
    let far = list
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id.as_str())
        .unwrap();
    assert_eq!(far["name"], name);

    // Exit codes come back: waiting runs out of time while the program runs.
    let waited = s.cli(&["wait", "--on", "box", &id, "--timeout", "1"]);
    assert_eq!(waited.status.code(), Some(124));

    // Apps talk to it through `connect`.
    let mut app = s
        .command(&["connect", "--on", "box"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = app.stdin.take().unwrap();
    writeln!(
        input,
        r#"{{"jsonrpc":"2.0","id":1,"method":"terminal.list","params":{{}}}}"#
    )
    .unwrap();
    let mut answer = String::new();
    BufReader::new(app.stdout.take().unwrap())
        .read_line(&mut answer)
        .unwrap();
    assert!(answer.contains(&format!(r#""id":"{id}""#)), "{answer}");
    drop(input);
    assert!(app.wait().unwrap().success());

    // Or through one SSH connection for many, with `connect --mux`.
    let mut app = s
        .command(&["connect", "--mux", "--on", "box"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = app.stdin.take().unwrap();
    let list = br#"{"jsonrpc":"2.0","id":1,"method":"terminal.list","params":{}}
"#;
    for stream in [1, 2] {
        input
            .write_all(&mux::encode(mux::OPEN, stream, b"{}"))
            .unwrap();
        input
            .write_all(&mux::encode(mux::DATA, stream, list))
            .unwrap();
    }
    input.flush().unwrap();
    let mut output = app.stdout.take().unwrap();
    let mut answers: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let has_list = |data: &[u8]| String::from_utf8_lossy(data).contains(&format!(r#""id":"{id}""#));
    while answers.values().filter(|data| has_list(data)).count() < 2 {
        let mut header = [0u8; mux::HEADER_LEN];
        output.read_exact(&mut header).unwrap();
        let stream = u32::from_le_bytes(header[1..5].try_into().unwrap());
        let len = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; len];
        output.read_exact(&mut payload).unwrap();
        assert_eq!(
            header[0],
            mux::DATA,
            "stream {stream} closed: {}",
            String::from_utf8_lossy(&payload)
        );
        answers.entry(stream).or_default().extend(payload);
    }
    drop(input);
    assert!(app.wait().unwrap().success());

    s.ok(&["kill", "--on", "box", &id]);
    // Nothing ran on this side.
    assert!(!s.local.path().join("server.sock").exists());
    s.ok(&["server", "stop", "--all", "--on", "box"]);
    s.ok(&["machine", "rm", "box"]);
    assert!(!s.cli(&["ls", "--on", "box"]).status.success());
}
