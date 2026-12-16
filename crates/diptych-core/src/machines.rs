//! Your other machines, reached over SSH.
//!
//! diptych-core runs on every machine and keeps that machine's terminals
//! there, so they keep running while this computer is off. This machine only
//! remembers how to reach the others (`machines.json` in the state folder),
//! installs diptych-core on them, and passes commands to it through the
//! system's `ssh` program. The user's SSH configuration, keys, agent and known
//! hosts apply as they are; host keys are always checked.
//!
//! Commands reach the other machine's shell, whatever shell it is, as a
//! program path and hex-encoded arguments: nothing typed by the user or sent
//! by a program becomes shell source there.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths::{HOME_ENV, Paths};

/// The `ssh` program to use, instead of the first one on `PATH`.
pub const SSH_ENV: &str = "DIPTYCH_CORE_SSH";
/// An SSH configuration file to use instead of the user's own.
pub const SSH_CONFIG_ENV: &str = "DIPTYCH_CORE_SSH_CONFIG";

const FILE: &str = "machines.json";
const VERSION: u32 = 1;
/// Where diptych-core lives on another machine, from its user's home folder.
const DEFAULT_FOLDER: &str = ".local/share/diptych-core";
/// A name that will stand for this machine.
const RESERVED: &[&str] = &["local"];

/// Another machine, as this one knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub name: String,
    /// What `ssh` connects to: `user@host`, `host`, or a host from the SSH configuration.
    pub destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// diptych-core's folder on the machine, for its programs and state. By
    /// default programs go in `~/.local/share/diptych-core` and the state in
    /// the usual place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub system: System,
    /// The installed program, from the home folder unless absolute.
    pub program: String,
    pub version: String,
}

/// An operating system and processor that diptych-core runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct System {
    pub os: Os,
    pub arch: Arch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Linux,
    Macos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Arch {
    #[serde(rename = "x86_64")]
    X86_64,
    Aarch64,
}

impl System {
    /// Reads `uname -sm`, such as `Linux x86_64` or `Darwin arm64`.
    pub fn from_uname(text: &str) -> Option<Self> {
        let mut words = text.split_whitespace();
        let os = match words.next()? {
            "Linux" => Os::Linux,
            "Darwin" => Os::Macos,
            _ => return None,
        };
        let arch = match words.next()? {
            "x86_64" | "amd64" => Arch::X86_64,
            "aarch64" | "arm64" => Arch::Aarch64,
            _ => return None,
        };
        words.next().is_none().then_some(Self { os, arch })
    }

    /// The system this program was built for, when other machines can run it too.
    pub fn this() -> Option<Self> {
        let os = match std::env::consts::OS {
            "linux" => Os::Linux,
            "macos" => Os::Macos,
            _ => return None,
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => Arch::X86_64,
            "aarch64" => Arch::Aarch64,
            _ => return None,
        };
        Some(Self { os, arch })
    }

    /// Whether `program`, the start of a program file, is built for this system.
    pub fn runs(&self, program: &[u8]) -> bool {
        match self.os {
            Os::Linux => elf_machine(program) == Some(self.elf_machine()),
            Os::Macos => macho_cpus(program).contains(&self.macho_cpu()),
        }
    }

    fn elf_machine(&self) -> u16 {
        match self.arch {
            Arch::X86_64 => 0x3e,
            Arch::Aarch64 => 0xb7,
        }
    }

    fn macho_cpu(&self) -> u32 {
        match self.arch {
            Arch::X86_64 => 0x0100_0007,
            Arch::Aarch64 => 0x0100_000c,
        }
    }
}

impl fmt::Display for System {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let os = match self.os {
            Os::Linux => "Linux",
            Os::Macos => "macOS",
        };
        let arch = match (self.os, self.arch) {
            (_, Arch::X86_64) => "x86_64",
            (Os::Macos, Arch::Aarch64) => "arm64",
            (Os::Linux, Arch::Aarch64) => "aarch64",
        };
        write!(f, "{os} {arch}")
    }
}

