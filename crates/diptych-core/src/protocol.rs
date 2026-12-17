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
    /// No terminal has the given id, or nothing is at the given path.
    pub const NOT_FOUND: i64 = -32001;
    /// The terminal's program has ended.
    pub const NOT_RUNNING: i64 = -32002;
    /// The program could not be started.
    pub const START_FAILED: i64 = -32003;
    /// The terminal is not waiting to run again.
    pub const NOT_WAITING: i64 = -32004;
    /// The file is not UTF-8 text; read it as base64.
    pub const NOT_TEXT: i64 = -32005;
    /// The file changed, or appeared, since the caller last looked.
    pub const CHANGED: i64 = -32006;
    /// A file or folder could not be read or written.
    pub const FILE_FAILED: i64 = -32007;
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
    /// Lines of scrollback to send above the screen in the first frame, at most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<u32>,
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

/// How bytes travel inside JSON strings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Encoding {
    /// Text in UTF-8.
    #[default]
    Utf8,
    /// Any bytes, in standard base64.
    Base64,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct RunParams {
    /// The program, then its arguments, each passed to it unchanged: no shell
    /// reads them.
    pub argv: Vec<String>,
    /// The folder to run in: absolute, or relative to the home folder.
    /// Defaults to the home folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Variables added to the server's environment for this program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    /// Text for the program's standard input, which is closed after it.
    /// Without it the program reads nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// Milliseconds the program may run before it is ended. Default 60000,
    /// at most 3600000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Bytes kept of each output. Default 1048576, at most 8388608.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u64>,
    /// How `stdout` and `stderr` are returned. With `utf8` (the default),
    /// bytes that are not UTF-8 become U+FFFD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<Encoding>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RunResult {
    /// The exit code, when the program exited by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The program ran out of time and was ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    /// Output past `max_output` was left out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdout_truncated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stderr_truncated: bool,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct PathParams {
    /// An absolute path, or one relative to the home folder.
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    File,
    Folder,
    /// A symbolic link (or, on Windows, a junction), not followed.
    Link,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FileInfo {
    pub kind: FileKind,
    /// Size in bytes.
    pub size: u64,
    /// Last change, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<u64>,
    /// Where a link points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FileEntry {
    pub name: String,
    #[serde(flatten)]
    pub info: FileInfo,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FolderList {
    /// The folder listed: absolute, without `.` parts. Listing `.` tells where
    /// the home folder is.
    pub path: String,
    /// The folder's entries, sorted by name.
    pub entries: Vec<FileEntry>,
    /// The folder has more entries than were listed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct FileReadParams {
    /// An absolute path, or one relative to the home folder. Links are followed.
    pub path: String,
    /// Where to start, in bytes. Default 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    /// How many bytes to read. Default and most 4194304.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    /// `utf8` (the default) fails with a `NOT_TEXT` error on a file that is
    /// not UTF-8 text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<Encoding>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FileReadResult {
    pub content: String,
    /// How many bytes of the file `content` holds, from `offset`. With `utf8`
    /// it can be a few less than asked for, so no character is cut in two;
    /// the next read starts at `offset + read`.
    pub read: u64,
    /// The whole file's size in bytes.
    pub size: u64,
    /// Last change, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct FileWriteParams {
    /// An absolute path, or one relative to the home folder. A link is
    /// followed, and the file it points to is written.
    pub path: String,
    /// The file's whole new content.
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<Encoding>,
    /// Create missing folders on the way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_folders: Option<bool>,
    /// Write only if no file is there yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_new: Option<bool>,
    /// Write only if the file's last change is still this one, as
    /// `file.read` or `file.stat` gave it. Otherwise fails with `CHANGED`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_modified: Option<u64>,
}

/// The API's JSON Schema: every method with its params and result.
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct WatchParams {
    /// Files and folders to watch: absolute paths, or relative to the home
    /// folder. A file need not exist yet, but its folder must.
    pub paths: Vec<String>,
    /// Also watch everything inside the folders, at any depth. Without it a
    /// folder reports changes to itself and to what is directly in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recursive: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct WatchResult {
    /// The watched paths, absolute, in the order they were asked for. Changes
    /// name paths that start with these.
    pub paths: Vec<String>,
}

/// A notification on a watching connection:
/// `{"jsonrpc":"2.0","method":"event","params":<event>}`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event")]
pub enum WatchEvent {
    /// These paths may have changed: they were created, written, removed or
    /// renamed. Look at them again to see what they are now.
    #[serde(rename = "file.changed")]
    Changed { paths: Vec<String> },
    /// Changes were missed: read the watched paths again.
    #[serde(rename = "resync")]
    Resync,
}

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
            "command.run": method::<RunParams, RunResult>("Run a program outside any terminal and return its output and exit code."),
            "file.read": method::<FileReadParams, FileReadResult>("Read part or all of a file."),
            "file.write": method::<FileWriteParams, FileInfo>("Replace a file's content in one step."),
            "file.list": method::<PathParams, FolderList>("List a folder."),
            "file.stat": method::<PathParams, FileInfo>("Describe a file, folder or link, without following a link."),
            "file.watch": method::<WatchParams, WatchResult>("Watch files and folders. After the result the connection carries `event` notifications about them."),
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
        "watch_event": schemars::schema_for!(WatchEvent),
    })
}
