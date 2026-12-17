//! The server: keeps every terminal's screen and serves the API.
//!
//! The terminals themselves live in the holder. When the server starts it
//! connects to the holder (starting it if needed) and rebuilds each screen from
//! the output the holder kept, so a crash or an update of the server does not
//! end any program.
//!
//! It also keeps the terminals saved to disk (see [`crate::restore`]). When it
//! starts a fresh holder, after the computer restarted, the terminals come
//! back: shells start again on their own, anything else waits for the user.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify as Wake, broadcast, mpsc, oneshot, watch};
use tracing::{error, info, warn};

use crate::frame;
use crate::holder::{FromHolder, HOLDER_PROTOCOL, HeldTerminal, SpawnSpec, ToHolder, kind};
use crate::ipc::{self, BoxStream};
use crate::paths::Paths;
use crate::platform;
use crate::protocol::{
    AttachParams, Empty, Event, ExitEvent, FileReadParams, FileWriteParams, HelloResult, IdParams,
    ListParams, ListResult, PROTOCOL, PathParams, ReadParams, Request, ResizeParams, Response,
    ResumeInfo, ResumeParams, RpcError, RunParams, StartParams, StopParams, SubscribeParams,
    TerminalInfo, TerminalStatus, WatchParams, WatchResult, WriteParams, attach, error as code,
};
use crate::restore::{self, Record, Saved};
use crate::resume::{self, Token, Verdict};
use crate::screen::{AttachMsg, Change, Hooks, Notify, OnResume, Respond, Screen};
use crate::watches::{self, Watch};
use crate::{commands, files};

const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest request line accepted.
const MAX_LINE: usize = 8 << 20;
/// Events a slow subscriber may fall behind before it is told to resync.
const EVENT_BACKLOG: usize = 1024;
/// Programs may report many times a second; changes are passed on in batches
/// at most this often.
const CHANGE_BATCH: Duration = Duration::from_millis(50);
/// When a program ends, or the process that asked to run again does, the
/// terminal stays saved this long: when the computer shuts down, programs end
/// a moment before the server does, and they should come back.
const GRACE: Duration = Duration::from_secs(5);
/// Changes are saved together after this pause.
const SAVE_DELAY: Duration = Duration::from_millis(100);
/// How often the processes that asked to run again are looked at.
const WATCH_EVERY: Duration = Duration::from_secs(1);
/// Processes a terminal remembers report times for.
const MAX_REPORTERS: usize = 64;
/// Lets programs ask to run again when the server runs with administrator
/// rights, which it otherwise refuses.
pub const RESUME_ELEVATED_ENV: &str = "DIPTYCH_CORE_RESUME_ELEVATED";

/// Runs the server in this process until it is stopped.
pub fn run(paths: &Paths) -> Result<()> {
    paths.ensure()?;
    let Some(_lock) = paths.try_lock("server")? else {
        bail!(
            "a diptych-core server is already running for {}",
            paths.home.display()
        );
    };
    crate::logging::init(paths, "server");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve(paths));
    if let Err(e) = &result {
        error!("server failed: {e:#}");
    }
    // Screen threads end with the process; do not wait for them.
    std::process::exit(if result.is_ok() { 0 } else { 1 });
}

struct Entry {
    held: HeldTerminal,
    screen: Screen,
    /// It runs the user's shell, so it starts again on its own after a restart.
    shell: bool,
    /// What a program in it asked to run after a restart.
    record: Option<Record>,
    /// Since when the record's owner is gone; the record goes after [`GRACE`].
    owner_gone: Option<Instant>,
    /// It came back after a restart; nothing runs until `terminal.resume`.
    waiting: bool,
    /// A `terminal.resume` is under way.
    starting: bool,
    /// When its program ended. It stays saved for [`GRACE`] after.
    ended: Option<Instant>,
    /// The time of the last accepted report, per reporting process.
    report_times: HashMap<u32, u64>,
}

/// What the server knows about a terminal beyond what the holder keeps.
#[derive(Default, Clone)]
struct Meta {
    shell: bool,
    /// A record with owner 0 belongs to the terminal's first program.
    record: Option<Record>,
}

/// A start the holder has not answered yet.
struct Pending {
    reply: oneshot::Sender<Result<HeldTerminal, String>>,
    meta: Meta,
}

/// A resume report: terminal id, the text after `7577;`, seconds since the epoch.
type Report = (u32, Vec<u8>, u64);

struct Core {
    paths: Paths,
    terms: Mutex<BTreeMap<u32, Entry>>,
    holder: mpsc::UnboundedSender<Vec<u8>>,
    events: broadcast::Sender<Event>,
    changes: mpsc::UnboundedSender<(u32, Change)>,
    pending: Mutex<HashMap<u64, Pending>>,
    next_req: AtomicU64,
    next_id: AtomicU32,
    stopping: AtomicBool,
    stop: watch::Sender<bool>,
    /// Programs may ask to run again (OSC 7577).
    resume: bool,
    reports: mpsc::UnboundedSender<Report>,
    /// Asks for the terminals to be saved.
    save_soon: Wake,
    /// Held while saving; once `frozen`, nothing is saved any more.
    saving: Mutex<Vec<Saved>>,
    frozen: AtomicBool,
}