/// The processor of a 64-bit little-endian ELF program.
fn elf_machine(program: &[u8]) -> Option<u16> {
    if program.len() < 20 || &program[..4] != b"\x7fELF" || program[4] != 2 || program[5] != 1 {
        return None;
    }
    Some(u16::from_le_bytes([program[18], program[19]]))
}

/// The processors of a 64-bit Mach-O program, or of each part of a universal one.
fn macho_cpus(program: &[u8]) -> Vec<u32> {
    let le = |at: usize| {
        program
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let be = |at: usize| {
        program
            .get(at..at + 4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
    };
    match le(0) {
        Some(0xfeed_facf) => le(4).into_iter().collect(),
        Some(0xbeba_feca) => {
            let count = be(4).unwrap_or(0).min(16) as usize;
            (0..count).filter_map(|i| be(8 + 20 * i)).collect()
        }
        _ => Vec::new(),
    }
}

impl Machine {
    /// diptych-core's folder on the machine, from its home folder unless absolute.
    fn folder(&self) -> &str {
        self.folder.as_deref().unwrap_or(DEFAULT_FOLDER)
    }

    /// Where a program with this content is installed.
    pub fn program_for(&self, content: &[u8]) -> String {
        format!(
            "{}/programs/{}/diptych-core",
            self.folder(),
            short_hash(content)
        )
    }

    /// What runs the installed program with these arguments, for the machine's shell.
    pub fn command(&self, args: &[String]) -> String {
        let encoded = hex(&serde_json::to_vec(args).unwrap_or_default());
        format!("{}{} __remote {encoded}", self.env_prefix(), self.program)
    }

    fn env_prefix(&self) -> String {
        match &self.folder {
            Some(folder) => format!("env {HOME_ENV}={folder}/state "),
            None => String::new(),
        }
    }
}

/// What prints the version of the program at `program`, without any shell syntax.
pub fn version_command(program: &str) -> String {
    format!("{program} --version")
}

/// What installs the program sent on standard input at `program`.
pub fn install_command(program: &str) -> String {
    let dir = program.rsplit_once('/').map_or(".", |(dir, _)| dir);
    let partial = format!("{program}.partial");
    format!(
        "sh -c 'umask 077 && mkdir -p {dir} && cat > {partial} && chmod 700 {partial} && mv -f {partial} {program}'"
    )
}

/// What tells whether the machine ends a user's programs when they log out.
pub const LINGER_COMMAND: &str = "sh -c 'loginctl show-user \"$(id -un)\" --property=Linger --value 2>/dev/null; busctl get-property org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager KillUserProcesses 2>/dev/null'";

/// Reads the answer to [`LINGER_COMMAND`]: whether programs end at logout.
pub fn ends_programs_at_logout(answer: &str) -> bool {
    let lines: Vec<&str> = answer.lines().map(str::trim).collect();
    lines.contains(&"no") && lines.contains(&"b true")
}

/// The version in `diptych-core --version` output.
pub fn read_version(output: &str) -> Option<String> {
    let version = output.trim().strip_prefix("diptych-core ")?;
    (!version.is_empty()
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c)))
    .then(|| version.to_owned())
}

/// The arguments sent by [`Machine::command`].
pub fn decode_args(encoded: &str) -> Result<Vec<String>> {
    let bytes = unhex(encoded).context("the arguments are not hex")?;
    serde_json::from_slice(&bytes).context("the arguments are not a list of strings")
}

