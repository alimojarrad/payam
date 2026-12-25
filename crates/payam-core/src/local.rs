//! Files on this computer, with the same operations as an
//! [`SftpSession`](crate::SftpSession).

use std::io;
use std::path::{Path, PathBuf};

use crate::changes::{already_exists, change_error};
use crate::place::{Local, Place, blocking};
use crate::transfer::{Control, copy_file, read_error};
use crate::{Entry, Error, FileKind, Outcome, Progress, TransferOptions};

/// The full path of a file or folder, with links and `.` resolved.
pub async fn full_path(path: &Path) -> Result<PathBuf, Error> {
    let target = path.to_owned();
    let result = blocking(move || std::fs::canonicalize(target)).await;
    result.map_err(|e| read_error(path, e))
}

/// Lists a folder in no particular order, without `.` and `..`.
pub async fn list(path: &Path) -> Result<Vec<Entry>, Error> {
    let entries = Local.list(path).await;
    entries.map_err(|source| Error::List {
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
    copy_file(
        (&Local, b"", &source),
        (&Local, target),
        options,
        &Control::default(),
        progress,
    )
    .await
}

/// Gives a file or folder a new path. Fails if the path is taken.
pub async fn rename(from: &Path, to: &Path) -> Result<(), Error> {
    let failed = |e| change_error("rename", from, e);
    let info = Local.info(from, false).await.map_err(failed)?;
    if info.is_some_and(|info| info.kind == FileKind::Directory) {
        // Renaming a folder cannot replace a file or a folder with content.
        if Local.info(to, false).await.map_err(failed)?.is_some() {
            return Err(already_exists(to));
        }
        let (old, new) = (from.to_owned(), to.to_owned());
        let renamed = blocking(move || std::fs::rename(old, new)).await;
        return renamed.map_err(failed);
    }
    match Local.move_to_new(from, to).await.map_err(failed)? {
        true => Ok(()),
        false => Err(already_exists(to)),
    }
}

pub async fn create_folder(path: &Path) -> Result<(), Error> {
    let created = Local.create_folder(path).await;
    created.map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => already_exists(path),
        _ => change_error("create", path, e),
    })
}

/// Sets the permission bits, such as `0o644`. Follows links.
pub async fn set_mode(path: &Path, mode: u32) -> Result<(), Error> {
    let result = Local.set_path_mode(path, mode & 0o7777).await;
    result.map_err(|e| change_error("change the permissions of", path, e))
}

/// Deletes a file, or a folder with everything in it. Links are deleted, not
/// followed.
pub async fn delete(path: &Path) -> Result<(), Error> {
    let target = path.to_owned();
    let deleted = blocking(move || match std::fs::symlink_metadata(&target)?.is_dir() {
        true => std::fs::remove_dir_all(target),
        false => std::fs::remove_file(target),
    });
    deleted.await.map_err(|e| change_error("delete", path, e))
}
