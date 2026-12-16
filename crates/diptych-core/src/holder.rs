//! The holder: owns every pseudo-terminal and the program in it.
//!
//! It starts programs, passes bytes in and out, resizes, ends programs and
//! collects exit codes. It does not read what passes through, except to keep
//! the last megabyte of each terminal's output so that a restarted server can
//! rebuild the screens. Keeping it this small means it rarely has to restart,
//! and the programs it holds live through server restarts and updates.
//!
//! The server talks to it over a private connection with its own versioned
//! protocol; only one server is connected at a time.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

use crate::frame;
use crate::ipc::{self, BoxStream};
use crate::paths::Paths;
use crate::resume::{TOKEN_ENV, Token};

/// The server–holder protocol generation.
pub const HOLDER_PROTOCOL: u32 = 1;

/// Frame kinds between the server and the holder.
pub mod kind {
    /// JSON: [`super::ToHolder`] or [`super::FromHolder`].
    pub const CONTROL: u8 = 1;
    /// Holder to server: terminal id, then output bytes.
    pub const OUTPUT: u8 = 2;
    /// Server to holder: terminal id, then input bytes.
    pub const INPUT: u8 = 3;
    /// Holder to server after hello: terminal id, then the kept output.
    pub const TAIL: u8 = 4;
}

/// Output kept per terminal for rebuilding its screen.
const TAIL_BYTES: usize = 1 << 20;
/// With no terminals and no server, the holder exits after this long.
const IDLE_EXIT: Duration = Duration::from_secs(5);
/// How long to wait for the last output after a program ends.
const DRAIN_WAIT: Duration = Duration::from_secs(2);

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ToHolder {
    Hello {
        protocol: u32,
    },
    Spawn {
        req: u64,
        spec: SpawnSpec,
    },
    Resize {
        id: u32,
        cols: u16,
        rows: u16,
    },
    Kill {
        id: u32,
    },
    /// Forget a terminal, ending its program first if it still runs.
    Remove {
        id: u32,
    },
    /// End every program and exit.
    Shutdown,
}