fn short_hash(content: &[u8]) -> String {
    hex(&Sha256::digest(content)[..6])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Checks a machine's name: lowercase letters, digits and dashes.
pub fn check_name(name: &str) -> Result<()> {
    let valid = (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid {
        bail!("{name:?} cannot name a machine; use up to 32 lowercase letters, digits and dashes");
    }
    if RESERVED.contains(&name) {
        bail!("{name:?} stands for this machine; choose another name");
    }
    Ok(())
}

/// Checks what `ssh` connects to: a host, `user@host`, or a host from the SSH configuration.
pub fn check_destination(destination: &str) -> Result<()> {
    let valid = (1..=255).contains(&destination.len())
        && !destination.starts_with('-')
        && destination
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-@:%[]+".contains(c));
    if !valid {
        bail!(
            "{destination:?} is not something SSH can connect to; use host, user@host or a host from your SSH configuration"
        );
    }
    Ok(())
}

/// Checks a folder on the other machine: absolute, plain characters, no `..`.
pub fn check_folder(folder: &str) -> Result<()> {
    let valid = folder.len() <= 200
        && folder.starts_with('/')
        && folder
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
        && !folder.split('/').any(|part| part == "..");
    if !valid {
        bail!(
            "{folder:?} cannot be used; give an absolute folder with plain letters, digits and ._-/"
        );
    }
    Ok(())
}

/// A name for a machine from what SSH connects to, such as `vps` for `me@vps.example.com`.
pub fn name_from(destination: &str) -> Option<String> {
    let host = destination.rsplit('@').next()?;
    let first = host.split(['.', ':']).next()?.to_ascii_lowercase();
    let name: String = first
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let name = name.trim_matches('-');
    let name: String = name.chars().take(32).collect();
    check_name(&name).ok().map(|()| name)
}

#[derive(Serialize, Deserialize)]
struct MachinesFile {
    version: u32,
    machines: Vec<Machine>,
}

fn path(paths: &Paths) -> PathBuf {
    paths.home.join(FILE)
}

/// The machines this one knows. A missing file means none; an unreadable one
/// is an error, so that it is never overwritten.
pub fn load(paths: &Paths) -> Result<Vec<Machine>> {
    let file = path(paths);
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", file.display())),
    };
    let machines = match serde_json::from_slice::<MachinesFile>(&bytes) {
        Ok(saved) if saved.version == VERSION => saved.machines,
        Ok(_) => bail!(
            "{} was written by another version of diptych-core",
            file.display()
        ),
        Err(_) => bail!("{} cannot be read; fix or remove it", file.display()),
    };
    // What reaches another machine's shell must stay plain, even from an edited file.
    for m in &machines {
        check_name(&m.name)
            .and_then(|()| check_destination(&m.destination))
            .and_then(|()| m.folder.as_deref().map_or(Ok(()), check_folder))
            .and_then(|()| check_program(&m.program))
            .with_context(|| format!("{} has a machine that cannot be used", file.display()))?;
    }
    Ok(machines)
}

/// Checks an installed program's path: plain characters, no `..`.
fn check_program(program: &str) -> Result<()> {
    let valid = !program.is_empty()
        && program.len() <= 300
        && program
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
        && !program.starts_with('-')
        && !program.split('/').any(|part| part == "..");
    if !valid {
        bail!("{program:?} cannot be run");
    }
    Ok(())
}

/// Replaces the list of machines, all at once.
pub fn save(paths: &Paths, machines: &[Machine]) -> Result<()> {
    paths.ensure()?;
    let file = path(paths);
    let json = serde_json::to_vec_pretty(&MachinesFile {
        version: VERSION,
        machines: machines.to_vec(),
    })?;
    let temp = paths.home.join(format!("{FILE}.new"));
    let mut options = std::fs::File::options();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options
        .open(&temp)
        .with_context(|| format!("cannot write {}", temp.display()))?;
    out.write_all(&json)?;
    out.sync_all()?;
    drop(out);
    std::fs::rename(&temp, &file).with_context(|| format!("cannot replace {}", file.display()))
}

/// The machine with this name.
pub fn find(paths: &Paths, name: &str) -> Result<Machine> {
    load(paths)?
        .into_iter()
        .find(|m| m.name == name)
        .with_context(|| {
            format!("no machine is named {name}; `diptych-core machine ls` lists them")
        })
}

/// How `ssh` runs a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    /// For apps and background work: SSH never asks anything.
    Background,
    /// A command run from a terminal; SSH may ask for a passphrase.
    Command,
    /// A command that takes over the user's terminal, such as `attach`.
    Terminal,
    /// The first connection, which may ask to trust the host's key.
    FirstContact,
}

