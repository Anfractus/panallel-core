//! A client for the API, used by the command line and the tests.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::ipc::{self, BoxStream};
use crate::paths::Paths;
use crate::protocol::{
    Empty, Event, HelloParams, HelloResult, PROTOCOL, Response, SubscribeParams, WatchEvent,
    WatchParams, WatchResult,
};

/// The server is not running and was not started.
#[derive(Debug)]
pub struct NotRunning;

impl std::fmt::Display for NotRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the diptych-core server is not running")
    }
}

impl std::error::Error for NotRunning {}

pub struct Client {
    conn: BufReader<BoxStream>,
    next_id: u64,
    pub hello: HelloResult,
}

impl Client {
    /// Connects to the server. With `autostart`, starts it first if needed.
    pub async fn connect(paths: &Paths, autostart: bool) -> Result<Self> {
        let stream = open(paths, autostart).await?;
        let mut client = Self {
            conn: BufReader::new(stream),
            next_id: 1,
            hello: HelloResult {
                protocol: 0,
                version: String::new(),
                pid: 0,
                features: Vec::new(),
            },
        };
        let hello: HelloResult = client
            .call(
                "hello",
                HelloParams {
                    client: Some("diptych-core".to_owned()),
                },
            )
            .await?;
        if hello.protocol != PROTOCOL {
            bail!(
                "the running server ({}) speaks protocol {}, this program speaks {PROTOCOL}; \
                 restart it with `diptych-core server stop`",
                hello.version,
                hello.protocol
            );
        }
        client.hello = hello;
        Ok(client)
    }

    /// Calls a method. Errors from the server come back as [`crate::protocol::RpcError`].
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: P,
    ) -> Result<R> {
        let id = self.next_id;
        self.next_id += 1;
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        self.conn.write_all(&line).await?;
        self.conn.flush().await?;
        let mut answer = Vec::new();
        if self.conn.read_until(b'\n', &mut answer).await? == 0 {
            bail!("the server closed the connection");
        }
        let response: Response =
            serde_json::from_slice(&answer).context("unreadable answer from the server")?;
        if let Some(error) = response.error {
            return Err(error.into());
        }
        Ok(serde_json::from_value(
            response.result.unwrap_or(Value::Null),
        )?)
    }

    /// Turns this connection into a stream of events; read them with [`Self::next_event`].
    pub async fn subscribe(&mut self) -> Result<()> {
        let _: Empty = self.call("events.subscribe", SubscribeParams {}).await?;
        Ok(())
    }

    /// The next event on a subscribed connection, or `None` when the server closed it.
    pub async fn next_event(&mut self) -> Result<Option<Event>> {
        self.next_notification().await
    }

    /// Turns this connection into a stream of changes to these paths; read
    /// them with [`Self::next_change`].
    pub async fn watch(&mut self, params: WatchParams) -> Result<WatchResult> {
        self.call("file.watch", params).await
    }

    /// The next change on a watching connection, or `None` when the server closed it.
    pub async fn next_change(&mut self) -> Result<Option<WatchEvent>> {
        self.next_notification().await
    }

    async fn next_notification<E: DeserializeOwned>(&mut self) -> Result<Option<E>> {
        loop {
            let mut line = Vec::new();
            if self.conn.read_until(b'\n', &mut line).await? == 0 {
                return Ok(None);
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let message: Value =
                serde_json::from_slice(&line).context("unreadable event from the server")?;
            if message.get("method").and_then(Value::as_str) == Some("event")
                && let Some(params) = message.get("params")
            {
                return Ok(Some(serde_json::from_value(params.clone())?));
            }
        }
    }

    /// The connection, for switching to frames after `terminal.attach`.
    pub fn into_stream(self) -> BufReader<BoxStream> {
        self.conn
    }
}

/// Opens a connection to the server, checked as [`ipc::connect`] does, without
/// sending anything. With `autostart`, starts the server first if needed.
pub async fn open(paths: &Paths, autostart: bool) -> Result<BoxStream> {
    match ipc::connect(&paths.server_endpoint()).await {
        Ok(stream) => Ok(stream),
        Err(e) if ipc::is_not_running(&e) && autostart => start_server(paths).await,
        Err(e) if ipc::is_not_running(&e) => Err(NotRunning.into()),
        Err(e) => Err(e).context("cannot reach the diptych-core server"),
    }
}

/// Whether a server answers for this state folder.
pub async fn is_running(paths: &Paths) -> bool {
    ipc::connect(&paths.server_endpoint()).await.is_ok()
}

/// Whether a holder runs for this state folder.
pub async fn holder_is_running(paths: &Paths) -> bool {
    ipc::connect(&paths.holder_endpoint()).await.is_ok()
}

async fn start_server(paths: &Paths) -> Result<BoxStream> {
    paths.ensure()?;
    crate::launch::spawn_background(paths, &["server", "run"])?;
    let endpoint = paths.server_endpoint();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        tokio::time::sleep(Duration::from_millis(25)).await;
        match ipc::connect(&endpoint).await {
            Ok(stream) => return Ok(stream),
            Err(e) if ipc::is_not_running(&e) && Instant::now() < deadline => {}
            Err(e) if ipc::is_not_running(&e) => bail!(
                "the server did not start; see the logs in {}",
                paths.logs().display()
            ),
            Err(e) => return Err(e).context("cannot reach the diptych-core server"),
        }
    }
}
