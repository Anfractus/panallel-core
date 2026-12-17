//! diptych-core: runs programs in terminals that keep running after the window that opened them closes.

use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use diptych_core::client::{self, Client, NotRunning};
use diptych_core::frame;
use diptych_core::ipc::BoxStream;
use diptych_core::machines::{self, Machine, Os, Session, System};
use diptych_core::paths::Paths;
use diptych_core::platform::{self, InputReader, RESET_MODES, RawTerminal};
use diptych_core::protocol::{
    AttachParams, Empty, Event, ExitEvent, IdParams, ListParams, ListResult, ProgramState,
    ProgramStatus, ReadFormat, ReadParams, ReadResult, ResumeParams, StartParams, StopParams,
    TerminalInfo, TerminalStatus, attach,
};
use diptych_core::releases;
use diptych_core::resume;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(
    name = "diptych-core",
    version,
    about = "Terminals that keep running",
    propagate_version = true
)]
struct Cli {
    /// Run the command on another machine (see `diptych-core machine`)
    #[arg(long, global = true, value_name = "MACHINE")]
    on: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start a program in a new terminal (your shell if none is given)
    Run {
        /// Start it and print its id instead of attaching
        #[arg(long)]
        bg: bool,
        /// A name to find the terminal by
        #[arg(long)]
        name: Option<String>,
        /// Folder to start in (default: the current folder)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// A label for clients, as key=value; repeat for more
        #[arg(long = "label", value_name = "KEY=VALUE")]
        labels: Vec<String>,
        /// The program and its arguments
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// List terminals
    Ls {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Attach to a terminal (ctrl+] detaches)
    Attach { id: String },
    /// Print a terminal's screen and recent output
    Read {
        id: String,
        /// Only the last this many lines
        #[arg(long)]
        lines: Option<u32>,
        /// Keep colors and styles as escape sequences
        #[arg(long)]
        vt: bool,
    },
    /// End a terminal and its program
    Kill { id: String },
    /// Run a terminal that came back after a restart: its command, or your shell
    Resume {
        id: String,
        /// Start your shell in its folder instead
        #[arg(long)]
        shell: bool,
    },
    /// Wait until a terminal's program ends, or reports one of the given states
    ///
    /// Exits with the program's exit code when it ends, 0 when a state is
    /// reached, and 124 when the time runs out.
    Wait {
        id: String,
        /// Also stop when the program's main status becomes one of these:
        /// idle, working, done, blocked, error (comma-separated)
        #[arg(long, value_delimiter = ',', value_name = "STATES")]
        status: Vec<String>,
        /// Give up after this many seconds
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
    },
    /// Control the background server
    Server {
        #[command(subcommand)]
        action: ServerAction,
    },
    /// Your other machines, reached over SSH
    Machine {
        #[command(subcommand)]
        action: MachineAction,
    },
    /// Connect standard input and output to the server, for apps
    ///
    /// Starts the server if needed and checks it, then passes bytes unchanged in
    /// both directions. Exits when either side closes. With --on, the server on
    /// that machine, through SSH.
    Connect {
        /// Exit with code 3 instead of starting the server when it is not running
        #[arg(long)]
        no_start: bool,
        /// Carry several connections at once, in frames (see docs/protocol.md)
        #[arg(long, conflicts_with = "no_start")]
        mux: bool,
    },
    /// Print the API's JSON Schema
    Schema,
    #[command(hide = true)]
    Holder,
    #[command(hide = true, name = "__test-program")]
    TestProgram,
    /// A command passed on from another machine, as hex-encoded arguments.
    #[command(hide = true, name = "__remote")]
    Remote { args: String },
}

#[derive(Subcommand)]
enum MachineAction {
    /// Add a machine you reach over SSH, and install diptych-core on it
    Add {
        /// What ssh connects to: host, user@host, or a host from your SSH configuration
        destination: String,
        /// The name to use with --on (default: from the host's name)
        #[arg(long)]
        name: Option<String>,
        /// The SSH port, when it is not the usual one or set in your SSH configuration
        #[arg(long)]
        port: Option<u16>,
        /// Install this diptych-core program there, instead of this one or the
        /// ready-made one for the machine's system
        #[arg(long, value_name = "FILE")]
        program: Option<PathBuf>,
        /// diptych-core's folder there, for its program and state
        #[arg(long, hide = true, value_name = "FOLDER")]
        folder: Option<String>,
    },
    /// List your machines
    Ls {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Install this version of diptych-core on a machine again
    Update {
        name: String,
        /// Install this diptych-core program there, instead of this one or the
        /// ready-made one for the machine's system
        #[arg(long, value_name = "FILE")]
        program: Option<PathBuf>,
    },
    /// Forget a machine; its terminals keep running there
    Rm { name: String },
}

#[derive(Subcommand)]
enum ServerAction {
    /// Start the server if it is not running
    Start,
    /// Stop the server; terminals keep running and come back when it starts again
    Stop {
        /// Also end every terminal
        #[arg(long)]
        all: bool,
        /// With --all: bring the terminals back the next time the server
        /// starts, as after a restart of the computer
        #[arg(long, requires = "all")]
        keep: bool,
    },
    /// Show whether the server is running
    Status,
    #[command(hide = true)]
    Run,
}

fn main() {
    let cli = Cli::parse();
    let code = match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("diptych-core: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli) -> Result<i32> {
    let paths = Paths::resolve()?;
    if let Some(machine) = &cli.on {
        return forward(&paths, machine, &cli.command);
    }
    match cli.command {
        Command::Machine { action } => machine_command(&paths, action),
        Command::Remote { args } => run_remote(&args),
        Command::Holder => diptych_core::holder::run(&paths).map(|()| 0),
        Command::Server {
            action: ServerAction::Run,
        } => diptych_core::server::run(&paths).map(|()| 0),
        Command::TestProgram => test_program(),
        Command::Connect { no_start, mux } => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            // Terminals waiting to come back are reason enough to start.
            let start = !no_start || diptych_core::restore::any(&paths);
            let code = if mux {
                runtime
                    .block_on(diptych_core::mux::serve(&paths))
                    .map(|()| 0)
            } else {
                runtime.block_on(connect_stdio(&paths, start))
            };
            // A read of standard input may still be waiting; don't wait for it.
            runtime.shutdown_background();
            code
        }
        Command::Schema => {
            let schema = diptych_core::protocol::schema();
            println!("{}", serde_json::to_string_pretty(&schema)?);
            Ok(0)
        }
        command => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(client_command(&paths, command)),
    }
}

async fn client_command(paths: &Paths, command: Command) -> Result<i32> {
    match command {
        Command::Run {
            bg,
            name,
            cwd,
            labels,
            argv,
        } => {
            if !bg && !std::io::stdin().is_terminal() {
                bail!("run needs an interactive terminal; use --bg to start in the background");
            }
            let cwd = match cwd {
                Some(dir) => std::path::absolute(&dir)?,
                None => std::env::current_dir().context("cannot read the current folder")?,
            };
            let env: BTreeMap<String, String> = std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect();
            let (cols, rows) = platform::terminal_size().unwrap_or((80, 24));
            let mut client = Client::connect(paths, true).await?;
            let info: TerminalInfo = client
                .call(
                    "terminal.start",
                    StartParams {
                        argv: (!argv.is_empty()).then_some(argv),
                        cwd: Some(cwd.to_string_lossy().into_owned()),
                        env: Some(env),
                        cols: Some(cols),
                        rows: Some(rows),
                        name,
                        labels: Some(parse_labels(&labels)?),
                    },
                )
                .await?;
            if bg {
                println!("{}", info.id);
                return Ok(0);
            }
            attach_session(paths, client, &info.id, true).await
        }
        Command::Ls { json } => {
            let mut client = Client::connect(paths, true).await?;
            let list: ListResult = client.call("terminal.list", ListParams::default()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list.terminals)?);
            } else {
                print_table(&list.terminals);
            }
            Ok(0)
        }
        Command::Attach { id } => {
            if !std::io::stdin().is_terminal() {
                bail!("attach needs an interactive terminal");
            }
            let client = Client::connect(paths, true).await?;
            attach_session(paths, client, &id, false).await
        }
        Command::Read { id, lines, vt } => {
            let mut client = Client::connect(paths, true).await?;
            let result: ReadResult = client
                .call(
                    "terminal.read",
                    ReadParams {
                        id,
                        lines,
                        format: vt.then_some(ReadFormat::Vt),
                    },
                )
                .await?;
            println!("{}", result.text);
            Ok(0)
        }
        Command::Kill { id } => {
            let mut client = Client::connect(paths, true).await?;
            let _: Empty = client.call("terminal.kill", IdParams { id }).await?;
            Ok(0)
        }
        Command::Resume { id, shell } => {
            let mut client = Client::connect(paths, true).await?;
            let before = get_terminal(&mut client, &id).await?;
            let _: TerminalInfo = client
                .call(
                    "terminal.resume",
                    ResumeParams {
                        id: id.clone(),
                        shell: shell.then_some(true),
                    },
                )
                .await?;
            match before.resume.filter(|_| !shell) {
                Some(again) => println!("Terminal {id} runs {} again.", command_text(&again.argv)),
                None => println!("Terminal {id} runs your shell."),
            }
            println!("`diptych-core attach {id}` to see it.");
            Ok(0)
        }
        Command::Wait {
            id,
            status,
            timeout,
        } => {
            let wanted = parse_states(&status)?;
            let waiting = wait_for(paths, &id, &wanted);
            let waited = match timeout {
                None => waiting.await?,
                Some(seconds) => {
                    match tokio::time::timeout(Duration::from_secs(seconds), waiting).await {
                        Ok(waited) => waited?,
                        Err(_) => {
                            eprintln!(
                                "diptych-core: terminal {id} is still running after {seconds}s"
                            );
                            return Ok(124);
                        }
                    }
                }
            };
            Ok(match waited {
                Waited::Reached(status) => {
                    println!("{}", describe_status(&status));
                    0
                }
                Waited::Ended(Some(code)) => {
                    println!("exited {code}");
                    code
                }
                Waited::Ended(None) => {
                    println!("exited");
                    0
                }
            })
        }
        Command::Server { action } => server_command(paths, action).await,
        Command::Schema
        | Command::Holder
        | Command::TestProgram
        | Command::Connect { .. }
        | Command::Machine { .. }
        | Command::Remote { .. } => {
            unreachable!()
        }
    }
}

