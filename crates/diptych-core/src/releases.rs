//! Ready-made diptych-core programs, from the project's releases.
//!
//! A machine that runs another system than this one gets the release's
//! program for its system. It is downloaded here with the system's `curl`
//! program, over HTTPS only, checked against the release's `SHA256SUMS`, and
//! kept in the state folder, so each version is downloaded once per system.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::machines::{self, Arch, Os, System};
use crate::paths::Paths;

/// The `curl` program to use, instead of the first one on `PATH`.
pub const CURL_ENV: &str = "DIPTYCH_CORE_CURL";
/// Where releases are downloaded from, instead of the project's own.
pub const RELEASES_ENV: &str = "DIPTYCH_CORE_RELEASES";

const RELEASES: &str = "https://github.com/Anfractus/diptych-core/releases/download";
const SUMS: &str = "SHA256SUMS";
const FOLDER: &str = "releases";

/// The release file with diptych-core for `system`.
pub fn asset(system: System) -> &'static str {
    match (system.os, system.arch) {
        (Os::Linux, Arch::X86_64) => "diptych-core-x86_64-unknown-linux-musl",
        (Os::Linux, Arch::Aarch64) => "diptych-core-aarch64-unknown-linux-musl",
        (Os::Macos, Arch::X86_64) => "diptych-core-x86_64-apple-darwin",
        (Os::Macos, Arch::Aarch64) => "diptych-core-aarch64-apple-darwin",
    }
}

/// Where releases come from, and the program that downloads them.
pub struct Source {
    pub curl: PathBuf,
    /// The address that release folders such as `v0.1.0` are under.
    pub base: String,
}

impl Source {
    /// The project's releases, or `DIPTYCH_CORE_RELEASES`, through `curl`.
    pub fn resolve() -> Result<Self> {
        let base = std::env::var(RELEASES_ENV)
            .ok()
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| RELEASES.to_owned());
        Ok(Self {
            base: check_base(&base)?,
            curl: machines::find_program(CURL_ENV, "curl", "install it")?,
        })
    }
}

fn check_base(base: &str) -> Result<String> {
    let base = base.trim_end_matches('/');
    let valid = base.strip_prefix("https://").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-._~/:%".contains(c))
    });
    if !valid {
        bail!("{RELEASES_ENV} must be an https:// address");
    }
    Ok(base.to_owned())
}

/// Where diptych-core `version` for `system` is kept once downloaded.
pub fn kept(paths: &Paths, version: &str, system: System) -> PathBuf {
    paths.home.join(FOLDER).join(version).join(asset(system))
}

