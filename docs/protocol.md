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

### Several connections at once

`panallel-core connect --mux` carries any number of connections over one
standard input and output. Each connection, called a stream here, works
exactly like one made with `connect`. An app that reaches another machine
this way needs only one SSH connection to it, however many terminals it
shows. Both directions carry frames:

| Bytes | Field |
| ----- | ----- |
| 1 | kind |
| 4 | stream number, little-endian |
| 4 | payload length, little-endian; at most 1 MiB |
| n | payload |

| Kind | Name | Direction | Payload |
| ---- | ---- | --------- | ------- |
| 1 | OPEN | app to panallel-core | JSON: `{"start": true}` also starts the server when it is not running |
| 2 | DATA | both | bytes of the stream, unchanged |
| 3 | CLOSE | both | from the app: empty, and ends the stream |

The app picks the number of each new stream and never uses one twice. It may
send DATA right after OPEN: what arrives before the server answers waits for
it. panallel-core sends CLOSE once for every stream it was asked to open, when
the stream ends for any reason, including the app closing it. When the stream
could not be opened, the payload says why: `{"error": "not-running", "message":
"..."}` when the server is not running and `start` was not set, or `"error":
"failed"` otherwise. Frames of other kinds are skipped. Closing standard input
ends every stream.

Versions of panallel-core from before `--mux` exit with code 2 and name the
option on standard error; apps can fall back to one `connect` per connection.

### On other machines

`panallel-core connect --on <machine>` connects to the server on another
machine the same way, through SSH: the API, attaching and events work exactly
as they do here, and the terminals run on that machine. Exit codes pass
through, so 3 still means the server there is not running. `panallel-core
machine ls --json` lists the machines:

```json
[{"name": "vps", "destination": "me@vps.example.com", "system": {"os": "linux", "arch": "x86_64"}, "program": ".local/share/panallel-core/programs/1f3a9c0b7e42/panallel-core", "version": "0.1.0"}]
```

panallel-core runs the system's `ssh` program, so the user's SSH
configuration, keys, agent and known hosts apply. It never turns off host key
checks, and it never lets SSH ask anything while connecting for an app: the
machine must accept the user's key. `PANALLEL_CORE_SSH` names another `ssh`
program, and `PANALLEL_CORE_SSH_CONFIG` an SSH configuration file to use
instead of the user's own.

`panallel-core machine add` installs panallel-core on the machine, in
`~/.local/share/panallel-core/programs/`, and its state folder there is the
usual one. Machines run Linux or macOS, on x86_64 or arm64.

## Messages

Each message is one line of JSON-RPC 2.0, ended by `\n`. Requests without an
`id` are notifications and get no reply. Send `hello` first and check that
`protocol` is `1`.

```json
{"jsonrpc":"2.0","id":1,"method":"hello","params":{"client":"my-tool"}}
{"jsonrpc":"2.0","id":1,"result":{"protocol":1,"version":"0.1.0","pid":4242,"features":["attach","labels","status","events","resume"]}}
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
| `terminal.resume` | `id`, `shell?` | terminal |
| `events.subscribe` | none | `{}`, then events |
| `server.stop` | `all?`, `keep?` | `{}` |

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
  "created_at": 1765720000000,
  "program_status": [
    {"state": "working", "app": "npm", "progress": 40, "msg": "Building", "since": 1765720005000}
  ]
}
```