/// The `ssh` command that runs `remote` on the machine.
pub fn ssh(
    destination: &str,
    port: Option<u16>,
    session: Session,
    remote: &str,
) -> Result<Command> {
    check_destination(destination)?;
    let mut cmd = Command::new(ssh_program()?);
    if let Some(config) = std::env::var_os(SSH_CONFIG_ENV).filter(|c| !c.is_empty()) {
        cmd.arg("-F").arg(config);
    }
    if let Some(port) = port {
        cmd.arg("-p").arg(port.to_string());
    }
    // Bytes pass unchanged: no escape character, and dead connections are noticed.
    cmd.args(["-e", "none", "-o", "ConnectTimeout=15"]);
    cmd.args([
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=4",
    ]);
    match session {
        Session::Background => {
            cmd.args(["-T", "-o", "BatchMode=yes", "-o", "LogLevel=ERROR"]);
        }
        Session::Command => {
            cmd.args(["-T", "-o", "LogLevel=ERROR"]);
        }
        Session::Terminal => {
            cmd.args(["-t", "-o", "LogLevel=ERROR"]);
        }
        Session::FirstContact => {
            cmd.arg("-T");
        }
    }
    cmd.arg("--").arg(destination).arg(remote);
    Ok(cmd)
}

/// The `ssh` program: from `DIPTYCH_CORE_SSH`, or the first on `PATH`.
/// Only absolute `PATH` entries are searched, so a copy in the current folder never runs.
pub fn ssh_program() -> Result<PathBuf> {
    find_program(SSH_ENV, "ssh", "install OpenSSH")
}

/// A system program: from the environment variable `env`, or the first `name`
/// on `PATH`. Only absolute `PATH` entries are searched, so a copy in the
/// current folder never runs.
pub fn find_program(env: &str, name: &str, install: &str) -> Result<PathBuf> {
    if let Some(program) = std::env::var_os(env).filter(|p| !p.is_empty()) {
        let program = PathBuf::from(program);
        if !program.is_absolute() || !program.is_file() {
            bail!("{env} must name the {name} program by its full path");
        }
        return Ok(program);
    }
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    };
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&file))
        .find(|file| file.is_file())
        .with_context(|| {
            format!("cannot find {name}; {install}, or set {env} to the {name} program")
        })
}

