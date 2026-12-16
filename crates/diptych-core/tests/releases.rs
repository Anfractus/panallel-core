//! Ready-made programs for other machines: downloaded from a release, checked
//! against its checksums, and kept. A stand-in `curl` serves the releases
//! from a folder.

use std::path::{Path, PathBuf};

use diptych_core::machines::{Arch, Os, System};
use diptych_core::paths::Paths;
use diptych_core::releases::{self, Source};
use sha2::{Digest, Sha256};

const LINUX: System = System {
    os: Os::Linux,
    arch: Arch::X86_64,
};
const ASSET: &str = "diptych-core-x86_64-unknown-linux-musl";

/// The start of a 64-bit x86_64 Linux program.
fn linux_program(fill: u8) -> Vec<u8> {
    let mut program = vec![fill; 256];
    program[..8].copy_from_slice(b"\x7fELF\x02\x01\x01\x00");
    program[18..20].copy_from_slice(&62u16.to_le_bytes());
    program
}

fn sum(content: &[u8]) -> String {
    Sha256::digest(content)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Puts a release in the folder the stand-in serves.
fn publish(root: &Path, version: &str, files: &[(&str, &[u8])], sums: &str) {
    let dir = root.join(format!("v{version}"));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, content) in files {
        std::fs::write(dir.join(name), content).unwrap();
    }
    std::fs::write(dir.join("SHA256SUMS"), sums).unwrap();
}

/// A `curl` that serves https://releases.test/<path> from `root`/<path>,
/// and answers 404 as curl does for a file that is not there.
fn stand_in_curl(dir: &Path, root: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = dir.join("curl");
        let script = r#"#!/bin/sh
out=; url=
while [ $# -gt 0 ]; do
  case "$1" in
    --output) out=$2; shift 2 ;;
    https://*) url=$1; shift ;;
    *) shift ;;
  esac
done
file="ROOT/${url#https://releases.test/}"
if [ ! -f "$file" ]; then
  echo "curl: (22) The requested URL returned error: 404" >&2
  exit 22
fi
cp "$file" "$out"
"#;
        std::fs::write(&file, script.replace("ROOT", &root.display().to_string())).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        file
    }
    #[cfg(windows)]
    {
        let file = dir.join("curl.cmd");
        let script = r#"@echo off
setlocal enabledelayedexpansion
set "out="
set "url="
:loop
if "%~1"=="" goto done
if "%~1"=="--output" goto output
set "arg=%~1"
if "!arg:~0,8!"=="https://" set "url=%~1"
shift
goto loop
:output
set "out=%~2"
shift
shift
goto loop
:done
set "rel=!url:https://releases.test/=!"
set "rel=!rel:/=\!"
if not exist "ROOT\!rel!" goto missing
copy /y "ROOT\!rel!" "!out!" >nul
exit /b 0
:missing
echo curl: (22) The requested URL returned error: 404 1>&2
exit /b 22
"#;
        std::fs::write(&file, script.replace("ROOT", &root.display().to_string())).unwrap();
        file
    }
}

fn leftovers(paths: &Paths, version: &str) -> Vec<String> {
    std::fs::read_dir(paths.home.join("releases").join(version))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn ready_made_programs_are_checked_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("releases");
    std::fs::create_dir_all(&root).unwrap();
    let paths = Paths::with_home(dir.path().join("home")).unwrap();
    let source = Source {
        curl: stand_in_curl(dir.path(), &root),
        base: "https://releases.test".into(),
    };
    let fetch = |version: &str| releases::program(&paths, &source, version, LINUX);
    let error = |version: &str| format!("{:#}", fetch(version).unwrap_err());

    // No release of this version: the way out is --program.
    let e = error("9.9.1");
    assert!(e.contains("no ready-made diptych-core 9.9.1"), "{e}");
    assert!(e.contains("--program FILE"), "{e}");

    // A release: the program is downloaded, checked and kept.
    let good = linux_program(1);
    let other = linux_program(2);
    publish(
        &root,
        "9.9.2",
        &[
            (ASSET, &good),
            ("diptych-core-aarch64-apple-darwin", &other),
        ],
        &format!(
            "{}  diptych-core-aarch64-apple-darwin\n{}  {ASSET}\n",
            sum(&other),
            sum(&good)
        ),
    );
    let file = fetch("9.9.2").unwrap();
    assert_eq!(file, releases::kept(&paths, "9.9.2", LINUX));
    assert_eq!(std::fs::read(&file).unwrap(), good);
    assert!(leftovers(&paths, "9.9.2").is_empty());

    // Kept: it is not downloaded again.
    std::fs::remove_dir_all(root.join("v9.9.2")).unwrap();
    assert_eq!(std::fs::read(fetch("9.9.2").unwrap()).unwrap(), good);

    // A program that does not match its checksum is not kept.
    publish(
        &root,
        "9.9.3",
        &[(ASSET, &good)],
        &format!("{}  {ASSET}\n", sum(&other)),
    );
    let e = error("9.9.3");
    assert!(e.contains("does not match the release's checksum"), "{e}");
    assert!(!releases::kept(&paths, "9.9.3", LINUX).exists());
    assert!(leftovers(&paths, "9.9.3").is_empty());

    // A release without a program for this system.
    publish(
        &root,
        "9.9.4",
        &[("diptych-core-aarch64-apple-darwin", &other)],
        &format!("{}  diptych-core-aarch64-apple-darwin\n", sum(&other)),
    );
    let e = error("9.9.4");
    assert!(e.contains("release has no program for Linux x86_64"), "{e}");

    // A file for another system, even with the right checksum.
    let not_linux = b"\xcf\xfa\xed\xfe this is not a Linux program".to_vec();
    publish(
        &root,
        "9.9.5",
        &[(ASSET, &not_linux)],
        &format!("{}  {ASSET}\n", sum(&not_linux)),
    );
    let e = error("9.9.5");
    assert!(e.contains("is not a program for Linux x86_64"), "{e}");

    // A new version replaces the ones kept before.
    publish(
        &root,
        "9.10.0",
        &[(ASSET, &other)],
        &format!("{}  {ASSET}\n", sum(&other)),
    );
    assert_eq!(std::fs::read(fetch("9.10.0").unwrap()).unwrap(), other);
    assert!(!releases::kept(&paths, "9.9.2", LINUX).exists());

    // Versions become folder names, so only version characters pass.
    for bad in ["", "../x", "1.0/2", "1 0"] {
        assert!(fetch(bad).is_err(), "{bad:?}");
    }
}
