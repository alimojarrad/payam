//! Files on this computer, with the same operations as an
//! [`SftpSession`](crate::SftpSession).

use std::io;
use std::path::{Path, PathBuf};

use crate::place::{Local, Place, blocking, local_info};
use crate::transfer::{copy_file, read_error};
use crate::{Entry, Error, FileKind, Outcome, Progress, TransferOptions};

/// The full path of a file or folder, with links and `.` resolved.
pub async fn full_path(path: &Path) -> Result<PathBuf, Error> {
    let target = path.to_owned();
    let result = blocking(move || std::fs::canonicalize(target)).await;
    result.map_err(|e| read_error(path, e))
}

/// Lists a folder in no particular order, without `.` and `..`.
pub async fn list(path: &Path) -> Result<Vec<Entry>, Error> {
    let folder = path.to_owned();
    let result = blocking(move || {
        let mut entries = Vec::new();
        for item in std::fs::read_dir(folder)? {
            let item = item?;
            // Describes a link itself, not what it points to.
            let info = match item.metadata() {
                Ok(metadata) => Some(local_info(&metadata)),
                // Deleted since the folder was read.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => None,
            };
            entries.push(Entry {
                name: item.file_name(),
                kind: info.map_or(FileKind::Other, |info| info.kind),
                size: info.map(|info| info.size),
                mode: info.and_then(|info| info.mode),
                modified: info.and_then(|info| info.modified),
            });
        }
        Ok(entries)
    });
    result.await.map_err(|source| Error::List {
        path: path.to_owned(),
        source,
    })
}

/// Whether `path` is a folder, or a link to one.
pub async fn is_folder(path: &Path) -> Result<bool, Error> {
    let info = Local.info(path, true).await;
    let info = info.map_err(|e| read_error(path, e))?;
    Ok(info.is_some_and(|info| info.kind == FileKind::Directory))
}

/// Copies a file within this computer. `target` is the new file's name, not a
/// folder. Works like [`SftpSession::download`](crate::SftpSession::download).
pub async fn copy(
    source: &Path,
    target: &Path,
    options: &TransferOptions,
    progress: impl FnMut(Progress),
) -> Result<Outcome, Error> {
    let source = std::path::absolute(source).map_err(|e| read_error(source, e))?;
    copy_file((&Local, b"", &source), (&Local, target), options, progress).await
}