/// Runs the command on another machine: the same command line, passed to
/// diptych-core there through SSH. Its output and exit code come back as they are.
fn forward(paths: &Paths, name: &str, command: &Command) -> Result<i32> {
    let session = match command {
        Command::Connect { .. } => Session::Background,
        Command::Run { bg: false, .. } | Command::Attach { .. }
            if std::io::stdin().is_terminal() =>
        {
            Session::Terminal
        }
        Command::Machine { .. }
        | Command::Schema
        | Command::Holder
        | Command::TestProgram
        | Command::Remote { .. }
        | Command::Server {
            action: ServerAction::Run,
        } => bail!("--on works with run, ls, attach, read, kill, resume, wait, server and connect"),
        _ => Session::Command,
    };
    let machine = machines::find(paths, name)?;
    let args = args_without_on()?;
    let status = machines::ssh(
        &machine.destination,
        machine.port,
        session,
        &machine.command(&args),
    )?
    .status()
    .context("cannot run ssh")?;
    Ok(status.code().unwrap_or(1))
}

/// This program's arguments without `--on <machine>`, which is only read before `--`.
fn args_without_on() -> Result<Vec<String>> {
    let mut args = std::env::args_os().skip(1).map(|arg| {
        arg.into_string()
            .map_err(|_| anyhow::anyhow!("arguments passed to another machine must be text"))
    });
    let mut out = Vec::new();
    while let Some(arg) = args.next() {
        let arg = arg?;
        if arg == "--" {
            out.push(arg);
            for rest in args {
                out.push(rest?);
            }
            break;
        }
        if arg == "--on" {
            args.next();
        } else if !arg.starts_with("--on=") {
            out.push(arg);
        }
    }
    Ok(out)
}

