//! End-to-end tests: real servers, holders and programs, each test in its own
//! state folder.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use panallel_core::client::Client;
use panallel_core::frame;
use panallel_core::ipc::BoxStream;
use panallel_core::paths::Paths;
use panallel_core::protocol::{
    AttachParams, Empty, ExitEvent, IdParams, ListParams, ListResult, ReadParams, ReadResult,
    ResizeParams, RpcError, StartParams, TerminalInfo, TerminalStatus, WriteParams, attach,
    error as code,
};
use tokio::io::{BufReader, ReadHalf, WriteHalf};

const EXE: &str = env!("CARGO_BIN_EXE_panallel-core");
const TIMEOUT: Duration = Duration::from_secs(30);

struct Env {
    dir: tempfile::TempDir,
    paths: Paths,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path().join("home")).unwrap();
        let env = Self { dir, paths };
        let out = env.cli(&["server", "start"]);
        assert!(out.status.success(), "server start failed: {out:?}");
        env
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(EXE)
            .args(args)
            .env("PANALLEL_CORE_HOME", &self.paths.home)
            .output()
            .unwrap()
    }

    async fn client(&self) -> Client {
        Client::connect(&self.paths, false).await.unwrap()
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
        let mut client = env.client().await;
        let _: TerminalInfo = client
            .call(
                "terminal.attach",
                AttachParams {
                    id: id.to_owned(),
                    cols: None,
                    rows: None,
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
    while panallel_core::client::is_running(&env.paths).await {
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
                argv: Some(vec!["no-such-program-panallel".to_owned()]),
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
    assert!(!panallel_core::client::is_running(&env.paths).await);
    assert!(!panallel_core::client::holder_is_running(&env.paths).await);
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

#[test]
fn connect_relays_standard_input_and_output() {
    use std::io::{BufRead, Write};
    use std::process::Stdio;

    let env = Env::new();
    let mut child = Command::new(EXE)
        .arg("connect")
        .env("PANALLEL_CORE_HOME", &env.paths.home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"client\":\"test\"}}\n")
        .unwrap();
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
        .env("PANALLEL_CORE_HOME", dir.path().join("home"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not running"));
}
