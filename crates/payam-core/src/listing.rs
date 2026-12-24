use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use futures_util::{StreamExt, pin_mut};
use openssh_sftp_client::Sftp;
use openssh_sftp_client::metadata::FileType;
use tokio::process::Child;

use crate::Error;
use crate::place::io_error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    /// A device, socket, pipe, or something the server did not describe.
    Other,
}

/// One item in a remote folder. Servers may leave out any of the details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    /// For a symbolic link, this and the other details describe the link.
    pub kind: FileKind,
    pub size: Option<u64>,
    /// Permission bits, such as `0o644`.
    pub mode: Option<u32>,
    pub modified: Option<SystemTime>,
}

impl Entry {
    /// Names starting with a dot are hidden by convention.
    pub fn is_hidden(&self) -> bool {
        self.name.as_encoded_bytes().starts_with(b".")
    }
}

/// An SFTP session on a [`Connection`](crate::Connection).
#[derive(Debug)]
pub struct SftpSession {
    pub(crate) sftp: Sftp,
    pub(crate) host: String,
    /// Kept so that `ssh` stops when the session is dropped.
    _ssh: Child,
}

impl SftpSession {
    pub(crate) fn new(sftp: Sftp, host: String, ssh: Child) -> Self {
        Self {
            sftp,
            host,
            _ssh: ssh,
        }
    }

    /// The full path of a file or folder, with links and `.` resolved. If the
    /// server supports it, `~` is the home folder.
    pub async fn full_path(&self, path: &Path) -> Result<PathBuf, Error> {
        let result = self.sftp.fs().canonicalize(path).await;
        result.map_err(|error| Error::Read {
            path: path.to_owned(),
            source: io_error(error),
        })
    }

    /// Lists a remote folder in the server's order, without `.` and `..`.
    ///
    /// Relative paths start at the folder the server puts the user in, which
    /// is normally their home folder.
    pub async fn list(&self, path: &Path) -> Result<Vec<Entry>, Error> {
        let failed = |error| Error::List {
            path: path.to_owned(),
            source: io_error(error),
        };
        let dir = self.sftp.fs().open_dir(path).await.map_err(failed)?;
        let items = dir.read_dir();
        pin_mut!(items);

        let mut entries = Vec::new();
        while let Some(item) = items.next().await {
            let item = item.map_err(failed)?;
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
}

pub(crate) fn kind(file_type: Option<FileType>) -> FileKind {
    match file_type {
        Some(t) if t.is_file() => FileKind::File,
        Some(t) if t.is_dir() => FileKind::Directory,
        Some(t) if t.is_symlink() => FileKind::Symlink,
        _ => FileKind::Other,
    }
}