/// Runs a command passed on from another machine.
fn run_remote(encoded: &str) -> Result<i32> {
    let args = machines::decode_args(encoded)?;
    let cli = match Cli::try_parse_from(std::iter::once("diptych-core".to_owned()).chain(args)) {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return Ok(e.exit_code());
        }
    };
    if cli.on.is_some()
        || matches!(
            cli.command,
            Command::Remote { .. } | Command::Machine { .. }
        )
    {
        bail!("this command cannot be passed on to another machine");
    }
    run(cli)
}

fn machine_command(paths: &Paths, action: MachineAction) -> Result<i32> {
    match action {
        MachineAction::Add {
            destination,
            name,
            port,
            program,
            folder,
        } => {
            machines::check_destination(&destination)?;
            let name = match name {
                Some(name) => {
                    machines::check_name(&name)?;
                    name
                }
                None => machines::name_from(&destination)
                    .with_context(|| format!("choose a name for {destination} with --name"))?,
            };
            if let Some(folder) = &folder {
                machines::check_folder(folder)?;
            }
            let mut list = machines::load(paths)?;
            if list.iter().any(|m| m.name == name) {
                bail!(
                    "{name} is already added; `diptych-core machine update {name}` installs diptych-core there again"
                );
            }
            let system = reach(&destination, port)?;
            let mut machine = Machine {
                name,
                destination,
                port,
                folder,
                system,
                program: String::new(),
                version: String::new(),
            };
            install(paths, &mut machine, program.as_deref())?;
            note_logout(&machine);
            list.push(machine.clone());
            machines::save(paths, &list)?;
            println!(
                "Added {} ({}, diptych-core {}).",
                machine.name, machine.system, machine.version
            );
            println!(
                "`diptych-core run --on {}` opens a terminal there.",
                machine.name
            );
            Ok(0)
        }
        MachineAction::Ls { json } => {
            let list = machines::load(paths)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("No machines yet. `diptych-core machine add user@host` adds one.");
            } else {
                let rows: Vec<[String; 4]> = list
                    .iter()
                    .map(|m| {
                        let port = m.port.map(|p| format!(" (port {p})")).unwrap_or_default();
                        [
                            m.name.clone(),
                            format!("{}{port}", m.destination),
                            m.system.to_string(),
                            m.version.clone(),
                        ]
                    })
                    .collect();
                print_columns(&["NAME", "DESTINATION", "SYSTEM", "VERSION"], &rows);
            }
            Ok(0)
        }
        MachineAction::Update { name, program } => {
            let mut list = machines::load(paths)?;
            let machine = list
                .iter_mut()
                .find(|m| m.name == name)
                .with_context(|| format!("no machine is named {name}"))?;
            machine.system = reach(&machine.destination, machine.port)?;
            install(paths, machine, program.as_deref())?;
            note_logout(machine);
            let version = machine.version.clone();
            machines::save(paths, &list)?;
            println!(
                "diptych-core {version} is installed on {name}. Terminals already running there keep the version that started them until `diptych-core server stop --on {name}`."
            );
            Ok(0)
        }
        MachineAction::Rm { name } => {
            let mut list = machines::load(paths)?;
            let before = list.len();
            list.retain(|m| m.name != name);
            if list.len() == before {
                bail!("no machine is named {name}");
            }
            machines::save(paths, &list)?;
            println!("Forgot {name}. Its terminals keep running there.");
            Ok(0)
        }
    }
}