async fn serve(paths: &Paths) -> Result<()> {
    let holder = connect_holder(paths).await?;
    let (mut from_holder, mut to_holder) = tokio::io::split(holder);

    frame::write(
        &mut to_holder,
        kind::CONTROL,
        &serde_json::to_vec(&ToHolder::Hello {
            protocol: HOLDER_PROTOCOL,
        })?,
    )
    .await?;
    let terminals = loop {
        let frame = frame::read(&mut from_holder)
            .await?
            .context("the holder closed the connection")?;
        if frame.kind != kind::CONTROL {
            continue;
        }
        if let FromHolder::Hello {
            protocol,
            terminals,
            pid,
            ..
        } = serde_json::from_slice(&frame.payload)?
        {
            if protocol != HOLDER_PROTOCOL {
                bail!(
                    "the running holder (pid {pid}) speaks protocol {protocol}, this server \
                     speaks {HOLDER_PROTOCOL}; end it with `diptych-core server stop --all`"
                );
            }
            break terminals;
        }
    };
    let mut tails = HashMap::new();
    while tails.len() < terminals.len() {
        let frame = frame::read(&mut from_holder)
            .await?
            .context("the holder closed the connection")?;
        if frame.kind == kind::TAIL {
            let (id, data) = frame::split_id(&frame.payload)?;
            tails.insert(id, data.to_vec());
        }
    }

    let (holder_tx, mut holder_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Some(bytes) = holder_rx.recv().await {
            if to_holder.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    let (stop, mut stopped) = watch::channel(false);
    let (changes, changes_rx) = mpsc::unbounded_channel();
    let (reports, reports_rx) = mpsc::unbounded_channel();
    let resume =
        !platform::is_elevated() || std::env::var(RESUME_ELEVATED_ENV).is_ok_and(|v| v == "1");
    if !resume {
        info!("running with administrator rights: programs cannot ask to run again");
    }
    let mut saved: HashMap<u32, Saved> = restore::load(paths)
        .into_iter()
        .map(|mut s| {
            if !resume {
                s.record = None;
            }
            (s.id, s)
        })
        .collect();
    let last_id = terminals
        .iter()
        .map(|t| t.id)
        .chain(saved.keys().copied())
        .max()
        .unwrap_or(0);
    let core = Arc::new(Core {
        paths: paths.clone(),
        terms: Mutex::new(BTreeMap::new()),
        holder: holder_tx,
        events: broadcast::channel(EVENT_BACKLOG).0,
        changes,
        pending: Mutex::new(HashMap::new()),
        next_req: AtomicU64::new(1),
        next_id: AtomicU32::new(last_id + 1),
        stopping: AtomicBool::new(false),
        stop,
        resume,
        reports,
        save_soon: Wake::new(),
        saving: Mutex::new(Vec::new()),
        frozen: AtomicBool::new(false),
    });
    // A fresh holder means the terminals ended with the computer: bring them back.
    let fresh = terminals.is_empty();
    let count = terminals.len();
    for held in terminals {
        let history = tails.remove(&held.id).unwrap_or_default();
        let meta = match saved
            .remove(&held.id)
            .filter(|s| s.created_at == held.created_at)
        {
            Some(s) => Meta {
                shell: s.shell,
                record: s.record,
            },
            None => Meta {
                shell: held.argv == platform::default_shell(None),
                record: None,
            },
        };
        core.insert(held, history, meta)?;
    }
    tokio::spawn(core.clone().forward_changes(changes_rx));
    tokio::spawn(core.clone().take_reports(reports_rx));
    tokio::spawn(core.clone().keep_saved());
    tokio::spawn(core.clone().watch_owners());

    let mut holder_task = {
        let core = core.clone();
        tokio::spawn(async move { core.listen_to_holder(from_holder).await })
    };
    if fresh && !saved.is_empty() {
        let mut saved: Vec<Saved> = saved.into_values().collect();
        saved.sort_by_key(|s| s.id);
        core.restore(saved).await;
    }
    core.save_soon.notify_one();

    let mut listener =
        ipc::Listener::bind(&paths.server_endpoint()).context("cannot open the server endpoint")?;
    info!(
        pid = std::process::id(),
        version = crate::VERSION,
        terminals = count,
        "server started"
    );

    loop {
        tokio::select! {
            conn = listener.accept() => match conn {
                Ok(stream) => {
                    let core = core.clone();
                    tokio::spawn(async move { core.serve_connection(stream).await });
                }
                Err(e) => {
                    warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            _ = stopped.changed() => break,
            result = &mut holder_task => {
                if core.stopping.load(Ordering::SeqCst) {
                    break;
                }
                match result {
                    Ok(Err(e)) => bail!("lost the holder: {e:#}"),
                    _ => bail!("the holder stopped"),
                }
            }
        }
    }
    info!("server stopping");
    // Let replies to the stop request reach their clients.
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}

/// Connects to the holder, starting it if it is not running.
async fn connect_holder(paths: &Paths) -> Result<BoxStream> {
    let endpoint = paths.holder_endpoint();
    match ipc::connect(&endpoint).await {
        Ok(stream) => return Ok(stream),
        Err(e) if !ipc::is_not_running(&e) => {
            return Err(e).context("cannot reach the holder");
        }
        Err(_) => {}
    }
    crate::launch::spawn_background(paths, &["holder"])?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        tokio::time::sleep(Duration::from_millis(25)).await;
        match ipc::connect(&endpoint).await {
            Ok(stream) => return Ok(stream),
            Err(e) if ipc::is_not_running(&e) && Instant::now() < deadline => {}
            Err(e) => return Err(e).context("the holder did not start"),
        }
    }
}

type RpcResult<T> = std::result::Result<T, RpcError>;

fn parse<T: DeserializeOwned>(params: Value) -> RpcResult<T> {
    let params = if params.is_null() {
        Value::Object(Default::default())
    } else {
        params
    };
    serde_json::from_value(params).map_err(|e| RpcError::new(code::INVALID_PARAMS, e.to_string()))
}

fn to_value<T: Serialize>(value: T) -> RpcResult<Value> {
    serde_json::to_value(value).map_err(|e| RpcError::new(code::INTERNAL, e.to_string()))
}

/// Runs file work away from the async threads, with the home folder at hand.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce(Option<&std::path::Path>) -> RpcResult<T> + Send + 'static,
) -> RpcResult<T> {
    tokio::task::spawn_blocking(move || work(platform::home_dir().as_deref()))
        .await
        .map_err(|e| RpcError::new(code::INTERNAL, e.to_string()))?
}

fn parse_id(id: &str) -> RpcResult<u32> {
    id.parse()
        .map_err(|_| RpcError::new(code::NOT_FOUND, format!("no terminal with id {id}")))
}

impl Core {
    /// Adds a terminal the holder runs, in place of a waiting one with its id.
    fn insert(&self, held: HeldTerminal, history: Vec<u8>, meta: Meta) -> Result<()> {
        let id = held.id;
        let holder = self.holder.clone();
        let respond: Respond = Box::new(move |bytes| {
            let _ = holder.send(frame::encode_with_id(kind::INPUT, id, &bytes));
        });
        let changes = self.changes.clone();
        let notify: Notify = Box::new(move |change| {
            let _ = changes.send((id, change));
        });
        let reports = self.reports.clone();
        let resume: OnResume = Box::new(move |body| {
            let _ = reports.send((id, body, now_secs()));
        });
        let hooks = Hooks {
            respond,
            notify,
            resume,
        };
        let exit = held.exited.then_some(held.exit_code);
        let screen = Screen::spawn(id, held.cols, held.rows, history, exit, hooks)?;
        // A command run again belongs to the new first program until it reports.
        let record = meta.record.map(|mut record| {
            if record.owner == 0 {
                record.owner = held.pid.unwrap_or(0);
                record.owner_start = platform::process_start(record.owner);
            }
            record
        });
        self.terms.lock().unwrap().insert(
            id,
            Entry {
                held,
                screen,
                shell: meta.shell,
                record,
                owner_gone: None,
                waiting: false,
                starting: false,
                ended: None,
                report_times: HashMap::new(),
            },
        );
        Ok(())
    }

    /// Adds a terminal that came back after a restart and waits for the user.
    fn insert_waiting(&self, saved: Saved) {
        let held = HeldTerminal {
            id: saved.id,
            argv: saved.argv,
            cwd: saved.cwd,
            name: saved.name,
            labels: saved.labels,
            pid: None,
            cols: saved.cols,
            rows: saved.rows,
            created_at: saved.created_at,
            exited: true,
            exit_code: None,
            token: None,
        };
        let screen = match Screen::spawn(
            held.id,
            held.cols,
            held.rows,
            Vec::new(),
            Some(None),
            Hooks::none(),
        ) {
            Ok(screen) => screen,
            Err(e) => {
                error!(id = held.id, "cannot bring a terminal back: {e:#}");
                return;
            }
        };
        self.terms.lock().unwrap().insert(
            held.id,
            Entry {
                held,
                screen,
                shell: saved.shell,
                record: saved.record,
                owner_gone: None,
                waiting: true,
                starting: false,
                ended: None,
                report_times: HashMap::new(),
            },
        );
    }

    /// Brings saved terminals back with a fresh holder: shells start again,
    /// anything else waits for the user.
    async fn restore(self: &Arc<Self>, saved: Vec<Saved>) {
        let mut shells = Vec::new();
        let mut waiting = 0;
        for mut saved in saved {
            // The folder a program named is gone: do not run its command elsewhere.
            if saved
                .record
                .as_ref()
                .and_then(|r| r.cwd.as_deref())
                .is_some_and(|dir| !Path::new(dir).is_dir())
            {
                saved.record = None;
            }
            if saved.shell && saved.record.is_none() {
                let core = self.clone();
                shells.push(tokio::spawn(async move { core.restart_shell(saved).await }));
            } else {
                waiting += 1;
                self.insert_waiting(saved);
            }
        }
        let restarted = shells.len();
        for shell in shells {
            let _ = shell.await;
        }
        info!(restarted, waiting, "terminals came back");
    }

    async fn restart_shell(&self, saved: Saved) {
        let spec = SpawnSpec {
            id: Some(saved.id),
            token: None,
            argv: platform::default_shell(None),
            login: true,
            cwd: existing_dir(&saved.cwd),
            env: None,
            cols: saved.cols,
            rows: saved.rows,
            name: saved.name.clone(),
            labels: saved.labels.clone(),
        };
        let meta = Meta {
            shell: true,
            record: None,
        };
        if let Err(e) = self.spawn(spec, meta).await {
            warn!(id = saved.id, "cannot start the shell again: {e}");
            self.insert_waiting(saved);
        }
    }

    /// Turns what the screens report into events, in batches.
    async fn forward_changes(self: Arc<Self>, mut rx: mpsc::UnboundedReceiver<(u32, Change)>) {
        while let Some((id, change)) = rx.recv().await {
            let mut batch = BTreeMap::from([(id, change)]);
            while let Ok((id, change)) = rx.try_recv() {
                let seen = batch.entry(id).or_insert(change);
                *seen = (*seen).max(change);
            }
            // Events are sent under the lock that adds and removes terminals, so
            // a terminal is never announced again after it was removed.
            {
                let terms = self.terms.lock().unwrap();
                for (id, change) in batch {
                    let Some(entry) = terms.get(&id) else {
                        continue;
                    };
                    let terminal = info_of(entry);
                    let _ = self.events.send(match change {
                        Change::Live => Event::Changed { terminal },
                        Change::Exited => Event::Exited { terminal },
                    });
                }
            }
            tokio::time::sleep(CHANGE_BATCH).await;
        }
    }

    fn to_holder(&self, msg: &ToHolder) {
        match serde_json::to_vec(msg) {
            Ok(json) => {
                let _ = self.holder.send(frame::encode(kind::CONTROL, &json));
            }
            Err(e) => warn!("cannot encode a message: {e}"),
        }
    }

    async fn listen_to_holder<R: tokio::io::AsyncRead + Unpin>(&self, mut reader: R) -> Result<()> {
        while let Some(frame) = frame::read(&mut reader).await? {
            match frame.kind {
                kind::OUTPUT => {
                    let (id, data) = frame::split_id(&frame.payload)?;
                    if let Some(entry) = self.terms.lock().unwrap().get(&id) {
                        entry.screen.feed(data.to_vec());
                    }
                }
                kind::CONTROL => match serde_json::from_slice::<FromHolder>(&frame.payload)? {
                    FromHolder::Spawned { req, terminal } => {
                        let id = terminal.id;
                        let pending = self.pending.lock().unwrap().remove(&req);
                        let meta = pending.as_ref().map(|p| p.meta.clone()).unwrap_or_default();
                        let result = self
                            .insert(terminal.clone(), Vec::new(), meta)
                            .map(|()| terminal)
                            .map_err(|e| format!("{e:#}"));
                        match &result {
                            Ok(_) => {
                                let terms = self.terms.lock().unwrap();
                                if let Some(entry) = terms.get(&id) {
                                    let _ = self.events.send(Event::Started {
                                        terminal: info_of(entry),
                                    });
                                }
                            }
                            Err(e) => error!("{e}"),
                        }
                        if let Some(pending) = pending {
                            let _ = pending.reply.send(result);
                        }
                        self.save_soon.notify_one();
                    }
                    FromHolder::Failed { req, message } => self.resolve(req, Err(message)),
                    FromHolder::Exited { id, exit_code } => {
                        if let Some(entry) = self.terms.lock().unwrap().get_mut(&id) {
                            entry.held.exited = true;
                            entry.held.exit_code = exit_code;
                            entry.ended = Some(Instant::now());
                            entry.screen.exited(exit_code);
                        }
                    }
                    FromHolder::Hello { .. } => {}
                },
                _ => {}
            }
        }
        Ok(())
    }

    fn resolve(&self, req: u64, result: Result<HeldTerminal, String>) {
        if let Some(pending) = self.pending.lock().unwrap().remove(&req) {
            let _ = pending.reply.send(result);
        }
    }

    async fn serve_connection(self: Arc<Self>, stream: BoxStream) {
        let mut conn = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            line.clear();
            match (&mut conn)
                .take(MAX_LINE as u64)
                .read_until(b'\n', &mut line)
                .await
            {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let request = match serde_json::from_slice::<Request>(&line) {
                Ok(request) => request,
                Err(e) => {
                    let error = RpcError::new(code::PARSE, format!("invalid request: {e}"));
                    let _ = reply(&mut conn, Value::Null, Err(error)).await;
                    return;
                }
            };
            let id = request.id.clone();
            if request.method == "events.subscribe" {
                match parse::<SubscribeParams>(request.params) {
                    Ok(_) => {
                        // Subscribe before replying, so nothing after the reply is missed.
                        let events = self.events.subscribe();
                        let reply_id = id.unwrap_or(Value::Null);
                        if reply(&mut conn, reply_id, to_value(Empty {})).await.is_ok() {
                            run_events(conn, events).await;
                        }
                        return;
                    }
                    Err(e) => {
                        if let Some(id) = id {
                            let _ = reply(&mut conn, id, Err(e)).await;
                        }
                        continue;
                    }
                }
            }
            if request.method == "file.watch" {
                match prepare_watch(request.params).await {
                    Ok((watch, paths)) => {
                        let reply_id = id.unwrap_or(Value::Null);
                        if reply(&mut conn, reply_id, to_value(WatchResult { paths }))
                            .await
                            .is_ok()
                        {
                            run_watch(conn, watch).await;
                        }
                        return;
                    }
                    Err(e) => {
                        if let Some(id) = id {
                            let _ = reply(&mut conn, id, Err(e)).await;
                        }
                        continue;
                    }
                }
            }
            if request.method == "terminal.attach" {
                match self.prepare_attach(request.params).await {
                    Ok((term, info, rx)) => {
                        let reply_id = id.unwrap_or(Value::Null);
                        if reply(&mut conn, reply_id, to_value(info)).await.is_ok() {
                            self.run_attach(conn, term, rx).await;
                        }
                        return;
                    }
                    Err(e) => {
                        if let Some(id) = id {
                            let _ = reply(&mut conn, id, Err(e)).await;
                        }
                        continue;
                    }
                }
            }
            let result = self.dispatch(&request.method, request.params).await;
            // Requests without an id are notifications: no reply.
            if let Some(id) = id
                && reply(&mut conn, id, result).await.is_err()
            {
                return;
            }
        }
    }

    async fn dispatch(&self, method: &str, params: Value) -> RpcResult<Value> {
        match method {
            "hello" => to_value(HelloResult {
                protocol: PROTOCOL,
                version: crate::VERSION.to_owned(),
                pid: std::process::id(),
                features: [
                    "attach", "labels", "status", "events", "resume", "commands", "files", "watch",
                    "history",
                ]
                .map(str::to_owned)
                .to_vec(),
            }),
            "terminal.start" => to_value(self.start(parse(params)?).await?),
            "terminal.list" => {
                let params: ListParams = parse(params)?;
                let wanted = params.labels.unwrap_or_default();
                let terms = self.terms.lock().unwrap();
                let terminals = terms
                    .values()
                    .filter(|e| wanted.iter().all(|(k, v)| e.held.labels.get(k) == Some(v)))
                    .map(info_of)
                    .collect();
                to_value(ListResult { terminals })
            }
            "terminal.get" => {
                let params: IdParams = parse(params)?;
                to_value(self.info(parse_id(&params.id)?)?)
            }
            "terminal.read" => {
                let params: ReadParams = parse(params)?;
                let screen = self.screen(parse_id(&params.id)?)?;
                let result = screen
                    .read(
                        params.lines.map(|n| n as usize),
                        params.format.unwrap_or_default(),
                    )
                    .await
                    .map_err(|e| RpcError::new(code::INTERNAL, e))?;
                to_value(result)
            }
            "terminal.write" => {
                let params: WriteParams = parse(params)?;
                let id = parse_id(&params.id)?;
                self.running(id)?;
                self.input(id, params.text.as_bytes());
                to_value(Empty {})
            }
            "terminal.resize" => {
                let params: ResizeParams = parse(params)?;
                let id = parse_id(&params.id)?;
                self.running(id)?;
                self.resize(id, params.cols, params.rows);
                to_value(Empty {})
            }
            "terminal.kill" => {
                let params: IdParams = parse(params)?;
                self.kill(parse_id(&params.id)?)?;
                to_value(Empty {})
            }
            "terminal.resume" => to_value(self.resume(parse(params)?).await?),
            "command.run" => {
                let params: RunParams = parse(params)?;
                let home = platform::home_dir();
                to_value(commands::run(params, home.as_deref(), &self.paths.home).await?)
            }
            "file.read" => {
                let params: FileReadParams = parse(params)?;
                to_value(
                    blocking(move |home| {
                        files::read(&files::resolve(&params.path, home)?, &params)
                    })
                    .await?,
                )
            }
            "file.write" => {
                let params: FileWriteParams = parse(params)?;
                to_value(
                    blocking(move |home| {
                        files::write(&files::resolve(&params.path, home)?, &params)
                    })
                    .await?,
                )
            }
            "file.list" => {
                let params: PathParams = parse(params)?;
                to_value(
                    blocking(move |home| files::list(&files::resolve(&params.path, home)?)).await?,
                )
            }
            "file.stat" => {
                let params: PathParams = parse(params)?;
                to_value(
                    blocking(move |home| files::stat(&files::resolve(&params.path, home)?)).await?,
                )
            }
            "server.stop" => {
                let params: StopParams = parse(params)?;
                let all = params.all.unwrap_or(false);
                self.stopping.store(true, Ordering::SeqCst);
                // Save one last time: every terminal, or none when all end for good.
                let forget = all && !params.keep.unwrap_or(false);
                self.save_last(forget);
                if all {
                    info!(forget, "stopping every terminal");
                    self.to_holder(&ToHolder::Shutdown);
                }
                let _ = self.stop.send(true);
                to_value(Empty {})
            }
            _ => Err(RpcError::new(
                code::METHOD_NOT_FOUND,
                format!("unknown method {method}"),
            )),
        }
    }

    async fn start(&self, params: StartParams) -> RpcResult<TerminalInfo> {
        let argv = params.argv.filter(|a| !a.is_empty());
        let shell = argv.is_none();
        let spec = SpawnSpec {
            id: None,
            token: None,
            argv: argv.unwrap_or_else(|| platform::default_shell(params.env.as_ref())),
            login: shell,
            cwd: params.cwd,
            env: params.env,
            cols: params.cols.unwrap_or(DEFAULT_COLS).clamp(2, 1000),
            rows: params.rows.unwrap_or(DEFAULT_ROWS).clamp(1, 1000),
            name: params.name.filter(|n| !n.is_empty()),
            labels: params.labels.unwrap_or_default(),
        };
        self.spawn(
            spec,
            Meta {
                shell,
                record: None,
            },
        )
        .await
    }

    /// Asks the holder to start a terminal and waits for it.
    async fn spawn(&self, mut spec: SpawnSpec, meta: Meta) -> RpcResult<TerminalInfo> {
        if spec.id.is_none() {
            spec.id = Some(self.next_id.fetch_add(1, Ordering::SeqCst));
        }
        if self.resume {
            match Token::generate() {
                Ok(token) => spec.token = Some(token),
                Err(e) => warn!("no resume token for a new terminal: {e:#}"),
            }
        }
        let req = self.next_req.fetch_add(1, Ordering::SeqCst);
        let (reply, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .insert(req, Pending { reply, meta });
        self.to_holder(&ToHolder::Spawn { req, spec });
        let held = match tokio::time::timeout(START_TIMEOUT, rx).await {
            Ok(Ok(Ok(held))) => held,
            Ok(Ok(Err(message))) => return Err(RpcError::new(code::START_FAILED, message)),
            Ok(Err(_)) | Err(_) => {
                self.pending.lock().unwrap().remove(&req);
                return Err(RpcError::new(
                    code::START_FAILED,
                    "the holder did not answer",
                ));
            }
        };
        self.info(held.id)
    }

    fn info(&self, id: u32) -> RpcResult<TerminalInfo> {
        self.terms
            .lock()
            .unwrap()
            .get(&id)
            .map(info_of)
            .ok_or_else(|| not_found(id))
    }

    fn screen(&self, id: u32) -> RpcResult<Screen> {
        self.terms
            .lock()
            .unwrap()
            .get(&id)
            .map(|e| e.screen.clone())
            .ok_or_else(|| not_found(id))
    }

    fn running(&self, id: u32) -> RpcResult<()> {
        match self.terms.lock().unwrap().get(&id) {
            None => Err(not_found(id)),
            Some(e) if e.waiting => Err(RpcError::new(
                code::NOT_RUNNING,
                format!("terminal {id} waits to run again; resume it first"),
            )),
            Some(e) if e.held.exited => Err(RpcError::new(
                code::NOT_RUNNING,
                format!("the program in terminal {id} has ended"),
            )),
            Some(_) => Ok(()),
        }
    }

    fn input(&self, id: u32, data: &[u8]) {
        let _ = self
            .holder
            .send(frame::encode_with_id(kind::INPUT, id, data));
    }

    fn resize(&self, id: u32, cols: u16, rows: u16) {
        let (cols, rows) = (cols.clamp(2, 1000), rows.clamp(1, 1000));
        let mut terms = self.terms.lock().unwrap();
        let Some(entry) = terms.get_mut(&id) else {
            return;
        };
        if (entry.held.cols, entry.held.rows) == (cols, rows) || entry.held.exited {
            return;
        }
        entry.held.cols = cols;
        entry.held.rows = rows;
        entry.screen.resize(cols, rows);
        drop(terms);
        self.to_holder(&ToHolder::Resize { id, cols, rows });
        let _ = self.changes.send((id, Change::Live));
        self.save_soon.notify_one();
    }

    fn kill(&self, id: u32) -> RpcResult<()> {
        let entry = {
            let mut terms = self.terms.lock().unwrap();
            let entry = terms.remove(&id).ok_or_else(|| not_found(id))?;
            let _ = self.events.send(Event::Removed { id: id.to_string() });
            entry
        };
        if !entry.held.exited {
            // Tell attached clients now; the holder reports the end too late
            // for a terminal that is already forgotten.
            entry.screen.exited(None);
        }
        self.to_holder(&ToHolder::Remove { id });
        self.save_soon.notify_one();
        info!(id, "terminal killed");
        Ok(())
    }

    /// Runs a waiting terminal's command again, or the user's shell instead.
    async fn resume(&self, params: ResumeParams) -> RpcResult<TerminalInfo> {
        let id = parse_id(&params.id)?;
        let shell = params.shell.unwrap_or(false);
        let (spec, meta) = {
            let mut terms = self.terms.lock().unwrap();
            let entry = terms.get_mut(&id).ok_or_else(|| not_found(id))?;
            if !entry.waiting || entry.starting {
                return Err(RpcError::new(
                    code::NOT_WAITING,
                    format!("terminal {id} is not waiting to run again"),
                ));
            }
            let held = &entry.held;
            let (argv, cwd, meta) = match &entry.record {
                _ if shell => (
                    platform::default_shell(None),
                    existing_dir(&held.cwd),
                    Meta {
                        shell: true,
                        record: None,
                    },
                ),
                Some(record) => {
                    if let Some(dir) = &record.cwd
                        && !Path::new(dir).is_dir()
                    {
                        return Err(RpcError::new(
                            code::START_FAILED,
                            format!("the folder {dir} no longer exists"),
                        ));
                    }
                    let mut argv = record.argv.clone();
                    argv[0] =
                        program_path(&argv[0]).map_err(|e| RpcError::new(code::START_FAILED, e))?;
                    let cwd = record.cwd.clone().or_else(|| existing_dir(&held.cwd));
                    // Until the program reports again, the record is its.
                    let record = Record {
                        owner: 0,
                        owner_start: None,
                        ..record.clone()
                    };
                    let meta = Meta {
                        shell: entry.shell,
                        record: Some(record),
                    };
                    (argv, cwd, meta)
                }
                None => (
                    held.argv.clone(),
                    existing_dir(&held.cwd),
                    Meta {
                        shell: entry.shell,
                        record: None,
                    },
                ),
            };
            // Only the user's shell runs as a login shell, never a recorded command.
            let login = meta.shell && meta.record.is_none();
            let spec = SpawnSpec {
                id: Some(id),
                token: None,
                argv,
                login,
                cwd,
                env: None,
                cols: held.cols,
                rows: held.rows,
                name: held.name.clone(),
                labels: held.labels.clone(),
            };
            entry.starting = true;
            (spec, meta)
        };
        let result = self.spawn(spec, meta).await;
        if result.is_err()
            && let Some(entry) = self.terms.lock().unwrap().get_mut(&id)
        {
            entry.starting = false;
        }
        if result.is_ok() {
            info!(id, shell, "terminal runs again");
        }
        result
    }

    /// Acts on resume reports as they come.
    async fn take_reports(self: Arc<Self>, mut reports: mpsc::UnboundedReceiver<Report>) {
        while let Some((id, body, now)) = reports.recv().await {
            if self.take_report(id, &body, now) {
                let _ = self.changes.send((id, Change::Live));
                self.save_soon.notify_one();
            }
        }
    }

    /// Checks one resume report. Returns whether the terminal's record changed.
    fn take_report(&self, id: u32, body: &[u8], now: u64) -> bool {
        if !self.resume {
            return false;
        }
        let mut terms = self.terms.lock().unwrap();
        let Some(entry) = terms.get_mut(&id) else {
            return false;
        };
        let Some(token) = &entry.held.token else {
            return false;
        };
        let verdict = resume::check(body, token, now);
        let owns = |entry: &Entry, pid: u32| entry.record.as_ref().is_some_and(|r| r.owner == pid);
        let (pid, time, request) = match verdict {
            Verdict::Ignored | Verdict::Rejected { pid: None } => return false,
            Verdict::Rejected { pid: Some(pid) } => {
                return owns(entry, pid) && entry.record.take().is_some();
            }
            Verdict::Accepted { pid, time, request } => (pid, time, request),
        };
        if entry
            .report_times
            .get(&pid)
            .is_some_and(|&last| time < last)
        {
            return false;
        }
        // The process must run; when it started tells it from a later one with its pid.
        let Some(start) = platform::process_start(pid) else {
            return owns(entry, pid) && entry.record.take().is_some();
        };
        if entry.report_times.len() >= MAX_REPORTERS && !entry.report_times.contains_key(&pid) {
            entry.report_times.clear();
        }
        entry.report_times.insert(pid, time);
        match request {
            resume::Request::Clear => owns(entry, pid) && entry.record.take().is_some(),
            resume::Request::Command { argv, cwd } => {
                let record = Record {
                    argv,
                    cwd,
                    owner: pid,
                    owner_start: Some(start),
                };
                entry.owner_gone = None;
                if entry.record.as_ref() == Some(&record) {
                    return false;
                }
                entry.record = Some(record);
                true
            }
        }
    }

    /// Drops records whose process ended, a moment after: when the computer
    /// shuts down, programs end before the server and should come back.
    async fn watch_owners(self: Arc<Self>) {
        let mut tick = tokio::time::interval(WATCH_EVERY);
        loop {
            tick.tick().await;
            let mut changed = Vec::new();
            let mut save = false;
            {
                let mut terms = self.terms.lock().unwrap();
                for (id, entry) in terms.iter_mut() {
                    // An ended terminal leaves the saved list once the moment has passed.
                    if entry.ended.is_some_and(|t| {
                        t.elapsed() >= GRACE && t.elapsed() < GRACE + WATCH_EVERY * 2
                    }) {
                        save = true;
                    }
                    if entry.waiting {
                        continue;
                    }
                    let Some(record) = &entry.record else {
                        continue;
                    };
                    let alive = platform::process_start(record.owner)
                        .is_some_and(|start| record.owner_start.is_none_or(|s| s == start));
                    if alive {
                        entry.owner_gone = None;
                        continue;
                    }
                    let gone = *entry.owner_gone.get_or_insert_with(Instant::now);
                    if gone.elapsed() >= GRACE {
                        entry.record = None;
                        entry.owner_gone = None;
                        changed.push(*id);
                    }
                }
            }
            for id in &changed {
                let _ = self.changes.send((*id, Change::Live));
            }
            if save || !changed.is_empty() {
                self.save_soon.notify_one();
            }
        }
    }

    /// What is saved: terminals that run, wait, or ended only a moment ago.
    fn saved(&self) -> Vec<Saved> {
        let terms = self.terms.lock().unwrap();
        terms
            .values()
            .filter(|e| e.waiting || !e.held.exited || e.ended.is_some_and(|t| t.elapsed() < GRACE))
            .map(|e| Saved {
                id: e.held.id,
                argv: e.held.argv.clone(),
                shell: e.shell,
                cwd: e.held.cwd.clone(),
                name: e.held.name.clone(),
                labels: e.held.labels.clone(),
                cols: e.held.cols,
                rows: e.held.rows,
                created_at: e.held.created_at,
                record: e.record.clone(),
                waiting: e.waiting,
            })
            .collect()
    }

    /// Saves the terminals shortly after something changes.
    async fn keep_saved(self: Arc<Self>) {
        loop {
            self.save_soon.notified().await;
            tokio::time::sleep(SAVE_DELAY).await;
            let mut last = self.saving.lock().unwrap();
            if self.frozen.load(Ordering::SeqCst) {
                return;
            }
            let now = self.saved();
            if *last == now {
                continue;
            }
            match restore::save(&self.paths, &now) {
                Ok(()) => *last = now,
                Err(e) => warn!("cannot save the terminals: {e:#}"),
            }
        }
    }

    /// Saves for the last time before stopping; `forget` saves no terminal.
    fn save_last(&self, forget: bool) {
        let mut last = self.saving.lock().unwrap();
        let now = if forget { Vec::new() } else { self.saved() };
        if let Err(e) = restore::save(&self.paths, &now) {
            warn!("cannot save the terminals: {e:#}");
        }
        *last = now;
        self.frozen.store(true, Ordering::SeqCst);
    }

    async fn prepare_attach(
        &self,
        params: Value,
    ) -> RpcResult<(u32, TerminalInfo, mpsc::Receiver<AttachMsg>)> {
        let params: AttachParams = parse(params)?;
        let id = parse_id(&params.id)?;
        if let (Some(cols), Some(rows)) = (params.cols, params.rows) {
            self.resize(id, cols, rows);
        }
        let screen = self.screen(id)?;
        let (tx, rx) = mpsc::channel(1024);
        screen
            .attach(tx, params.history.unwrap_or(0) as usize)
            .await;
        Ok((id, self.info(id)?, rx))
    }

    /// Streams a terminal over an attached connection until either side ends.
    async fn run_attach(
        &self,
        conn: BufReader<BoxStream>,
        id: u32,
        mut rx: mpsc::Receiver<AttachMsg>,
    ) {
        let (mut reader, mut writer) = tokio::io::split(conn);
        let send = async {
            while let Some(msg) = rx.recv().await {
                let (kind, payload) = match msg {
                    AttachMsg::Data(data) => (attach::DATA, data),
                    AttachMsg::Exit(exit_code) => (
                        attach::EXIT,
                        serde_json::to_vec(&ExitEvent { exit_code }).unwrap_or_default(),
                    ),
                };
                if frame::write(&mut writer, kind, &payload).await.is_err() || kind == attach::EXIT
                {
                    break;
                }
            }
            let _ = writer.shutdown().await;
        };
        let receive = async {
            loop {
                let Ok(Some(frame)) = frame::read(&mut reader).await else {
                    break;
                };
                match frame.kind {
                    attach::DATA => self.input(id, &frame.payload),
                    attach::RESIZE if frame.payload.len() >= 4 => {
                        let cols = u16::from_le_bytes([frame.payload[0], frame.payload[1]]);
                        let rows = u16::from_le_bytes([frame.payload[2], frame.payload[3]]);
                        self.resize(id, cols, rows);
                    }
                    attach::DETACH => break,
                    _ => {}
                }
            }
        };
        tokio::select! {
            () = send => {}
            () = receive => {}
        }
        // Close the channel before asking the screen to drop closed clients.
        drop(rx);
        if let Ok(screen) = self.screen(id) {
            screen.prune();
        }
    }
}

fn not_found(id: u32) -> RpcError {
    RpcError::new(code::NOT_FOUND, format!("no terminal with id {id}"))
}

fn info_of(entry: &Entry) -> TerminalInfo {
    let held = &entry.held;
    TerminalInfo {
        id: held.id.to_string(),
        name: held.name.clone(),
        argv: held.argv.clone(),
        cwd: held.cwd.clone(),
        labels: held.labels.clone(),
        pid: held.pid,
        cols: held.cols,
        rows: held.rows,
        status: if held.exited {
            TerminalStatus::Exited
        } else {
            TerminalStatus::Running
        },
        exit_code: held.exit_code,
        title: entry.screen.title(),
        attached: entry.screen.attached(),
        created_at: held.created_at,
        program_status: entry.screen.program_status(),
        resume: match (&entry.record, entry.waiting) {
            (Some(record), _) => Some(ResumeInfo {
                argv: record.argv.clone(),
                cwd: record.cwd.clone(),
                reported: true,
            }),
            (None, true) => Some(ResumeInfo {
                argv: held.argv.clone(),
                cwd: held.cwd.clone(),
                reported: false,
            }),
            (None, false) => None,
        },
        waiting: entry.waiting,
    }
}

/// `dir` when it is a folder that exists.
fn existing_dir(dir: &Option<String>) -> Option<String> {
    dir.clone().filter(|d| Path::new(d).is_dir())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The program to start for a command a program reported. On Windows only
/// program files (.exe, .com) run: a batch file would have its arguments read
/// by the command interpreter, and they must reach the program unchanged.
#[cfg(windows)]
fn program_path(program: &str) -> Result<String, String> {
    let runnable = |p: &Path| {
        p.is_file()
            && p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("com"))
    };
    if resume::is_absolute(program, true) {
        let path = Path::new(program);
        return if runnable(path) {
            Ok(program.to_owned())
        } else if path.is_file() {
            Err(format!("{program} is not a program file (.exe)"))
        } else {
            Err(format!("cannot find {program}"))
        };
    }
    let has_extension = Path::new(program).extension().is_some();
    let dirs = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&dirs) {
        let candidates = if has_extension {
            vec![dir.join(program)]
        } else {
            vec![
                dir.join(format!("{program}.exe")),
                dir.join(format!("{program}.com")),
            ]
        };
        if let Some(found) = candidates.into_iter().find(|c| runnable(c)) {
            return Ok(found.to_string_lossy().into_owned());
        }
    }
    Err(format!("cannot find the program {program}"))
}

/// The program to start for a command a program reported: found on `PATH`
/// when it starts, without a shell.
#[cfg(unix)]
fn program_path(program: &str) -> Result<String, String> {
    Ok(program.to_owned())
}

/// Sends events over a subscribed connection until the client goes away.
async fn run_events(conn: BufReader<BoxStream>, mut events: broadcast::Receiver<Event>) {
    let (reader, mut writer) = tokio::io::split(conn);
    let send = async {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => Event::Resync,
                Err(broadcast::error::RecvError::Closed) => break,
            };
            if !send_event(&mut writer, &event).await {
                break;
            }
        }
    };
    tokio::select! {
        () = send => {}
        () = until_closed(reader) => {}
    }
}