/// Reads a program file to install, and checks it is built for `system`.
pub fn read_program(file: &Path, system: System) -> Result<Vec<u8>> {
    let content = std::fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
    if !system.runs(&content) {
        bail!("{} is not a program for {system}", file.display());
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(folder: Option<&str>) -> Machine {
        Machine {
            name: "vps".into(),
            destination: "me@vps.example.com".into(),
            port: None,
            folder: folder.map(str::to_owned),
            system: System {
                os: Os::Linux,
                arch: Arch::X86_64,
            },
            program: ".local/share/diptych-core/programs/0123456789ab/diptych-core".into(),
            version: "0.1.0".into(),
        }
    }

    /// What may reach the other machine's shell, outside the fixed words.
    fn plain(text: &str) -> bool {
        text.chars()
            .all(|c| c.is_ascii_alphanumeric() || " ._/-=".contains(c))
    }

    #[test]
    fn systems_are_read_from_uname_and_program_files() {
        let linux = System::from_uname("Linux x86_64\n").unwrap();
        assert_eq!(linux.to_string(), "Linux x86_64");
        let mac = System::from_uname("Darwin arm64").unwrap();
        assert_eq!(mac.to_string(), "macOS arm64");
        assert_eq!(
            System::from_uname("Linux aarch64").unwrap().arch,
            Arch::Aarch64
        );
        for other in [
            "FreeBSD amd64",
            "Linux riscv64",
            "Linux",
            "",
            "Linux x86_64 extra",
        ] {
            assert_eq!(System::from_uname(other), None, "{other}");
        }

        let mut elf = vec![0u8; 64];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[18] = 0x3e;
        assert!(linux.runs(&elf));
        assert!(!System::from_uname("Linux aarch64").unwrap().runs(&elf));
        assert!(!mac.runs(&elf));

        let mut macho = vec![0u8; 64];
        macho[..4].copy_from_slice(&0xfeed_facf_u32.to_le_bytes());
        macho[4..8].copy_from_slice(&0x0100_000c_u32.to_le_bytes());
        assert!(mac.runs(&macho));
        assert!(!linux.runs(&macho));
        // A universal program with an Intel and an Apple part.
        let mut fat = vec![0u8; 64];
        fat[..4].copy_from_slice(&0xcafe_babe_u32.to_be_bytes());
        fat[4..8].copy_from_slice(&2u32.to_be_bytes());
        fat[8..12].copy_from_slice(&0x0100_0007_u32.to_be_bytes());
        fat[28..32].copy_from_slice(&0x0100_000c_u32.to_be_bytes());
        assert!(mac.runs(&fat));
        assert!(!mac.runs(b"MZ windows program"));
    }

    #[test]
    fn commands_reach_the_shell_as_plain_words() {
        let args: Vec<String> = ["run", "--", "echo", "it's $(rm -rf ~) `x` \"y\" \\z", "a b"]
            .map(str::to_owned)
            .into();
        for m in [machine(None), machine(Some("/srv/diptych"))] {
            let command = m.command(&args);
            assert!(plain(&command), "{command}");
            let encoded = command.rsplit(' ').next().unwrap();
            assert_eq!(decode_args(encoded).unwrap(), args);
        }
        assert!(
            machine(Some("/srv/diptych"))
                .command(&args)
                .starts_with("env DIPTYCH_CORE_HOME=/srv/diptych/state ")
        );
        let program = machine(None).program_for(b"content");
        assert!(program.starts_with(".local/share/diptych-core/programs/"));
        assert!(plain(&version_command(&program)));
        let install = install_command(&program);
        assert!(install.starts_with("sh -c '") && install.ends_with('\''));
        assert!(plain(
            &install["sh -c '".len()..install.len() - 1].replace(['&', '>'], "")
        ));
        assert!(decode_args("zz").is_err() && decode_args("abc").is_err());
    }

    #[test]
    fn names_destinations_and_folders_are_checked() {
        for good in ["vps", "build-2", "a"] {
            check_name(good).unwrap();
        }
        for bad in ["", "Vps", "-x", "a b", "local", "x".repeat(33).as_str()] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        for good in [
            "vps",
            "me@vps.example.com",
            "me@[::1]",
            "build_box",
            "me@10.0.0.2",
        ] {
            check_destination(good).unwrap();
        }
        for bad in [
            "",
            "-oProxyCommand=x",
            "a b",
            "me@host;rm",
            "host\n",
            "a/b",
            "$(x)",
        ] {
            assert!(check_destination(bad).is_err(), "{bad:?}");
        }
        check_folder("/srv/diptych-core").unwrap();
        for bad in ["relative", "/a/../b", "/a b", "/a'b", "/$HOME"] {
            assert!(check_folder(bad).is_err(), "{bad}");
        }
        assert_eq!(name_from("me@VPS.example.com").as_deref(), Some("vps"));
        assert_eq!(name_from("build_box").as_deref(), Some("build-box"));
        assert_eq!(name_from("me@[::1]"), None);
        assert_eq!(name_from("local"), None);
    }

    #[test]
    fn versions_and_logout_settings_are_read() {
        assert_eq!(
            read_version("diptych-core 0.1.0\n").as_deref(),
            Some("0.1.0")
        );
        assert_eq!(read_version("bash: not found"), None);
        assert_eq!(read_version("diptych-core 1.0; rm"), None);
        assert!(ends_programs_at_logout("no\nb true\n"));
        assert!(!ends_programs_at_logout("yes\nb true\n"));
        assert!(!ends_programs_at_logout("no\nb false\n"));
        assert!(!ends_programs_at_logout(""));
    }

    #[test]
    fn machines_are_saved_and_a_damaged_file_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path()).unwrap();
        assert!(load(&paths).unwrap().is_empty());
        save(&paths, &[machine(None)]).unwrap();
        assert_eq!(load(&paths).unwrap(), vec![machine(None)]);
        assert_eq!(
            find(&paths, "vps").unwrap().destination,
            "me@vps.example.com"
        );
        assert!(find(&paths, "other").is_err());
        let mut odd = machine(None);
        odd.program = "x; rm -rf ~".into();
        save(&paths, &[odd]).unwrap();
        assert!(load(&paths).is_err());
        std::fs::write(paths.home.join(FILE), b"{oops").unwrap();
        assert!(load(&paths).is_err());
        assert_eq!(std::fs::read(paths.home.join(FILE)).unwrap(), b"{oops");
    }
}