/// Connects to a machine and finds out what it runs. The first time, SSH may
/// ask to trust the machine or for a password; afterwards it must connect
/// without asking, as apps connect in the background where nobody can answer.
fn reach(destination: &str, port: Option<u16>) -> Result<System> {
    let probe = |session| -> Result<std::process::Output> {
        machines::ssh(destination, port, session, "uname -sm")?
            .stdin(Stdio::null())
            .output()
            .context("cannot run ssh")
    };
    let mut out = probe(Session::Background)?;
    if out.status.code() == Some(255) && std::io::stdin().is_terminal() {
        eprintln!("Connecting to {destination}...");
        let first = machines::ssh(destination, port, Session::FirstContact, "exit 0")?
            .status()
            .context("cannot run ssh")?;
        if !first.success() {
            bail!("cannot connect to {destination}");
        }
        out = probe(Session::Background)?;
        if out.status.code() == Some(255) {
            bail!(
                "SSH asks for a password to reach {destination}, and diptych-core connects in the background, where nobody can answer. Set up an SSH key for it (for example with `ssh-copy-id {destination}`) and try again."
            );
        }
    }
    let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    match out.status.code() {
        Some(0) => {}
        Some(255) if why.is_empty() => bail!("cannot connect to {destination}"),
        Some(255) => bail!("cannot connect to {destination}: {why}"),
        _ => bail!("{destination} answered, but not as Linux or macOS do"),
    }
    let text = String::from_utf8_lossy(&out.stdout);
    System::from_uname(&text).with_context(|| {
        format!(
            "{destination} runs {}; diptych-core runs on Linux and macOS, on x86_64 and arm64",
            text.trim()
        )
    })
}

/// Installs diptych-core on the machine unless the same program is there already:
/// this program when the machine runs the same system, otherwise the ready-made
/// one of this version for its system.
fn install(paths: &Paths, machine: &mut Machine, program: Option<&Path>) -> Result<()> {
    let file = match program {
        Some(file) => file.to_owned(),
        None if System::this() == Some(machine.system) => {
            std::env::current_exe().context("cannot find this program")?
        }
        None => {
            let version = diptych_core::VERSION;
            if !releases::kept(paths, version, machine.system).is_file() {
                eprintln!(
                    "Downloading diptych-core {version} for {}...",
                    machine.system
                );
            }
            releases::program(
                paths,
                &releases::Source::resolve()?,
                version,
                machine.system,
            )?
        }
    };
    let content = machines::read_program(&file, machine.system)?;
    let path = machine.program_for(&content);
    let version = match remote_version(machine, &path)? {
        Some(version) => version,
        None => {
            eprintln!(
                "Installing diptych-core on {} ({} MB)...",
                machine.name,
                content.len().div_ceil(1_000_000)
            );
            upload(machine, &path, &content)?;
            remote_version(machine, &path)?.with_context(|| {
                format!(
                    "diptych-core was installed on {} but does not start there",
                    machine.name
                )
            })?
        }
    };
    machine.program = path;
    machine.version = version;
    Ok(())
}

/// The version of the program at `program` on the machine, or `None` when it is not there.
fn remote_version(machine: &Machine, program: &str) -> Result<Option<String>> {
    let out = machines::ssh(
        &machine.destination,
        machine.port,
        Session::Background,
        &machines::version_command(program),
    )?
    .stdin(Stdio::null())
    .output()
    .context("cannot run ssh")?;
    if out.status.code() == Some(255) {
        bail!("lost the connection to {}", machine.name);
    }
    if !out.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    match lines.as_slice() {
        [line] => Ok(machines::read_version(line)),
        // Anything printed before diptych-core answers would garble what apps read.
        [.., last] if machines::read_version(last).is_some() => bail!(
            "your shell on {} prints text when it starts; remove that output (for example from ~/.bashrc), or apps cannot talk to diptych-core there",
            machine.name
        ),
        _ => Ok(None),
    }
}

fn upload(machine: &Machine, program: &str, content: &[u8]) -> Result<()> {
    let mut child = machines::ssh(
        &machine.destination,
        machine.port,
        Session::Background,
        &machines::install_command(program),
    )?
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .spawn()
    .context("cannot run ssh")?;
    let mut stdin = child.stdin.take().context("cannot write to ssh")?;
    let written = stdin.write_all(content);
    drop(stdin);
    let out = child.wait_with_output().context("cannot run ssh")?;
    if written.is_err() || !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        bail!("cannot install diptych-core on {}: {why}", machine.name);
    }
    Ok(())
}

