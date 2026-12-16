//! Files and folders for clients: read, write in one step, list and describe.
//!
//! Paths are absolute, or relative to the home folder of the account the
//! server runs as, so a client can name files on another machine without
//! knowing where its home is. Contents are never written to logs.

use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::protocol::error as code;
use crate::protocol::{
    Encoding, FileEntry, FileInfo, FileKind, FileReadParams, FileReadResult, FileWriteParams,
    FolderList, RpcError,
};

/// The most a single read returns.
pub const MAX_READ: u64 = 4 << 20;
/// The most entries a folder list holds.
pub const MAX_ENTRIES: usize = 20_000;

/// The path a client means: absolute, or relative to `home`.
pub fn resolve(path: &str, home: Option<&Path>) -> Result<PathBuf, RpcError> {
    if path.is_empty() || path.contains('\0') {
        return Err(invalid(format!("{path:?} is not a path")));
    }
    let p = Path::new(path);
    // Without `.` parts, so paths sent back can be compared as text.
    if p.is_absolute() {
        return Ok(p.components().collect());
    }
    // On Windows, `\x` and `C:x` are neither absolute nor relative to a folder we know.
    if p.has_root() || matches!(p.components().next(), Some(Component::Prefix(_))) {
        return Err(invalid(format!(
            "{path:?} is neither absolute nor relative to the home folder"
        )));
    }
    let home = home.ok_or_else(|| {
        RpcError::new(
            code::FILE_FAILED,
            "the home folder is unknown, so give an absolute path",
        )
    })?;
    Ok(home.join(p).components().collect())
}

/// Reads part or all of a file.
pub fn read(path: &Path, params: &FileReadParams) -> Result<FileReadResult, RpcError> {
    let mut file = File::open(path).map_err(|e| failed(path, "read", e))?;
    let meta = file.metadata().map_err(|e| failed(path, "read", e))?;
    if meta.is_dir() {
        return Err(RpcError::new(
            code::FILE_FAILED,
            format!("{} is a folder", path.display()),
        ));
    }
    let encoding = params.encoding.unwrap_or_default();
    let offset = params.offset.unwrap_or(0);
    // A UTF-8 character takes up to four bytes; fewer could never move on.
    let length = params.length.unwrap_or(MAX_READ).clamp(4, MAX_READ);
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| failed(path, "read", e))?;
    let mut bytes = Vec::new();
    file.take(length)
        .read_to_end(&mut bytes)
        .map_err(|e| failed(path, "read", e))?;
    let size = meta.len();
    let mut read = bytes.len() as u64;
    let content = match encoding {
        Encoding::Base64 => STANDARD.encode(&bytes),
        Encoding::Utf8 => {
            let at_end = offset + bytes.len() as u64 >= size;
            match std::str::from_utf8(&bytes) {
                Ok(_) => {}
                // A character cut by the end of this read: leave it for the next.
                Err(e) if e.error_len().is_none() && !at_end && e.valid_up_to() > 0 => {
                    bytes.truncate(e.valid_up_to());
                    read = bytes.len() as u64;
                }
                Err(_) => {
                    return Err(RpcError::new(
                        code::NOT_TEXT,
                        format!("{} is not UTF-8 text; read it as base64", path.display()),
                    ));
                }
            }
            String::from_utf8(bytes).unwrap_or_default()
        }
    };
    Ok(FileReadResult {
        content,
        read,
        size,
        modified: modified(&meta),
    })
}

/// Replaces a file's content in one step: the new content is written beside
/// it and moved over it, so readers see the old file or the new one, never
/// half of either.
pub fn write(path: &Path, params: &FileWriteParams) -> Result<FileInfo, RpcError> {
    let bytes = match params.encoding.unwrap_or_default() {
        Encoding::Utf8 => params.content.as_bytes().to_vec(),
        Encoding::Base64 => STANDARD
            .decode(&params.content)
            .map_err(|_| invalid("content is not base64"))?,
    };
    // Follow a link to its file, so the link stays a link.
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_owned(),
        Err(e) => return Err(failed(path, "write", e)),
    };
    let existing = match fs::metadata(&target) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(failed(path, "write", e)),
    };
    if let Some(meta) = &existing {
        if meta.is_dir() {
            return Err(RpcError::new(
                code::FILE_FAILED,
                format!("{} is a folder", path.display()),
            ));
        }
        if params.create_new == Some(true) {
            return Err(RpcError::new(
                code::CHANGED,
                format!("{} already exists", path.display()),
            ));
        }
    }
    if let Some(expected) = params.if_modified {
        let now = existing.as_ref().and_then(modified);
        if now != Some(expected) {
            return Err(RpcError::new(
                code::CHANGED,
                format!("{} changed since it was read", path.display()),
            ));
        }
    }
    let folder = target
        .parent()
        .filter(|f| !f.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if params.create_folders == Some(true) {
        fs::create_dir_all(folder).map_err(|e| failed(folder, "create", e))?;
    }
    let name = target
        .file_name()
        .ok_or_else(|| invalid(format!("{} is not a file's path", path.display())))?;
    let mut random = [0u8; 6];
    let _ = getrandom::fill(&mut random);
    let partial = folder.join(format!(
        ".{}.{}.partial",
        name.to_string_lossy(),
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    ));
    let result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)?;
        #[cfg(unix)]
        if let Some(meta) = &existing {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(meta.permissions().mode()))?;
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&partial, &target)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&partial);
        return Err(failed(path, "write", e));
    }
    stat(&target)
}

