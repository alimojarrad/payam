//! Renaming, deleting and other changes to files on a server.

use std::path::Path;
use std::pin::Pin;

use futures_util::{StreamExt, TryStreamExt, stream};

use crate::place::{Place, io_error};
use crate::{Error, FileKind, SftpSession};

/// Each deletion waits for the server, so several are sent at once.
const DELETIONS_IN_FLIGHT: usize = 32;

impl SftpSession {
    /// Gives a file or folder a new path. Fails if the path is taken.
    pub async fn rename(&self, from: &Path, to: &Path) -> Result<(), Error> {
        let moved = self.sftp.move_to_new(from, to).await;
        match moved.map_err(|e| change_error("rename", from, e))? {
            true => Ok(()),
            false => Err(already_exists(to)),
        }
    }

    pub async fn create_folder(&self, path: &Path) -> Result<(), Error> {
        let failed = |e| change_error("create", path, e);
        // Servers give no clear reason if the name is taken.
        if self.sftp.info(path, false).await.map_err(failed)?.is_some() {
            return Err(already_exists(path));
        }
        let created = self.sftp.fs().create_dir(path).await;
        created.map_err(|e| failed(io_error(e)))
    }

    /// Sets the permission bits, such as `0o644`. Follows links.
    pub async fn set_mode(&self, path: &Path, mode: u32) -> Result<(), Error> {
        let mode = (mode as u16 & 0o7777).into();
        let result = self.sftp.fs().set_permissions(path, mode).await;
        result.map_err(|e| change_error("change the permissions of", path, io_error(e)))
    }

    /// Deletes a file, or a folder with everything in it. Links are deleted,
    /// not followed. Stops at the first failure.
    pub async fn delete(&self, path: &Path) -> Result<(), Error> {
        let info = self.sftp.info(path, false).await;
        let info = info.map_err(|e| change_error("delete", path, e))?;
        match info.map(|info| info.kind) {
            Some(FileKind::Directory) => self.delete_folder(path).await,
            _ => self.delete_file(path).await,
        }
    }

    async fn delete_file(&self, path: &Path) -> Result<(), Error> {
        let removed = self.sftp.remove(path).await;
        removed.map_err(|e| change_error("delete", path, e))
    }

    /// Boxed, because it calls itself.
    fn delete_folder<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move {
            let (folders, files): (Vec<_>, Vec<_>) = self
                .list(path)
                .await?
                .into_iter()
                .partition(|entry| entry.kind == FileKind::Directory);
            stream::iter(files)
                .map(Ok)
                .try_for_each_concurrent(DELETIONS_IN_FLIGHT, |file| async move {
                    self.delete_file(&path.join(file.name)).await
                })
                .await?;
            for folder in folders {
                self.delete_folder(&path.join(folder.name)).await?;
            }
            let removed = self.sftp.fs().remove_dir(path).await;
            removed.map_err(|e| change_error("delete", path, io_error(e)))
        })
    }
}

pub(crate) fn change_error(action: &'static str, path: &Path, source: std::io::Error) -> Error {
    Error::Change {
        action,
        path: path.to_owned(),
        source,
    }
}

pub(crate) fn already_exists(path: &Path) -> Error {
    Error::AlreadyExists {
        path: path.to_owned(),
    }
}