/// Tells when the machine ends the user's programs at logout, terminals included.
fn note_logout(machine: &Machine) {
    if machine.system.os != Os::Linux {
        return;
    }
    let Ok(mut ssh) = machines::ssh(
        &machine.destination,
        machine.port,
        Session::Background,
        machines::LINGER_COMMAND,
    ) else {
        return;
    };
    if let Ok(out) = ssh.stdin(Stdio::null()).output()
        && machines::ends_programs_at_logout(&String::from_utf8_lossy(&out.stdout))
    {
        eprintln!(
            "Note: {} ends your programs when you log out, terminals included. Run `loginctl enable-linger` there once to keep them running.",
            machine.name
        );
    }
}

/// Prints rows under a header, in columns as wide as their widest cell.
fn print_columns(header: &[&str], rows: &[[String; 4]]) {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let text: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        println!("{}", text.join("  ").trim_end());
    };
    line(header.to_vec());
    for row in rows {
        line(row.iter().map(String::as_str).collect());
    }
}

enum Waited {
    Reached(ProgramStatus),
    Ended(Option<i32>),
}

fn parse_states(states: &[String]) -> Result<Vec<ProgramState>> {
    states
        .iter()
        .map(|state| {
            serde_json::from_value(serde_json::Value::String(state.trim().to_owned())).map_err(
                |_| {
                    anyhow::anyhow!(
                        "unknown state {state}; use idle, working, done, blocked or error"
                    )
                },
            )
        })
        .collect()
}

/// Whether waiting is over: the main status is one of `wanted`, or the program ended.
fn waited(info: &TerminalInfo, wanted: &[ProgramState]) -> Option<Waited> {
    if let Some(main) = info.program_status.iter().find(|r| r.id.is_none())
        && wanted.contains(&main.state)
    {
        return Some(Waited::Reached(main.clone()));
    }
    (info.status == TerminalStatus::Exited).then_some(Waited::Ended(info.exit_code))
}

async fn wait_for(paths: &Paths, id: &str, wanted: &[ProgramState]) -> Result<Waited> {
    let mut events = Client::connect(paths, true).await?;
    events.subscribe().await?;
    // Read the terminal after subscribing, so no change falls in between.
    let mut client = Client::connect(paths, true).await?;
    let mut info = get_terminal(&mut client, id).await?;
    loop {
        if let Some(waited) = waited(&info, wanted) {
            return Ok(waited);
        }
        match events.next_event().await? {
            None => bail!("lost the connection to the server"),
            Some(Event::Changed { terminal } | Event::Exited { terminal }) if terminal.id == id => {
                info = terminal;
            }
            Some(Event::Removed { id: gone }) if gone == id => bail!("terminal {id} was closed"),
            Some(Event::Resync) => info = get_terminal(&mut client, id).await?,
            Some(_) => {}
        }
    }
}

async fn get_terminal(client: &mut Client, id: &str) -> Result<TerminalInfo> {
    client
        .call("terminal.get", IdParams { id: id.to_owned() })
        .await
}

/// A short description of a status record, such as `blocked (permission): Approve the deploy?`.
fn describe_status(status: &ProgramStatus) -> String {
    let state = serde_json::to_value(status.state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let mut out = state;
    if let Some(progress) = status.progress {
        out.push_str(&format!(" {progress}%"));
    }
    if let Some(kind) = status.kind
        && let Some(kind) = serde_json::to_value(kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
    {
        out.push_str(&format!(" ({kind})"));
    }
    if let Some(msg) = &status.msg {
        out.push_str(": ");
        out.push_str(msg);
    }
    out
}

/// Relays bytes between standard input/output and the server. Apps that cannot
/// check who serves the pipe themselves talk to the server through this.
async fn connect_stdio(paths: &Paths, autostart: bool) -> Result<i32> {
    let stream = match client::open(paths, autostart).await {
        Ok(stream) => stream,
        Err(e) if e.is::<NotRunning>() => {
            eprintln!("diptych-core: {e}");
            return Ok(3);
        }
        Err(e) => return Err(e),
    };
    let (mut from_server, mut to_server) = tokio::io::split(stream);
    let upstream = async {
        let mut stdin = tokio::io::stdin();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if to_server.write_all(&buf[..n]).await.is_err()
                        || to_server.flush().await.is_err()
                    {
                        break;
                    }
                }
            }
        }
    };
    let downstream = async {
        let mut stdout = tokio::io::stdout();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match from_server.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdout.write_all(&buf[..n]).await.is_err() || stdout.flush().await.is_err() {
                        break;
                    }
                }
            }
        }
    };
    // Named pipes cannot be half-closed, so the connection ends with either side.
    tokio::select! {
        () = upstream => {}
        () = downstream => {}
    }
    Ok(0)
}

