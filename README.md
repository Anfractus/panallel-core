# diptych-core

**Terminals that keep running.**

diptych-core is the terminal engine behind [Diptych](https://github.com/Anfractus/diptych), written in Rust. It runs your shells, programs and coding agents in terminals that outlive the window that opened them. Close the app, restart it, even update the engine itself: your programs keep running, and you pick up exactly where you left off.

It draws nothing on its own. Diptych and any other client connect to it through a small local API, so you can build your own tools on top of it too.

diptych-core is built by [Anfractus](https://github.com/Anfractus).

> **Status:** early preview. Persistent terminals, status reports, terminals that come back after a reboot, terminals on your own servers over SSH, and commands, files and folder watching on every machine work today on Windows, macOS and Linux. Diptych browses files and changes with them. Star or watch the repository to follow along.

## Highlights

- **Persistent terminals.** Programs keep running when you close the window. Reattach from any client and see the screen exactly as it was, with everything it printed before to scroll back through.
- **Survives restarts and updates.** A tiny holder process owns every terminal, so the engine can crash, restart or upgrade without killing a single program.
- **Back after a reboot.** Restart your computer and your terminals are there again: shells reopen in their folders, and programs that asked to come back wait for one key to run again.
- **Your agents, on your servers.** Add your own server or VPS over SSH and run agents there. They keep working while your laptop is closed.
- **Files and commands on every machine.** Run a command, read and write files, and watch folders on any connected machine, so apps can show file trees and diffs for remote projects too.
- **Your workspace, everywhere.** Clients can keep their own layout on each machine, so you find the same tabs and splits from any computer.
- **Status at a glance.** Programs can report whether they are working, done, waiting for you or failed, and how to reopen themselves after a reboot, using open terminal escape sequences (OSC 7501 and OSC 7577).
- **A real API.** JSON-RPC over a named pipe on Windows and a Unix socket on macOS and Linux, with a published JSON Schema so clients in any language stay in sync.
- **Private and local.** Only your user account can connect. Terminal input and output, command output and file contents are never written to logs.
- **First-class on Windows, macOS and Linux.**

## Install

On Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/Anfractus/diptych-core/main/install.ps1 | iex
```

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/Anfractus/diptych-core/main/install.sh | sh
```

The script downloads the program for your system from the
[latest release](https://github.com/Anfractus/diptych-core/releases/latest),
checks it against the release's checksums and puts it in
`%LOCALAPPDATA%\Programs\diptych-core` (added to your `PATH`) on Windows, or in
`~/.local/bin` on macOS and Linux. Run it again to update; your terminals keep
running. Set `DIPTYCH_CORE_INSTALL_DIR` to install somewhere else, and
`DIPTYCH_CORE_NO_PATH=1` to leave your `PATH` as it is. Diptych's desktop app
can also install it for you.

To install by hand, download the file for your system and put it on your
`PATH` as `diptych-core` (`diptych-core.exe` on Windows):

| System | File |
| --- | --- |
| Windows (x86_64, and Arm through emulation) | `diptych-core-x86_64-pc-windows-msvc.exe` |
| macOS (Apple silicon) | `diptych-core-aarch64-apple-darwin` |
| macOS (Intel) | `diptych-core-x86_64-apple-darwin` |
| Linux (x86_64), any distribution | `diptych-core-x86_64-unknown-linux-musl` |
| Linux (arm64), any distribution | `diptych-core-aarch64-unknown-linux-musl` |

On macOS and Linux, make it executable with `chmod +x`. Every release lists the
files' SHA-256 checksums in `SHA256SUMS`, and `gh attestation verify <file>
--repo Anfractus/diptych-core` confirms that a file was built from this
repository by its release workflow.

The programs are not code-signed yet. A file downloaded with a browser may make
Windows warn that it doesn't recognize the app; choose **More info**, then
**Run anyway**. If Windows' Smart App Control is on, it blocks programs that
are not signed, so diptych-core can't run there for now.

To uninstall, run `diptych-core server stop --all` (this ends your terminals),
then delete the program and take its folder off your `PATH`.

## Command line

```sh
diptych-core run                        # open your shell in a terminal that keeps running
diptych-core run --bg -- npm run dev    # start a program in a background terminal
diptych-core ls                         # list your terminals
diptych-core attach <id>                # jump back in (ctrl+] to detach)
diptych-core read <id> --lines 50       # print the latest output
diptych-core wait <id> --status done    # wait until the program is done (or ends)
diptych-core resume <id>                # after a reboot, run the program again
diptych-core kill <id>                  # end a terminal and its program
diptych-core server stop                # stop the engine; your programs keep running
```

Close the window, open a new one and run `diptych-core ls`: your terminals are
still there, with what each program last reported, such as `working 40%` or
`blocked (permission)`. The engine starts on its own the first time you need it.

`wait` makes scripts and agents easy to chain: it returns when the program
reports one of the states you name, or passes on its exit code when it ends.
Programs started in a terminal find its id in `DIPTYCH_CORE_TERMINAL_ID`, so
they can start, watch and wait for terminals of their own.

After a reboot your terminals come back with their names and folders. Shells
start again on their own. Other programs wait until you choose: `resume <id>`
runs the program again, and `resume <id> --shell` opens your shell there
instead. Nothing a program asked for runs without you.

## Your own servers

Run terminals on your own server or VPS, so your builds and agents keep working
while your laptop is closed:

```sh
diptych-core machine add me@my-vps.example.com --name vps   # once: installs diptych-core there
diptych-core run --on vps                                   # your shell there, right here
diptych-core run --on vps --bg -- npm test                  # keep it running there
diptych-core ls --on vps                                    # every command takes --on
```

diptych-core uses your system's `ssh`, so your SSH configuration, keys and
known hosts work as they are. Apps connect in the background, so the server
needs to accept your SSH key without asking for a password; `machine add` checks
this and tells you what to do. Servers can run Linux or macOS, on x86_64 or
arm64.

`machine add` installs the same version of diptych-core on the server. When
the server runs a different system than your computer (from Windows, for
example), it downloads the ready-made program for that system from the
version's release, checks it against the release's checksums, and keeps it for
your next server. `--program FILE` installs a program of your own instead.

## For developers

Everything the command line does goes through the local API: JSON-RPC 2.0, one
message per line, with a binary stream for attached terminals. See
[docs/protocol.md](docs/protocol.md), or run `diptych-core schema` for the JSON
Schema of every method.

Apps can also run `diptych-core connect` and talk to the engine over its
standard input and output: it starts the engine when needed and checks that the
connection is really yours before passing anything through. With `--mux` it
carries any number of connections at once, so an app needs only one SSH
connection per server, however many terminals it shows.

## Building from source

You need Rust 1.96 or newer.

```sh
cargo build --release
cargo test
```

- **Windows:** nothing else to install. The repository's `.cargo/config.toml`
  links the screen engine's prebuilt library with the `rust-lld` linker that
  ships with Rust.
- **macOS:** nothing else to install.
- **Linux:** the screen engine is compiled from source and needs
  [Zig](https://ziglang.org) 0.17 on your `PATH` (or in the `ZIG` environment
  variable).

The first build downloads the screen engine's pinned, checksum-verified sources
or prebuilt library.

## Contributing

Bug reports, ideas and pull requests are welcome. See
[CONTRIBUTING.md](CONTRIBUTING.md) to get started.

## License

Copyright 2026 Anfractus.

diptych-core is open source under the
[GNU Affero General Public License v3.0](LICENSE) (AGPL-3.0-only).
"diptych-core", "Diptych" and "Anfractus" are trademarks of Anfractus; see the
[trademark policy](TRADEMARKS.md).