/// What to start. No `Debug`: it carries environment values, which are never logged.
#[derive(Serialize, Deserialize)]
pub struct SpawnSpec {
    /// The id to give the terminal, when free. Older holders choose their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    /// The terminal's resume token, put in its first program's environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<Token>,
    pub argv: Vec<String>,
    /// `argv` is the user's shell: on Unix it runs as a login shell, as it
    /// does when the user logs in or connects over SSH. Older holders run it plainly.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub login: bool,
    pub cwd: Option<String>,
    pub env: Option<BTreeMap<String, String>>,
    pub cols: u16,
    pub rows: u16,
    pub name: Option<String>,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FromHolder {
    /// Followed by one TAIL frame per terminal.
    Hello {
        protocol: u32,
        version: String,
        pid: u32,
        terminals: Vec<HeldTerminal>,
    },
    Spawned {
        req: u64,
        terminal: HeldTerminal,
    },
    Failed {
        req: u64,
        message: String,
    },
    /// Sent after the program's last output.
    Exited {
        id: u32,
        exit_code: Option<i32>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeldTerminal {
    pub id: u32,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub name: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub pid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub created_at: u64,
    pub exited: bool,
    pub exit_code: Option<i32>,
    /// The resume token its first program got, so a restarted server can
    /// check that program's reports. Never shown to clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<Token>,
}

/// Runs the holder until it is told to stop or has nothing left to hold.
pub fn run(paths: &Paths) -> Result<()> {
    paths.ensure()?;
    let Some(_lock) = paths.try_lock("holder")? else {
        // Another holder already serves this state folder.
        return Ok(());
    };
    crate::logging::init(paths, "holder");
    crate::platform::allow_ctrl_c();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve(paths));
    if let Err(e) = &result {
        tracing::error!("holder failed: {e:#}");
    }
    // Reader and waiter threads may still block on the system; do not wait for them.
    std::process::exit(if result.is_ok() { 0 } else { 1 });
}

enum Event {
    ServerConnected(BoxStream),
    Control(u64, ToHolder),
    Input(u64, u32, Vec<u8>),
    ServerGone(u64),
    Output(u32, Vec<u8>),
    Eof(u32),
    Exited(u32, Option<i32>),
    ClosePty(u32),
    Finalize(u32),
    Tick,
}

struct Held {
    info: HeldTerminal,
    master: Option<Box<dyn MasterPty + Send>>,
    input: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    tail: VecDeque<u8>,
    eof: bool,
    finalized: bool,
    remove_when_done: bool,
}

/// A connection to a server. Dropping it closes the connection.
struct Server {
    conn: u64,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    _close: oneshot::Sender<()>,
}

struct Holder {
    events: mpsc::UnboundedSender<Event>,
    /// The state folder, passed to programs so the tools they run reach this server.
    home: String,
    terms: BTreeMap<u32, Held>,
    next_id: u32,
    /// The server that said hello last; only it is heard.
    server: Option<Server>,
    /// Connections that have not said hello yet.
    waiting: HashMap<u64, Server>,
    next_conn: u64,
    idle_since: Option<Instant>,
}

async fn serve(paths: &Paths) -> Result<()> {
    let mut listener =
        ipc::Listener::bind(&paths.holder_endpoint()).context("cannot open the holder endpoint")?;
    let (events, mut rx) = mpsc::unbounded_channel();
    {
        let events = events.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok(stream) => {
                        if events.send(Event::ServerConnected(stream)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        warn!("accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });
    }
    {
        let events = events.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                if events.send(Event::Tick).is_err() {
                    break;
                }
            }
        });
    }
    info!(
        pid = std::process::id(),
        version = crate::VERSION,
        "holder started"
    );
    let mut holder = Holder {
        events,
        home: paths.home.to_string_lossy().into_owned(),
        terms: BTreeMap::new(),
        next_id: 1,
        server: None,
        waiting: HashMap::new(),
        next_conn: 1,
        idle_since: Some(Instant::now()),
    };
    while let Some(event) = rx.recv().await {
        if !holder.handle(event) {
            break;
        }
    }
    holder.shutdown();
    info!("holder stopped");
    Ok(())
}

impl Holder {
    /// Returns false when the holder should exit.
    fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::ServerConnected(stream) => self.server_connected(stream),
            Event::Control(conn, msg) => {
                if let ToHolder::Hello { .. } = msg
                    && let Some(server) = self.waiting.remove(&conn)
                {
                    if self.server.is_some() {
                        info!("a new server said hello, closing the previous connection");
                    }
                    self.server = Some(server);
                    self.idle_since = None;
                }
                if self.current(conn) {
                    return self.control(msg);
                }
            }
            Event::Input(conn, id, data) => {
                if self.current(conn)
                    && let Some(input) = self.terms.get(&id).and_then(|t| t.input.as_ref())
                {
                    let _ = input.send(data);
                }
            }
            Event::ServerGone(conn) => {
                self.waiting.remove(&conn);
                if self.current(conn) {
                    info!("server disconnected");
                    self.server = None;
                }
            }
            Event::Output(id, data) => {
                if let Some(term) = self.terms.get_mut(&id) {
                    term.tail.extend(&data);
                    let excess = term.tail.len().saturating_sub(TAIL_BYTES);
                    term.tail.drain(..excess);
                    self.send(frame::encode_with_id(kind::OUTPUT, id, &data));
                }
            }
            Event::Eof(id) => {
                if let Some(term) = self.terms.get_mut(&id) {
                    term.eof = true;
                    if term.info.exited {
                        self.finalize(id);
                    }
                }
            }
            Event::Exited(id, exit_code) => self.exited(id, exit_code),
            Event::ClosePty(id) => {
                if let Some(term) = self.terms.get_mut(&id) {
                    close_pty(term);
                }
            }
            Event::Finalize(id) => self.finalize(id),
            Event::Tick => {
                if self.terms.is_empty() && self.server.is_none() {
                    let since = *self.idle_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= IDLE_EXIT {
                        info!("nothing to hold, exiting");
                        return false;
                    }
                } else {
                    self.idle_since = None;
                }
            }
        }
        true
    }

    fn current(&self, conn: u64) -> bool {
        self.server.as_ref().is_some_and(|s| s.conn == conn)
    }

