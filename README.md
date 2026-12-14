# panallel-core

**Terminals that keep running.**

panallel-core is the terminal engine behind [Panallel](https://github.com/Anfractus/Panallel). It runs your shells, programs and coding agents in terminals that outlive the window that opened them. Close the app, restart it, even update the engine itself: your programs keep running, and you pick up exactly where you left off.

It draws nothing on its own. Panallel and any other client connect to it through a small local API, so you can build your own tools on top of it too.

panallel-core is built by [Anfractus](https://github.com/Anfractus).

> **Status:** under active development. There is no usable release yet. Star or watch the repository to follow along.

## Highlights

- **Persistent terminals.** Programs keep running when you close the window. Reattach from any client and see the screen exactly as it was.
- **Survives restarts and updates.** A tiny holder process owns every terminal, so the engine can crash, restart or upgrade without killing a single program.
- **Your agents, on your servers.** Add your own server or VPS over SSH and run agents there. They keep working while your laptop is closed.
- **Files and commands on every machine.** Run a command, read and write files, and watch folders on any connected machine, so apps can show file trees and diffs for remote projects too.
- **Your workspace, everywhere.** Clients can keep their own layout on each machine, so you find the same tabs and splits from any computer.
- **Status at a glance.** Programs can report whether they are working, done, waiting for you or failed, and how to reopen themselves after a reboot, using open terminal escape sequences (OSC 7501 and OSC 7577).
- **A real API.** JSON-RPC over a named pipe on Windows and a Unix socket on macOS and Linux, with a published JSON Schema so clients in any language stay in sync.
- **Private and local.** Only your user account can connect. Terminal input and output are never written to logs.
- **First-class on Windows, macOS and Linux.**

## Planned command line

```sh
panallel-core run --bg -- npm run dev    # start a program in a background terminal
panallel-core ls                         # list your terminals
panallel-core attach <id>                # jump in (ctrl+] to detach)
panallel-core read <id> --lines 50       # print the latest output
panallel-core kill <id>

panallel-core machine add user@host --name my-vps   # add your own server over SSH
panallel-core run --on my-vps --bg -- npm test       # run it there, keep it running
```

## Building from source

You need the stable Rust toolchain.

```sh
cargo build
cargo test
```