/// Lists a folder, sorted by name.
pub fn list(path: &Path) -> Result<FolderList, RpcError> {
    let mut entries = Vec::new();
    let mut truncated = false;
    for entry in fs::read_dir(path).map_err(|e| failed(path, "list", e))? {
        let Ok(entry) = entry else { continue };
        if entries.len() == MAX_ENTRIES {
            truncated = true;
            break;
        }
        let Ok(meta) = entry.metadata() else { continue };
        entries.push(FileEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            info: info(&entry.path(), &meta),
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(FolderList {
        path: path.to_string_lossy().into_owned(),
        entries,
        truncated,
    })
}

/// Describes a file, folder or link, without following a link.
pub fn stat(path: &Path) -> Result<FileInfo, RpcError> {
    let meta = fs::symlink_metadata(path).map_err(|e| failed(path, "read", e))?;
    Ok(info(path, &meta))
}

fn info(path: &Path, meta: &Metadata) -> FileInfo {
    let kind = if meta.is_symlink() {
        FileKind::Link
    } else if meta.is_dir() {
        FileKind::Folder
    } else if meta.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    };
    FileInfo {
        kind,
        size: meta.len(),
        modified: modified(meta),
        target: (kind == FileKind::Link)
            .then(|| fs::read_link(path).ok())
            .flatten()
            .map(|t| t.to_string_lossy().into_owned()),
    }
}

fn modified(meta: &Metadata) -> Option<u64> {
    let since = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(code::INVALID_PARAMS, message)
}

pub(crate) fn failed(path: &Path, doing: &str, e: io::Error) -> RpcError {
    match e.kind() {
        io::ErrorKind::NotFound => {
            RpcError::new(code::NOT_FOUND, format!("nothing is at {}", path.display()))
        }
        io::ErrorKind::PermissionDenied => RpcError::new(
            code::FILE_FAILED,
            format!("not allowed to {doing} {}", path.display()),
        ),
        _ => RpcError::new(
            code::FILE_FAILED,
            format!("cannot {doing} {}: {e}", path.display()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_absolute_or_from_home() {
        let home = std::env::temp_dir();
        let abs = home.join("x.txt");
        assert_eq!(resolve(abs.to_str().unwrap(), Some(&home)).unwrap(), abs);
        assert_eq!(
            resolve("src/main.rs", Some(&home)).unwrap(),
            home.join("src/main.rs")
        );
        assert_eq!(resolve(".", Some(&home)).unwrap(), home);
        assert_eq!(
            resolve("./a/./b", Some(&home)).unwrap(),
            home.join("a").join("b")
        );
        assert!(resolve("", Some(&home)).is_err());
        assert!(resolve("a\0b", Some(&home)).is_err());
        assert!(resolve("relative", None).is_err());
        #[cfg(windows)]
        {
            assert!(resolve(r"\Windows", Some(&home)).is_err());
            assert!(resolve("C:Windows", Some(&home)).is_err());
        }
    }

    #[test]
    fn utf8_reads_never_cut_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.txt");
        // "aé€😀": 1, 2, 3 and 4 bytes.
        std::fs::write(&file, "aé€😀").unwrap();
        let mut offset = 0;
        let mut text = String::new();
        loop {
            let r = read(
                &file,
                &FileReadParams {
                    path: String::new(),
                    offset: Some(offset),
                    length: Some(4),
                    encoding: None,
                },
            )
            .unwrap();
            if r.read == 0 {
                break;
            }
            text.push_str(&r.content);
            offset += r.read;
        }
        assert_eq!(text, "aé€😀");
    }
}