async fn server_command(paths: &Paths, action: ServerAction) -> Result<i32> {
    match action {
        ServerAction::Start => {
            let client = Client::connect(paths, true).await?;
            println!(
                "The server is running (version {}, pid {}).",
                client.hello.version, client.hello.pid
            );
            Ok(0)
        }
        ServerAction::Status => match Client::connect(paths, false).await {
            Ok(mut client) => {
                let list: ListResult = client.call("terminal.list", ListParams::default()).await?;
                let running = count_running(&list);
                println!(
                    "The server is running (version {}, pid {}) with {running} running {}.",
                    client.hello.version,
                    client.hello.pid,
                    plural(running, "terminal", "terminals")
                );
                Ok(0)
            }
            Err(e) if e.is::<NotRunning>() => {
                println!("The server is not running.");
                Ok(3)
            }
            Err(e) => Err(e),
        },
        ServerAction::Stop { all, keep } => {
            // A holder without a server still holds terminals: start a server to end them.
            let autostart = all && client::holder_is_running(paths).await;
            let mut client = match Client::connect(paths, autostart).await {
                Ok(client) => client,
                Err(e) if e.is::<NotRunning>() => {
                    println!("The server is not running.");
                    return Ok(0);
                }
                Err(e) => return Err(e),
            };
            let list: ListResult = client.call("terminal.list", ListParams::default()).await?;
            let running = count_running(&list);
            let _: Empty = client
                .call(
                    "server.stop",
                    StopParams {
                        all: Some(all),
                        keep: keep.then_some(true),
                    },
                )
                .await?;
            drop(client);
            wait_until(|| async { !client::is_running(paths).await }).await;
            if all {
                wait_until(|| async { !client::holder_is_running(paths).await }).await;
                println!(
                    "Stopped the server and ended {running} {}{}",
                    plural(running, "terminal", "terminals"),
                    if keep {
                        "; they come back the next time it starts."
                    } else {
                        "."
                    }
                );
            } else if running > 0 {
                println!(
                    "Stopped the server. {running} {} keep running and come back when it starts again.",
                    plural(running, "terminal", "terminals")
                );
            } else {
                println!("Stopped the server.");
            }
            Ok(0)
        }
        ServerAction::Run => unreachable!(),
    }
}

fn count_running(list: &ListResult) -> usize {
    list.terminals
        .iter()
        .filter(|t| t.status == TerminalStatus::Running)
        .count()
}

async fn wait_until<F, Fut>(mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..100 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 { one } else { many }
}

fn parse_labels(labels: &[String]) -> Result<BTreeMap<String, String>> {
    labels
        .iter()
        .map(|label| match label.split_once('=') {
            Some((k, v)) if !k.is_empty() => Ok((k.to_owned(), v.to_owned())),
            _ => bail!("a label looks like key=value, not {label}"),
        })
        .collect()
}

/// A command for people to read: arguments with spaces quoted, and
/// characters that hide or reorder text shown as escapes.
fn command_text(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            let shown: String = arg
                .chars()
                .map(|c| {
                    if c.is_control() || is_hiding(c) {
                        c.escape_unicode().to_string()
                    } else {
                        c.to_string()
                    }
                })
                .collect();
            if shown.is_empty() || shown.contains(char::is_whitespace) {
                format!("'{shown}'")
            } else {
                shown
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Invisible characters and those that change the direction of text.
fn is_hiding(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
    )
}

fn print_table(terminals: &[TerminalInfo]) {
    if terminals.is_empty() {
        println!("No terminals. Start one with `diptych-core run`.");
        return;
    }
    let rows: Vec<[String; 5]> = terminals
        .iter()
        .map(|t| {
            let main = t.program_status.iter().find(|r| r.id.is_none());
            let mut status = match (t.status, t.exit_code, main) {
                _ if t.waiting => "waiting to run again".to_owned(),
                (TerminalStatus::Running, _, Some(main)) => {
                    let mut short = main.clone();
                    short.msg = None;
                    describe_status(&short)
                }
                (TerminalStatus::Running, _, None) => "running".to_owned(),
                (TerminalStatus::Exited, Some(code), _) => format!("exited ({code})"),
                (TerminalStatus::Exited, None, _) => "exited".to_owned(),
            };
            if t.status == TerminalStatus::Running && t.attached > 0 {
                status.push_str(", attached");
            }
            [
                t.id.clone(),
                t.name.clone().unwrap_or_else(|| "-".to_owned()),
                status,
                format!("{}x{}", t.cols, t.rows),
                match (&t.resume, t.waiting) {
                    (Some(again), true) => command_text(&again.argv),
                    _ => t.argv.join(" "),
                },
            ]
        })
        .collect();
    let header = ["ID", "NAME", "STATUS", "SIZE", "COMMAND"];
    let mut widths = header.map(str::len);
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let line = |cells: [&str; 5]| {
        let mut out = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i == cells.len() - 1 {
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:<w$}  ", w = widths[i]));
            }
        }
        println!("{}", out.trim_end());
    };
    line(header);
    for row in &rows {
        line([&row[0], &row[1], &row[2], &row[3], &row[4]]);
    }
}

enum Outcome {
    Detached,
    Exited(Option<i32>),
    Lost,
}

/// Lines of a terminal's history brought into this terminal's scrollback on attach.
const ATTACH_HISTORY: u32 = 10_000;