/// diptych-core `version` for `system`: kept from before, or downloaded and checked.
pub fn program(paths: &Paths, source: &Source, version: &str, system: System) -> Result<PathBuf> {
    if version.is_empty()
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".+-".contains(c))
    {
        bail!("{version:?} is not a version");
    }
    let file = kept(paths, version, system);
    if file.is_file() {
        return Ok(file);
    }
    let dir = file.parent().context("no release folder")?;
    // A folder for this download alone, so two at once never meet.
    let work = dir.join(format!(".download-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).with_context(|| format!("cannot create {}", work.display()))?;
    let result = download_checked(source, version, system, &work, &file);
    let _ = std::fs::remove_dir_all(&work);
    result?;
    // Older versions are not needed any more.
    if let Ok(entries) = std::fs::read_dir(paths.home.join(FOLDER)) {
        for entry in entries.flatten() {
            if entry.file_name() != version {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(file)
}

fn download_checked(
    source: &Source,
    version: &str,
    system: System,
    work: &Path,
    to: &Path,
) -> Result<()> {
    let name = asset(system);
    let release = format!("{}/v{version}", source.base);
    let sums = work.join(SUMS);
    match download(source, &format!("{release}/{SUMS}"), &sums)? {
        Fetched::Done => {}
        Fetched::Missing => bail!(
            "there is no ready-made diptych-core {version}; give diptych-core {version} built for {system} with --program FILE"
        ),
    }
    let sums = std::fs::read_to_string(&sums).context("cannot read the release's checksums")?;
    let expected = expected_sum(&sums, name).with_context(|| {
        format!("the diptych-core {version} release has no program for {system}")
    })?;
    let part = work.join(name);
    match download(source, &format!("{release}/{name}"), &part)? {
        Fetched::Done => {}
        Fetched::Missing => {
            bail!("the diptych-core {version} release has no program for {system}")
        }
    }
    let content = std::fs::read(&part).context("cannot read the download")?;
    if Sha256::digest(&content).as_slice() != expected {
        bail!("the downloaded diptych-core for {system} does not match the release's checksum");
    }
    if !system.runs(&content) {
        bail!("the downloaded diptych-core is not a program for {system}");
    }
    if let Err(e) = std::fs::rename(&part, to) {
        // Another download may have put the same program there first.
        if !to.is_file() {
            return Err(e).with_context(|| format!("cannot keep {}", to.display()));
        }
    }
    Ok(())
}

enum Fetched {
    Done,
    /// The server answered that there is no such file.
    Missing,
}

fn download(source: &Source, url: &str, to: &Path) -> Result<Fetched> {
    let out = Command::new(&source.curl)
        .args([
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--retry",
            "2",
            "--connect-timeout",
            "15",
            "--max-time",
            "600",
            "--output",
        ])
        .arg(to)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("cannot run curl")?;
    if out.status.success() && to.is_file() {
        return Ok(Fetched::Done);
    }
    let why = String::from_utf8_lossy(&out.stderr);
    let why = why.lines().last().unwrap_or("").trim();
    // 22: the server answered with an error; 404 means there is no such file.
    if out.status.code() == Some(22) && why.ends_with(" 404") {
        return Ok(Fetched::Missing);
    }
    bail!("cannot download {url}: {why}")
}

/// The checksum for `name` in a `sha256sum` listing.
fn expected_sum(listing: &str, name: &str) -> Option<[u8; 32]> {
    listing.lines().find_map(|line| {
        let (hash, file) = line.trim_end().split_once(char::is_whitespace)?;
        let file = file.trim_start();
        let file = file.strip_prefix('*').unwrap_or(file);
        if file != name || hash.len() != 64 {
            return None;
        }
        let mut sum = [0u8; 32];
        for (byte, pair) in sum.iter_mut().zip(hash.as_bytes().chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(sum)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_system_has_its_own_file() {
        let systems = [
            (Os::Linux, Arch::X86_64),
            (Os::Linux, Arch::Aarch64),
            (Os::Macos, Arch::X86_64),
            (Os::Macos, Arch::Aarch64),
        ];
        let names: std::collections::BTreeSet<_> = systems
            .iter()
            .map(|&(os, arch)| asset(System { os, arch }))
            .collect();
        assert_eq!(names.len(), 4);
        assert!(names.contains("diptych-core-x86_64-unknown-linux-musl"));
    }

    #[test]
    fn checksums_are_read_from_the_listing() {
        let a = "ab".repeat(32);
        let b = "0F".repeat(32);
        let listing = format!(
            "{a}  diptych-core-x86_64-unknown-linux-musl.sig\n{a}  diptych-core-x86_64-unknown-linux-musl\r\n{b} *diptych-core-aarch64-apple-darwin\n"
        );
        assert_eq!(
            expected_sum(&listing, "diptych-core-x86_64-unknown-linux-musl"),
            Some([0xab; 32])
        );
        assert_eq!(
            expected_sum(&listing, "diptych-core-aarch64-apple-darwin"),
            Some([0x0f; 32])
        );
        assert_eq!(
            expected_sum(&listing, "diptych-core-x86_64-apple-darwin"),
            None
        );
        assert_eq!(expected_sum("abc  diptych-core-x", "diptych-core-x"), None);
        let bad = format!("{}  x", "zz".repeat(32));
        assert_eq!(expected_sum(&bad, "x"), None);
    }

    #[test]
    fn releases_come_over_https_only() {
        assert_eq!(
            check_base("https://example.com/releases/").unwrap(),
            "https://example.com/releases"
        );
        for base in [
            "http://example.com",
            "https://",
            "file:///tmp",
            "https://a b",
            "-https://x",
        ] {
            assert!(check_base(base).is_err(), "{base}");
        }
    }
}