/// Checks the paths and starts watching them, before the reply, so nothing
/// after the reply is missed.
async fn prepare_watch(params: Value) -> RpcResult<(Watch, Vec<String>)> {
    let params: WatchParams = parse(params)?;
    if params.paths.is_empty() || params.paths.len() > watches::MAX_PATHS {
        return Err(RpcError::new(
            code::INVALID_PARAMS,
            format!("give 1 to {} paths to watch", watches::MAX_PATHS),
        ));
    }
    blocking(move |home| {
        let paths = params
            .paths
            .iter()
            .map(|p| files::resolve(p, home))
            .collect::<RpcResult<Vec<_>>>()?;
        let watch = Watch::start(&paths, params.recursive.unwrap_or(false))?;
        let paths = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        Ok((watch, paths))
    })
    .await
}

async fn run_watch(conn: BufReader<BoxStream>, watch: Watch) {
    let changes = watch.changes();
    let (reader, mut writer) = tokio::io::split(conn);
    let send = async {
        loop {
            let event = changes.next().await;
            if !send_event(&mut writer, &event).await {
                break;
            }
        }
    };
    tokio::select! {
        () = send => {}
        () = until_closed(reader) => {}
    }
    // Stopping a system watcher may wait for its thread.
    let _ = tokio::task::spawn_blocking(move || drop(watch)).await;
}

/// Sends one `event` notification; false once the client is gone.
async fn send_event<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    event: &impl Serialize,
) -> bool {
    let message = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "event",
        "params": event,
    });
    let mut line = serde_json::to_vec(&message).unwrap_or_default();
    line.push(b'\n');
    writer.write_all(&line).await.is_ok() && writer.flush().await.is_ok()
}

/// A notification connection carries nothing more from the client: reading
/// tells when it goes away.
async fn until_closed<R: tokio::io::AsyncRead + Unpin>(mut reader: R) {
    let mut buf = [0u8; 1024];
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
    }
}

async fn reply<W: tokio::io::AsyncWrite + Unpin>(
    conn: &mut W,
    id: Value,
    result: RpcResult<Value>,
) -> std::io::Result<()> {
    let (result, error) = match result {
        Ok(value) => (Some(value), None),
        Err(e) => (None, Some(e)),
    };
    let response = Response {
        jsonrpc: "2.0".to_owned(),
        id,
        result,
        error,
    };
    let mut line = serde_json::to_vec(&response).unwrap_or_default();
    line.push(b'\n');
    conn.write_all(&line).await?;
    conn.flush().await
}