/// Attaches this terminal to a diptych-core terminal until detach or exit.
async fn attach_session(
    paths: &Paths,
    mut client: Client,
    id: &str,
    remove_on_exit: bool,
) -> Result<i32> {
    let size = platform::terminal_size().unwrap_or((80, 24));
    let raw = RawTerminal::enable()?;
    let attached: Result<TerminalInfo> = client
        .call(
            "terminal.attach",
            AttachParams {
                id: id.to_owned(),
                cols: Some(size.0),
                rows: Some(size.1),
                history: Some(ATTACH_HISTORY),
            },
        )
        .await;
    let info = match attached {
        Ok(info) => info,
        Err(e) => {
            drop(raw);
            return Err(e);
        }
    };
    if info.waiting {
        drop(raw);
        let what = info
            .resume
            .map(|again| command_text(&again.argv))
            .unwrap_or_default();
        eprintln!(
            "Terminal {id} came back after a restart and waits to run {what} again.\n\
             `diptych-core resume {id}` runs it; `diptych-core resume {id} --shell` starts your shell instead."
        );
        return Ok(0);
    }
    let mut alt = AltScreen::default();
    let outcome = pump(client.into_stream(), size, &mut alt).await;
    let _ = platform::write_output(RESET_MODES);
    if alt.active {
        let _ = platform::write_output(b"\x1b[?1049l");
    }
    drop(raw);
    match outcome? {
        Outcome::Detached => {
            eprintln!("\n[detached from terminal {id}; `diptych-core attach {id}` to return]");
            Ok(0)
        }
        Outcome::Exited(exit_code) => {
            if remove_on_exit {
                if let Ok(mut client) = Client::connect(paths, false).await {
                    let _: Result<Empty> = client
                        .call("terminal.kill", IdParams { id: id.to_owned() })
                        .await;
                }
            } else {
                match exit_code {
                    Some(code) => eprintln!("\n[terminal {id} ended with exit code {code}]"),
                    None => eprintln!("\n[terminal {id} ended]"),
                }
            }
            Ok(exit_code.unwrap_or(0))
        }
        Outcome::Lost => bail!("lost the connection to the server"),
    }
}

async fn pump(
    conn: BufReader<BoxStream>,
    mut size: (u16, u16),
    alt: &mut AltScreen,
) -> Result<Outcome> {
    let (mut reader, mut writer) = tokio::io::split(conn);

    // Frames are read on their own task: a frame read is not safe to cancel.
    let (frames_tx, mut frames) = mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            let frame = frame::read(&mut reader).await;
            let end = !matches!(frame, Ok(Some(_)));
            if frames_tx.send(frame).await.is_err() || end {
                break;
            }
        }
    });

    // Key input blocks, so it is read on a thread.
    let (keys_tx, mut keys) = mpsc::channel::<Vec<u8>>(16);
    std::thread::spawn(move || {
        let mut input = InputReader::default();
        while let Ok(bytes) = input.read() {
            if bytes.is_empty() || keys_tx.blocking_send(bytes).is_err() {
                break;
            }
        }
    });

    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            frame = frames.recv() => match frame {
                Some(Ok(Some(frame))) => match frame.kind {
                    attach::DATA => {
                        alt.see(&frame.payload);
                        platform::write_output(&frame.payload)?;
                    }
                    attach::EXIT => {
                        let event: ExitEvent = serde_json::from_slice(&frame.payload)
                            .unwrap_or(ExitEvent { exit_code: None });
                        return Ok(Outcome::Exited(event.exit_code));
                    }
                    _ => {}
                },
                _ => return Ok(Outcome::Lost),
            },
            keys = keys.recv() => {
                let Some(bytes) = keys else {
                    frame::write(&mut writer, attach::DETACH, &[]).await?;
                    return Ok(Outcome::Detached);
                };
                match find_detach(&bytes) {
                    Some(at) => {
                        if at > 0 {
                            frame::write(&mut writer, attach::DATA, &bytes[..at]).await?;
                        }
                        frame::write(&mut writer, attach::DETACH, &[]).await?;
                        let _ = writer.flush().await;
                        return Ok(Outcome::Detached);
                    }
                    None => frame::write(&mut writer, attach::DATA, &bytes).await?,
                }
            },
            _ = tick.tick() => {
                if let Some(now) = platform::terminal_size()
                    && now != size
                {
                    size = now;
                    let mut payload = size.0.to_le_bytes().to_vec();
                    payload.extend_from_slice(&size.1.to_le_bytes());
                    frame::write(&mut writer, attach::RESIZE, &payload).await?;
                }
            }
        }
    }
}

/// Follows whether the program switched the terminal to its alternate screen.
#[derive(Default)]
struct AltScreen {
    active: bool,
    /// The end of the previous chunk, for a switch split across two chunks.
    tail: Vec<u8>,
}

impl AltScreen {
    const SWITCHES: [(&[u8], bool); 6] = [
        (b"\x1b[?1049h", true),
        (b"\x1b[?1049l", false),
        (b"\x1b[?1047h", true),
        (b"\x1b[?1047l", false),
        (b"\x1b[?47h", true),
        (b"\x1b[?47l", false),
    ];

    fn see(&mut self, data: &[u8]) {
        let mut buf = std::mem::take(&mut self.tail);
        buf.extend_from_slice(data);
        let last = Self::SWITCHES
            .iter()
            .filter_map(|(pattern, on)| {
                buf.windows(pattern.len())
                    .rposition(|w| w == *pattern)
                    .map(|at| (at, *on))
            })
            .max_by_key(|(at, _)| *at);
        if let Some((_, on)) = last {
            self.active = on;
        }
        let keep = buf.len().min(7);
        self.tail = buf[buf.len() - keep..].to_vec();
    }
}

