//! The server: keeps every terminal's screen and serves the API.
//!
//! The terminals themselves live in the holder. When the server starts it
//! connects to the holder (starting it if needed) and rebuilds each screen from
//! the output the holder kept, so a crash or an update of the server does not
//! end any program.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{error, info, warn};

use crate::frame;
use crate::holder::{FromHolder, HOLDER_PROTOCOL, HeldTerminal, SpawnSpec, ToHolder, kind};
use crate::ipc::{self, BoxStream};
use crate::paths::Paths;
use crate::protocol::{
    AttachParams, Empty, Event, ExitEvent, HelloResult, IdParams, ListParams, ListResult, PROTOCOL,
    ReadParams, Request, ResizeParams, Response, RpcError, StartParams, StopParams,
    SubscribeParams, TerminalInfo, TerminalStatus, WriteParams, attach, error as code,
};
use crate::screen::{AttachMsg, Change, Notify, Respond, Screen};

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

/// Runs the server in this process until it is stopped.
pub fn run(paths: &Paths) -> Result<()> {
    paths.ensure()?;
    let Some(_lock) = paths.try_lock("server")? else {
        bail!(
            "a panallel-core server is already running for {}",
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
}

struct Core {
    terms: Mutex<BTreeMap<u32, Entry>>,
    holder: mpsc::UnboundedSender<Vec<u8>>,
    events: broadcast::Sender<Event>,
    changes: mpsc::UnboundedSender<(u32, Change)>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<HeldTerminal, String>>>>,
    next_req: AtomicU64,
    stopping: AtomicBool,
    stop: watch::Sender<bool>,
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
                     speaks {HOLDER_PROTOCOL}; end it with `panallel-core server stop --all`"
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
    let core = Arc::new(Core {
        terms: Mutex::new(BTreeMap::new()),
        holder: holder_tx,
        events: broadcast::channel(EVENT_BACKLOG).0,
        changes,
        pending: Mutex::new(HashMap::new()),
        next_req: AtomicU64::new(1),
        stopping: AtomicBool::new(false),
        stop,
    });
    let count = terminals.len();
    for held in terminals {
        let history = tails.remove(&held.id).unwrap_or_default();
        core.insert(held, history)?;
    }
    tokio::spawn(core.clone().forward_changes(changes_rx));

    let mut holder_task = {
        let core = core.clone();
        tokio::spawn(async move { core.listen_to_holder(from_holder).await })
    };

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

fn parse_id(id: &str) -> RpcResult<u32> {
    id.parse()
        .map_err(|_| RpcError::new(code::NOT_FOUND, format!("no terminal with id {id}")))
}

impl Core {
    fn insert(&self, held: HeldTerminal, history: Vec<u8>) -> Result<()> {
        let id = held.id;
        let holder = self.holder.clone();
        let respond: Respond = Box::new(move |bytes| {
            let _ = holder.send(frame::encode_with_id(kind::INPUT, id, &bytes));
        });
        let changes = self.changes.clone();
        let notify: Notify = Box::new(move |change| {
            let _ = changes.send((id, change));
        });
        let exit = held.exited.then_some(held.exit_code);
        let screen = Screen::spawn(id, held.cols, held.rows, history, exit, respond, notify)?;
        self.terms
            .lock()
            .unwrap()
            .insert(id, Entry { held, screen });
        Ok(())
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
                        let result = self
                            .insert(terminal.clone(), Vec::new())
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
                        self.resolve(req, result);
                    }
                    FromHolder::Failed { req, message } => self.resolve(req, Err(message)),
                    FromHolder::Exited { id, exit_code } => {
                        if let Some(entry) = self.terms.lock().unwrap().get_mut(&id) {
                            entry.held.exited = true;
                            entry.held.exit_code = exit_code;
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
        if let Some(tx) = self.pending.lock().unwrap().remove(&req) {
            let _ = tx.send(result);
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
                features: ["attach", "labels", "status", "events"]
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
            "server.stop" => {
                let params: StopParams = parse(params)?;
                self.stopping.store(true, Ordering::SeqCst);
                if params.all.unwrap_or(false) {
                    info!("stopping every terminal");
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
        let argv = params
            .argv
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| crate::platform::default_shell(params.env.as_ref()));
        let spec = SpawnSpec {
            argv,
            cwd: params.cwd,
            env: params.env,
            cols: params.cols.unwrap_or(DEFAULT_COLS).clamp(2, 1000),
            rows: params.rows.unwrap_or(DEFAULT_ROWS).clamp(1, 1000),
            name: params.name.filter(|n| !n.is_empty()),
            labels: params.labels.unwrap_or_default(),
        };
        let req = self.next_req.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(req, tx);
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
        info!(id, "terminal killed");
        Ok(())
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
        screen.attach(tx).await;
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
    }
}

/// Sends events over a subscribed connection until the client goes away.
async fn run_events(conn: BufReader<BoxStream>, mut events: broadcast::Receiver<Event>) {
    let (mut reader, mut writer) = tokio::io::split(conn);
    let send = async {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => Event::Resync,
                Err(broadcast::error::RecvError::Closed) => break,
            };
            let message = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "event",
                "params": event,
            });
            let mut line = serde_json::to_vec(&message).unwrap_or_default();
            line.push(b'\n');
            if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    };
    // The client sends nothing more; reading tells when it goes away.
    let receive = async {
        let mut buf = [0u8; 1024];
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    };
    tokio::select! {
        () = send => {}
        () = receive => {}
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