    fn server_connected(&mut self, stream: BoxStream) {
        let conn = self.next_conn;
        self.next_conn += 1;
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (tx, mut out) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            while let Some(bytes) = out.recv().await {
                if writer.write_all(&bytes).await.is_err() {
                    break;
                }
            }
        });
        let (close, mut closed) = oneshot::channel::<()>();
        let events = self.events.clone();
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    frame = frame::read(&mut reader) => frame,
                    _ = &mut closed => break,
                };
                let frame = match frame {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    Err(e) => {
                        warn!("server connection failed: {e}");
                        break;
                    }
                };
                let event = match frame.kind {
                    kind::CONTROL => match serde_json::from_slice(&frame.payload) {
                        Ok(msg) => Event::Control(conn, msg),
                        Err(e) => {
                            warn!("unreadable message from the server: {e}");
                            continue;
                        }
                    },
                    kind::INPUT => match frame::split_id(&frame.payload) {
                        Ok((id, data)) => Event::Input(conn, id, data.to_vec()),
                        Err(_) => continue,
                    },
                    _ => continue,
                };
                if events.send(event).is_err() {
                    return;
                }
            }
            let _ = events.send(Event::ServerGone(conn));
        });
        // It becomes the server once it says hello.
        self.waiting.insert(
            conn,
            Server {
                conn,
                tx,
                _close: close,
            },
        );
    }

    fn control(&mut self, msg: ToHolder) -> bool {
        match msg {
            ToHolder::Hello { protocol } => {
                if protocol != HOLDER_PROTOCOL {
                    warn!(protocol, "server speaks another holder protocol");
                }
                let terminals = self.terms.values().map(|t| t.info.clone()).collect();
                self.send_control(&FromHolder::Hello {
                    protocol: HOLDER_PROTOCOL,
                    version: crate::VERSION.to_owned(),
                    pid: std::process::id(),
                    terminals,
                });
                let tails: Vec<Vec<u8>> = self
                    .terms
                    .iter()
                    .map(|(id, t)| {
                        let (a, b) = t.tail.as_slices();
                        let mut data = Vec::with_capacity(a.len() + b.len());
                        data.extend_from_slice(a);
                        data.extend_from_slice(b);
                        frame::encode_with_id(kind::TAIL, *id, &data)
                    })
                    .collect();
                for tail in tails {
                    self.send(tail);
                }
            }
            ToHolder::Spawn { req, spec } => match self.spawn(spec) {
                Ok(terminal) => self.send_control(&FromHolder::Spawned { req, terminal }),
                Err(e) => {
                    warn!(req, "start failed: {e:#}");
                    self.send_control(&FromHolder::Failed {
                        req,
                        message: format!("{e:#}"),
                    });
                }
            },
            ToHolder::Resize { id, cols, rows } => {
                if let Some(term) = self.terms.get_mut(&id) {
                    let (cols, rows) = (cols.max(1), rows.max(1));
                    if let Some(master) = &term.master
                        && let Err(e) = master.resize(pty_size(cols, rows))
                    {
                        warn!(id, "resize failed: {e:#}");
                    }
                    term.info.cols = cols;
                    term.info.rows = rows;
                }
            }
            ToHolder::Kill { id } => {
                if let Some(term) = self.terms.get_mut(&id)
                    && !term.info.exited
                {
                    let _ = term.killer.kill();
                }
            }
            ToHolder::Remove { id } => {
                if let Some(term) = self.terms.get_mut(&id) {
                    if term.finalized {
                        self.remove(id);
                    } else {
                        term.remove_when_done = true;
                        if !term.info.exited {
                            let _ = term.killer.kill();
                        }
                    }
                }
            }
            ToHolder::Shutdown => {
                info!("asked to shut down");
                return false;
            }
        }
        true
    }

    fn spawn(&mut self, spec: SpawnSpec) -> Result<HeldTerminal> {
        let Some(program) = spec.argv.first() else {
            bail!("no program given");
        };
        let id = spec
            .id
            .filter(|id| *id > 0 && !self.terms.contains_key(id))
            .unwrap_or(self.next_id);
        let (cols, rows) = (spec.cols.max(1), spec.rows.max(1));
        let pair = native_pty_system()
            .openpty(pty_size(cols, rows))
            .context("cannot open a pseudo-terminal")?;
        let mut cmd = shell_or_program(&spec);
        if let Some(env) = &spec.env {
            cmd.env_clear();
            for (key, value) in env {
                cmd.env(key, value);
            }
        }
        if cfg!(unix) && spec.login && spec.argv.len() == 1 {
            // The login shell runs whatever SHELL names.
            cmd.env("SHELL", program);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env(crate::paths::TERMINAL_ID_ENV, id.to_string());
        cmd.env(crate::paths::HOME_ENV, &self.home);
        // A token from our own environment belongs to another terminal.
        cmd.env_remove(TOKEN_ENV);
        if let Some(token) = &spec.token {
            cmd.env(TOKEN_ENV, token.as_str());
        }
        let cwd = spec
            .cwd
            .clone()
            .or_else(|| crate::platform::home_dir().map(|h| h.to_string_lossy().into_owned()));
        if let Some(cwd) = &cwd {
            cmd.cwd(cwd);
        }
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("cannot start {program}"))?;
        // The program has its own handle now; ours would keep the output open.
        drop(pair.slave);
        self.next_id = self.next_id.max(id + 1);

        let reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let killer = child.clone_killer();
        let pid = child.process_id();

        let events = self.events.clone();
        std::thread::Builder::new()
            .name(format!("pty-out-{id}"))
            .spawn(move || read_output(id, reader, events))?;

        let (input, inputs) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name(format!("pty-in-{id}"))
            .spawn(move || {
                for data in inputs {
                    if writer
                        .write_all(&data)
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            })?;

        let events = self.events.clone();
        std::thread::Builder::new()
            .name(format!("pty-wait-{id}"))
            .spawn(move || {
                let exit_code = child.wait().ok().map(|s| s.exit_code() as i32);
                let _ = events.send(Event::Exited(id, exit_code));
            })?;

        let info = HeldTerminal {
            id,
            argv: spec.argv,
            cwd,
            name: spec.name,
            labels: spec.labels,
            pid,
            cols,
            rows,
            created_at: now_millis(),
            exited: false,
            exit_code: None,
            token: spec.token,
        };
        info!(id, pid, cols, rows, "terminal started");
        self.terms.insert(
            id,
            Held {
                info: info.clone(),
                master: Some(pair.master),
                input: Some(input),
                killer,
                tail: VecDeque::new(),
                eof: false,
                finalized: false,
                remove_when_done: false,
            },
        );
        Ok(info)
    }

    fn exited(&mut self, id: u32, exit_code: Option<i32>) {
        let Some(term) = self.terms.get_mut(&id) else {
            return;
        };
        info!(id, exit_code, "program ended");
        term.info.exited = true;
        term.info.exit_code = exit_code;
        if term.eof {
            self.finalize(id);
            return;
        }
        // On Windows the output stays open until the pseudo-console closes;
        // give the last output a moment, then close it. Report the end once
        // the output is drained, or after a timeout.
        let events = self.events.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = events.send(Event::ClosePty(id));
            tokio::time::sleep(DRAIN_WAIT).await;
            let _ = events.send(Event::Finalize(id));
        });
    }

    fn finalize(&mut self, id: u32) {
        let Some(term) = self.terms.get_mut(&id) else {
            return;
        };
        if term.finalized {
            return;
        }
        term.finalized = true;
        close_pty(term);
        let exit_code = term.info.exit_code;
        let remove = term.remove_when_done;
        self.send_control(&FromHolder::Exited { id, exit_code });
        if remove {
            self.remove(id);
        }
    }

    fn remove(&mut self, id: u32) {
        if let Some(mut term) = self.terms.remove(&id) {
            close_pty(&mut term);
            info!(id, "terminal removed");
        }
    }

    fn shutdown(&mut self) {
        for term in self.terms.values_mut() {
            if !term.info.exited {
                let _ = term.killer.kill();
            }
            close_pty(term);
        }
        // Give the pseudo-consoles a moment to close before the process exits.
        std::thread::sleep(Duration::from_millis(200));
    }

    fn send(&self, bytes: Vec<u8>) {
        if let Some(server) = &self.server {
            let _ = server.tx.send(bytes);
        }
    }

    fn send_control(&self, msg: &FromHolder) {
        match serde_json::to_vec(msg) {
            Ok(json) => self.send(frame::encode(kind::CONTROL, &json)),
            Err(e) => warn!("cannot encode a message: {e}"),
        }
    }
}

/// Closes the pseudo-terminal on a separate thread: closing a Windows
/// pseudo-console can block until its output is read.
fn close_pty(term: &mut Held) {
    let master = term.master.take();
    let input = term.input.take();
    if master.is_some() || input.is_some() {
        std::thread::spawn(move || drop((master, input)));
    }
}

/// The command for a terminal: on Unix the user's shell runs as a login shell
/// (its name starts with `-`), which only this form of the builder can do.
fn shell_or_program(spec: &SpawnSpec) -> CommandBuilder {
    if cfg!(unix) && spec.login && spec.argv.len() == 1 {
        return CommandBuilder::new_default_prog();
    }
    let mut cmd = CommandBuilder::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..]);
    cmd
}

fn read_output(id: u32, mut reader: Box<dyn Read + Send>, events: mpsc::UnboundedSender<Event>) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if events.send(Event::Output(id, buf[..n].to_vec())).is_err() {
                    return;
                }
            }
        }
    }
    let _ = events.send(Event::Eof(id));
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
