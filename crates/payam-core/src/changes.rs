//! Renaming, deleting and other changes to files on a server.

use std::path::Path;
use std::pin::Pin;

use futures_util::{StreamExt, TryStreamExt, stream};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::place::{Place, io_error};
use crate::shell::{is_plain, new_marker};
use crate::{Entry, Error, FileKind, SftpSession};

/// Each deletion waits for the server, so several are sent at once.
const DELETIONS_IN_FLIGHT: usize = 32;

/// Up to this many files, SFTP is about as fast as starting a shell.
const FEW_FILES: usize = 2 * DELETIONS_IN_FLIGHT;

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
        self.sftp.create_folder(path).await.map_err(failed)
    }

    /// Sets the permission bits, such as `0o644`. Follows links.
    pub async fn set_mode(&self, path: &Path, mode: u32) -> Result<(), Error> {
        let result = self.sftp.set_path_mode(path, mode).await;
        result.map_err(|e| change_error("change the permissions of", path, e))
    }

    /// Deletes a file, or a folder with everything in it. Links are deleted,
    /// not followed. After a failure, some of the contents may be gone.
    pub async fn delete(&self, path: &Path) -> Result<(), Error> {
        let info = self.sftp.info(path, false).await;
        let info = info.map_err(|e| change_error("delete", path, e))?;
        match info.map(|info| info.kind) {
            Some(FileKind::Directory) => {
                let requests = Semaphore::new(DELETIONS_IN_FLIGHT);
                let entries = self.list(path).await?;
                let is_small = entries.len() <= FEW_FILES
                    && entries.iter().all(|e| e.kind != FileKind::Directory);
                if is_small {
                    return self.delete_listed(path, entries, &requests).await;
                }
                if self.delete_with_shell(path).await {
                    return Ok(());
                }
                // Also after `rm` failed, to find out the reason.
                self.delete_folder(path, &requests).await
            }
            _ => self.delete_file(path).await,
        }
    }

    /// Returns whether the folder is gone.
    async fn delete_with_shell(&self, path: &Path) -> bool {
        if !is_plain(path) {
            return false;
        }
        // On some servers a path means one folder to SFTP and another to the
        // shell. Only the right one contains what we create here.
        let marker = new_marker();
        let marker_path = path.join(&marker);
        if self.sftp.create_folder(&marker_path).await.is_err() {
            return false;
        }
        if self.shell.delete_marked(path, &marker).await
            && matches!(self.sftp.info(path, false).await, Ok(None))
        {
            return true;
        }
        let _ = self.sftp.fs().remove_dir(&marker_path).await;
        false
    }

    async fn delete_file(&self, path: &Path) -> Result<(), Error> {
        let removed = self.sftp.remove(path).await;
        removed.map_err(|e| change_error("delete", path, e))
    }

    /// Deletes the contents of every folder at the same time. `requests` is
    /// shared by all of them, so that wide trees don't flood the server.
    ///
    /// Boxed, because it calls itself.
    fn delete_folder<'a>(
        &'a self,
        path: &'a Path,
        requests: &'a Semaphore,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move {
            let entries = {
                let _permit = permit(requests).await;
                self.list(path).await?
            };
            self.delete_listed(path, entries, requests).await
        })
    }

    /// Deletes a folder that contains `entries`.
    async fn delete_listed(
        &self,
        path: &Path,
        entries: Vec<Entry>,
        requests: &Semaphore,
    ) -> Result<(), Error> {
        stream::iter(entries)
            .map(Ok)
            .try_for_each_concurrent(None, |entry| async move {
                let inside = path.join(entry.name);
                if entry.kind == FileKind::Directory {
                    return self.delete_folder(&inside, requests).await;
                }
                let _permit = permit(requests).await;
                self.delete_file(&inside).await
            })
            .await?;
        let _permit = permit(requests).await;
        let removed = self.sftp.fs().remove_dir(path).await;
        removed.map_err(|e| change_error("delete", path, io_error(e)))
    }
}

/// Never hold one while waiting for a subfolder, which needs its own.
async fn permit(requests: &Semaphore) -> SemaphorePermit<'_> {
    requests.acquire().await.expect("never closed")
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
