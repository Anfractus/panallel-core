# panallel-core API

Clients talk to panallel-core through a local connection that only the user who
started it can open. This document describes protocol generation **1**.
`panallel-core schema` prints the JSON Schema of every method, generated from the
same code the server runs.

## Connecting

| System  | Endpoint |
| ------- | -------- |
| Windows | Named pipe `\\.\pipe\panallel-core-<user>-<hash>-server` |
| macOS, Linux | Unix socket `<state folder>/server.sock` |

The state folder is `%LOCALAPPDATA%\panallel-core` on Windows and
`$XDG_STATE_HOME/panallel-core` (or `~/.local/state/panallel-core`) elsewhere.
`PANALLEL_CORE_HOME` overrides it; the pipe name's hash is derived from the state
folder, so every state folder has its own server.

On Windows the pipe admits only the current user and the system, and clients
should check that the process serving the pipe runs as the current user before
sending anything. On Unix the socket lives in a folder only the user can enter.

If nothing is listening, start the server with `panallel-core server start` (the
command line does this on its own when needed).

### Through the command line

Clients that cannot make the Windows check themselves can run
`panallel-core connect`. It starts the server when needed, connects and checks
it, then passes bytes unchanged between its standard input and output and the
server: everything below works the same through it. It exits when either side
closes, so keep its standard input open while waiting for answers. With
`--no-start` it exits with code 3 instead of starting a server that is not
running.

## Messages

Each message is one line of JSON-RPC 2.0, ended by `\n`. Requests without an
`id` are notifications and get no reply. Send `hello` first and check that
`protocol` is `1`.

```json
{"jsonrpc":"2.0","id":1,"method":"hello","params":{"client":"my-tool"}}
{"jsonrpc":"2.0","id":1,"result":{"protocol":1,"version":"0.1.0","pid":4242,"features":["attach","labels"]}}
```

**Compatibility rule.** Within a protocol generation, fields are only added,
always as optional, and no field changes meaning. Clients ignore fields they do
not know. A breaking change starts a new generation.

## Methods

| Method | Params | Result |
| ------ | ------ | ------ |
| `hello` | `client?` | `protocol`, `version`, `pid`, `features` |
| `terminal.start` | `argv?`, `cwd?`, `env?`, `cols?`, `rows?`, `name?`, `labels?` | terminal |
| `terminal.list` | `labels?` (terminals carrying all of them) | `terminals` |
| `terminal.get` | `id` | terminal |
| `terminal.read` | `id`, `lines?`, `format?` (`text` or `vt`) | `text`, `cols`, `rows`, `cursor` |
| `terminal.write` | `id`, `text` | `{}` |
| `terminal.resize` | `id`, `cols`, `rows` | `{}` |
| `terminal.kill` | `id` | `{}` |
| `terminal.attach` | `id`, `cols?`, `rows?` | terminal, then frames |
| `server.stop` | `all?` | `{}` |

Without `argv`, `terminal.start` runs the user's shell. Without `cwd` it starts in
the user's home folder. `env`, when given, is the program's whole environment.
`labels` are free-form strings that clients use to organize terminals; the
server keeps them as long as the terminal and never interprets them.

A **terminal** looks like this:

```json
{
  "id": "3",
  "name": "dev server",
  "argv": ["npm", "run", "dev"],
  "cwd": "/home/me/web",
  "labels": {"project": "web"},
  "pid": 51234,
  "cols": 120,
  "rows": 32,
  "status": "running",
  "title": "npm",
  "attached": 1,
  "created_at": 1765720000000
}
```

`status` is `running` or `exited`; an exited terminal also has `exit_code` when
it is known. Exited terminals stay listed, with their last screen readable,
until `terminal.kill` removes them. `terminal.kill` on a running terminal ends
its program first.

`server.stop` stops the server. Programs keep running in the holder, and the
next server picks them up with their screens. With `all: true` every program
ends as well.

## Attaching

After a successful `terminal.attach` reply, the connection stops carrying JSON
and carries binary frames in both directions:

```
kind: u8 | length: u32, little-endian | payload: length bytes
```

| Kind | Name | Direction | Payload |
| ---- | ---- | --------- | ------- |
| 1 | DATA | server to client | terminal output |
| 1 | DATA | client to server | input for the program, such as key presses |
| 2 | RESIZE | client to server | `cols` then `rows`, each a little-endian u16 |
| 3 | EXIT | server to client | JSON: `{"exit_code": 0}`; the server then closes the connection |
| 4 | DETACH | client to server | empty; the server closes the connection |

The first DATA frame draws the whole current screen on a cleared terminal of the
terminal's size; every later frame continues from there, with nothing missed or
repeated. Several clients can attach to the same terminal; the last resize wins.

**Queries.** Programs sometimes ask their terminal a question, such as where the
cursor is, and wait for the answer on their input. The server answers every such
query itself and removes the queries from the output it sends, so a client's
terminal never answers a second time.

## Errors

Errors use JSON-RPC error objects:

| Code | Meaning |
| ---- | ------- |
| -32700 | The request is not valid JSON |
| -32601 | Unknown method |
| -32602 | Invalid params |
| -32603 | Internal error |
| -32001 | No terminal has this id |
| -32002 | The terminal's program has ended |
| -32003 | The program could not be started |
