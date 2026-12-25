//! The file operations a transfer needs, for this computer and for a server.

use std::fs::{File as StdFile, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::BytesMut;
use futures_util::{StreamExt, pin_mut};
use openssh_sftp_client::error::SftpErrorKind;
use openssh_sftp_client::file::File as SftpFile;
use openssh_sftp_client::metadata::{MetaData, MetaDataBuilder};
use openssh_sftp_client::{Error as SftpError, Sftp, UnixTimeStamp};
use tokio::io::AsyncSeekExt;

use crate::listing::kind;
use crate::{Entry, FileKind};

/// Partial files are private until they are complete.
pub(crate) const PARTIAL_MODE: u32 = 0o600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Info {
    pub kind: FileKind,
    pub size: u64,
    pub mode: Option<u32>,
    pub owner: Option<(u32, u32)>,
    pub modified: Option<SystemTime>,
}

/// Somewhere files are read from or written to.
pub(crate) trait Place {
    type File: Clone;

    /// `None` if nothing is there.
    async fn info(&self, path: &Path, follow_links: bool) -> io::Result<Option<Info>>;
    async fn read_link(&self, path: &Path) -> io::Result<PathBuf>;
    async fn open(&self, path: &Path) -> io::Result<Self::File>;
    /// Opens an existing file for writing, without emptying it.
    async fn open_writable(&self, path: &Path) -> io::Result<Self::File>;
    /// Creates a private file; fails if the name is taken.
    async fn create(&self, path: &Path) -> io::Result<Self::File>;

    async fn file_info(&self, file: &Self::File) -> io::Result<Info>;
    /// Returns fewer than `len` bytes only at the end of the file.
    async fn read_at(&self, file: &Self::File, offset: u64, len: usize) -> io::Result<BytesMut>;
    async fn write_at(&self, file: &Self::File, offset: u64, data: BytesMut) -> io::Result<()>;
    async fn set_len(&self, file: &Self::File, len: u64) -> io::Result<()>;
    async fn set_owner(&self, file: &Self::File, owner: (u32, u32)) -> io::Result<()>;
    async fn set_mode(&self, file: &Self::File, mode: u32) -> io::Result<()>;
    async fn set_modified(&self, file: &Self::File, time: SystemTime) -> io::Result<()>;
    async fn sync(&self, file: &Self::File) -> io::Result<()>;

    async fn remove(&self, path: &Path) -> io::Result<()>;
    /// Moves a file over `to`. If that takes several steps, `backup` holds the
    /// old file in between.
    async fn replace(&self, from: &Path, to: &Path, backup: &Path) -> io::Result<()>;
    /// Moves a file to an unused name. Returns `false` if it is taken.
    async fn move_to_new(&self, from: &Path, to: &Path) -> io::Result<bool>;
    /// Puts back the old file if `replace` was interrupted halfway. Returns
    /// whether it did.
    async fn recover(&self, path: &Path, backup: &Path) -> io::Result<bool>;

    /// The items in a folder, without `.` and `..`.
    async fn list(&self, path: &Path) -> io::Result<Vec<Entry>>;
    async fn create_folder(&self, path: &Path) -> io::Result<()>;
    /// Follows links.
    async fn set_path_mode(&self, path: &Path, mode: u32) -> io::Result<()>;
    /// Creates a link that points to `content`.
    async fn create_link(&self, content: &Path, path: &Path) -> io::Result<()>;
}

pub(crate) struct Local;

/// Disk work can block, so it runs on threads meant for that.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

pub(crate) fn local_info(metadata: &std::fs::Metadata) -> Info {
    let file_type = metadata.file_type();
    Info {
        kind: if file_type.is_file() {
            FileKind::File
        } else if file_type.is_dir() {
            FileKind::Directory
        } else if file_type.is_symlink() {
            FileKind::Symlink
        } else {
            FileKind::Other
        },
        size: metadata.len(),
        mode: Some(metadata.mode() & 0o7777),
        owner: Some((metadata.uid(), metadata.gid())),
        modified: metadata.modified().ok(),
    }
}

impl Place for Local {
    type File = Arc<StdFile>;

    async fn info(&self, path: &Path, follow_links: bool) -> io::Result<Option<Info>> {
        let path = path.to_owned();
        blocking(move || {
            let metadata = if follow_links {
                std::fs::metadata(path)
            } else {
                std::fs::symlink_metadata(path)
            };
            match metadata {
                Ok(metadata) => Ok(Some(local_info(&metadata))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        })
        .await
    }

    async fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        let path = path.to_owned();
        blocking(move || std::fs::read_link(path)).await
    }

    async fn open(&self, path: &Path) -> io::Result<Self::File> {
        let path = path.to_owned();
        blocking(move || StdFile::open(path).map(Arc::new)).await
    }

    async fn open_writable(&self, path: &Path) -> io::Result<Self::File> {
        let path = path.to_owned();
        blocking(move || OpenOptions::new().write(true).open(path).map(Arc::new)).await
    }

    async fn create(&self, path: &Path) -> io::Result<Self::File> {
        let path = path.to_owned();
        blocking(move || {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(PARTIAL_MODE)
                .open(path)
                .map(Arc::new)
        })
        .await
    }

    async fn file_info(&self, file: &Self::File) -> io::Result<Info> {
        let file = file.clone();
        blocking(move || file.metadata().map(|m| local_info(&m))).await
    }

    async fn read_at(&self, file: &Self::File, offset: u64, len: usize) -> io::Result<BytesMut> {
        let file = file.clone();
        blocking(move || {
            let mut data = BytesMut::zeroed(len);
            let mut filled = 0;
            while filled < len {
                match file.read_at(&mut data[filled..], offset + filled as u64) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            data.truncate(filled);
            Ok(data)
        })
        .await
    }

    async fn write_at(&self, file: &Self::File, offset: u64, data: BytesMut) -> io::Result<()> {
        let file = file.clone();
        blocking(move || file.write_all_at(&data, offset)).await
    }

    async fn set_len(&self, file: &Self::File, len: u64) -> io::Result<()> {
        let file = file.clone();
        blocking(move || file.set_len(len)).await
    }

    async fn set_owner(&self, file: &Self::File, (user, group): (u32, u32)) -> io::Result<()> {
        let file = file.clone();
        blocking(move || fchown(&*file, Some(user), Some(group))).await
    }

    async fn set_mode(&self, file: &Self::File, mode: u32) -> io::Result<()> {
        let file = file.clone();
        blocking(move || file.set_permissions(Permissions::from_mode(mode))).await
    }

    async fn set_modified(&self, file: &Self::File, time: SystemTime) -> io::Result<()> {
        let file = file.clone();
        blocking(move || file.set_modified(time)).await
    }

    async fn sync(&self, file: &Self::File) -> io::Result<()> {
        let file = file.clone();
        blocking(move || file.sync_all()).await
    }

    async fn remove(&self, path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        blocking(move || std::fs::remove_file(path)).await
    }

    async fn replace(&self, from: &Path, to: &Path, _backup: &Path) -> io::Result<()> {
        let (from, to) = (from.to_owned(), to.to_owned());
        blocking(move || std::fs::rename(from, to)).await
    }

    async fn move_to_new(&self, from: &Path, to: &Path) -> io::Result<bool> {
        let (from, to) = (from.to_owned(), to.to_owned());
        blocking(move || {
            let from = tempfile::TempPath::try_from_path(from)?;
            match from.persist_noclobber(to) {
                Ok(()) => Ok(true),
                Err(failed) => {
                    // Otherwise dropping the path would delete the file.
                    let _ = failed.path.keep();
                    match failed.error.kind() {
                        io::ErrorKind::AlreadyExists => Ok(false),
                        _ => Err(failed.error),
                    }
                }
            }
        })
        .await
    }

    async fn recover(&self, _path: &Path, _backup: &Path) -> io::Result<bool> {
        Ok(false) // Replacing a local file is a single step.
    }

    async fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let path = path.to_owned();
        blocking(move || {
            let mut entries = Vec::new();
            for item in std::fs::read_dir(path)? {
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
        })
        .await
    }

    async fn create_folder(&self, path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        blocking(move || std::fs::create_dir(path)).await
    }

    async fn set_path_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        let path = path.to_owned();
        blocking(move || std::fs::set_permissions(path, Permissions::from_mode(mode))).await
    }

    async fn create_link(&self, content: &Path, path: &Path) -> io::Result<()> {
        let (content, path) = (content.to_owned(), path.to_owned());
        blocking(move || std::os::unix::fs::symlink(content, path)).await
    }
}

/// Lets callers treat local and remote failures alike.
pub(crate) fn io_error(error: SftpError) -> io::Error {
    let kind = match &error {
        SftpError::SftpError(code, message) => match code {
            SftpErrorKind::NoSuchFile => return io::ErrorKind::NotFound.into(),
            SftpErrorKind::PermDenied => return io::ErrorKind::PermissionDenied.into(),
            SftpErrorKind::OpUnsupported => io::ErrorKind::Unsupported,
            _ => {
                let message = format!("the server reported: {}", message.get().0);
                return io::Error::other(message);
            }
        },
        SftpError::UnsupportedExtension(_) => io::ErrorKind::Unsupported,
        // What remains are failures of the session itself.
        _ => {
            return io::Error::new(io::ErrorKind::ConnectionAborted, "the connection was lost");
        }
    };
    io::Error::new(kind, error)
}

fn remote_info(metadata: &MetaData) -> Info {
    Info {
        kind: kind(metadata.file_type()),
        size: metadata.len().unwrap_or(0),
        mode: metadata.permissions().map(|p| p.as_raw().bits() & 0o7777),
        owner: metadata.uid().zip(metadata.gid()),
        modified: metadata.modified().map(|time| time.as_system_time()),
    }
}

fn exists(result: io::Result<Option<Info>>) -> bool {
    matches!(result, Ok(Some(_)))
}

impl Place for Sftp {
    type File = SftpFile;

    async fn info(&self, path: &Path, follow_links: bool) -> io::Result<Option<Info>> {
        let mut fs = self.fs();
        let metadata = if follow_links {
            fs.metadata(path).await
        } else {
            fs.symlink_metadata(path).await
        };
        match metadata.map_err(io_error) {
            Ok(metadata) => Ok(Some(remote_info(&metadata))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.fs().read_link(path).await.map_err(io_error)
    }

    async fn open(&self, path: &Path) -> io::Result<Self::File> {
        Sftp::open(self, path).await.map_err(io_error)
    }

    async fn open_writable(&self, path: &Path) -> io::Result<Self::File> {
        // The library can only ask for a file's details if it is readable.
        let mut options = self.options();
        options.read(true).write(true);
        options.open(path).await.map_err(io_error)
    }

    async fn create(&self, path: &Path) -> io::Result<Self::File> {
        let mut options = self.options();
        options.read(true).write(true).create_new(true);
        let file = options.open(path).await.map_err(io_error)?;
        // Some servers cannot change permissions; the transfer still works.
        match Place::set_mode(self, &file, PARTIAL_MODE).await {
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => Err(e),
            _ => Ok(file),
        }
    }

    async fn file_info(&self, file: &Self::File) -> io::Result<Info> {
        let metadata = file.clone().metadata().await.map_err(io_error)?;
        Ok(remote_info(&metadata))
    }

    async fn read_at(&self, file: &Self::File, offset: u64, len: usize) -> io::Result<BytesMut> {
        let mut file = file.clone();
        let mut data = BytesMut::with_capacity(len);
        while data.len() < len {
            let filled = data.len();
            // After a short reply the library's own offset would skip data.
            file.seek(io::SeekFrom::Start(offset + filled as u64))
                .await?;
            let wanted = u32::try_from(len - filled).unwrap_or(u32::MAX);
            let space = data.split_off(filled);
            match file.read(wanted, space).await.map_err(io_error)? {
                Some(more) if !more.is_empty() => data.unsplit(more),
                _ => break,
            }
        }
        Ok(data)
    }

    async fn write_at(&self, file: &Self::File, offset: u64, data: BytesMut) -> io::Result<()> {
        let mut file = file.clone();
        file.seek(io::SeekFrom::Start(offset)).await?;
        // Sends the data without copying it into the library's own buffer.
        let written = file.write_all_zero_copy(&mut [data.freeze()]).await;
        written.map_err(io_error)
    }

    async fn set_len(&self, file: &Self::File, len: u64) -> io::Result<()> {
        file.clone().set_len(len).await.map_err(io_error)
    }

    async fn set_owner(&self, file: &Self::File, owner: (u32, u32)) -> io::Result<()> {
        let metadata = MetaDataBuilder::new().id(owner).create();
        file.clone().set_metadata(metadata).await.map_err(io_error)
    }

    async fn set_mode(&self, file: &Self::File, mode: u32) -> io::Result<()> {
        let mode = (mode as u16 & 0o7777).into();
        file.clone().set_permissions(mode).await.map_err(io_error)
    }

    async fn set_modified(&self, file: &Self::File, time: SystemTime) -> io::Result<()> {
        let time = UnixTimeStamp::new(time).map_err(io::Error::other)?;
        let metadata = MetaDataBuilder::new().time(time, time).create();
        file.clone().set_metadata(metadata).await.map_err(io_error)
    }

    async fn sync(&self, file: &Self::File) -> io::Result<()> {
        if !self.support_fsync() {
            return Ok(());
        }
        file.clone().sync_all().await.map_err(io_error)
    }

    async fn remove(&self, path: &Path) -> io::Result<()> {
        self.fs().remove_file(path).await.map_err(io_error)
    }

    async fn replace(&self, from: &Path, to: &Path, backup: &Path) -> io::Result<()> {
        let mut fs = self.fs();
        if self.support_posix_rename() {
            return fs.rename(from, to).await.map_err(io_error);
        }
        // Basic SFTP cannot rename over a file, so the old one steps aside.
        if exists(self.info(to, false).await) {
            // Left by an earlier replacement that did finish.
            let _ = fs.remove_file(backup).await;
            fs.rename(to, backup).await.map_err(io_error)?;
        }
        if let Err(error) = fs.rename(from, to).await {
            let _ = fs.rename(backup, to).await;
            return Err(io_error(error));
        }
        let _ = fs.remove_file(backup).await;
        Ok(())
    }

    async fn move_to_new(&self, from: &Path, to: &Path) -> io::Result<bool> {
        let mut fs = self.fs();
        // The library's rename may replace files; a hard link never does.
        if self.support_hardlink() && fs.hard_link(from, to).await.is_ok() {
            if let Err(error) = fs.remove_file(from).await.map_err(io_error) {
                // Not allowed to delete the old name, so undo the new one.
                if error.kind() == io::ErrorKind::PermissionDenied {
                    let _ = fs.remove_file(to).await;
                }
                return Err(error);
            }
            return Ok(true);
        }
        // Some file systems have no hard links. Checking first leaves a short
        // moment in which another program could create the same name.
        if self.info(to, false).await?.is_some() {
            return Ok(false);
        }
        fs.rename(from, to).await.map_err(io_error)?;
        Ok(true)
    }

    async fn recover(&self, path: &Path, backup: &Path) -> io::Result<bool> {
        if !self.support_posix_rename() && exists(self.info(backup, false).await) {
            self.fs().rename(backup, path).await.map_err(io_error)?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let dir = self.fs().open_dir(path).await.map_err(io_error)?;
        let items = dir.read_dir();
        pin_mut!(items);

        let mut entries = Vec::new();
        while let Some(item) = items.next().await {
            let item = item.map_err(io_error)?;
            let name = item.filename().as_os_str();
            if name == "." || name == ".." {
                continue;
            }
            let metadata = item.metadata();
            entries.push(Entry {
                name: name.to_owned(),
                kind: kind(item.file_type()),
                size: metadata.len(),
                mode: metadata.permissions().map(|p| p.as_raw().bits() & 0o7777),
                modified: metadata.modified().map(|time| time.as_system_time()),
            });
        }
        Ok(entries)
    }

    async fn create_folder(&self, path: &Path) -> io::Result<()> {
        self.fs().create_dir(path).await.map_err(io_error)
    }

    async fn set_path_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        let mode = (mode as u16 & 0o7777).into();
        let result = self.fs().set_permissions(path, mode).await;
        result.map_err(io_error)
    }

    async fn create_link(&self, content: &Path, path: &Path) -> io::Result<()> {
        self.fs().symlink(content, path).await.map_err(io_error)
    }
}

/// SFTP only knows whole seconds.
pub(crate) fn whole_seconds(time: SystemTime) -> Option<u64> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .as_ref()
        .map(Duration::as_secs)
}