/// Where ctrl+] appears in key input: as the plain control byte, as a Windows
/// console key record (win32-input-mode) or as a kitty keyboard sequence.
fn find_detach(bytes: &[u8]) -> Option<usize> {
    let mut found = bytes.iter().position(|&b| b == 0x1d);
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let start = i;
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j < bytes.len() {
                let params: Vec<&[u8]> = bytes[i + 2..j].split(|&b| b == b';').collect();
                let is_detach = match bytes[j] {
                    // Vk;Sc;Uc;Kd;Cs;Rc_ with Uc = 0x1d and the key pressed.
                    b'_' => params.len() >= 4 && params[2] == b"29" && params[3] == b"1",
                    b'u' => params.len() >= 2 && params[0] == b"93" && params[1] == b"5",
                    _ => false,
                };
                if is_detach {
                    found = Some(found.map_or(start, |f| f.min(start)));
                    break;
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    found
}

/// A small program for the end-to-end tests: prints its size and echoes lines.
fn test_program() -> Result<i32> {
    let size = || platform::terminal_size().unwrap_or((0, 0));
    let mut out = std::io::stdout();
    let (cols, rows) = size();
    writeln!(out, "ready {cols}x{rows} ğüşİ 🙂 日本")?;
    out.flush()?;
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let line = line.trim();
        if line == "size" {
            let (cols, rows) = size();
            writeln!(out, "size {cols}x{rows}")?;
        } else if let Some(report) = line.strip_prefix("status ") {
            write!(out, "\x1b]7501;{report}\x1b\\")?;
            writeln!(out, "reported")?;
        } else if let Some(name) = line.strip_prefix("env ") {
            let value = std::env::var(name).unwrap_or_default();
            writeln!(out, "env {name}={value}")?;
        } else if let Some(args) = line.strip_prefix("resume ") {
            // Asks to run these arguments, split at `|`, again in this folder.
            let argv: Vec<String> = args
                .split('|')
                .map(|a| resume::encode_base64(a.as_bytes()))
                .collect();
            let cwd = std::env::current_dir()?;
            let body = format!(
                "pid={}:time={}:argv={}:cwd={}",
                std::process::id(),
                now_secs(),
                argv.join(","),
                resume::encode_base64(cwd.to_string_lossy().as_bytes())
            );
            write_report(&mut out, &body)?;
            writeln!(out, "asked")?;
        } else if line == "resume-clear" {
            let body = format!("pid={}:time={}:clear=1", std::process::id(), now_secs());
            write_report(&mut out, &body)?;
            writeln!(out, "cleared")?;
        } else if let Some(other) = line.strip_prefix("token-is ") {
            // Tells about the token without showing it.
            let answer = match std::env::var(resume::TOKEN_ENV) {
                Err(_) => "none".to_owned(),
                Ok(token) if token == other => "same".to_owned(),
                Ok(token) => format!("other of {}", token.len()),
            };
            writeln!(out, "token {answer}")?;
        } else if let Some(code) = line.strip_prefix("exit ") {
            return Ok(code.trim().parse().unwrap_or(1));
        } else {
            writeln!(out, "echo: {line}")?;
        }
        out.flush()?;
    }
    Ok(0)
}

/// Writes a resume report signed with this terminal's token.
fn write_report(out: &mut impl Write, body: &str) -> Result<()> {
    let token = std::env::var(resume::TOKEN_ENV).unwrap_or_default();
    let mac = resume::mac_of(body.as_bytes(), &token);
    write!(out, "\x1b]7577;{body}:mac={mac}\x1b\\")?;
    Ok(())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{AltScreen, command_text, find_detach};

    #[test]
    fn alternate_screen_is_followed() {
        let mut alt = AltScreen::default();
        alt.see(b"text\x1b[?1049hfull screen");
        assert!(alt.active);
        alt.see(b"\x1b[?10");
        alt.see(b"49l back");
        assert!(!alt.active);
        alt.see(b"\x1b[?47h\x1b[?47l\x1b[?1049h");
        assert!(alt.active);
    }

    #[test]
    fn commands_are_shown_safely() {
        let argv = ["vim", "my file", "", "a\u{202e}b", "tab\there"].map(String::from);
        assert_eq!(
            command_text(&argv),
            "vim 'my file' '' a\\u{202e}b tab\\u{9}here"
        );
    }

    #[test]
    fn detach_key_is_found() {
        assert_eq!(find_detach(b"ab\x1dcd"), Some(2));
        assert_eq!(find_detach(b"abc"), None);
        // win32-input-mode key record for ctrl+], pressed.
        assert_eq!(find_detach(b"x\x1b[221;27;29;1;8;1_"), Some(1));
        // The same key released does not detach.
        assert_eq!(find_detach(b"\x1b[221;27;29;0;8;1_"), None);
        // kitty keyboard protocol.
        assert_eq!(find_detach(b"\x1b[93;5u"), Some(0));
        assert_eq!(find_detach(b"\x1b[A\x1b[93;5u"), Some(3));
    }
}