`status` is `running` or `exited`; an exited terminal also has `exit_code` when
it is known. `program_status` lists what the programs in the terminal reported
about themselves (see [Program status](#program-status)); it is left out when
they reported nothing. `waiting` and `resume` describe terminals that came back
after a restart (see [Coming back after a restart](#coming-back-after-a-restart)).
Exited terminals stay listed, with their last screen readable,
until `terminal.kill` removes them. `terminal.kill` on a running terminal ends
its program first.

`server.stop` stops the server. Programs keep running in the holder, and the
next server picks them up with their screens. With `all: true` every program
ends as well, and the terminals are forgotten; with `keep: true` too, they come
back the next time the server starts, as after a restart of the computer (see
[Coming back after a restart](#coming-back-after-a-restart)).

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

## Events

After a successful `events.subscribe` reply, the connection carries only
notifications, one per line; use another connection for requests.

```json
{"jsonrpc":"2.0","method":"event","params":{"event":"terminal.changed","terminal":{"id":"3","...":"..."}}}
```

| `event` | Fields | When |
| ------- | ------ | ---- |
| `terminal.started` | `terminal` | A terminal was started |
| `terminal.changed` | `terminal` | Its program status, title, size or attached clients changed |
| `terminal.exited` | `terminal` | Its program ended |
| `terminal.removed` | `id` | It was removed |
| `resync` | none | Events were missed: list the terminals again |

Changes are sent in batches, at most about twenty times a second, each with the
terminal as it is when sent. A client that subscribes first and then lists the
terminals misses nothing.

## Program status

Programs can tell their terminal what they are doing with OSC 7501, the
Program Status Protocol: whether they are idle, working, done, blocked on the
user or failed, how far along they are, and why. A program writes

```
ESC ] 7501 ; state=working:app=build:progress=40:msg=QnVpbGRpbmc= ESC \
```

where `msg` and `title` are base64 UTF-8 text, and `id` places the record in a
tree (`deploy`, `deploy/db`) when a program reports on several things at once.
Each report replaces its record; `state=clear` removes a record and everything
below it, or every record when it has no `id`.

The server keeps the records of each terminal and lists them in
`program_status`, parents before their children, each with the `app` it has or
inherits. It never reads meaning into `msg` or `title`; show them as plain
text. The rules that keep the records honest:

- Records of `working` and `blocked` end when the program ends or the shell
  starts a new prompt (OSC 133 `A`). `done`, `error` and `idle` stay until the
  program replaces or clears them, or the terminal is reset (`ESC c`).
- A report with an unknown state, a bad id, text that is not valid base64 UTF-8,
  a control character, or anything over the protocol's limits changes nothing.
- A terminal keeps at most 256 records; a new one replaces the one updated
  least recently.
- `OSC 7501 ; ?` is answered with `OSC 7501 ; ? ST`: reports are supported.
- Reports and that question are removed from the output sent to attached
  clients.

`since` is when the record took its current state, in milliseconds since the
Unix epoch. After a server restart the records are rebuilt from the output the
holder kept.

## Coming back after a restart

The server keeps its terminals saved in its state folder, in a file only the
user can read. When the computer restarts and the server starts again, the
terminals come back with their ids, names, labels, folders and sizes:

- A terminal that ran the user's shell starts the shell again on its own.
- Any other terminal comes back **waiting**: `waiting` is `true`, `status` is
  `exited`, and `resume` says what it would run. Nothing runs until a client
  calls `terminal.resume`; with `shell: true` it starts the user's shell in the
  terminal's folder instead. `terminal.write` and `terminal.resize` fail with
  -32002 until then, and `terminal.resume` on any other terminal fails with
  -32004.

```json
"waiting": true,
"resume": {"argv": ["nvim", "-S", "/home/me/.local/state/nvim/sessions/web.vim"], "cwd": "/home/me/web", "reported": true}
```

`reported` is `true` when a program in the terminal asked for the command (see
below), and `false` when it is the command the terminal was started with. A
running terminal has `resume` only when a program in it asked for one. `argv`
is untrusted text: show it escaped, and never pass it to a shell.

Environment variables are never saved; programs that come back get the
server's environment. A terminal whose program has ended does not come back,
unless it ended in the last few seconds before the server stopped, as programs
do while the computer shuts down. Terminals removed with `terminal.kill` or
ended with `server.stop` and `all` never come back.

### Asking to run again

Programs ask to be started again after a restart with OSC 7577, the Program
Resume Protocol. Each terminal's first program gets a random token in
`OSC7577_TOKEN`; a program holding it reports the command that brings it back:

```
ESC ] 7577 ; pid=74877:time=1795543200:argv=bnZpbQ==,LVM=:cwd=L2hvbWUvbWUvd2Vi:mac=<hex> ESC \
```

`argv` elements and `cwd` are base64 UTF-8; the program is an absolute path or
a name looked up on `PATH`. `mac` is the SHA-256, in lowercase hex, of the body
before `:mac=`, a `:` and the token. `clear=1` in place of `argv` withdraws the
request. The server:

- ignores a report whose `mac` is wrong or whose `time` is more than 60 seconds
  from its clock, or older than the last one it accepted from that process;
- rejects a report that breaks any other rule (a malformed or repeated key, a
  relative path, a control character, a key in `need` it does not know), and
  forgets what that process asked for before;
- keeps one request per terminal, from the last report, and forgets it a few
  seconds after the process that asked ends;
- never passes on a token from its own environment, removes the reports from
  the output sent to clients, and does not accept any when it runs with
  administrator rights (set `PANALLEL_CORE_RESUME_ELEVATED=1` to allow it).

On Windows only program files (`.exe`, `.com`) run again: a batch file would
have its arguments read by the command interpreter.

## Programs in a terminal

The user's shell runs as a login shell on macOS and Linux, as it does when the
user logs in or connects over SSH, so it reads the same profile.

Every program started in a terminal gets these environment variables:

| Variable | Value |
| -------- | ----- |
| `TERM` | `xterm-256color` |
| `COLORTERM` | `truecolor` |
| `PANALLEL_CORE_TERMINAL_ID` | The terminal's id |
| `PANALLEL_CORE_HOME` | The state folder of the server that runs it, so `panallel-core` commands run inside reach the same server |
| `OSC7577_TOKEN` | The terminal's resume token, for the first program only (see [Asking to run again](#asking-to-run-again)) |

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
| -32004 | The terminal is not waiting to run again |
