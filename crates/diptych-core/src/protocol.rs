//! The public API: JSON-RPC 2.0, one message per line.
//!
//! Compatibility rule: fields are only ever added, always as optional, and an
//! existing field never changes meaning. A breaking change bumps [`PROTOCOL`].
//!
//! After a successful `terminal.attach` the connection carries binary frames
//! (see [`attach`]) instead of JSON. After `events.subscribe` it carries
//! [`Event`] notifications.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol generation. Clients refuse a server with a different one.
pub const PROTOCOL: u32 = 1;

/// Frame kinds on an attached connection.
pub mod attach {
    /// Server to client: terminal output. Client to server: input for the program.
    pub const DATA: u8 = 1;
    /// Client to server: new size, `cols` then `rows`, each a little-endian u16.
    pub const RESIZE: u8 = 2;
    /// Server to client: the program ended. JSON payload: [`super::ExitEvent`].
    pub const EXIT: u8 = 3;
    /// Client to server: stop receiving output. The terminal keeps running.
    pub const DETACH: u8 = 4;
}

pub mod error {
    pub const PARSE: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL: i64 = -32603;
    /// No terminal has the given id.
    pub const NOT_FOUND: i64 = -32001;
    /// The terminal's program has ended.
    pub const NOT_RUNNING: i64 = -32002;
    /// The program could not be started.
    pub const START_FAILED: i64 = -32003;
    /// The terminal is not waiting to run again.
    pub const NOT_WAITING: i64 = -32004;
}

#[derive(Debug, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

/// An empty result.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct Empty {}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct HelloParams {
    /// A name for the connecting program, for logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct HelloResult {
    pub protocol: u32,
    pub version: String,
    pub pid: u32,
    /// Optional capabilities this server has, such as `"attach"`.
    pub features: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct StartParams {
    /// The program and its arguments. Defaults to the user's shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    /// The folder to start in. Defaults to the user's home folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The whole environment for the program. Defaults to the server's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Free-form labels for clients, kept as long as the terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TerminalStatus {
    Running,
    Exited,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TerminalInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub status: TerminalStatus,
    /// Set once the program has ended, when its exit code is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The title the program set, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// How many clients are attached.
    pub attached: u32,
    /// Milliseconds since the Unix epoch.
    pub created_at: u64,
    /// What the programs in the terminal reported about themselves, parents
    /// before their children. Empty when they reported nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub program_status: Vec<ProgramStatus>,
    /// What the terminal runs again after the computer restarts, when that is
    /// not simply the user's shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<ResumeInfo>,
    /// The terminal came back after a restart and waits for `terminal.resume`
    /// before anything runs in it. Its status is `exited` until then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
}

/// A command a terminal runs again after the computer restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResumeInfo {
    /// The program, then its arguments, each passed to it unchanged and never
    /// read by a shell. Untrusted text: show it escaped.
    pub argv: Vec<String>,
    /// The folder it runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// A program in the terminal asked for it (OSC 7577). Otherwise it is the
    /// command the terminal was started with.
    pub reported: bool,
}

