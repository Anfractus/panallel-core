//! End-to-end tests: real servers, holders and programs, each test in its own
//! state folder.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use diptych_core::client::Client;
use diptych_core::frame;
use diptych_core::ipc::BoxStream;
use diptych_core::mux;
use diptych_core::paths::Paths;
use diptych_core::protocol::{
    AttachParams, BlockedKind, Empty, Encoding, Event, ExitEvent, FileInfo, FileKind,
    FileReadParams, FileReadResult, FileWriteParams, FolderList, IdParams, ListParams, ListResult,
    PathParams, ProgramState, ReadParams, ReadResult, ResizeParams, ResumeParams, RpcError,
    RunParams, RunResult, StartParams, TerminalInfo, TerminalStatus, WatchEvent, WatchParams,
    WriteParams, attach, error as code,
};
use tokio::io::{BufReader, ReadHalf, WriteHalf};

const EXE: &str = env!("CARGO_BIN_EXE_diptych-core");
const TIMEOUT: Duration = Duration::from_secs(30);
/// A resume token in the server's own environment, which no program may get.
const OUTER_TOKEN: &str = "outer-token-not-for-any-program";

struct Env {
    dir: tempfile::TempDir,
    paths: Paths,
}

impl Env {
    fn new() -> Self {
        let env = Self::without_server();
        let out = env.cli(&["server", "start"]);
        assert!(out.status.success(), "server start failed: {out:?}");
        env
    }