/// One record a program reported about itself with OSC 7501.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProgramStatus {
    /// The record's place in the program's tree of records, such as
    /// `build/test`. Absent for the main record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub state: ProgramState,
    /// With `blocked`: what the program needs from the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<BlockedKind>,
    /// With `working` or `blocked`: percent done. Absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    /// A stable name for the program, such as `cargo`, inherited from the
    /// nearest record above when the record has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// A short label, for programs that report several records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// One line for people, exactly as the program wrote it. Show it as
    /// plain text; it is untrusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    /// When the record took its current state, in milliseconds since the Unix epoch.
    pub since: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProgramState {
    /// At rest, waiting for the user.
    Idle,
    /// Busy.
    Working,
    /// Finished; the user has not looked at the result yet.
    Done,
    /// Cannot go on until the user acts.
    Blocked,
    /// Failed and stopped.
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BlockedKind {
    /// Approve an action.
    Permission,
    /// Type an answer.
    Question,
    /// Sign in or give a credential.
    Auth,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct ListParams {
    /// Only terminals that carry all of these labels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListResult {
    pub terminals: Vec<TerminalInfo>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct IdParams {
    pub id: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReadFormat {
    /// Plain text.
    #[default]
    Text,
    /// Text with the escape sequences that reproduce colors and styles.
    Vt,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReadParams {
    pub id: String,
    /// Only the last this many lines. Defaults to the whole screen and history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ReadFormat>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReadResult {
    pub text: String,
    pub cols: u16,
    pub rows: u16,
    pub cursor: Cursor,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Cursor {
    /// Zero-based column on the visible screen.
    pub x: u16,
    /// Zero-based row on the visible screen.
    pub y: u16,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct WriteParams {
    pub id: String,
    /// Sent to the program as typed input. Use `\r` for Enter.
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ResizeParams {
    pub id: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AttachParams {
    pub id: String,
    /// The attaching client's size. The terminal takes it before the first frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct StopParams {
    /// Also end every terminal and the holder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all: Option<bool>,
    /// With `all`: bring the terminals back the next time the server starts,
    /// as after a restart of the computer. Otherwise they are forgotten.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ResumeParams {
    pub id: String,
    /// Start the user's shell in the terminal's folder instead of its command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<bool>,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct SubscribeParams {}

/// A notification on a subscribed connection:
/// `{"jsonrpc":"2.0","method":"event","params":<event>}`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event")]
pub enum Event {
    /// A terminal was started.
    #[serde(rename = "terminal.started")]
    Started { terminal: TerminalInfo },
    /// Something about a terminal changed: what its programs report, its
    /// title, its size or the clients attached to it.
    #[serde(rename = "terminal.changed")]
    Changed { terminal: TerminalInfo },
    /// A terminal's program ended.
    #[serde(rename = "terminal.exited")]
    Exited { terminal: TerminalInfo },
    /// A terminal was removed.
    #[serde(rename = "terminal.removed")]
    Removed { id: String },
    /// Events were missed because the client read too slowly: list the
    /// terminals again.
    #[serde(rename = "resync")]
    Resync,
}

/// Payload of an [`attach::EXIT`] frame.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ExitEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// The API's JSON Schema: every method with its params and result.
pub fn schema() -> Value {
    fn method<P: JsonSchema, R: JsonSchema>(description: &str) -> Value {
        serde_json::json!({
            "description": description,
            "params": schemars::schema_for!(P),
            "result": schemars::schema_for!(R),
        })
    }
    serde_json::json!({
        "protocol": PROTOCOL,
        "transport": "JSON-RPC 2.0, one message per line",
        "methods": {
            "hello": method::<HelloParams, HelloResult>("Protocol generation, version and features."),
            "terminal.start": method::<StartParams, TerminalInfo>("Start a program in a new terminal."),
            "terminal.list": method::<ListParams, ListResult>("List terminals."),
            "terminal.get": method::<IdParams, TerminalInfo>("Describe one terminal."),
            "terminal.read": method::<ReadParams, ReadResult>("Read a terminal's screen and history."),
            "terminal.write": method::<WriteParams, Empty>("Send input to a terminal's program."),
            "terminal.resize": method::<ResizeParams, Empty>("Change a terminal's size."),
            "terminal.kill": method::<IdParams, Empty>("End a terminal's program and forget the terminal."),
            "terminal.attach": method::<AttachParams, TerminalInfo>("Stream a terminal. After the result the connection carries binary frames."),
            "terminal.resume": method::<ResumeParams, TerminalInfo>("Run a waiting terminal's command again, or the user's shell in its place."),
            "events.subscribe": method::<SubscribeParams, Empty>("Receive events. After the result the connection carries `event` notifications."),
            "server.stop": method::<StopParams, Empty>("Stop the server. Terminals keep running unless `all` is set; with `keep` too, they come back the next time it starts."),
        },
        "attach_frames": {
            "header": "kind (u8), payload length (u32, little-endian)",
            "kinds": {
                "1": "DATA: output (server to client) or input (client to server)",
                "2": "RESIZE: client to server, cols and rows as little-endian u16",
                "3": "EXIT: server to client, JSON payload",
                "4": "DETACH: client to server",
            },
            "exit": schemars::schema_for!(ExitEvent),
        },
        "event": schemars::schema_for!(Event),
    })
}