    /// A state folder with no server running yet. Only diptych-core itself
    /// may start one there, never the test program.
    fn without_server() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path().join("home")).unwrap();
        Self { dir, paths }
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(EXE)
            .args(args)
            .env("DIPTYCH_CORE_HOME", &self.paths.home)
            .env("OSC7577_TOKEN", OUTER_TOKEN)
            // As if started from a terminal: no program may take this for its own.
            .env("DIPTYCH_CORE_TERMINAL_ID", "99")
            // Test machines often run as administrator.
            .env("DIPTYCH_CORE_RESUME_ELEVATED", "1")
            .output()
            .unwrap()
    }

    async fn client(&self) -> Client {
        Client::connect(&self.paths, false).await.unwrap()
    }

    /// Starts the server with the command line, then connects. Tests never let
    /// the client start it: that would run the test program as the server.
    async fn start_and_connect(&self) -> Client {
        let out = self.cli(&["server", "start"]);
        assert!(out.status.success(), "server start failed: {out:?}");
        self.client().await
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.cli(&["server", "stop", "--all"]);
        // Windows keeps a folder busy while a program runs from it.
        let path: PathBuf = self.dir.path().to_owned();
        for _ in 0..50 {
            if std::fs::remove_dir_all(&path).is_ok() || !path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn test_program() -> Vec<String> {
    vec![EXE.to_owned(), "__test-program".to_owned()]
}

async fn start(client: &mut Client, labels: Option<BTreeMap<String, String>>) -> TerminalInfo {
    client
        .call(
            "terminal.start",
            StartParams {
                argv: Some(test_program()),
                cols: Some(80),
                rows: Some(24),
                labels,
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

async fn read(client: &mut Client, id: &str) -> String {
    let result: ReadResult = client
        .call(
            "terminal.read",
            ReadParams {
                id: id.to_owned(),
                lines: None,
                format: None,
            },
        )
        .await
        .unwrap();
    result.text
}

async fn wait_for(client: &mut Client, id: &str, needle: &str) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let text = read(client, id).await;
        if text.contains(needle) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "{needle:?} did not appear; the screen shows:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn write(client: &mut Client, id: &str, text: &str) {
    let _: Empty = client
        .call(
            "terminal.write",
            WriteParams {
                id: id.to_owned(),
                text: text.to_owned(),
            },
        )
        .await
        .unwrap();
}

async fn get(client: &mut Client, id: &str) -> TerminalInfo {
    client
        .call("terminal.get", IdParams { id: id.to_owned() })
        .await
        .unwrap()
}

async fn wait_exited(client: &mut Client, id: &str) -> TerminalInfo {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let info = get(client, id).await;
        if info.status == TerminalStatus::Exited {
            return info;
        }
        assert!(Instant::now() < deadline, "the program did not end");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Reads the terminal until `check` passes.
async fn wait_info(
    client: &mut Client,
    id: &str,
    what: &str,
    check: impl Fn(&TerminalInfo) -> bool,
) -> TerminalInfo {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let info = get(client, id).await;
        if check(&info) {
            return info;
        }
        assert!(Instant::now() < deadline, "{what}: {info:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn resume(client: &mut Client, id: &str, shell: bool) -> anyhow::Result<TerminalInfo> {
    client
        .call(
            "terminal.resume",
            ResumeParams {
                id: id.to_owned(),
                shell: shell.then_some(true),
            },
        )
        .await
}

fn rpc_code(err: anyhow::Error) -> i64 {
    err.downcast::<RpcError>().expect("an API error").code
}

struct Attached {
    reader: ReadHalf<BufReader<BoxStream>>,
    writer: WriteHalf<BufReader<BoxStream>>,
    seen: String,
}

impl Attached {
    async fn new(env: &Env, id: &str) -> Self {
        Self::with_history(env, id, None).await
    }

    async fn with_history(env: &Env, id: &str, history: Option<u32>) -> Self {
        let mut client = env.client().await;
        let _: TerminalInfo = client
            .call(
                "terminal.attach",
                AttachParams {
                    id: id.to_owned(),
                    cols: None,
                    rows: None,
                    history,
                },
            )
            .await
            .unwrap();
        let (reader, writer) = tokio::io::split(client.into_stream());
        Self {
            reader,
            writer,
            seen: String::new(),
        }
    }

    /// Reads output until `needle` appears. Returns the exit event if the program ends first.
    async fn wait_for(&mut self, needle: &str) -> Option<ExitEvent> {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        while !self.seen.contains(needle) {
            let frame = tokio::time::timeout_at(deadline, frame::read(&mut self.reader))
                .await
                .unwrap_or_else(|_| panic!("{needle:?} did not arrive; got:\n{}", self.seen))
                .unwrap()
                .expect("the server closed the attached connection");
            match frame.kind {
                attach::DATA => self.seen.push_str(&String::from_utf8_lossy(&frame.payload)),
                attach::EXIT => return Some(serde_json::from_slice(&frame.payload).unwrap()),
                _ => {}
            }
        }
        None
    }

    /// The first frame: the screen as it is, drawn for this client.
    async fn first_frame(&mut self) -> String {
        let frame = tokio::time::timeout(TIMEOUT, frame::read(&mut self.reader))
            .await
            .expect("no first frame")
            .unwrap()
            .expect("the server closed the attached connection");
        assert_eq!(frame.kind, attach::DATA);
        String::from_utf8_lossy(&frame.payload).into_owned()
    }

    async fn wait_exit(&mut self) -> ExitEvent {
        loop {
            if let Some(exit) = self.wait_for("\u{0}never\u{0}").await {
                return exit;
            }
        }
    }

    async fn send(&mut self, text: &str) {
        frame::write(&mut self.writer, attach::DATA, text.as_bytes())
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_reads_writes_resizes_and_exits() {
    let env = Env::new();
    let mut client = env.client().await;
    let term = start(&mut client, None).await;
    assert_eq!(term.status, TerminalStatus::Running);
    assert_eq!((term.cols, term.rows), (80, 24));

    wait_for(&mut client, &term.id, "ready 80x24 ğüşİ 🙂 日本").await;

    write(&mut client, &term.id, "hello\r").await;
    wait_for(&mut client, &term.id, "echo: hello").await;

    let _: Empty = client
        .call(
            "terminal.resize",
            ResizeParams {
                id: term.id.clone(),
                cols: 100,
                rows: 30,
            },
        )
        .await
        .unwrap();
    write(&mut client, &term.id, "size\r").await;
    wait_for(&mut client, &term.id, "size 100x30").await;
    assert_eq!(get(&mut client, &term.id).await.cols, 100);

    write(&mut client, &term.id, "exit 7\r").await;
    let ended = wait_exited(&mut client, &term.id).await;
    assert_eq!(ended.exit_code, Some(7));

    // The last screen stays readable until the terminal is killed.
    assert!(read(&mut client, &term.id).await.contains("size 100x30"));
    let _: Empty = client
        .call(
            "terminal.kill",
            IdParams {
                id: term.id.clone(),
            },
        )
        .await
        .unwrap();
    let list: ListResult = client
        .call("terminal.list", ListParams::default())
        .await
        .unwrap();
    assert!(list.terminals.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_reaches_the_program() {
    let env = Env::new();
    let mut client = env.client().await;
    let term = start(&mut client, None).await;
    wait_for(&mut client, &term.id, "ready").await;
    write(&mut client, &term.id, "\x03").await;
    let ended = wait_exited(&mut client, &term.id).await;
    assert_ne!(ended.exit_code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn programs_survive_a_server_crash() {
    let env = Env::new();
    let mut client = env.client().await;
    let term = start(&mut client, None).await;
    write(&mut client, &term.id, "before\r").await;
    wait_for(&mut client, &term.id, "echo: before").await;

    // Kill the server the hard way.
    let pid = client.hello.pid.to_string();
    drop(client);
    let killed = if cfg!(windows) {
        Command::new("taskkill").args(["/F", "/PID", &pid]).output()
    } else {
        Command::new("kill").args(["-9", &pid]).output()
    };
    assert!(killed.unwrap().status.success());
    let deadline = Instant::now() + TIMEOUT;
    while diptych_core::client::is_running(&env.paths).await {
        assert!(Instant::now() < deadline, "the server did not die");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A new server finds the program running and rebuilds its screen.
    assert!(env.cli(&["server", "start"]).status.success());
    let mut client = env.client().await;
    assert_ne!(client.hello.pid.to_string(), pid);
    let info = get(&mut client, &term.id).await;
    assert_eq!(info.status, TerminalStatus::Running);
    assert_eq!(info.pid, term.pid);
    wait_for(&mut client, &term.id, "echo: before").await;
    write(&mut client, &term.id, "after\r").await;
    wait_for(&mut client, &term.id, "echo: after").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_keep_running_while_the_server_is_stopped() {
    let env = Env::new();
    let mut client = env.client().await;
    let term = start(&mut client, None).await;
    wait_for(&mut client, &term.id, "ready").await;
    drop(client);

    let out = env.cli(&["server", "stop"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 terminal keep running"));

    let out = env.cli(&["ls"]);
    assert!(out.status.success());
    let listing = String::from_utf8_lossy(&out.stdout);
    assert!(listing.contains("running"), "{listing}");
    let mut client = env.client().await;
    write(&mut client, &term.id, "still here\r").await;
    wait_for(&mut client, &term.id, "echo: still here").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_clients_share_a_terminal() {
    let env = Env::new();
    let mut client = env.client().await;
    let term = start(&mut client, None).await;
    wait_for(&mut client, &term.id, "ready").await;

    let mut first = Attached::new(&env, &term.id).await;
    let mut second = Attached::new(&env, &term.id).await;
    // Both start from a snapshot of the screen.
    first.wait_for("ready").await;
    second.wait_for("ready").await;
    assert_eq!(get(&mut client, &term.id).await.attached, 2);

    first.send("from first\r").await;
    assert!(first.wait_for("echo: from first").await.is_none());
    assert!(second.wait_for("echo: from first").await.is_none());

    second.send("exit 3\r").await;
    assert_eq!(first.wait_exit().await.exit_code, Some(3));
    assert_eq!(second.wait_exit().await.exit_code, Some(3));
}

#[tokio::test(flavor = "multi_thread")]
async fn attaching_can_bring_the_history() {
    let env = Env::new();
    let mut client = env.client().await;
    assert!(client.hello.features.iter().any(|f| f == "history"));
    let term = start(&mut client, None).await;
    wait_for(&mut client, &term.id, "ready").await;
    // More lines than the screen has rows.
    let lines: String = (1..=40).map(|i| format!("mark{i:02}\r")).collect();
    write(&mut client, &term.id, &lines).await;
    wait_for(&mut client, &term.id, "echo: mark40").await;

    // The screen alone, unless history is asked for.
    let screen = Attached::new(&env, &term.id).await.first_frame().await;
    assert!(screen.contains("echo: mark40"));
    assert!(!screen.contains("echo: mark01"));
    let all = Attached::with_history(&env, &term.id, Some(10_000))
        .await
        .first_frame()
        .await;
    assert!(all.contains("echo: mark01") && all.contains("echo: mark40"));
    assert!(all.find("echo: mark01") < all.find("echo: mark40"));
    // No more than asked for.
    let some = Attached::with_history(&env, &term.id, Some(5))
        .await
        .first_frame()
        .await;
    assert!(!some.contains("echo: mark01") && some.contains("echo: mark40"));
}

#[tokio::test(flavor = "multi_thread")]
async fn detached_clients_stop_counting() {
    let env = Env::new();
    let mut client = env.client().await;
    let term = start(&mut client, None).await;
    let mut attached = Attached::new(&env, &term.id).await;
    attached.wait_for("ready").await;
    assert_eq!(get(&mut client, &term.id).await.attached, 1);
    frame::write(&mut attached.writer, attach::DETACH, &[])
        .await
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while get(&mut client, &term.id).await.attached != 0 {
        assert!(
            Instant::now() < deadline,
            "the client still counts as attached"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The terminal keeps running.
    write(&mut client, &term.id, "alone\r").await;
    wait_for(&mut client, &term.id, "echo: alone").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn labels_filter_the_list() {
    let env = Env::new();
    let mut client = env.client().await;
    let labels = BTreeMap::from([("project".to_owned(), "web".to_owned())]);
    let tagged = start(&mut client, Some(labels.clone())).await;
    let _plain = start(&mut client, None).await;
    let all: ListResult = client
        .call("terminal.list", ListParams::default())
        .await
        .unwrap();
    assert_eq!(all.terminals.len(), 2);
    let filtered: ListResult = client
        .call(
            "terminal.list",
            ListParams {
                labels: Some(labels),
            },
        )
        .await
        .unwrap();
    assert_eq!(filtered.terminals.len(), 1);
    assert_eq!(filtered.terminals[0].id, tagged.id);
    assert_eq!(filtered.terminals[0].labels["project"], "web");
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_are_reported() {
    let env = Env::new();
    let mut client = env.client().await;

    let err = client
        .call::<_, ReadResult>(
            "terminal.read",
            ReadParams {
                id: "999".to_owned(),
                lines: None,
                format: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::NOT_FOUND);

    let err = client
        .call::<_, Empty>("terminal.nope", Empty {})
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::METHOD_NOT_FOUND);

    let err = client
        .call::<_, TerminalInfo>(
            "terminal.start",
            StartParams {
                argv: Some(vec!["no-such-program-diptych".to_owned()]),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::START_FAILED);

    let err = client
        .call::<_, Empty>("terminal.resize", serde_json::json!({"id": "1"}))
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::INVALID_PARAMS);

    // The connection still works after errors.
    let list: ListResult = client
        .call("terminal.list", ListParams::default())
        .await
        .unwrap();
    assert!(list.terminals.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_all_ends_everything() {
    let env = Env::new();
    let mut client = env.client().await;
    start(&mut client, None).await;
    drop(client);
    let out = env.cli(&["server", "stop", "--all"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("ended 1 terminal"));
    assert!(!diptych_core::client::is_running(&env.paths).await);
    assert!(!diptych_core::client::holder_is_running(&env.paths).await);
    // Ended on purpose, they do not come back.
    let mut client = env.start_and_connect().await;
    let list: ListResult = client
        .call("terminal.list", ListParams::default())
        .await
        .unwrap();
    assert!(list.terminals.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn programs_ask_to_run_again() {
    let env = Env::new();
    let mut client = env.client().await;
    let t = start(&mut client, None).await;
    wait_for(&mut client, &t.id, "ready").await;
    // The terminal has a token of its own; the server's is not passed on.
    write(&mut client, &t.id, &format!("token-is {OUTER_TOKEN}\r")).await;
    wait_for(&mut client, &t.id, "token other of 32").await;

    let mut events = env.client().await;
    events.subscribe().await.unwrap();
    write(
        &mut client,
        &t.id,
        &format!("resume {EXE}|__test-program\r"),
    )
    .await;
    let event = wait_event(
        &mut events,
        &t.id,
        |e| matches!(e, Event::Changed { terminal } if terminal.resume.is_some()),
    )
    .await;
    let Event::Changed { terminal } = event else {
        unreachable!()
    };
    let again = terminal.resume.unwrap();
    assert_eq!(again.argv, test_program());
    assert!(again.reported);
    assert!(again.cwd.is_some());
    assert!(!terminal.waiting);
    // The report is for the server, not the screen.
    let screen = wait_for(&mut client, &t.id, "asked").await;
    assert!(!screen.contains("7577"), "{screen}");
    drop(events);

    // The record is saved and outlives the server.
    let out = env.cli(&["server", "stop"]);
    assert!(out.status.success(), "{out:?}");
    let mut client = env.start_and_connect().await;
    let info = get(&mut client, &t.id).await;
    assert_eq!(info.resume.map(|r| r.argv), Some(test_program()));

    // The program can take it back, with the token the holder kept for it.
    write(&mut client, &t.id, "resume-clear\r").await;
    wait_info(&mut client, &t.id, "the record stayed", |i| {
        i.resume.is_none()
    })
    .await;

    // When the program that asked ends, its record goes too, after a moment.
    write(
        &mut client,
        &t.id,
        &format!("resume {EXE}|__test-program\r"),
    )
    .await;
    wait_info(&mut client, &t.id, "no record", |i| i.resume.is_some()).await;
    write(&mut client, &t.id, "exit 0\r").await;
    wait_info(&mut client, &t.id, "the record outlived its program", |i| {
        i.resume.is_none()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_come_back_after_a_restart() {
    let env = Env::new();
    let mut client = env.client().await;
    // A shell, a program that asks to run again, and one that does not.
    let shell: TerminalInfo = client
        .call(
            "terminal.start",
            StartParams {
                cols: Some(80),
                rows: Some(24),
                name: Some("my shell".to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let asking = start(&mut client, None).await;
    let plain = start(
        &mut client,
        Some(BTreeMap::from([("kind".to_owned(), "plain".to_owned())])),
    )
    .await;
    wait_for(&mut client, &asking.id, "ready").await;
    write(
        &mut client,
        &asking.id,
        &format!("resume {EXE}|__test-program\r"),
    )
    .await;
    wait_info(&mut client, &asking.id, "no record", |i| i.resume.is_some()).await;
    drop(client);

    // Ending everything but keeping it is what a restart of the computer does.
    let out = env.cli(&["server", "stop", "--all", "--keep"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("come back"));
    assert!(!diptych_core::client::holder_is_running(&env.paths).await);

    let mut client = env.start_and_connect().await;
    let list: ListResult = client
        .call("terminal.list", ListParams::default())
        .await
        .unwrap();
    let ids: Vec<&str> = list.terminals.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, [&shell.id, &asking.id, &plain.id]);

    // The shell started again on its own, in its place.
    let back = get(&mut client, &shell.id).await;
    assert_eq!(back.status, TerminalStatus::Running);
    assert!(!back.waiting);
    assert_eq!(back.name.as_deref(), Some("my shell"));
    assert!(back.resume.is_none());

    // The programs wait for the user.
    let back = get(&mut client, &asking.id).await;
    assert!(back.waiting);
    assert_eq!(back.status, TerminalStatus::Exited);
    let again = back.resume.unwrap();
    assert!(again.reported);
    assert_eq!(again.argv, test_program());
    let back = get(&mut client, &plain.id).await;
    assert!(back.waiting);
    assert_eq!(back.labels.get("kind").map(String::as_str), Some("plain"));
    let again = back.resume.unwrap();
    assert!(!again.reported);
    assert_eq!(again.argv, test_program());

    // Nothing reaches a waiting terminal, and only a waiting one resumes.
    let err = client
        .call::<_, Empty>(
            "terminal.write",
            WriteParams {
                id: asking.id.clone(),
                text: "x".to_owned(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::NOT_RUNNING);
    let err = resume(&mut client, &shell.id, false).await.unwrap_err();
    assert_eq!(rpc_code(err), code::NOT_WAITING);

    // Run the program again; the record belongs to it now.
    let info = resume(&mut client, &asking.id, false).await.unwrap();
    assert_eq!(info.status, TerminalStatus::Running);
    assert!(!info.waiting);
    wait_for(&mut client, &asking.id, "ready").await;
    assert!(get(&mut client, &asking.id).await.resume.is_some());
    let err = resume(&mut client, &asking.id, false).await.unwrap_err();
    assert_eq!(rpc_code(err), code::NOT_WAITING);

    // Or start a shell in the other one's place.
    let info = resume(&mut client, &plain.id, true).await.unwrap();
    assert_eq!(info.status, TerminalStatus::Running);
    assert!(info.resume.is_none());
    assert_eq!(info.labels.get("kind").map(String::as_str), Some("plain"));
}

/// Reads events until one about terminal `id` passes `check`.
async fn wait_event(events: &mut Client, id: &str, check: impl Fn(&Event) -> bool) -> Event {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let event = tokio::time::timeout_at(deadline, events.next_event())
            .await
            .expect("the event did not arrive")
            .unwrap()
            .expect("the server closed the event connection");
        let about = match &event {
            Event::Started { terminal }
            | Event::Changed { terminal }
            | Event::Exited { terminal } => terminal.id == id,
            Event::Removed { id: gone } => gone == id,
            Event::Resync => false,
        };
        if about && check(&event) {
            return event;
        }
    }
}

fn main_state(event: &Event) -> Option<ProgramState> {
    match event {
        Event::Started { terminal } | Event::Changed { terminal } | Event::Exited { terminal } => {
            terminal
                .program_status
                .iter()
                .find(|r| r.id.is_none())
                .map(|r| r.state)
        }
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn programs_report_their_status() {
    let env = Env::new();
    let mut client = env.client().await;
    let mut events = env.client().await;
    events.subscribe().await.unwrap();
    let term = start(&mut client, None).await;
    wait_event(&mut events, &term.id, |e| {
        matches!(e, Event::Started { .. })
    })
    .await;
    wait_for(&mut client, &term.id, "ready").await;

    // "QnVpbGRpbmc=" is "Building".
    write(
        &mut client,
        &term.id,
        "status state=working:app=build:progress=40:msg=QnVpbGRpbmc=\r",
    )
    .await;
    let Event::Changed { terminal } = wait_event(&mut events, &term.id, |e| {
        main_state(e) == Some(ProgramState::Working)
    })
    .await
    else {
        panic!("expected a change");
    };
    let main = &terminal.program_status[0];
    assert_eq!(main.progress, Some(40));
    assert_eq!(main.app.as_deref(), Some("build"));
    assert_eq!(main.msg.as_deref(), Some("Building"));
    // The report is for the server, not for the screen.
    let screen = wait_for(&mut client, &term.id, "reported").await;
    assert!(!screen.contains("7501"), "{screen}");

    // A child record inherits the app; "QXBwcm92ZT8=" is "Approve?".
    write(
        &mut client,
        &term.id,
        "status state=blocked:id=deploy:kind=permission:msg=QXBwcm92ZT8=\r",
    )
    .await;
    wait_event(&mut events, &term.id, |e| match e {
        Event::Changed { terminal } => terminal.program_status.len() == 2,
        _ => false,
    })
    .await;
    let info = get(&mut client, &term.id).await;
    let child = &info.program_status[1];
    assert_eq!(child.id.as_deref(), Some("deploy"));
    assert_eq!(child.state, ProgramState::Blocked);
    assert_eq!(child.kind, Some(BlockedKind::Permission));
    assert_eq!(child.app.as_deref(), Some("build"));

    write(&mut client, &term.id, "status state=done\r").await;
    wait_event(&mut events, &term.id, |e| {
        main_state(e) == Some(ProgramState::Done)
    })
    .await;

    // When the program ends, what was finished stays and what waited is over.
    write(&mut client, &term.id, "exit 0\r").await;
    let Event::Exited { terminal } =
        wait_event(&mut events, &term.id, |e| matches!(e, Event::Exited { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(terminal.status, TerminalStatus::Exited);
    let states: Vec<_> = terminal.program_status.iter().map(|r| r.state).collect();
    assert_eq!(states, [ProgramState::Done]);

    let _: Empty = client
        .call(
            "terminal.kill",
            IdParams {
                id: term.id.clone(),
            },
        )
        .await
        .unwrap();
    wait_event(&mut events, &term.id, |e| {
        matches!(e, Event::Removed { .. })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wait_returns_on_a_state_or_the_end() {
    let env = Env::new();
    let mut client = env.client().await;
    let term = start(&mut client, None).await;
    wait_for(&mut client, &term.id, "ready").await;

    // Nothing happens before the time runs out.
    let out = env.cli(&["wait", &term.id, "--status", "done", "--timeout", "1"]);
    assert_eq!(out.status.code(), Some(124), "{out:?}");

    // A waiter started first sees the state when it comes.
    let mut waiter = Command::new(EXE)
        .args(["wait", &term.id, "--status", "blocked,done"])
        .env("DIPTYCH_CORE_HOME", &env.paths.home)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    write(
        &mut client,
        &term.id,
        "status state=blocked:kind=question:msg=QXBwcm92ZT8=\r",
    )
    .await;
    let status = tokio::task::spawn_blocking(move || {
        let status = wait_child(&mut waiter);
        let mut out = String::new();
        std::io::Read::read_to_string(&mut waiter.stdout.take().unwrap(), &mut out).unwrap();
        (status, out)
    })
    .await
    .unwrap();
    assert!(status.0.success());
    assert_eq!(status.1.trim(), "blocked (question): Approve?");

    // A state already reached returns at once.
    let out = env.cli(&["wait", &term.id, "--status", "blocked"]);
    assert!(out.status.success());

    // Without a state it waits for the end, and passes on the exit code.
    write(&mut client, &term.id, "exit 3\r").await;
    let out = env.cli(&["wait", &term.id]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "exited 3");

    let out = env.cli(&["wait", &term.id, "--status", "sleeping"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown state sleeping"));
}

#[tokio::test(flavor = "multi_thread")]
async fn programs_can_find_their_terminal_and_server() {
    let env = Env::new();
    let mut client = env.client().await;
    let term = start(&mut client, None).await;
    wait_for(&mut client, &term.id, "ready").await;
    write(&mut client, &term.id, "env DIPTYCH_CORE_TERMINAL_ID\r").await;
    wait_for(
        &mut client,
        &term.id,
        &format!("env DIPTYCH_CORE_TERMINAL_ID={}", term.id),
    )
    .await;
    write(&mut client, &term.id, "env DIPTYCH_CORE_HOME\r").await;
    let screen = wait_for(&mut client, &term.id, "env DIPTYCH_CORE_HOME=").await;
    // The screen wraps long lines; compare without line breaks.
    let flat: String = screen.split('\n').collect();
    assert!(
        flat.contains(&format!(
            "env DIPTYCH_CORE_HOME={}",
            env.paths.home.to_string_lossy()
        )),
        "{screen}"
    );
}

/// Waits for a child process, failing the test if it takes too long.
fn wait_child(child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "the process did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const HELLO: &[u8] =
    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"client\":\"test\"}}\n";

#[test]
fn connect_relays_standard_input_and_output() {
    use std::io::{BufRead, Write};
    use std::process::Stdio;

    let env = Env::new();
    let mut child = Command::new(EXE)
        .arg("connect")
        .env("DIPTYCH_CORE_HOME", &env.paths.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    stdin.write_all(HELLO).unwrap();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"terminal.list\",\"params\":{}}\n")
        .unwrap();
    stdin.flush().unwrap();
    let mut hello = String::new();
    stdout.read_line(&mut hello).unwrap();
    let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
    assert_eq!(hello["result"]["protocol"], 1);
    let mut list = String::new();
    stdout.read_line(&mut list).unwrap();
    let list: serde_json::Value = serde_json::from_str(&list).unwrap();
    assert_eq!(list["id"], 2);
    assert!(list["result"]["terminals"].is_array());
    // Closing standard input ends the connection.
    drop(stdin);
    assert!(wait_child(&mut child).success());
}

#[test]
fn connect_without_start_reports_a_stopped_server() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(EXE)
        .args(["connect", "--no-start"])
        .env("DIPTYCH_CORE_HOME", dir.path().join("home"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not running"));
}

/// Set for the copy of this test program that runs `relay`.
const RELAY_ENV: &str = "DIPTYCH_CORE_TEST_RELAY";

/// Stands between a test and `diptych-core connect`, as an app relaying the
/// connection does: it starts `connect` with pipes of its own and copies bytes
/// both ways. Its own standard input and output stay inheritable, so on
/// Windows every program it starts gets them too.
#[test]
#[ignore = "a helper process for a_server_started_through_a_relay_keeps_none_of_its_pipes"]
fn relay() {
    use std::io::Write;
    use std::process::Stdio;

    if std::env::var_os(RELAY_ENV).is_none() {
        return;
    }
    let mut child = Command::new(EXE)
        .arg("connect")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to_connect = child.stdin.take().unwrap();
    let mut from_connect = child.stdout.take().unwrap();
    // Ends when the test closes our input; closing the pipe then ends `connect`.
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut to_connect);
    });
    let mut out = std::io::stdout().lock();
    std::io::copy(&mut from_connect, &mut out).unwrap();
    out.flush().unwrap();
    assert!(wait_child(&mut child).success());
}

/// Whether the output holds the answer to `HELLO`.
fn answered_hello(output: &[u8]) -> bool {
    String::from_utf8_lossy(output).lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|v| v["id"] == 1 && v["result"]["protocol"] == 1)
    })
}

/// Apps may start `connect` from a program whose own pipes go to every program
/// it starts, as Node.js does on Windows. The server that `connect` starts in
/// the background must not keep them: whoever reads that program's output
/// would wait for an end that comes only when the server stops.
#[test]
fn a_server_started_through_a_relay_keeps_none_of_its_pipes() {
    use std::io::{Read, Write};
    use std::process::Stdio;
    use std::sync::mpsc::{self, RecvTimeoutError};

    let env = Env::without_server();
    let mut relay = Command::new(std::env::current_exe().unwrap())
        .args(["relay", "--exact", "--ignored", "--nocapture"])
        .args(["--test-threads=1", "--quiet"])
        .env(RELAY_ENV, "1")
        .env("DIPTYCH_CORE_HOME", &env.paths.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = relay.stdin.take().unwrap();
    let mut stdout = relay.stdout.take().unwrap();
    // The channel closes when the relay's output ends.
    let (chunks, received) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            if chunks.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    stdin.write_all(HELLO).unwrap();
    stdin.flush().unwrap();

    // `connect` starts the server, which answers.
    let mut output = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    while !answered_hello(&output) {
        match received.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(chunk) => output.extend(chunk),
            Err(e) => panic!(
                "no answer to hello ({e}); the relay wrote:\n{}",
                String::from_utf8_lossy(&output)
            ),
        }
    }

    // Closing the relay's input ends `connect`, then the relay: its output ends too.
    drop(stdin);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match received.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(chunk) => output.extend(chunk),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                let _ = relay.kill();
                panic!("the relay's output did not end: a background process keeps its pipe");
            }
        }
    }
    assert!(
        wait_child(&mut relay).success(),
        "the relay failed; it wrote:\n{}",
        String::from_utf8_lossy(&output)
    );
    // The server lives on after the programs that started it.
    let status = env.cli(&["server", "status"]);
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("The server is running"),
        "{status:?}"
    );
}

/// `connect --mux`, driven the way an app drives it.
struct Mux {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    frames: std::sync::mpsc::Receiver<mux::Frame>,
    /// Bytes received so far on each stream.
    data: BTreeMap<u32, Vec<u8>>,
    /// Streams the core closed, with the payload of their `CLOSE`.
    closed: BTreeMap<u32, Vec<u8>>,
}

impl Mux {
    fn spawn(env: &Env) -> Self {
        use std::io::Read;
        use std::process::Stdio;

        let mut child = Command::new(EXE)
            .args(["connect", "--mux"])
            .env("DIPTYCH_CORE_HOME", &env.paths.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().unwrap();
        let (sender, frames) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            loop {
                let mut header = [0u8; mux::HEADER_LEN];
                if stdout.read_exact(&mut header).is_err() {
                    break;
                }
                let stream = u32::from_le_bytes(header[1..5].try_into().unwrap());
                let len = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
                let mut payload = vec![0u8; len];
                if stdout.read_exact(&mut payload).is_err() {
                    break;
                }
                let frame = mux::Frame {
                    kind: header[0],
                    stream,
                    payload,
                };
                if sender.send(frame).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            frames,
            data: BTreeMap::new(),
            closed: BTreeMap::new(),
        }
    }

    fn send(&mut self, kind: u8, stream: u32, payload: &[u8]) {
        use std::io::Write;

        let stdin = self.stdin.as_mut().unwrap();
        stdin
            .write_all(&mux::encode(kind, stream, payload))
            .unwrap();
        stdin.flush().unwrap();
    }

    fn open(&mut self, stream: u32, start: bool) {
        let params = serde_json::to_vec(&mux::OpenParams { start }).unwrap();
        self.send(mux::OPEN, stream, &params);
    }

    /// Sends one JSON-RPC request on a stream.
    fn call(&mut self, stream: u32, id: u64, method: &str, params: serde_json::Value) {
        let mut line = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        }))
        .unwrap();
        line.push(b'\n');
        self.send(mux::DATA, stream, &line);
    }

    /// The JSON messages received on a stream.
    fn messages(&self, stream: u32) -> Vec<serde_json::Value> {
        let data = self
            .data
            .get(&stream)
            .map(Vec::as_slice)
            .unwrap_or_default();
        data.split(|&b| b == b'\n')
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect()
    }

    /// Takes in frames until `check` holds.
    fn until(&mut self, what: &str, check: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !check(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.frames.recv_timeout(left) {
                Ok(frame) if frame.kind == mux::DATA => {
                    self.data
                        .entry(frame.stream)
                        .or_default()
                        .extend(frame.payload);
                }
                Ok(frame) if frame.kind == mux::CLOSE => {
                    assert!(
                        self.closed.insert(frame.stream, frame.payload).is_none(),
                        "stream {} was closed twice",
                        frame.stream
                    );
                }
                Ok(frame) => panic!("unexpected frame kind {}", frame.kind),
                Err(e) => panic!("waiting for {what}: {e}"),
            }
        }
    }

    /// The answer to request `id` on a stream, once it came.
    fn answer(&self, stream: u32, id: u64) -> Option<serde_json::Value> {
        self.messages(stream).into_iter().find(|m| m["id"] == id)
    }
}

#[test]
fn connect_mux_carries_several_connections() {
    let env = Env::without_server();
    let mut mux = Mux::spawn(&env);

    // Without `start`, a stopped server stays stopped, and the stream says so.
    mux.open(1, false);
    mux.call(1, 1, "hello", serde_json::json!({ "client": "test" }));
    mux.until("the refusal", |m| m.closed.contains_key(&1));
    let reason: mux::CloseReason = serde_json::from_slice(&mux.closed[&1]).unwrap();
    assert_eq!(reason.error, "not-running");
    assert!(!env.cli(&["server", "status"]).status.success());

    // With `start` it starts; what was sent before the server answered waits for it.
    mux.open(2, true);
    mux.call(2, 1, "hello", serde_json::json!({ "client": "test" }));
    mux.until("hello", |m| m.answer(2, 1).is_some());
    assert_eq!(mux.answer(2, 1).unwrap()["result"]["protocol"], 1);

    // One stream hears events while another starts a terminal.
    mux.open(3, false);
    mux.call(3, 1, "hello", serde_json::json!({ "client": "test" }));
    mux.call(3, 2, "events.subscribe", serde_json::json!({}));
    mux.until("the subscription", |m| m.answer(3, 2).is_some());
    let start = serde_json::json!({ "argv": test_program(), "name": "over mux" });
    mux.call(2, 2, "terminal.start", start);
    mux.until("the start", |m| m.answer(2, 2).is_some());
    let id = mux.answer(2, 2).unwrap()["result"]["id"].clone();
    assert!(id.is_string(), "{:?}", mux.answer(2, 2));
    mux.until("the event", |m| {
        m.messages(3).iter().any(|e| {
            e["params"]["event"] == "terminal.started" && e["params"]["terminal"]["id"] == id
        })
    });

    // A stream the app closes is closed back, and the others go on.
    mux.send(mux::CLOSE, 3, b"");
    mux.until("the close", |m| m.closed.contains_key(&3));
    assert!(mux.closed[&3].is_empty());
    mux.call(2, 3, "terminal.kill", serde_json::json!({ "id": id }));
    mux.until("the kill", |m| m.answer(2, 3).is_some());
    assert!(mux.answer(2, 3).unwrap().get("error").is_none());

    // Frames of kinds it does not know are skipped.
    mux.send(200, 2, b"from a newer app");
    mux.call(2, 4, "terminal.list", serde_json::json!({}));
    mux.until("the list", |m| m.answer(2, 4).is_some());

    // The end of the input ends everything.
    mux.stdin = None;
    assert!(wait_child(&mut mux.child).success());
}

async fn run(client: &mut Client, params: RunParams) -> anyhow::Result<RunResult> {
    client.call("command.run", params).await
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_run_and_report() {
    let env = Env::without_server();
    let mut client = env.start_and_connect().await;
    assert!(client.hello.features.iter().any(|f| f == "commands"));

    // Input goes in; output and the exit code come back.
    let r = run(
        &mut client,
        RunParams {
            argv: test_program(),
            input: Some(format!(
                "hello\nenv DIPTYCH_RUN_TEST\nenv DIPTYCH_CORE_TERMINAL_ID\nenv DIPTYCH_CORE_HOME\ntoken-is {OUTER_TOKEN}\nexit 7\n"
            )),
            env: Some(BTreeMap::from([("DIPTYCH_RUN_TEST".into(), "yes".into())])),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(r.exit_code, Some(7), "{r:?}");
    assert!(!r.timed_out);
    assert!(r.stdout.contains("ğüşİ 🙂 日本"), "{r:?}");
    assert!(r.stdout.contains("echo: hello"), "{r:?}");
    assert!(r.stdout.contains("env DIPTYCH_RUN_TEST=yes"), "{r:?}");
    // It runs in no terminal, reaches this server, and gets no resume token.
    assert!(
        r.stdout.contains("env DIPTYCH_CORE_TERMINAL_ID=\n"),
        "{r:?}"
    );
    let core_home = format!("env DIPTYCH_CORE_HOME={}\n", env.paths.home.display());
    assert!(r.stdout.contains(&core_home), "{r:?}");
    assert!(r.stdout.contains("token none"), "{r:?}");
    assert!(!r.stdout_truncated && !r.stderr_truncated);

    // Output past the limit is cut, and says so.
    let r = run(
        &mut client,
        RunParams {
            argv: test_program(),
            input: Some("exit 0\n".into()),
            max_output: Some(5),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(r.stdout, "ready");
    assert!(r.stdout_truncated);

    // Output that is not text comes back as base64 when asked.
    let r = run(
        &mut client,
        RunParams {
            argv: test_program(),
            input: Some("exit 0\n".into()),
            encoding: Some(Encoding::Base64),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let bytes =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &r.stdout).unwrap();
    assert!(bytes.starts_with(b"ready "), "{r:?}");

    // Programs run in the folder given.
    let folder = env.dir.path().join("work");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("marker-file.txt"), "").unwrap();
    let list: Vec<String> = if cfg!(windows) {
        vec!["cmd".into(), "/c".into(), "dir /b".into()]
    } else {
        vec!["ls".into()]
    };
    let r = run(
        &mut client,
        RunParams {
            argv: list,
            cwd: Some(folder.to_string_lossy().into_owned()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(r.exit_code, Some(0), "{r:?}");
    assert!(r.stdout.contains("marker-file.txt"), "{r:?}");

    // What cannot start is an error, not a result.
    for params in [
        RunParams {
            argv: vec!["diptych-no-such-program".into()],
            ..Default::default()
        },
        RunParams {
            argv: test_program(),
            cwd: Some(folder.join("missing").to_string_lossy().into_owned()),
            ..Default::default()
        },
    ] {
        let err = run(&mut client, params).await.unwrap_err();
        assert_eq!(rpc_code(err), code::START_FAILED);
    }
    let err = run(&mut client, RunParams::default()).await.unwrap_err();
    assert_eq!(rpc_code(err), code::INVALID_PARAMS);

    // A program that runs too long is ended.
    let slow: Vec<String> = if cfg!(windows) {
        ["ping", "-n", "30", "127.0.0.1"].map(String::from).to_vec()
    } else {
        ["sleep", "30"].map(String::from).to_vec()
    };
    let started = Instant::now();
    let r = run(
        &mut client,
        RunParams {
            argv: slow,
            timeout_ms: Some(500),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(r.timed_out, "{r:?}");
    assert_eq!(r.exit_code, None);
    assert!(started.elapsed() < Duration::from_secs(10));

    // A program it leaves behind holding the output does not hold the answer.
    #[cfg(unix)]
    {
        let started = Instant::now();
        let r = run(
            &mut client,
            RunParams {
                argv: ["sh", "-c", "echo left; sleep 20 &"]
                    .map(String::from)
                    .to_vec(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert!(r.stdout.contains("left"), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    // The connection still serves other requests.
    let _: ListResult = client
        .call("terminal.list", ListParams::default())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn files_are_read_written_and_listed() {
    let env = Env::without_server();
    let mut client = env.start_and_connect().await;
    assert!(client.hello.features.iter().any(|f| f == "files"));
    let root = env.dir.path().join("files");
    let path = |name: &str| root.join(name).to_string_lossy().into_owned();
    let text = "first ğ 🙂\n";

    // Folders are made only when asked.
    let write = |name: &str, content: &str| FileWriteParams {
        path: path(name),
        content: content.into(),
        ..Default::default()
    };
    let err = client
        .call::<_, FileInfo>("file.write", write("a/b.txt", text))
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::NOT_FOUND);
    let info: FileInfo = client
        .call(
            "file.write",
            FileWriteParams {
                create_folders: Some(true),
                ..write("a/b.txt", text)
            },
        )
        .await
        .unwrap();
    assert_eq!(info.kind, FileKind::File);
    assert_eq!(info.size, text.len() as u64);
    assert_eq!(std::fs::read_to_string(root.join("a/b.txt")).unwrap(), text);

    let read = |name: &str| FileReadParams {
        path: path(name),
        ..Default::default()
    };
    let r: FileReadResult = client.call("file.read", read("a/b.txt")).await.unwrap();
    assert_eq!(r.content, text);
    assert_eq!(r.size, text.len() as u64);
    assert_eq!(r.modified, info.modified);

    // Part of a file, never half a character.
    let r: FileReadResult = client
        .call(
            "file.read",
            FileReadParams {
                offset: Some(6),
                length: Some(4),
                ..read("a/b.txt")
            },
        )
        .await
        .unwrap();
    assert_eq!(r.content, "ğ ");
    assert_eq!(r.read, 3);

    // A write over a file that changed since it was read is refused.
    let err = client
        .call::<_, FileInfo>(
            "file.write",
            FileWriteParams {
                if_modified: Some(info.modified.unwrap() - 1),
                ..write("a/b.txt", "lost")
            },
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::CHANGED);
    let _: FileInfo = client
        .call(
            "file.write",
            FileWriteParams {
                if_modified: info.modified,
                ..write("a/b.txt", "second")
            },
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("a/b.txt")).unwrap(),
        "second"
    );
    let new = |name: &str| FileWriteParams {
        create_new: Some(true),
        ..write(name, "new")
    };
    let err = client
        .call::<_, FileInfo>("file.write", new("a/b.txt"))
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::CHANGED);
    let _: FileInfo = client.call("file.write", new("a/new.txt")).await.unwrap();

    // Bytes that are not text go both ways as base64.
    let bytes = [0u8, 159, 146, 150, 255];
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes);
    let _: FileInfo = client
        .call(
            "file.write",
            FileWriteParams {
                encoding: Some(Encoding::Base64),
                ..write("a/bin.dat", &encoded)
            },
        )
        .await
        .unwrap();
    let err = client
        .call::<_, FileReadResult>("file.read", read("a/bin.dat"))
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::NOT_TEXT);
    let r: FileReadResult = client
        .call(
            "file.read",
            FileReadParams {
                encoding: Some(Encoding::Base64),
                ..read("a/bin.dat")
            },
        )
        .await
        .unwrap();
    assert_eq!(r.content, encoded);

    // Lists are sorted and hold no half-written files.
    let list: FolderList = client
        .call("file.list", PathParams { path: path("a") })
        .await
        .unwrap();
    let names: Vec<&str> = list.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["b.txt", "bin.dat", "new.txt"]);
    assert!(!list.truncated);
    assert_eq!(list.entries[0].info.size, 6);
    let list: FolderList = client
        .call("file.list", PathParams { path: path("") })
        .await
        .unwrap();
    assert_eq!(list.entries.len(), 1);
    assert_eq!(list.entries[0].info.kind, FileKind::Folder);
    assert_eq!(std::path::Path::new(&list.path), root);
    // Listing `.` tells where the home folder is.
    let list: FolderList = client
        .call("file.list", PathParams { path: ".".into() })
        .await
        .unwrap();
    assert_eq!(
        std::path::Path::new(&list.path),
        diptych_core::platform::home_dir().unwrap()
    );

    let stat = |name: &str| PathParams { path: path(name) };
    let info: FileInfo = client.call("file.stat", stat("a")).await.unwrap();
    assert_eq!(info.kind, FileKind::Folder);

    // Relative paths start at the home folder.
    let info: FileInfo = client
        .call("file.stat", PathParams { path: ".".into() })
        .await
        .unwrap();
    assert_eq!(info.kind, FileKind::Folder);

    #[cfg(unix)]
    {
        // A link stays a link; writing through it changes its file.
        std::os::unix::fs::symlink(root.join("a/b.txt"), root.join("link")).unwrap();
        let info: FileInfo = client.call("file.stat", stat("link")).await.unwrap();
        assert_eq!(info.kind, FileKind::Link);
        assert_eq!(info.target.as_deref(), Some(path("a/b.txt").as_str()));
        let _: FileInfo = client
            .call("file.write", write("link", "through"))
            .await
            .unwrap();
        let info: FileInfo = client.call("file.stat", stat("link")).await.unwrap();
        assert_eq!(info.kind, FileKind::Link);
        assert_eq!(
            std::fs::read_to_string(root.join("a/b.txt")).unwrap(),
            "through"
        );
    }

    // What is not there, or not a file, is an error.
    let err = client
        .call::<_, FileInfo>("file.stat", stat("missing"))
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::NOT_FOUND);
    let err = client
        .call::<_, FileReadResult>("file.read", read("missing"))
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::NOT_FOUND);
    let err = client
        .call::<_, FileReadResult>("file.read", read("a"))
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::FILE_FAILED);
    let err = client
        .call::<_, FolderList>("file.list", stat("a/b.txt"))
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::FILE_FAILED);
    let err = client
        .call::<_, FileInfo>(
            "file.stat",
            PathParams {
                path: String::new(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(rpc_code(err), code::INVALID_PARAMS);
}

async fn watch(
    env: &Env,
    paths: &[PathBuf],
    recursive: bool,
) -> anyhow::Result<(Client, Vec<String>)> {
    let mut client = env.client().await;
    let result = client
        .watch(WatchParams {
            paths: paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            recursive: Some(recursive),
        })
        .await?;
    Ok((client, result.paths))
}

/// Waits for a change to `path`; returns every path reported until then.
async fn changed(client: &mut Client, path: &std::path::Path) -> Vec<String> {
    let want = path.to_string_lossy().into_owned();
    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout(TIMEOUT, client.next_change())
            .await
            .unwrap_or_else(|_| panic!("no change to {want} arrived; saw {seen:?}"))
            .unwrap()
            .expect("the server closed the watching connection");
        match event {
            WatchEvent::Changed { paths } => {
                let found = paths.contains(&want);
                seen.extend(paths);
                if found {
                    return seen;
                }
            }
            WatchEvent::Resync => panic!("asked to read everything again; saw {seen:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_and_folders_are_watched() {
    let env = Env::without_server();
    let mut client = env.start_and_connect().await;
    assert!(client.hello.features.iter().any(|f| f == "watch"));
    let w = env.dir.path().join("watched");
    std::fs::create_dir_all(w.join("sub")).unwrap();
    std::fs::write(w.join("a.txt"), "a").unwrap();

    // A folder reports what is directly in it.
    let (mut folder, paths) = watch(&env, std::slice::from_ref(&w), false).await.unwrap();
    assert_eq!(paths, [w.to_string_lossy()]);
    std::fs::write(w.join("b.txt"), "b").unwrap();
    changed(&mut folder, &w.join("b.txt")).await;
    std::fs::write(w.join("sub").join("deep.txt"), "deep").unwrap();
    std::fs::write(w.join("c.txt"), "c").unwrap();
    let seen = changed(&mut folder, &w.join("c.txt")).await;
    assert!(!seen.iter().any(|p| p.ends_with("deep.txt")), "{seen:?}");

    // And everything inside it when asked.
    let (mut tree, _) = watch(&env, std::slice::from_ref(&w), true).await.unwrap();
    std::fs::write(w.join("sub").join("deep2.txt"), "deep").unwrap();
    changed(&mut tree, &w.join("sub").join("deep2.txt")).await;

    // A file, also when it is replaced, and one that is not there yet.
    let (a, later) = (w.join("a.txt"), w.join("later.txt"));
    let (mut files, _) = watch(&env, &[a.clone(), later.clone()], false)
        .await
        .unwrap();
    let _: FileInfo = client
        .call(
            "file.write",
            FileWriteParams {
                path: a.to_string_lossy().into_owned(),
                content: "replaced".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut seen = changed(&mut files, &a).await;
    std::fs::write(w.join("other.txt"), "x").unwrap();
    std::fs::write(&later, "now").unwrap();
    seen.extend(changed(&mut files, &later).await);
    std::fs::write(&a, "again").unwrap();
    seen.extend(changed(&mut files, &a).await);
    let mine = [a.to_string_lossy(), later.to_string_lossy()];
    assert!(
        seen.iter().all(|p| mine.contains(&p.as_str().into())),
        "{seen:?}"
    );

    // Relative paths start at the home folder.
    let mut home = env.client().await;
    let result = home
        .watch(WatchParams {
            paths: vec![".".into()],
            recursive: None,
        })
        .await
        .unwrap();
    let expected = diptych_core::platform::home_dir().unwrap();
    assert_eq!(std::path::Path::new(&result.paths[0]), expected);
    drop(home);

    // What cannot be watched is an error, and the connection stays usable.
    let mut other = env.client().await;
    for (paths, expected) in [
        (vec![w.join("missing").join("x.txt")], code::NOT_FOUND),
        (vec![], code::INVALID_PARAMS),
    ] {
        let err = other
            .watch(WatchParams {
                paths: paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
                recursive: None,
            })
            .await
            .unwrap_err();
        assert_eq!(rpc_code(err), expected);
    }
    let _: ListResult = other
        .call("terminal.list", ListParams::default())
        .await
        .unwrap();
}
